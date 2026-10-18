//! Caller `path` normalisation, per-object prechecks and destination-key arithmetic.

use edgequake_storage_aws::{check_relative_path, encode_relative_path, RawDocsStorage};

use super::error::{self, ImportError};
use super::limits::{MAX_KEY_BYTES, MAX_OBJECT_BYTES};

/// The two source types an instance can be created with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceType {
    Okf,
    Documents,
}

impl SourceType {
    /// Parse the wire value.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "okf" => Some(Self::Okf),
            "documents" => Some(Self::Documents),
            _ => None,
        }
    }

    /// Accepted lowercase extensions (pinned to `instance-source-type.ts`).
    pub fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::Okf => &[".md", ".markdown", ".yaml", ".yml", ".json"],
            Self::Documents => &[
                ".md",
                ".markdown",
                ".txt",
                ".pdf",
                ".html",
                ".htm",
                ".docx",
                ".csv",
            ],
        }
    }

    /// Human label used in skip messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::Okf => "an OKF bundle",
            Self::Documents => "a document corpus",
        }
    }
}

/// Why an object is not importable (the scan's `skip_reason`, the copy's item code).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    UnsupportedType,
    TooLarge,
    Empty,
    UnsafePath,
    PathTooLong,
}

impl Refusal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedType => "unsupported_type",
            Self::TooLarge => "too_large",
            Self::Empty => "empty",
            Self::UnsafePath => "unsafe_path",
            Self::PathTooLong => "path_too_long",
        }
    }
}

/// Whether `rel` ends with one of `exts` (lowercase, ASCII), ignoring ASCII case.
pub fn has_extension(rel: &str, exts: &[&str]) -> bool {
    let name = rel.as_bytes();
    exts.iter().any(|e| {
        name.len() >= e.len() && name[name.len() - e.len()..].eq_ignore_ascii_case(e.as_bytes())
    })
}

/// Normalise the caller-typed `path` (an empty path scans the whole location).
///
/// Refusals, in order: leading `/`, backslash, ASCII control character, a percent-escape of
/// `/`, `\` or `.`, and (after removing ONE trailing `/`) an empty, `.` or `..` segment are
/// `unsafe_path`; a UTF-8 length over 1,024 bytes is `path_too_long`. Otherwise a trailing
/// `/` is appended when the path is non-empty and lacks one.
pub fn normalize_path(path: &str) -> Result<String, ImportError> {
    let unsafe_path =
        |why: &str| ImportError::bad_request(error::UNSAFE_PATH, format!("unsafe path: {why}"));
    if path.is_empty() {
        return Ok(String::new());
    }
    if path.starts_with('/') {
        return Err(unsafe_path("leading '/'"));
    }
    if path.contains('\\') {
        return Err(unsafe_path("backslash"));
    }
    if path.chars().any(|c| c.is_ascii_control()) {
        return Err(unsafe_path("control character"));
    }
    let lower = path.to_ascii_lowercase();
    if ["%2f", "%5c", "%2e"].iter().any(|e| lower.contains(e)) {
        return Err(unsafe_path("percent-escaped '/', '\\' or '.'"));
    }
    let body = path.strip_suffix('/').unwrap_or(path);
    if body
        .split('/')
        .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err(unsafe_path("empty, '.' or '..' segment"));
    }
    if path.len() > MAX_KEY_BYTES {
        return Err(ImportError::bad_request(
            error::PATH_TOO_LONG,
            format!("path is longer than {MAX_KEY_BYTES} bytes"),
        ));
    }
    Ok(format!("{body}/"))
}

/// Length in bytes of the destination key for `rel`, with a 64-character hash.
pub fn destination_key_len(tenant: &str, workspace: &str, namespace: &str, rel: &str) -> usize {
    // {tenant}/{workspace}/{namespace}/{sha256}/{encoded}
    tenant.len() + workspace.len() + namespace.len() + 64 + encode_relative_path(rel).len() + 4
}

/// The refusals that depend only on the name: sanitiser, destination length, extension.
pub fn check_rel(
    source_type: SourceType,
    tenant: &str,
    workspace: &str,
    namespace: &str,
    rel: &str,
) -> Result<(), Refusal> {
    if check_relative_path(rel).is_err() {
        return Err(Refusal::UnsafePath);
    }
    if destination_key_len(tenant, workspace, namespace, rel) > MAX_KEY_BYTES {
        return Err(Refusal::PathTooLong);
    }
    if !has_extension(rel, source_type.extensions()) {
        return Err(Refusal::UnsupportedType);
    }
    Ok(())
}

