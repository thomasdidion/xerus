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
//! 1. **Parse input** (torrent file or magnet link) and validate admission caps
//! 2. **Verify existing files** on disk so completed pieces are reused on resume
//! 3. **Discover peers** via trackers, Mainline DHT, and PEX (unless private)
//! 4. **Spawn workers** for peers and any HTTP web seeds (BEP 19)
//! 5. **Distribute piece work** via channels
//! 6. **Write verified pieces** directly into per-file `.part` files and atomically
//!    rename each file once its last piece completes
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
use crate::webseed;
use crate::webseed::{WebSeedContext, WebSeedFile};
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
use serde_bencode::value::Value;
use serde_bytes::ByteBuf;
use sha1::{Digest, Sha1};

use std::collections::{HashMap, HashSet, VecDeque};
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
// How often the download loop redraws the progress bar and tends the swarm;
// the stall checks ride the tick but only run once per STALL_WINDOW
const TICK: Duration = Duration::from_secs(1);
// Window the download loop waits for a piece before checking progress
const STALL_WINDOW: Duration = Duration::from_secs(60);
// Span the smoothed transfer rate is averaged over
const RATE_WINDOW: Duration = Duration::from_secs(5);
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
// Maximum number of `.part` files kept open for writing at once, leaving
// headroom for peer sockets under default OS file-descriptor limits
const MAX_OPEN_PART_FILES: usize = 64;

/// File entry for multi-file torrents.
#[derive(Default, Clone, Debug)]
pub struct FileInfo {
    /// Size of this file in bytes
    pub length: u64,
    /// Byte offset of this file in the torrent's data
    pub offset: u64,
    /// Path components for this file (e.g., ["dir", "subdir", "file.txt"])
    pub path: Vec<String>,
    /// Whether the file is a BEP 47 virtual padding file (all-zero bytes, never written to disk)
    pub pad: bool,
    /// Whether the file is part of the download
    pub selected: bool,
}

impl FileInfo {
    /// Path shown to the user, sanitised the same way as on disk.
    pub fn display_path(&self) -> String {
        self.path
            .iter()
            .filter_map(|component| safe_component(component))
            .collect::<Vec<String>>()
            .join("/")
    }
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

/// Path of one file inside the destination directory.
///
/// # Arguments
///
/// * `base_dir` - Directory the download is written into.
/// * `components` - Path components of the file, from the torrent metadata.
fn file_path_within(base_dir: &Path, components: &[String]) -> Result<PathBuf> {
    let mut file_path = base_dir.to_path_buf();
    for component in components {
        let safe = safe_component(component)
            .ok_or_else(|| anyhow!("torrent contains an unsafe path component: {:?}", component))?;
        file_path.push(safe);
    }

    // Defence in depth: the joined path must stay under the destination and
    // must not traverse any symlink inside it
    if !file_path.starts_with(base_dir) {
        return Err(anyhow!(
            "file path '{}' escapes the destination directory",
            file_path.display()
        ));
    }
    for path in file_path.ancestors().take_while(|path| *path != base_dir) {
        if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(anyhow!(
                "file path '{}' traverses symlink '{}'",
                file_path.display(),
                path.display()
            ));
        }
    }

    Ok(file_path)
}

/// Whether a `--files` pattern is a list of file indices, e.g. `1,3,5-7`.
fn is_index_pattern(pattern: &str) -> bool {
    !pattern.is_empty()
        && pattern
            .chars()
            .all(|c| c.is_ascii_digit() || c == ',' || c == '-')
}

/// Expand a file index list into the indices it names.
///
/// # Arguments
///
/// * `pattern` - Index list such as `0` or `1,3,5-7`.
/// * `nb_files` - Number of files the indices have to stay within.
fn parse_index_pattern(pattern: &str, nb_files: usize) -> Result<Vec<usize>> {
    let index = |value: &str| -> Result<usize> {
        value.parse::<usize>().map_err(|_| {
            anyhow!(
                "--files '{}' is not a valid file index: '{}'",
                pattern,
                value
            )
        })
    };

    let mut indices = Vec::new();
    for part in pattern.split(',') {
        let (start, end) = part.split_once('-').unwrap_or((part, part));
        let (start, end) = (index(start)?, index(end)?);
        if start > end {
            return Err(anyhow!(
                "--files '{}': range {}-{} runs backwards",
                pattern,
                start,
                end
            ));
        }
        if end >= nb_files {
            return Err(anyhow!(
                "--files '{}': file {} is out of range, the torrent has {} file(s)",
                pattern,
                end,
                nb_files
            ));
        }
        indices.extend(start..=end);
    }

    Ok(indices)
}

/// Case-insensitive `*` wildcard match: every other character is literal.
///
/// # Arguments
///
/// * `pattern` - Lowercased pattern, `*` standing for any run of characters.
/// * `text` - Lowercased text to match.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }

    // The first part anchors at the start of the text, the last at its end
    let Some(mut rest) = text.strip_prefix(parts[0]) else {
        return false;
    };
    let last = parts[parts.len() - 1];
    let Some(tail) = rest.strip_suffix(last) else {
        return false;
    };
    rest = tail;

    // Each part in between has to appear, in order
    for part in &parts[1..parts.len() - 1] {
        let Some(found) = rest.find(part) else {
            return false;
        };
        rest = &rest[found + part.len()..];
    }

    true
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
    /// Whether the torrent lists its files, rather than carrying one file
    multi_file: bool,
    /// Path the download is written to: the output file of a single-file
    /// torrent, or the directory of a multi-file one
    destination: PathBuf,
    /// Whether peers and trackers on a local network may be dialed; the DHT
    /// routing table never accepts a local address
    allow_local_network: bool,
    /// DHT handle, kept for the download to look for more peers when the ones
    /// it holds go quiet
    dht: Option<Arc<Dht>>,
    /// BEP 27 private flag: a private torrent is never announced to the DHT or
    /// shared via PEX
    private: bool,
    /// Web seed URLs serving the same files over HTTP (BEP 19)
    web_seeds: Vec<String>,
}

