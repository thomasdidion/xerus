//! # Mainline DHT Peer Discovery
//!
//! Implements the BitTorrent Mainline DHT protocol (BEP 5) for trackerless
//! peer discovery. Uses Kademlia's iterative `get_peers` lookup to find peers
//! announcing a given info_hash without relying on a central tracker.
//!
//! ## Architecture
//!
//! The DHT runs as an actor in a background thread. The public [`Dht`] handle
//! communicates with the actor through crossbeam channels and blocks the caller
//! only for the duration of a lookup.
//!
//! ## Protocol support
//!
//! - **BEP 5** – outgoing `ping`, `find_node`, `get_peers`; answers incoming
//!   `ping`, `find_node`, `get_peers` (nodes only, no peer store) and
//!   `announce_peer`. We never announce ourselves: xerus only leeches.
//! - Compact node info (26 bytes per node: ID + IP + port)
//! - Compact peer info (6 bytes per peer: IP + port)
//! - Rotating SHA-1 token store for incoming `announce_peer` validation
//!
//! ## Bootstrap
//!
//! On construction the actor immediately sends `find_node` to the well-known
//! bootstrap nodes. A `get_peers` query that arrives while the routing table
//! is still empty waits for it to fill, or for `BOOTSTRAP_GRACE` at most, out
//! of the caller's own deadline. If the table is still empty then, the
//! bootstrap nodes themselves are used as initial candidates.

use crate::peer::Peer;

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::thread;
use std::time::{Duration, Instant};

use byteorder::{BigEndian, ByteOrder};
use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use log::{debug, info, warn};
use rand::Rng;
use sha1::{Digest, Sha1};

// Kademlia replication factor: max nodes per bucket and per response
const K: usize = 20;
// Kademlia concurrency: max outstanding requests per query
const ALPHA: usize = 3;
// Per-request timeout before a request counts as lost
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
// Hard ceiling on how long one get_peers query may run, whatever the caller asks
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
// How long recv_from blocks before processing commands
const SOCKET_TIMEOUT: Duration = Duration::from_millis(50);
// Max candidate nodes kept per query (K * 4 gives good coverage)
const MAX_CANDIDATES: usize = K * 4;
// How often the actor runs routing-table maintenance (pings the oldest node
// in the closest bucket); half the 15-min staleness window
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(7 * 60);
// Per-IP rate-limit: max incoming queries per window
const RATE_LIMIT_MAX: u32 = 30;
// Rate-limit window, counted per IP from the first query in it
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
// Senders tracked by the rate limiter: the source address of a UDP packet is
// unauthenticated, so spoofed ones must not grow the table without bound
const RATE_LIMIT_MAX_TRACKED: usize = 4096;

// Maximum peers to attempt connecting to
pub(crate) const MAX_TOTAL_PEERS: usize = 200;
// How long one DHT get_peers lookup may take: the callers retry a failed
// search, and the routing table is only populated after the first one
pub(crate) const DHT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);

// Well-known DHT bootstrap nodes run by BitTorrent, Inc. and Transmission
static BOOTSTRAP: &[(&str, u16)] = &[
    ("router.bittorrent.com", 6881),
    ("router.utorrent.com", 6881),
    ("dht.transmissionbt.com", 6881),
    ("dht.aelitis.com", 6881),
    ("dht.libtorrent.org", 25401),
];

/// 20-byte Kademlia node identifier.
///
/// The XOR metric is used to compute distance between two IDs, which
/// determines bucket placement and candidate ordering during lookups.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
struct NodeId([u8; 20]);

impl NodeId {
    /// Generate a cryptographically random node ID for this session.
    fn random() -> Self {
        let mut buf = [0u8; 20];
        rand::rng().fill_bytes(&mut buf);
        NodeId(buf)
    }

    /// XOR distance between two node IDs.
    ///
    /// The result is compared lexicographically, which matches the Kademlia
    /// distance ordering because bytes are stored big-endian.
    fn distance(&self, other: &NodeId) -> [u8; 20] {
        let mut d = [0u8; 20];
        for (out, (&a, &b)) in d.iter_mut().zip(self.0.iter().zip(other.0.iter())) {
            *out = a ^ b;
        }
        d
    }
}

/// A single entry in the routing table: a remote DHT node.
#[derive(Clone, Debug)]
struct Node {
    id: NodeId,
    addr: SocketAddrV4,
    last_seen: Instant,
}

impl Node {
    /// Create a new node with the given ID and address, marking it as seen now.
    fn new(id: NodeId, addr: SocketAddrV4) -> Self {
        Node {
            id,
            addr,
            last_seen: Instant::now(),
        }
    }

    /// A node is stale if we have not heard from it in 15 minutes.
    fn is_stale(&self) -> bool {
        self.last_seen.elapsed() > Duration::from_secs(15 * 60)
    }

    /// Reset the last-seen timestamp to now, marking the node as live.
    fn touch(&mut self) {
        self.last_seen = Instant::now();
    }
}

/// Kademlia routing table with dynamic bucket splitting (BEP 5).
///
/// Starts with a single bucket covering the entire ID space. Only the last
/// bucket, the one whose range holds our own ID, is ever split: when it is
/// full of live nodes it hands its shallowest depth to a now-exact bucket and
/// keeps the deeper ones. Memory stays bounded to populated regions, and the
/// table holds up to K nodes per depth rather than K in total.
struct RoutingTable {
    own_id: NodeId,
    /// `buckets[i]` for `i < len - 1` holds nodes at exactly depth `i` (the
    /// number of leading zero bits in their XOR distance to us); the last
    /// bucket holds every depth from `len - 1` to 159, closest to us.
    buckets: Vec<Vec<Node>>,
}

impl RoutingTable {
    /// Create a routing table with one bucket covering the entire ID space.
    fn new(own_id: NodeId) -> Self {
        RoutingTable {
            own_id,
            buckets: vec![Vec::new()],
        }
    }

    /// Depth of `id`: the number of leading zero bits in its XOR distance to
    /// us, from 0 to 159. `bucket_pos` maps it to a bucket.
    ///
    /// In Kademlia, bucket `i` stores nodes whose XOR distance to our own ID
    /// has exactly `i` leading zero bits, which is the position of the
    /// highest differing bit. We find it by scanning for the first non-zero byte
    /// in the XOR result and counting that byte's leading zeros.
    fn bucket_idx(&self, id: &NodeId) -> usize {
        let d = self.own_id.distance(id);
        for (i, &byte) in d.iter().enumerate() {
            if byte != 0 {
                return i * 8 + byte.leading_zeros() as usize;
            }
        }
        159
    }

    /// Map a node's depth to a position in `self.buckets`.
    fn bucket_pos(&self, id: &NodeId) -> usize {
        self.bucket_idx(id).min(self.buckets.len() - 1)
    }

