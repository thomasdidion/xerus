//! # Web Seeds (BEP 19)
//!
//! A web seed is an HTTP server holding the same files as the torrent. It is
//! used when the swarm is thin, or when there is no swarm at all: a torrent
//! with a `url-list` and a magnet link with `ws=` parameters can be fetched
//! straight from it.
//!
//! ## How a Piece Is Fetched
//!
//! 1. **Map** the piece onto the files it overlaps, skipping empty files
//! 2. **Request** each file segment as an HTTP byte range, in chunks of at
//!    most 1 MiB, so a stalled request cannot hang a whole piece
//! 3. **Assemble** the chunks into the piece and verify its SHA-1 hash
//! 4. **Hand back** the piece, or re-enqueue it for the peers on any failure
//!
//! ## URLs
//!
//! The torrent name and the file path components are percent-encoded segment
//! by segment: a web seed is an HTTP server, so its URLs are built with `Url`
//! and never with the filesystem rules of `safe_component`.

use crate::peer;
use crate::piece::{DownloadState, PieceResult, PieceWork};

use anyhow::{Result, anyhow};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use log::{debug, warn};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::header::{CONTENT_RANGE, RANGE};
use sha1::{Digest, Sha1};
use url::Url;

use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

/// Web seeds downloading at once.
pub const MAX_WEBSEEDS: usize = 4;
// Largest byte range asked of a web seed in one request
const CHUNK_SIZE: u64 = 1024 * 1024;
// How long a web seed waits on an empty work queue before checking the end
const WORK_POLL: Duration = Duration::from_secs(1);
// Failures in a row after which a web seed is given up on for the run
const MAX_CONSECUTIVE_FAILURES: u32 = 3;
// How long a web seed waits to connect, and how long one <=1 MiB chunk request may take
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// One file of the torrent, laid out as the web seed serves it.
pub struct WebSeedFile {
    /// Path components below the torrent name
    pub path: Vec<String>,
    /// Offset of this file in the torrent
    pub offset: u64,
    /// Size of this file in bytes
    pub length: u64,
    /// Whether this entry is a BEP 47 virtual padding file (all zero bytes)
    pub pad: bool,
}

/// What a web seed thread needs to know about the torrent.
pub struct WebSeedContext {
    /// Torrent name, the directory a multi-file torrent is served under
    pub name: String,
    /// Size of each piece in bytes
    pub piece_length: u32,
    /// Total size of all files in bytes
    pub total_length: u64,
    /// File list, empty for a single-file torrent
    pub files: Vec<WebSeedFile>,
}

/// Download pieces from one web seed until the download ends.
///
/// # Arguments
///
/// * `base` - The web seed's base URL.
/// * `context` - Torrent layout, so pieces map onto the files served.
/// * `work_chan` - Channel the web seed takes its work from.
/// * `result_chan` - Channel the web seed reports finished pieces on.
/// * `state` - Download state shared with the download loop.
/// * `allow_local` - Whether web seeds on a local network are allowed.
pub fn run(
    base: String,
    context: Arc<WebSeedContext>,
    work_chan: (Sender<PieceWork>, Receiver<PieceWork>),
    result_chan: (Sender<PieceResult>, Receiver<PieceResult>),
    state: Arc<DownloadState>,
    allow_local: bool,
) {
    if let Err(e) = peer::validate_http_host(&base, allow_local) {
        warn!("Skipping web seed {}: {}", base, e);
        return;
    }

    let mut builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT);
    if !allow_local {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    let client = match builder.build() {
        Ok(client) => client,
        Err(e) => {
            warn!("Could not build the web seed client: {}", e);
            return;
        }
    };

    // Failures in a row, the web seed is left alone after the last one
    let mut failures: u32 = 0;
    while !state.finished.load(Ordering::Relaxed) {
        let mut piece_work: PieceWork = match work_chan.1.recv_timeout(WORK_POLL) {
            Ok(piece_work) => piece_work,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if state.finished.load(Ordering::Relaxed) {
            return;
        }
        // A copy of a piece another worker already delivered
        if state.is_completed(piece_work.index) {
            continue;
        }

        match fetch_piece(&client, &base, &context, &piece_work, &state) {
            Ok(data) => {
                failures = 0;
                let piece_result = PieceResult::new(piece_work.index, piece_work.length, data);
                if result_chan.0.send(piece_result).is_err() {
                    return;
                }
            }
            Err(e) => {
                debug!(
                    "Web seed {} failed on piece {}: {}",
                    base, piece_work.index, e
                );
                // The piece goes back to the queue before this thread leaves it,
                // so a web seed that cannot serve it does not strand it
                piece_work.reset();
                if work_chan.0.send(piece_work).is_err() {
                    return;
                }
                failures += 1;
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    warn!(
                        "Giving up on web seed {} after {} failures in a row",
                        base, failures
                    );
                    return;
                }
            }
        }
    }
}