/// Add one web seed URL to a list, dropping what is not an http(s) URL, a
/// duplicate, or past the cap.
///
/// # Arguments
///
/// * `seeds` - Web seed URLs collected so far.
/// * `raw` - One URL, as bencoded bytes or a magnet parameter.
fn add_web_seed(seeds: &mut Vec<String>, raw: &[u8]) {
    if seeds.len() >= webseed::MAX_WEBSEEDS {
        return;
    }
    let Ok(url) = std::str::from_utf8(raw) else {
        return;
    };
    let url = url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return;
    }
    if seeds.iter().any(|known| known == url) {
        return;
    }
    seeds.push(url.to_string());
}

/// Add web seed URLs from a torrent's `url-list` (BEP 19).
///
/// The key holds either one URL or a list of them; anything else is ignored.
///
/// # Arguments
///
/// * `seeds` - Web seed URLs collected so far.
/// * `value` - The decoded `url-list` value, if the torrent has one.
fn add_web_seeds_from_url_list(seeds: &mut Vec<String>, value: Option<&Value>) {
    match value {
        Some(Value::Bytes(url)) => add_web_seed(seeds, url),
        Some(Value::List(urls)) => {
            for url in urls.iter().filter_map(|url| match url {
                Value::Bytes(url) => Some(url.as_slice()),
                _ => None,
            }) {
                add_web_seed(seeds, url);
            }
        }
        _ => {}
    }
}

/// How a stalled download is picked up again, for its error message.
fn resume_hint() -> &'static str {
    "verified pieces are kept in .part files, run the same command again to resume"
}

/// Tells the workers to stop when dropped, so they exit whichever way the
/// download loop returns.
struct StopWorkers<'state>(&'state DownloadState);

impl Drop for StopWorkers<'_> {
    fn drop(&mut self) {
        self.0.finished.store(true, Ordering::Relaxed);
    }
}

/// Clears the progress bar when dropped, so every way out of the download
/// leaves the terminal clean.
struct FinishBar<'bar>(&'bar ProgressBar);

impl Drop for FinishBar<'_> {
    fn drop(&mut self) {
        self.0.finish_and_clear();
    }
}

/// Format a transfer rate as `B/s`, `KiB/s` or `MiB/s`.
///
/// # Arguments
///
/// * `bytes_per_sec` - Smoothed bytes received per second.
fn format_rate(bytes_per_sec: f64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    if bytes_per_sec >= MIB {
        format!("{:.1} MiB/s", bytes_per_sec / MIB)
    } else if bytes_per_sec >= KIB {
        format!("{:.1} KiB/s", bytes_per_sec / KIB)
    } else {
        format!("{:.0} B/s", bytes_per_sec)
    }
}

/// Format a duration in seconds as `42s`, `3m12s` or `1h05m`.
///
/// # Arguments
///
/// * `secs` - Seconds left to download.
fn format_eta(secs: u64) -> String {
    if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}s", secs)
    }
}

/// One selected file the download writes to, and its `.part` beside it.
struct FileSlot {
    /// Path the file is published at once every piece verified
    final_path: PathBuf,
    /// Sparse file the pieces are written into first
    part_path: PathBuf,
    /// Byte offset of this file in the torrent's data
    offset: u64,
    /// Size of this file in bytes
    length: u64,
    /// Set when the file is complete at its final path, from this run or an
    /// earlier one
    finalized: bool,
    /// Wanted pieces this file still waits for, kept while it is not finalized
    remaining_pieces: u32,
}

impl FileSlot {
    /// A slot for `length` bytes at `offset`, written at `final_path`.
    fn new(final_path: PathBuf, offset: u64, length: u64) -> Self {
        FileSlot {
            part_path: part_path_for(&final_path),
            final_path,
            offset,
            length,
            finalized: false,
            remaining_pieces: 0,
        }
    }
}

/// Bounded cache of open `.part` write handles, keyed by slot index.
struct PartHandleCache {
    open: HashMap<usize, File>,
}

impl PartHandleCache {
    fn new() -> Self {
        Self {
            open: HashMap::new(),
        }
    }

    fn get_mut(&mut self, slot_index: usize, path: &Path) -> Result<&mut File> {
        if !self.open.contains_key(&slot_index) {
            if self.open.len() >= MAX_OPEN_PART_FILES
                && let Some(&evict) = self.open.keys().next()
            {
                self.open.remove(&evict);
            }
            let file = OpenOptions::new()
                .write(true)
                .open(path)
                .map_err(|e| anyhow!("could not open '{}': {}", path.display(), e))?;
            self.open.insert(slot_index, file);
        }
        Ok(self.open.get_mut(&slot_index).expect("just inserted"))
    }

    fn take(&mut self, slot_index: usize, path: &Path) -> Result<File> {
        if let Some(file) = self.open.remove(&slot_index) {
            return Ok(file);
        }
        OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| anyhow!("could not open '{}': {}", path.display(), e))
    }
}

/// Flush a completed `.part` file and atomically rename it into place.
fn publish_slot(slot: &mut FileSlot, part_file: File) -> Result<()> {
    part_file.sync_data()?;
    drop(part_file);
    std::fs::rename(&slot.part_path, &slot.final_path).map_err(|e| {
        anyhow!(
            "could not move '{}' to '{}': {}",
            slot.part_path.display(),
            slot.final_path.display(),
            e
        )
    })?;
    slot.finalized = true;
    Ok(())
}