    /// Insert or refresh a node.
    ///
    /// If the node already exists its timestamp and address are updated.
    /// A full bucket first gives up a stale entry; failing that, the last
    /// bucket splits and the insert is retried. For full buckets farther
    /// from us the candidate is silently discarded (standard Kademlia
    /// behaviour).
    fn add(&mut self, node: Node) {
        // Ignore our own ID and the zero-ID placeholder used for unknown bootstrap peers
        if node.id == self.own_id || node.id == NodeId::default() {
            return;
        }

        loop {
            let pos = self.bucket_pos(&node.id);
            let is_last = pos == self.buckets.len() - 1;
            let bucket = &mut self.buckets[pos];

            // Already known → refresh
            if let Some(existing) = bucket.iter_mut().find(|n| n.id == node.id) {
                existing.touch();
                existing.addr = node.addr;
                return;
            }

            // Bucket has room
            if bucket.len() < K {
                bucket.push(node);
                return;
            }
            // Evict a stale entry if there is one
            if let Some(stale_pos) = bucket.iter().position(|n| n.is_stale()) {
                bucket[stale_pos] = node;
                return;
            }

            // Full of live nodes: only the bucket holding our own ID splits
            if !is_last || self.buckets.len() >= 160 {
                return; // Discard: the bucket is full of live nodes
            }
            self.split_last();
        }
    }

    /// Split the last bucket: nodes at its shallowest depth stay put, in what
    /// is now an exact bucket, and deeper ones move to a new last bucket.
    fn split_last(&mut self) {
        let depth = self.buckets.len() - 1;
        let old = std::mem::take(&mut self.buckets[depth]);
        let (keep, deeper): (Vec<Node>, Vec<Node>) = old
            .into_iter()
            .partition(|n| self.bucket_idx(&n.id) == depth);
        self.buckets[depth] = keep;
        self.buckets.push(deeper);
    }

    /// Return up to K nodes closest to `target`, sorted by XOR distance.
    fn closest(&self, target: &NodeId) -> Vec<Node> {
        let mut all: Vec<Node> = self.buckets.iter().flatten().cloned().collect();
        all.sort_by_key(|n| n.id.distance(target));
        all.truncate(K);
        all
    }

    /// Returns true if no buckets contain any nodes.
    fn is_empty(&self) -> bool {
        self.buckets.iter().all(|b| b.is_empty())
    }

    /// Return the node in the closest-to-us bucket with the oldest `last_seen`.
    fn closest_bucket_oldest(&self) -> Option<&Node> {
        self.buckets
            .last()
            .and_then(|b| b.iter().min_by_key(|n| n.last_seen))
    }
}

// Minimal bencode encoder covering only the DHT message types;
// dict keys are sorted per the bencode spec

/// Encode a byte string: `{len}:{bytes}`.
fn b_bytes(s: &[u8]) -> Vec<u8> {
    let mut v = format!("{}:", s.len()).into_bytes();
    v.extend_from_slice(s);
    v
}

/// Encode a dictionary: `d{k1}{v1}...e`. Keys are sorted before encoding.
fn b_dict(mut pairs: Vec<(&[u8], Vec<u8>)>) -> Vec<u8> {
    pairs.sort_unstable_by_key(|(k, _)| *k);
    let mut out = vec![b'd'];
    for (k, v) in pairs {
        out.extend(b_bytes(k));
        out.extend(v);
    }
    out.push(b'e');
    out
}

// Compact node and peer encoding, as defined in BEP 5

/// Encode nodes in compact format: 20-byte ID + 4-byte IP + 2-byte port = 26 bytes each.
///
/// # Arguments
///
/// * `nodes` - Slice of DHT nodes to encode.
fn encode_nodes(nodes: &[Node]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nodes.len() * 26);
    for n in nodes {
        out.extend_from_slice(&n.id.0);
        out.extend_from_slice(&n.addr.ip().octets());
        let mut p = [0u8; 2];
        BigEndian::write_u16(&mut p, n.addr.port());
        out.extend_from_slice(&p);
    }
    out
}

/// Whether a node or peer address handed out by a remote node is worth dialing.
///
/// The address comes from an unauthenticated packet: loopback, unspecified,
/// broadcast, multicast, link-local and the other non-public ranges never name
/// a swarm member, and would point our traffic at this machine or its segment.
/// A public routing table takes no local address, so `allow_local` is `false`.
fn is_routable(addr: &SocketAddrV4) -> bool {
    crate::peer::is_allowed_peer(*addr.ip(), addr.port(), false)
}

/// Decode compact node info, dropping addresses that are not routable.
///
/// Returns an empty vec if `data` length is not a multiple of 26.
///
/// # Arguments
///
/// * `data` - Raw bytes in compact node format (26 bytes per node).
fn decode_nodes(data: &[u8]) -> Vec<(NodeId, SocketAddrV4)> {
    if !data.len().is_multiple_of(26) {
        return vec![];
    }
    data.chunks(26)
        .map(|c| {
            let mut id = [0u8; 20];
            id.copy_from_slice(&c[..20]);
            let ip = std::net::Ipv4Addr::new(c[20], c[21], c[22], c[23]);
            let port = BigEndian::read_u16(&c[24..]);
            (NodeId(id), SocketAddrV4::new(ip, port))
        })
        .filter(|(_, a)| is_routable(a))
        .collect()
}

/// Decode compact peer info: 4-byte IP + 2-byte port = 6 bytes each, dropping
/// addresses that are not routable.
///
/// # Arguments
///
/// * `data` - Raw bytes in compact peer format (6 bytes per peer).
fn decode_peers(data: &[u8]) -> Vec<SocketAddrV4> {
    if !data.len().is_multiple_of(6) {
        return vec![];
    }
    data.chunks(6)
        .map(|c| {
            let ip = std::net::Ipv4Addr::new(c[0], c[1], c[2], c[3]);
            let port = BigEndian::read_u16(&c[4..]);
            SocketAddrV4::new(ip, port)
        })
        .filter(is_routable)
        .collect()
}

// Outgoing message builders: each returns a fully encoded bencode packet
// ready to send over the wire

fn msg_ping(txid: &[u8], id: &NodeId) -> Vec<u8> {
    b_dict(vec![
        (b"a", b_dict(vec![(b"id", b_bytes(&id.0))])),
        (b"q", b_bytes(b"ping")),
        (b"t", b_bytes(txid)),
        (b"y", b_bytes(b"q")),
    ])
}

