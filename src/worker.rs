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
//! 4. **Piece Requests**: Request blocks in parallel (up to 5 concurrent requests)
//! 5. **Data Assembly**: Collect blocks into complete pieces
//! 6. **Verification**: SHA-1 hash verification against torrent metadata
//! 7. **Result Reporting**: Send completed pieces back via channel
//!
//! ## Error Handling
//!
//! - Connection timeouts and automatic reconnection
//! - Retry logic for handshake and bitfield reading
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

use anyhow::{anyhow, Result};
use boring::sha::Sha1;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

// Maximum number of concurrent block requests per peer
const NB_REQUESTS_MAX: u32 = 5;
// Maximum number of handshake/bitfield retry attempts
const MAX_RETRIES: u32 = 3;
// Delay between retry attempts in seconds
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

// Standard block size for piece downloads (16KB)
const BLOCK_SIZE_MAX: u32 = 16384;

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
    ///
    /// # Returns
    ///
    /// Returns a `Result<Worker>` with the configured worker instance.
    pub fn new(
        peer: Peer,
        peer_id: Vec<u8>,
        info_hash: Vec<u8>,
        work_chan: (Sender<PieceWork>, Receiver<PieceWork>),
        result_chan: (Sender<PieceResult>, Receiver<PieceResult>),
        state: Arc<DownloadState>,
    ) -> Result<Worker> {
        // Create a new worker
        let worker = Worker {
            peer,
            peer_id,
            info_hash,
            work_chan,
            result_chan,
            state,
        };

        Ok(worker)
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
    /// Returns `true` when the peer is ready to be asked for pieces.
    fn connect(&self, client: &mut Client) -> bool {
        // Store peer id for logging
        let pid = self.peer.id;

        // Handshake with peer with retry logic
        let mut retry_count = 0;

        debug!("Attempting to connect to peer {:?}", pid);
        while retry_count < MAX_RETRIES {
            match client.handshake_with_peer() {
                Ok(_) => {
                    debug!("Successfully connected to peer {:?}", pid);
                    break; // Success, exit retry loop
                }
                Err(e) => {
                    retry_count += 1;
                    if retry_count < MAX_RETRIES {
                        debug!(
                            "Handshake failed (attempt {}/{}), retrying in {} seconds: {}",
                            retry_count, MAX_RETRIES, RETRY_DELAY_SECS, e
                        );
                        thread::sleep(Duration::from_secs(RETRY_DELAY_SECS));

                        // Try to reconnect before retrying
                        if let Err(connect_err) = client.reconnect() {
                            debug!("Reconnection failed: {}", connect_err);
                            continue;
                        }
                    } else {
                        debug!(
                            "Max handshake retries ({}) exceeded for peer {:?}: {}",
                            MAX_RETRIES, pid, e
                        );
                        return false;
                    }
                }
            }
        }

        // Read bitfield from peer with retry logic
        let mut retry_count = 0;
        while retry_count < MAX_RETRIES {
            match client.read_bitfield() {
                Ok(_) => break, // Success, exit retry loop
                Err(e) => {
                    retry_count += 1;
                    if retry_count < MAX_RETRIES {
                        debug!(
                            "Reading bitfield failed (attempt {}/{}), retrying in {} seconds: {}",
                            retry_count, MAX_RETRIES, RETRY_DELAY_SECS, e
                        );
                        thread::sleep(Duration::from_secs(RETRY_DELAY_SECS));

                        // Try to reconnect before retrying
                        if let Err(connect_err) = client.reconnect() {
                            debug!("Reconnection failed: {}", connect_err);
                            continue;
                        }
                    } else {
                        debug!(
                            "Max bitfield read retries ({}) exceeded for peer {:?}: {}",
                            MAX_RETRIES, pid, e
                        );
                        return false;
                    }
                }
            }
        }

        // Send unchoke
        if client.send_unchoke().is_err() {
            return false;
        }

        // Send interested
        if client.send_interested().is_err() {
            return false;
        }

        true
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

        // Start the attempt from a clean piece: the block buffer is dropped and
        // allocated again here, so a piece in the queue costs no memory
        piece_work.reset();
        piece_work.buffer();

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
            // If client is unchoked by peer
            if !client.is_choked() {
                while piece_work.requests < NB_REQUESTS_MAX
                    && piece_work.requested < piece_work.length
                {
                    // Get block size to request
                    let mut block_size = BLOCK_SIZE_MAX;
                    let remaining = piece_work.length - piece_work.requested;
                    if remaining < BLOCK_SIZE_MAX {
                        block_size = remaining;
                    }

                    // Send request for a block
                    client.send_request(piece_work.index, piece_work.requested, block_size)?;

                    // Update number of requests sent
                    piece_work.requests += 1;

                    // Update size of requested data
                    piece_work.requested += block_size;
                }
            }

            // Listen peer
            let message: Message = client.read_message()?;

            // Parse message
            match message.id {
                MESSAGE_CHOKE => {
                    client.read_choke();
                    warn!("Peer choked us, waiting for unchoke...");
                }
                MESSAGE_UNCHOKE => {
                    client.read_unchoke();
                    info!("Peer unchoked us, resuming downloads");
                }
                MESSAGE_HAVE => client.read_have(message)?,
                MESSAGE_PIECE => {
                    let received = client.read_piece(message, piece_work)?;
                    // Block data arrived; report it to the download loop
                    self.state
                        .received_bytes
                        .fetch_add(u64::from(received), Ordering::Relaxed);
                    // Real block data arrived; reset the liveness timer
                    last_progress = Instant::now();
                }
                MESSAGE_KEEPALIVE => {
                    // Handle keep-alive message
                    info!("Received keep-alive from peer");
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
        // Hash piece data
        let mut hasher = Sha1::new();
        hasher.update(&piece_work.data);

        // Read hash digest
        let hash = hasher.finish().to_vec();

        // Compare hashes
        if hash != piece_work.hash {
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
