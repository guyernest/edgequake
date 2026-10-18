//! Import locations: environment parsing, location ids and per-tenant visibility.
//!
//! Locations are computed per request from the caller's resolved tenant, so another
//! tenant's managed location, the import bucket root, the raw-docs and snapshots buckets
//! and any unknown id are all simply "not in the list" (`location_not_allowed`).

use serde::Serialize;
use sha2::{Digest, Sha256};

/// Hard ceiling on extra locations (mirrors the CDK parser's `MAX_IMPORT_LOCATIONS`).
const MAX_EXTRA_LOCATIONS: usize = 10;

/// Bucket-name prefixes that can never be an extra location (D-18): they hold every
/// tenant's data under shared buckets.
const REFUSED_BUCKET_PREFIXES: [&str; 3] = [
    "pmcp-graphrag-raw-docs-",
    "pmcp-snapshots-",
    "pmcp-graphrag-import-",
];

/// Whether a location is the caller's managed prefix or an operator-configured one.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LocationKind {
    Managed,
    Configured,
}

/// One readable location, as returned by `GET /documents/import/locations`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ImportLocation {
    pub id: String,
    pub kind: LocationKind,
    pub uri: String,
    pub bucket: String,
    pub prefix: String,
}

/// First 16 lowercase hex characters of SHA-256 over the UTF-8 bytes of the location uri.
pub fn location_id(uri: &str) -> String {
    let digest = Sha256::digest(uri.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

impl ImportLocation {
    fn new(kind: LocationKind, bucket: &str, prefix: &str) -> Self {
        let uri = format!("s3://{bucket}/{prefix}");
        Self {
            id: location_id(&uri),
            kind,
            uri,
            bucket: bucket.to_string(),
            prefix: prefix.to_string(),
        }
    }
}

/// A parsed `GRAPHRAG_IMPORT_EXTRA_LOCATIONS` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtraLocation {
    bucket: String,
    prefix: String,
}

/// Parsed import configuration.
#[derive(Debug, Clone)]
pub struct ImportConfig {
    import_bucket: String,
    extras: Vec<ExtraLocation>,
}

impl ImportConfig {
    /// Read the environment. `None` when `GRAPHRAG_IMPORT_BUCKET` is unset or blank.
    /// Invalid extra entries are logged and treated as absent.
    pub fn from_env() -> Option<Self> {
        let bucket = std::env::var("GRAPHRAG_IMPORT_BUCKET").ok()?;
        let extras = std::env::var("GRAPHRAG_IMPORT_EXTRA_LOCATIONS").ok();
        let raw_docs = std::env::var("RAW_DOCS_BUCKET").unwrap_or_default();
        Self::parse(&bucket, extras.as_deref(), &raw_docs)
    }

    /// Build from explicit values (see [`Self::from_env`]).
    pub fn parse(import_bucket: &str, extras: Option<&str>, raw_docs_bucket: &str) -> Option<Self> {
        let import_bucket = import_bucket.trim();
        if import_bucket.is_empty() {
            return None;
        }
        let mut parsed: Vec<ExtraLocation> = Vec::new();
        for token in extras
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            match parse_extra(token, import_bucket, raw_docs_bucket) {
                Ok(entry) => {
                    if !parsed.contains(&entry) {
                        parsed.push(entry);
                    }
                }
                Err(why) => {
                    tracing::error!(
                        entry = token,
                        "ignoring GRAPHRAG_IMPORT_EXTRA_LOCATIONS entry: {why}"
                    );
                }
            }
        }
        if parsed.len() > MAX_EXTRA_LOCATIONS {
            tracing::error!(
                count = parsed.len(),
                "GRAPHRAG_IMPORT_EXTRA_LOCATIONS exceeds {MAX_EXTRA_LOCATIONS} entries; ignoring all extras"
            );
            parsed.clear();
        }
        Some(Self {
            import_bucket: import_bucket.to_string(),
            extras: parsed,
        })
    }

    /// The locations `tenant` may read: its own managed prefix first, then the extras.
    pub fn locations_for(&self, tenant: &str) -> Vec<ImportLocation> {
        let mut out = vec![ImportLocation::new(
            LocationKind::Managed,
            &self.import_bucket,
            &format!("{tenant}/"),
        )];
        out.extend(
            self.extras
                .iter()
                .map(|e| ImportLocation::new(LocationKind::Configured, &e.bucket, &e.prefix)),
        );
        out
    }

    /// The location with `id` among those `tenant` may read.
    pub fn resolve(&self, tenant: &str, id: &str) -> Option<ImportLocation> {
        self.locations_for(tenant).into_iter().find(|l| l.id == id)
    }
}

