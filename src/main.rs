//! # Xerus BitTorrent Client
//!
//! A command-line BitTorrent client written in Rust.
//!
//! ## Features
//!
//! - Core BitTorrent protocol (BEP 3) and compact peer lists (BEP 23)
//! - Mainline DHT peer discovery (BEP 5)
//! - Fast extension (BEP 6)
//! - Magnet link support via extension protocol and metadata exchange (BEP 9, BEP 10)
//! - Receive-only Peer Exchange (BEP 11)
//! - Multitracker metadata and HTTP/UDP trackers (BEP 12, BEP 15)
//! - HTTP web seeds from `url-list` and magnet `ws=` (BEP 19)
//! - Private torrent enforcement (BEP 27)
//! - Multi-peer concurrent downloading with SHA-1 piece verification
//! - Resumable per-file `.part` downloads and selective file filtering
//! - Progress tracking with visual progress bar
//!
//! ## Usage
//!
//! ```bash
//! xerus <torrent_file> -o <output_file>
//! xerus "<magnet_link>" -o <output_file>
//! xerus <torrent_file> --list-files
//! xerus <torrent_file> --files "*.iso" -o <directory>
//! ```
//!
//! ## Architecture
//!
//! The client follows a multi-threaded architecture:
//!
//! - **Main thread**: Parses arguments, loads torrent, coordinates download
//! - **Worker threads**: Each handles communication with one peer
//! - **Channels**: Coordinate piece work distribution and result collection

#![forbid(unsafe_code)]

mod bencode;
mod client;
mod dht;
mod handshake;
mod magnet;
mod message;
mod peer;
mod piece;
mod torrent;
mod tracker;
mod webseed;
mod worker;

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use clap::Parser;
use torrent::*;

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

    /// Download only matching files (e.g. 0,2-4 or *.iso)
    #[arg(long = "files", value_name = "PATTERN")]
    files: Vec<String>,

    /// List torrent files and exit
    #[arg(long)]
    list_files: bool,

    /// Allow local-network trackers and peers
    #[arg(long)]
    allow_local_network: bool,
}

/// Sanitize a filename to prevent path traversal and basic issues.
///
/// # Arguments
///
/// * `filename` - Suggested filename from the torrent metadata.
fn sanitize_filename(filename: &str) -> String {
    safe_component(filename).unwrap_or_else(|| "download".to_string())
}

fn run(args: &Args) -> Result<()> {
    let input = args.torrent.trim().to_lowercase();

    let mut torrent = Torrent::new();
    // Before any announce: a magnet link looks for peers as it is opened
    torrent.set_allow_local_network(args.allow_local_network);

    if input.starts_with("magnet:") {
        torrent.open_magnet(&args.torrent)?;
    } else {
        let file_path = args.torrent.trim();
        if !Path::new(file_path).exists() {
            return Err(anyhow!("could not find torrent file: {}", file_path));
        }
        torrent.open_torrent(PathBuf::from(file_path))?;
    }

    // Selection runs before any download work, so a pattern that names nothing
    // fails while nothing has been written yet
    torrent.select_files(&args.files)?;

    // Listing only reads the metadata: no destination, no prompt, no download
    if args.list_files {
        print_files(&torrent, !args.files.is_empty());
        return Ok(());
    }

    // The download is written into the directory the output path names: refuse
    // before any network work when it is missing, creating it is the caller's job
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

    // Resolve the destination before downloading: the part files live beside it,
    // and a finished file is only replaced after the user agrees
    let destination = destination_path(&torrent, args.output.as_deref());
    torrent.set_destination(destination.clone());

    // A .part file means an earlier run of this command was interrupted, and
    // this one resumes it: only a file finished by an earlier run is worth
    // asking about
    if !torrent.has_partial_files()? {
        let existing = torrent.existing_targets()?;
        if let Some(first) = existing.first() {
            let label = if existing.len() == 1 {
                first.display().to_string()
            } else {
                format!(
                    "{} (and {} other file(s))",
                    first.display(),
                    existing.len() - 1
                )
            };
            if !confirm_overwrite(&label)? {
                println!("Download cancelled.");
                return Ok(());
            }
        }
    }

    torrent.download()?;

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

/// Print the files of the torrent, one `index<TAB>size<TAB>path` per line.
///
/// # Arguments
///
/// * `torrent` - Torrent whose files are listed.
/// * `show_selection` - Whether to mark the selected files with a leading `*`.
fn print_files(torrent: &Torrent, show_selection: bool) {
    if torrent.is_multi_file() {
        for (index, file) in torrent.files().iter().filter(|file| !file.pad).enumerate() {
            let prefix = if show_selection && file.selected {
                "*"
            } else {
                ""
            };
            println!(
                "{}{}\t{}\t{}",
                prefix,
                index,
                file.length,
                file.display_path()
            );
        }
        return;
    }

    // A single-file torrent is file 0, named after the torrent
    let prefix = if show_selection { "*" } else { "" };
    println!(
        "{}0\t{}\t{}",
        prefix,
        torrent.length(),
        sanitize_filename(torrent.name())
    );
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

    if let Err(error) = run(&args) {
        eprintln!("Error: {}", error);
        std::process::exit(1);
    }
}
