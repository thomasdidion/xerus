//! # BitTorrent Worker Thread
//!
//! This module implements the worker thread that manages downloading from a single peer.
//! Each worker handles one peer connection and coordinates piece downloads through channels.
//!
//! ## Worker Architecture
//!
//! - **One worker per peer**: Each peer gets its own thread for concurrent downloads
//! - **Channel-based coordination**: Uses crossbeam channels for work distribution
//! - **Piece pipeline**: Receives work, downloads pieces, verifies integrity, sends results
//!
//! ## Download Process
//!
//! 1. **Connection**: Establish TCP connection and perform BitTorrent handshake
//! 2. **Bitfield Exchange**: Learn which pieces the peer has
//! 3. **Choke Management**: Handle choke/unchoke states for flow control
//! 4. **Piece Requests**: Request blocks in parallel (up to 32 concurrent requests)
//! 5. **Data Assembly**: Collect blocks into complete pieces
//! 6. **Verification**: SHA-1 hash verification against torrent metadata
//! 7. **Result Reporting**: Send completed pieces back via channel
//!
//! ## Error Handling
//!
//! - Connection timeouts and automatic reconnection
//! - Graceful handling of choked peers
//! - Piece verification failures trigger redownload
//!
//! ## Performance Optimizations
//!
//! - Pipelined requests: Send multiple block requests before receiving responses
//! - Block size: 16KB blocks for efficient network usage
//! - Concurrent downloads: Multiple workers download different pieces simultaneously

use crate::client::*;
use crate::message::*;
use crate::peer::*;
use crate::piece::*;

use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use log::{debug, error, info, warn};
use sha1::{Digest, Sha1};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;

// Block requests kept outstanding with a peer
const NB_REQUESTS_MAX: u32 = 32;
// Delay before dialing a peer again, in seconds
const RETRY_DELAY_SECS: u64 = 5;
// Read/write timeout for piece downloads in seconds
const DOWNLOAD_TIMEOUT_SECS: u64 = 30;
// Same, during the endgame: a peer that turns out not to have the piece costs
// seconds instead of a minute, another peer is fetching the same piece
const ENDGAME_TIMEOUT_SECS: u64 = 10;
// No block data within this window (seconds) means an unproductive peer
const NO_DATA_TIMEOUT_SECS: u64 = 60;
// Maximum times a piece can bounce between peers before endgame tries optimistically
const MAX_ENQUEUE_BOUNCES: u32 = 5;
// Pause before re-offering a piece this peer cannot serve
const BOUNCE_BACKOFF: Duration = Duration::from_millis(250);
// Pause after a failed download, so a broken peer cannot spin the work queue
const FAILURE_BACKOFF: Duration = Duration::from_secs(1);
// Consecutive failed downloads, or choked attempts, after which the peer is
// dialed again; also the failed dials in a row after which it is given up on
const MAX_CONSECUTIVE_FAILURES: u32 = 5;
// Pieces failing verification after which the peer is dropped for the run
const MAX_CORRUPT_PIECES: u32 = 3;

// How long a worker waits on an empty work queue before checking whether the
// download has finished
const WORK_POLL: Duration = Duration::from_secs(1);

/// Manages downloading from a single BitTorrent peer.
///
/// Each worker runs in its own thread and handles the complete download lifecycle
/// for one peer, from connection establishment to piece verification.
pub struct Worker {
    /// Information about the remote peer (IP, port, ID)
    peer: Peer,
    /// 20-byte unique identifier for this client instance
    peer_id: Vec<u8>,
    /// 20-byte SHA-1 hash of the torrent's info dictionary
    info_hash: Vec<u8>,
    /// Channel for receiving piece work assignments and returning unassigned work
    work_chan: (Sender<PieceWork>, Receiver<PieceWork>),
    /// Channel for sending completed piece results
    result_chan: (Sender<PieceResult>, Receiver<PieceResult>),
    /// Endgame flag, received-bytes counter and completed pieces, shared with
    /// the download loop
    state: Arc<DownloadState>,
    /// Whether the torrent is private: peer exchange is then off, so the
    /// swarm stays the one the trackers hand out
    private: bool,
}