/// Build a `find_node` request targeting `target`.
///
/// # Arguments
///
/// * `txid` - Transaction ID for matching request/response pairs.
/// * `id` - Our own DHT node ID.
/// * `target` - The node ID to find in the DHT network.
fn msg_find_node(txid: &[u8], id: &NodeId, target: &NodeId) -> Vec<u8> {
    b_dict(vec![
        (
            b"a",
            b_dict(vec![
                (b"id", b_bytes(&id.0)),
                (b"target", b_bytes(&target.0)),
            ]),
        ),
        (b"q", b_bytes(b"find_node")),
        (b"t", b_bytes(txid)),
        (b"y", b_bytes(b"q")),
    ])
}

/// Build a `get_peers` request for `info_hash`.
///
/// # Arguments
///
/// * `txid` - Transaction ID for matching request/response pairs.
/// * `id` - Our own DHT node ID.
/// * `info_hash` - 20-byte SHA-1 info hash of the torrent being searched.
fn msg_get_peers(txid: &[u8], id: &NodeId, info_hash: &[u8; 20]) -> Vec<u8> {
    b_dict(vec![
        (
            b"a",
            b_dict(vec![
                (b"id", b_bytes(&id.0)),
                (b"info_hash", b_bytes(info_hash)),
            ]),
        ),
        (b"q", b_bytes(b"get_peers")),
        (b"t", b_bytes(txid)),
        (b"y", b_bytes(b"q")),
    ])
}

/// Build a `ping` response.
///
/// # Arguments
///
/// * `txid` - Transaction ID mirrored from the request.
/// * `id` - Our own DHT node ID.
fn msg_pong(txid: &[u8], id: &NodeId) -> Vec<u8> {
    b_dict(vec![
        (b"r", b_dict(vec![(b"id", b_bytes(&id.0))])),
        (b"t", b_bytes(txid)),
        (b"y", b_bytes(b"r")),
    ])
}

/// Build a `find_node` response containing compact node info.
///
/// # Arguments
///
/// * `txid` - Transaction ID mirrored from the request.
/// * `id` - Our own DHT node ID.
/// * `nodes` - The K closest nodes to the requested target.
fn msg_find_node_resp(txid: &[u8], id: &NodeId, nodes: &[Node]) -> Vec<u8> {
    b_dict(vec![
        (
            b"r",
            b_dict(vec![
                (b"id", b_bytes(&id.0)),
                (b"nodes", b_bytes(&encode_nodes(nodes))),
            ]),
        ),
        (b"t", b_bytes(txid)),
        (b"y", b_bytes(b"r")),
    ])
}

/// Build a `get_peers` response with compact node info and an announce token.
///
/// # Arguments
///
/// * `txid` - Transaction ID mirrored from the request.
/// * `id` - Our own DHT node ID.
/// * `token` - Announce token generated for the requesting node.
/// * `nodes` - The K closest nodes to the requested info hash.
fn msg_get_peers_resp(txid: &[u8], id: &NodeId, token: &[u8], nodes: &[Node]) -> Vec<u8> {
    b_dict(vec![
        (
            b"r",
            b_dict(vec![
                (b"id", b_bytes(&id.0)),
                (b"nodes", b_bytes(&encode_nodes(nodes))),
                (b"token", b_bytes(token)),
            ]),
        ),
        (b"t", b_bytes(txid)),
        (b"y", b_bytes(b"r")),
    ])
}

// Minimal recursive bencode parser, no serde dependency
// Returns None on malformed input, so bad packets are silently dropped
// instead of crashing the actor

enum BenVal {
    Bytes(Vec<u8>),
    /// No message we read carries a number we use: the value is checked, not kept
    Int,
    List(Vec<BenVal>),
    Dict(Vec<(Vec<u8>, BenVal)>),
}

/// Deepest list/dict nesting accepted; real KRPC messages use three or four.
const MAX_BEN_DEPTH: usize = 32;

/// Parse one bencode value from the start of `data`.
///
/// Returns `(value, bytes_consumed)` or `None` if the data is malformed,
/// unterminated, or nested deeper than `MAX_BEN_DEPTH`.
///
/// # Arguments
///
/// * `data` - Byte slice containing bencoded data to parse.
fn parse_ben(data: &[u8]) -> Option<(BenVal, usize)> {
    parse_ben_at(data, 0)
}

/// Parse one bencode value, `depth` levels inside enclosing lists or dicts.
///
/// # Arguments
///
/// * `data` - Byte slice containing bencoded data to parse.
/// * `depth` - Nesting level of this value; the top level is 0.
fn parse_ben_at(data: &[u8], depth: usize) -> Option<(BenVal, usize)> {
    if depth > MAX_BEN_DEPTH {
        return None;
    }
    match data.first()? {
        b'i' => {
            let end = data.iter().position(|&b| b == b'e')?;
            let _: i64 = std::str::from_utf8(&data[1..end]).ok()?.parse().ok()?;
            Some((BenVal::Int, end + 1))
        }
        b'l' => {
            let mut items = Vec::new();
            let mut pos = 1;
            // A missing terminator is malformed, not a short list
            while *data.get(pos)? != b'e' {
                let (v, consumed) = parse_ben_at(&data[pos..], depth + 1)?;
                items.push(v);
                pos += consumed;
            }
            Some((BenVal::List(items), pos + 1))
        }
        b'd' => {
            let mut pairs: Vec<(Vec<u8>, BenVal)> = Vec::new();
            let mut pos = 1;
            while *data.get(pos)? != b'e' {
                let (kv, klen) = parse_ben_at(&data[pos..], depth + 1)?;
                pos += klen;
                let key = match kv {
                    BenVal::Bytes(b) => b,
                    _ => return None,
                };
                let (val, vlen) = parse_ben_at(&data[pos..], depth + 1)?;
                pos += vlen;
                pairs.push((key, val));
            }
            Some((BenVal::Dict(pairs), pos + 1))
        }
        b'0'..=b'9' => {
            let colon = data.iter().position(|&b| b == b':')?;
            let len: usize = std::str::from_utf8(&data[..colon]).ok()?.parse().ok()?;
            let start = colon + 1;
            // The length is the sender's to choose: a huge one must not wrap
            let end = start.checked_add(len).filter(|&end| end <= data.len())?;
            Some((BenVal::Bytes(data[start..end].to_vec()), end))
        }
        _ => None,
    }
}

/// Look up a key in a decoded bencode dict, returning a reference to its value.
///
/// # Arguments
///
/// * `pairs` - Key-value pairs of a decoded bencode dictionary.
/// * `key` - Key bytes to search for.
fn dict_get<'a>(pairs: &'a [(Vec<u8>, BenVal)], key: &[u8]) -> Option<&'a BenVal> {
    pairs
        .iter()
        .find(|(k, _)| k.as_slice() == key)
        .map(|(_, v)| v)
}

/// Return the byte slice inside a `BenVal::Bytes`, or `None` for other variants.
fn as_bytes(v: &BenVal) -> Option<&[u8]> {
    if let BenVal::Bytes(b) = v {
        Some(b)
    } else {
        None
    }
}

