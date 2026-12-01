use std::collections::{HashMap, VecDeque};
use std::fs::{self, Metadata};
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use jj_lib::backend::TreeId;
use jj_lib::default_backend_factories::default_backend_factories;
use jj_lib::git_backend::GitBackend;
use jj_lib::local_working_copy::LocalWorkingCopy;
use jj_lib::merged_tree::MergedTree;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;
use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo::{ReadonlyRepo, RepoLoader};
use jj_lib::workspace::Workspace;

use super::status::{DiskProof, TreeListing};
use super::{Result, phase, recovery, settings};

const WARM_REPOSITORIES: usize = 32;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct Identity(u64, u64);

impl Identity {
    fn of(metadata: &Metadata) -> Self {
        Self(metadata.dev(), metadata.ino())
    }

    fn dir(path: &Path) -> Result<Self> {
        let metadata = path.symlink_metadata()?;
        if !metadata.is_dir() {
            return Err("JJ metadata is not a physical directory".into());
        }
        Ok(Self::of(&metadata))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Stamp(Identity, u64, i64, i64, i64, i64, u32);

impl Stamp {
    pub(super) fn predates_probe(&self, started: u128) -> bool {
        let nanos = |sec, subsec| i128::from(sec) * 1_000_000_000 + i128::from(subsec);
        let latest = nanos(self.2, self.3).max(nanos(self.4, self.5));
        // A same-tick edit can preserve every field, including ctime.
        u128::try_from(latest).is_ok_and(|latest| {
            started
                .checked_sub(latest)
                .is_some_and(|age| age >= 1_000_000_000)
        })
    }

    pub(super) fn of(metadata: &Metadata) -> Self {
        Self(
            Identity::of(metadata),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
            metadata.mode(),
        )
    }
}

pub(super) fn read_small(path: &Path, limit: usize) -> Result<(Stamp, Vec<u8>)> {
    let before = path.symlink_metadata()?;
    if !before.is_file() || before.len() > limit as u64 {
        return Err("unsupported JJ metadata file".into());
    }
    let file = fs::File::open(path)?;
    let stamp = Stamp::of(&before);
    if Stamp::of(&file.metadata()?) != stamp {
        return Err("JJ metadata moved while opening".into());
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit || Stamp::of(&path.symlink_metadata()?) != stamp {
        return Err("JJ metadata moved while reading".into());
    }
    Ok((stamp, bytes))
}

pub(super) fn optional<T>(value: io::Result<T>) -> io::Result<Option<T>> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Layout {
    root: PathBuf,
    root_id: Identity,
    jj_id: Identity,
    wc_id: Identity,
    wc_type: Stamp,
    pointer: Option<(Stamp, Vec<u8>)>,
    repo_path: PathBuf,
    repo_id: Identity,
}

impl Layout {
    fn read(path: &Path) -> Result<Self> {
        let root = path.canonicalize()?;
        let jj = root.join(".jj");
        let wc = jj.join("working_copy");
        let repo = jj.join("repo");
        let root_id = Identity::dir(&root)?;
        let jj_id = Identity::dir(&jj)?;
        let wc_id = Identity::dir(&wc)?;
        let (wc_type, kind) = read_small(&wc.join("type"), 256)?;
        if kind != LocalWorkingCopy::NAME.as_bytes() {
            return Err("only the local JJ working-copy backend is supported".into());
        }
        let minted = crate::workspace::git_redirect_fence::is_minted_jj_copy(path)
            || crate::workspace::git_redirect_fence::is_minted_jj_copy(&root);
        let (repo_path, pointer) = if repo.symlink_metadata()?.is_file() {
            let pointer = read_small(&repo, 4096)?;
            let link = jj_lib::file_util::path_from_bytes(&pointer.1)?;
            (jj.join(link).canonicalize()?, Some(pointer))
        } else if minted {
            return Err(
                "the copy is not a workspace of the launch repo: standalone JJ repo".into(),
            );
        } else {
            (repo, None)
        };
        let repo_id = Identity::dir(&repo_path)?;
        Ok(Self {
            root,
            root_id,
            jj_id,
            wc_id,
            wc_type,
            pointer,
            repo_path,
            repo_id,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct GitLayout {
    pub(super) admin: PathBuf,
    pub(super) common: PathBuf,
    link: Option<(Stamp, Vec<u8>)>,
    common_link: Option<(Stamp, Vec<u8>)>,
    directories: Vec<Identity>,
    policy: Vec<Option<Stamp>>,
    pack: Stamp,
    packed_refs: Option<Stamp>,
}

impl GitLayout {
    pub(super) fn read(path: &Path) -> Result<Self> {
        let metadata = path.symlink_metadata()?;
        let (admin, link) = if metadata.is_file() {
            let link = read_small(path, 4096)?;
            let text = std::str::from_utf8(&link.1)?.trim_end();
            let target = text
                .strip_prefix("gitdir: ")
                .ok_or("invalid Git worktree pointer")?;
            (
                path.parent()
                    .ok_or("invalid Git metadata root")?
                    .join(target),
                Some(link),
            )
        } else {
            (path.to_owned(), None)
        };
        let admin_id = Identity::dir(&admin)?;
        let admin = admin.canonicalize()?;
        let (common, common_link) =
            if optional(admin.join("commondir").symlink_metadata())?.is_some() {
                let link = read_small(&admin.join("commondir"), 4096)?;
                (
                    admin.join(std::str::from_utf8(&link.1)?.trim_end()),
                    Some(link),
                )
            } else {
                (admin.clone(), None)
            };
        let common_id = Identity::dir(&common)?;
        let common = common.canonicalize()?;
        let mut directories = vec![admin_id, common_id];
        let objects = common.join("objects");
        directories.push(Identity::dir(&objects)?);
        for path in [
            objects.join("info"),
            objects.join("pack"),
            common.join("refs"),
        ] {
            directories.push(Identity::dir(&path)?);
        }
        for path in [
            objects.join("info/alternates"),
            objects.join("info/http-alternates"),
            common.join("shallow"),
            admin.join("shallow"),
            common.join("refs/replace"),
        ] {
            if optional(path.symlink_metadata())?.is_some() {
                return Err("unsupported Git object indirection or shallow history".into());
            }
        }
        let pack = Stamp::of(&objects.join("pack").symlink_metadata()?);
        let mut policy = Vec::new();
        for file in [
            common.join("config"),
            admin.join("config.worktree"),
            common.join("info/attributes"),
        ] {
            let metadata = optional(file.symlink_metadata())?;
            if let Some(metadata) = metadata.as_ref()
                && (!metadata.is_file() || metadata.len() > 128 * 1024)
            {
                return Err("unsupported Git policy file".into());
            }
            policy.push(metadata.as_ref().map(Stamp::of));
        }
        for file in [admin.join("HEAD"), common.join("packed-refs")] {
            if optional(file.symlink_metadata())?.is_some_and(|metadata| !metadata.is_file()) {
                return Err("redirected Git references are unsupported".into());
            }
        }
        let packed_refs = optional(common.join("packed-refs").symlink_metadata())?
            .as_ref()
            .map(Stamp::of);
        Ok(Self {
            admin,
            common,
            link,
            common_link,
            directories,
            policy,
            pack,
            packed_refs,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
struct RepoLayout {
    directories: Vec<Option<Identity>>,
    types: Vec<Option<Stamp>>,
    target: (Stamp, Vec<u8>),
    git_target: PathBuf,
    git: GitLayout,
}

impl RepoLayout {
    fn read(repo: &Path, read_only: bool) -> Result<Self> {
        let mut directories = Vec::new();
        let mut types = Vec::new();
        for (dir, kind) in [
            ("store", "git"),
            ("op_store", "simple_op_store"),
            ("op_heads", "simple_op_heads_store"),
            ("index", "default"),
            ("submodule_store", "default"),
            ("workspace_store", "simple_workspace_store"),
        ] {
            let path = repo.join(dir);
            if dir == "workspace_store"
                && !read_only
                && optional(path.join("type").symlink_metadata())?.is_none()
            {
                // Older checkouts can have an index without the store-type
                // file, or no store. Let the library migrate on writes only.
                let identity = optional(path.symlink_metadata())?
                    .map(|_| Identity::dir(&path))
                    .transpose()?;
                if optional(path.join("index").symlink_metadata())?.is_some_and(|metadata| {
                    !metadata.is_file() || metadata.len() > 64 * 1024 * 1024
                }) {
                    return Err("unsupported JJ workspace registration index".into());
                }
                directories.push(identity);
                types.push(None);
                continue;
            }
            directories.push(Some(Identity::dir(&path)?));
            let (stamp, value) = read_small(&path.join("type"), 256)?;
            if value != kind.as_bytes() {
                return Err("unsupported JJ repository store type".into());
            }
            types.push(Some(stamp));
        }
        if types.last().is_some_and(Option::is_some) {
            let workspace_index = repo.join("workspace_store/index").symlink_metadata()?;
            if !workspace_index.is_file() || workspace_index.len() > 64 * 1024 * 1024 {
                return Err("unsupported JJ workspace registration index".into());
            }
        }
        let target = read_small(&repo.join("store/git_target"), 4096)?;
        let git_target = repo
            .join("store")
            .join(jj_lib::file_util::path_from_bytes(&target.1)?);
        let git = GitLayout::read(&git_target)?;
        Ok(Self {
            directories,
            types,
            target,
            git_target,
            git,
        })
    }
}

#[derive(PartialEq, Eq)]
struct CheckedTreeState {
    root: PathBuf,
    name: WorkspaceNameBuf,
    checkout: Stamp,
    tree: Stamp,
}

impl CheckedTreeState {
    fn read(root: &Path, name: &WorkspaceName) -> Result<Self> {
        let state = root.join(".jj/working_copy");
        let stamp = |file| {
            let metadata = state.join(file).symlink_metadata()?;
            if !metadata.is_file() {
                return Err(recovery("JJ working-copy state is not a regular file"));
            }
            Ok(Stamp::of(&metadata))
        };
        Ok(Self {
            root: root.to_owned(),
            name: name.to_owned(),
            checkout: stamp("checkout")?,
            tree: stamp("tree_state")?,
        })
    }
}

const WARM_WORKSPACES: usize = 8;

#[derive(Default)]
struct WorkspaceProofs {
    tree_state: Option<CheckedTreeState>,
    disk: Option<Arc<DiskProof>>,
    listing: Option<Arc<TreeListing>>,
}

struct Cached {
    layout: RepoLayout,
    loader: RepoLoader,
    view: Mutex<Option<Arc<ReadonlyRepo>>>,
    safe_tree: Mutex<Option<MergedTree>>,
    workspaces: Mutex<VecDeque<(PathBuf, WorkspaceProofs)>>,
}

#[derive(Default)]
struct RepoSlot {
    gate: Arc<tokio::sync::Mutex<()>>,
    queue: Arc<tokio::sync::Mutex<()>>,
    cached: Mutex<Option<Arc<Cached>>>,
}

#[derive(Default)]
struct Registry {
    slots: HashMap<Identity, Weak<RepoSlot>>,
    warm: VecDeque<(Identity, Arc<RepoSlot>)>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn repo_slot(id: Identity) -> Arc<RepoSlot> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    let mut registry = lock(REGISTRY.get_or_init(Mutex::default));
    registry.slots.retain(|_, slot| slot.strong_count() != 0);
    let slot = registry
        .slots
        .get(&id)
        .and_then(Weak::upgrade)
        .unwrap_or_else(|| {
            let slot = Arc::new(RepoSlot::default());
            registry.slots.insert(id, Arc::downgrade(&slot));
            slot
        });
    registry.warm.retain(|(key, _)| *key != id);
    registry.warm.push_front((id, Arc::clone(&slot)));
    registry.warm.truncate(WARM_REPOSITORIES);
    slot
}

pub(super) struct JjWorkspaceHandle {
    path: PathBuf,
    layout: Layout,
    slot: Arc<RepoSlot>,
}

pub(super) struct Mutation {
    slot: Arc<RepoSlot>,
    _gate: tokio::sync::OwnedMutexGuard<()>,
    settled: bool,
}

impl Mutation {
    pub(super) fn settle(mut self) {
        self.settled = true;
    }
}

impl Drop for Mutation {
    fn drop(&mut self) {
        if !self.settled {
            lock(&self.slot.cached).take();
        }
    }
}

impl JjWorkspaceHandle {
    pub(super) fn admit(path: &Path) -> Result<Self> {
        let layout = Layout::read(path).map_err(|source| phase("admit workspace", source))?;
        let slot = repo_slot(layout.repo_id);
        Ok(Self {
            path: path.to_owned(),
            layout,
            slot,
        })
    }

    pub(super) fn same_repo(&self, other: &Self) -> bool {
        self.layout.repo_id == other.layout.repo_id
            && self.layout.repo_path == other.layout.repo_path
    }

    pub(super) async fn queue(self) -> (Self, tokio::sync::OwnedMutexGuard<()>) {
        let guard = self.slot.queue.clone().lock_owned().await;
        (self, guard)
    }

    pub(super) async fn mutation(&self) -> Mutation {
        Mutation {
            slot: self.slot.clone(),
            _gate: self.slot.gate.clone().lock_owned().await,
            settled: false,
        }
    }

    pub(super) fn invalidate(&self) {
        lock(&self.slot.cached).take();
    }

    pub(super) fn verify_workspace(&self) -> Result<()> {
        if Layout::read(&self.path).is_ok_and(|layout| layout == self.layout) {
            return Ok(());
        }
        self.invalidate();
        Err(recovery(
            "JJ workspace metadata moved; retained for recovery",
        ))
    }

    pub(super) fn open(&self, read_only: bool) -> Result<JjRepoHandle<'_>> {
        self.verify_workspace()?;
        let mut cached = lock(&self.slot.cached);
        let result = (|| {
            let mut layout = RepoLayout::read(&self.layout.repo_path, read_only)?;
            if let Some(prior) = cached.as_ref().filter(|prior| prior.layout == layout) {
                return Ok(Arc::clone(prior));
            }
            super::git::validate_policy(&layout.git)?;
            let migrating = layout.types.last().is_some_and(Option::is_none);
            let loader = RepoLoader::init_from_file_system(
                &settings()?,
                &self.layout.repo_path,
                &default_backend_factories(),
            )?;
            let current = RepoLayout::read(&self.layout.repo_path, true)?;
            if migrating {
                let prior = layout
                    .directories
                    .last_mut()
                    .ok_or("workspace store missing")?;
                if prior.is_none() {
                    *prior = current.directories.last().copied().flatten();
                }
                *layout.types.last_mut().ok_or("workspace store missing")? =
                    current.types.last().cloned().flatten();
            }
            if layout != current {
                return Err(recovery("JJ repository metadata moved while opening"));
            }
            let git = super::git::backend(loader.store())?.git_repo();
            if git.path().canonicalize()? != layout.git.admin
                || git.common_dir().canonicalize()? != layout.git.common
            {
                return Err("JJ Git backend metadata does not match the admitted layout".into());
            }
            super::git::validate_effective_policy(&git)?;
            Ok(Arc::new(Cached {
                layout,
                loader,
                view: Mutex::default(),
                safe_tree: Mutex::default(),
                workspaces: Mutex::default(),
            }))
        })();
        match result {
            Ok(value) => {
                *cached = Some(Arc::clone(&value));
                Ok(JjRepoHandle {
                    workspace: self,
                    cached: value,
                })
            }
            Err(source) => {
                cached.take();
                Err(phase("open repository", source))
            }
        }
    }
}

pub(super) struct JjRepoHandle<'a> {
    workspace: &'a JjWorkspaceHandle,
    cached: Arc<Cached>,
}

impl JjRepoHandle<'_> {
    pub(super) fn loader(&self) -> &RepoLoader {
        &self.cached.loader
    }

    pub(super) fn root(&self) -> &Path {
        &self.workspace.layout.root
    }

    pub(super) fn workspace(&self) -> Result<Workspace> {
        let layout = &self.workspace.layout;
        let loader = self.loader();
        let copy = LocalWorkingCopy::load(
            loader.store().clone(),
            layout.root.clone(),
            layout.root.join(".jj/working_copy"),
            loader.settings(),
        )?;
        let ws = Workspace::new_no_canonicalize(
            layout.root.clone(),
            layout.repo_path.clone(),
            Box::new(copy),
            loader.clone(),
        );
        if let Err(error) = self.verify_name(&ws) {
            self.workspace.invalidate();
            return Err(error);
        }
        Ok(ws)
    }

    pub(super) fn verify_name(&self, ws: &Workspace) -> Result<()> {
        if crate::workspace::git_redirect_fence::is_minted_jj_copy(ws.workspace_root()) {
            let id = ws
                .workspace_root()
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or("invalid JJ copy name")?;
            if crate::workspace::occupancy_vcs::branch_of_copy_dir(id).is_none() {
                return Err("invalid JJ copy identity".into());
            }
            if ws.workspace_name().as_str() != format!("plak-{id}") {
                return Err(recovery(
                    "JJ working-copy name differs from the admitted copy",
                ));
            }
            let registered = self
                .loader()
                .workspace_store()
                .get_workspace_path(ws.workspace_name())?;
            if registered.as_deref() != Some(ws.workspace_root()) {
                return Err(recovery(
                    "JJ workspace registration differs from the admitted copy",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn validate_locked_workspace(&self, name: &WorkspaceName) -> Result<()> {
        let proof = CheckedTreeState::read(self.root(), name)?;
        if self.with_proofs(|previous| previous.tree_state.as_ref() == Some(&proof)) {
            return Ok(());
        }
        // jj-lib does not expose file states from LockedLocalWorkingCopy.
        // Decode a second copy only when the locked files have changed.
        let fresh = self.workspace()?;
        if fresh.workspace_name() != name {
            return Err(recovery(
                "JJ working-copy identity changed before the locked snapshot",
            ));
        }
        let copy = fresh
            .working_copy()
            .downcast_ref::<LocalWorkingCopy>()
            .ok_or("only the local JJ working-copy backend is supported")?;
        if copy.file_states()?.paths().any(super::protected) {
            return Err(
                "snapshot refused a protected tracked path; working files preserved".into(),
            );
        }
        if CheckedTreeState::read(self.root(), name)? != proof {
            return Err(recovery("JJ tree state changed during validation"));
        }
        self.with_proofs(|previous| previous.tree_state = Some(proof));
        Ok(())
    }

    pub(super) async fn validate_tree(&self, tree: &MergedTree) -> Result<()> {
        if lock(&self.cached.safe_tree)
            .as_ref()
            .is_some_and(|prior| prior.tree_ids_and_labels() == tree.tree_ids_and_labels())
        {
            return Ok(());
        }
        super::reject_protected_tree(tree).await?;
        *lock(&self.cached.safe_tree) = Some(tree.clone());
        Ok(())
    }

    fn with_proofs<T>(&self, visit: impl FnOnce(&mut WorkspaceProofs) -> T) -> T {
        let mut workspaces = lock(&self.cached.workspaces);
        let (root, mut proofs) = workspaces
            .iter()
            .position(|(root, _)| root == self.root())
            .and_then(|index| workspaces.remove(index))
            .unwrap_or_else(|| (self.root().to_owned(), WorkspaceProofs::default()));
        let answer = visit(&mut proofs);
        workspaces.push_front((root, proofs));
        workspaces.truncate(WARM_WORKSPACES);
        answer
    }

    pub(super) fn tree_listing(&self, tree: &TreeId) -> Option<Arc<TreeListing>> {
        self.with_proofs(|proofs| {
            proofs
                .listing
                .as_ref()
                .filter(|prior| prior.matches(self.root(), tree))
                .cloned()
        })
    }

    pub(super) fn disk_proof(&self, tree: &TreeId) -> Option<Arc<DiskProof>> {
        self.with_proofs(|proofs| {
            proofs
                .disk
                .as_ref()
                .filter(|prior| prior.matches(self.root(), tree))
                .cloned()
        })
    }

    pub(super) fn remember_observation(
        &self,
        listing: Option<Arc<TreeListing>>,
        disk: Arc<DiskProof>,
    ) {
        self.with_proofs(|proofs| {
            proofs.listing = listing;
            proofs.disk = Some(disk);
        });
    }

    pub(super) fn backend(&self) -> Result<&GitBackend> {
        super::git::backend(self.loader().store())
    }

    pub(super) fn git_common(&self) -> &Path {
        &self.cached.layout.git.common
    }

    pub(super) fn verify(&self) -> Result<()> {
        self.workspace.verify_workspace()?;
        if RepoLayout::read(&self.workspace.layout.repo_path, true)
            .is_ok_and(|layout| layout == self.cached.layout)
        {
            return Ok(());
        }
        self.workspace.invalidate();
        Err(recovery(
            "JJ or Git repository metadata changed; recovery required",
        ))
    }

    pub(super) async fn sole_head(&self, recheck_under_lock: bool) -> Result<OperationId> {
        let store = self.loader().op_heads_store();
        let mut heads = match store.get_op_heads().await {
            Ok(heads) => heads,
            Err(error) => {
                self.workspace.invalidate();
                return Err(super::uncertain("read operation heads", error.into()));
            }
        };
        if heads.len() > 1 && recheck_under_lock {
            let _lock = store
                .lock()
                .await
                .map_err(|error| phase("lock operation heads", error.into()))?;
            heads = store
                .get_op_heads()
                .await
                .map_err(|error| phase("recheck operation heads", error.into()))?;
        }
        match heads.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err(recovery("JJ repository has no operation head")),
            _ => {
                self.workspace.invalidate();
                Err(recovery(
                    "JJ repository has divergent operations; reconcile with JJ before continuing",
                ))
            }
        }
    }

    pub(super) async fn operation(&self, id: &OperationId) -> Result<Operation> {
        let store = self.loader().op_store();
        Ok(Operation::new(
            store.clone(),
            id.clone(),
            store.read_operation(id).await?,
        ))
    }

    pub(super) async fn head(&self) -> Result<Arc<ReadonlyRepo>> {
        let id = self.sole_head(true).await?;
        if let Some(view) = lock(&self.cached.view)
            .as_ref()
            .filter(|view| *view.op_id() == id)
        {
            return Ok(Arc::clone(view));
        }
        let op = self.operation(&id).await?;
        let view = self.loader().load_at(&op).await?;
        self.acknowledge(&view).await?;
        Ok(view)
    }

    pub(super) async fn verify_head(&self, expected: &OperationId, locking: bool) -> Result<()> {
        self.verify()?;
        self.check_head(expected, locking).await
    }

    pub(super) async fn check_head(&self, expected: &OperationId, locking: bool) -> Result<()> {
        if self.sole_head(locking).await? != *expected {
            self.workspace.invalidate();
            return Err(recovery("JJ operation head changed before acknowledgement"));
        }
        Ok(())
    }

    pub(super) async fn acknowledge(&self, repo: &Arc<ReadonlyRepo>) -> Result<()> {
        self.verify_head(repo.op_id(), true).await?;
        self.remember(repo);
        Ok(())
    }

    pub(super) fn remember(&self, repo: &Arc<ReadonlyRepo>) {
        *lock(&self.cached.view) = Some(Arc::clone(repo));
    }
}
