//! # Xerus BitTorrent Client
//!
//! A command-line BitTorrent client written in Rust.
//!
//! ## Features
//!
//! - Core BitTorrent protocol implementation
//! - Magnet link support (BEP 9, BEP 10)
//! - Multitracker support
//! - Multi-peer concurrent downloading
//! - Piece verification with SHA-1 hashing
//! - Progress tracking with visual progress bar
//! - Robust error handling and reconnection logic
//!
//! ## Usage
//!
//! ```bash
//! xerus <torrent_file> -o <output_file>
//! xerus "<magnet_link>" -o <output_file>
//! ```
//!
//! ## Architecture
//!
//! The client follows a multi-threaded architecture:
//!
//! - **Main thread**: Parses arguments, loads torrent, coordinates download
//! - **Worker threads**: Each handles communication with one peer
//! - **Channels**: Coordinate piece work distribution and result collection

#[macro_use]
extern crate log;

mod client;
mod dht;
mod handshake;
mod magnet;
mod message;
mod peer;
mod piece;
mod torrent;
mod tracker;
mod worker;

use std::fs::File;
use std::io::{self, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use clap::Parser;
use torrent::*;

// Chunk size used when extracting files from the part file
const COPY_CHUNK_SIZE: usize = 1024 * 1024;

#[derive(Parser, Debug)]
#[command(
    author,
    version,
    about = "A command-line BitTorrent client, written in Rust."
)]
struct Args {
    /// Path to torrent file or magnet link
    torrent: String,

    /// Output filename (defaults to name from torrent)
    #[arg(short = 'o', long)]
    output: Option<String>,
}

/// Sanitize a filename to prevent path traversal and basic issues.
///
/// # Arguments
///
/// * `filename` - Suggested filename from the torrent metadata.
fn sanitize_filename(filename: &str) -> String {
    safe_component(filename).unwrap_or_else(|| "download".to_string())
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

    // Defence in depth: the joined path must stay under the destination
    if !file_path.starts_with(base_dir) {
        return Err(anyhow!(
            "file path '{}' escapes the destination directory",
            file_path.display()
        ));
    }

    Ok(file_path)
}

fn run(args: Args) -> Result<()> {
    // The part file and the finished download are written into the directory the
    // output path names: refuse before any network work when it is missing,
    // creating it is the caller's job
    let output_dir = args
        .output
        .as_deref()
        .and_then(|output| Path::new(output).parent())
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !output_dir.is_dir() {
        return Err(anyhow!(
            "output directory '{}' does not exist",
            output_dir.display()
        ));
    }

    let input = args.torrent.trim().to_lowercase();

    let mut torrent = Torrent::new();

    if input.starts_with("magnet:") {
        torrent.open_magnet(&args.torrent)?;
    } else {
        let file_path = args.torrent.trim();
        if !Path::new(file_path).exists() {
            return Err(anyhow!("could not find torrent file: {}", file_path));
        }
        torrent.open_torrent(PathBuf::from(file_path))?;
    }

    // Resolve the destination before downloading: the part file lives beside it,
    // and an existing download is refused before any bytes are fetched
    let destination = destination_path(&torrent, args.output.as_deref());
    let part_dir = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    if destination.exists() && !confirm_overwrite(&destination.display().to_string())? {
        println!("Download cancelled.");
        return Ok(());
    }

    torrent.set_output_dir(part_dir);

    // Download into a sparse part file next to the destination
    torrent.download()?;

    // Publish the download: a single file is moved into place, a multi-file
    // torrent is written out file by file
    let part_path = torrent.part_file_path();
    if torrent.is_multi_file() {
        write_multi_file(&torrent, &part_path, &destination)?;
        std::fs::remove_file(&part_path).map_err(|e| {
            anyhow!(
                "could not remove partial file '{}': {}",
                part_path.display(),
                e
            )
        })?;
    } else {
        std::fs::rename(&part_path, &destination).map_err(|e| {
            anyhow!(
                "could not move '{}' to '{}': {}",
                part_path.display(),
                destination.display(),
                e
            )
        })?;
    }

    println!("Saved in \"{}\".", destination.display());

    Ok(())
}

/// Path this torrent is written to: the explicit output, or the torrent name.
fn destination_path(torrent: &Torrent, output: Option<&str>) -> PathBuf {
    match output {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(sanitize_filename(torrent.name())),
    }
}

/// Writes every file of a multi-file torrent out of the part file.
///
/// # Arguments
///
/// * `torrent` - Torrent being written.
/// * `part_path` - Part file holding the complete torrent.
/// * `base_dir` - Directory the files are written into.
fn write_multi_file(torrent: &Torrent, part_path: &Path, base_dir: &Path) -> Result<()> {
    let mut part = File::open(part_path)
        .map_err(|e| anyhow!("could not open '{}': {}", part_path.display(), e))?;

    // Create base directory
    std::fs::create_dir_all(base_dir)
        .map_err(|e| anyhow!("could not create directory '{}': {}", base_dir.display(), e))?;

    let mut chunk = vec![0u8; COPY_CHUNK_SIZE];
    let mut offset: u64 = 0;
    for file_info in torrent.files() {
        // Build file path from path components, refusing anything that could
        // escape the destination directory
        let file_path = file_path_within(base_dir, &file_info.path)?;

        // Create parent directories if needed
        if let Some(parent) = file_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| anyhow!("could not create directory '{}': {}", parent.display(), e))?;
        }

        // Stream this file's byte range out of the part file
        let mut output_file = File::create(&file_path)
            .map_err(|e| anyhow!("could not create file '{}': {}", file_path.display(), e))?;
        part.seek(SeekFrom::Start(offset))?;
        let mut remaining = file_info.length;
        while remaining > 0 {
            let take = remaining.min(COPY_CHUNK_SIZE as u64) as usize;
            part.read_exact(&mut chunk[..take])
                .map_err(|e| anyhow!("could not read from '{}': {}", part_path.display(), e))?;
            output_file
                .write_all(&chunk[..take])
                .map_err(|e| anyhow!("could not write to file '{}': {}", file_path.display(), e))?;
            remaining -= take as u64;
        }

        offset += file_info.length;
    }

    Ok(())
}

/// Prompts user to confirm overwriting existing file/directory.
fn confirm_overwrite(name: &str) -> Result<bool> {
    println!("'{}' already exists.", name);

    // Never wait on a prompt without a terminal to answer it
    if !io::stdin().is_terminal() {
        return Err(anyhow!(
            "'{}' already exists and stdin is not a terminal; refusing to overwrite",
            name
        ));
    }

    loop {
        print!("Do you want to overwrite it? (y/N): ");
        io::stdout().flush()?;

        let mut input = String::new();
        io::stdin().read_line(&mut input)?;

        let answer = input.trim().to_lowercase();
        if matches!(answer.as_str(), "y" | "yes") {
            return Ok(true);
        }
        if matches!(answer.as_str(), "n" | "no") || answer.is_empty() {
            return Ok(false);
        }
        // Unrecognized answer: ask again
    }
}

fn main() {
    // Initialize logger
    pretty_env_logger::init_timed();

    // Use ring for TLS: reqwest is built without a crypto provider
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Parse arguments
    let args = Args::parse();

    if let Err(error) = run(args) {
        eprintln!("Error: {}", error);
        std::process::exit(1);
    }
}
