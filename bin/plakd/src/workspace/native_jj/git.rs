//! Exact refs and local-only Git witnesses for the native backend.

use std::path::Path;

use jj_lib::backend::{CommitId, TreeId};
use jj_lib::git_backend::GitBackend;
use jj_lib::object_id::ObjectId as _;
use jj_lib::store::Store;

use super::handles::{GitLayout, optional, read_small};
use super::{Result, phase, uncertain};

pub(super) fn backend(store: &Store) -> Result<&GitBackend> {
    store
        .backend()
        .downcast_ref()
        .ok_or("only Git-backed JJ repositories are supported".into())
}

pub(super) fn validate_policy(layout: &GitLayout) -> Result<()> {
    if !crate::workspace::occupancy_vcs::native_git_objects_are_local() {
        return Err("Git object or ref redirection is unsupported by native JJ".into());
    }
    for path in [
        layout.common.join("config"),
        layout.admin.join("config.worktree"),
    ] {
        if optional(path.symlink_metadata())?.is_none() {
            continue;
        }
        let config = gix::config::File::from_path_no_includes(path, gix::config::Source::Local)?;
        for section in ["include", "includeIf", "filter"] {
            if config.sections_by_name(section).is_some() {
                return Err("Git config includes and filters are unsupported by native JJ".into());
            }
        }
        for key in [
            "extensions.partialClone",
            "core.worktree",
            "core.attributesFile",
            "gitoxide.objects.replaceRefBase",
            "core.filesRefLockTimeout",
            "core.packedRefsTimeout",
        ] {
            if config.raw_value(key).is_ok() {
                return Err("unsupported Git repository policy for native JJ".into());
            }
        }
        if config
            .sections_by_name("remote")
            .is_some_and(|mut sections| {
                sections.any(|section| section.body().value_implicit("promisor").is_some())
            })
        {
            return Err("promisor repositories are unsupported by native JJ".into());
        }
    }
    let attributes = layout.common.join("info/attributes");
    if optional(attributes.symlink_metadata())?.is_some_and(|metadata| metadata.len() != 0) {
        return Err("Git info/attributes is unsupported by native JJ".into());
    }
    let packed_refs = layout.common.join("packed-refs");
    if optional(packed_refs.symlink_metadata())?.is_some() {
        let (_, bytes) = read_small(&packed_refs, 16 * 1024 * 1024)?;
        if bytes.split(|byte| *byte == b'\n').any(|line| {
            line.splitn(2, |byte| *byte == b' ')
                .nth(1)
                .is_some_and(|name| name.starts_with(b"refs/replace/"))
        }) {
            return Err("Git replacement references are unsupported by native JJ".into());
        }
    }
    for (count, entry) in std::fs::read_dir(layout.common.join("objects/pack"))?.enumerate() {
        let entry = entry?;
        if count >= 16_384
            || !entry.file_type()?.is_file()
            || Path::new(&entry.file_name())
                .extension()
                .is_some_and(|ext| ext == "promisor")
        {
            return Err("unsupported Git object pack layout for native JJ".into());
        }
    }
    Ok(())
}

