//! Daily append-only audit. Metadata only: no headers, bodies, queries, keys,
//! tokens, pastes or device codes.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use super::io_file::ensure_private_dir;

#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct AuditEvent {
    pub ts: String,
    pub instance: String,
    pub caller: String,
    pub verb: String,
    pub account: Option<String>,
    pub upstream_origin: Option<String>,
    pub upstream_path: Option<String>,
    pub method: Option<String>,
    pub operation: Option<String>,
    pub attempt: Option<u32>,
    /// The caller's untrusted label of who asked for a relay.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub upstream_status: Option<u16>,
    pub bytes_up: u64,
    pub bytes_down: u64,
    pub duration_ms: u64,
    pub certainty: Option<String>,
    pub gateway_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream_failure: Option<UpstreamFailure>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct UpstreamFailure {
    pub connection_use: Option<&'static str>,
    pub idle_age_ms: Option<u64>,
    pub http_version: Option<&'static str>,
    pub request_body_bytes_written: Option<u64>,
    pub error_class: &'static str,
    pub tls_alert: Option<u8>,
    pub http2_reason: Option<u32>,
}

pub(crate) struct Audit {
    dir: PathBuf,
    retention_days: u16,
    failures: std::sync::atomic::AtomicU64,
    /// Where the failure count is published: `<instance> <count>`.
    failures_file: Option<(PathBuf, String)>,
}

impl Audit {
    pub(crate) fn open(dir: PathBuf, retention_days: u16) -> std::io::Result<Self> {
        ensure_private_dir(&dir)?;
        let audit = Self {
            dir,
            retention_days,
            failures: std::sync::atomic::AtomicU64::new(0),
            failures_file: None,
        };
        audit.prune();
        Ok(audit)
    }

    /// Publishes this instance's failure count at `path`, starting at zero.
    pub(crate) fn publishing_failures(mut self, path: PathBuf, instance: &str) -> Self {
        self.failures_file = Some((path, instance.to_owned()));
        self.publish(0);
        self
    }

    pub(crate) fn record(&self, event: &AuditEvent) {
        // A failed audit line must not fail the call it records; it is
        // counted, logged and shown by `plakd gateway status`.
        if let Err(error) = self.append(event) {
            let count = self
                .failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            eprintln!("plakd gateway: audit append failed ({count} so far): {error}");
            self.publish(count);
        }
    }

    fn publish(&self, count: u64) {
        if let Some((path, instance)) = &self.failures_file {
            let _ = super::io_file::write_private(path, format!("{instance} {count}\n").as_bytes());
        }
    }

    fn append(&self, event: &AuditEvent) -> std::io::Result<()> {
        let path = self.dir.join(format!("{}.jsonl", utc_day()));
        let mut options = OpenOptions::new();
        options.create(true).append(true).mode(0o600);
        let mut file = options.open(path)?;
        // One write per line: concurrent appenders must never interleave a
        // record with another record's newline.
        let mut line = serde_json::to_vec(event)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        line.push(b'\n');
        file.write_all(&line)?;
        Ok(())
    }

    fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let today = utc_day();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(day) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".jsonl"))
                .and_then(|day| day.parse::<jiff::civil::Date>().ok())
            else {
                continue;
            };
            let age = day.until(today).map_or(0, |span| span.get_days());
            if age > i32::from(self.retention_days) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Today's UTC date, which names its audit file `YYYY-MM-DD.jsonl`.
fn utc_day() -> jiff::civil::Date {
    jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date()
}

/// UTC timestamp for one audit line. No secret, no local zone name.
pub(crate) fn stamp() -> String {
    jiff::Timestamp::now().to_string()
}

/// The published failure count of gateway `instance`, if it published one.
pub(crate) fn published_failures(path: &Path, instance: &str) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let (owner, count) = text.trim().split_once(' ')?;
    (owner == instance).then(|| count.parse().ok()).flatten()
}

/// Parses `audit --since`: an RFC 3339 timestamp.
pub(crate) fn parse_since(text: &str) -> Result<jiff::Timestamp, String> {
    text.parse::<jiff::Timestamp>().map_err(|_| {
        format!("--since must be an RFC 3339 timestamp, such as 2026-11-18T00:00:00Z; got {text}")
    })
}

/// Reads audit lines for `plakd gateway audit`. A line that is not JSON is
/// skipped; `since` compares instants, not text.
pub(crate) fn read_lines(
    dir: &Path,
    since: Option<jiff::Timestamp>,
    caller: Option<&str>,
) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    if dir.is_dir() {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if Path::new(&name)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
            {
                names.push(entry.path());
            }
        }
    }
    names.sort();
    let mut lines = Vec::new();
    for path in names {
        let text = std::fs::read_to_string(path)?;
        for line in text.lines() {
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if let Some(since) = since {
                let at = value
                    .get("ts")
                    .and_then(|item| item.as_str())
                    .and_then(|ts| ts.parse::<jiff::Timestamp>().ok());
                if at.is_none_or(|at| at < since) {
                    continue;
                }
            }
            if let Some(caller) = caller {
                let row = value
                    .get("caller")
                    .and_then(|item| item.as_str())
                    .unwrap_or("");
                if row != caller {
                    continue;
                }
            }
            lines.push(line.to_owned());
        }
    }
    Ok(lines)
}
