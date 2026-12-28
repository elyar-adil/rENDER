//! Decode completed HTTP/2 streams outside the shared connection lock.

use std::io::Read;

use brotli_decompressor::Decompressor;
use flate2::{Decompress, FlushDecompress, Status, bufread::MultiGzDecoder};

use super::{CancelToken, FetchError, Header};

/// Decode only the available prefix. EOF may be in the middle of a coding.
/// The full decoder remains responsible for checksums, limits and errors.
pub(super) fn preview(input: &[u8], coding: &str, limit: usize) -> Vec<u8> {
    let reader: Box<dyn Read + '_> = match coding.trim().to_ascii_lowercase().as_str() {
        "br" => Box::new(Decompressor::new(input, 4096)),
        "gzip" | "x-gzip" => Box::new(MultiGzDecoder::new(input)),
        "deflate" => Box::new(flate2::read::ZlibDecoder::new(input)),
        "identity" => Box::new(input),
        _ => return Vec::new(),
    };
    let mut bytes = Vec::new();
    let _ = reader.take(limit as u64).read_to_end(&mut bytes);
    bytes
}

/// The frame layer has already bounded the wire bytes. Bound each decoded
/// representation too, including any intermediate ones for stacked codings.
pub(super) fn decode(
    headers: &mut Vec<Header>,
    mut body: Vec<u8>,
    limit: usize,
    cancel: &CancelToken,
) -> Result<Vec<u8>, FetchError> {
    // RFC 9110 §8.4 lists codings in the order they were applied, even
    // when the list is split across several field lines.
    let mut layers = 0;
    for header in headers
        .iter()
        .rev()
        .filter(|h| h.name.eq_ignore_ascii_case("content-encoding"))
    {
        let value = std::str::from_utf8(&header.value)
            .map_err(|_| FetchError::Protocol("invalid Content-Encoding".into()))?;
        for coding in value.rsplit(',').map(str::trim_ascii) {
            if coding.is_empty() || coding.eq_ignore_ascii_case("identity") {
                continue;
            }
            // Bound cumulative work independently of the header byte limit.
            layers += 1;
            if layers > 4 {
                return Err(FetchError::Protocol("too many content codings".into()));
            }
            if cancel.is_cancelled() {
                return Err(FetchError::Cancelled);
            }
            body = if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
                read_decoded(MultiGzDecoder::new(body.as_slice()), coding, limit, cancel)?
            } else if coding.eq_ignore_ascii_case("br") {
                read_decoded(
                    Decompressor::new(body.as_slice(), 4096),
                    coding,
                    limit,
                    cancel,
                )?
            } else if coding.eq_ignore_ascii_case("deflate") {
                inflate(&body, limit, cancel)?
            } else {
                return Err(FetchError::Protocol(format!(
                    "unsupported content coding {coding:?}"
                )));
            };
        }
    }
    if layers != 0 {
        // As on the ureq path, these two fields only describe the wire bytes.
        headers.retain(|h| {
            !h.name.eq_ignore_ascii_case("content-encoding")
                && !h.name.eq_ignore_ascii_case("content-length")
        });
    }
    Ok(body)
}

fn read_decoded(
    mut reader: impl Read,
    coding: &str,
    limit: usize,
    cancel: &CancelToken,
) -> Result<Vec<u8>, FetchError> {
    let mut output = Vec::new();
    let mut chunk = [0_u8; 16 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(FetchError::Cancelled);
        }
        let count = reader
            .read(&mut chunk)
            .map_err(|error| FetchError::Protocol(format!("invalid {coding} body: {error}")))?;
        if count == 0 {
            return Ok(output);
        }
        if count > limit.saturating_sub(output.len()) {
            return Err(FetchError::BodyLimitExceeded { limit });
        }
        output.extend_from_slice(&chunk[..count]);
    }
}

