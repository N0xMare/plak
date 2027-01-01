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
    let config = home.config()?;
    let statuses = super::edge_statuses(&home)?;
    let mut edges = Vec::with_capacity(statuses.len());
    let mut edge_keys = Vec::with_capacity(statuses.len());
    for status in &statuses {
        let key_path = match &status.name {
            None => config.edge.as_ref().map(super::UplinkConfig::key_file),
            Some(name) => config.edges.get(name).map(super::UplinkConfig::key_file),
        };
        let edge_key = if statuses.len() == 1 && key_file.is_none() {
            key_path
                .map(keys::public)
                .transpose()
                .map_err(|e| Failure::new(format!("runner edge key: {e}")))?
        } else {
            key_path.and_then(|path| keys::public(path).ok())
        };
        edge_keys.push(edge_key.clone());
        edges.push(json!({
            "name": status.name,
            "relay_host": status.relay_host,
            "relay": status.relay_url,
            "home_id": status.home_id,
            "consented": status.consented,
            "running": status.running,
            "status": status.state_label(),
            "runner_key": edge_key,
        }));
    }
    let key = match key_file {
        Some(path) => {
            Some(keys::public(&path).map_err(|e| Failure::new(format!("runner edge key: {e}")))?)
        }
        None => match edge_keys.as_slice() {
            [] => None,
            [first, rest @ ..] => first
                .as_ref()
                .filter(|first| rest.iter().all(|other| other.as_ref() == Some(*first)))
                .cloned(),
        },
    };
    Ok(json!({
        "fingerprint": fingerprint,
        "runner_id": home.existing_runner_id()?,
        "protocol": machine.version.protocol,
        "runner_key": key,
        "edges": edges,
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
    /// Edge table name for `[edges.<name>]`, or `None` for singular `[edge]`.
    pub edge_name: Option<String>,
    /// Machine alias printed in `pair_command`; defaults to `edge_name` when
    /// valid as a machine name, else `"runner"`.
    pub runner_name: Option<String>,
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
        let edge = if let Some(edge_name) = self.edge_name.as_deref() {
            if doc.contains_key("edge") {
                return Err(Failure::new(format!(
                    "runner.toml already uses singular [edge]; remove or migrate [edge] before configuring [edges.{edge_name}]"
                )));
            }
            let edges = doc
                .entry("edges")
                .or_insert_with(|| {
                    let mut table = toml_edit::Table::new();
                    table.set_implicit(true);
                    toml_edit::Item::Table(table)
                })
                .as_table_like_mut()
                .ok_or_else(|| Failure::new("invalid [edges] table"))?;
            if edges.contains_key(edge_name) && !self.force {
                return Err(Failure::new(format!(
                    "runner.toml already contains [edges.{edge_name}]; use --force to update it"
                )));
            }
            if !edges.contains_key(edge_name) {
                edges.insert(edge_name, toml_edit::Item::Table(toml_edit::Table::new()));
            }
            edges
                .get_mut(edge_name)
                .and_then(toml_edit::Item::as_table_like_mut)
                .ok_or_else(|| Failure::new(format!("invalid [edges.{edge_name}] table")))?
        } else {
            if doc
                .get("edges")
                .is_some_and(|item| item.as_table_like().is_none_or(|table| !table.is_empty()))
            {
                return Err(Failure::new(
                    "runner.toml already uses [edges]; pass --name <edge> to configure a named edge",
                ));
            }
            if doc.contains_key("edge") && !self.force {
                return Err(Failure::new(
                    "runner.toml already contains [edge]; use --force to update it",
                ));
            }
            doc.entry("edge")
                .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
                .as_table_like_mut()
                .ok_or_else(|| Failure::new("invalid [edge] table"))?
        };
        for (field, value) in [
            ("url", url),
            ("key_file", text(key)?),
            ("token_file", text(token)?),
        ] {
            edge.insert(field, toml_edit::value(value));
        }
        // Reset pinned keys on this target edge before update_consent writes
        // the exact host_id -> host_key pin so stale pins do not linger.
        edge.remove("host_keys");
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

fn canonical_or_absolute(path: &Path) -> Result<PathBuf> {
    let abs = absolute(path)?;
    if let Ok(canon) = abs.canonicalize() {
        return Ok(canon);
    }
    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name())
        && let Ok(canon_parent) = parent.canonicalize()
    {
        return Ok(canon_parent.join(name));
    }
    Ok(abs)
}

pub(crate) fn same_file_identity(a: &Path, b: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt as _;
    if a == b || canonical_or_absolute(a)? == canonical_or_absolute(b)? {
        return Ok(true);
    }
    let stat_a = keys::existing_file(a)
        .map_err(|_| Failure::new("invalid key, token or runner.toml path"))?;
    let Some(stat_a) = stat_a else {
        return Ok(false);
    };
    if let Ok(Some(stat_b)) = keys::existing_file(b)
        && (stat_a.st_dev, stat_a.st_ino) == (stat_b.st_dev, stat_b.st_ino)
    {
        return Ok(true);
    }
    if let (Ok(meta_a), Ok(meta_b)) = (std::fs::metadata(a), std::fs::metadata(b))
        && (meta_a.dev(), meta_a.ino()) == (meta_b.dev(), meta_b.ino())
    {
        return Ok(true);
    }
    Ok(false)
}

#[derive(Default)]
struct OtherEdgeFiles {
    keys: Vec<PathBuf>,
    tokens: Vec<PathBuf>,
}

fn other_edge_files(doc: &toml_edit::DocumentMut, target_edge: Option<&str>) -> OtherEdgeFiles {
    let mut files = OtherEdgeFiles::default();
    let mut record = |table: &dyn toml_edit::TableLike| {
        if let Some(path) = table.get("key_file").and_then(toml_edit::Item::as_str) {
            files.keys.push(PathBuf::from(path));
        }
        if let Some(path) = table.get("token_file").and_then(toml_edit::Item::as_str) {
            files.tokens.push(PathBuf::from(path));
        }
    };
    if target_edge.is_some()
        && let Some(edge) = doc.get("edge").and_then(toml_edit::Item::as_table_like)
    {
        record(edge);
    }
    if let Some(edges) = doc.get("edges").and_then(toml_edit::Item::as_table_like) {
        for (name, item) in edges.iter() {
            if target_edge == Some(name) {
                continue;
            }
            if let Some(table) = item.as_table_like() {
                record(table);
            }
        }
    }
    if let Some(telemetry) = doc
        .get("telemetry")
        .and_then(toml_edit::Item::as_table_like)
        && let Some(path) = telemetry.get("key_file").and_then(toml_edit::Item::as_str)
    {
        files.keys.push(PathBuf::from(path));
    }
    files
}

fn check_other_edge_file_isolation(
    key: &Path,
    token: &Path,
    replace_key: bool,
    others: &OtherEdgeFiles,
) -> Result<()> {
    for other_token in &others.tokens {
        let other_token = absolute(other_token)?;
        if same_file_identity(key, &other_token)? {
            return Err(Failure::new(
                "key file must be distinct from other edges' token files",
            ));
        }
    }
    for other_key in &others.keys {
        let other_key = absolute(other_key)?;
        if same_file_identity(token, &other_key)? {
            return Err(Failure::new(
                "token file must be distinct from other edges' key files",
            ));
        }
        if replace_key && same_file_identity(key, &other_key)? {
            return Err(Failure::new(
                "refusing --replace-key: key file is shared with another configured edge",
            ));
        }
    }
    Ok(())
}

pub(super) fn init_edge_for(
    machine: &Machine,
    args: &InitEdge,
    fingerprint: &str,
) -> Result<Value> {
    if let Some(edge_name) = args.edge_name.as_deref() {
        crate::home::validate_edge_name(edge_name)?;
    }
    let pair_name = match args.runner_name.as_deref() {
        Some(name) => {
            if !valid_name(name) {
                return Err(Failure::new(
                    "invalid machine name: expected [a-z][a-z0-9-]{0,31}",
                ));
            }
            name
        }
        None => args
            .edge_name
            .as_deref()
            .filter(|name| valid_name(name))
            .unwrap_or("runner"),
    };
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
    let token = absolute(&args.token_file)?;
    keys::read(&token)
        .and_then(|bytes| relay::auth_headers(&bytes))
        .map_err(|_| {
            Failure::new(
                "invalid token file: use a private regular file (0600) in an owned 0700 directory",
            )
        })?;
    let home = machine.runner_home();
    let default_key = match args.edge_name.as_deref() {
        Some(edge_name) => machine.home.join("edge").join(format!("{edge_name}.key")),
        None => machine.home.join("edge/runner.key"),
    };
    let key = absolute(args.key_file.as_deref().unwrap_or(&default_key))?;
    let config = home.config_path();
    distinct_files([&key, &token, &config])?;
    let other_files = std::cell::RefCell::new(OtherEdgeFiles::default());
    let (_, public) = home.update_consent(
        &args.home_id,
        Some(&args.host_key),
        args.edge_name.as_deref(),
        |doc| {
            let others = other_edge_files(doc, args.edge_name.as_deref());
            check_other_edge_file_isolation(&key, &token, args.replace_key, &others)?;
            *other_files.borrow_mut() = others;
            args.edit(doc, &url, &key, &token)
        },
        |locked| {
            distinct_files([&key, &token, &config])?;
            check_other_edge_file_isolation(&key, &token, args.replace_key, &other_files.borrow())?;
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
            if let Ok(cfg) = home.config()
                && let Some(telemetry) = cfg.telemetry
                && let Ok(tel_pub) = keys::public(&telemetry.key_file)
                && tel_pub == public
            {
                return Err(Failure::new(
                    "runner edge key must differ from [telemetry] key",
                ));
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
    let pair = format!("plak-host runner pair {pair_name} --relay {quoted} --runner-key {public}");
    Ok(if let Some(edge_name) = args.edge_name.as_deref() {
        json!({"edge":edge_name,"relay":url,"fingerprint":fingerprint,"runner_key":public,"pair_command":pair})
    } else {
        json!({"relay":url,"fingerprint":fingerprint,"runner_key":public,"pair_command":pair})
    })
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