/// Extract the `id` field as a NodeId from a dict.
///
/// # Arguments
///
/// * `pairs` - Key-value pairs of a decoded bencode dictionary.
fn get_id(pairs: &[(Vec<u8>, BenVal)]) -> Option<NodeId> {
    let b = as_bytes(dict_get(pairs, b"id")?)?;
    if b.len() != 20 {
        return None;
    }
    let mut id = [0u8; 20];
    id.copy_from_slice(b);
    Some(NodeId(id))
}

/// Extract a 20-byte field by key from a dict.
///
/// # Arguments
///
/// * `pairs` - Key-value pairs of a decoded bencode dictionary.
/// * `key` - Key bytes identifying the 20-byte field to extract.
fn get20(pairs: &[(Vec<u8>, BenVal)], key: &[u8]) -> Option<[u8; 20]> {
    let b = as_bytes(dict_get(pairs, key)?)?;
    if b.len() != 20 {
        return None;
    }
    let mut arr = [0u8; 20];
    arr.copy_from_slice(b);
    Some(arr)
}

/// A parsed, typed incoming DHT message.
struct Incoming {
    txid: Vec<u8>,
    kind: InKind,
}

/// Typed variant of an incoming DHT message.
enum InKind {
    Ping {
        id: NodeId,
    },
    FindNode {
        id: NodeId,
        target: NodeId,
    },
    GetPeers {
        id: NodeId,
        info_hash: [u8; 20],
    },
    /// Only the sender and its token are read: we keep no peer store, the
    /// token decides whether the sender joins the routing table
    AnnouncePeer {
        id: NodeId,
        token: Vec<u8>,
    },
    Response {
        id: NodeId,
        nodes: Vec<(NodeId, SocketAddrV4)>,
        peers: Vec<SocketAddrV4>,
    },
    Error,
}

/// Decode a raw UDP packet into a typed [`Incoming`] message.
///
/// Returns `None` for any packet that cannot be parsed or has an unknown
/// message type. Malformed packets are silently dropped.
///
/// # Arguments
///
/// * `data` - Raw UDP payload bytes received from a DHT node.
fn decode_msg(data: &[u8]) -> Option<Incoming> {
    let (top, _) = parse_ben(data)?;
    let root = match top {
        BenVal::Dict(d) => d,
        _ => return None,
    };

    let txid = as_bytes(dict_get(&root, b"t")?)?.to_vec();
    let y = as_bytes(dict_get(&root, b"y")?)?;

    let kind = match y {
        b"q" => {
            let q = as_bytes(dict_get(&root, b"q")?)?;
            let a = match dict_get(&root, b"a")? {
                BenVal::Dict(d) => d,
                _ => return None,
            };
            let id = get_id(a)?;
            match q {
                b"ping" => InKind::Ping { id },
                b"find_node" => InKind::FindNode {
                    id,
                    target: NodeId(get20(a, b"target")?),
                },
                b"get_peers" => InKind::GetPeers {
                    id,
                    info_hash: get20(a, b"info_hash")?,
                },
                b"announce_peer" => InKind::AnnouncePeer {
                    id,
                    token: as_bytes(dict_get(a, b"token")?)?.to_vec(),
                },
                _ => return None,
            }
        }
        b"r" => {
            let r = match dict_get(&root, b"r")? {
                BenVal::Dict(d) => d,
                _ => return None,
            };
            let id = get_id(r)?;
            let nodes = match dict_get(r, b"nodes") {
                Some(BenVal::Bytes(b)) => decode_nodes(b),
                _ => vec![],
            };
            // BEP 5 specifies "values" as a list of 6-byte strings, one per peer
            // Some non-standard nodes send a single concatenated string; accept both
            let peers: Vec<SocketAddrV4> = match dict_get(r, b"values") {
                Some(BenVal::List(list)) => list
                    .iter()
                    .filter_map(|v| {
                        if let BenVal::Bytes(b) = v {
                            Some(decode_peers(b))
                        } else {
                            None
                        }
                    })
                    .flatten()
                    .collect(),
                Some(BenVal::Bytes(b)) => decode_peers(b),
                _ => vec![],
            };
            InKind::Response { id, nodes, peers }
        }
        // "e" = error response; the body is ignored, we only use it to
        // decrement the inflight counter of the originating query
        b"e" => InKind::Error,
        _ => return None,
    };

    Some(Incoming { txid, kind })
}

/// Rotating secret store for generating and validating `announce_peer` tokens.
///
/// Tokens are SHA-1 hashes of (secret ‖ requester IP ‖ port). The secret
/// rotates every five minutes; the previous secret is retained so tokens
/// issued just before a rotation remain valid.
struct TokenStore {
    curr: [u8; 8],
    prev: [u8; 8],
    rotated_at: Instant,
}

impl TokenStore {
    /// Create a token store with two independently randomized secrets.
    fn new() -> Self {
        let mut curr = [0u8; 8];
        let mut prev = [0u8; 8];
        rand::rng().fill_bytes(&mut curr);
        rand::rng().fill_bytes(&mut prev);
        TokenStore {
            curr,
            prev,
            rotated_at: Instant::now(),
        }
    }

    /// Rotate the secret if five minutes have elapsed since the last rotation.
    fn maybe_rotate(&mut self) {
        if self.rotated_at.elapsed() > Duration::from_secs(5 * 60) {
            self.prev = self.curr;
            rand::rng().fill_bytes(&mut self.curr);
            self.rotated_at = Instant::now();
        }
    }

    /// Generate a token for `addr` using the current secret.
    ///
    /// # Arguments
    ///
    /// * `addr` - IPv4 socket address of the node requesting the token.
    fn generate(&self, addr: &SocketAddrV4) -> Vec<u8> {
        self.hash_for(&self.curr, addr)
    }

    /// Return true if `token` was issued for `addr` by either the current or previous secret.
    ///
    /// # Arguments
    ///
    /// * `addr` - IPv4 socket address of the node presenting the token.
    /// * `token` - Token bytes to validate.
    fn valid(&self, addr: &SocketAddrV4, token: &[u8]) -> bool {
        self.hash_for(&self.curr, addr) == token || self.hash_for(&self.prev, addr) == token
    }

    /// Compute the token for `addr` under `secret`.
    ///
    /// # Arguments
    ///
    /// * `secret` - 8-byte secret to incorporate into the hash.
    /// * `addr` - IPv4 socket address to bind to the token.
    fn hash_for(&self, secret: &[u8; 8], addr: &SocketAddrV4) -> Vec<u8> {
        // Layout: [0..8] secret | [8..12] IPv4 | [12..14] port (big-endian)
        let mut data = [0u8; 14];
        data[..8].copy_from_slice(secret);
        data[8..12].copy_from_slice(&addr.ip().octets());
        BigEndian::write_u16(&mut data[12..], addr.port());
        Sha1::digest(data).to_vec()
    }
}