pub(super) fn validate_effective_policy(git: &gix::Repository) -> Result<()> {
    let config = git.config_snapshot();
    if git.namespace().is_some()
        || config.plumbing().sections_by_name("filter").is_some()
        || [
            "extensions.partialClone",
            "gitoxide.objects.replaceRefBase",
            "core.filesRefLockTimeout",
            "core.packedRefsTimeout",
        ]
        .iter()
        .any(|key| config.string(*key).is_some())
    {
        return Err("unsupported effective Git policy for native JJ".into());
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Head {
    pub(super) commit: Option<CommitId>,
    branch: Option<String>,
    layout: GitLayout,
}

pub(super) fn head(backend: &GitBackend, root: &Path) -> Result<Option<Head>> {
    let path = root.join(".git");
    if optional(path.symlink_metadata())?.is_none() {
        return Ok(None);
    }
    let layout = GitLayout::read(&path)?;
    let git = backend.open_git_repo_at_workdir(root)?;
    if git.path().canonicalize()? != layout.admin
        || git.common_dir().canonicalize()? != layout.common
    {
        return Err("colocated Git metadata differs from the admitted worktree".into());
    }
    if backend.git_repo_path().canonicalize()? != layout.admin {
        validate_policy(&layout)?;
    }
    validate_effective_policy(&git)?;
    let mut head = git.head()?;
    let branch = head.referent_name().map(ToString::to_string);
    let commit = head
        .try_peel_to_id()?
        .map(|id| CommitId::from_bytes(id.as_bytes()));
    Ok(Some(Head {
        commit,
        branch,
        layout,
    }))
}

pub(super) fn read_pin(backend: &GitBackend, reference: &str) -> Result<Option<CommitId>> {
    let git = backend.git_repo();
    check_ref_path(git.common_dir(), reference)?;
    let Some(found) = git.try_find_reference(reference)? else {
        return Ok(None);
    };
    let id = found.try_id().ok_or("symbolic provenance ref refused")?;
    Ok(Some(CommitId::from_bytes(id.as_bytes())))
}

fn check_ref_path(common: &Path, reference: &str) -> Result<()> {
    if !reference.starts_with("refs/plak/") {
        return Err("not a private provenance ref".into());
    }
    let mut path = common.to_owned();
    let mut names = reference.split('/').peekable();
    while let Some(name) = names.next() {
        if matches!(name, "" | "." | "..") {
            return Err("invalid provenance ref component".into());
        }
        path.push(name);
        if let Some(metadata) = optional(path.symlink_metadata())?
            && if names.peek().is_some() {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            }
        {
            return Err("redirected provenance ref path refused".into());
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum PinMode {
    Replace,
    Create,
    #[cfg(test)]
    Same,
}

impl PinMode {
    pub(super) fn from_create_only(create_only: bool) -> Self {
        if create_only {
            Self::Create
        } else {
            Self::Replace
        }
    }
}

pub(super) fn update_pins(
    backend: &GitBackend,
    refs: &[(String, Option<&str>)],
    mode: PinMode,
) -> Result<()> {
    use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

    let git = backend.git_repo();
    let mut edits = Vec::with_capacity(refs.len());
    for (reference, commit) in refs {
        check_ref_path(git.common_dir(), reference)?;
        let existing = git.try_find_reference(reference.as_str())?;
        let existing = existing
            .as_ref()
            .map(|found| found.try_id().ok_or("symbolic provenance ref refused"))
            .transpose()?
            .map(|id| gix::refs::Target::Object(id.detach()));
        let change = if let Some(commit) = commit {
            let target = gix::ObjectId::from_hex(commit.as_bytes())?;
            if target.kind() != git.object_hash() || target.is_null() {
                return Err("invalid provenance object identity".into());
            }
            if existing.is_some() {
                match mode {
                    PinMode::Create => {
                        return Err("create-only provenance pin already exists".into());
                    }
                    #[cfg(test)]
                    PinMode::Same if existing != Some(gix::refs::Target::Object(target)) => {
                        return Err("provenance pin no longer matches".into());
                    }
                    _ => {}
                }
            }
            Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: "plak candidate pin".into(),
                },
                expected: existing.map_or_else(
                    // MustNotExist accepts an identical object in gix. A match
                    // against the impossible null target only accepts absence.
                    || {
                        PreviousValue::ExistingMustMatch(gix::refs::Target::Object(
                            git.object_hash().null(),
                        ))
                    },
                    PreviousValue::MustExistAndMatch,
                ),
                new: gix::refs::Target::Object(target),
            }
        } else if let Some(existing) = existing {
            Change::Delete {
                expected: PreviousValue::MustExistAndMatch(existing),
                log: RefLog::AndReference,
            }
        } else {
            continue;
        };
        edits.push(RefEdit {
            name: reference.as_str().try_into()?,
            deref: false,
            change,
        });
    }
    if edits.is_empty() {
        return Ok(());
    }
    let signature = gix::actor::SignatureRef {
        name: gix::bstr::BStr::new("plak"),
        email: gix::bstr::BStr::new("plak@local"),
        time: "0 +0000",
    };
    let prepared = git
        .refs
        .transaction()
        .prepare(
            edits,
            gix::lock::acquire::Fail::Immediately,
            gix::lock::acquire::Fail::Immediately,
        )
        .map_err(|error| phase("prepare exact provenance ref update", error.into()))?;
    prepared
        .commit(Some(signature))
        .map_err(|error| uncertain("publish exact provenance refs", error.into()))?;
    Ok(())
}

pub(super) struct PlainCommit {
    pub(super) tree: TreeId,
    pub(super) parents: Vec<CommitId>,
}

pub(super) fn check_commit(store: &Store, id: &CommitId) -> Result<()> {
    if id == store.root_commit_id() {
        return Ok(());
    }
    let git = backend(store)?.git_repo();
    let oid = gix::ObjectId::from_hex(id.hex().as_bytes())?;
    if git
        .try_find_header(oid)?
        .is_none_or(|header| header.kind() != gix::object::Kind::Commit)
    {
        return Err(super::recovery("JJ commit object is missing or unreadable"));
    }
    Ok(())
}

/// Unlike `GitBackend::read_commit`, a raw local lookup cannot import commit
/// metadata or create a keep ref. Refuse JJ's structured tree extensions.
pub(super) fn plain_commit(store: &Store, id: &CommitId) -> Result<PlainCommit> {
    if id == store.root_commit_id() {
        return Ok(PlainCommit {
            tree: store.empty_tree_id().clone(),
            parents: Vec::new(),
        });
    }
    let git = backend(store)?.git_repo();
    let oid = gix::ObjectId::from_hex(id.hex().as_bytes())?;
    let header = git
        .try_find_header(oid)?
        .ok_or("JJ commit object is missing")?;
    if header.kind() != gix::object::Kind::Commit || header.size() > 1024 * 1024 {
        return Err("unsupported Git commit object".into());
    }
    let commit = git.find_commit(oid)?;
    let decoded = commit.decode()?;
    if decoded.extra_headers().find("jj:trees").is_some()
        || decoded.extra_headers().find("jj:conflict-labels").is_some()
    {
        return Err("read-only JJ probe does not cover structured trees".into());
    }
    Ok(PlainCommit {
        tree: TreeId::from_bytes(decoded.tree().as_bytes()),
        parents: decoded
            .parents()
            .map(|parent| CommitId::from_bytes(parent.as_bytes()))
            .collect(),
    })
}

pub(super) struct LocalBlobs(gix::Repository);

impl LocalBlobs {
    pub(super) fn open(store: &Store) -> Result<Self> {
        Ok(Self(backend(store)?.git_repo()))
    }

    pub(super) fn require_presence(&self, id: &impl jj_lib::object_id::ObjectId) -> Result<()> {
        let oid = gix::ObjectId::try_from(id.as_bytes())?;
        if oid.is_empty_tree() || !self.0.has_object(oid) {
            return Err("JJ tree blob is missing".into());
        }
        Ok(())
    }
}

pub(super) fn bound_blob(
    store: &Store,
    id: &impl jj_lib::object_id::ObjectId,
    limit: u64,
) -> Result<u64> {
    let git = backend(store)?.git_repo();
    let oid = gix::ObjectId::from_hex(id.hex().as_bytes())?;
    let header = git.try_find_header(oid)?.ok_or("JJ tree blob is missing")?;
    if header.kind() != gix::object::Kind::Blob || header.size() > limit {
        return Err("read-only JJ probe blob budget exceeded".into());
    }
    Ok(header.size())
}
