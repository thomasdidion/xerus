//! # BitTorrent Peer Information
//!
//! This module defines the `Peer` structure and provides functionality for parsing
//! peer information received from BitTorrent trackers.
//!
//! ## Peer Discovery
//!
//! Peers are discovered through tracker communication. The tracker responds with a
//! compact binary format containing IP addresses and ports of available peers.
//!
//! ## Compact Peer Format
//!
//! The compact format consists of 6-byte entries:
//!
//! ```text
//! <IP: 4 bytes><Port: 2 bytes>
//! ```
//!
//! - IP address in network byte order (big-endian)
//! - Port number in network byte order (big-endian)
//!
//! ## Peer Structure
//!
//! Each peer contains:
//! - Unique ID for internal tracking
//! - IPv4 address
//! - Port number for connection

use anyhow::{Result, anyhow};
use byteorder::{BigEndian, ReadBytesExt};
use url::Url;

use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, ToSocketAddrs};

const PEER_SIZE: usize = 6;

type PeerId = u32;

/// Represents a BitTorrent peer in the swarm.
///
/// Contains the network information needed to connect to a peer and a unique
/// identifier for internal tracking purposes.
#[derive(Clone)]
pub struct Peer {
    /// Unique identifier assigned to this peer for internal tracking
    pub id: PeerId,
    /// IPv4 address of the peer
    pub ip: Ipv4Addr,
    /// Port number for connecting to the peer
    pub port: u16,
}

impl Peer {
    /// Creates a new peer with default/placeholder values.
    ///
    /// Used as a template when parsing peer lists from tracker responses.
    /// The actual values are filled in during parsing.
    pub fn new() -> Peer {
        Peer {
            id: 0,
            ip: Ipv4Addr::new(1, 1, 1, 1),
            port: 0,
        }
    }
}

/// Parses a compact peer list from tracker response into Peer structures.
///
/// Converts the binary peer list received from the tracker into a vector of
/// Peer instances that can be used for connection establishment.
///
/// # Arguments
///
/// * `tracker_peers` - Compact binary peer list where each peer is 6 bytes:
///   - Bytes 0-3: IPv4 address (big-endian)
///   - Bytes 4-5: Port number (big-endian)
/// * `allow_local` - Whether peers on a local network are kept.
///
/// # Errors
///
/// Returns an error if the peer list length is not a multiple of 6 bytes.
///
/// # Returns
///
/// The peers worth dialing and how many were dropped for being on a local
/// network: the caller tells the user when that number explains an empty
/// result.
///
pub fn parse_peers(tracker_peers: Vec<u8>, allow_local: bool) -> Result<(Vec<Peer>, usize)> {
    // Check tracker peers are valid
    if !tracker_peers.len().is_multiple_of(PEER_SIZE) {
        return Err(anyhow!("received invalid peers from tracker"));
    }

    // Build one candidate per entry, before filtering
    let nb_peers = tracker_peers.len() / PEER_SIZE;
    let mut peers: Vec<Peer> = vec![Peer::new(); nb_peers];

    for (i, peer) in peers.iter_mut().enumerate().take(nb_peers) {
        // Create peer ID
        peer.id = i as u32;

        let offset = i * PEER_SIZE;

        // Read peer IP address
        peer.ip = Ipv4Addr::new(
            tracker_peers[offset],
            tracker_peers[offset + 1],
            tracker_peers[offset + 2],
            tracker_peers[offset + 3],
        );

        // Read peer port
        let port_bytes = &tracker_peers[offset + 4..offset + 6];
        let mut port_cursor = Cursor::new(port_bytes);
        peer.port = port_cursor.read_u16::<BigEndian>()?;
    }

    // Filter before any caller caps the list, so a swarm of LAN addresses
    // cannot push the real peers out of it. Only the peers refused for being
    // local are counted: a peer with port 0 or an unusable address stays
    // refused even when local networks are allowed, so it explains nothing
    let mut filtered_local = 0;
    peers.retain(|peer| {
        if is_allowed_peer(peer.ip, peer.port, allow_local) {
            return true;
        }
        if !allow_local && is_allowed_peer(peer.ip, peer.port, true) {
            filtered_local += 1;
        }
        false
    });

    // Renumber: the IDs are only used to tell peers apart in the logs
    for (i, peer) in peers.iter_mut().enumerate() {
        peer.id = i as u32;
    }

    Ok((peers, filtered_local))
}