/// RFC 9110 §8.4.1.2 requires a zlib wrapper, but some origins omit it.
/// Inspect CMF/FLG before choosing the decoder. Require a real stream end
/// because the higher-level flate2 reader treats truncated input as EOF.
fn inflate(input: &[u8], limit: usize, cancel: &CancelToken) -> Result<Vec<u8>, FetchError> {
    let wrapped = matches!(input, &[cmf, flg, ..] if cmf & 0x0f == 8 && cmf >> 4 <= 7
        && u16::from_be_bytes([cmf, flg]) % 31 == 0);
    let mut decoder = Decompress::new(wrapped);
    let mut output = Vec::new();
    let mut chunk = [0_u8; 16 * 1024];
    loop {
        if cancel.is_cancelled() {
            return Err(FetchError::Cancelled);
        }
        let start = usize::try_from(decoder.total_in()).expect("offset fits input slice");
        let status = decoder
            .decompress(&input[start..], &mut chunk, FlushDecompress::None)
            .map_err(|_| FetchError::Protocol("invalid deflate body".into()))?;
        let count =
            usize::try_from(decoder.total_out()).expect("offset fits output buffer") - output.len();
        if count > limit.saturating_sub(output.len()) {
            return Err(FetchError::BodyLimitExceeded { limit });
        }
        output.extend_from_slice(&chunk[..count]);
        if status == Status::StreamEnd {
            return Ok(output);
        }
        if count == 0 && decoder.total_in() == start as u64 {
            return Err(FetchError::Protocol("incomplete deflate body".into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use flate2::Compression;
    use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};

    use super::{CancelToken, FetchError, Header, decode};

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut writer = GzEncoder::new(Vec::new(), Compression::fast());
        writer.write_all(bytes).unwrap();
        writer.finish().unwrap()
    }

    fn zlib(bytes: &[u8]) -> Vec<u8> {
        let mut writer = ZlibEncoder::new(Vec::new(), Compression::fast());
        writer.write_all(bytes).unwrap();
        writer.finish().unwrap()
    }

    fn encoding(name: &str) -> Header {
        Header {
            name: "Content-Encoding".into(),
            value: name.as_bytes().to_vec(),
        }
    }

    #[test]
    fn reverses_stacked_codings_across_lists_and_repeated_fields() {
        let mut headers = vec![encoding("x-GZip, DeFlAtE"), encoding("gzip, identity")];
        let joined = [gzip(b"first "), gzip(b"second")].concat();
        let body = decode(
            &mut headers,
            gzip(&zlib(&joined)),
            1024,
            &CancelToken::default(),
        )
        .unwrap();
        assert_eq!(body, b"first second");
        assert_eq!(headers, [] as [Header; 0]);
    }

    #[test]
    fn accepts_brotli_but_rejects_truncated_streams() {
        let wire = b"\x8f\x02\x80hello\n\x03";
        let mut headers = vec![encoding("br")];
        let cancel = CancelToken::default();
        assert!(matches!(
            decode(&mut headers, wire[..wire.len() - 1].to_vec(), 16, &cancel),
            Err(FetchError::Protocol(_))
        ));
        assert_eq!(
            decode(&mut headers, wire.to_vec(), 16, &cancel).unwrap(),
            b"hello\n"
        );
    }

    #[test]
    fn deflate_with_or_without_a_zlib_wrapper_requires_a_complete_bounded_stream() {
        let plain = vec![b'x'; 65_536];
        let mut raw = DeflateEncoder::new(Vec::new(), Compression::fast());
        raw.write_all(&plain).unwrap();
        let cancel = CancelToken::default();
        for mut wire in [zlib(&plain), raw.finish().unwrap()] {
            let mut headers = vec![encoding("deflate")];
            let limit = plain.len() - 1;
            assert_eq!(
                decode(&mut headers, wire.clone(), limit, &cancel),
                Err(FetchError::BodyLimitExceeded { limit })
            );
            assert_eq!(
                decode(&mut headers, wire.clone(), plain.len(), &cancel).unwrap(),
                plain
            );
            wire.pop();
            let mut headers = vec![encoding("deflate")];
            assert!(matches!(
                decode(&mut headers, wire, plain.len(), &cancel),
                Err(FetchError::Protocol(_))
            ));
        }
    }

    #[test]
    fn rejects_unsupported_coding_and_corrupt_gzip_and_observes_cancellation() {
        let mut body = gzip(b"data");
        *body.last_mut().unwrap() ^= 1;
        let cancel = CancelToken::default();
        for coding in ["compress", "gzip"] {
            let mut headers = vec![encoding(coding)];
            assert!(matches!(
                decode(&mut headers, body.clone(), 128, &cancel),
                Err(FetchError::Protocol(_))
            ));
        }
        cancel.cancel();
        assert_eq!(
            decode(&mut vec![encoding("gzip")], body, 128, &cancel),
            Err(FetchError::Cancelled)
        );
    }
}
