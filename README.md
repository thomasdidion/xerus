# xerus

[![Build Status](https://github.com/thomasdidion/xerus/actions/workflows/ci.yaml/badge.svg)](https://github.com/thomasdidion/xerus/actions/workflows/ci.yaml)
[![Crates.io](https://img.shields.io/crates/v/xerus.svg)](https://crates.io/crates/xerus)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A command-line BitTorrent client, written in Rust.

## Usage

```
A command-line BitTorrent client, written in Rust.

Usage: xerus [OPTIONS] <TORRENT>

Arguments:
  <TORRENT>  Path to torrent file or magnet link

Options:
  -o, --output <OUTPUT>      Output filename (defaults to name from torrent)
      --files <PATTERN>      Download only matching files (e.g. 0,2-4 or *.iso)
      --list-files           List torrent files and exit
      --allow-local-network  Allow local-network trackers and peers
  -h, --help                 Print help
  -V, --version              Print version
```

## Example

Try to download an official Arch Linux ISO image:

```
$> xerus archlinux-2026.11.01-x86_64.iso.torrent
Downloading "archlinux-2026.11.01-x86_64.iso" (2514 pieces)
Saved in "archlinux-2026.11.01-x86_64.iso".
```

And verify the checksum matches that expected from the checksum file:

```
$> sha256sum -c SHA256SUM
archlinux-2026.11.01-x86_64.iso: OK
```

Download from a magnet link:

```
$> xerus "$(cat archlinux-2026.11.01-x86_64.iso.magnet)"
Fetching metadata from 20 peers...
Metadata received (50379 bytes)
Downloading "archlinux-2026.11.01-x86_64.iso" (2514 pieces)
Saved in "archlinux-2026.11.01-x86_64.iso".
```

## Installation

### From crates.io (recommended)

```bash
cargo install xerus
```

### From source

```bash
cargo install --path .
```

## Uninstallation

```bash
cargo uninstall xerus
```

## Debug

Run with the environment variable set:

```
$> RUST_LOG=trace xerus <torrent>
```

## Documentation

Learn more here: [https://docs.rs/xerus](https://docs.rs/xerus).

## License

Xerus is distributed under the terms of the [MIT License](LICENSE).