/// `<path>.part`: the partial file written beside `path`.
fn part_path_for(path: &Path) -> PathBuf {
    let mut part_path = path.as_os_str().to_os_string();
    part_path.push(".part");
    PathBuf::from(part_path)
}

/// Create the directory `path` is written into.
fn create_parent(path: &Path) -> Result<()> {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    std::fs::create_dir_all(parent)
        .map_err(|e| anyhow!("could not create directory '{}': {}", parent.display(), e))
}

/// One slice of a piece overlapping a selected file.
struct Segment {
    /// Index into the `slots` slice
    slot: usize,
    /// Byte offset inside that file
    local: u64,
    /// Number of overlapping bytes
    length: u64,
}

/// Slots holding the bytes of `[start, end)`; empty for a piece of unselected
/// files alone.
fn piece_segments(slots: &[FileSlot], start: u64, end: u64) -> Vec<Segment> {
    let first = slots.partition_point(|slot| slot.offset + slot.length <= start);
    let mut segments = Vec::with_capacity(2);
    for (index, slot) in slots.iter().enumerate().skip(first) {
        if slot.offset >= end {
            break;
        }
        let segment_start = slot.offset.max(start);
        let segment_end = (slot.offset + slot.length).min(end);
        if segment_end > segment_start {
            segments.push(Segment {
                slot: index,
                local: segment_start - slot.offset,
                length: segment_end - segment_start,
            });
        }
    }
    segments
}

/// Whether `[start, end)` falls entirely inside BEP 47 padding files (which
/// are always zero bytes and never stored on disk).
fn covered_by_pads(files: &[FileInfo], mut start: u64, end: u64) -> bool {
    if start >= end {
        return true;
    }
    let first = files.partition_point(|file| file.offset + file.length <= start);
    for file in &files[first..] {
        if file.offset >= end {
            break;
        }
        if file.length == 0 {
            continue;
        }
        if !file.pad || file.offset > start {
            return false;
        }
        start = end.min(file.offset + file.length);
        if start >= end {
            return true;
        }
    }
    false
}

/// Whether `segments` (plus any BEP 47 padding gaps) cover `[start, end)`:
/// a piece reaching into an unselected real file is only partly covered.
fn fully_covered(
    slots: &[FileSlot],
    files: &[FileInfo],
    segments: &[Segment],
    start: u64,
    end: u64,
) -> bool {
    let mut cursor = start;
    for segment in segments {
        let seg_start = slots[segment.slot].offset + segment.local;
        if seg_start > cursor && !covered_by_pads(files, cursor, seg_start) {
            return false;
        }
        cursor = seg_start + segment.length;
    }
    cursor == end || covered_by_pads(files, cursor, end)
}

/// Read a piece into `buffer` out of the files holding it, reusing cached
/// read-only handles per slot.
fn read_piece(
    slots: &[FileSlot],
    handles: &mut [Option<(File, u64)>],
    segments: &[Segment],
    start: u64,
    buffer: &mut [u8],
) -> bool {
    // Zero-fill so BEP 47 padding regions within a reused buffer hold zeros
    buffer.fill(0);
    for segment in segments {
        let slot = &slots[segment.slot];
        let handle = &mut handles[segment.slot];
        if handle.is_none() {
            let path = if slot.finalized {
                &slot.final_path
            } else {
                &slot.part_path
            };
            let Ok(file) = File::open(path) else {
                return false;
            };
            let Ok(meta) = file.metadata() else {
                return false;
            };
            *handle = Some((file, meta.len()));
        }
        let Some((file, file_len)) = handle.as_mut() else {
            return false;
        };
        if *file_len < segment.local + segment.length {
            return false;
        }
        if file.seek(SeekFrom::Start(segment.local)).is_err() {
            return false;
        }
        let Ok(begin) = usize::try_from(slot.offset + segment.local - start) else {
            return false;
        };
        let Ok(seg_len) = usize::try_from(segment.length) else {
            return false;
        };
        let end = begin + seg_len;
        if end > buffer.len() || file.read_exact(&mut buffer[begin..end]).is_err() {
            return false;
        }
    }
    true
}

/// Write a verified piece into its selected `.part` files and rename any file
/// whose last piece just landed.
fn write_and_publish_piece(
    slots: &mut [FileSlot],
    handles: &mut PartHandleCache,
    segments: &[Segment],
    piece_start: u64,
    data: &[u8],
) -> Result<()> {
    for segment in segments {
        let slot = &slots[segment.slot];
        if slot.finalized {
            continue;
        }
        let part_file = handles.get_mut(segment.slot, &slot.part_path)?;
        let begin = usize::try_from(slot.offset + segment.local - piece_start)?;
        let end = begin + usize::try_from(segment.length)?;
        part_file.seek(SeekFrom::Start(segment.local))?;
        part_file.write_all(&data[begin..end])?;
    }

    for segment in segments {
        let slot = &mut slots[segment.slot];
        if slot.finalized || slot.remaining_pieces == 0 {
            continue;
        }
        slot.remaining_pieces -= 1;
        if slot.remaining_pieces > 0 {
            continue;
        }
        let part_file = handles.take(segment.slot, &slot.part_path)?;
        publish_slot(slot, part_file)?;
    }

    Ok(())
}

/// Event delivered to the download loop on each iteration.
enum LoopEvent {
    Piece(PieceResult),
    Tick,
    Closed,
}

/// Single file entry in multi-file torrent.
#[derive(Deserialize)]
struct BencodeFile {
    // Size of this file in bytes
    length: u64,
    // Path components for this file
    path: Vec<String>,
    // BEP 47 file attributes ('p' marks a virtual padding file)
    #[serde(default)]
    attr: String,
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
    // Web seed URLs (BEP 19), one URL or a list of them
    #[serde(rename = "url-list", default)]
    url_list: Option<Value>,
    // Informations about file
    info: BencodeInfo,
}