impl Worker {
    /// Creates a new worker instance for managing downloads from a peer.
    ///
    /// Sets up the worker with peer information and communication channels.
    /// The worker will establish its own connection to the peer when started.
    ///
    /// # Arguments
    ///
    /// * `peer` - Peer information including IP address and port
    /// * `peer_id` - 20-byte unique identifier for this client
    /// * `info_hash` - 20-byte SHA-1 hash of the torrent info dictionary
    /// * `work_chan` - Tuple of (sender, receiver) for piece work coordination
    /// * `result_chan` - Tuple of (sender, receiver) for completed piece results
    /// * `state` - Download state shared with the download loop and the other workers
    /// * `private` - Whether the torrent is private, which rules out PEX
    pub fn new(
        peer: Peer,
        peer_id: Vec<u8>,
        info_hash: Vec<u8>,
        work_chan: (Sender<PieceWork>, Receiver<PieceWork>),
        result_chan: (Sender<PieceResult>, Receiver<PieceResult>),
        state: Arc<DownloadState>,
        private: bool,
    ) -> Worker {
        Worker {
            peer,
            peer_id,
            info_hash,
            work_chan,
            result_chan,
            state,
            private,
        }
    }

    /// Start worker.
    ///
    /// Runs until the download finishes, done or failed, or until the peer is
    /// given up on: it cannot be dialed, or it sent corrupt pieces.
    pub fn start_download(&self) {
        // A peer that fails is left alone for a while and dialed again; one that
        // cannot be reached several times in a row gives its slot back
        let mut dial_failures = 0;
        while !self.state.finished.load(Ordering::Relaxed) {
            if dial_failures >= MAX_CONSECUTIVE_FAILURES {
                debug!("Giving up on unreachable peer {:?}", self.peer.id);
                return;
            }
            let mut client = match Client::new(
                self.peer.clone(),
                self.peer_id.clone(),
                self.info_hash.clone(),
            ) {
                Ok(client) => client,
                Err(e) => {
                    debug!("Could not connect to peer {:?}: {}", self.peer.id, e);
                    dial_failures += 1;
                    thread::sleep(Duration::from_secs(RETRY_DELAY_SECS));
                    continue;
                }
            };

            if !self.connect(&mut client) {
                dial_failures += 1;
                thread::sleep(Duration::from_secs(RETRY_DELAY_SECS));
                continue;
            }
            dial_failures = 0;

            if !self.download_pieces(&mut client) {
                return;
            }
        }
    }

    /// Hand this peer the handshake, the bitfield read and our interest.
    ///
    /// # Arguments
    ///
    /// * `client` - A client connected to the peer.
    ///
    /// # Returns
    ///
    /// Returns `true` when the peer is ready to be asked for pieces. A failure
    /// is not retried here: `start_download` dials the peer again.
    fn connect(&self, client: &mut Client) -> bool {
        // Store peer id for logging
        let pid = self.peer.id;

        debug!("Attempting to connect to peer {:?}", pid);
        if let Err(e) = client.handshake_with_peer() {
            debug!("Handshake failed with peer {:?}: {}", pid, e);
            return false;
        }

        // BEP 6 requires declaring initial availability immediately after the
        // handshake when both peers support the fast extension
        if client.supports_fast() {
            if let Err(e) = client.send_have_none() {
                debug!("Sending HAVE_NONE failed with peer {:?}: {}", pid, e);
                return false;
            }
        }

        // Ask for PEX peers before the bitfield, so the ones that come along
        // with it are already in hand. A private torrent keeps its swarm to
        // what the trackers handed out
        if !self.private && client.supports_extensions() {
            if let Err(e) = client.send_extension_handshake(true) {
                debug!("Extension handshake failed with peer {:?}: {}", pid, e);
                return false;
            }
        }

        if let Err(e) = client.read_bitfield() {
            debug!("Reading bitfield failed from peer {:?}: {}", pid, e);
            return false;
        }

        // PEX messages that arrived before the bitfield, unless the torrent is
        // private and unsolicited PEX is to be ignored
        if !self.private {
            let pex_peers = client.take_pex_peers();
            if !pex_peers.is_empty() {
                debug!("{} peer(s) from PEX on peer {:?}", pex_peers.len(), pid);
                self.state.push_pex_peers(pex_peers);
            }
        }

        // Connections start choked per BEP 3; stay choked because this client
        // does not serve piece requests, and only express interest in downloading
        client.send_interested().is_ok()
    }

