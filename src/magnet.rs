//! # Magnet Link Support
//!
//! This module handles magnet link parsing and metadata fetching from peers.
//! It implements BEP 9 (Extension for Peers to Send Metadata Files) and
//! BEP 10 (Extension Protocol) for fetching torrent metadata without a .torrent file.
//!
//! ## Magnet Link Format
//!
//! ```text
//! magnet:?xt=urn:btih:<info_hash>&dn=<name>&tr=<tracker_url>
//! ```
//!
//! ## Metadata Fetching
//!
//! When using magnet links, the torrent metadata (info dictionary) must be
//! fetched from peers using the ut_metadata extension:
//!
//! 1. **Connect to peers** discovered via trackers
//! 2. **Extension handshake** to negotiate ut_metadata support
//! 3. **Request metadata pieces** from supporting peers
//! 4. **Verify metadata** against the info_hash from the magnet link

use crate::client::*;
use crate::peer::*;

use anyhow::{Result, anyhow};
use crossbeam_channel::unbounded;
use log::{debug, info};
use url::Url;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

// Maximum number of concurrent peer connections for metadata fetching
const MAX_METADATA_PEERS: usize = 20;

/// Parsed magnet link parameters.
pub struct MagnetInfo {
    /// 20-byte SHA-1 hash of the bencoded info dictionary
    pub info_hash: Vec<u8>,
    /// Suggested filename from magnet link
    pub name: String,
    /// Tracker tiers for peer discovery
    pub tiers: Vec<Vec<String>>,
    /// Web seed URLs from `ws=` parameters (BEP 19)
    pub web_seeds: Vec<String>,
}

/// Parse a magnet URI.
///
/// Extracts the info_hash, display name and tracker URLs from the magnet link.
/// The hash is accepted as 40 hex characters or as the 32-character base32
/// form (BEP 9), which some links use.
///
/// # Arguments
///
/// * `uri` - Magnet URI string.
///
pub fn parse_magnet(uri: &str) -> Result<MagnetInfo> {
    let url = Url::parse(uri).map_err(|e| anyhow!("invalid magnet link: {}", e))?;

    if url.scheme() != "magnet" {
        return Err(anyhow!("not a magnet link"));
    }

    let mut info_hash = Vec::new();
    let mut saw_v2 = false;
    let mut name = String::new();
    let mut tiers = Vec::new();
    let mut web_seeds = Vec::new();

    // Parse magnet parameters
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            // Ignore BitTorrent v2 hashes when a v1 `urn:btih:` is also present;
            // only fail after the loop if the magnet is v2-only
            "xt" if value.starts_with("urn:btmh:") => {
                saw_v2 = true;
            }
            "xt" if value.starts_with("urn:btih:") => {
                let hash = &value[9..]; // Skip "urn:btih:"
                let decoded = match hash.len() {
                    40 => hex::decode(hash).map_err(|e| anyhow!("invalid info_hash: {}", e))?,
                    32 => decode_base32_info_hash(hash)?,
                    _ => {
                        return Err(anyhow!(
                            "magnet info_hash must be 40 hex or 32 base32 characters"
                        ));
                    }
                };
                if decoded.len() != 20 {
                    return Err(anyhow!("magnet info_hash must decode to 20 bytes"));
                }
                // Two hashes naming different torrents leave no torrent to pick
                if !info_hash.is_empty() && info_hash != decoded {
                    return Err(anyhow!("magnet link has conflicting info_hash values"));
                }
                info_hash = decoded;
            }
            "dn" => name = value.into_owned(),
            "tr" => tiers.push(vec![value.into_owned()]),
            // Web seed (BEP 19): an HTTP server holding the same files
            "ws" if value.starts_with("http://") || value.starts_with("https://") => {
                web_seeds.push(value.into_owned());
            }
            _ => {}
        }
    }

    if info_hash.is_empty() {
        if saw_v2 {
            return Err(anyhow!(
                "BitTorrent v2 magnets (urn:btmh:) are not supported"
            ));
        }
        return Err(anyhow!("magnet link missing info_hash"));
    }

    Ok(MagnetInfo {
        info_hash,
        name,
        tiers,
        web_seeds,
    })
}

/// Decode a 32-character base32 info hash into its 20 bytes.
///
/// Magnet links carry the hash in the RFC 4648 alphabet, in either case and
/// without the `=` padding, so the alphabet is folded here.
///
/// # Arguments
///
/// * `hash` - 32 base32 characters, `A`-`Z`, `a`-`z` or `2`-`7`.
fn decode_base32_info_hash(hash: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(20);
    let mut buffer: u32 = 0;
    let mut bits = 0;

    for c in hash.chars() {
        let value = match c {
            'A'..='Z' => c as u32 - 'A' as u32,
            'a'..='z' => c as u32 - 'a' as u32,
            '2'..='7' => c as u32 - '2' as u32 + 26,
            _ => return Err(anyhow!("invalid base32 character in info_hash")),
        };

        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((buffer >> bits) as u8);
            // Keep only the bits no byte has taken yet
            buffer &= (1 << bits) - 1;
        }
    }

    Ok(bytes)
}

