//! Offline preparation for the product-generation cut. This command stages a
//! candidate for qualification; it does not make it startable under state/.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use plakous::sessions::{SessionBackend, SessionPersistenceShape};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::shipping_artifact as artifact;
use crate::{CliFailure, CliResult, ProcessOutcome};

pub(crate) mod activation;
mod artifacts;
mod evidence;
mod history;
mod identities;

pub(crate) const SOURCE_KEY: &str = "r28.e39.p39.t11";
const SOURCE_REVISION: &str = include_str!("../install-predecessor").trim_ascii();
const FILES: [&str; 3] = ["runtime.sqlite3", "product.sqlite3", "subagents.sqlite3"];
const COHORTS: [Legacy; 2] = [
    Legacy {
        file: FILES[1],
        identity: "product_schema",
        version: 41,
        fingerprint: "b59a938e5cda4be7e625516b35ea24836a552240ae58ec648a472f7c197badfd",
        ordered_shape: "f19068fa649af39024105e075c3960cffd33327892f6544089440c7ae39408c2",
    },
    Legacy {
        file: FILES[2],
        identity: "subagents_schema",
        version: 13,
        fingerprint: "f77974d618b3edfc3952e6a497fab6ab504a10c2214297c8bdb160e5101f952e",
        ordered_shape: "45d807333d6351a1778b8daefc1d5e6c70f9e7607cd9da3b73afe0ddf6280ba0",
    },
];

#[derive(Clone, Copy)]
struct Legacy {
    file: &'static str,
    identity: &'static str,
    version: i64,
    fingerprint: &'static str,
    ordered_shape: &'static str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Backup {
    version: u32,
    state_key: String,
    files: Vec<Image>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Image {
    name: String,
    bytes: u64,
    sha256: String,
}

#[derive(Serialize)]
struct Receipt<'a> {
    version: u32,
    source_key: &'static str,
    source_revision: &'static str,
    source_artifact: &'a str,
    source_manifest: &'a str,
    destination_key: String,
    destination_fingerprint: &'static str,
    runtime: &'a Image,
    product: Image,
    source_cut: BTreeMap<&'static str, CutImage>,
    artifact_inventory: artifacts::Inventory,
    identity_inventory: identities::Inventory,
    candidate_inventory: identities::Candidate,
    historical_child_bindings: history::Inventory,
    runtime_heads_rehearsed: u64,
    authorities: BTreeMap<String, Authority>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct CutImage {
    schema_sha256: String,
    tables: BTreeMap<String, Authority>,
}

#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Authority {
    rows: u64,
    sha256: String,
}

pub(crate) fn stage(
    paths: &crate::home::paths::PlakPaths,
    backup: &Path,
    source_artifact: &Path,
    expected_manifest: &str,
    into: &Path,
    out: &mut dyn io::Write,
) -> CliResult<ProcessOutcome> {
    activation::require_platform()?;
    paths.ensure_private_state_home().map_err(CliFailure::new)?;
    let _host =
        crate::host_lock::HostLock::take_home_only(paths, crate::build_identity::binary_id())?;
    let _writers = crate::writers::admission(paths, true)?;
    artifacts::validate_source_entries(&paths.state_root().join(SOURCE_KEY))?;
    crate::home::state::with_cut_source(paths, SOURCE_KEY, |sources| {
        let report = prepare(
            paths,
            backup,
            source_artifact,
            expected_manifest,
            into,
            sources,
        )?;
        out.write_all(&report).map_err(io_error)?;
        Ok(ProcessOutcome::Success)
    })
}

fn prepare(
    paths: &crate::home::paths::PlakPaths,
    backup: &Path,
    source_artifact: &Path,
    expected_manifest: &str,
    into: &Path,
    sources: &[(std::path::PathBuf, Connection)],
) -> CliResult<Vec<u8>> {
    let snapshot = source_artifact_id(source_artifact)?;
    prepare_qualified(paths, backup, &snapshot, expected_manifest, into, sources)
}