impl BencodeInfo {
    /// Calculates total length from either single-file length or multi-file sum.
    fn total_length(&self) -> Result<u64> {
        if self.length.is_some() && self.files.is_some() {
            return Err(anyhow!("torrent has both length and files"));
        }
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
    ///
    /// The offset of each file in the torrent's data is summed up once here.
    fn file_list(&self) -> Result<Vec<FileInfo>> {
        let Some(files) = &self.files else {
            return Ok(Vec::new());
        };
        let mut offset = 0u64;
        let mut list = Vec::with_capacity(files.len());
        for f in files {
            let next_offset = offset
                .checked_add(f.length)
                .ok_or_else(|| anyhow!("torrent file sizes overflow"))?;
            let pad = f.attr.contains('p');
            list.push(FileInfo {
                length: f.length,
                offset,
                path: f.path.clone(),
                pad,
                selected: !pad,
            });
            offset = next_offset;
        }
        Ok(list)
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

    /// Total size of the torrent's data in bytes.
    pub fn length(&self) -> u64 {
        self.length
    }

    /// Returns true if this is a multi-file torrent.
    pub fn is_multi_file(&self) -> bool {
        self.multi_file
    }

    /// Returns the list of files for multi-file torrents.
    pub fn files(&self) -> &[FileInfo] {
        &self.files
    }

    /// Pick the files to download from `--files` patterns.
    ///
    /// A pattern is either a list of file indices (`1,3,5-7`) or a
    /// case-insensitive name with `*` wildcards (`*.iso`, `dir/*`), matched
    /// against the file path inside the torrent and against its name. Without
    /// patterns every file is kept.
    ///
    /// # Arguments
    ///
    /// * `patterns` - Patterns from the command line.
    pub fn select_files(&mut self, patterns: &[String]) -> Result<()> {
        if patterns.is_empty() {
            return Ok(());
        }

        // A single-file torrent is file 0, named after the torrent
        if !self.multi_file {
            for pattern in patterns {
                let matched = if is_index_pattern(pattern) {
                    !parse_index_pattern(pattern, 1)?.is_empty()
                } else {
                    wildcard_match(&pattern.to_lowercase(), &self.name.to_lowercase())
                };
                if !matched {
                    return Err(anyhow!("--files '{}' matched no files", pattern));
                }
            }
            return Ok(());
        }

        let real_indices: Vec<usize> = self
            .files
            .iter()
            .enumerate()
            .filter(|(_, file)| !file.pad)
            .map(|(index, _)| index)
            .collect();
        for file in &mut self.files {
            file.selected = false;
        }
        for pattern in patterns {
            let mut matched = 0;
            if is_index_pattern(pattern) {
                for index in parse_index_pattern(pattern, real_indices.len())? {
                    self.files[real_indices[index]].selected = true;
                    matched += 1;
                }
            } else {
                let pattern = pattern.to_lowercase();
                for file in self.files.iter_mut().filter(|file| !file.pad) {
                    let path = file.display_path().to_lowercase();
                    let name = file
                        .path
                        .last()
                        .map(|name| name.to_lowercase())
                        .unwrap_or_default();
                    if wildcard_match(&pattern, &path) || wildcard_match(&pattern, &name) {
                        file.selected = true;
                        matched += 1;
                    }
                }
            }
            if matched == 0 {
                return Err(anyhow!("--files '{}' matched no files", pattern));
            }
        }

        Ok(())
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
        self.multi_file = bencode.info.files.is_some();
        self.files = bencode.info.file_list()?;
        self.check_paths()?;
        // Web seeds serve the same files over HTTP when the swarm is too thin
        add_web_seeds_from_url_list(&mut self.web_seeds, bencode.url_list.as_ref());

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
        // `ws=` web seeds serve the files without any peer at all
        for seed in &magnet_info.web_seeds {
            add_web_seed(&mut self.web_seeds, seed.as_bytes());
        }

        let peer_id = Self::generate_peer_id();

        self.discover_peers(&peer_id)?;
        self.peer_id = peer_id.clone();

        // Metadata only comes from peers, so a web seed alone cannot replace them
        if self.peers.is_empty() {
            return Err(anyhow!(
                "no peers found for the magnet link; metadata can only be fetched from peers"
            ));
        }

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
        self.multi_file = info.files.is_some();
        self.files = info.file_list()?;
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
            self.allow_local_network,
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
            // A web seed serves the whole torrent over HTTP, so a swarm is not
            // needed once the metadata is known
            if !self.web_seeds.is_empty() {
                info!(
                    "No peers found; downloading from {} web seed(s)...",
                    self.web_seeds.len()
                );
                self.dht = dht;
                return Ok(());
            }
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
    ///
    /// Only the selected files are written, each into a sparse `<file>.part`
    /// beside it: a file is renamed into place as soon as its last piece
    /// verifies, so finished files survive a stall, a kill or a crash and the
    /// same command picks up where it stopped. Memory holds one piece per
    /// worker downloading: queued and finished pieces stay on disk.
    pub fn download(&mut self) -> Result<()> {
        // Shared with every worker: endgame flag, received bytes, completed pieces
        let state = Arc::new(DownloadState::new(self.pieces_hashes.len()));
        // However this function returns, the workers hang up and exit
        let _stop_workers = StopWorkers(&state);

        // One slot per selected file, in torrent order
        let mut slots = self.build_slots()?;

        // An empty file needs no pieces: create it and drop it from the slots
        for slot in slots.iter().filter(|slot| slot.length == 0) {
            create_parent(&slot.final_path)?;
            File::create(&slot.final_path).map_err(|e| {
                anyhow!(
                    "could not create file '{}': {}",
                    slot.final_path.display(),
                    e
                )
            })?;
        }
        slots.retain(|slot| slot.length > 0);

        // Pieces holding bytes of a selected file. A piece straddling a selected
        // and an unselected file is wanted all the same: it carries bytes of
        // both, and the ones outside the selection are dropped when writing
        let mut wanted = vec![false; self.pieces_hashes.len()];
        let mut wanted_count = 0usize;
        let mut wanted_bytes = 0u64;
        for (index, flag) in wanted.iter_mut().enumerate() {
            let start = self.get_piece_offset(index as u32);
            let end = start + u64::from(self.get_piece_length(index as u32)?);
            // The slots are sorted by offset: the first one ending past the
            // piece start tells whether any file holds bytes of the piece
            let first = slots.partition_point(|slot| slot.offset + slot.length <= start);
            if slots.get(first).is_some_and(|slot| slot.offset < end) {
                *flag = true;
                wanted_count += 1;
                wanted_bytes += end - start;
            }
        }

        // Nothing to fetch: the selection was all empty files
        if wanted_count == 0 {
            return Ok(());
        }

        let resumed = self.verify_existing_slots(&mut slots, &wanted, wanted_count, &state)?;
        if resumed > 0 {
            info!("Resuming download: {} pieces already verified", resumed);
        }

        // Pieces each file still waits for. One whose pieces all came back from
        // its .part file is finished, and is published before anything is asked
        // of the swarm
        let mut remaining_pieces = vec![0u32; slots.len()];
        for (index, flag) in wanted.iter().enumerate() {
            if !*flag {
                continue;
            }
            let piece = index as u32;
            if state.is_completed(piece) {
                continue;
            }
            let start = self.get_piece_offset(piece);
            let end = start + u64::from(self.get_piece_length(piece)?);
            for segment in piece_segments(&slots, start, end) {
                if !slots[segment.slot].finalized {
                    remaining_pieces[segment.slot] += 1;
                }
            }
        }
        for (slot, remaining) in slots.iter_mut().zip(remaining_pieces) {
            if slot.finalized {
                continue;
            }
            slot.remaining_pieces = remaining;
            if remaining > 0 {
                continue;
            }
            // Every piece is verified in the .part file: publish it as it is
            let part_file = OpenOptions::new()
                .write(true)
                .open(&slot.part_path)
                .map_err(|e| anyhow!("could not open '{}': {}", slot.part_path.display(), e))?;
            publish_slot(slot, part_file)?;
        }

        // Everything selected is already verified and published on disk
        if resumed == wanted_count {
            return Ok(());
        }

        // Say how much of the torrent this run fetches: a selection downloads a
        // subset of the pieces
        if wanted_count == self.pieces_hashes.len() {
            println!("Downloading {:?} ({} pieces)", self.name, wanted_count);
        } else {
            println!(
                "Downloading {:?} ({} of {} pieces)",
                self.name,
                wanted_count,
                self.pieces_hashes.len()
            );
        }

        // Pre-create and size each sparse `.part` file without holding all file
        // descriptors open simultaneously (handles are cached on demand below)
        for slot in slots.iter().filter(|slot| !slot.finalized) {
            create_parent(&slot.final_path)?;
            let part_file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(&slot.part_path)
                .map_err(|e| anyhow!("could not open '{}': {}", slot.part_path.display(), e))?;
            part_file.set_len(slot.length)?;
        }
        let mut part_handles = PartHandleCache::new();

        // A magnet link already found peers to fetch its metadata
        if self.peers.is_empty() {
            let peer_id = self.peer_id.clone();
            self.discover_peers(&peer_id)?;
        }

        // Create work pieces channel
        let work_chan: (Sender<PieceWork>, Receiver<PieceWork>) = unbounded();

        // Create result pieces channel
        let result_chan: (Sender<PieceResult>, Receiver<PieceResult>) = unbounded();

        // Create and send pieces to work channel, wanted ones only
        for (index, piece_hash) in self.pieces_hashes.iter().enumerate() {
            // Skip pieces no selected file holds, and ones already verified
            if !wanted[index] || state.is_completed(index as u32) {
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
        // Web seeds pull their pieces from the same queue. They are not joined
        // either: the finished flag sends them home
        let web_seed_workers = self.spawn_web_seeds(&work_chan, &result_chan, &state);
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

        // Create progress bar, counting the bytes of the wanted pieces only
        let pb = ProgressBar::new(wanted_bytes);
        pb.set_style(
            ProgressStyle::default_bar()
                .template(
                    "{spinner:.green} {bytes}/{total_bytes} [{bar:35.cyan/blue}] {percent}% {msg}",
                )
                .expect("Failed to set progress style")
                .progress_chars("#>-"),
        );
        // Cleared whichever way this download returns
        let _finish_bar = FinishBar(&pb);

        // On resume, start the progress bar at the bytes already verified. The
        // bar is set rather than incremented, and its own ETA is dropped: it
        // steps once per piece, and on a resumed download it would jump
        let mut resumed_bytes: u64 = 0;
        for (index, flag) in wanted.iter().enumerate() {
            if *flag && state.is_completed(index as u32) {
                resumed_bytes += u64::from(self.get_piece_length(index as u32)?);
            }
        }
        pb.set_position(resumed_bytes);
        pb.reset_eta();
        pb.set_message("starting...");

        // Build torrent
        let mut nb_pieces_downloaded = resumed;
        // Received bytes as of the last stall window
        let mut bytes_at_last_window = state.received_bytes.load(Ordering::Relaxed);
        // Conserve the session across brief stalls on sparse swarms; only abort
        // after MAX_CONSECUTIVE_STALLS windows without new data
        let mut consecutive_stalls: u32 = 0;
        // Windows in a row without a completed piece, the other way a download stalls
        let mut piece_stalls: u32 = 0;
        // The 1-second tick, and when the last 60-second stall window began
        let ticker = crossbeam_channel::tick(TICK);
        let mut last_window = Instant::now();
        // Received bytes over the last seconds: a rate that neither steps once
        // per piece nor spikes after a resume
        let mut rate_samples: VecDeque<(Instant, u64)> =
            VecDeque::from([(Instant::now(), state.received_bytes.load(Ordering::Relaxed))]);
        while nb_pieces_downloaded < wanted_count {
            // Activate endgame when few pieces remain
            let remaining = wanted_count - nb_pieces_downloaded;
            if remaining <= ENDGAME_PIECES && !state.endgame.load(Ordering::Relaxed) {
                state.endgame.store(true, Ordering::Relaxed);
                warn!("Entering endgame mode: {} pieces remaining", remaining);
                // Hand every missing piece out again: the tail of a download is
                // slow because one peer at a time is asked for it, so let several
                // peers fetch each piece and keep whichever arrives first
                self.requeue_missing(&wanted, &state, &work_chan.0);
            }

            // Wait for either a finished piece or the 1-second tick. The tick is
            // not the 60-second stall window: redrawing the bar and tending the
            // swarm can never count as a stall
            let event = crossbeam_channel::select! {
                recv(result_chan.1) -> received => match received {
                    Ok(piece) => LoopEvent::Piece(piece),
                    Err(_) => LoopEvent::Closed,
                },
                recv(ticker) -> _ => LoopEvent::Tick,
            };
            let piece_result = match event {
                LoopEvent::Piece(piece_result) => {
                    // A piece landed: whatever was stalling is moving again
                    consecutive_stalls = 0;
                    piece_stalls = 0;
                    last_window = Instant::now();
                    piece_result
                }
                LoopEvent::Tick => {
                    // Peers a peer advertised through PEX join the swarm here,
                    // filtered through the local-network guard and deduplicated
                    // against the peers already carrying a worker
                    let pex_peers: Vec<Peer> = state
                        .take_pex_peers()
                        .into_iter()
                        .filter(|peer| {
                            is_allowed_peer(peer.ip, peer.port, self.allow_local_network)
                        })
                        .collect();
                    if !pex_peers.is_empty() {
                        let added = self.refill_workers(
                            pex_peers,
                            &mut known_peers,
                            &mut workers,
                            &work_chan,
                            &result_chan,
                            &state,
                        );
                        if added > 0 {
                            info!("{} new peer(s) from PEX", added);
                        }
                    }

                    // Keep the swarm topped up. The lookup takes seconds, and
                    // piece results would pile up in memory if this loop waited
                    // for it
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

                    // Redraw the bar once a second: bytes and pieces step per
                    // piece, the rate and ETA are averaged over the last seconds
                    let received = state.received_bytes.load(Ordering::Relaxed);
                    let now = Instant::now();
                    rate_samples.push_back((now, received));
                    while rate_samples.len() > 2
                        && now.duration_since(rate_samples[0].0) > RATE_WINDOW
                    {
                        rate_samples.pop_front();
                    }
                    let span = now.duration_since(rate_samples[0].0).as_secs_f64();
                    let rate = if span > 0.0 {
                        received.saturating_sub(rate_samples[0].1) as f64 / span
                    } else {
                        0.0
                    };
                    let remaining_bytes = wanted_bytes.saturating_sub(pb.position());
                    let eta = if rate >= 1.0 {
                        format_eta((remaining_bytes as f64 / rate).ceil() as u64)
                    } else {
                        "--".to_string()
                    };
                    let live = workers
                        .iter()
                        .chain(web_seed_workers.iter())
                        .filter(|handle| !handle.is_finished())
                        .count();
                    pb.set_message(format!(
                        "{} · ETA {} · {} peers · {} pieces left",
                        format_rate(rate),
                        eta,
                        live,
                        remaining
                    ));

                    // The 60-second window, checked on a tick that is due for it
                    if last_window.elapsed() >= STALL_WINDOW {
                        // Reset first: every branch below is one window's verdict
                        last_window = Instant::now();
                        // Two ways to give up: nothing arriving at all, or data
                        // arriving that never completes a piece
                        piece_stalls += 1;
                        if piece_stalls >= MAX_PIECE_STALLS {
                            return Err(anyhow!(
                                "download stalled: no piece completed in {}s ({} of {} done); {}",
                                u64::from(MAX_PIECE_STALLS) * STALL_WINDOW.as_secs(),
                                nb_pieces_downloaded,
                                wanted_count,
                                resume_hint()
                            ));
                        }

                        if received > bytes_at_last_window {
                            // Data is still arriving, just slower than a piece per window
                            info!(
                                "No piece completed in {}s, but {} bytes arrived: continuing",
                                STALL_WINDOW.as_secs(),
                                received - bytes_at_last_window
                            );
                            bytes_at_last_window = received;
                            consecutive_stalls = 0;
                            // Hand the missing pieces out again: a piece no live
                            // peer has will otherwise be retried by the same
                            // peers forever
                            self.requeue_missing(&wanted, &state, &work_chan.0);
                        } else {
                            // The peers in hand may be spent: ask the swarm for
                            // others before the session gives up on it. A second
                            // lookup would cancel one already running, and with
                            // no data arriving there is nothing to fall behind on
                            let added =
                                if peer_lookup.is_none() && Self::has_worker_room(&mut workers) {
                                    last_peer_lookup = Instant::now();
                                    let candidates = dht::merge_dht_peers(
                                        vec![],
                                        self.dht.as_deref(),
                                        &self.info_hash,
                                    );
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
                                self.requeue_missing(&wanted, &state, &work_chan.0);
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
                                    u64::from(MAX_CONSECUTIVE_STALLS) * STALL_WINDOW.as_secs(),
                                    nb_pieces_downloaded,
                                    wanted_count,
                                    resume_hint()
                                ));
                            }
                            // Nothing arrived: hand the missing pieces out again
                            // so several peers work on each one before giving up,
                            // keeping the session alive through a transient gap
                            self.requeue_missing(&wanted, &state, &work_chan.0);
                        }
                    }
                    // Redrawn and tended: back to waiting for a piece
                    continue;
                }
                // Only this loop holds a sender, so a closed channel means the
                // workers are all gone and no piece can arrive any more
                LoopEvent::Closed => {
                    return Err(anyhow!(
                        "download stopped: piece channel closed ({} of {} done); {}",
                        nb_pieces_downloaded,
                        wanted_count,
                        resume_hint()
                    ));
                }
            };

            // Drop a piece the endgame already delivered from another peer.
            // Only this loop marks pieces, so the check cannot race
            if state.is_completed(piece_result.index) {
                continue;
            }

            // Persist the verified bytes into the selected `.part` files,
            // dropping any bytes that land in an unselected file, and publish
            // any file whose last piece just landed
            let start = self.get_piece_offset(piece_result.index);
            let end = start + u64::from(piece_result.length);
            let segments = piece_segments(&slots, start, end);
            write_and_publish_piece(
                &mut slots,
                &mut part_handles,
                &segments,
                start,
                &piece_result.data,
            )?;
            state.mark_completed(piece_result.index);

            // Update progress bar
            pb.inc(u64::from(piece_result.length));

            // Update number of pieces downloaded
            nb_pieces_downloaded += 1;
        }

        Ok(())
    }

    /// Verify already-present finalized and `.part` files on disk, marking
    /// every matching wanted piece completed and returning how many matched.
    fn verify_existing_slots(
        &self,
        slots: &mut [FileSlot],
        wanted: &[bool],
        wanted_count: usize,
        state: &DownloadState,
    ) -> Result<usize> {
        // A file already on disk at its full length may have been finished by
        // an earlier run: its pieces are still hashed below before trusting it
        for slot in slots.iter_mut() {
            slot.finalized = std::fs::metadata(&slot.final_path)
                .is_ok_and(|meta| meta.is_file() && meta.len() == slot.length);
        }
        let mut on_disk: Vec<bool> = slots
            .iter()
            .map(|slot| slot.finalized || slot.part_path.exists())
            .collect();

        // Resume from what is on disk: re-hash every wanted piece held there.
        // A finished file of the right length is hashed too, so a stale or
        // corrupt one is written again instead of being kept
        let mut corrupt: Vec<usize> = Vec::new();
        if on_disk.iter().any(|&present| present) {
            let pb = ProgressBar::new(wanted_count as u64);
            pb.set_style(
                ProgressStyle::default_bar()
                    .template("{spinner:.green} Verifying [{bar:40.cyan/blue}] {pos}/{len} pieces")
                    .expect("Failed to set progress style")
                    .progress_chars("#>-"),
            );
            // Cleared whichever way verification returns
            let _finish_bar = FinishBar(&pb);

            let mut read_handles: Vec<Option<(File, u64)>> =
                (0..slots.len()).map(|_| None).collect();
            let mut buffer = vec![0u8; self.piece_length as usize];
            let mut next_close = 0usize;

            for (index, flag) in wanted.iter().enumerate() {
                if !*flag {
                    continue;
                }
                pb.inc(1);
                let piece = index as u32;
                let piece_len = self.get_piece_length(piece)? as usize;
                let start = self.get_piece_offset(piece);
                let end = start + piece_len as u64;

                // Release handles for slots this scan has moved past
                while next_close < slots.len()
                    && slots[next_close].offset + slots[next_close].length <= start
                {
                    read_handles[next_close] = None;
                    next_close += 1;
                }

                let segments = piece_segments(slots, start, end);
                // A piece reaching into an unselected file cannot be checked from
                // what is on disk: it is fetched again
                if !fully_covered(slots, &self.files, &segments, start, end) {
                    continue;
                }
                // If an overlapping neighbour has no file on disk yet, the piece
                // is simply missing — do not blame an already-finalized neighbour
                if segments.iter().any(|segment| !on_disk[segment.slot]) {
                    continue;
                }
                if !read_piece(
                    slots,
                    &mut read_handles,
                    &segments,
                    start,
                    &mut buffer[..piece_len],
                ) {
                    continue;
                }
                if Sha1::digest(&buffer[..piece_len]).as_slice()
                    == self.pieces_hashes[index].as_slice()
                {
                    state.mark_completed(piece);
                    continue;
                }
                // Only blame finalized files when every segment came from one; an
                // unfinished .part neighbour with holes simply hasn't fetched this
                // straddling piece yet
                if segments.iter().all(|segment| slots[segment.slot].finalized) {
                    for segment in &segments {
                        if slots[segment.slot].finalized {
                            slots[segment.slot].finalized = false;
                            read_handles[segment.slot] = None;
                            on_disk[segment.slot] = slots[segment.slot].part_path.exists();
                            corrupt.push(segment.slot);
                        }
                    }
                }
            }
        }

        // A file found corrupt is replaced whole, holes included, so every piece
        // it holds is fetched again
        for slot_index in corrupt {
            let slot = &slots[slot_index];
            let piece_length = u64::from(self.piece_length);
            let first = slot.offset / piece_length;
            let last = (slot.offset + slot.length - 1) / piece_length;
            for piece in first..=last {
                if wanted.get(piece as usize).copied().unwrap_or(false) {
                    state.clear_completed(piece as u32);
                }
            }
        }

        Ok(wanted
            .iter()
            .enumerate()
            .filter(|(index, flag)| **flag && state.is_completed(*index as u32))
            .count())
    }

    /// One slot per selected file, in torrent order.
    fn build_slots(&self) -> Result<Vec<FileSlot>> {
        if !self.multi_file {
            return Ok(vec![FileSlot::new(
                self.destination.clone(),
                0,
                self.length,
            )]);
        }

        let mut slots = Vec::new();
        for file in self.files.iter().filter(|file| file.selected && !file.pad) {
            let final_path = file_path_within(&self.destination, &file.path)?;
            slots.push(FileSlot::new(final_path, file.offset, file.length));
        }
        Ok(slots)
    }

    /// Set the path the download is written to: the output file of a
    /// single-file torrent, or the directory of a multi-file one.
    ///
    /// # Arguments
    ///
    /// * `destination` - Path the download is published at.
    pub fn set_destination(&mut self, destination: PathBuf) {
        self.destination = destination;
    }

    /// Allow or refuse addresses on a local network.
    ///
    /// Off by default: a torrent's tracker and peer lists are attacker-chosen,
    /// and a public swarm has no business naming 127.0.0.1 or a LAN host.
    ///
    /// # Arguments
    ///
    /// * `allow` - Whether local network addresses may be dialed.
    pub fn set_allow_local_network(&mut self, allow: bool) {
        self.allow_local_network = allow;
    }

    /// Paths the selected files are finalized at.
    pub fn target_paths(&self) -> Result<Vec<PathBuf>> {
        if !self.multi_file {
            return Ok(vec![self.destination.clone()]);
        }
        self.files
            .iter()
            .filter(|file| file.selected && !file.pad)
            .map(|file| file_path_within(&self.destination, &file.path))
            .collect()
    }

    /// Paths of the selected files already on disk, which the download would
    /// replace; the caller asks before it does.
    pub fn existing_targets(&self) -> Result<Vec<PathBuf>> {
        Ok(self
            .target_paths()?
            .into_iter()
            .filter(|path| path.exists())
            .collect())
    }

    /// Whether a selected file still has its `.part` file on disk.
    ///
    /// That is what an interrupted download leaves behind, and rerunning the
    /// same command picks it up: nothing is worth asking about then.
    pub fn has_partial_files(&self) -> Result<bool> {
        Ok(self
            .target_paths()?
            .iter()
            .any(|path| part_path_for(path).exists()))
    }

    /// Send every piece that has not been received yet to the work channel again,
    /// once the work channel has drained.
    ///
    /// # Arguments
    ///
    /// * `state` - Download state telling which pieces are done.
    /// * `work_tx` - Channel the workers take their work from.
    fn requeue_missing(&self, wanted: &[bool], state: &DownloadState, work_tx: &Sender<PieceWork>) {
        // Pieces from the last requeue are still waiting: at most one copy of each
        // missing piece sits in the queue
        if !work_tx.is_empty() {
            return;
        }
        for (index, piece_hash) in self.pieces_hashes.iter().enumerate() {
            let piece_index = index as u32;
            if !wanted[index] || state.is_completed(piece_index) {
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
                self.private,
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

    /// Start one web seed thread per URL, up to `MAX_WEBSEEDS` at once.
    ///
    /// # Arguments
    ///
    /// * `work_chan` - Channel the web seeds take their work from.
    /// * `result_chan` - Channel the web seeds report finished pieces on.
    /// * `state` - Download state shared with the web seeds.
    fn spawn_web_seeds(
        &self,
        work_chan: &(Sender<PieceWork>, Receiver<PieceWork>),
        result_chan: &(Sender<PieceResult>, Receiver<PieceResult>),
        state: &Arc<DownloadState>,
    ) -> Vec<JoinHandle<()>> {
        if self.web_seeds.is_empty() {
            return Vec::new();
        }

        let files: Vec<WebSeedFile> = self
            .files
            .iter()
            .map(|file| WebSeedFile {
                path: file.path.clone(),
                offset: file.offset,
                length: file.length,
                pad: file.pad,
            })
            .collect();
        let context = Arc::new(WebSeedContext {
            name: self.name.clone(),
            piece_length: self.piece_length,
            total_length: self.length,
            files,
        });

        info!(
            "Using {} web seed(s)",
            self.web_seeds.len().min(webseed::MAX_WEBSEEDS)
        );

        let allow_local = self.allow_local_network;
        self.web_seeds
            .iter()
            .take(webseed::MAX_WEBSEEDS)
            .filter_map(|seed| {
                let base = seed.clone();
                let context = Arc::clone(&context);
                let work_chan = work_chan.clone();
                let result_chan = result_chan.clone();
                let state = Arc::clone(state);
                thread::Builder::new()
                    .name("web-seed".to_string())
                    .spawn(move || {
                        webseed::run(base, context, work_chan, result_chan, state, allow_local)
                    })
                    .inspect_err(|e| warn!("Could not start a web seed: {}", e))
                    .ok()
            })
            .collect()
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

    /// Check that every file path in the torrent stays inside the destination,
    /// and that no two files land on the same path.
    ///
    /// Runs as soon as the file list is read, before any tracker, DHT or peer
    /// traffic, so a hostile torrent fails with the real reason. Sanitising a
    /// component can make two different names equal, and one file would then
    /// overwrite the other.
    fn check_paths(&self) -> Result<()> {
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for file_info in &self.files {
            // BEP 47 padding files are never written to disk and legitimately
            // share paths like `.pad/<size>` across multiple entries
            if file_info.pad {
                continue;
            }
            let mut relative = PathBuf::new();
            for component in &file_info.path {
                let safe = safe_component(component).ok_or_else(|| {
                    anyhow!("torrent contains an unsafe path component: {:?}", component)
                })?;
                relative.push(safe);
            }
            if !seen.insert(relative.clone()) {
                return Err(anyhow!(
                    "torrent lists the same file twice: '{}'",
                    relative.display()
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
