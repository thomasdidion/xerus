//! # BitTorrent Piece Management
//!
//! This module defines structures for managing piece downloads in the BitTorrent protocol.
//! Pieces are verification units of the torrent data, typically 256KB-1MB in size.
//! They are downloaded in smaller blocks (16KB) for efficiency.
//!
//! ## Piece Download Process
//!
//! 1. **PieceWork**: Tracks the download state of a single piece
//! 2. **PieceResult**: Represents a completed piece ready for verification
//! 3. **Block Requests**: Pieces are downloaded in smaller blocks (16KB) for efficiency
//!
//! ## Piece Verification
//!
//! Each piece has a SHA-1 hash stored in the torrent metadata. After download,
//! the piece data is hashed and compared to ensure integrity.
//!
//! ## Download State Tracking
//!
//! PieceWork maintains:
//! - Which blocks have been received, and the next one to request
//! - Number of block requests outstanding
//! - Total bytes downloaded
//! - Piece data buffer for assembly
//!
//! DownloadState holds what the download loop and every worker share: the
//! endgame flag, the received-bytes counter and which pieces are done.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Size of the blocks a piece is requested in.
pub const BLOCK_SIZE_MAX: u32 = 16384;

/// Tracks the download progress and state of a single piece.
///
/// Manages the lifecycle of downloading one piece from multiple peers,
/// including block requests, data assembly, and progress tracking.
#[derive(Default, Debug, Clone)]
pub struct PieceWork {
    /// Zero-based index of this piece in the torrent
    pub index: u32,
    /// SHA-1 hash of the piece for verification (20 bytes)
    pub hash: Vec<u8>,
    /// Total length of the piece in bytes
    pub length: u32,
    /// Buffer holding the downloaded blocks, allocated when the piece is claimed
    pub data: Vec<u8>,
    /// Which blocks have arrived, allocated when an attempt starts
    received: Vec<bool>,
    /// Block the next request looks from
    next_block: usize,
    /// Number of block requests outstanding for this piece
    pub requests: u32,
    /// Total bytes successfully downloaded and stored
    pub downloaded: u32,
    /// Number of times this piece was re-enqueued during the endgame due to
    /// missing from peer bitfield
    pub bounces: u32,
}

/// Represents a completed piece that has been fully downloaded.
///
/// Contains the piece data and metadata, ready for hash verification
/// and writing to the output file.
#[derive(Default, Debug, Clone)]
pub struct PieceResult {
    /// Zero-based index of this piece in the torrent
    pub index: u32,
    /// Total length of the piece in bytes
    pub length: u32,
    /// Complete piece data buffer
    pub data: Vec<u8>,
}

impl PieceWork {
    /// Creates a new PieceWork instance for downloading a piece.
    ///
    /// Initializes the piece data buffer with the correct size and sets up
    /// tracking counters for download progress.
    ///
    /// # Arguments
    ///
    /// * `index` - Zero-based piece index in the torrent
    /// * `hash` - SHA-1 hash bytes for piece verification
    /// * `length` - Total size of the piece in bytes
    ///
    /// # Returns
    ///
    /// A new `PieceWork` instance ready for download coordination.
    pub fn new(index: u32, hash: Vec<u8>, length: u32) -> PieceWork {
        PieceWork {
            index,
            hash,
            length,
            data: Vec::new(),
            received: Vec::new(),
            next_block: 0,
            requests: 0,
            downloaded: 0,
            bounces: 0,
        }
    }

    /// Return to a clean piece, dropping every block received.
    ///
    /// The block buffer is released here and allocated again when a block
    /// arrives, so a piece waiting in the work queue, or bouncing between
    /// peers, holds no memory of its own. The bounce count is kept, as it
    /// spans every peer the piece goes through.
    pub fn reset(&mut self) {
        self.requests = 0;
        self.downloaded = 0;
        self.data = Vec::new();
        self.received = Vec::new();
        self.next_block = 0;
    }

    /// Set up a download attempt, with no blocks received.
    pub fn start_attempt(&mut self) {
        self.reset();
        self.received = vec![false; self.length.div_ceil(BLOCK_SIZE_MAX) as usize];
    }

