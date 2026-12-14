//! # BitTorrent Torrent Management
//!
//! This module handles torrent file and magnet link parsing, tracker communication,
//! and download coordination. It implements the core BitTorrent protocol logic for
//! managing the download process from torrent metadata to completed files.
//!
//! ## Supported Inputs
//!
//! - **Torrent files**: Bencoded `.torrent` files with full metadata
//! - **Magnet links**: URI with info_hash, fetches metadata from peers (BEP 9, BEP 10)
//!
//! ## Download Coordination
//!
//! The Torrent struct coordinates the entire download process:
//!
//! 1. **Parse input** (torrent file or magnet link)
//! 2. **Contact tracker** to discover peers
//! 3. **Fetch metadata** from peers (magnet links only)
//! 4. **Create worker threads** for each peer
//! 5. **Distribute piece work** via channels
//! 6. **Collect results** and assemble the final file
//!
//! ## Multi-threading Architecture
//!
//! - **Main thread**: Coordinates overall download process
//! - **Worker threads**: One per peer, handle piece downloads
//! - **Channels**: Crossbeam channels for work distribution and result collection
//! - **Progress bar**: Indicatif progress bar for user feedback

use crate::bencode;
use crate::dht;
use crate::dht::Dht;
use crate::magnet;
use crate::peer::*;
use crate::piece::*;
use crate::tracker;
use crate::worker::*;

use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded, unbounded};
use indicatif::{ProgressBar, ProgressStyle};
use log::{info, warn};
use rand::RngExt;
use rand::distr::Alphanumeric;
use rand::seq::SliceRandom;
use serde::Deserialize;
use serde_bencode::de;
use serde_bytes::ByteBuf;
use sha1::{Digest, Sha1};

use std::collections::HashSet;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// Default port for BitTorrent client connections
const PORT: u16 = 6881;
// Tracker peers enough to start without a DHT lookup: the lookup costs up to
// DHT_LOOKUP_TIMEOUT, and the download still asks the DHT once peers go quiet
const ENOUGH_TRACKER_PEERS: usize = 30;
// Pieces remaining when the endgame starts
const ENDGAME_PIECES: usize = 5;
// Window the download loop waits on the piece channel before checking progress
const STALL_WINDOW: Duration = Duration::from_secs(60);
// Consecutive empty 60s windows tolerated before aborting a download
const MAX_CONSECUTIVE_STALLS: u32 = 3;
// Consecutive 60s windows with no completed piece before a download is given up
// on: data can keep trickling in from attempts that never finish
const MAX_PIECE_STALLS: u32 = 10;
// How often the DHT is asked for new peers: the swarm a long download started
// with thins out without any window ever going silent
const PEER_REFILL_INTERVAL: Duration = Duration::from_secs(5 * 60);
// Size of SHA-1 hash in bytes
const SHA1_HASH_SIZE: usize = 20;
// Largest piece length accepted; real torrents stay at or below 16 MiB
const MAX_PIECE_LENGTH: u32 = 16 * 1024 * 1024;
// Largest .torrent file accepted before decoding bencode
const MAX_TORRENT_SIZE: u64 = 16 * 1024 * 1024;
// Maximum number of pieces accepted in a torrent
const MAX_PIECES: usize = 1_048_576;
// Maximum number of files accepted in a multi-file torrent
const MAX_FILES: usize = 100_000;
// Worker threads running at once, one per peer: refills stop here
const MAX_WORKERS: usize = 200;

/// Represents a BitTorrent torrent and manages the download process.
///
/// File entry for multi-file torrents.
#[derive(Default, Clone, Debug)]
pub struct FileInfo {
    /// Size of this file in bytes
    pub length: u64,
    /// Path components for this file (e.g., ["dir", "subdir", "file.txt"])
    pub path: Vec<String>,
}

/// Clean a single path component, rejecting anything that could escape the
/// destination directory.
///
/// Separators and control characters are replaced, and empty, "." and ".."
/// components are refused because a torrent's file list is
/// attacker-controlled metadata: a newline or a terminal escape in a name
/// must not reach the filesystem or the terminal.
///
/// # Arguments
///
/// * `component` - One path component from a torrent's file list.
pub fn safe_component(component: &str) -> Option<String> {
    let cleaned: String = component
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.trim().is_empty() || cleaned == "." || cleaned == ".." {
        return None;
    }
    Some(cleaned)
}