/// State for a single in-progress `get_peers` iterative lookup.
struct GetPeersQuery {
    /// Candidate nodes sorted by XOR distance to the target, closest first.
    candidates: Vec<(NodeId, SocketAddrV4)>,
    /// Addresses we have already sent a `get_peers` request to.
    queried: HashSet<SocketAddrV4>,
    /// Peer addresses collected so far.
    peers: Vec<SocketAddrV4>,
    /// Number of outstanding `get_peers` requests.
    inflight: usize,
    result_tx: Sender<Vec<SocketAddrV4>>,
    /// When the lookup must hand back what it has: before the caller stops waiting
    deadline: Instant,
    /// True if initial candidates came from bootstrap fallback (not routing table).
    used_bootstrap_fallback: bool,
    /// How many times we've retried the bootstrap fallback.
    bootstrap_retries: u32,
}

impl GetPeersQuery {
    /// A query is done when all candidates have been visited and all responses
    /// have arrived, when the hard timeout is reached, or when we have already
    /// collected enough peers to start downloading.
    fn is_done(&self) -> bool {
        self.peers.len() >= 50
            || (self.candidates.is_empty() && self.inflight == 0)
            || Instant::now() >= self.deadline
    }
}

/// Delay before starting a get_peers query when routing table is empty,
/// giving bootstrap find_node responses time to arrive.
const BOOTSTRAP_GRACE: Duration = Duration::from_secs(5);

/// Tags an inflight request so responses can be routed to the right query.
#[derive(Clone)]
enum QueryKind {
    Bootstrap,
    Maintenance,
    GetPeers([u8; 20]),
}

/// An outgoing request awaiting its reply.
struct Request {
    kind: QueryKind,
    /// Where the request went: only a reply from there is accepted
    addr: SocketAddrV4,
    sent: Instant,
}

/// A `get_peers` lookup asked for by the public [`Dht`] handle.
struct Lookup {
    info_hash: [u8; 20],
    /// When the caller stops waiting for the result
    deadline: Instant,
    tx: Sender<Vec<SocketAddrV4>>,
}

/// Commands sent from the public [`Dht`] handle to the background actor.
enum Cmd {
    GetPeers(Lookup),
    Shutdown,
}

/// Background DHT actor.
///
/// Owns the UDP socket and all protocol state. Runs a tight event loop:
/// process any pending command, receive one UDP packet, tick timeouts.
struct Actor {
    socket: UdpSocket,
    id: NodeId,
    rt: RoutingTable,
    queries: HashMap<[u8; 20], GetPeersQuery>,
    /// Outgoing requests by transaction ID. Used to correlate responses with
    /// their originating query and to detect timed-out requests.
    inflight: HashMap<Vec<u8>, Request>,
    tokens: TokenStore,
    buf: Box<[u8; 2048]>,
    /// Bootstrap node addresses resolved once at startup to avoid repeated DNS lookups.
    bootstrap_addrs: Vec<SocketAddrV4>,
    /// Queries deferred until bootstrap has populated the routing table.
    pending: Vec<(Lookup, Instant)>,
    /// When the last proactive maintenance pass ran.
    last_maintenance: Instant,
    /// Per-IP incoming rate-limit counters: (count, window_start).
    rate_limits: HashMap<Ipv4Addr, (u32, Instant)>,
}

/// Insert newly discovered (nid, addr) pairs into the query's candidate
/// list, maintaining ascending XOR-distance order from the target.
fn insert_candidates(q: &mut GetPeersQuery, target: &NodeId, nodes: &[(NodeId, SocketAddrV4)]) {
    for (nid, addr) in nodes {
        if q.queried.contains(addr) || q.candidates.iter().any(|(_, a)| a == addr) {
            continue;
        }
        let dist = nid.distance(target);
        let pos = q
            .candidates
            .partition_point(|(cid, _)| cid.distance(target) <= dist);
        q.candidates.insert(pos, (*nid, *addr));
        if q.candidates.len() > MAX_CANDIDATES {
            q.candidates.truncate(MAX_CANDIDATES);
        }
    }
}