fn source_artifact_id(root: &Path) -> CliResult<String> {
    use crate::snapshot_install::maintainer;

    let release = root.join("manifest.json");
    let deployed = root.join(maintainer::MANIFEST);
    let exists = |path: &Path| match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_error(error)),
    };
    let (id, info, files) = match (exists(&release)?, exists(&deployed)?) {
        (true, false) => {
            let build = artifact::Manifest::parse(&artifact::read(&release, artifact::LIMIT)?)?;
            (build.snapshot_id, build.build_info, build.files)
        }
        (false, true) => {
            let build = maintainer::Manifest::parse(&artifact::read(&deployed, artifact::LIMIT)?)?;
            (build.snapshot_id, build.build_info, build.files)
        }
        _ => {
            return Err(refuse(
                "source artifact must have exactly one supported manifest",
            ));
        }
    };
    if info.revision != SOURCE_REVISION || info.state_key != SOURCE_KEY {
        return Err(refuse("wrong source artifact revision or state key"));
    }
    let plakd = &files["plakd"];
    if info.binary_id.as_deref() != Some(plakd.display_id.as_str()) {
        return Err(refuse("source artifact binary id differs"));
    }
    plakd.verify(&root.join("plakd"))?;
    Ok(id)
}

fn prepare_qualified(
    paths: &crate::home::paths::PlakPaths,
    backup: &Path,
    source_artifact: &str,
    expected_manifest: &str,
    into: &Path,
    sources: &[(std::path::PathBuf, Connection)],
) -> CliResult<Vec<u8>> {
    private_directory(backup)?;
    let manifest = artifact::read(&backup.join("manifest.json"), artifact::LIMIT)?;
    if artifact::hex_digest(&Sha256::digest(&manifest)) != expected_manifest {
        return Err(refuse(
            "stopped backup manifest does not match its approved digest",
        ));
    }
    let manifest: Backup =
        serde_json::from_slice(&manifest).map_err(|_| refuse("invalid stopped backup manifest"))?;
    if manifest.version != 1
        || manifest.state_key != SOURCE_KEY
        || manifest.files.len() != FILES.len()
        || !FILES
            .iter()
            .all(|name| manifest.files.iter().any(|image| image.name == *name))
        || manifest
            .files
            .iter()
            .any(|image| image.bytes == 0 || !artifact::hex(&image.sha256, 64))
    {
        return Err(refuse("wrong or incomplete stopped backup cohort"));
    }
    let members = fs::read_dir(backup)
        .map_err(io_error)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(io_error)?;
    if members.len() != FILES.len() + 1
        || members
            .iter()
            .any(|name| name != "manifest.json" && !FILES.iter().any(|file| name == *file))
    {
        return Err(refuse(
            "stopped backup contains unexpected entries or SQLite sidecars",
        ));
    }
    let name = into
        .file_name()
        .ok_or_else(|| refuse("missing staging destination name"))?;
    let parent = into
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    private_directory(parent)?;
    let parent = parent.canonicalize().map_err(io_error)?;
    if parent.starts_with(paths.state_root().canonicalize().map_err(io_error)?) {
        return Err(refuse("the candidate must be staged outside of state/"));
    }
    let directory = File::open(&parent).map_err(io_error)?;
    let original = paths.state_root().join(SOURCE_KEY);
    let artifact_inventory = artifacts::inventory(&original)?;
    let space = rustix::fs::fstatvfs(&directory)
        .map_err(io::Error::from)
        .map_err(io_error)?;
    let required = manifest
        .files
        .iter()
        .map(|file| file.bytes)
        .fold(0_u64, u64::saturating_add)
        .saturating_mul(4)
        .saturating_add(artifact_inventory.bytes());
    if space.f_bavail.saturating_mul(space.f_frsize) < required {
        return Err(refuse(
            "insufficient space for sealed inputs, validation copy and candidate",
        ));
    }
    let scratch = private_temp(&parent)?;
    let candidate = private_temp(&parent)?;
    let mut source_cut = BTreeMap::new();
    let mut runtime_image = None;
    for file in &manifest.files {
        if file.name == FILES[0] {
            runtime_image = Some(file);
        }
        let destination = scratch.path().join(&file.name);
        copy_image(&backup.join(&file.name), &destination, file)?;
        let name = *FILES
            .iter()
            .find(|name| **name == file.name)
            .ok_or_else(|| refuse("unrecognized backup image"))?;
        let original_path = original.join(name);
        let source = sources
            .iter()
            .find_map(|(path, connection)| (path == &original_path).then_some(connection))
            .ok_or_else(|| refuse(format!("missing locked source for {name}")))?;
        source_cut.insert(name, qualify_final_cut(source, &destination, name)?);
    }
    let runtime = candidate.path().join(FILES[0]);
    let runtime_image = runtime_image.ok_or_else(|| refuse("runtime image missing"))?;
    let sealed_runtime = scratch.path().join(FILES[0]);
    let source_probe = scratch.path().join("validation.sqlite3");
    qualify_runtime(&sealed_runtime, &source_probe, runtime_image)?;
    require_settled_source(&sealed_runtime, &scratch.path().join(FILES[2]))?;
    artifacts::verify_owners(&original, &sealed_runtime, &scratch.path().join(FILES[1]))?;
    if artifacts::copy(&original, candidate.path())? != artifact_inventory {
        return Err(refuse("stopped artifacts changed during transfer"));
    }
    let identity_inventory = identities::qualify(
        &sealed_runtime,
        &scratch.path().join(FILES[1]),
        &scratch.path().join(FILES[2]),
    )?;
    copy_image(&sealed_runtime, &runtime, runtime_image)?;
    let product = candidate.path().join(FILES[1]);
    let authorities = transform(scratch.path(), &product)?;
    let historical_child_bindings = history::seed(&sealed_runtime, &product)?;
    let candidate_inventory = identities::validate_candidate(paths, &product, scratch.path())?;
    let candidate_probe = scratch.path().join("candidate-validation.sqlite3");
    copy_image(&runtime, &candidate_probe, runtime_image)?;
    let runtime_heads_rehearsed = identities::compare_live_heads(
        &source_probe,
        &candidate_probe,
        identity_inventory.eligible_heads(),
    )?;
    let mut sealed_product = File::open(&product).map_err(io_error)?;
    sealed_product.sync_all().map_err(io_error)?;
    let (product_bytes, product_sha256) =
        artifact::hash_reader(&mut sealed_product, u64::MAX, &mut io::sink())?;
    let receipt = Receipt {
        version: 1,
        source_key: SOURCE_KEY,
        source_revision: SOURCE_REVISION,
        source_artifact,
        source_manifest: expected_manifest,
        destination_key: crate::home::state::state_key(),
        destination_fingerprint: crate::orchestration::store::schema::SCHEMA.base_fingerprint,
        runtime: runtime_image,
        product: Image {
            name: FILES[1].to_owned(),
            bytes: product_bytes,
            sha256: product_sha256,
        },
        source_cut,
        artifact_inventory,
        identity_inventory,
        candidate_inventory,
        historical_child_bindings,
        runtime_heads_rehearsed,
        authorities,
    };
    let bytes = artifact::canonical(&receipt)?;
    let mut receipt_file = create(&candidate.path().join("transfer.json"))?;
    receipt_file
        .write_all(&bytes)
        .and_then(|()| receipt_file.sync_all())
        .map_err(io_error)?;
    File::open(candidate.path())
        .and_then(|file| file.sync_all())
        .map_err(io_error)?;
    publish(&directory, &candidate, name)?;
    Ok(bytes)
}

