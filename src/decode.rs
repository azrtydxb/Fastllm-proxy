//! Compressed request bodies.
//!
//! Claude Code gzips what it sends to Anthropic and Codex uses zstd, so a
//! request that reaches this proxy without the client knowing about it arrives
//! compressed. The model name has to be read either way.
//!
//! The one rule that matters is the bound: a few kilobytes can decompress to
//! gigabytes, so output is capped at the same size a plain body is, and the
//! decoder stops there rather than finding out afterwards.

use bytes::Bytes;
use std::io::Read;

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Output would pass the cap.
    TooLarge,
    /// An encoding, or a stack of them, this proxy does not read.
    Unsupported,
    Invalid,
}

/// Decompress `body` according to a `Content-Encoding` value. `identity` and
/// an empty value return the bytes as they are.
pub fn decode(encoding: &str, body: &Bytes, max: usize) -> Result<Bytes, DecodeError> {
    match encoding.trim().to_ascii_lowercase().as_str() {
        "" | "identity" => Ok(body.clone()),
        "gzip" | "x-gzip" => read_capped(flate2::read::MultiGzDecoder::new(&body[..]), max),
        "deflate" => read_capped(flate2::read::ZlibDecoder::new(&body[..]), max),
        "zstd" => {
            // The decoder allocates the window a frame declares, before a byte
            // of output exists, and refuses one above its own limit.
            let d = ruzstd::decoding::StreamingDecoder::new(&body[..])
                .map_err(|_| DecodeError::Invalid)?;
            read_capped(d, max)
        }
        _ => Err(DecodeError::Unsupported),
    }
}

fn read_capped(reader: impl Read, max: usize) -> Result<Bytes, DecodeError> {
    let mut out = Vec::new();
    // One past the cap, so "exactly the cap" and "more" can be told apart.
    reader
        .take(max as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| DecodeError::Invalid)?;
    if out.len() > max {
        return Err(DecodeError::TooLarge);
    }
    Ok(out.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn gzip(data: &[u8]) -> Bytes {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(data).unwrap();
        e.finish().unwrap().into()
    }

    fn zstd(data: &[u8]) -> Bytes {
        ruzstd::encoding::compress_to_vec(data, ruzstd::encoding::CompressionLevel::Fastest).into()
    }

    #[test]
    fn known_encodings_round_trip() {
        let body = br#"{"model":"m"}"#;
        assert_eq!(&decode("gzip", &gzip(body), 100).unwrap()[..], body);
        assert_eq!(&decode(" GZIP ", &gzip(body), 100).unwrap()[..], body);
        assert_eq!(&decode("zstd", &zstd(body), 100).unwrap()[..], body);
        let plain = Bytes::from_static(body);
        assert_eq!(decode("identity", &plain, 100).unwrap(), plain);
    }

    #[test]
    fn a_small_body_cannot_expand_past_the_cap() {
        let zeros = vec![0u8; 4 * 1024 * 1024];
        for (name, small) in [("gzip", gzip(&zeros)), ("zstd", zstd(&zeros))] {
            assert!(small.len() < 64 * 1024, "{name}");
            assert_eq!(decode(name, &small, 64 * 1024), Err(DecodeError::TooLarge));
        }
        assert!(decode("gzip", &gzip(&zeros), zeros.len()).is_ok());
    }

    #[test]
    fn what_cannot_be_read_is_an_error_and_not_a_guess() {
        let b = Bytes::from_static(b"{}");
        assert_eq!(decode("gzip", &b, 100), Err(DecodeError::Invalid));
        assert_eq!(decode("zstd", &b, 100), Err(DecodeError::Invalid));
        assert_eq!(decode("br", &b, 100), Err(DecodeError::Unsupported));
        assert_eq!(decode("gzip, zstd", &b, 100), Err(DecodeError::Unsupported));
    }
}