/// Validate one extra entry with the CDK parser's rules.
fn parse_extra(
    entry: &str,
    import_bucket: &str,
    raw_docs_bucket: &str,
) -> Result<ExtraLocation, String> {
    if entry.contains('*') || entry.contains('?') {
        return Err("wildcards are not allowed".into());
    }
    let rest = entry
        .strip_prefix("s3://")
        .ok_or("must look like 's3://bucket/' or 's3://bucket/prefix/'")?;
    let (bucket, prefix) = match rest.split_once('/') {
        Some((b, p)) => (b, p),
        None => (rest, ""),
    };
    if !valid_bucket(bucket) {
        return Err("invalid bucket name (lowercase, 3-63 characters)".into());
    }
    let mut prefix = prefix.to_string();
    if !prefix.is_empty() {
        if !prefix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'))
        {
            return Err("prefix has characters outside [A-Za-z0-9._/-]".into());
        }
        let body = prefix.strip_suffix('/').unwrap_or(&prefix);
        if body
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
        {
            return Err("the prefix must not contain empty, '.' or '..' segments".into());
        }
        prefix = format!("{body}/");
    }
    if REFUSED_BUCKET_PREFIXES
        .iter()
        .any(|p| bucket.starts_with(p))
        || bucket == import_bucket
        || (!raw_docs_bucket.is_empty() && bucket == raw_docs_bucket)
    {
        return Err(
            "the raw-docs, snapshots and import buckets can never be extra locations".into(),
        );
    }
    Ok(ExtraLocation {
        bucket: bucket.to_string(),
        prefix,
    })
}

