//! gzip for what a compute node and its control plane send each other
//! when both speak it (protocol v8): a `node_api` response on a pooled
//! connection, a node's session listing on its tunnel. JSON shrinks
//! several times over; TLS does not compress.

use std::io::{Read, Write};

use anyhow::ensure;

/// Below this, gzip's header and checksum cost more than it saves.
pub(crate) const MIN_PACKED: usize = 512;

/// `bytes`, gzipped.
pub(crate) fn gzip(bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut encoder = flate2::write::GzEncoder::new(
        Vec::with_capacity(bytes.len() / 4),
        flate2::Compression::fast(),
    );
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

/// `bytes` gunzipped, refused past `limit` bytes: a small packed body may
/// not stand for an unbounded one.
pub(crate) fn gunzip(bytes: &[u8], limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .take(limit as u64 + 1)
        .read_to_end(&mut out)?;
    ensure!(out.len() <= limit, "a packed body is too large");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_round_trips_and_a_bomb_is_refused() -> anyhow::Result<()> {
        let json = br#"{"rows":[{"session":"a","label":"b"}]}"#.repeat(200);
        let packed = gzip(&json)?;
        assert!(
            packed.len() * 5 < json.len(),
            "{} vs {}",
            packed.len(),
            json.len()
        );
        assert_eq!(gunzip(&packed, json.len())?, json);
        assert!(gunzip(&packed, json.len() - 1).is_err());
        assert!(gunzip(b"not gzip", 1024).is_err());
        Ok(())
    }
}