fn qualify_final_cut(source: &Connection, sealed: &Path, name: &str) -> CliResult<CutImage> {
    let sealed = Connection::open_with_flags(
        sealed,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sql)?;
    let at_cut = source_cut(source)?;
    if source_cut(&sealed)? != at_cut {
        return Err(refuse(format!(
            "sealed {name} is not the final stopped source cut"
        )));
    }
    Ok(at_cut)
}

fn require_settled_source(runtime: &Path, tree: &Path) -> CliResult<()> {
    let read = |path| {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)
    };
    let runtime = read(runtime)?;
    let tree = read(tree)?;
    inspect(&tree, COHORTS[1])?;
    let checks = [
        (
            &runtime,
            "SELECT EXISTS(SELECT 1 FROM branches WHERE active_owner IS NOT NULL)",
            "source has an unreleased runtime branch lease",
        ),
        (
            &runtime,
            "SELECT EXISTS(SELECT 1 FROM runtime_move_lines)",
            "source has a retained runtime move fence",
        ),
        (
            &tree,
            "SELECT EXISTS(SELECT 1 FROM agent_nodes WHERE active_turn<>0 OR status='sealing')",
            "source has an unsettled agent turn or seal",
        ),
        (
            &tree,
            "SELECT EXISTS(SELECT 1 FROM agent_workspaces WHERE status IN('adopting','discarding'))",
            "source has an unsettled workspace effect",
        ),
        (
            &tree,
            "SELECT EXISTS(SELECT 1 FROM agent_operations WHERE tool_name='epoch_pending')",
            "source has an unsettled profile switch",
        ),
    ];
    for (database, query, refusal) in checks {
        if database
            .query_row(query, [], |row| row.get::<_, bool>(0))
            .map_err(sql)?
        {
            return Err(refuse(refusal));
        }
    }
    Ok(())
}