/// Whether an IPv4 address is publicly routable.
///
/// Everything a download should never dial on its own is excluded: loopback,
/// private, link-local, CGNAT and the ranges reserved for benchmarks,
/// protocol assignments and future use. Written with stable std predicates;
/// `Ipv4Addr::is_global` is still unstable.
///
/// # Arguments
///
/// * `ip` - The address to check.
pub fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let is_this_network = a == 0; // 0.0.0.0/8
    let is_cgnat = a == 100 && (b & 0xC0) == 64; // 100.64.0.0/10
    let is_benchmark = a == 198 && (b == 18 || b == 19); // 198.18.0.0/15
    let is_ietf_proto = a == 192 && b == 0 && c == 0; // 192.0.0.0/24
    let is_reserved = a >= 240; // 240.0.0.0/4
    !is_this_network
        && !ip.is_loopback()
        && !ip.is_private()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
        && !ip.is_documentation()
        && !is_cgnat
        && !is_benchmark
        && !is_ietf_proto
        && !is_reserved
}

/// Whether an address may be contacted.
///
/// Without `allow_local`, only publicly routable addresses pass; with it, local
/// networks are dialed too, but never the unspecified or multicast addresses
/// that name no host at all.
///
/// # Arguments
///
/// * `ip` - The address to check.
/// * `allow_local` - Whether addresses on the local network are accepted.
pub fn is_allowed_ip(ip: IpAddr, allow_local: bool) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if v4.octets()[0] == 0 || v4.is_multicast() || v4.is_broadcast() {
                return false;
            }
            allow_local || is_public_ipv4(v4)
        }
        IpAddr::V6(v6) => {
            // An IPv4-mapped address is judged by its IPv4 rules
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_allowed_ip(IpAddr::V4(v4), allow_local);
            }
            if v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            if allow_local {
                return true;
            }
            let seg0 = v6.segments()[0];
            let is_unique_local = (seg0 & 0xfe00) == 0xfc00; // fc00::/7
            let is_link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
            !v6.is_loopback() && !is_unique_local && !is_link_local
        }
    }
}

/// Whether a peer at `ip`:`port` may be dialed.
///
/// Port 0 names no service, so it is refused whatever the address; ports below
/// 1024 are not, because public seedboxes listen on them.
///
/// # Arguments
///
/// * `ip` - The peer's IPv4 address.
/// * `port` - The peer's port.
/// * `allow_local` - Whether addresses on the local network are accepted.
pub fn is_allowed_peer(ip: Ipv4Addr, port: u16, allow_local: bool) -> bool {
    port != 0 && is_allowed_ip(IpAddr::V4(ip), allow_local)
}

/// Refuse an HTTP(S) URL whose host resolves to a disallowed address.
///
/// Every resolved address must pass `is_allowed_ip`: without `allow_local`, a
/// host pointing at loopback or a LAN address is rejected before the HTTP
/// client dials it; unusable addresses (unspecified, multicast, broadcast) are
/// always rejected.
///
/// # Arguments
///
/// * `url` - Full HTTP(S) URL to validate.
/// * `allow_local` - Whether local network addresses are allowed.
pub fn validate_http_host(url: &str, allow_local: bool) -> Result<()> {
    let parsed = Url::parse(url).map_err(|_| anyhow!("could not parse URL"))?;
    let host = parsed.host_str().ok_or_else(|| anyhow!("invalid host"))?;
    let port = parsed.port_or_known_default().unwrap_or(80);

    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| anyhow!("could not resolve host '{}': {}", host, e))?;

    let mut found = false;
    for addr in addrs {
        found = true;
        if !is_allowed_ip(addr.ip(), allow_local) {
            return Err(anyhow!(
                "host '{}' resolves to a disallowed address ({})",
                host,
                addr.ip()
            ));
        }
    }

    if found {
        Ok(())
    } else {
        Err(anyhow!("host '{}' resolved to no address", host))
    }
}