/// Contains all metadata from the torrent file and coordinates the download
/// from peer discovery through file assembly.
#[derive(Default, Clone)]
pub struct Torrent {
    /// Tracker tiers for peer discovery (each tier is a list of URLs)
    tiers: Vec<Vec<String>>,
    /// 20-byte SHA-1 hash of the bencoded info dictionary
    info_hash: Vec<u8>,
    /// Vector of 20-byte SHA-1 hashes, one for each piece
    pieces_hashes: Vec<Vec<u8>>,
    /// Size of each piece in bytes (except possibly the last)
    piece_length: u32,
    /// Total size of all files in bytes
    length: u64,
    /// Suggested filename from torrent metadata
    name: String,
    /// 20-byte unique identifier for this client instance
    peer_id: Vec<u8>,
    /// List of discovered peers available for downloading
    peers: Vec<Peer>,
    /// File list for multi-file torrents (empty for single-file)
    files: Vec<FileInfo>,
    /// Directory the finished download and its partial file live in
    output_dir: PathBuf,
    /// DHT handle, kept for the download to look for more peers when the ones
    /// it holds go quiet
    dht: Option<Arc<Dht>>,
    /// BEP 27 private flag: a private torrent is never announced to the DHT
    private: bool,
}

/// How a stalled download is picked up again, for its error message.
///
/// # Arguments
///
/// * `part_path` - Part file the verified pieces were kept in.
fn resume_hint(part_path: &Path) -> String {
    format!(
        "verified pieces are kept in '{}', run the same command again to resume",
        part_path.display()
    )
}

/// Tells the workers to stop when dropped, so they exit whichever way the
/// download loop returns.
struct StopWorkers<'state>(&'state DownloadState);

impl Drop for StopWorkers<'_> {
    fn drop(&mut self) {
        self.0.finished.store(true, Ordering::Relaxed);
    }
}

/// Single file entry in multi-file torrent.
#[derive(Deserialize)]
struct BencodeFile {
    // Size of this file in bytes
    length: u64,
    // Path components for this file
    path: Vec<String>,
}

/// BencodeInfo structure.
#[derive(Deserialize)]
struct BencodeInfo {
    // Concatenation of all pieces 20-byte SHA-1 hashes
    #[serde(rename = "pieces")]
    pieces: ByteBuf,
    // Size of each piece in bytes
    #[serde(rename = "piece length")]
    piece_length: u32,
    // Size of the file in bytes (single-file mode)
    #[serde(rename = "length", default)]
    length: Option<u64>,
    // Files list (multi-file mode)
    #[serde(default)]
    files: Option<Vec<BencodeFile>>,
    // Suggested filename where to save the file
    #[serde(rename = "name")]
    name: String,
    // BEP 27 private flag: any non-zero value forbids DHT and PEX
    #[serde(default)]
    private: Option<u64>,
}

/// BencodeTorrent structure.
#[derive(Deserialize)]
struct BencodeTorrent {
    #[serde(default)]
    // URL of the tracker
    announce: String,
    #[serde(rename = "announce-list", default)]
    // List of tracker URLs
    announce_list: Vec<Vec<String>>,
    // Informations about file
    info: BencodeInfo,
}

impl BencodeInfo {
    /// Calculates total length from either single-file length or multi-file sum.
    fn total_length(&self) -> Result<u64> {
        if let Some(length) = self.length {
            Ok(length)
        } else if let Some(ref files) = self.files {
            // The sizes are the file's to choose: a sum past u64 is malformed
            files
                .iter()
                .try_fold(0u64, |total, f| total.checked_add(f.length))
                .ok_or_else(|| anyhow!("torrent file sizes overflow"))
        } else {
            Err(anyhow!("torrent has neither length nor files"))
        }
    }

    /// Returns file list for multi-file torrents, empty for single-file.
    fn file_list(&self) -> Vec<FileInfo> {
        match &self.files {
            Some(files) => files
                .iter()
                .map(|f| FileInfo {
                    length: f.length,
                    path: f.path.clone(),
                })
                .collect(),
            None => Vec::new(),
        }
    }

    /// Reject a multi-file torrent whose file count exceeds `MAX_FILES`.
    fn check_file_count(&self) -> Result<()> {
        let file_count = self.files.as_ref().map_or(0, Vec::len);
        if file_count > MAX_FILES {
            return Err(anyhow!(
                "torrent has too many files: {} (max {})",
                file_count,
                MAX_FILES
            ));
        }
        Ok(())
    }

    /// Split bencoded pieces into vectors of SHA-1 hashes.
    fn split_pieces_hashes(&self) -> Result<Vec<Vec<u8>>> {
        if !self.pieces.len().is_multiple_of(SHA1_HASH_SIZE) {
            return Err(anyhow!("torrent is invalid"));
        }
        let count = self.pieces.len() / SHA1_HASH_SIZE;
        if count > MAX_PIECES {
            return Err(anyhow!(
                "torrent has too many pieces: {} (max {})",
                count,
                MAX_PIECES
            ));
        }

        Ok(self
            .pieces
            .chunks(SHA1_HASH_SIZE)
            .map(|chunk| chunk.to_vec())
            .collect())
    }
}

impl Torrent {
    /// Build a new torrent.
    pub fn new() -> Self {
        Default::default()
    }