/// Peers the next metadata attempt dials, marked as tried.
///
/// Only peers no earlier attempt dialed are picked, so a first window made of
/// dead peers does not hide the ones further down. Peers from `newest` on
/// (the ones a retry just discovered) go first; the rest of the untried
/// peers fill the window after them. Empty once every peer has been tried.
///
/// # Arguments
///
/// * `peers` - List of discovered peers.
/// * `tried` - Which peers an earlier attempt dialed; grown to `peers.len()`.
/// * `newest` - Index of the first peer added since the last attempt.
pub fn metadata_window(peers: &[Peer], tried: &mut Vec<bool>, newest: usize) -> Vec<Peer> {
    tried.resize(peers.len(), false);
    let newest = newest.min(peers.len());
    let order = (newest..peers.len()).chain(0..newest);

    let mut window = Vec::with_capacity(MAX_METADATA_PEERS);
    for index in order {
        if window.len() == MAX_METADATA_PEERS {
            break;
        }
        if !tried[index] {
            tried[index] = true;
            window.push(peers[index].clone());
        }
    }
    window
}

/// Fetch torrent metadata from peers using ut_metadata extension (BEP 9).
///
/// Connects to multiple peers in parallel and returns metadata from the first
/// peer that successfully provides it.
///
/// # Arguments
///
/// * `peers` - Peers to dial, all at once (see `metadata_window`).
/// * `peer_id` - 20-byte unique identifier for this client instance.
/// * `info_hash` - 20-byte SHA-1 hash of the bencoded info dictionary.
///
pub fn fetch_metadata_from_peers(
    peers: &[Peer],
    peer_id: &[u8],
    info_hash: &[u8],
) -> Result<Vec<u8>> {
    println!("Fetching metadata from {} peers...", peers.len());

    let (tx, rx) = unbounded::<Vec<u8>>();
    let done = Arc::new(AtomicBool::new(false));

    // Spawn threads for peers in parallel
    for peer in peers.iter().cloned() {
        let tx = tx.clone();
        let done = Arc::clone(&done);
        let peer_id = peer_id.to_vec();
        let info_hash = info_hash.to_vec();

        thread::spawn(move || {
            let peer_addr = format!("{}:{}", peer.ip, peer.port);

            // Check if another thread already succeeded
            if done.load(Ordering::Relaxed) {
                return;
            }

            let Ok(mut client) = Client::new(peer.clone(), peer_id, info_hash) else {
                debug!("[{}] connection failed", peer_addr);
                return;
            };

            // Short timeout during metadata fetching, to fail fast and try the next peer
            let _ = client.set_connection_timeout(5);

            if done.load(Ordering::Relaxed) {
                return;
            }
            match client.handshake_with_peer() {
                Ok(_) if !client.supports_extensions() => {
                    debug!("[{}] no extension support", peer_addr);
                    return;
                }
                Err(e) => {
                    debug!("[{}] handshake failed: {}", peer_addr, e);
                    return;
                }
                Ok(_) => {}
            }

            // Metadata only: no PEX advertised, so PEX traffic does not use up
            // the message budget `read_metadata_piece` allows for answers
            if done.load(Ordering::Relaxed) || client.send_extension_handshake(false).is_err() {
                return;
            }

            if done.load(Ordering::Relaxed) {
                return;
            }
            match client.read_extension_handshake() {
                Err(e) => {
                    debug!("[{}] ext handshake failed: {}", peer_addr, e);
                    return;
                }
                Ok(_) if !client.supports_ut_metadata() => {
                    debug!("[{}] no ut_metadata support", peer_addr);
                    return;
                }
                Ok(_) => {}
            }

            if done.load(Ordering::Relaxed) {
                return;
            }
            match client.download_metadata() {
                Ok(metadata) => {
                    info!("[{}] metadata download successful", peer_addr);
                    // Signal success and send metadata
                    done.store(true, Ordering::Relaxed);
                    let _ = tx.send(metadata);
                }
                Err(e) => {
                    debug!("[{}] metadata download failed: {}", peer_addr, e);
                }
            }
        });
    }

    // Drop our sender so rx.recv() will return when all threads finish
    drop(tx);

    // Wait for first successful result or all threads to fail
    match rx.recv() {
        Ok(metadata) => {
            println!("Metadata received ({} bytes)", metadata.len());
            Ok(metadata)
        }
        Err(_) => Err(anyhow!("could not fetch metadata from any peer")),
    }
}
