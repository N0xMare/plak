//! Operator commands for Home settings (`settings init | get | push`).

use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf, absolute};

use clap::Subcommand;
use plakd_native::config::HostConfig;
use plakd_native::ops;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::{Config, PROBE, Result};

const MAX_SETTINGS_BYTES: usize = 1_000_000;

#[derive(Subcommand)]
pub enum Action {
    /// Generate a minimal validated revision-1 settings JSON document.
    Init {
        #[command(flatten)]
        config: Config,
        /// Admitted browser/CLI principal (may be repeated).
        #[arg(long, value_name = "PRINCIPAL", required = true)]
        principal: Vec<String>,
        /// Add a template for a provider kind: KIND=NAME or KIND=NAME:MODEL (may be repeated).
        #[arg(long = "account", value_name = "KIND=NAME")]
        account: Vec<String>,
        /// Write the generated settings JSON atomically to PATH (mode 0600).
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
        /// Push the generated settings directly to the running host over admin.sock.
        #[arg(long)]
        push: bool,
        /// Expected settings revision for --push (defaults to "0" on a fresh Home).
        #[arg(long, value_name = "REV")]
        if_match: Option<String>,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Fetch the current Home settings over `admin.sock`, as `push` takes them.
    /// The `ETag` goes to stderr.
    Get {
        #[command(flatten)]
        config: Config,
        /// Emit a single JSON object containing etag, revision, and document.
        #[arg(long)]
        json: bool,
    },
    /// Validate and push a settings JSON file (or '-' for stdin) over admin.sock.
    Push {
        #[command(flatten)]
        config: Config,
        /// Path to settings JSON file, or '-' to read from stdin.
        file: PathBuf,
        /// Explicit expected revision for CAS (auto-reads current `ETag` when omitted).
        #[arg(long, value_name = "REV")]
        if_match: Option<String>,
        /// Keep the target host's current `principals` while replacing the rest of its settings.
        #[arg(long)]
        preserve_principals: bool,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(action: Action) -> Result<()> {
    match action {
        Action::Init {
            config,
            principal,
            account,
            out,
            push,
            if_match,
            json,
        } => {
            let settings = ops::build_minimal_settings(&principal, &account)?;
            let mut pretty = serde_json::to_string_pretty(&settings)?;
            pretty.push('\n');

            let out_path = out.map(absolute).transpose()?;
            let config_path = config.path()?;
            let loaded_config = if push || config_path.try_exists().unwrap_or(false) {
                Some(HostConfig::load(&config_path)?)
            } else {
                None
            };
            if let Some(path) = &out_path {
                if let Some(host_config) = &loaded_config {
                    super::reject_host_managed_path(host_config, &config_path, path)?;
                }
                ops::write_private_file(path, pretty.as_bytes())?;
            }

            if push {
                let host_config = loaded_config.ok_or("host.toml could not be loaded")?;
                let expected = match if_match.as_deref() {
                    Some(raw) => normalize_etag(raw)?,
                    None => "\"0\"".to_owned(),
                };
                let (etag, rev) = push_settings(&host_config, &pretty, &expected).await?;
                if json {
                    let mut payload = json!({
                        "etag": etag,
                        "revision": rev,
                        "pushed": true,
                    });
                    if let Some(path) = &out_path {
                        payload["path"] = json!(path);
                    }
                    println!("{payload}");
                } else {
                    if let Some(path) = &out_path {
                        println!("wrote settings to {}", path.display());
                    }
                    println!("pushed settings (etag: {etag})");
                }
            } else if let Some(path) = &out_path {
                if json {
                    println!(
                        "{}",
                        json!({
                            "path": path,
                            "revision": 1,
                        })
                    );
                } else {
                    println!("wrote settings to {}", path.display());
                }
            } else {
                print!("{pretty}");
            }
        }
        Action::Get { config, json } => {
            let host_config = config.load()?;
            let (etag, rev, doc) = fetch_settings(&host_config).await?;
            if json {
                println!(
                    "{}",
                    json!({
                        "etag": etag,
                        "revision": rev,
                        "document": doc,
                    })
                );
            } else {
                eprintln!("etag: {etag}");
                let mut text = serde_json::to_string_pretty(&doc)? + "\n";
                if text.len() > MAX_SETTINGS_BYTES {
                    // Indented, `push` would refuse it for its size.
                    text = doc.to_string();
                }
                print!("{text}");
            }
        }
        Action::Push {
            config,
            file,
            if_match,
            preserve_principals,
            json,
        } => {
            let raw = read_settings_input(&file)?;
            let host_config = config.load()?;
            let expected = if_match.as_deref().map(normalize_etag).transpose()?;
            let (current_etag, _, stored) = fetch_settings(&host_config).await?;
            // Someone else's newer settings come before any fault of these.
            let expected = expected.unwrap_or_else(|| current_etag.clone());
            if expected != current_etag {
                return Err(conflict(&expected).into());
            }
            let payload = if preserve_principals {
                preserve_principals_json(&raw, &stored)?
            } else {
                raw
            };
            let settings = ops::validate_hosted_settings_json(&payload)?;
            let stored = serde_json::from_value(stored).unwrap_or(None);
            let kept = ops::admit_templates(&settings, stored.as_ref())?;
            let (etag, rev) = push_settings(&host_config, &payload, &expected).await?;
            for fault in kept {
                eprintln!("plak-host: warning: no session can use {fault}");
            }
            if json {
                println!(
                    "{}",
                    json!({
                        "etag": etag,
                        "revision": rev,
                    })
                );
            } else {
                println!("pushed settings (etag: {etag})");
            }
        }
    }
    Ok(())
}

fn read_settings_input(file: &Path) -> Result<String> {
    let cap = u64::try_from(MAX_SETTINGS_BYTES + 1).unwrap_or(u64::MAX);
    let mut text = String::new();
    if file == Path::new("-") {
        io::stdin().take(cap).read_to_string(&mut text)?;
    } else {
        File::open(file)?.take(cap).read_to_string(&mut text)?;
    }
    if text.len() > MAX_SETTINGS_BYTES {
        return Err(format!("settings input exceeds {MAX_SETTINGS_BYTES} byte limit").into());
    }
    Ok(text)
}

/// Replaces only `principals` in `raw` with `stored`'s existing `principals` array,
/// preserving all other fields and exact JSON integer precision.
fn preserve_principals_json(raw: &str, stored: &Value) -> Result<String> {
    let incoming: Value = serde_json::from_str(raw)?;
    let Value::Object(mut incoming_obj) = incoming else {
        return Err("incoming settings must be a JSON object".into());
    };
    if incoming_obj.contains_key("document") {
        return Err(
            "incoming settings has an unexpected wrapper envelope (contains 'document'); expected a raw settings JSON object"
                .into(),
        );
    }
    if incoming_obj
        .get("principals")
        .is_some_and(|value| !value.is_array())
    {
        return Err("incoming settings 'principals' must be an array".into());
    }
    let Value::Object(target_obj) = stored else {
        return Err("cannot preserve principals: target host has no settings yet".into());
    };
    let Some(Value::Array(principals)) = target_obj.get("principals") else {
        return Err(
            "cannot preserve principals: target host settings have no principals list".into(),
        );
    };
    if !principals.iter().all(Value::is_string) {
        return Err("cannot preserve principals: target host principals must be strings".into());
    }
    incoming_obj.insert("principals".to_owned(), Value::Array(principals.clone()));
    let encoded = serde_json::to_string(&Value::Object(incoming_obj))?;
    if encoded.len() > MAX_SETTINGS_BYTES {
        return Err(format!(
            "settings with preserved principals exceeds {MAX_SETTINGS_BYTES} byte limit"
        )
        .into());
    }
    Ok(encoded)
}

fn normalize_etag(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    let rev = unquoted
        .parse::<u64>()
        .ok()
        .filter(|n| n.to_string() == unquoted)
        .ok_or_else(|| {
            format!("invalid --if-match revision '{raw}': expected canonical non-negative integer")
        })?;
    Ok(format!("\"{rev}\""))
}

fn parse_etag_revision(etag: &str) -> Result<u64> {
    let trimmed = etag.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    unquoted
        .parse::<u64>()
        .ok()
        .filter(|n| n.to_string() == unquoted)
        .ok_or_else(|| format!("unexpected ETag from host: {etag}").into())
}

async fn fetch_settings(config: &HostConfig) -> Result<(String, u64, Value)> {
    let response = timeout(
        PROBE,
        ops::unix_admin_request(&config.admin_socket, "GET", "/admin/settings", &[], None),
    )
    .await??;
    if response.status != 200 {
        let detail = response.body_text().unwrap_or("").trim();
        if detail.is_empty() {
            return Err(format!("/admin/settings: HTTP {}", response.status).into());
        }
        return Err(format!("/admin/settings: HTTP {}: {detail}", response.status).into());
    }
    let etag = response
        .header("etag")
        .ok_or("/admin/settings response missing ETag header")?
        .to_owned();
    let rev = parse_etag_revision(&etag)?;
    let doc: Value = serde_json::from_slice(&response.body)?;
    Ok((etag, rev, doc))
}

fn conflict(if_match: &str) -> String {
    format!(
        "settings push conflict (HTTP 412): expected revision {if_match} is stale; re-read with 'plak-host settings get'"
    )
}

async fn push_settings(config: &HostConfig, body: &str, if_match: &str) -> Result<(String, u64)> {
    let response = timeout(
        PROBE,
        ops::unix_admin_request(
            &config.admin_socket,
            "PUT",
            "/admin/settings",
            &[("if-match", if_match), ("content-type", "application/json")],
            Some(body.as_bytes()),
        ),
    )
    .await??;
    if response.status == 412 {
        return Err(conflict(if_match).into());
    }
    if response.status != 204 {
        let detail = response.body_text().unwrap_or("").trim();
        if detail.is_empty() {
            return Err(format!("/admin/settings: HTTP {}", response.status).into());
        }
        return Err(format!("/admin/settings: HTTP {}: {detail}", response.status).into());
    }
    let etag = response
        .header("etag")
        .ok_or("/admin/settings response missing ETag header")?
        .to_owned();
    let rev = parse_etag_revision(&etag)?;
    Ok((etag, rev))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use serde_json::{Value, json};

    use super::preserve_principals_json;

    #[test]
    fn preserve_principals_keeps_target_principals_and_exact_integers() {
        let incoming = r#"{
            "revision": 1,
            "principals": ["alice@source.test"],
            "profiles": {"main": {"root": "lead"}},
            "templates": {"lead": {"model": "gpt-5.4"}},
            "prompts": {"system": "updated prompt"},
            "large_u64": 18446744073709551615,
            "above_js_safe": 9007199254740993,
            "neg_i64": -9007199254740993
        }"#;
        let stored = json!({
            "revision": 1,
            "principals": ["bob@target.test", "carol@target.test"],
            "profiles": {"old": {}},
            "prompts": {"system": "old prompt"}
        });
        let merged = preserve_principals_json(incoming, &stored).unwrap();
        let parsed: Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(
            parsed["principals"],
            json!(["bob@target.test", "carol@target.test"])
        );
        assert_eq!(parsed["profiles"], json!({"main": {"root": "lead"}}));
        assert_eq!(parsed["templates"]["lead"]["model"], "gpt-5.4");
        assert_eq!(parsed["prompts"]["system"], "updated prompt");
        assert_eq!(parsed["large_u64"].as_u64(), Some(u64::MAX));
        assert_eq!(
            parsed["above_js_safe"].as_u64(),
            Some(9_007_199_254_740_993)
        );
        assert_eq!(parsed["neg_i64"].as_i64(), Some(-9_007_199_254_740_993));
    }

    #[test]
    fn preserve_principals_refuses_fresh_host_and_invalid_shapes() {
        let valid_target = json!({"principals": ["bob@target.test"]});
        let valid_incoming = r#"{"revision": 1, "principals": ["alice@source.test"]}"#;

        let err = preserve_principals_json(valid_incoming, &Value::Null)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no settings yet"), "{err}");

        let err = preserve_principals_json("[]", &valid_target)
            .unwrap_err()
            .to_string();
        assert!(err.contains("JSON object"), "{err}");

        let err = preserve_principals_json(
            r#"{"revision":"1","document":{"principals":["a"]}}"#,
            &valid_target,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("envelope"), "{err}");

        let err = preserve_principals_json(r#"{"principals": "not-an-array"}"#, &valid_target)
            .unwrap_err()
            .to_string();
        assert!(err.contains("array"), "{err}");

        let err = preserve_principals_json(valid_incoming, &json!({"principals": [1]}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("strings"), "{err}");
    }
}