    /// Generates a 20-byte peer ID in the Azureus style: the `-XR` client
    /// prefix with the crate version, then 12 random alphanumeric characters.
    ///
    /// Trackers and peers read the prefix to tell which client is calling, and
    /// some turn away IDs they cannot place. The random part is fresh for each
    /// session, so the ID does not follow the user from one run to the next.
    fn generate_peer_id() -> Vec<u8> {
        let mut peer_id = Self::peer_id_prefix();
        let mut rng = rand::rng();
        while peer_id.len() < 20 {
            peer_id.push(rng.sample(Alphanumeric));
        }
        peer_id
    }

    /// The `-XR` + four version characters + `-` client prefix of the peer ID.
    ///
    /// Each of major, minor and patch takes one character, `0`-`9` then
    /// `A`-`Z` past 9, as in libtorrent; the fourth is always `0`.
    fn peer_id_prefix() -> Vec<u8> {
        let version_char = |part: Option<&str>| -> u8 {
            match part.and_then(|p| p.parse::<u32>().ok()) {
                Some(n @ 0..=9) => b'0' + n as u8,
                Some(n @ 10..=35) => b'A' + (n - 10) as u8,
                _ => b'0',
            }
        };
        let mut parts = env!("CARGO_PKG_VERSION").split('.');
        let mut prefix = b"-XR".to_vec();
        for _ in 0..3 {
            prefix.push(version_char(parts.next()));
        }
        prefix.extend_from_slice(b"0-");
        prefix
    }

    /// Returns the suggested filename from the torrent metadata.
    ///
    /// This is the filename specified in the torrent's "name" field,
    /// which should be used as the default output filename.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns true if this is a multi-file torrent.
    pub fn is_multi_file(&self) -> bool {
        !self.files.is_empty()
    }

    /// Returns the list of files for multi-file torrents.
    pub fn files(&self) -> &[FileInfo] {
        &self.files
    }

    /// Open torrent.
    ///
    /// # Arguments
    ///
    /// * `filepath` - Path to the .torrent file.
    ///
    pub fn open_torrent(&mut self, filepath: PathBuf) -> Result<()> {
        // Open torrent
        let file = File::open(&filepath)
            .map_err(|e| anyhow!("could not open torrent '{}': {}", filepath.display(), e))?;

        // Read at most one byte past the cap so an oversized file is rejected
        // before decoding bencode
        let mut buf = Vec::new();
        file.take(MAX_TORRENT_SIZE + 1)
            .read_to_end(&mut buf)
            .map_err(|e| anyhow!("could not read torrent '{}': {}", filepath.display(), e))?;
        if buf.len() as u64 > MAX_TORRENT_SIZE {
            return Err(anyhow!(
                "torrent file exceeds maximum size of {} bytes",
                MAX_TORRENT_SIZE
            ));
        }
        // Deserialize bencoded data from torrent
        let bencode = de::from_bytes::<BencodeTorrent>(&buf)
            .map_err(|e| anyhow!("could not decode torrent: {}", e))?;

        let peer_id = Self::generate_peer_id();

        // Add torrent informations
        if !bencode.announce_list.is_empty() {
            self.tiers = bencode.announce_list.clone();
            for tier in &mut self.tiers {
                tier.shuffle(&mut rand::rng());
            }
        } else if !bencode.announce.is_empty() {
            self.tiers = vec![vec![bencode.announce]];
        }
        // The info_hash is the hash of the info dictionary exactly as it was
        // written: re-serializing a parsed copy could reorder or re-encode it
        let raw_info = bencode::dict_field_raw(&buf, b"info")
            .ok_or_else(|| anyhow!("torrent has no info dictionary"))?;
        if raw_info.first() != Some(&b'd') {
            return Err(anyhow!("torrent info is not a dictionary"));
        }
        self.info_hash = Sha1::digest(raw_info).to_vec();
        // Without trackers the download falls back to the DHT, unless the
        // torrent is private (BEP 27)
        self.private = bencode.info.private.is_some_and(|value| value != 0);
        bencode.info.check_file_count()?;
        self.pieces_hashes = bencode.info.split_pieces_hashes()?;
        self.piece_length = bencode.info.piece_length;
        self.length = bencode.info.total_length()?;
        self.check_layout()?;
        self.name = bencode.info.name.to_owned();
        self.files = bencode.info.file_list();
        self.check_paths()?;

        // Peers are looked up by download, once the part file shows any are needed
        self.peer_id = peer_id;

        Ok(())
    }

