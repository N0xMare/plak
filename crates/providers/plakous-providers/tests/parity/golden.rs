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

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use super::TestResult;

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

/// Numbers UUIDs by first appearance across one case.
#[derive(Default)]
pub struct Canon {
    uuids: BTreeMap<String, usize>,
}

impl Canon {
    /// Rewrites every UUID and loopback authority in `text`.
    pub fn text(&mut self, text: &str) -> String {
        let text = loopback(text).replace(env!("CARGO_PKG_VERSION"), "<version>");
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut index = 0;
        while index < bytes.len() {
            if let Some(uuid) = uuid_at(bytes, index) {
                let next = self.uuids.len() + 1;
                let number = *self.uuids.entry(uuid.to_ascii_lowercase()).or_insert(next);
                let _ = write!(out, "<uuid-{number}>");
                index += 36;
            } else {
                let character = text[index..].chars().next().unwrap_or('\u{fffd}');
                out.push(character);
                index += character.len_utf8();
            }
        }
        out
    }
}

fn uuid_at(bytes: &[u8], start: usize) -> Option<&str> {
    let candidate = bytes.get(start..start + 36)?;
    if start > 0 && bytes[start - 1].is_ascii_hexdigit() {
        return None;
    }
    if bytes.get(start + 36).is_some_and(u8::is_ascii_hexdigit) {
        return None;
    }
    let shaped = candidate.iter().enumerate().all(|(offset, byte)| {
        if matches!(offset, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    });
    shaped
        .then(|| std::str::from_utf8(candidate).ok())
        .flatten()
}

fn loopback(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("127.0.0.1:") {
        out.push_str(&rest[..at]);
        let after = &rest[at + "127.0.0.1:".len()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            out.push_str("127.0.0.1:");
        } else {
            out.push_str("<loopback>");
        }
        rest = &after[digits..];
    }
    out.push_str(rest);
    out
}

/// One stream event or terminal as normalized JSON, or `None` for an event
/// the oracle does not compare.
pub fn event<T: serde::Serialize>(canon: &mut Canon, value: &T) -> Option<String> {
    let mut value = match serde_json::to_value(value) {
        Ok(value) => value,
        Err(error) => return Some(format!("<unserializable: {error}>")),
    };
    if value.get("StreamActivity").is_some() {
        return None;
    }
    normalize(&mut value);
    Some(canon.text(&value.to_string()))
}

fn normalize(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => {
            object.remove("family_artifact_candidate");
            for (key, field) in object.iter_mut() {
                if key.ends_with("_ms") && field.is_number() {
                    *field = serde_json::Value::String("<ms>".to_owned());
                } else {
                    normalize(field);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(normalize),
        _ => {}
    }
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