fn source_cut(source: &Connection) -> CliResult<CutImage> {
    let mut digest = Sha256::new();
    for sql_text in ["PRAGMA user_version", "PRAGMA application_id"] {
        let value: i64 = source
            .query_row(sql_text, [], |row| row.get(0))
            .map_err(sql)?;
        frame(&mut digest, &value.to_be_bytes());
    }
    let mut query = source
        .prepare("SELECT type,name,tbl_name,COALESCE(sql,'') FROM sqlite_schema ORDER BY type,name")
        .map_err(sql)?;
    let mut rows = query.query([]).map_err(sql)?;
    let mut tables = BTreeMap::new();
    while let Some(row) = rows.next().map_err(sql)? {
        for index in 0..4 {
            frame(
                &mut digest,
                row.get_ref(index)
                    .map_err(sql)?
                    .as_bytes()
                    .map_err(|_| refuse("invalid SQLite schema inventory"))?,
            );
        }
        if row.get::<_, String>(0).map_err(sql)? == "table" {
            let table: String = row.get(1).map_err(sql)?;
            let columns = table_columns(source, &table)?;
            let authority = transfer_table(source, None, &table, &columns, false)?;
            tables.insert(table, authority);
        }
    }
    Ok(CutImage {
        schema_sha256: artifact::hex_digest(&digest.finalize()),
        tables,
    })
}

fn qualify_runtime(runtime: &Path, validation: &Path, image: &Image) -> CliResult<()> {
    copy_image(runtime, validation, image)?;
    if !matches!(
        SessionBackend::classify_sqlite(validation)
            .map_err(|_| refuse("runtime image cannot be classified"))?,
        SessionPersistenceShape::Current
    ) {
        return Err(refuse(
            "runtime image requires a different schema or stopped bootstrap",
        ));
    }
    plakous::sessions::rehearsal::audit_runtime_sqlite(validation).map_err(|error| {
        refuse(format!(
            "sealed runtime authority audit refused ({:?})",
            error.kind()
        ))
    })?;
    drop(
        SessionBackend::sqlite(validation)
            .map_err(|_| refuse("runtime image failed exact SQLite re-admission"))?,
    );
    Ok(())
}

fn publish(
    directory: &File,
    candidate: &tempfile::TempDir,
    name: &std::ffi::OsStr,
) -> CliResult<()> {
    publish_with(directory, candidate, name, |_| {})
}

fn publish_with(
    directory: &File,
    candidate: &tempfile::TempDir,
    name: &std::ffi::OsStr,
    boundary: impl Fn(bool),
) -> CliResult<()> {
    let stage_name = candidate
        .path()
        .file_name()
        .ok_or_else(|| refuse("missing staging name"))?;
    boundary(false);
    rustix::fs::renameat_with(
        directory,
        stage_name,
        directory,
        name,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(io::Error::from)
    .map_err(io_error)?;
    boundary(true);
    directory.sync_all().map_err(io_error)
}

fn transform(source: &Path, product: &Path) -> CliResult<BTreeMap<String, Authority>> {
    transform_at_boundary(source, product, |_| Ok(()), |_| {})
}

fn transform_at_boundary(
    source: &Path,
    product: &Path,
    before_copy: impl FnOnce(&Connection) -> CliResult<()>,
    boundary: impl Fn(bool),
) -> CliResult<BTreeMap<String, Authority>> {
    use crate::orchestration::store::schema::SCHEMA;
    create(product)?;
    let mut destination = SCHEMA
        .open_writer(product, |_| Ok(()))
        .map_err(|error| refuse(error.to_string()))?;
    before_copy(&destination)?;
    let tx = destination.transaction().map_err(sql)?;
    let mut authorities = BTreeMap::new();
    for cohort in COHORTS {
        let source = Connection::open_with_flags(
            source.join(cohort.file),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)?;
        let shape = inspect(&source, cohort)?;
        if cohort.identity == "subagents_schema" {
            let unsettled: bool = source
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM agent_tree_custody WHERE released=0)",
                    [],
                    |row| row.get(0),
                )
                .map_err(sql)?;
            if unsettled {
                return Err(refuse("source tree custody is unreleased"));
            }
        }
        let expected_tables = shape
            .iter()
            .filter(|(name, ddl)| {
                name.as_str() != cohort.identity && ddl.starts_with("CREATE TABLE ")
            })
            .count();
        let previous_tables = authorities.len();
        // Destination DDL order puts referenced tables before dependents.
        for (table, _) in SCHEMA.objects {
            if *table == cohort.identity
                || !shape
                    .get(*table)
                    .is_some_and(|ddl| ddl.starts_with("CREATE TABLE "))
            {
                continue;
            }
            let columns = table_columns(&source, table)?;
            let before = transfer_table(&source, Some(&tx), table, &columns, false)?;
            if transfer_table(&tx, None, table, &columns, *table == "agent_nodes")? != before {
                return Err(refuse(format!("authority digest mismatch for {table}")));
            }
            authorities.insert((*table).to_owned(), before);
        }
        if authorities.len() - previous_tables != expected_tables {
            return Err(refuse(format!(
                "authority inventory is incomplete for {}",
                cohort.file
            )));
        }
    }
    check_integrity(&tx)?;
    boundary(false);
    tx.commit().map_err(sql)?;
    boundary(true);
    SCHEMA
        .require_current(&destination)
        .map_err(|error| refuse(error.to_string()))?;
    destination
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .map_err(sql)?;
    destination.close().map_err(|(_, error)| sql(error))?;
    Ok(authorities)
}