impl Actor {
    /// Create a new actor, binding a random UDP port and generating a random node ID.
    fn new() -> io::Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        socket.set_read_timeout(Some(SOCKET_TIMEOUT))?;
        let id = NodeId::random();
        Ok(Actor {
            socket,
            id,
            rt: RoutingTable::new(id),
            queries: HashMap::new(),
            inflight: HashMap::new(),
            tokens: TokenStore::new(),
            buf: Box::new([0u8; 2048]),
            bootstrap_addrs: Vec::new(),
            pending: Vec::new(),
            last_maintenance: Instant::now(),
            rate_limits: HashMap::new(),
        })
    }

    /// Resolve bootstrap nodes, seed the routing table, then run the event loop until shutdown.
    ///
    /// # Arguments
    ///
    /// * `rx` - Receiver for commands from the public [`Dht`] handle.
    fn run(mut self, rx: Receiver<Cmd>) {
        // Resolve bootstrap hostnames on the actor thread so Dht::new() returns instantly
        self.bootstrap_addrs = BOOTSTRAP
            .iter()
            .filter_map(|&(host, port)| match (host, port).to_socket_addrs() {
                Ok(mut addrs) => addrs.find_map(|a| {
                    if let SocketAddr::V4(v4) = a {
                        Some(v4)
                    } else {
                        None
                    }
                }),
                Err(e) => {
                    warn!("DHT: failed to resolve bootstrap node {}: {}", host, e);
                    None
                }
            })
            .collect();
        info!(
            "DHT: resolved {} bootstrap nodes",
            self.bootstrap_addrs.len()
        );
        self.bootstrap();
        // Event loop: non-blocking command check → bounded recv_from (acts as a
        // sleep up to SOCKET_TIMEOUT between ticks) → expire timed-out requests
        loop {
            match rx.try_recv() {
                Ok(Cmd::GetPeers(lookup)) => {
                    // If the routing table is empty and bootstrap just started, defer the
                    // query until bootstrap responses arrive
                    if self.rt.is_empty() {
                        debug!("DHT: routing table empty, deferring query");
                        self.pending.push((lookup, Instant::now()));
                    } else {
                        self.start_query(lookup);
                    }
                }
                Ok(Cmd::Shutdown) | Err(TryRecvError::Disconnected) => return,
                Err(TryRecvError::Empty) => {}
            }

            if let Ok((len, SocketAddr::V4(from))) = self.socket.recv_from(self.buf.as_mut()) {
                // A sender on a local network would put a LAN address in the
                // routing table; drop its packet before anything else looks at it
                if !is_routable(&from) {
                    continue;
                }
                if let Some(msg) = decode_msg(&self.buf[..len]) {
                    // Replies answer our own requests and are matched to them;
                    // only unsolicited queries are rate-limited
                    let is_reply = matches!(msg.kind, InKind::Response { .. } | InKind::Error);
                    if is_reply || self.check_rate_limit(*from.ip()) {
                        self.handle(msg, from);
                    }
                }
            }

            self.tick();
            self.tokens.maybe_rotate();
            self.maybe_maintain();
        }
    }

    /// Per-IP fixed-window rate limiter: an IP's count starts over once
    /// RATE_LIMIT_WINDOW has passed since the first query in its window.
    /// Returns `true` if the message should be processed.
    fn check_rate_limit(&mut self, ip: Ipv4Addr) -> bool {
        let now = Instant::now();
        if !self.rate_limits.contains_key(&ip) && self.rate_limits.len() >= RATE_LIMIT_MAX_TRACKED {
            // Make room by forgetting senders whose window has passed; when the
            // table is still full, turn new senders away until it drains
            self.rate_limits
                .retain(|_, (_, start)| now.duration_since(*start) <= RATE_LIMIT_WINDOW);
            if self.rate_limits.len() >= RATE_LIMIT_MAX_TRACKED {
                return false;
            }
        }
        let entry = self.rate_limits.entry(ip).or_insert((0, now));
        if now.duration_since(entry.1) > RATE_LIMIT_WINDOW {
            *entry = (1, now);
            true
        } else if entry.0 < RATE_LIMIT_MAX {
            entry.0 += 1;
            true
        } else {
            false
        }
    }

    /// Allocate a random 4-byte transaction ID not used by a pending request.
    ///
    /// Random rather than sequential, so an off-path sender cannot guess the
    /// ID of a request and answer it in place of the node it went to.
    fn next_txid(&mut self) -> Vec<u8> {
        loop {
            let mut txid = vec![0u8; 4];
            rand::rng().fill_bytes(&mut txid);
            if !self.inflight.contains_key(&txid) {
                return txid;
            }
        }
    }

    /// Record a request sent to `addr` so its reply can be matched.
    fn track(&mut self, txid: Vec<u8>, kind: QueryKind, addr: SocketAddrV4) {
        self.inflight.insert(
            txid,
            Request {
                kind,
                addr,
                sent: Instant::now(),
            },
        );
    }

    /// Claim the pending request a reply from `from` answers.
    ///
    /// Returns `None` for an unknown transaction ID, or one that was sent to a
    /// different address, which leaves the real request pending.
    fn take_request(&mut self, txid: &[u8], from: SocketAddrV4) -> Option<QueryKind> {
        if self.inflight.get(txid)?.addr != from {
            return None;
        }
        self.inflight.remove(txid).map(|request| request.kind)
    }

    /// Drop the pending requests of the lookup for `info_hash`, so their late
    /// replies are not routed to a query that is gone or was replaced.
    fn forget_query_requests(&mut self, info_hash: [u8; 20]) {
        self.inflight.retain(
            |_, request| !matches!(request.kind, QueryKind::GetPeers(ih) if ih == info_hash),
        );
    }

    /// Send `data` to `addr`, returning true if the OS accepted the packet.
    ///
    /// # Arguments
    ///
    /// * `data` - Raw bencoded message bytes to send.
    /// * `addr` - Destination IPv4 socket address.
    fn send_to(&self, data: &[u8], addr: SocketAddrV4) -> bool {
        self.socket.send_to(data, SocketAddr::V4(addr)).is_ok()
    }

    /// Send `find_node(our_id)` to each bootstrap node to populate the routing table.
    fn bootstrap(&mut self) {
        let addrs: Vec<SocketAddrV4> = self.bootstrap_addrs.to_vec();
        for addr in addrs {
            let txid = self.next_txid();
            let data = msg_find_node(&txid, &self.id, &self.id);
            if self.send_to(&data, addr) {
                self.track(txid, QueryKind::Bootstrap, addr);
            }
        }
    }

    /// Run proactive routing-table maintenance (once per MAINTENANCE_INTERVAL).
    /// Pings the oldest node in the closest bucket, or sends find_node(self)
    /// to discover nearby nodes if the closest bucket is empty.
    fn maybe_maintain(&mut self) {
        if self.last_maintenance.elapsed() < MAINTENANCE_INTERVAL {
            return;
        }
        self.last_maintenance = Instant::now();

        if self.rt.is_empty() {
            if !self.bootstrap_addrs.is_empty() && self.inflight.is_empty() {
                self.bootstrap();
            }
            return;
        }

        let oldest_addr = match self.rt.closest_bucket_oldest() {
            Some(n) => n.addr,
            None => {
                let closest = self.rt.closest(&self.id);
                for node in &closest {
                    let txid = self.next_txid();
                    let data = msg_find_node(&txid, &self.id, &self.id);
                    if self.send_to(&data, node.addr) {
                        self.track(txid, QueryKind::Maintenance, node.addr);
                    }
                }
                return;
            }
        };

        let txid = self.next_txid();
        let data = msg_ping(&txid, &self.id);
        if self.send_to(&data, oldest_addr) {
            self.track(txid, QueryKind::Maintenance, oldest_addr);
            debug!("DHT: maintenance ping → {}", oldest_addr);
        }
    }

    /// Begin an iterative `get_peers` lookup for `info_hash`.
    ///
    /// Seeds the candidate list from the routing table. If the routing table is
    /// still empty (bootstrap not yet complete) the bootstrap nodes themselves
    /// are used as the initial candidates so the lookup does not stall.
    ///
    /// # Arguments
    ///
    /// * `lookup` - The info hash to search for, the caller's deadline and the
    ///   channel the result goes back on.
    fn start_query(&mut self, lookup: Lookup) {
        let Lookup {
            info_hash,
            deadline,
            tx,
        } = lookup;

        // A lookup already running for this hash is superseded: hand its caller
        // what it found so far, and drop its requests so their replies are not
        // counted against the new one
        if let Some(old) = self.queries.remove(&info_hash) {
            let _ = old.result_tx.send(old.peers);
            self.forget_query_requests(info_hash);
        }

        let target = NodeId(info_hash);
        let mut candidates: Vec<(NodeId, SocketAddrV4)> = self
            .rt
            .closest(&target)
            .into_iter()
            .map(|n| (n.id, n.addr))
            .collect();

        let mut used_fallback = false;
        if candidates.is_empty() {
            // NodeId::default() is a zero-ID placeholder; the real ID is learned from
            // the response and added to the routing table then
            for &addr in &self.bootstrap_addrs {
                candidates.push((NodeId::default(), addr));
            }
            used_fallback = true;
        }

        if candidates.is_empty() {
            warn!("DHT: no candidates — bootstrap DNS may have failed");
        }

        let query = GetPeersQuery {
            candidates,
            queried: HashSet::new(),
            peers: Vec::new(),
            inflight: 0,
            result_tx: tx,
            deadline: deadline.min(Instant::now() + QUERY_TIMEOUT),
            used_bootstrap_fallback: used_fallback,
            bootstrap_retries: 0,
        };
        self.queries.insert(info_hash, query);
        info!(
            "DHT: starting get_peers query (candidates: {})",
            self.queries[&info_hash].candidates.len()
        );
        self.pump(info_hash);
    }

    /// Dispatch up to ALPHA concurrent `get_peers` requests for a query.
    ///
    /// Takes the next unvisited candidates from the front of the sorted list
    /// until ALPHA requests are in-flight for this query.
    ///
    /// # Arguments
    ///
    /// * `info_hash` - 20-byte torrent info hash identifying the active query.
    fn pump(&mut self, info_hash: [u8; 20]) {
        let to_send: Vec<(NodeId, SocketAddrV4)> = {
            let q = match self.queries.get_mut(&info_hash) {
                Some(q) => q,
                None => return,
            };
            let need = ALPHA.saturating_sub(q.inflight);
            let mut batch = Vec::new();
            while batch.len() < need && !q.candidates.is_empty() {
                let (id, addr) = q.candidates.remove(0);
                if !q.queried.contains(&addr) {
                    batch.push((id, addr));
                }
            }
            batch
        };

        for (_, addr) in to_send {
            let txid = self.next_txid();
            let data = msg_get_peers(&txid, &self.id, &info_hash);
            if self.send_to(&data, addr) {
                if let Some(q) = self.queries.get_mut(&info_hash) {
                    // Insert into queried only after a successful send, so addresses whose
                    // UDP send fails can be retried if re-discovered
                    q.queried.insert(addr);
                    q.inflight += 1;
                    debug!("DHT: get_peers → {} (inflight={})", addr, q.inflight);
                }
                self.track(txid, QueryKind::GetPeers(info_hash), addr);
            }
        }
    }

    /// Dispatch a decoded incoming message to the appropriate handler.
    ///
    /// # Arguments
    ///
    /// * `msg` - Decoded incoming DHT message.
    /// * `from` - IPv4 address of the sender.
    fn handle(&mut self, msg: Incoming, from: SocketAddrV4) {
        // Queries add their sender unchecked, so one host can plant made-up IDs.
        // Accepted on purpose for a leech; only announces are token-gated
        match msg.kind {
            InKind::Ping { id } => {
                self.rt.add(Node::new(id, from));
                let resp = msg_pong(&msg.txid, &self.id);
                self.send_to(&resp, from);
            }

            InKind::FindNode { id, target } => {
                self.rt.add(Node::new(id, from));
                let closest = self.rt.closest(&target);
                let resp = msg_find_node_resp(&msg.txid, &self.id, &closest);
                self.send_to(&resp, from);
            }

            InKind::GetPeers { id, info_hash } => {
                self.rt.add(Node::new(id, from));
                let token = self.tokens.generate(&from);
                let closest = self.rt.closest(&NodeId(info_hash));
                let resp = msg_get_peers_resp(&msg.txid, &self.id, &token, &closest);
                self.send_to(&resp, from);
            }

            InKind::AnnouncePeer { id, token, .. } => {
                // Only add to the routing table if the token is valid, to stop spoofed
                // announces from poisoning our view of the network
                if self.tokens.valid(&from, &token) {
                    self.rt.add(Node::new(id, from));
                }
                let resp = msg_pong(&msg.txid, &self.id);
                self.send_to(&resp, from);
            }

            InKind::Response { id, nodes, peers } => {
                let Some(kind) = self.take_request(&msg.txid, from) else {
                    return; // unsolicited, spoofed, or already expired by tick()
                };

                // Skip the zero-ID placeholders inserted for bootstrap nodes before we
                // knew their real node ID
                if id != NodeId::default() {
                    self.rt.add(Node::new(id, from));
                }

                match kind {
                    QueryKind::Bootstrap | QueryKind::Maintenance => {
                        for (nid, addr) in &nodes {
                            self.rt.add(Node::new(*nid, *addr));
                        }
                        // Feed newly discovered nodes into any active queries
                        let active: Vec<[u8; 20]> = self.queries.keys().cloned().collect();
                        for ih in active {
                            let target = NodeId(ih);
                            if let Some(q) = self.queries.get_mut(&ih) {
                                insert_candidates(q, &target, &nodes);
                            }
                            self.pump(ih);
                        }
                    }

                    QueryKind::GetPeers(info_hash) => {
                        if let Some(q) = self.queries.get_mut(&info_hash) {
                            q.inflight = q.inflight.saturating_sub(1);

                            for peer in peers {
                                if !q.peers.contains(&peer) {
                                    q.peers.push(peer);
                                }
                            }

                            // Insert newly discovered nodes into the candidate list, keeping
                            // ascending XOR-distance order from the target
                            for (nid, addr) in &nodes {
                                self.rt.add(Node::new(*nid, *addr));
                            }
                            let target = NodeId(info_hash);
                            insert_candidates(q, &target, &nodes);
                        }
                        self.pump(info_hash);
                        self.finish_if_done(info_hash);
                    }
                }
            }

            InKind::Error => {
                if let Some(QueryKind::GetPeers(info_hash)) = self.take_request(&msg.txid, from) {
                    if let Some(q) = self.queries.get_mut(&info_hash) {
                        q.inflight = q.inflight.saturating_sub(1);
                    }
                    self.pump(info_hash);
                    self.finish_if_done(info_hash);
                }
            }
        }
    }

    /// Finalize a query if it has converged or reached its deadline.
    ///
    /// Delivers the collected peer list to the caller.
    ///
    /// # Arguments
    ///
    /// * `info_hash` - 20-byte torrent info hash identifying the query to check.
    fn finish_if_done(&mut self, info_hash: [u8; 20]) {
        let done = self.queries.get(&info_hash).is_some_and(|q| q.is_done());
        if !done {
            return;
        }

        // If we converged with 0 peers but haven't hit the deadline, try routing-table
        // nodes not in our original candidate set (e.g. bootstrap find_node
        // responses that arrived after start_query ran)
        let hit_timeout = self
            .queries
            .get(&info_hash)
            .is_some_and(|q| Instant::now() >= q.deadline);
        if !hit_timeout {
            // Extract values we need before the mutable borrow
            let should_retry_bootstrap = self.queries.get(&info_hash).is_some_and(|q| {
                q.peers.is_empty()
                    && q.candidates.is_empty()
                    && q.inflight == 0
                    && q.used_bootstrap_fallback
                    && q.bootstrap_retries < 15
            });

            if should_retry_bootstrap {
                if let Some(q) = self.queries.get_mut(&info_hash) {
                    q.queried.clear();
                    q.bootstrap_retries += 1;
                    for &addr in &self.bootstrap_addrs {
                        q.candidates.push((NodeId::default(), addr));
                    }
                    // Also include any routing table nodes learned since last attempt
                    let target = NodeId(info_hash);
                    for node in self.rt.closest(&target) {
                        q.candidates.push((node.id, node.addr));
                    }
                    debug!(
                        "DHT: bootstrap retry {} (candidates: {})",
                        q.bootstrap_retries,
                        q.candidates.len()
                    );
                }
                self.pump(info_hash);
                return;
            }

            let exhausted = self
                .queries
                .get(&info_hash)
                .is_some_and(|q| q.peers.is_empty() && q.candidates.is_empty() && q.inflight == 0);

            if exhausted {
                let target = NodeId(info_hash);
                let new_candidates: Vec<(NodeId, SocketAddrV4)> = self
                    .rt
                    .closest(&target)
                    .into_iter()
                    .filter(|n| {
                        self.queries
                            .get(&info_hash)
                            .is_some_and(|q| !q.queried.contains(&n.addr))
                    })
                    .map(|n| (n.id, n.addr))
                    .collect();
                if !new_candidates.is_empty() {
                    if let Some(q) = self.queries.get_mut(&info_hash) {
                        insert_candidates(q, &target, &new_candidates);
                    }
                    self.pump(info_hash);
                    return;
                }
            }
        }

        if let Some(q) = self.queries.remove(&info_hash) {
            info!("DHT: get_peers complete ({} peers)", q.peers.len());
            let _ = q.result_tx.send(q.peers);
        }

        // Discard in-flight entries still referencing this query, so late-arriving
        // responses are not routed to a now-removed map entry
        self.forget_query_requests(info_hash);
    }

    /// Expire timed-out requests and force-complete queries that have hit their deadline.
    ///
    /// Called on every iteration of the actor loop so timeouts are caught promptly
    /// without a dedicated timer thread.
    fn tick(&mut self) {
        let now = Instant::now();

        // Drain pending queries: start them once the routing table is populated or
        // the bootstrap grace period has elapsed, whichever comes first
        let table_empty = self.rt.is_empty();
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|(_, queued)| !table_empty || queued.elapsed() > BOOTSTRAP_GRACE);
        self.pending = waiting;
        for (lookup, _) in ready {
            info!("DHT: starting deferred get_peers query");
            self.start_query(lookup);
        }

        // First pass: expire requests with no reply within REQUEST_TIMEOUT. Each
        // expiry frees an inflight slot, so pump() can dispatch a replacement
        let timed_out: Vec<Vec<u8>> = self
            .inflight
            .iter()
            .filter(|(_, request)| now.duration_since(request.sent) > REQUEST_TIMEOUT)
            .map(|(txid, _)| txid.clone())
            .collect();

        for txid in timed_out {
            if let Some(Request {
                kind: QueryKind::GetPeers(info_hash),
                ..
            }) = self.inflight.remove(&txid)
            {
                if let Some(q) = self.queries.get_mut(&info_hash) {
                    q.inflight = q.inflight.saturating_sub(1);
                }
                self.pump(info_hash);
                self.finish_if_done(info_hash);
            }
            // Other timeouts are removed silently; they don't affect any query
        }

        // Second pass: force-complete any query past its deadline
        // regardless of outstanding requests, to bound total latency
        let stale: Vec<[u8; 20]> = self
            .queries
            .iter()
            .filter(|(_, q)| now >= q.deadline)
            .map(|(ih, _)| *ih)
            .collect();

        for ih in stale {
            self.finish_if_done(ih);
        }
    }
}