    /// Open magnet.
    ///
    /// # Arguments
    ///
    /// * `uri` - Magnet URI string.
    ///
    pub fn open_magnet(&mut self, uri: &str) -> Result<()> {
        // Parse magnet link
        let magnet_info = magnet::parse_magnet(uri)?;
        self.info_hash = magnet_info.info_hash;
        self.name = magnet_info.name;
        self.tiers = magnet_info.tiers;

        let peer_id = Self::generate_peer_id();

        self.discover_peers(&peer_id)?;
        self.peer_id = peer_id.clone();

        // Fetch metadata from peers; each retry asks the DHT for more peers and
        // dials the ones no attempt has tried yet, newly found ones first
        let mut tried = Vec::new();
        let window = magnet::metadata_window(&self.peers, &mut tried, 0);
        let mut metadata = magnet::fetch_metadata_from_peers(&window, &peer_id, &self.info_hash);
        let mut retries = 0;
        while metadata.is_err() && retries < 3 {
            retries += 1;
            // Merge into the peers already held: a lookup mostly returns the
            // same swarm, and a peer listed twice would get two workers
            let offset = self.peers.len();
            self.peers = dht::merge_dht_peers(
                std::mem::take(&mut self.peers),
                self.dht.as_deref(),
                &self.info_hash,
            );
            for (i, peer) in self.peers.iter_mut().enumerate().skip(offset) {
                peer.id = i as u32;
            }

            let window = magnet::metadata_window(&self.peers, &mut tried, offset);
            if window.is_empty() {
                break;
            }
            warn!(
                "Metadata fetch failed, retrying with {} untried peer(s), {} new from DHT (attempt {})...",
                window.len(),
                self.peers.len() - offset,
                retries
            );
            metadata = magnet::fetch_metadata_from_peers(&window, &peer_id, &self.info_hash);
        }

        let metadata = metadata?;

        // Check the hash first: nothing in the metadata is trusted until it is
        // proven to be the torrent the magnet asked for
        if Sha1::digest(&metadata).as_slice() != self.info_hash.as_slice() {
            return Err(anyhow!(
                "metadata info_hash mismatch: peer served metadata for another torrent"
            ));
        }

        // Parse and verify metadata
        let info: BencodeInfo = de::from_bytes(&metadata)?;

        // Populate torrent fields
        self.private = info.private.is_some_and(|value| value != 0);
        info.check_file_count()?;
        self.pieces_hashes = info.split_pieces_hashes()?;
        self.piece_length = info.piece_length;
        self.length = info.total_length()?;
        self.check_layout()?;
        self.files = info.file_list();
        self.check_paths()?;
        // Prefer the SHA-1-verified name from metadata over the unverified `dn=` hint
        if !info.name.is_empty() {
            self.name = info.name;
        }

        // BEP 27: the flag only shows up here, after the DHT was already asked
        // for the swarm of an unknown torrent: drop it now
        if self.private {
            warn!("Magnet resolved to a private torrent; disabling DHT");
            self.dht = None;
            if self.tiers.is_empty() && self.peers.is_empty() {
                return Err(anyhow!(
                    "private torrent has no trackers and no peers to download from"
                ));
            }
        }

        Ok(())
    }

    /// Find peers from the trackers and the DHT.
    ///
    /// The DHT is kept on the torrent afterwards: the download asks it for more
    /// peers when the ones it holds go quiet.
    ///
    /// # Arguments
    ///
    /// * `peer_id` - 20-byte identifier this client announces itself with.
    fn discover_peers(&mut self, peer_id: &[u8]) -> Result<()> {
        // Start DHT bootstrap in background before the blocking tracker query.
        // A private torrent is not announced to the DHT (BEP 27)
        let (dht, dht_error) = if self.private {
            (None, None)
        } else {
            match Dht::new() {
                Ok(dht) => (Some(Arc::new(dht)), None),
                Err(e) => {
                    warn!("DHT unavailable: {}", e);
                    (None, Some(e))
                }
            }
        };

        // Query trackers (fails when there are none, or none answers)
        let (tracker_peers, tracker_error) = match tracker::request_peers(
            &self.tiers,
            &self.info_hash,
            peer_id,
            PORT,
            self.length,
        ) {
            Ok(peers) => (peers, None),
            Err(e) => {
                warn!("Tracker query failed: {}", e);
                (vec![], Some(e))
            }
        };

        // Supplement with DHT (essential when no trackers are present), unless
        // the trackers already gave enough peers to start on
        let mut all_peers = if tracker_peers.len() >= ENOUGH_TRACKER_PEERS {
            tracker_peers
        } else {
            if !self.private {
                println!("Searching for peers via DHT...");
            }
            dht::merge_dht_peers(tracker_peers, dht.as_deref(), &self.info_hash)
        };

        // DHT can be slow; retry discovery a few times
        for attempt in 0..3 {
            if !all_peers.is_empty() || dht.is_none() {
                break;
            }
            warn!(
                "No DHT peers yet, retrying discovery (attempt {})...",
                attempt + 1
            );
            all_peers = dht::merge_dht_peers(vec![], dht.as_deref(), &self.info_hash);
        }

        if all_peers.is_empty() {
            // Say why each source came up empty, not only that both did
            let trackers = tracker_error.map_or_else(|| "no peers".to_string(), |e| e.to_string());
            let dht_reason = if self.private {
                "disabled for private torrents".to_string()
            } else {
                dht_error.map_or_else(|| "no peers".to_string(), |e| e.to_string())
            };
            return Err(anyhow!(
                "no peers found (trackers: {}; DHT: {})",
                trackers,
                dht_reason
            ));
        }
        for (i, peer) in all_peers.iter_mut().enumerate() {
            peer.id = i as u32;
        }
        self.peers = all_peers;
        self.dht = dht;

        Ok(())
    }

