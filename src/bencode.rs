//! # Bencode Scanning
//!
//! Minimal reader for the bencoding used by BitTorrent metadata. It only
//! needs to find where a value ends, and to hand back a raw dictionary field
//! byte for byte: `serde_bencode` re-serializes what it deserializes, which
//! does not give back the original bytes an `info_hash` is computed from.
//!
//! Only the structure is walked, never the meaning: a byte string is skipped
//! by its length prefix and an integer by its closing `e`.

/// Byte length of the bencoded value starting at the front of `data`.
///
/// Returns `None` when the data is truncated, malformed, or ends before the
/// value does: everything here comes off the network or out of a file, so a
/// stray `e`, an overflowing length prefix or a cursor past the end is a
/// refusal, not a panic.
///
/// # Arguments
///
/// * `data` - Bencoded data starting at a value boundary.
pub(crate) fn value_len(data: &[u8]) -> Option<usize> {
    let mut pos = 0;
    let mut depth = 0;

    loop {
        match *data.get(pos)? {
            // Dict or list opener: one more container to close
            b'd' | b'l' => {
                depth += 1;
                pos += 1;
            }
            // Container closer: a stray one at the top level closes nothing
            b'e' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                pos += 1;
                if depth == 0 {
                    return Some(pos);
                }
            }
            // Integer: skip from 'i' past its closing 'e'
            b'i' => {
                let offset = data.get(pos + 1..)?.iter().position(|&b| b == b'e')?;
                pos = pos.checked_add(2)?.checked_add(offset)?;
                if depth == 0 {
                    return Some(pos);
                }
            }
            // Byte string: length prefix, ':', then that many bytes
            b'0'..=b'9' => {
                let colon = data.get(pos..)?.iter().position(|&b| b == b':')?;
                let digits = data.get(pos..pos.checked_add(colon)?)?;
                let len: usize = std::str::from_utf8(digits).ok()?.parse().ok()?;
                pos = pos.checked_add(colon)?.checked_add(1)?.checked_add(len)?;
                if pos > data.len() {
                    return None;
                }
                if depth == 0 {
                    return Some(pos);
                }
            }
            _ => return None,
        }
    }
}

/// Raw bytes of `target_key`'s value in the bencoded dictionary `data`.
///
/// Used for the `info` dictionary of a torrent: its hash is taken over the
/// bytes as they were written, so re-serializing a parsed copy would give the
/// wrong `info_hash`.
///
/// # Arguments
///
/// * `data` - Bencoded dictionary, starting at its `d`.
/// * `target_key` - Key to look up, without its length prefix.
pub(crate) fn dict_field_raw<'a>(data: &'a [u8], target_key: &[u8]) -> Option<&'a [u8]> {
    if data.first() != Some(&b'd') {
        return None;
    }

    let mut pos = 1;
    loop {
        match *data.get(pos)? {
            // Keys are byte strings: `e` ends the dictionary, anything else is malformed
            b'0'..=b'9' => {
                let key_len = value_len(data.get(pos..)?)?;
                let key_end = pos.checked_add(key_len)?;
                let key = data.get(pos..key_end)?;
                let colon = key.iter().position(|&b| b == b':')?;

                let val_start = key_end;
                let val_len = value_len(data.get(val_start..)?)?;
                let val_end = val_start.checked_add(val_len)?;

                if key.get(colon + 1..) == Some(target_key) {
                    return data.get(val_start..val_end);
                }
                pos = val_end;
            }
            _ => return None,
        }
    }
}