/// Mainline DHT client (BEP 5).
///
/// Spawns a background actor thread on construction and begins bootstrapping
/// against well-known nodes. The routing table is populated asynchronously;
/// peer lookups issued immediately will still work by falling back to the
/// bootstrap nodes as initial query candidates.
pub struct Dht {
    tx: Sender<Cmd>,
}

impl Dht {
    /// Bind a UDP socket on an ephemeral port and launch the DHT actor thread.
    pub fn new() -> io::Result<Self> {
        let actor = Actor::new()?;
        let (tx, rx) = bounded(64);
        thread::Builder::new()
            .name("dht".into())
            .spawn(move || actor.run(rx))?;
        Ok(Dht { tx })
    }

    /// Find peers announcing `info_hash`.
    ///
    /// Blocks until the iterative lookup converges or `timeout` elapses.
    /// Returns an empty vec if the DHT is unreachable or no peers are found.
    ///
    /// # Arguments
    ///
    /// * `info_hash` - 20-byte SHA-1 info hash of the torrent.
    /// * `timeout` - Maximum time to wait for the lookup to converge.
    pub fn get_peers(&self, info_hash: [u8; 20], timeout: Duration) -> Vec<SocketAddrV4> {
        let (result_tx, result_rx) = bounded(1);
        if self
            .tx
            .send(Cmd::GetPeers(Lookup {
                info_hash,
                deadline: Instant::now() + timeout,
                tx: result_tx,
            }))
            .is_err()
        {
            return vec![];
        }
        result_rx
            .recv_timeout(timeout + Duration::from_secs(5))
            .unwrap_or_default()
    }
}