/// 3..63 characters of `[a-z0-9.-]`, alphanumeric at both ends.
fn valid_bucket(b: &str) -> bool {
    let bytes = b.as_bytes();
    (3..=63).contains(&bytes.len())
        && bytes
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'-'))
        && bytes[0].is_ascii_alphanumeric()
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::import::fixtures::contract;
    use crate::handlers::import::path::normalize_path;

    const IMPORT_BUCKET: &str = "pmcp-graphrag-import-123456789012-us-east-1";
    const RAW_BUCKET: &str = "pmcp-graphrag-raw-docs-123456789012-us-east-1";

    fn config() -> ImportConfig {
        ImportConfig::parse(
            IMPORT_BUCKET,
            Some("s3://partner-staging-example/okf/"),
            RAW_BUCKET,
        )
        .unwrap()
    }

    #[test]
    fn location_id_cases() {
        let c = contract();
        let cases = c["location_id_cases"].as_array().unwrap();
        assert_eq!(cases.len(), 2);
        for case in cases {
            assert_eq!(
                location_id(case["uri"].as_str().unwrap()),
                case["id"].as_str().unwrap()
            );
        }
    }

    #[test]
    fn locations_response_matches_the_fixture_example() {
        let c = contract();
        let caller = c["managed_scope_cases"]["tenants"]["caller"]
            .as_str()
            .unwrap();
        let got = serde_json::to_value(config().locations_for(caller)).unwrap();
        assert_eq!(got, c["examples"]["locations"]["response"]["locations"]);
    }

    #[test]
    fn managed_scope_cases() {
        let c = contract();
        let scope = &c["managed_scope_cases"];
        assert_eq!(scope["import_bucket"], IMPORT_BUCKET);
        let caller = scope["tenants"]["caller"].as_str().unwrap();
        let cfg = config();
        for case in scope["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let id = case["location_id"].as_str().unwrap();
            if let Some(uri) = case["location_uri"].as_str() {
                assert_eq!(location_id(uri), id, "{name}: id recomputed from uri");
            }
            let expected = &case["expected"];
            let path = crate::handlers::import::fixtures::case_path(&serde_json::json!({
                "path": case.get("path").cloned().unwrap_or(serde_json::Value::Null),
                "generated": case.get("generated").cloned().unwrap_or(serde_json::Value::Null),
            }));
            let resolved = cfg.resolve(caller, id);
            match expected["reason"].as_str() {
                Some("location_not_allowed") => assert!(resolved.is_none(), "{name}"),
                Some(reason) => {
                    let loc = resolved.unwrap_or_else(|| panic!("{name}: location resolves"));
                    let err = normalize_path(&path).expect_err(name);
                    assert_eq!(err.reason, Some(reason), "{name}");
                    let _ = loc;
                }
                None => {
                    let loc = resolved.unwrap_or_else(|| panic!("{name}: location resolves"));
                    let prefix = format!("{}{}", loc.prefix, normalize_path(&path).unwrap());
                    assert_eq!(
                        prefix,
                        expected["resolved_source_prefix"].as_str().unwrap(),
                        "{name}"
                    );
                    assert!(prefix.starts_with(&format!("{caller}/")), "{name}");
                }
            }
        }
    }

    #[test]
    fn other_tenants_prefix_is_never_visible() {
        let c = contract();
        let other = c["managed_scope_cases"]["tenants"]["other"]
            .as_str()
            .unwrap();
        let caller = c["managed_scope_cases"]["tenants"]["caller"]
            .as_str()
            .unwrap();
        let cfg = config();
        for loc in cfg.locations_for(caller) {
            assert!(!loc.uri.contains(other));
        }
    }

    #[test]
    fn unconfigured_without_import_bucket() {
        assert!(ImportConfig::parse("", None, RAW_BUCKET).is_none());
        assert!(ImportConfig::parse("   ", None, RAW_BUCKET).is_none());
    }

    #[test]
    fn extras_refuse_shared_buckets_and_bad_shapes() {
        let bad = [
            format!("s3://{RAW_BUCKET}/"),
            "s3://pmcp-snapshots-123456789012-us-east-1/".to_string(),
            format!("s3://{IMPORT_BUCKET}/x/"),
            "s3://my-raw-docs/".to_string(), // equals RAW_DOCS_BUCKET below
            "s3://bucket-ok/a/../b/".to_string(),
            "s3://bucket-ok/a//b/".to_string(),
            "s3://bucket-ok/a*/".to_string(),
            "http://bucket-ok/".to_string(),
            "s3://UPPER/".to_string(),
            "s3://ab/".to_string(),
        ];
        for entry in &bad {
            let cfg = ImportConfig::parse(IMPORT_BUCKET, Some(entry), "my-raw-docs").unwrap();
            assert!(cfg.extras.is_empty(), "{entry} must be ignored");
        }
    }

    #[test]
    fn extras_are_canonicalised_and_deduplicated() {
        let cfg = ImportConfig::parse(
            IMPORT_BUCKET,
            Some(" s3://partner-x/okf , s3://partner-x/okf/ ,, s3://partner-y "),
            RAW_BUCKET,
        )
        .unwrap();
        let uris: Vec<_> = cfg
            .locations_for("t")
            .into_iter()
            .skip(1)
            .map(|l| l.uri)
            .collect();
        assert_eq!(uris, ["s3://partner-x/okf/", "s3://partner-y/"]);
    }
}