    /// Download pieces from this peer until the download finishes.
    ///
    /// # Arguments
    ///
    /// * `client` - A client connected to the peer.
    ///
    /// # Returns
    ///
    /// Returns `true` when the peer should be dialed again.
    fn download_pieces(&self, client: &mut Client) -> bool {
        // Store peer id for logging
        let pid = self.peer.id;

        // Consecutive failed downloads from this peer
        let mut failures: u32 = 0;
        // Consecutive attempts the peer had us choked instead of failing
        let mut chokes: u32 = 0;
        // Pieces from this peer that failed their SHA-1 check
        let mut corrupt: u32 = 0;

        loop {
            // Receive a piece from work channel, looking up now and then to
            // stop once the download is over
            let mut piece_work: PieceWork = match self.work_chan.1.recv_timeout(WORK_POLL) {
                Ok(piece_work) => piece_work,
                Err(RecvTimeoutError::Timeout) => {
                    if self.state.finished.load(Ordering::Relaxed) {
                        info!("Worker exiting: download finished");
                        return false;
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    info!("Worker exiting: work channel closed");
                    return false;
                }
            };
            if self.state.finished.load(Ordering::Relaxed) {
                info!("Worker exiting: download finished");
                return false;
            }

            // A copy of a piece another worker already delivered: requeues and
            // the endgame hand pieces out more than once, drop the stale ones
            if self.state.is_completed(piece_work.index) {
                continue;
            }

            // Check if remote peer has piece
            if !client.has_piece(piece_work.index) {
                let endgame = self.state.endgame.load(Ordering::Relaxed);
                if endgame && piece_work.bounces >= MAX_ENQUEUE_BOUNCES {
                    // Bounced enough in endgame: attempt optimistically, the peer
                    // may have acquired the piece since its bitfield was last sent
                } else {
                    if endgame {
                        piece_work.bounces += 1;
                    }
                    // Pause before re-offering: without it, peers that lack the
                    // piece trade it back and forth as fast as this loop runs
                    thread::sleep(BOUNCE_BACKOFF);
                    if self.work_chan.0.send(piece_work).is_err() {
                        error!("Error: could not send piece to channel");
                        return false;
                    }
                    continue;
                }
            }

            // Download piece
            if self.download_piece(client, &mut piece_work).is_err() {
                debug!(
                    "Download failed for piece {}, re-enqueuing",
                    piece_work.index
                );
                piece_work.reset();
                if self.work_chan.0.send(piece_work).is_err() {
                    error!("Error: could not send piece to channel");
                    return false;
                }
                // A peer that choked us is holding its upload slots back, not
                // failing: it stays, and the piece goes to another peer
                if client.is_choked() {
                    // Choked attempts that delivered nothing still add up: a peer
                    // that is awake but never serves is dialed again instead of
                    // taking pieces it cannot serve for the rest of the run
                    chokes += 1;
                    if chokes >= MAX_CONSECUTIVE_FAILURES {
                        warn!(
                            "Peer {:?} kept us choked {} times in a row, reconnecting",
                            pid, chokes
                        );
                        return true;
                    }
                    thread::sleep(BOUNCE_BACKOFF);
                    continue;
                }
                failures += 1;
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    warn!(
                        "Peer {:?} failed {} times in a row, reconnecting",
                        pid, failures
                    );
                    return true;
                }
                thread::sleep(FAILURE_BACKOFF);
                continue;
            }
            chokes = 0;

            // Verify piece integrity
            if self.verify_piece_integrity(&mut piece_work).is_err() {
                piece_work.reset();
                // Resend piece to work channel
                if self.work_chan.0.send(piece_work).is_err() {
                    error!("Error: could not send piece to channel");
                    return false;
                }
                // Bytes still flow, so no timer notices a peer serving garbage:
                // count it here, and drop the peer for good, as redialing it
                // only buys more of the same data
                corrupt += 1;
                if corrupt >= MAX_CORRUPT_PIECES {
                    warn!(
                        "Peer {:?} sent {} pieces that failed verification, dropping it",
                        pid, corrupt
                    );
                    return false;
                }
                continue;
            }
            failures = 0;

            // Notify peer that piece was downloaded
            if client.send_have(piece_work.index).is_err() {
                error!("Error: could not notify peer that piece was downloaded");
            }

            // Send piece to result channel
            let piece_result =
                PieceResult::new(piece_work.index, piece_work.length, piece_work.data);
            if self.result_chan.0.send(piece_result).is_err() {
                error!("Error: could not send piece to channel");
                return false;
            }
        }
    }