    /// Download torrent.
    /// Verified pieces are written straight into a sparse part file in the output
    /// directory, so progress survives a stall, a kill or a crash. Memory holds
    /// one piece per worker downloading: queued and finished pieces stay on
    /// disk. The part file is left in place for the caller to publish.
    pub fn download(&mut self) -> Result<()> {
        println!(
            "Downloading {:?} ({:?} pieces)",
            self.name,
            self.pieces_hashes.len(),
        );

        // Shared with every worker: endgame flag, received bytes, completed pieces
        let state = Arc::new(DownloadState::new(self.pieces_hashes.len()));
        // However this function returns, the workers hang up and exit
        let _stop_workers = StopWorkers(&state);

        // Resume from the part file: re-hash each piece to find verified ones
        let part_path = self.part_file_path();
        let mut resumed = 0;
        if let Some(mut existing) = Self::open_resumable(&part_path, self.length) {
            let mut piece_buf = vec![0u8; self.piece_length as usize];
            for (i, piece_hash) in self.pieces_hashes.iter().enumerate() {
                let begin = self.get_piece_offset(i as u32);
                let plen = self.get_piece_length(i as u32)? as usize;
                existing.seek(SeekFrom::Start(begin))?;
                if existing.read_exact(&mut piece_buf[..plen]).is_err() {
                    break;
                }
                if Sha1::digest(&piece_buf[..plen]).as_slice() == piece_hash.as_slice() {
                    state.mark_completed(i as u32);
                    resumed += 1;
                }
            }
        }
        if resumed > 0 {
            info!("Resuming download: {} pieces already verified", resumed);
        }

        // A magnet link already found peers to fetch its metadata
        if resumed < self.pieces_hashes.len() && self.peers.is_empty() {
            let peer_id = self.peer_id.clone();
            self.discover_peers(&peer_id)?;
        }

        // Create work pieces channel
        let work_chan: (Sender<PieceWork>, Receiver<PieceWork>) = unbounded();

        // Create result pieces channel
        let result_chan: (Sender<PieceResult>, Receiver<PieceResult>) = unbounded();

        // Create and send pieces to work channel
        for (index, piece_hash) in self.pieces_hashes.iter().enumerate() {
            // Skip pieces already verified from a previous partial download
            if state.is_completed(index as u32) {
                continue;
            }
            // Create piece
            let piece_index = index as u32;
            let piece_length = self.get_piece_length(piece_index)?;
            let piece_work = PieceWork::new(piece_index, piece_hash.clone(), piece_length);

            // Send piece to work channel
            if work_chan.0.send(piece_work).is_err() {
                return Err(anyhow!("Error: could not send piece to channel"));
            }
        }

        // Init workers. They are not joined on return: one may sit in a socket
        // timeout for a while, and the finished flag already sends each home
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        let started = self.spawn_workers(
            self.peers.clone(),
            &mut workers,
            &work_chan,
            &result_chan,
            &state,
        );
        // Peers carrying a worker, so a refill only starts workers for new ones
        let mut known_peers: HashSet<(Ipv4Addr, u16)> = self
            .peers
            .iter()
            .take(started)
            .map(|peer| (peer.ip, peer.port))
            .collect();
        // Lookup running in the background, and when the last one started
        let mut peer_lookup: Option<Receiver<Vec<Peer>>> = None;
        let mut last_peer_lookup = Instant::now();

        // Create progress bar
        let pb = ProgressBar::new(self.length);
        pb.set_style(
            ProgressStyle::default_bar()
                .template(
                    "{spinner:.green} {bytes}/{total_bytes} [{bar:40.cyan/blue}] {percent}% {msg}",
                )
                .expect("Failed to set progress style")
                .progress_chars("#>-"),
        );

        // On resume, start the progress bar at the bytes already verified
        let mut resumed_bytes: u64 = 0;
        for i in 0..self.pieces_hashes.len() as u32 {
            if state.is_completed(i) {
                resumed_bytes += u64::from(self.get_piece_length(i)?);
            }
        }
        pb.inc(resumed_bytes);

        // Build torrent
        let mut nb_pieces_downloaded = resumed;
        // Sparse part file holding the verified pieces; opened WITHOUT truncating
        // so a resumed part keeps the pieces it already has
        let mut part_writer = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&part_path)?;
        part_writer.set_len(self.length)?;
        // Received bytes as of the last stall window
        let mut bytes_at_last_window = state.received_bytes.load(Ordering::Relaxed);
        // Conserve the session across brief stalls on sparse swarms; only abort
        // after MAX_CONSECUTIVE_STALLS windows without new data
        let mut consecutive_stalls: u32 = 0;
        // Windows in a row without a completed piece, the other way a download stalls
        let mut piece_stalls: u32 = 0;
        while nb_pieces_downloaded < self.pieces_hashes.len() {
            // Keep the swarm topped up. The lookup takes seconds, and piece
            // results would pile up in memory if this loop waited for it
            if let Some(lookup) = &peer_lookup {
                match lookup.try_recv() {
                    Ok(candidates) => {
                        peer_lookup = None;
                        let added = self.refill_workers(
                            candidates,
                            &mut known_peers,
                            &mut workers,
                            &work_chan,
                            &result_chan,
                            &state,
                        );
                        if added > 0 {
                            info!("{} new peer(s) from DHT", added);
                        }
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => peer_lookup = None,
                }
            } else if last_peer_lookup.elapsed() >= PEER_REFILL_INTERVAL {
                last_peer_lookup = Instant::now();
                if Self::has_worker_room(&mut workers) {
                    peer_lookup = self.spawn_peer_lookup();
                }
            }

            // Activate endgame when few pieces remain
            let remaining = self.pieces_hashes.len() - nb_pieces_downloaded;
            if remaining <= ENDGAME_PIECES && !state.endgame.load(Ordering::Relaxed) {
                state.endgame.store(true, Ordering::Relaxed);
                warn!("Entering endgame mode: {} pieces remaining", remaining);
                // Hand every missing piece out again: the tail of a download is
                // slow because one peer at a time is asked for it, so let several
                // peers fetch each piece and keep whichever arrives first
                self.requeue_missing(&state, &work_chan.0);
            }

            // Say how many pieces are left: the bar rounds to 100% long before
            // the last piece lands
            pb.set_message(format!("{} pieces left", remaining));

            // Receive a piece from result channel with timeout
            let piece_result: PieceResult = match result_chan.1.recv_timeout(STALL_WINDOW) {
                Ok(piece_result) => {
                    consecutive_stalls = 0;
                    piece_stalls = 0;
                    piece_result
                }
                Err(_) => {
                    // Two ways to give up: nothing arriving at all, or data
                    // arriving that never completes a piece
                    piece_stalls += 1;
                    if piece_stalls >= MAX_PIECE_STALLS {
                        return Err(anyhow!(
                            "download stalled: no piece completed in {}s ({} of {} done); {}",
                            MAX_PIECE_STALLS as u64 * STALL_WINDOW.as_secs(),
                            nb_pieces_downloaded,
                            self.pieces_hashes.len(),
                            resume_hint(&part_path)
                        ));
                    }

                    let received = state.received_bytes.load(Ordering::Relaxed);
                    if received > bytes_at_last_window {
                        // Data is still arriving, just slower than a piece per window
                        info!(
                            "No piece completed in {}s, but {} bytes arrived: continuing",
                            STALL_WINDOW.as_secs(),
                            received - bytes_at_last_window
                        );
                        bytes_at_last_window = received;
                        consecutive_stalls = 0;
                        // Hand the missing pieces out again: a piece no live peer
                        // has will otherwise be retried by the same peers forever
                        self.requeue_missing(&state, &work_chan.0);
                        continue;
                    }
                    // The peers in hand may be spent: ask the swarm for
                    // others before the session gives up on it. A second
                    // lookup would cancel one already running, and with no
                    // data arriving there is nothing to fall behind on
                    let added = if peer_lookup.is_none() && Self::has_worker_room(&mut workers) {
                        last_peer_lookup = Instant::now();
                        let candidates =
                            dht::merge_dht_peers(vec![], self.dht.as_deref(), &self.info_hash);
                        self.refill_workers(
                            candidates,
                            &mut known_peers,
                            &mut workers,
                            &work_chan,
                            &result_chan,
                            &state,
                        )
                    } else {
                        0
                    };
                    if added > 0 {
                        info!(
                            "No data in {}s: {} new peer(s) from DHT",
                            STALL_WINDOW.as_secs(),
                            added
                        );
                        self.requeue_missing(&state, &work_chan.0);
                    }
                    consecutive_stalls += 1;
                    warn!(
                        "No data received in {}s (stall {}/{})",
                        STALL_WINDOW.as_secs(),
                        consecutive_stalls,
                        MAX_CONSECUTIVE_STALLS
                    );
                    if consecutive_stalls >= MAX_CONSECUTIVE_STALLS {
                        return Err(anyhow!(
                            "download stalled: no data received in {}s ({} of {} done); {}",
                            MAX_CONSECUTIVE_STALLS as u64 * STALL_WINDOW.as_secs(),
                            nb_pieces_downloaded,
                            self.pieces_hashes.len(),
                            resume_hint(&part_path)
                        ));
                    }
                    // Nothing arrived: hand the missing pieces out again so
                    // several peers work on each one before giving up
                    self.requeue_missing(&state, &work_chan.0);
                    // Keep the session alive through a transient gap
                    continue;
                }
            };

            // Drop a piece the endgame already delivered from another peer.
            // Only this loop marks pieces, so the check cannot race
            if state.is_completed(piece_result.index) {
                continue;
            }

            // Persist the verified piece at its offset in the part file, and
            // only then count it as done
            let begin = self.get_piece_offset(piece_result.index);
            part_writer.seek(SeekFrom::Start(begin))?;
            part_writer.write_all(&piece_result.data)?;
            state.mark_completed(piece_result.index);

            // Update progress bar
            pb.inc(piece_result.length as u64);

            // Update number of pieces downloaded
            nb_pieces_downloaded += 1;
        }

        // Push the finished download to disk; the caller publishes the part file
        part_writer.sync_all()?;

        Ok(())
    }