impl Drop for Dht {
    fn drop(&mut self) {
        let _ = self.tx.try_send(Cmd::Shutdown);
    }
}

/// Run a DHT get_peers query and merge the results into `peers`, deduplicating
/// by IP:port.
///
/// # Arguments
///
/// * `peers` - Existing peer list (e.g. from tracker response) to merge into.
/// * `dht` - Optional DHT handle; if `None`, `peers` is returned unchanged.
/// * `info_hash` - 20-byte SHA-1 info hash of the torrent.
pub(crate) fn merge_dht_peers(
    mut peers: Vec<Peer>,
    dht: Option<&Dht>,
    info_hash: &[u8],
) -> Vec<Peer> {
    let Some(dht) = dht else {
        return peers;
    };
    let info_hash_arr: [u8; 20] = match info_hash.try_into() {
        Ok(arr) => arr,
        Err(_) => return peers,
    };
    let dht_addrs = dht.get_peers(info_hash_arr, DHT_LOOKUP_TIMEOUT);
    debug!("DHT discovered {} peers", dht_addrs.len());
    for addr in dht_addrs {
        if peers.len() >= MAX_TOTAL_PEERS {
            break;
        }
        let already_have = peers
            .iter()
            .any(|p| p.ip == *addr.ip() && p.port == addr.port());
        if !already_have {
            peers.push(Peer {
                id: 0,
                ip: *addr.ip(),
                port: addr.port(),
            });
        }
    }
    peers
}
