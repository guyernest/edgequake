//! Relative-path codec for raw-docs object keys (`codec_version: 1`).
//!
//! A relative path such as `tables/refunds.md` must live in ONE S3 key segment:
//! `{tenant}/{workspace}/{namespace}/{sha256}/{encode(rel)}`. The encoding is the one
//! pinned by `adr-corpus-source-key-contract.md` and the `relative-path-codec.json`
//! fixture (shared with the TypeScript admin app):
//!
//! 1. escape `%` FIRST as `%25`,
//! 2. then `/` as `%2F`,
//! 3. then every code point above U+007F as its UTF-8 bytes in uppercase `%XX` form.
//!
//! Everything else (spaces, `#`, `?`, ...) is left alone.

use thiserror::Error;

/// A relative path that must not be stored.
///
/// The sanitiser is deliberately strict: one malformed key fails every Build of the
/// instance, because the reader refuses the whole listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum UnsafeRelativePath {
    /// The path is empty.
    #[error("relative path is empty")]
    Empty,
    /// The path starts with `/`.
    #[error("relative path has a leading separator")]
    LeadingSeparator,
    /// The path ends with `/`.
    #[error("relative path has a trailing separator")]
    TrailingSeparator,
    /// The path contains a backslash.
    #[error("relative path contains a backslash")]
    Backslash,
    /// The path contains an ASCII control character (U+0000-U+001F, U+007F).
    #[error("relative path contains a control character")]
    ControlCharacter,
    /// A segment is empty, `.` or `..`.
    #[error("relative path contains an empty, '.' or '..' segment")]
    BadSegment,
}

/// A malformed encoded relative path.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RelativePathDecodeError {
    /// `%` is not followed by two hex digits.
    #[error("invalid or truncated escape at byte {0}")]
    BadEscape(usize),
    /// The decoded bytes are not valid UTF-8.
    #[error("decoded path is not valid UTF-8")]
    NotUtf8,
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// Encode a relative path into a single key segment (codec version 1).
pub fn encode_relative_path(rel: &str) -> String {
    let mut out = String::with_capacity(rel.len());
    for ch in rel.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '/' => out.push_str("%2F"),
            c if c.is_ascii() => out.push(c),
            c => {
                let mut buf = [0u8; 4];
                for &b in c.encode_utf8(&mut buf).as_bytes() {
                    out.push('%');
                    out.push(HEX_UPPER[(b >> 4) as usize] as char);
                    out.push(HEX_UPPER[(b & 0xF) as usize] as char);
                }
            }
        }
    }
    out
}

/// Decode a key segment produced by [`encode_relative_path`].
///
/// # Errors
///
/// [`RelativePathDecodeError::BadEscape`] for a non-hex digit after `%` or a truncated
/// escape; [`RelativePathDecodeError::NotUtf8`] when the decoded bytes are not UTF-8.
pub fn decode_relative_path(encoded: &str) -> Result<String, RelativePathDecodeError> {
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = bytes.get(i + 1).and_then(|b| hex_val(*b));
            let lo = bytes.get(i + 2).and_then(|b| hex_val(*b));
            match (hi, lo) {
                (Some(h), Some(l)) => out.push(h << 4 | l),
                _ => return Err(RelativePathDecodeError::BadEscape(i)),
            }
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| RelativePathDecodeError::NotUtf8)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Check a relative path against the sanitiser rules.
///
/// # Errors
///
/// The first [`UnsafeRelativePath`] rule the path breaks.
pub fn check_relative_path(rel: &str) -> Result<(), UnsafeRelativePath> {
    if rel.is_empty() {
        return Err(UnsafeRelativePath::Empty);
    }
    if rel.starts_with('/') {
        return Err(UnsafeRelativePath::LeadingSeparator);
    }
    if rel.ends_with('/') {
        return Err(UnsafeRelativePath::TrailingSeparator);
    }
    if rel.contains('\\') {
        return Err(UnsafeRelativePath::Backslash);
    }
    if rel.chars().any(|c| c.is_ascii_control()) {
        return Err(UnsafeRelativePath::ControlCharacter);
    }
    if rel
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err(UnsafeRelativePath::BadSegment);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// Load the codec fixture: `GRAPHRAG_FIXTURES_DIR` (the canonical pmcp-run copy)
    /// when set, otherwise the vendored copy under `tests/fixtures/`.
    fn fixture() -> Value {
        let dir = std::env::var("GRAPHRAG_FIXTURES_DIR")
            .unwrap_or_else(|_| format!("{}/tests/fixtures", env!("CARGO_MANIFEST_DIR")));
        let raw = std::fs::read_to_string(format!("{dir}/relative-path-codec.json"))
            .expect("relative-path-codec.json readable");
        serde_json::from_str(&raw).expect("fixture is JSON")
    }

    #[test]
    fn fixture_declares_codec_version_1() {
        assert_eq!(fixture()["codec_version"], 1);
    }

    #[test]
    fn encode_cases_round_trip() {
        let f = fixture();
        let cases = f["encode_cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        for c in cases {
            let path = c["path"].as_str().unwrap();
            let encoded = c["encoded"].as_str().unwrap();
            assert_eq!(encode_relative_path(path), encoded, "encode {path:?}");
            assert_eq!(
                decode_relative_path(encoded).unwrap(),
                path,
                "decode {encoded:?}"
            );
        }
    }

    #[test]
    fn encode_cases_pass_the_sanitiser() {
        let f = fixture();
        for c in f["encode_cases"].as_array().unwrap() {
            let path = c["path"].as_str().unwrap();
            assert_eq!(check_relative_path(path), Ok(()), "{path:?}");
        }
    }

    #[test]
    fn decode_error_cases_are_refused() {
        let f = fixture();
        let cases = f["decode_error_cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        for c in cases {
            let encoded = c["encoded"].as_str().unwrap();
            assert!(decode_relative_path(encoded).is_err(), "{encoded:?}");
        }
    }

    #[test]
    fn unsafe_rel_cases_fail_the_sanitiser() {
        let f = fixture();
        let cases = f["unsafe_rel_cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        for c in cases {
            let rel = c["rel"].as_str().unwrap();
            assert!(check_relative_path(rel).is_err(), "{rel:?} ({})", c["why"]);
        }
    }

    #[test]
    fn every_encode_case_yields_a_five_segment_key() {
        use crate::raw_docs::RawDocsStorage;
        let sha = "a".repeat(64);
        let f = fixture();
        for c in f["encode_cases"].as_array().unwrap() {
            let path = c["path"].as_str().unwrap();
            let key =
                RawDocsStorage::build_key("tenant", "ws", "ns", &sha, &encode_relative_path(path))
                    .unwrap();
            assert_eq!(key.split('/').count(), 5, "{path:?} -> {key}");
        }
    }

    #[test]
    fn decode_rejects_invalid_utf8() {
        assert_eq!(
            decode_relative_path("%FF"),
            Err(RelativePathDecodeError::NotUtf8)
        );
    }
}