    /// Set the directory the finished download and its part file live in.
    ///
    /// # Arguments
    ///
    /// * `dir` - Directory holding the download.
    pub fn set_output_dir(&mut self, dir: PathBuf) {
        self.output_dir = dir;
    }

    /// Path of the sparse partial-download file used for resumability.
    pub fn part_file_path(&self) -> PathBuf {
        let hex: String = self
            .info_hash
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect();
        self.output_dir.join(format!("{}.part", hex))
    }

    /// Open the part file when it matches the expected torrent length.
    ///
    /// # Arguments
    ///
    /// * `path` - Path of the part file.
    /// * `length` - Expected total length in bytes.
    fn open_resumable(path: &Path, length: u64) -> Option<File> {
        let file = File::open(path).ok()?;
        let valid = file
            .metadata()
            .map(|meta| meta.len() == length)
            .unwrap_or(false);
        if valid { Some(file) } else { None }
    }

    /// Send every piece that has not been received yet to the work channel again,
    /// once the work channel has drained.
    ///
    /// # Arguments
    ///
    /// * `state` - Download state telling which pieces are done.
    /// * `work_tx` - Channel the workers take their work from.
    fn requeue_missing(&self, state: &DownloadState, work_tx: &Sender<PieceWork>) {
        // Pieces from the last requeue are still waiting: at most one copy of each
        // missing piece sits in the queue
        if !work_tx.is_empty() {
            return;
        }
        for (index, piece_hash) in self.pieces_hashes.iter().enumerate() {
            let piece_index = index as u32;
            if state.is_completed(piece_index) {
                continue;
            }
            let Ok(piece_length) = self.get_piece_length(piece_index) else {
                continue;
            };
            let piece_work = PieceWork::new(piece_index, piece_hash.clone(), piece_length);
            if work_tx.send(piece_work).is_err() {
                return;
            }
        }
    }