fn inspect(source: &Connection, cohort: Legacy) -> CliResult<BTreeMap<String, String>> {
    let version: i64 = source
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(sql)?;
    if version != cohort.version {
        return Err(refuse(format!("wrong revision for {}", cohort.file)));
    }
    let mut statement = source.prepare("SELECT name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' AND sql IS NOT NULL ORDER BY name").map_err(sql)?;
    let shape = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(sql)?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()
        .map_err(sql)?;
    let mut digest = Sha256::new();
    for (name, ddl) in &shape {
        frame(&mut digest, name.as_bytes());
        frame(&mut digest, ddl.as_bytes());
    }
    if artifact::hex_digest(&digest.finalize()) != cohort.ordered_shape {
        return Err(refuse(format!("wrong DDL fingerprint for {}", cohort.file)));
    }
    let fingerprint: String = source
        .query_row(
            &format!(
                "SELECT fingerprint FROM {} WHERE singleton=1",
                cohort.identity
            ),
            [],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if fingerprint != cohort.fingerprint {
        return Err(refuse(format!(
            "wrong recorded fingerprint for {}",
            cohort.file
        )));
    }
    check_integrity(source)?;
    Ok(shape)
}

fn check_integrity(database: &Connection) -> CliResult<()> {
    let integrity: String = database
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(sql)?;
    let foreign_key_failure = database
        .prepare("PRAGMA foreign_key_check")
        .map_err(sql)?
        .exists([])
        .map_err(sql)?;
    if integrity != "ok" || foreign_key_failure {
        return Err(refuse(
            "authority database failed SQLite integrity or foreign-key checks",
        ));
    }
    Ok(())
}

fn table_columns(source: &Connection, table: &str) -> CliResult<Vec<(String, i64)>> {
    let mut info = source
        .prepare("SELECT name, pk FROM pragma_table_info(?1) ORDER BY cid")
        .map_err(sql)?;
    info.query_map([table], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })
    .map_err(sql)?
    .collect::<rusqlite::Result<_>>()
    .map_err(sql)
}

