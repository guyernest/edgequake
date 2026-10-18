//! Same-account S3 import into an instance's raw-docs prefix (phase 55.1.1).
//!
//! Three routes (after `/api/v1`), registered in both router scopes beside
//! `/documents/presign`:
//!
//! | Route | Purpose |
//! |---|---|
//! | `GET /documents/import/locations` | locations the caller may read, plus the UI limits |
//! | `POST /documents/import/scan` | page through a location, with skip reasons |
//! | `POST /documents/import/copy` | copy a batch server-side, idempotently; also a dry run |
//!
//! Authority for every shape, code and limit is `graphrag-source-import-contract.json`
//! (and `relative-path-codec.json` for the key encoding); the tests read both.
//!
//! Layout: [`tenant`] resolves the caller, [`config`] the readable locations, [`path`] the
//! caller path and per-object rules, [`scan`] and [`copy`] the two operations over the
//! [`edgequake_storage_aws::import_source::ImportSource`] and [`sink::ImportSink`] seams,
//! and [`api`] the thin axum handlers.

pub mod api;
pub mod config;
pub mod copy;
pub mod error;
pub mod limits;
pub mod path;
pub mod scan;
pub mod sink;
pub mod tenant;
pub mod types;

#[cfg(test)]
mod api_tests;
#[cfg(test)]
mod copy_tests;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod testing;

pub use api::{import_copy, import_locations, import_scan};
