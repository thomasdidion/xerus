//! # BitTorrent Peer Client
//!
//! This module implements the client-side peer wire protocol for BitTorrent,
//! handling TCP connections, message exchange, and piece downloading from remote peers.
//!
//! ## Protocol Overview
//!
//! The peer wire protocol operates over TCP and consists of:
//!
//! 1. **Handshake**: Initial protocol negotiation with peer identification
//! 2. **Bitfield Exchange**: Sharing which pieces each peer has
//! 3. **Choke/Unchoke Management**: Flow control for download rates
//! 4. **Piece Requests**: Requesting specific blocks of data
//! 5. **Piece Transfer**: Receiving and validating downloaded pieces
//!
//! ## Message Format
//!
//! All messages follow a common format:
//!
//! ```text
//! <length prefix><message ID><payload>
//! ```
//!
//! - Length prefix: 4 bytes (big-endian u32)
//! - Message ID: 1 byte
//! - Payload: Variable length (length - 1 bytes)
//!
//! ## Bitfield Encoding
//!
//! The bitfield is a compact representation of piece availability:
//!
//! - Each byte represents 8 pieces
//! - Bit 7 (MSB) = piece index 0, bit 0 (LSB) = piece index 7
//! - Set bits indicate available pieces, clear bits indicate missing pieces
//! - Trailing bits in the last byte are set to 0
//!
//! ## Connection States
//!
//! Peers can be in various states affecting download capability:
//!
//! - **Choked**: Peer won't send requested pieces
//! - **Interested**: Client wants to download from this peer
//! - **Unchoked**: Peer will respond to piece requests
//!
//! ## Error Handling
//!
//! The client implements robust error handling with:
//!
//! - Connection timeouts
//! - Message validation and parsing error detection
//! - Piece integrity verification via SHA-1 hashing
//! - Graceful degradation when peers become unavailable

use crate::bencode;
use crate::handshake::*;
use crate::message::*;
use crate::peer::*;
use crate::piece::*;

use anyhow::{Result, anyhow};
use byteorder::{BigEndian, ReadBytesExt, WriteBytesExt};
use log::{debug, info};
use serde::{Deserialize, Serialize};
use serde_bencode::{de, ser};
use serde_bytes::ByteBuf;
use std::collections::{HashMap, HashSet};

