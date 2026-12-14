//! gzip for what a compute node and its control plane send each other
//! when both speak it (protocol v8): a `node_api` response on a pooled
//! connection, a node's session listing on its tunnel. JSON shrinks
//! several times over; TLS does not compress.
//!
//! And for the lines of a paired device's app session and streams when
//! both speak protocol v9 ([`pack_line`], [`unpack_line`]): a long line
//! goes as a header, `:gz <N>\n`, and the `N` bytes of its gzip right
//! after, raw. No JSON line starts with `:`, and a blank line is still a
//! keepalive.

use std::io::{Read, Write};

use anyhow::{Context, bail, ensure};
use tokio::io::{AsyncRead, AsyncReadExt};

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

/// How a packed line starts: `:gz <N>\n`, then `N` bytes of gzip.
pub(crate) const PACKED_HEADER: &[u8] = b":gz ";

/// The most digits of a packed line's length: more than any limit has.
const MAX_LENGTH_DIGITS: usize = 10;

/// `line` (whole: its newline at the end) as a v9 connection carries it:
/// packed when it is [`MIN_PACKED`] long or more and the packed line, its
/// header and the gzip of the line without its newline, is the shorter;
/// else as it is. One buffer either way, written whole: nothing (a
/// keepalive) comes between a header and its bytes.
pub(crate) fn pack_line(line: Vec<u8>) -> Vec<u8> {
    if line.len() < MIN_PACKED || line.last() != Some(&b'\n') {
        return line;
    }
    let Ok(packed) = gzip(&line[..line.len() - 1]) else {
        return line;
    };
    let header = format!(":gz {}\n", packed.len());
    if header.len() + packed.len() >= line.len() {
        return line;
    }
    let mut framed = Vec::with_capacity(header.len() + packed.len());
    framed.extend_from_slice(header.as_bytes());
    framed.extend_from_slice(&packed);
    framed
}

/// One line of a v9 connection, `line` as it was read (its newline at the
/// end), without its newline: a packed line's header is followed on
/// `reader` by its gzip, read here, which may unpack to at most `limit`
/// bytes and one line; any other line is itself.
pub async fn unpack_line<R: AsyncRead + Unpin>(
    mut line: Vec<u8>,
    reader: &mut R,
    limit: usize,
) -> anyhow::Result<Vec<u8>> {
    ensure!(line.last() == Some(&b'\n'), "a line without its end");
    line.pop();
    let Some(length) = line.strip_prefix(PACKED_HEADER) else {
        return Ok(line);
    };
    let length = packed_length(length)?;
    ensure!(length <= limit, "a packed line is too large");
    let mut packed = vec![0; length];
    reader
        .read_exact(&mut packed)
        .await
        .context("a packed line ended early")?;
    let unpacked = gunzip(&packed, limit)?;
    ensure!(
        !unpacked.contains(&b'\n'),
        "a packed line holds more than one line"
    );
    Ok(unpacked)
}

/// The `N` of `:gz <N>`: decimal digits only, more than none.
fn packed_length(digits: &[u8]) -> anyhow::Result<usize> {
    if digits.is_empty()
        || digits.len() > MAX_LENGTH_DIGITS
        || !digits.iter().all(u8::is_ascii_digit)
    {
        bail!("a packed line's length is not a number");
    }
    let length: usize = std::str::from_utf8(digits)?.parse()?;
    ensure!(length > 0, "an empty packed line");
    Ok(length)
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

    fn json_line(rows: usize) -> Vec<u8> {
        let mut line = br#"{"rows":["#.to_vec();
        for i in 0..rows {
            if i > 0 {
                line.push(b',');
            }
            line.extend_from_slice(
                format!(r#"{{"session":"s-{i}","label":"a label"}}"#).as_bytes(),
            );
        }
        line.extend_from_slice(b"]}\n");
        line
    }

    async fn unpack(wire: &[u8], limit: usize) -> anyhow::Result<Vec<u8>> {
        let mut reader = tokio::io::BufReader::new(wire);
        let mut line = Vec::new();
        tokio::io::AsyncBufReadExt::read_until(&mut reader, b'\n', &mut line).await?;
        unpack_line(line, &mut reader, limit).await
    }

    #[tokio::test]
    async fn a_long_line_is_packed_and_unpacked_whole() -> anyhow::Result<()> {
        let line = json_line(200);
        let packed = pack_line(line.clone());
        assert!(packed.starts_with(b":gz "));
        assert!(
            packed.len() * 5 < line.len(),
            "{} vs {}",
            packed.len(),
            line.len()
        );
        let header_end = packed.iter().position(|b| *b == b'\n').unwrap();
        let length: usize = std::str::from_utf8(&packed[4..header_end])?.parse()?;
        assert_eq!(packed.len(), header_end + 1 + length);
        assert_eq!(unpack(&packed, line.len()).await?, line[..line.len() - 1]);
        Ok(())
    }

    #[tokio::test]
    async fn a_short_or_incompressible_line_goes_as_it_is() -> anyhow::Result<()> {
        let short = b"{\"type\":\"keepalive\"}\n".to_vec();
        assert_eq!(pack_line(short.clone()), short);
        assert_eq!(pack_line(b"\n".to_vec()), b"\n");
        // Random bytes do not shrink: gzip would only add to them.
        let mut noise = Vec::new();
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..2048 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            noise.push(match x as u8 {
                b'\n' => b' ',
                byte => byte,
            });
        }
        let mut line = b"\"".to_vec();
        line.extend(&noise);
        line.extend_from_slice(b"\"\n");
        assert_eq!(pack_line(line.clone()), line);
        // A line without its end (a stream that ended mid-line) is never
        // packed.
        let unended = json_line(200);
        let unended = unended[..unended.len() - 1].to_vec();
        assert_eq!(pack_line(unended.clone()), unended);
        // And a plain line read back is itself, its newline left off.
        assert_eq!(unpack(&short, 64).await?, short[..short.len() - 1]);
        Ok(())
    }

    #[tokio::test]
    async fn a_packed_line_past_its_limit_or_malformed_is_refused() -> anyhow::Result<()> {
        // A bomb: a few kilobytes standing for more than the limit.
        let limit = 1 << 20;
        let bomb = gzip(&vec![b' '; limit + 1])?;
        let mut wire = format!(":gz {}\n", bomb.len()).into_bytes();
        wire.extend(&bomb);
        let refused = unpack(&wire, limit).await.unwrap_err();
        assert!(refused.to_string().contains("too large"), "{refused:#}");
        // Its packed bytes past the limit: refused before they are read.
        let refused = unpack(format!(":gz {}\n", limit + 1).as_bytes(), limit)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("too large"), "{refused:#}");
        for header in [
            ":gz \n",
            ":gz +5\n",
            ":gz -5\n",
            ":gz 0\n",
            ":gz 5x\n",
            ":gz 99999999999\n",
        ] {
            assert!(
                unpack(header.as_bytes(), limit).await.is_err(),
                "{header:?}"
            );
        }
        // Cut short.
        let line = pack_line(json_line(200));
        assert!(unpack(&line[..line.len() - 3], limit).await.is_err());
        // Not gzip.
        assert!(unpack(b":gz 8\nnot gzip", limit).await.is_err());
        // Two lines in one.
        let two = gzip(b"{}\n{}")?;
        let mut wire = format!(":gz {}\n", two.len()).into_bytes();
        wire.extend(&two);
        assert!(unpack(&wire, limit).await.is_err());
        Ok(())
    }
}