    /// Download a torrent piece.
    ///
    /// # Arguments
    ///
    /// * `client` - A client connected to a remote peer.
    /// * `piece_work` - A piece to download.
    ///
    fn download_piece(&self, client: &mut Client, piece_work: &mut PieceWork) -> Result<()> {
        // Endgame attempts are cheap: a peer that turns out not to have the piece
        // must be abandoned in seconds, another peer is fetching the same piece
        let endgame = self.state.endgame.load(Ordering::Relaxed);
        let timeout = if endgame {
            ENDGAME_TIMEOUT_SECS
        } else {
            DOWNLOAD_TIMEOUT_SECS
        };
        client.set_connection_timeout(timeout)?;

        piece_work.start_attempt();

        // Track when real piece data last arrived, to shed unproductive peers
        let no_data_timeout = if endgame {
            ENDGAME_TIMEOUT_SECS
        } else {
            NO_DATA_TIMEOUT_SECS
        };
        let mut last_progress = Instant::now();

        // Download torrent piece
        while piece_work.downloaded < piece_work.length {
            // Abandon this peer if no real data has arrived in a while; the
            // caller re-enqueues the piece so another peer can try it
            if last_progress.elapsed() > Duration::from_secs(no_data_timeout) {
                debug!(
                    "No piece data from peer for {}s, abandoning peer",
                    no_data_timeout
                );
                return Err(anyhow!("no piece data received from peer"));
            }
            // Request blocks when unchoked, or when this piece is allowed-fast (BEP 6)
            if !client.is_choked() || client.is_allowed_fast(piece_work.index) {
                while piece_work.requests < NB_REQUESTS_MAX {
                    let Some((begin, block_size)) = piece_work.next_request() else {
                        break;
                    };

                    // Send request for a block
                    client.send_request(piece_work.index, begin, block_size)?;
                }
            }

            // Listen peer
            let message: Message = client.read_message()?;

            // Parse message
            match message.id {
                MESSAGE_CHOKE => {
                    client.read_choke();
                    if !client.supports_fast() {
                        piece_work.release_requests();
                    }
                    warn!("Peer choked us, waiting for unchoke...");
                }
                MESSAGE_UNCHOKE => {
                    client.read_unchoke();
                    info!("Peer unchoked us, resuming downloads");
                }
                MESSAGE_HAVE => client.read_have(message)?,
                MESSAGE_HAVE_ALL if client.supports_fast() => {
                    client.read_have_all(&message)?;
                }
                MESSAGE_HAVE_NONE if client.supports_fast() => {
                    client.read_have_none(&message)?;
                    return Err(anyhow!("peer has no pieces"));
                }
                MESSAGE_ALLOWED_FAST if client.supports_fast() => {
                    client.read_allowed_fast(&message)?;
                }
                MESSAGE_SUGGEST_PIECE if client.supports_fast() => {
                    client.read_suggest_piece(&message)?;
                }
                MESSAGE_REJECT_REQUEST if client.supports_fast() => {
                    let (index, _begin, _length) = Client::parse_block_request(&message)?;
                    if index == piece_work.index && piece_work.requests > 0 {
                        return Err(anyhow!("peer rejected block request for piece {}", index));
                    }
                }
                MESSAGE_REQUEST if client.supports_fast() => {
                    let (index, begin, length) = Client::parse_block_request(&message)?;
                    client.send_reject_request(index, begin, length)?;
                }
                MESSAGE_PIECE => {
                    let received = client.read_piece(message, piece_work)?;
                    // Duplicates and leftovers say nothing about this attempt
                    if received > 0 {
                        // Block data arrived; report it to the download loop
                        self.state
                            .received_bytes
                            .fetch_add(u64::from(received), Ordering::Relaxed);
                        // Real block data arrived; reset the liveness timer
                        last_progress = Instant::now();
                    }
                }
                MESSAGE_KEEPALIVE => {
                    // Handle keep-alive message
                    info!("Received keep-alive from peer");
                }
                MESSAGE_EXTENDED => {
                    // PEX (BEP 11): more peers for the swarm. Receive-only here,
                    // and off entirely on a private torrent
                    if !self.private && message.payload.first() == Some(&UT_PEX_ID) {
                        let peers = Client::parse_pex_peers(&message.payload);
                        if !peers.is_empty() {
                            debug!(
                                "{} peer(s) from PEX on peer {:?}",
                                peers.len(),
                                self.peer.id
                            );
                            self.state.push_pex_peers(peers);
                        }
                    }
                }
                _ => info!("received unknown message from peer"),
            }
        }

        info!("Successfully downloaded piece {:?}", piece_work.index);

        Ok(())
    }

    /// Verify the integrity of a downloaded torrent piece.
    ///
    /// # Arguments
    ///
    /// * `piece_work` - A piece to download.
    ///
    fn verify_piece_integrity(&self, piece_work: &mut PieceWork) -> Result<()> {
        // Hash the piece and compare it to the one from the torrent file
        if Sha1::digest(&piece_work.data).as_slice() != piece_work.hash.as_slice() {
            return Err(anyhow!(
                "could not verify integrity of piece downloaded from peer"
            ));
        }

        info!(
            "Successfully verified integrity of piece {:?}",
            piece_work.index
        );

        Ok(())
    }
}