fn transfer_table(
    source: &Connection,
    destination: Option<&rusqlite::Transaction<'_>>,
    table: &str,
    columns: &[(String, i64)],
    reconstructed: bool,
) -> CliResult<Authority> {
    use rusqlite::types::ValueRef;

    let nodes = table == "agent_nodes";
    let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    let names = columns
        .iter()
        .map(|(name, _)| quoted(name))
        .collect::<Vec<_>>()
        .join(",");
    let mut primary = columns.iter().filter(|(_, pk)| *pk > 0).collect::<Vec<_>>();
    primary.sort_unstable_by_key(|(_, pk)| *pk);
    // The column suffix canonically breaks ties for nullable key columns.
    let keys = primary
        .iter()
        .map(|(name, _)| quoted(name))
        .collect::<Vec<_>>()
        .join(",");
    let table = quoted(table);
    let order = if keys.is_empty() {
        names.clone()
    } else {
        format!("{keys},{names}")
    };
    let from = if reconstructed {
        "(SELECT n.*,h.line_id,COALESCE(h.root_locator,c.locator) AS session_locator
          FROM agent_nodes n LEFT JOIN node_session_heads h USING(tree_id,agent_id)
          LEFT JOIN child_conversations c ON c.id=h.child_id)"
    } else {
        &table
    };
    let mut query = source
        .prepare(&format!("SELECT {names} FROM {from} ORDER BY {order}"))
        .map_err(sql)?;
    let mut rows = query.query([]).map_err(sql)?;
    let main_columns: Vec<_> = columns
        .iter()
        .enumerate()
        .filter(|(_, (name, _))| !nodes || !matches!(name.as_str(), "line_id" | "session_locator"))
        .map(|(index, (name, _))| (index, quoted(name)))
        .collect();
    let mut insert = destination
        .map(|dest| {
            let names = main_columns
                .iter()
                .map(|(_, name)| name.as_str())
                .collect::<Vec<_>>()
                .join(",");
            let placeholders = vec!["?"; main_columns.len()].join(",");
            dest.prepare(&format!(
                "INSERT INTO {table}({names}) VALUES({placeholders})"
            ))
        })
        .transpose()
        .map_err(sql)?;
    let mut digest = Sha256::new();
    frame(&mut digest, table.as_bytes());
    frame(&mut digest, names.as_bytes());
    let mut count = 0;
    while let Some(row) = rows.next().map_err(sql)? {
        let values = (0..columns.len())
            .map(|index| row.get_ref(index))
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql)?;
        for value in &values {
            match value {
                ValueRef::Null => digest.update([0]),
                ValueRef::Integer(n) => {
                    digest.update([1]);
                    frame(&mut digest, &n.to_be_bytes());
                }
                ValueRef::Real(n) => {
                    digest.update([2]);
                    frame(&mut digest, &n.to_bits().to_be_bytes());
                }
                ValueRef::Text(bytes) => {
                    digest.update([3]);
                    frame(&mut digest, bytes);
                }
                ValueRef::Blob(bytes) => {
                    digest.update([4]);
                    frame(&mut digest, bytes);
                }
            }
        }
        if let Some(insert) = &mut insert {
            insert
                .execute(rusqlite::params_from_iter(main_columns.iter().map(
                    |(index, _)| rusqlite::types::ToSqlOutput::Borrowed(values[*index]),
                )))
                .map_err(sql)?;
        }
        if let Some(tx) = destination.filter(|_| nodes) {
            let node_value = |column: &str| -> CliResult<Option<String>> {
                let index = columns
                    .iter()
                    .position(|(name, _)| name == column)
                    .ok_or_else(|| refuse("source node binding column is missing"))?;
                row.get(index).map_err(sql)
            };
            crate::orchestration::store::conversations::write_node_head(
                tx,
                &node_value("tree_id")?.ok_or_else(|| refuse("source tree identity is missing"))?,
                &node_value("agent_id")?
                    .ok_or_else(|| refuse("source node identity is missing"))?,
                node_value("parent_agent_id")?.is_some(),
                node_value("session_locator")?.as_deref(),
                node_value("line_id")?.as_deref(),
            )
            .map_err(refuse)?;
        }
        count += 1;
    }
    Ok(Authority {
        rows: count,
        sha256: artifact::hex_digest(&digest.finalize()),
    })
}

fn frame(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
}

fn copy_image(source: &Path, target: &Path, image: &Image) -> CliResult<()> {
    let mut source = artifact::open(source)?;
    let metadata = source.metadata().map_err(io_error)?;
    if metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || metadata.len() != image.bytes
    {
        return Err(refuse(
            "sealed input is not a private owned image of the expected size",
        ));
    }
    let mut target = create(target)?;
    let (bytes, hash) = artifact::hash_reader(
        (&mut source).take(image.bytes.saturating_add(1)),
        image.bytes,
        &mut target,
    )?;
    if bytes != image.bytes || hash != image.sha256 {
        return Err(refuse(
            "sealed input is incomplete or its digest does not match",
        ));
    }
    target.sync_all().map_err(io_error)
}

fn private_directory(path: &Path) -> CliResult<()> {
    let metadata = fs::symlink_metadata(path).map_err(io_error)?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(refuse("expected a private owned directory"));
    }
    Ok(())
}

fn create(path: &Path) -> CliResult<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(io_error)
}

fn private_temp(parent: &Path) -> CliResult<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(".plak-cut-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
        .map_err(io_error)
}

fn refuse(detail: impl std::fmt::Display) -> CliFailure {
    CliFailure::new(format!("offline_cut_refused: {detail}"))
}

fn io_error(error: io::Error) -> CliFailure {
    refuse(error)
}

fn sql(error: rusqlite::Error) -> CliFailure {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
        refuse("insufficient storage for the authority database")
    } else {
        refuse("authority database operation failed")
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "offline cut fixtures"
)]
mod tests;