/// Fetch and verify one piece from a web seed.
///
/// # Arguments
///
/// * `client` - HTTP client, shared by every request of this web seed.
/// * `base` - The web seed's base URL.
/// * `context` - Torrent layout.
/// * `piece_work` - The piece to fetch.
/// * `state` - Download state the progress is reported to.
fn fetch_piece(
    client: &Client,
    base: &str,
    context: &WebSeedContext,
    piece_work: &PieceWork,
    state: &DownloadState,
) -> Result<Vec<u8>> {
    let base = Url::parse(base).map_err(|_| anyhow!("invalid web seed URL"))?;
    let piece_offset = u64::from(piece_work.index) * u64::from(context.piece_length);
    let piece_length = u64::from(piece_work.length);
    let piece_end = piece_offset + piece_length;

    // Assembled in file order, so the piece comes out in torrent order
    let mut data: Vec<u8> = Vec::with_capacity(piece_work.length as usize);

    if context.files.is_empty() {
        // Single-file torrent: the name is the file, unless the base already
        // names it, which is the case when its path does not end with a slash
        let url = if base.path().ends_with('/') {
            append_segments(&base, [context.name.as_str()])?
        } else {
            base
        };
        fetch_range(
            client,
            &url,
            piece_offset,
            piece_length,
            context.total_length,
            &mut data,
            state,
        )?;
    } else {
        for file in &context.files {
            // An empty file holds no byte of the piece and no URL worth asking for
            if file.length == 0 {
                continue;
            }
            let start = piece_offset.max(file.offset);
            let end = piece_end.min(file.offset + file.length);
            if start >= end {
                continue;
            }
            // BEP 47 padding files are virtual zero bytes, never fetched over HTTP
            if file.pad {
                let pad_len = usize::try_from(end - start)?;
                data.resize(data.len() + pad_len, 0);
                continue;
            }
            // The name is the directory the files sit under, so a base that does
            // not end with a slash is taken as the root it names
            let url = append_segments(
                &base,
                std::iter::once(context.name.as_str()).chain(file.path.iter().map(String::as_str)),
            )?;
            fetch_range(
                client,
                &url,
                start - file.offset,
                end - start,
                file.length,
                &mut data,
                state,
            )?;
        }
    }

    if data.len() != piece_work.length as usize {
        return Err(anyhow!(
            "web seed served {} bytes for a {} byte piece",
            data.len(),
            piece_work.length
        ));
    }
    if Sha1::digest(&data).as_slice() != piece_work.hash.as_slice() {
        return Err(anyhow!(
            "piece {} from web seed failed verification",
            piece_work.index
        ));
    }

    Ok(data)
}

/// Append path segments to a base URL, percent-encoding each one.
///
/// # Arguments
///
/// * `base` - The web seed's base URL.
/// * `segments` - Segments to append below it.
fn append_segments<I>(base: &Url, segments: I) -> Result<Url>
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|_| anyhow!("web seed URL cannot be a base: {}", base))?
        // A trailing slash would otherwise leave a double slash in the path
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

/// Fetch `length` bytes at `start_offset` of one file, appending them to `data`.
///
/// # Arguments
///
/// * `client` - HTTP client.
/// * `url` - The file's URL on the web seed.
/// * `start_offset` - Offset of the range in the file.
/// * `length` - Number of bytes wanted.
/// * `file_length` - Size of the file, so a whole-file answer can be told apart.
/// * `data` - Piece buffer the bytes are appended to.
/// * `state` - Download state the progress is reported to.
fn fetch_range(
    client: &Client,
    url: &Url,
    start_offset: u64,
    length: u64,
    file_length: u64,
    data: &mut Vec<u8>,
    state: &DownloadState,
) -> Result<()> {
    let mut fetched: u64 = 0;
    while fetched < length {
        let chunk_length = (length - fetched).min(CHUNK_SIZE);
        let chunk = fetch_chunk(
            client,
            url,
            start_offset + fetched,
            chunk_length,
            file_length,
        )?;
        data.extend_from_slice(&chunk);
        // Report it as it arrives: a piece big enough to take a while must not
        // look like a stalled download to the stall detection in the loop
        state
            .received_bytes
            .fetch_add(chunk_length, Ordering::Relaxed);
        fetched += chunk_length;
    }
    Ok(())
}

/// Fetch one byte range of one file, as its own HTTP request.
///
/// # Arguments
///
/// * `client` - HTTP client.
/// * `url` - The file's URL on the web seed.
/// * `start` - First byte wanted, counted from the start of the file.
/// * `length` - Number of bytes wanted.
/// * `file_length` - Size of the file: a `200 OK` is only accepted when the
///   whole file was asked for in one request.
fn fetch_chunk(
    client: &Client,
    url: &Url,
    start: u64,
    length: u64,
    file_length: u64,
) -> Result<Vec<u8>> {
    let end = start + length - 1;
    let response = client
        .get(url.clone())
        .header(RANGE, format!("bytes={}-{}", start, end))
        .send()
        .map_err(|e| anyhow!("could not reach {}: {}", url, e))?;

    let status = response.status();
    if status == StatusCode::PARTIAL_CONTENT {
        // The range asked for, not some other part of the file
        let content_range = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        if !content_range.starts_with(&format!("bytes {}-", start)) {
            return Err(anyhow!(
                "{} answered {} with content-range {:?} for bytes {}-{}",
                url,
                status,
                content_range,
                start,
                end
            ));
        }
    } else if !(status == StatusCode::OK && start == 0 && length == file_length) {
        // Ranges are mandatory for a web seed, except for a small whole file
        return Err(anyhow!(
            "{} answered {} for bytes {}-{}",
            url,
            status,
            start,
            end
        ));
    }

    // Read one byte past the range: a longer body is the web seed's mistake
    let mut chunk = Vec::with_capacity(length as usize);
    response
        .take(length + 1)
        .read_to_end(&mut chunk)
        .map_err(|e| anyhow!("could not read from {}: {}", url, e))?;
    if chunk.len() as u64 != length {
        return Err(anyhow!(
            "{} sent {} bytes for a {} byte range",
            url,
            chunk.len(),
            length
        ));
    }

    Ok(chunk)
}