    /// Start a worker thread for each peer handed to it, up to `MAX_WORKERS`
    /// running at once; peers past the cap are left out.
    ///
    /// # Arguments
    ///
    /// * `peers` - Peers to start a worker for.
    /// * `workers` - Handles of the workers started so far; the ones that
    ///   exited are pruned here, the new ones are added.
    /// * `work_chan` - Channel the new workers take their work from.
    /// * `result_chan` - Channel the new workers report finished pieces on.
    /// * `state` - Download state shared with the workers.
    fn spawn_workers(
        &self,
        peers: Vec<Peer>,
        workers: &mut Vec<JoinHandle<()>>,
        work_chan: &(Sender<PieceWork>, Receiver<PieceWork>),
        result_chan: &(Sender<PieceResult>, Receiver<PieceResult>),
        state: &Arc<DownloadState>,
    ) -> usize {
        workers.retain(|handle| !handle.is_finished());
        let room = MAX_WORKERS.saturating_sub(workers.len());

        let mut nb_spawned = 0;
        for peer in peers.into_iter().take(room) {
            let worker = Worker::new(
                peer,
                self.peer_id.clone(),
                self.info_hash.clone(),
                work_chan.clone(),
                result_chan.clone(),
                Arc::clone(state),
            );

            workers.push(thread::spawn(move || {
                worker.start_download();
            }));
            nb_spawned += 1;
        }

        nb_spawned
    }

    /// Whether another worker can start, forgetting the ones that exited.
    fn has_worker_room(workers: &mut Vec<JoinHandle<()>>) -> bool {
        workers.retain(|handle| !handle.is_finished());
        workers.len() < MAX_WORKERS
    }