    /// Claim the next block to request, as its offset and length.
    ///
    /// Returns `None` when every block is requested or received.
    pub fn next_request(&mut self) -> Option<(u32, u32)> {
        let skipped = self.received[self.next_block..]
            .iter()
            .position(|got| !got)?;
        let slot = self.next_block + skipped;
        self.next_block = slot + 1;
        self.requests += 1;
        let begin = slot as u32 * BLOCK_SIZE_MAX;
        Some((begin, BLOCK_SIZE_MAX.min(self.length - begin)))
    }

    /// Give up on the outstanding requests, so they are asked for again.
    ///
    /// A peer may drop what it had queued when it chokes us, and nothing else
    /// would ever tell us those blocks are not coming.
    pub fn release_requests(&mut self) {
        self.next_block = 0;
        self.requests = 0;
    }

    /// Store a block received from a peer.
    ///
    /// A block that was released and arrives after all is still taken: the
    /// final hash vouches for it.
    ///
    /// Returns the bytes newly stored, 0 for a block already held, or `None`
    /// when it does not line up with a block of this piece.
    pub fn store_block(&mut self, begin: u32, block: &[u8]) -> Option<u32> {
        if !begin.is_multiple_of(BLOCK_SIZE_MAX) {
            return None;
        }
        let slot = (begin / BLOCK_SIZE_MAX) as usize;
        let already_held = *self.received.get(slot)?;
        let block_len = BLOCK_SIZE_MAX.min(self.length - begin);
        if block.len() != block_len as usize {
            return None;
        }
        if already_held {
            return Some(0);
        }
        // A released request can still deliver, with nothing left to count
        // it against
        self.requests = self.requests.saturating_sub(1);

        if self.data.len() != self.length as usize {
            self.data = vec![0; self.length as usize];
        }
        let start = begin as usize;
        self.data[start..start + block.len()].copy_from_slice(block);
        self.received[slot] = true;
        self.downloaded += block_len;
        Some(block_len)
    }
}

/// Download progress shared between the download loop and its workers.
pub struct DownloadState {
    /// Set once few pieces remain, so workers attempt pieces a peer's stale
    /// bitfield does not advertise
    pub endgame: AtomicBool,
    /// Block bytes received across all workers, read by the download loop to
    /// tell a slow swarm from a dead one
    pub received_bytes: AtomicU64,
    /// Set once the download loop returns, done or failed: the work queue is
    /// never closed, so this is what tells workers to hang up and exit
    pub finished: AtomicBool,
    /// Pieces verified and stored, indexed by piece number
    completed: Box<[AtomicBool]>,
}

impl DownloadState {
    /// State for a download of `nb_pieces` pieces, none of them completed.
    pub fn new(nb_pieces: usize) -> Self {
        DownloadState {
            endgame: AtomicBool::new(false),
            received_bytes: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            completed: (0..nb_pieces).map(|_| AtomicBool::new(false)).collect(),
        }
    }

    /// Whether piece `index` is already verified and stored.
    pub fn is_completed(&self, index: u32) -> bool {
        self.completed
            .get(index as usize)
            .is_some_and(|done| done.load(Ordering::Relaxed))
    }

    /// Mark piece `index` as verified and stored.
    ///
    /// Only the download loop marks pieces, so a duplicate is caught by
    /// `is_completed` before it gets here.
    pub fn mark_completed(&self, index: u32) {
        if let Some(done) = self.completed.get(index as usize) {
            done.store(true, Ordering::Relaxed);
        }
    }

    /// Mark piece `index` as missing again, so it is fetched once more.
    ///
    /// A piece read from a finished file that turns out not to hash is kept
    /// nowhere the download can trust, and the file holding it is written
    /// again.
    pub fn clear_completed(&self, index: u32) {
        if let Some(done) = self.completed.get(index as usize) {
            done.store(false, Ordering::Relaxed);
        }
    }
}

impl PieceResult {
    /// Creates a new PieceResult from completed download data.
    ///
    /// Used when a piece has been fully assembled and is ready for
    /// verification and storage.
    ///
    /// # Arguments
    ///
    /// * `index` - Zero-based piece index in the torrent
    /// * `length` - Total size of the piece in bytes
    /// * `data` - Complete piece data buffer
    ///
    /// # Returns
    ///
    /// A new `PieceResult` instance containing the piece data.
    pub fn new(index: u32, length: u32, data: Vec<u8>) -> PieceResult {
        PieceResult {
            index,
            length,
            data,
        }
    }
}