use std::io::{Cursor, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::Duration;

// TCP connection timeout in seconds
const CONNECT_TIMEOUT_SECS: u64 = 5;
// Default read/write timeout in seconds
const IO_TIMEOUT_SECS: u64 = 10;
// Metadata piece size (16KB, same as block size)
const METADATA_PIECE_SIZE: u32 = 16384;
// Maximum metadata size to accept from peers (16 MiB)
const MAX_METADATA_SIZE: u32 = 16 * 1024 * 1024;
// Maximum message size to accept from peers (256 KiB)
const MAX_MESSAGE_SIZE: usize = 256 * 1024;
// Maximum bitfield size grown from HAVE messages (128 KiB = 1,048,576 pieces)
const MAX_BITFIELD_BYTES: usize = 1_048_576 / 8;

// BEP 9 metadata message types
const METADATA_MSG_REQUEST: u8 = 0;
const METADATA_MSG_DATA: u8 = 1;
const METADATA_MSG_REJECT: u8 = 2;
// Extension message ID advertised for ut_metadata (BEP 9), so peers address
// their answers to it
const UT_METADATA_ID: u8 = 1;
// Extension message ID advertised for ut_pex (BEP 11), and therefore the one
// incoming PEX messages are addressed to
pub const UT_PEX_ID: u8 = 2;
// Most peers taken from one PEX message
const MAX_PEX_PEERS: usize = 50;
// Cap on allowed-fast pieces stored per peer (BEP 6)
const MAX_ALLOWED_FAST: usize = 64;

/// Extension handshake message structure (BEP 10).
#[derive(Debug, Serialize, Deserialize, Default)]
struct ExtensionHandshake {
    /// Extension message ID mappings (e.g. {"ut_metadata": 1})
    #[serde(rename = "m", default)]
    extensions: HashMap<String, u8>,
    /// Size of torrent metadata (only present if peer has it)
    #[serde(default)]
    metadata_size: Option<u32>,
}

/// Metadata message structure (BEP 9).
///
/// Used for requesting and receiving torrent metadata pieces from peers.
/// Message types: 0 = request, 1 = data, 2 = reject.
#[derive(Debug, Serialize, Deserialize)]
struct MetadataMessage {
    /// Message type
    msg_type: u8,
    /// Metadata piece index
    piece: u32,
    /// Total metadata size in bytes (present in data responses)
    #[serde(default)]
    total_size: Option<u32>,
}

/// PEX message structure (BEP 11).
///
/// Only the compact `added` list is read: `dropped`, `added.f` and the IPv6
/// lists are ignored.
#[derive(Debug, Deserialize, Default)]
struct PexMessage {
    /// Compact `ip:port` list of peers the sender knows about
    #[serde(default)]
    added: ByteBuf,
}

/// Represents a connection to a remote BitTorrent peer.
///
/// Manages the TCP connection, protocol state, and piece downloading for a single peer.
/// Each client instance corresponds to one peer in the swarm and handles all communication
/// with that peer according to the BitTorrent peer wire protocol.
pub struct Client {
    /// Information about the remote peer (IP, port, ID)
    peer: Peer,
    /// 20-byte unique identifier for this client instance
    peer_id: Vec<u8>,
    /// 20-byte SHA-1 hash of the torrent's info dictionary
    info_hash: Vec<u8>,
    /// TCP stream connection to the peer
    conn: TcpStream,
    /// Bitfield indicating which pieces the peer has (compact boolean array)
    bitfield: Vec<u8>,
    /// Whether the peer has choked this client (preventing downloads)
    choked: bool,
    /// Whether the peer supports extension protocol (BEP 10)
    supports_extensions: bool,
    /// Whether the peer supports the fast extension (BEP 6)
    supports_fast: bool,
    /// Whether the peer advertised having all pieces via HAVE_ALL (BEP 6)
    has_all: bool,
    /// Pieces the peer permits us to request even while choked (BEP 6)
    allowed_fast: HashSet<u32>,
    /// Peer's ut_metadata extension ID (0 if not supported)
    peer_ut_metadata_id: u8,
    /// Size of torrent metadata in bytes (from peer's extension handshake)
    peer_metadata_size: u32,
    /// Peers the peer advertised in PEX messages, waiting for the worker to
    /// hand them to the download state
    pex_peers: Vec<Peer>,
}

impl Client {
    /// Creates a new client instance and establishes TCP connection to a peer.
    ///
    /// This involves:
    /// 1. Creating a socket address from peer IP and port
    /// 2. Establishing TCP connection with 15-second timeout
    /// 3. Initializing client state (choked, empty bitfield)
    ///
    /// # Arguments
    ///
    /// * `peer` - Peer information including IP address and port
    /// * `peer_id` - 20-byte unique identifier for this client (randomly generated)
    /// * `info_hash` - 20-byte SHA-1 hash of the torrent's info dictionary
    ///
    /// # Returns
    ///
    /// Returns a `Result<Client>` with the connected client or an error if connection fails.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - TCP connection cannot be established within timeout
    /// - Socket address creation fails
    pub fn new(peer: Peer, peer_id: Vec<u8>, info_hash: Vec<u8>) -> Result<Client> {
        // Open connection with remote peer
        let peer_socket = SocketAddr::new(IpAddr::V4(peer.ip), peer.port);
        let conn =
            TcpStream::connect_timeout(&peer_socket, Duration::from_secs(CONNECT_TIMEOUT_SECS))
                .map_err(|e| anyhow!("could not connect to {}:{}: {}", peer.ip, peer.port, e))?;

        // Set timeouts immediately after connection
        conn.set_read_timeout(Some(Duration::from_secs(IO_TIMEOUT_SECS)))
            .map_err(|e| anyhow!("could not set read timeout: {}", e))?;
        conn.set_write_timeout(Some(Duration::from_secs(IO_TIMEOUT_SECS)))
            .map_err(|e| anyhow!("could not set write timeout: {}", e))?;

        info!("Connected to peer {:?}", peer.id);

        // Return new client
        let client = Client {
            peer,
            peer_id,
            info_hash,
            conn,
            bitfield: vec![],
            choked: true,
            supports_extensions: false,
            supports_fast: false,
            has_all: false,
            allowed_fast: HashSet::new(),
            peer_ut_metadata_id: 0,
            peer_metadata_size: 0,
            pex_peers: Vec::new(),
        };

        Ok(client)
    }

    /// Returns whether the peer supports extension protocol (BEP 10).
    pub fn supports_extensions(&self) -> bool {
        self.supports_extensions
    }

    /// Returns whether the peer supports the fast extension (BEP 6).
    pub fn supports_fast(&self) -> bool {
        self.supports_fast
    }

    /// Returns whether the peer allows requesting this piece while choked (BEP 6).
    pub fn is_allowed_fast(&self, index: u32) -> bool {
        self.allowed_fast.contains(&index)
    }

    /// Returns true if peer supports ut_metadata extension (BEP 9).
    pub fn supports_ut_metadata(&self) -> bool {
        self.peer_ut_metadata_id != 0
    }

    /// Returns whether this client is choked by the peer.
    ///
    /// A choked client cannot request pieces from the peer until unchoked.
    /// This is part of BitTorrent's flow control mechanism.
    pub fn is_choked(&self) -> bool {
        self.choked
    }

    /// Checks if the peer has a specific piece available for download.
    ///
    /// Performs bitfield lookup using compact bit array representation.
    /// Each byte in the bitfield represents 8 pieces, with bits ordered from MSB to LSB.
    ///
    /// # Arguments
    ///
    /// * `index` - Zero-based piece index to check
    ///
    /// # Returns
    ///
    /// `true` if the peer has the piece, `false` otherwise or if index is out of bounds.
    ///
    /// # Bitfield Format
    ///
    /// ```text
    /// Byte 0 (MSB to LSB): [piece 0, 1, 2, 3, 4, 5, 6, 7]
    /// Byte 1 (MSB to LSB): [piece 8, 9, 10, 11, 12, 13, 14, 15]
    /// ...
    /// ```
    pub fn has_piece(&self, index: u32) -> bool {
        if self.has_all {
            return true;
        }
        let byte_index = index / 8;
        let offset = index % 8;

        // Prevent unbounded values
        if byte_index < self.bitfield.len() as u32 {
            // Check for piece index into bitfield
            return self.bitfield[byte_index as usize] >> (7 - offset) as u8 & 1 != 0;
        }
        false
    }

    /// Marks a piece as available in the peer's bitfield.
    ///
    /// Updates the compact bit array representation. Automatically resizes the bitfield
    /// if the piece index exceeds current capacity.
    ///
    /// # Arguments
    ///
    /// * `index` - Zero-based piece index to mark as available
    ///
    /// # Bitfield Growth
    ///
    /// The bitfield grows dynamically: if piece index 100 is set but bitfield only
    /// has space for 64 pieces (8 bytes), it will be extended to accommodate.
    pub fn set_piece(&mut self, index: u32) {
        let byte_index = (index / 8) as usize;
        if byte_index >= MAX_BITFIELD_BYTES {
            return;
        }
        let offset = index % 8;

        if byte_index >= self.bitfield.len() {
            self.bitfield.resize(byte_index + 1, 0);
        }
        self.bitfield[byte_index] |= 1u8 << (7 - offset);
    }

    /// Sets read and write timeouts on the TCP connection.
    ///
    /// Prevents the client from hanging indefinitely on slow or unresponsive peers.
    /// Both read and write timeouts are set to the same value.
    ///
    /// # Arguments
    ///
    /// * `secs` - Timeout duration in seconds
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if timeouts are set successfully, or an error if the operation fails.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying TCP stream doesn't support timeout configuration.
    pub fn set_connection_timeout(&self, secs: u64) -> Result<()> {
        // Set write timeout
        self.conn
            .set_write_timeout(Some(Duration::from_secs(secs)))
            .map_err(|e| anyhow!("could not set write timeout: {}", e))?;

        // Set read timeout
        self.conn
            .set_read_timeout(Some(Duration::from_secs(secs)))
            .map_err(|e| anyhow!("could not set read timeout: {}", e))?;

        Ok(())
    }

    /// Performs the BitTorrent handshake protocol with the remote peer.
    ///
    /// The handshake consists of:
    /// 1. Sending our handshake message (protocol, reserved bytes, info_hash, peer_id)
    /// 2. Receiving peer's handshake response
    /// 3. Validating the peer's info_hash matches ours
    ///
    /// # Handshake Message Format
    ///
    /// ```text
    /// <pstrlen><pstr><reserved><info_hash><peer_id>
    /// ```
    ///
    /// - pstrlen: 1 byte (length of pstr, usually 19)
    /// - pstr: variable length protocol string ("BitTorrent protocol")
    /// - reserved: 8 bytes (all zeros)
    /// - info_hash: 20 bytes
    /// - peer_id: 20 bytes
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if handshake succeeds, or an error if protocol negotiation fails.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Handshake serialization fails
    /// - Network send/receive fails
    /// - Peer sends invalid handshake (wrong info_hash)
    pub fn handshake_with_peer(&mut self) -> Result<()> {
        // Create handshake
        let peer_id = self.peer_id.clone();
        let info_hash = self.info_hash.clone();
        let handshake = Handshake::new(peer_id, info_hash);

        // Send handshake to remote peer
        let handshake_encoded: Vec<u8> = handshake.serialize()?;
        self.conn
            .write_all(&handshake_encoded)
            .map_err(|e| anyhow!("could not send handshake to peer: {}", e))?;
        self.conn
            .flush()
            .map_err(|e| anyhow!("could not flush handshake to peer: {}", e))?;

        // Read handshake received from remote peer
        let handshake_len: usize = self.read_handshake_len()?;
        let mut handshake_buf: Vec<u8> = vec![0; 48 + handshake_len];
        self.conn
            .read_exact(&mut handshake_buf)
            .map_err(|e| anyhow!("could not read handshake from peer: {}", e))?;

        // Check info hash received from remote peer
        let handshake_decoded: Handshake = deserialize_handshake(&handshake_buf, handshake_len)?;
        if handshake_decoded.info_hash != self.info_hash {
            return Err(anyhow!("invalid handshake received from peer"));
        }

        // Check peer's negotiated protocol extensions (BEP 10, BEP 6)
        self.supports_extensions = handshake_decoded.supports_extensions();
        self.supports_fast = handshake_decoded.supports_fast();

        Ok(())
    }

    /// Sends extension handshake to negotiate ut_metadata support (BEP 10).
    ///
    /// The extension handshake is sent as an extended message (ID 20) with
    /// extension message ID 0, containing a bencoded dictionary of supported extensions.
    ///
    /// # Arguments
    ///
    /// * `advertise_pex` - Whether to also advertise ut_pex. It is left out
    ///   when metadata is being fetched, so PEX messages do not eat into the
    ///   message budget of `read_metadata_piece`.
    pub fn send_extension_handshake(&mut self, advertise_pex: bool) -> Result<()> {
        if !self.supports_extensions {
            return Ok(());
        }

        // Build extension handshake: {m: {ut_metadata: 1}} and, when asked for,
        // {m: {ut_metadata: 1, ut_pex: 2}}
        let mut extensions = HashMap::new();
        extensions.insert("ut_metadata".to_string(), UT_METADATA_ID);
        if advertise_pex {
            extensions.insert("ut_pex".to_string(), UT_PEX_ID);
        }
        let handshake = ExtensionHandshake {
            extensions,
            metadata_size: None,
        };

        let payload_dict = ser::to_bytes(&handshake)?;

        // Extended message format: <msg_id=20><ext_msg_id=0><payload>
        let mut payload = vec![0u8]; // Extension message ID 0 = handshake
        payload.extend(payload_dict);

        let message = Message::new_with_payload(MESSAGE_EXTENDED, payload);
        let encoded = message.serialize()?;

        self.conn
            .write_all(&encoded)
            .map_err(|e| anyhow!("could not send extension handshake: {}", e))?;
        self.conn
            .flush()
            .map_err(|e| anyhow!("could not flush extension handshake: {}", e))?;

        info!("Sent extension handshake to peer {:?}", self.peer.id);
        Ok(())
    }

    /// Reads and parses extension handshake from peer (BEP 10).
    ///
    /// Extracts the peer's ut_metadata extension ID and metadata_size.
    /// Handles other messages (bitfield, have, etc.) that may arrive first.
    pub fn read_extension_handshake(&mut self) -> Result<()> {
        // Limit messages to read to prevent infinite loops
        const MAX_MESSAGES: u32 = 100;

        for _ in 0..MAX_MESSAGES {
            let message = self.read_message()?;

            match message.id {
                MESSAGE_BITFIELD => {
                    self.has_all = false;
                    self.bitfield = message.payload.to_vec();
                    continue;
                }
                MESSAGE_HAVE_ALL if self.supports_fast => {
                    let _ = self.read_have_all(&message);
                    continue;
                }
                MESSAGE_HAVE_NONE if self.supports_fast => {
                    let _ = self.read_have_none(&message);
                    continue;
                }
                MESSAGE_ALLOWED_FAST if self.supports_fast => {
                    let _ = self.read_allowed_fast(&message);
                    continue;
                }
                MESSAGE_SUGGEST_PIECE if self.supports_fast => {
                    let _ = self.read_suggest_piece(&message);
                    continue;
                }
                MESSAGE_HAVE => {
                    let _ = self.read_have(message);
                    continue;
                }
                MESSAGE_CHOKE => {
                    self.read_choke();
                    continue;
                }
                MESSAGE_UNCHOKE => {
                    self.read_unchoke();
                    continue;
                }
                MESSAGE_EXTENDED if !message.payload.is_empty() && message.payload[0] == 0 => {
                    // This is the extension handshake we're looking for
                    return self.parse_extension_handshake(&message.payload);
                }
                MESSAGE_KEEPALIVE => continue,
                _ => {
                    // Ignore other messages and keep waiting for extension handshake
                    // Peers may send various messages before the extension handshake
                    continue;
                }
            }
        }

        Err(anyhow!(
            "no extension handshake received after {} messages",
            MAX_MESSAGES
        ))
    }

    /// Take the peers this peer advertised through PEX (BEP 11).
    ///
    /// The addresses are not dialed here: the download loop merges them with
    /// the swarm it already knows.
    pub fn take_pex_peers(&mut self) -> Vec<Peer> {
        std::mem::take(&mut self.pex_peers)
    }

    /// Parse the peers out of a `ut_pex` message (BEP 11).
    ///
    /// The payload is `<extension id><bencoded dict>`, and the dict is the
    /// peer's to get wrong: anything unreadable yields no peers rather than an
    /// error, because PEX is a hint and no part of the download.
    ///
    /// # Arguments
    ///
    /// * `payload` - The extended message payload.
    pub fn parse_pex_peers(payload: &[u8]) -> Vec<Peer> {
        if payload.first() != Some(&UT_PEX_ID) {
            return Vec::new();
        }
        let Ok(message) = de::from_bytes::<PexMessage>(&payload[1..]) else {
            return Vec::new();
        };
        let Ok((peers, _)) = parse_peers(message.added.into_vec(), true) else {
            return Vec::new();
        };

        peers.into_iter().take(MAX_PEX_PEERS).collect()
    }

    /// Parse the extension handshake payload (BEP 10).
    ///
    /// Extracts the peer's ut_metadata extension ID and metadata_size
    /// from the bencoded dictionary.
    ///
    /// # Arguments
    ///
    /// * `payload` - The extension message payload (first byte is the extension message ID).
    ///
    fn parse_extension_handshake(&mut self, payload: &[u8]) -> Result<()> {
        // Parse bencoded dictionary (skip first byte which is the extension message ID)
        let handshake: ExtensionHandshake = de::from_bytes(&payload[1..])?;

        // Extract ut_metadata extension ID
        if let Some(&id) = handshake.extensions.get("ut_metadata") {
            self.peer_ut_metadata_id = id;
        }

        // Extract metadata size
        if let Some(size) = handshake.metadata_size {
            self.peer_metadata_size = size;
        }

        info!(
            "Peer {:?} ut_metadata={}, metadata_size={}",
            self.peer.id, self.peer_ut_metadata_id, self.peer_metadata_size
        );

        Ok(())
    }

    /// Request a metadata piece from the peer (BEP 9).
    ///
    /// Sends a ut_metadata request message for the specified piece index.
    ///
    /// # Arguments
    ///
    /// * `piece` - The metadata piece index to request.
    ///
    pub fn request_metadata_piece(&mut self, piece: u32) -> Result<()> {
        if self.peer_ut_metadata_id == 0 {
            return Err(anyhow!("peer does not support ut_metadata"));
        }

        let request = MetadataMessage {
            msg_type: METADATA_MSG_REQUEST,
            piece,
            total_size: None,
        };

        let request_bytes = ser::to_bytes(&request)?;

        // Extended message: <msg_id=20><peer's ut_metadata id><bencoded request>
        let mut payload = vec![self.peer_ut_metadata_id];
        payload.extend(request_bytes);

        let message = Message::new_with_payload(MESSAGE_EXTENDED, payload);
        let encoded = message.serialize()?;

        self.conn
            .write_all(&encoded)
            .map_err(|e| anyhow!("could not send metadata request: {}", e))?;
        self.conn
            .flush()
            .map_err(|e| anyhow!("could not flush metadata request: {}", e))?;

        info!(
            "Requested metadata piece {} from peer {:?}",
            piece, self.peer.id
        );
        Ok(())
    }

    /// Reads a metadata piece response from the peer (BEP 9).
    ///
    /// Returns `(piece_index, data, total_size)` on success,
    /// or an error if the peer rejected or the protocol failed.
    /// Handles other messages (HAVE, CHOKE, etc.) that may arrive before the response.
    pub fn read_metadata_piece(&mut self) -> Result<(u32, Vec<u8>, Option<u32>)> {
        const MAX_MESSAGES: u32 = 100;

        for _ in 0..MAX_MESSAGES {
            let message = self.read_message()?;

            match message.id {
                MESSAGE_BITFIELD => {
                    self.bitfield = message.payload.to_vec();
                    continue;
                }
                MESSAGE_HAVE => {
                    let _ = self.read_have(message);
                    continue;
                }
                MESSAGE_CHOKE => {
                    self.read_choke();
                    continue;
                }
                MESSAGE_UNCHOKE => {
                    self.read_unchoke();
                    continue;
                }
                MESSAGE_KEEPALIVE => continue,
                MESSAGE_EXTENDED if !message.payload.is_empty() => {
                    // Check if this is a ut_metadata response (peer uses OUR
                    // advertised ID, UT_METADATA_ID)
                    if message.payload[0] != UT_METADATA_ID {
                        // Extension handshake or other extension message, skip
                        continue;
                    }

                    // Find the end of bencoded dict
                    let dict_end = bencode::value_len(&message.payload[1..]).ok_or_else(|| {
                        anyhow!("invalid metadata response: could not find dict end")
                    })? + 1; // +1 for the offset from payload[1..]

                    // Parse the bencoded header
                    let meta: MetadataMessage = de::from_bytes(&message.payload[1..dict_end])?;

                    if meta.msg_type == METADATA_MSG_REJECT {
                        return Err(anyhow!("metadata request rejected by peer"));
                    }

                    if meta.msg_type != METADATA_MSG_DATA {
                        // Not a data response, continue waiting
                        continue;
                    }

                    // Data follows the bencoded dict
                    let data = message.payload[dict_end..].to_vec();

                    info!(
                        "Received metadata piece {} ({} bytes)",
                        meta.piece,
                        data.len()
                    );
                    return Ok((meta.piece, data, meta.total_size));
                }
                _ => {
                    // Ignore unexpected messages and keep waiting
                    continue;
                }
            }
        }

        Err(anyhow!(
            "no metadata response after {} messages",
            MAX_MESSAGES
        ))
    }

    /// Downloads complete metadata from peer (BEP 9).
    ///
    /// Requests all metadata pieces and assembles them into the complete info dictionary.
    /// When `peer_metadata_size` is 0 (not advertised in the extension handshake),
    /// request piece 0 to discover the total size. Some peers serve metadata without
    /// including the size in the extension handshake.
    pub fn download_metadata(&mut self) -> Result<Vec<u8>> {
        // Piece 0 when it was fetched to learn the size, so it is not asked twice
        let mut probed: Option<Vec<u8>> = None;

        if self.peer_metadata_size == 0 {
            // Probe: request piece 0 to discover the total size
            self.request_metadata_piece(0)?;
            let (received_piece, data, total_size) = self.read_metadata_piece()?;
            if received_piece != 0 {
                return Err(anyhow!("received wrong metadata piece"));
            }
            self.peer_metadata_size = total_size.unwrap_or(data.len() as u32);
            probed = Some(data);
        }

        let size = self.peer_metadata_size;
        if size == 0 || size > MAX_METADATA_SIZE {
            return Err(anyhow!("invalid metadata size from peer: {} bytes", size));
        }

        let num_pieces = size.div_ceil(METADATA_PIECE_SIZE);
        let mut metadata = vec![0u8; size as usize];

        for piece in 0..num_pieces {
            let data = match probed.take() {
                Some(data) => data,
                None => {
                    self.request_metadata_piece(piece)?;
                    let (received_piece, data, _) = self.read_metadata_piece()?;
                    if received_piece != piece {
                        return Err(anyhow!("received wrong metadata piece"));
                    }
                    data
                }
            };

            let offset = (piece * METADATA_PIECE_SIZE) as usize;
            let end = std::cmp::min(offset + data.len(), metadata.len());
            metadata[offset..end].copy_from_slice(&data[..end - offset]);
        }

        info!("Downloaded complete metadata ({} bytes)", metadata.len());
        Ok(metadata)
    }

    /// Reads the first byte of the peer's handshake to determine protocol string length.
    ///
    /// The first byte indicates how many bytes follow for the protocol identifier.
    /// For standard BitTorrent, this should be 19 (length of "BitTorrent protocol").
    ///
    /// # Returns
    ///
    /// Returns the protocol string length as `usize`, or an error if reading fails.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Network read fails
    /// - Received length is 0 (invalid)
    fn read_handshake_len(&mut self) -> Result<usize> {
        // Read 1 byte into buffer
        let mut buf = [0; 1];
        self.conn
            .read_exact(&mut buf)
            .map_err(|e| anyhow!("could not read handshake length from peer: {}", e))?;

        // Get handshake length
        let handshake_len = buf[0] as usize;
        if handshake_len == 0 {
            return Err(anyhow!("invalid handshake length received from peer"));
        }

        Ok(handshake_len)
    }

    /// Reads and parses a message from the peer according to the peer wire protocol.
    ///
    /// Messages have a 4-byte big-endian length prefix, followed by the message ID and payload.
    /// Length 0 indicates a keep-alive message (no ID or payload).
    ///
    /// # Message Format
    ///
    /// ```text
    /// <length: u32><id: u8><payload: [u8]>
    /// ```
    ///
    /// # Returns
    ///
    /// Returns a parsed `Message` struct, or an error if reading/parsing fails.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Network read fails
    /// - Message deserialization fails
    /// - Invalid message format received
    pub fn read_message(&mut self) -> Result<Message> {
        let message_len: usize = self.read_message_len()?;

        // If message length is 0, it's a keep-alive
        if message_len == 0 {
            info!("Receive KEEP_ALIVE from peer {:?}", self.peer.id);
            return Ok(Message::new(MESSAGE_KEEPALIVE));
        }

        // Message length is peer-supplied: reject before the buffer is sized from it
        if message_len > MAX_MESSAGE_SIZE {
            return Err(anyhow!(
                "peer sent an oversized message ({} bytes)",
                message_len
            ));
        }

        // Read message
        let mut message_buf: Vec<u8> = vec![0; message_len];
        self.conn
            .read_exact(&mut message_buf)
            .map_err(|e| anyhow!("could not read message from peer: {}", e))?;

        // Deserialize message
        let message: Message = deserialize_message(&message_buf, message_len)?;

        Ok(message)
    }

    /// Reads the 4-byte length prefix of an incoming message.
    ///
    /// The length prefix indicates the total bytes following (message ID + payload).
    /// Uses big-endian byte order as per BitTorrent specification.
    ///
    /// # Returns
    ///
    /// Returns the message length in bytes, or an error if reading fails.
    ///
    /// # Errors
    ///
    /// Returns an error if network read fails or data cannot be parsed as u32.
    fn read_message_len(&mut self) -> Result<usize> {
        // Read bytes into buffer
        let mut buf = [0u8; 4];
        self.conn
            .read_exact(&mut buf)
            .map_err(|e| anyhow!("could not read message length from peer: {}", e))?;

        // Get message length
        let message_len = u32::from_be_bytes(buf) as usize;

        Ok(message_len)
    }

    /// Processes a CHOKE message from the peer.
    ///
    /// When choked, the peer will not respond to piece requests from this client.
    /// This is part of BitTorrent's flow control mechanism.
    pub fn read_choke(&mut self) {
        info!("Receive MESSAGE_CHOKE from peer {:?}", self.peer.id);
        self.choked = true
    }

    /// Processes an UNCHOKE message from the peer.
    ///
    /// When unchoked, the peer will respond to our piece requests.
    /// This allows the download process to begin or resume.
    pub fn read_unchoke(&mut self) {
        info!("Receive MESSAGE_UNCHOKE from peer {:?}", self.peer.id);
        self.choked = false
    }

    /// Sends an INTERESTED message to the peer.
    ///
    /// Signals that we are interested in downloading pieces from this peer.
    /// Required before sending REQUEST messages.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if message is sent successfully, or an error if network send fails.
    pub fn send_interested(&mut self) -> Result<()> {
        let message: Message = Message::new(MESSAGE_INTERESTED);
        let message_encoded = message.serialize()?;

        info!("Send MESSAGE_INTERESTED to peer {:?}", self.peer.id);

        self.conn
            .write_all(&message_encoded)
            .map_err(|e| anyhow!("could not send MESSAGE_INTERESTED to peer: {}", e))?;

        Ok(())
    }

    /// Sends a NOT INTERESTED message to indicate we don't want to download from this peer.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if message is sent successfully, or an error if network send fails.
    #[allow(dead_code)]
    pub fn send_not_interested(&mut self) -> Result<()> {
        let message: Message = Message::new(MESSAGE_NOT_INTERESTED);
        let message_encoded = message.serialize()?;

        info!("Send MESSAGE_NOT_INTERESTED to peer {:?}", self.peer.id);

        self.conn
            .write_all(&message_encoded)
            .map_err(|e| anyhow!("could not send MESSAGE_NOT_INTERESTED to peer: {}", e))?;

        Ok(())
    }

    /// Sends a HAVE message to notify the peer that we now have a piece.
    ///
    /// This informs other peers in the swarm about our piece availability,
    /// helping with rarest-first piece selection algorithms.
    ///
    /// # Arguments
    ///
    /// * `index` - Zero-based index of the piece we successfully downloaded and verified
    ///
    /// # Message Format
    ///
    /// ```text
    /// <len=0005><id=4><piece index: u32>
    /// ```
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if message is sent successfully, or an error if network send fails.
    pub fn send_have(&mut self, index: u32) -> Result<()> {
        let mut payload: Vec<u8> = vec![];
        payload.write_u32::<BigEndian>(index)?;

        let message: Message = Message::new_with_payload(MESSAGE_HAVE, payload);
        let message_encoded = message.serialize()?;

        info!("Send MESSAGE_HAVE to peer {:?}", self.peer.id);

        self.conn
            .write_all(&message_encoded)
            .map_err(|e| anyhow!("could not send MESSAGE_HAVE to peer: {}", e))?;

        Ok(())
    }

    /// Processes a HAVE message from the peer and updates their bitfield.
    ///
    /// The peer is notifying us that they now have a specific piece available.
    /// We update our record of their piece availability for future download decisions.
    ///
    /// # Arguments
    ///
    /// * `message` - HAVE message containing the piece index in payload
    ///
    /// # Message Format
    ///
    /// ```text
    /// <len=0005><id=4><piece index: u32>
    /// ```
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if the message is processed successfully, or an error if the message format is invalid.
    ///
    /// # Errors
    ///
    /// Returns an error if the message payload doesn't contain exactly 4 bytes for the piece index.
    pub fn read_have(&mut self, message: Message) -> Result<()> {
        info!("Receive MESSAGE_HAVE from peer {:?}", self.peer.id);

        // Check if message id and payload are valid
        if message.id != MESSAGE_HAVE || message.payload.len() != 4 {
            return Err(anyhow!("received invalid MESSAGE_HAVE from peer"));
        }

        // Get piece index
        let mut payload_cursor = Cursor::new(&message.payload);
        let index = payload_cursor.read_u32::<BigEndian>()?;

        // Update bitfield
        self.set_piece(index);

        Ok(())
    }

    /// Processes a HAVE_ALL message from the peer (BEP 6).
    pub fn read_have_all(&mut self, message: &Message) -> Result<()> {
        if message.id != MESSAGE_HAVE_ALL || !message.payload.is_empty() {
            return Err(anyhow!("received invalid MESSAGE_HAVE_ALL from peer"));
        }
        info!("Receive MESSAGE_HAVE_ALL from peer {:?}", self.peer.id);
        self.has_all = true;
        Ok(())
    }

    /// Processes a HAVE_NONE message from the peer (BEP 6).
    pub fn read_have_none(&mut self, message: &Message) -> Result<()> {
        if message.id != MESSAGE_HAVE_NONE || !message.payload.is_empty() {
            return Err(anyhow!("received invalid MESSAGE_HAVE_NONE from peer"));
        }
        info!("Receive MESSAGE_HAVE_NONE from peer {:?}", self.peer.id);
        self.has_all = false;
        self.bitfield.clear();
        Ok(())
    }

    /// Processes an ALLOWED_FAST message from the peer (BEP 6).
    pub fn read_allowed_fast(&mut self, message: &Message) -> Result<()> {
        if message.id != MESSAGE_ALLOWED_FAST || message.payload.len() != 4 {
            return Err(anyhow!("received invalid MESSAGE_ALLOWED_FAST from peer"));
        }
        let index = Cursor::new(&message.payload).read_u32::<BigEndian>()?;
        if self.allowed_fast.len() < MAX_ALLOWED_FAST {
            self.allowed_fast.insert(index);
        }
        debug!(
            "Receive MESSAGE_ALLOWED_FAST for piece {} from peer {:?}",
            index, self.peer.id
        );
        Ok(())
    }

    /// Processes a SUGGEST_PIECE message from the peer (BEP 6).
    pub fn read_suggest_piece(&self, message: &Message) -> Result<()> {
        if message.id != MESSAGE_SUGGEST_PIECE || message.payload.len() != 4 {
            return Err(anyhow!("received invalid MESSAGE_SUGGEST_PIECE from peer"));
        }
        let index = Cursor::new(&message.payload).read_u32::<BigEndian>()?;
        debug!(
            "Receive MESSAGE_SUGGEST_PIECE for piece {} from peer {:?}",
            index, self.peer.id
        );
        Ok(())
    }

    /// Sends a HAVE_NONE message to declare zero available pieces right after
    /// the handshake (BEP 6).
    pub fn send_have_none(&mut self) -> Result<()> {
        let encoded = Message::new(MESSAGE_HAVE_NONE).serialize()?;
        self.conn
            .write_all(&encoded)
            .map_err(|e| anyhow!("could not send MESSAGE_HAVE_NONE to peer: {}", e))?;
        self.conn
            .flush()
            .map_err(|e| anyhow!("could not flush MESSAGE_HAVE_NONE to peer: {}", e))?;
        debug!("Send MESSAGE_HAVE_NONE to peer {:?}", self.peer.id);
        Ok(())
    }

    /// Parses a 12-byte `(index, begin, length)` block descriptor from REQUEST or REJECT_REQUEST.
    pub fn parse_block_request(message: &Message) -> Result<(u32, u32, u32)> {
        if message.payload.len() != 12 {
            return Err(anyhow!("received invalid block request payload from peer"));
        }
        let mut cursor = Cursor::new(&message.payload);
        let index = cursor.read_u32::<BigEndian>()?;
        let begin = cursor.read_u32::<BigEndian>()?;
        let length = cursor.read_u32::<BigEndian>()?;
        Ok((index, begin, length))
    }

    /// Sends a REJECT_REQUEST message to decline a peer's block request (BEP 6).
    pub fn send_reject_request(&mut self, index: u32, begin: u32, length: u32) -> Result<()> {
        let mut payload = Vec::with_capacity(12);
        payload.write_u32::<BigEndian>(index)?;
        payload.write_u32::<BigEndian>(begin)?;
        payload.write_u32::<BigEndian>(length)?;

        let message = Message::new_with_payload(MESSAGE_REJECT_REQUEST, payload);
        let encoded = message.serialize()?;

        self.conn
            .write_all(&encoded)
            .map_err(|e| anyhow!("could not send MESSAGE_REJECT_REQUEST to peer: {}", e))?;
        self.conn
            .flush()
            .map_err(|e| anyhow!("could not flush MESSAGE_REJECT_REQUEST to peer: {}", e))?;

        debug!(
            "Send MESSAGE_REJECT_REQUEST for piece {} [{}:{}] to peer {:?}",
            index,
            begin,
            u64::from(begin) + u64::from(length),
            self.peer.id
        );
        Ok(())
    }

    /// Reads and processes the peer's BITFIELD message containing their piece availability.
    ///
    /// The bitfield is a compact representation showing which pieces the peer has.
    /// This is typically sent immediately after handshake and before other messages.
    ///
    /// # Bitfield Format
    ///
    /// ```text
    /// <len><id=5><bitfield bytes>
    /// ```
    ///
    /// Each byte represents 8 pieces:
    /// - Bit 7 (MSB) = piece index 0
    /// - Bit 6 = piece index 1
    /// - ...
    /// - Bit 0 (LSB) = piece index 7
    ///
    /// Set bits indicate available pieces, clear bits indicate missing pieces.
    /// Unused bits in the final byte are set to zero.
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if bitfield is read and stored successfully, or an error if reading fails.
    ///
    /// # Errors
    ///
    /// Returns an error if the message ID is not BITFIELD or network read fails.
    pub fn read_bitfield(&mut self) -> Result<()> {
        info!("Waiting for MESSAGE_BITFIELD from peer {:?}", self.peer.id);

        // Peers may send extension handshake or other messages before bitfield
        // Keep reading until we get the bitfield
        const MAX_MESSAGES: u32 = 100;
        for _ in 0..MAX_MESSAGES {
            let message: Message = self.read_message()?;

            match message.id {
                MESSAGE_BITFIELD => {
                    // Update bitfield
                    self.has_all = false;
                    self.bitfield = message.payload.to_vec();
                    info!("Receive MESSAGE_BITFIELD from peer {:?}", self.peer.id);
                    return Ok(());
                }
                MESSAGE_HAVE_ALL if self.supports_fast => {
                    self.read_have_all(&message)?;
                    return Ok(());
                }
                MESSAGE_HAVE_NONE if self.supports_fast => {
                    self.read_have_none(&message)?;
                    return Ok(());
                }
                MESSAGE_ALLOWED_FAST if self.supports_fast => {
                    let _ = self.read_allowed_fast(&message);
                    continue;
                }
                MESSAGE_SUGGEST_PIECE if self.supports_fast => {
                    let _ = self.read_suggest_piece(&message);
                    continue;
                }
                MESSAGE_EXTENDED => {
                    // No bitfield in an extended message, but the PEX peers it
                    // may carry are worth collecting while we wait for one
                    let room = MAX_PEX_PEERS.saturating_sub(self.pex_peers.len());
                    if room > 0 {
                        self.pex_peers.extend(
                            Self::parse_pex_peers(&message.payload)
                                .into_iter()
                                .take(room),
                        );
                    }
                    continue;
                }
                MESSAGE_CHOKE => {
                    self.read_choke();
                    continue;
                }
                MESSAGE_UNCHOKE => {
                    self.read_unchoke();
                    continue;
                }
                MESSAGE_HAVE => {
                    let _ = self.read_have(message);
                    continue;
                }
                MESSAGE_KEEPALIVE => {
                    continue;
                }
                _ => {
                    // Ignore other messages and keep waiting for bitfield
                    continue;
                }
            }
        }

        Err(anyhow!(
            "no bitfield received after {} messages",
            MAX_MESSAGES
        ))
    }

    /// Sends a REQUEST message to ask the peer for a specific block of data.
    ///
    /// Pieces are downloaded in smaller blocks (typically 16KB) to allow parallel downloading
    /// and to handle network interruptions gracefully. Multiple REQUESTs can be pipelined.
    ///
    /// # Arguments
    ///
    /// * `index` - Zero-based piece index
    /// * `begin` - Zero-based byte offset within the piece
    /// * `length` - Number of bytes to request (usually 2^14 = 16384)
    ///
    /// # Message Format
    ///
    /// ```text
    /// <len=0013><id=6><index: u32><begin: u32><length: u32>
    /// ```
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if request is sent successfully, or an error if network send fails.
    ///
    /// # Protocol Notes
    ///
    /// - Client must be unchoked and interested to send requests
    /// - Peer must have the requested piece
    /// - Request size should not exceed 2^14 bytes
    pub fn send_request(&mut self, index: u32, begin: u32, length: u32) -> Result<()> {
        let mut payload: Vec<u8> = vec![];
        payload.write_u32::<BigEndian>(index)?;
        payload.write_u32::<BigEndian>(begin)?;
        payload.write_u32::<BigEndian>(length)?;

        let message: Message = Message::new_with_payload(MESSAGE_REQUEST, payload);
        let message_encoded = message.serialize()?;

        info!(
            "Send MESSAGE_REQUEST for piece {:?} [{:?}:{:?}] to peer {:?}",
            index,
            begin,
            begin + length,
            self.peer.id
        );

        self.conn
            .write_all(&message_encoded)
            .map_err(|e| anyhow!("could not send MESSAGE_REQUEST to peer: {}", e))?;

        Ok(())
    }

    /// Sends a CANCEL message to cancel a pending request.
    ///
    /// This is used during endgame mode to prevent duplicate downloads of the same block.
    ///
    /// # Arguments
    ///
    /// * `index` - Zero-based piece index
    /// * `begin` - Zero-based byte offset within the piece
    /// * `length` - Number of bytes to cancel (usually 2^14 = 16384)
    ///
    /// # Message Format
    ///
    /// ```text
    /// <len=0013><id=8><index: u32><begin: u32><length: u32>
    /// ```
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if cancel is sent successfully, or an error if network send fails.
    #[allow(dead_code)]
    pub fn send_cancel(&mut self, index: u32, begin: u32, length: u32) -> Result<()> {
        let mut payload: Vec<u8> = vec![];
        payload.write_u32::<BigEndian>(index)?;
        payload.write_u32::<BigEndian>(begin)?;
        payload.write_u32::<BigEndian>(length)?;

        let message: Message = Message::new_with_payload(MESSAGE_CANCEL, payload);
        let message_encoded = message.serialize()?;

        info!(
            "Send MESSAGE_CANCEL for piece {:?} [{:?}:{:?}] to peer {:?}",
            index,
            begin,
            begin + length,
            self.peer.id
        );

        self.conn
            .write_all(&message_encoded)
            .map_err(|e| anyhow!("could not send MESSAGE_CANCEL to peer: {}", e))?;

        Ok(())
    }

    /// Processes a PIECE message containing requested block data from the peer.
    ///
    /// This is the response to a REQUEST message, containing the actual file data.
    /// The block is copied into the appropriate position in the piece buffer.
    ///
    /// # Arguments
    ///
    /// * `message` - PIECE message with payload containing index, begin, and block data
    /// * `piece_work` - Piece work structure to update with received data
    ///
    /// # Message Format
    ///
    /// ```text
    /// <len><id=7><index: u32><begin: u32><block: [u8]>
    /// ```
    ///
    /// # Returns
    ///
    /// Returns `Ok(())` if the piece block is processed successfully, or an error if validation fails.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Message payload is too short (< 8 bytes)
    /// - Block offset or size doesn't line up with a block of the piece
    ///
    /// # Data Integrity
    ///
    /// The received block is copied directly into the piece buffer at the specified offset.
    /// Integrity verification happens later via SHA-1 hash of the complete piece.
    ///
    /// # Returns
    ///
    /// The number of block bytes newly stored into the piece buffer: 0 for a
    /// block already held, or one left over from an earlier piece on this
    /// connection, which no request of ours could cancel in time.
    pub fn read_piece(&mut self, message: Message, piece_work: &mut PieceWork) -> Result<u32> {
        info!("Receive MESSAGE_PIECE from peer {:?}", self.peer.id);

        // Check if message id and payload are valid
        let payload = &message.payload;
        if message.id != MESSAGE_PIECE || payload.len() < 8 {
            return Err(anyhow!("received invalid MESSAGE_PIECE from peer"));
        }

        // Get piece index
        let mut payload_cursor = Cursor::new(&payload[0..4]);
        let index = payload_cursor.read_u32::<BigEndian>()?;

        // Requests are never cancelled, so a block for a piece this connection
        // already moved on from can still arrive
        if index != piece_work.index {
            return Ok(0);
        }

        // Get byte offset within piece
        let mut payload_cursor = Cursor::new(&payload[4..8]);
        let begin: u32 = payload_cursor.read_u32::<BigEndian>()?;

        // Get piece block
        let block = &payload[8..];

        info!(
            "Download piece {:?} [{:?}:{:?}] from peer {:?}",
            index,
            begin,
            u64::from(begin) + block.len() as u64,
            self.peer.id
        );

        // Both values are the peer's: the piece checks them against its blocks
        piece_work
            .store_block(begin, block)
            .ok_or_else(|| anyhow!("received an invalid block from peer"))
    }
}