    /// Ask the DHT for peers on a thread of its own.
    ///
    /// Returns where the peers will arrive, or `None` without a DHT.
    fn spawn_peer_lookup(&self) -> Option<Receiver<Vec<Peer>>> {
        let handle = Arc::clone(self.dht.as_ref()?);
        let info_hash = self.info_hash.clone();
        let (tx, rx) = bounded(1);
        thread::Builder::new()
            .name("dht-lookup".to_string())
            .spawn(move || {
                // The download may be over by now, with nobody left to tell
                let _ = tx.send(dht::merge_dht_peers(vec![], Some(&handle), &info_hash));
            })
            .inspect_err(|e| warn!("Could not start a DHT lookup: {}", e))
            .ok()?;
        Some(rx)
    }

    /// Start a worker for the `candidates` this session is not using yet, as
    /// far as `MAX_WORKERS` leaves room.
    ///
    /// # Arguments
    ///
    /// * `candidates` - Peers found in the swarm.
    /// * `known` - Peers already carrying a worker, by address.
    /// * `workers` - Handles of the workers started so far.
    /// * `work_chan` - Channel the new workers take their work from.
    /// * `result_chan` - Channel the new workers report finished pieces on.
    /// * `state` - Download state shared with the workers.
    fn refill_workers(
        &self,
        candidates: Vec<Peer>,
        known: &mut HashSet<(Ipv4Addr, u16)>,
        workers: &mut Vec<JoinHandle<()>>,
        work_chan: &(Sender<PieceWork>, Receiver<PieceWork>),
        result_chan: &(Sender<PieceResult>, Receiver<PieceResult>),
        state: &Arc<DownloadState>,
    ) -> usize {
        workers.retain(|handle| !handle.is_finished());
        let room = MAX_WORKERS.saturating_sub(workers.len());

        // Only peers that get a worker count as known, so the rest stay
        // eligible for a later refill
        let mut fresh: Vec<Peer> = Vec::new();
        for mut peer in candidates {
            if fresh.len() >= room {
                break;
            }
            if !known.insert((peer.ip, peer.port)) {
                continue;
            }
            // The ID only tells peers apart in the logs
            peer.id = known.len() as u32;
            fresh.push(peer);
        }

        self.spawn_workers(fresh, workers, work_chan, result_chan, state)
    }

    /// Get piece length.
    ///
    /// # Arguments
    ///
    /// * `index` - The piece index.
    ///
    fn get_piece_length(&self, index: u32) -> Result<u32> {
        let begin: u64 = u64::from(index) * u64::from(self.piece_length);
        if begin >= self.length {
            return Err(anyhow!("piece {} beyond torrent length", index));
        }
        // The last piece is cut short at the end of the data
        let end = (begin + u64::from(self.piece_length)).min(self.length);

        // At most `piece_length`, so it fits
        Ok(u32::try_from(end - begin)?)
    }

    /// Check that the torrent's own numbers agree before any are used.
    ///
    /// A `.torrent` or a peer's metadata chooses the piece length, the total
    /// length and the number of hashes; trusting them unchecked sizes buffers
    /// and offsets from whatever they say.
    fn check_layout(&self) -> Result<()> {
        if self.piece_length == 0 || self.piece_length > MAX_PIECE_LENGTH {
            return Err(anyhow!("unsupported piece length: {}", self.piece_length));
        }
        if self.length == 0 {
            return Err(anyhow!("torrent has no data"));
        }
        let expected = self.length.div_ceil(u64::from(self.piece_length));
        if self.pieces_hashes.len() as u64 != expected {
            return Err(anyhow!(
                "torrent lists {} pieces but its length needs {}",
                self.pieces_hashes.len(),
                expected
            ));
        }
        if u32::try_from(expected).is_err() {
            return Err(anyhow!("torrent has too many pieces: {}", expected));
        }
        Ok(())
    }

    /// Check that every file path in the torrent stays inside the destination.
    ///
    /// Runs as soon as the file list is read, before any tracker, DHT or peer
    /// traffic, so a hostile torrent fails with the real reason.
    fn check_paths(&self) -> Result<()> {
        for file_info in &self.files {
            if let Some(bad) = file_info
                .path
                .iter()
                .find(|component| safe_component(component).is_none())
            {
                return Err(anyhow!(
                    "torrent contains an unsafe path component: {:?}",
                    bad
                ));
            }
        }
        Ok(())
    }

    /// Get piece offset.
    ///
    /// The offset is 64-bit: a torrent past 4 GiB puts pieces beyond `u32::MAX`.
    ///
    /// # Arguments
    ///
    /// * `index` - The piece index.
    ///
    fn get_piece_offset(&self, index: u32) -> u64 {
        u64::from(index) * u64::from(self.piece_length)
    }
}