/// The fixture's `precheck_cases`: size and extension only. Order: empty, too large, type.
pub fn precheck(source_type: SourceType, rel: &str, size: u64) -> Result<(), Refusal> {
    if size == 0 {
        return Err(Refusal::Empty);
    }
    if size > MAX_OBJECT_BYTES {
        return Err(Refusal::TooLarge);
    }
    if !has_extension(rel, source_type.extensions()) {
        return Err(Refusal::UnsupportedType);
    }
    Ok(())
}

/// Build the destination key; a segment failure is `unsafe_path`.
pub fn destination_key(
    tenant: &str,
    workspace: &str,
    namespace: &str,
    sha256: &str,
    rel: &str,
) -> Result<(String, String), Refusal> {
    let encoded = encode_relative_path(rel);
    RawDocsStorage::build_key(tenant, workspace, namespace, sha256, &encoded)
        .map(|k| (k, encoded))
        .map_err(|_| Refusal::UnsafePath)
}

/// Whether `rel` is a markdown file.
pub fn is_markdown(rel: &str) -> bool {
    has_extension(rel, &[".md", ".markdown"])
}

/// `text/markdown` for markdown, otherwise no content-type.
pub fn content_type_for(rel: &str) -> Option<&'static str> {
    is_markdown(rel).then_some("text/markdown")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::import::fixtures::{case_path, contract};

    #[test]
    fn safe_path_cases() {
        let c = contract();
        for case in c["safe_path_cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let path = case_path(case);
            let got = normalize_path(&path).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            if case["normalized_equals_input"] == true {
                assert_eq!(got, path, "{name}");
            } else {
                assert_eq!(got, case["normalized"].as_str().unwrap(), "{name}");
            }
        }
    }

    #[test]
    fn unsafe_path_cases() {
        let c = contract();
        for case in c["unsafe_path_cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let err = normalize_path(&case_path(case)).expect_err(name);
            assert_eq!(err.status.as_u16(), 400, "{name}");
            assert_eq!(err.code, "BAD_REQUEST", "{name}");
            assert_eq!(err.reason, case["reason"].as_str(), "{name}");
        }
    }

    #[test]
    fn precheck_cases() {
        let c = contract();
        for case in c["precheck_cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let st = SourceType::parse(case["source_type"].as_str().unwrap()).unwrap();
            let got = precheck(
                st,
                case["rel"].as_str().unwrap(),
                case["size"].as_u64().unwrap(),
            );
            match case["expected"].as_str().unwrap() {
                "ok" => assert_eq!(got, Ok(()), "{name}"),
                other => assert_eq!(got.map_err(Refusal::as_str), Err(other), "{name}"),
            }
        }
    }

    #[test]
    fn skip_reasons_are_in_the_fixture_set() {
        let c = contract();
        let set: Vec<&str> = c["scan_skip_reasons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        for r in [
            Refusal::UnsupportedType,
            Refusal::TooLarge,
            Refusal::Empty,
            Refusal::UnsafePath,
            Refusal::PathTooLong,
        ] {
            assert!(set.contains(&r.as_str()), "{}", r.as_str());
        }
    }

    #[test]
    fn cjk_paths_triple_in_size_under_the_codec() {
        let rel = format!("{}.md", "名".repeat(300));
        assert_eq!(
            check_rel(SourceType::Okf, "t", "w", "n", &rel),
            Err(Refusal::PathTooLong)
        );
    }

    #[test]
    fn check_rel_orders_unsafe_before_type() {
        assert_eq!(
            check_rel(SourceType::Okf, "t", "w", "n", "a/../b.png"),
            Err(Refusal::UnsafePath)
        );
        assert_eq!(
            check_rel(SourceType::Okf, "t", "w", "n", "a/b.png"),
            Err(Refusal::UnsupportedType)
        );
        assert_eq!(check_rel(SourceType::Okf, "t", "w", "n", "a/b.md"), Ok(()));
    }

    #[test]
    fn content_type() {
        assert_eq!(content_type_for("a/B.MD"), Some("text/markdown"));
        assert_eq!(content_type_for("a.pdf"), None);
    }
}
