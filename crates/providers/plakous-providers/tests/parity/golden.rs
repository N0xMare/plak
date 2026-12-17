//! Golden files: normalization, comparison and blessing.
//!
//! A golden records only portable bytes. Three things are rewritten before
//! comparison, and nothing else:
//!
//! - a credential value the harness injected becomes `<credential:NAME>`,
//!   where `NAME` is the header (field) that carried it;
//! - a loopback authority (`127.0.0.1:PORT`) becomes `<loopback>`, and this
//!   crate's version becomes `<version>`, so a release bump keeps every
//!   golden;
//! - every UUID becomes `<uuid-N>`, numbered by first appearance in the case,
//!   so equal identifiers stay equal and distinct ones stay distinct.
//!
//! Stream events are compared as JSON with three further edits: content-free
//! `StreamActivity` events are dropped and every `*_ms` timing becomes
//! `"<ms>"`, since both measure wall time; and a terminal's
//! `family_artifact_candidate` is removed, because Redesign 2 replaces the
//! Responses family artifact with replay-envelope scope (decision 2) while
//! the canonical response itself must stay identical.
//!
//! `PLAK_UPDATE_GOLDENS=1 cargo test -p plakous-providers --all-features
//! --test parity` rewrites every golden from the current code. The isolated
//! test environment unsets that variable, so gated runs only compare.

use std::fmt::Write as _;
use std::path::PathBuf;

use super::TestResult;
pub use super::canon::{Canon, event};

/// Root of the checked-in goldens.
fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/parity/goldens")
}

fn blessing() -> bool {
    std::env::var_os("PLAK_UPDATE_GOLDENS").is_some_and(|value| value == "1")
}

/// Compares `actual` with the golden at `relative`, or rewrites it when
/// blessing.
pub fn check(relative: &str, actual: &str) -> TestResult {
    let path = root().join(relative);
    if blessing() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, actual)?;
        return Ok(());
    }
    let expected = std::fs::read_to_string(&path).map_err(|error| {
        format!(
            "missing parity golden {}: {error}; bless with PLAK_UPDATE_GOLDENS=1",
            path.display()
        )
    })?;
    if expected != actual {
        let line = expected
            .lines()
            .zip(actual.lines())
            .position(|(left, right)| left != right)
            .map_or_else(
                || expected.lines().count().min(actual.lines().count()) + 1,
                |index| index + 1,
            );
        return Err(format!(
            "parity golden {relative} differs at line {line}\n--- expected\n{}\n--- actual\n{}",
            expected.lines().nth(line - 1).unwrap_or("<end>"),
            actual.lines().nth(line - 1).unwrap_or("<end>"),
        )
        .into());
    }
    Ok(())
}

/// Renders captured HTTP/1.1 requests: the request line, every header in
/// sent order with injected credentials replaced by their field names, a
/// blank line, then the exact body bytes.
///
/// Fails if a credential value appears anywhere but its header.
pub fn requests(captured: &[Vec<u8>], secrets: &[&str]) -> TestResult<String> {
    let mut canon = Canon::default();
    let mut out = String::new();
    for (ordinal, request) in captured.iter().enumerate() {
        let end = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .ok_or("captured request has no head")?;
        let head = std::str::from_utf8(&request[..end])?;
        let body = &request[end + 4..];
        let body = std::str::from_utf8(body).map_err(|_| "request body is not UTF-8")?;
        for secret in secrets {
            if body.contains(secret) {
                return Err("a credential value reached a request body".into());
            }
        }
        let _ = writeln!(out, "=== request {}", ordinal + 1);
        for (index, line) in head.split("\r\n").enumerate() {
            if index == 0 {
                let _ = writeln!(out, "{}", canon.text(line));
                continue;
            }
            let (name, value) = line.split_once(':').ok_or("malformed header line")?;
            let value = value.trim_start();
            let value = if secrets.iter().any(|secret| value.contains(secret)) {
                format!("<credential:{}>", name.to_ascii_lowercase())
            } else {
                canon.text(value)
            };
            let _ = writeln!(out, "{name}: {value}");
        }
        out.push('\n');
        out.push_str(&canon.text(body));
        out.push('\n');
    }
    Ok(out)
}
