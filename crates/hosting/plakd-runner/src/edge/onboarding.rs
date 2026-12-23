//! Read-only machine evidence and one locked runner.toml consent update.
use super::{Relay, keys, relay};
use crate::{Failure, Result, machine::Machine};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn fingerprint() -> Result<String> {
    crate::machine_id()
        .map(|id| super::fingerprint(&id))
        .map_err(|_| Failure::new("runner machine identity is unavailable"))
}

/// Public evidence only. Reading it never mints a runner ID or key.
pub fn identity(machine: &Machine, key_file: Option<PathBuf>) -> Result<Value> {
    identity_for(machine, key_file, &fingerprint()?)
}

pub(super) fn identity_for(
    machine: &Machine,
    key_file: Option<PathBuf>,
    fingerprint: &str,
) -> Result<Value> {
    let home = machine.runner_home();
    let path = match key_file {
        Some(path) => Some(path),
        None => home.config()?.edge.map(|edge| edge.key_file),
    };
    let key = path
        .as_deref()
        .map(keys::public)
        .transpose()
        .map_err(|e| Failure::new(format!("runner edge key: {e}")))?;
    Ok(json!({
        "fingerprint": fingerprint,
        "runner_id": home.existing_runner_id()?,
        "protocol": machine.version.protocol,
        "runner_key": key,
    }))
}

/// Inputs to edge enrollment. Credentials are file references only.
pub struct InitEdge {
    pub home_id: String,
    pub host_key: String,
    pub url: String,
    pub token_file: PathBuf,
    pub key_file: Option<PathBuf>,
    pub roots: Vec<PathBuf>,
    pub name: String,
    pub force: bool,
    pub replace_key: bool,
}

fn absolute(path: &Path) -> Result<PathBuf> {
    std::path::absolute(path).map_err(|_| Failure::new("invalid file path"))
}
fn text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| Failure::new("runner paths must be UTF-8"))
}

impl InitEdge {
    fn edit(
        &self,
        doc: &mut toml_edit::DocumentMut,
        url: &str,
        key: &Path,
        token: &Path,
    ) -> Result<bool> {
        if doc.contains_key("edge") && !self.force {
            return Err(Failure::new(
                "runner.toml already contains [edge]; use --force to update it",
            ));
        }
        let edge = doc
            .entry("edge")
            .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
            .as_table_like_mut()
            .ok_or_else(|| Failure::new("invalid [edge] table"))?;
        for (field, value) in [
            ("url", url),
            ("key_file", text(key)?),
            ("token_file", text(token)?),
        ] {
            edge.insert(field, toml_edit::value(value));
        }
        for root in &self.roots {
            let root = absolute(root)?;
            let root = text(&root)?;
            let roots = doc
                .entry("roots")
                .or_insert_with(|| toml_edit::value(toml_edit::Array::new()))
                .as_array_mut()
                .ok_or_else(|| Failure::new("invalid roots array"))?;
            if !roots.iter().any(|r| r.as_str() == Some(root)) {
                roots.push(root);
            }
        }
        Ok(true)
    }
}

/// Initialize the uplink and pin its peer in the same atomic config write.
pub fn init_edge(machine: &Machine, args: &InitEdge) -> Result<Value> {
    init_edge_for(machine, args, &fingerprint()?)
}

fn valid_name(name: &str) -> bool {
    name.len() <= 32
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn distinct_files(paths: [&Path; 3]) -> Result<()> {
    let mut files = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        let existing = keys::existing_file(path)
            .map_err(|_| Failure::new("invalid key, token or runner.toml path"))?;
        if paths[..index].contains(path)
            || existing.is_some_and(|s| files.contains(&(s.st_dev, s.st_ino)))
        {
            return Err(Failure::new(
                "key, token and runner.toml must be distinct files",
            ));
        }
        if let Some(s) = existing {
            files.push((s.st_dev, s.st_ino));
        }
    }
    Ok(())
}

pub(super) fn init_edge_for(
    machine: &Machine,
    args: &InitEdge,
    fingerprint: &str,
) -> Result<Value> {
    let url = args.url.replace("{fingerprint}", fingerprint);
    let relay = Relay::parse(&url).map_err(|_| Failure::new("invalid edge relay URL"))?;
    if relay.home != args.home_id || relay.machine != fingerprint {
        return Err(Failure::new(
            "relay URL must identify this machine and the specified home",
        ));
    }
    if machine
        .home
        .join("host-id")
        .try_exists()
        .map_err(|_| Failure::new("cannot inspect local host ID"))?
        && crate::home::existing_host_id(&machine.home)? == relay.home
    {
        return Err(Failure::new(
            "runner edge consent must name a different home",
        ));
    }
    let name = &args.name;
    if !valid_name(name) {
        return Err(Failure::new(
            "invalid machine name: expected [a-z][a-z0-9-]{0,31}",
        ));
    }
    let token = absolute(&args.token_file)?;
    keys::read(&token)
        .and_then(|bytes| relay::auth_headers(&bytes))
        .map_err(|_| {
            Failure::new(
                "invalid token file: use a private regular file (0600) in an owned 0700 directory",
            )
        })?;
    let home = machine.runner_home();
    let default_key = machine.home.join("edge/runner.key");
    let key = absolute(args.key_file.as_deref().unwrap_or(&default_key))?;
    let config = home.config_path();
    distinct_files([&key, &token, &config])?;
    let (_, public) = home.update_consent(
        &args.home_id,
        Some(&args.host_key),
        |doc| args.edit(doc, &url, &key, &token),
        |locked| {
            distinct_files([&key, &token, &config])?;
            let public = match keys::generate_with_lock(&key, args.replace_key, Some(locked)) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && !args.replace_key => {
                    keys::public(&key)
                }
                result => result,
            }
            .map_err(|e| Failure::new(format!("runner edge key: {e}")))?;
            if public == args.host_key {
                return Err(Failure::new("host and runner must use distinct keys"));
            }
            Ok(public)
        },
    )?;
    let quoted = if url
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-._:/".contains(&b))
    {
        url.clone()
    } else {
        format!("'{}'", url.replace('\'', "'\\''"))
    };
    let pair = format!("plak-host runner pair {name} --relay {quoted} --runner-key {public}");
    Ok(json!({"relay":url,"fingerprint":fingerprint,"runner_key":public,"pair_command":pair}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_names_match_host_ingress() {
        for name in [
            "",
            "Worker",
            "workEr",
            "work_er",
            "work.er",
            "1worker",
            "-worker",
            &"a".repeat(33),
        ] {
            assert!(!valid_name(name), "{name}");
        }
        for name in ["a", "worker-1", &"z".repeat(32)] {
            assert!(valid_name(name));
        }
    }

    #[test]
    fn existing_aliases_are_not_distinct() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let key = dir.join("key");
        let alias = dir.join("alias");
        std::fs::write(&key, b"fixture").unwrap();
        std::fs::hard_link(&key, &alias).unwrap();
        assert!(distinct_files([&key, &alias, &dir.join("config")]).is_err());
    }
}
