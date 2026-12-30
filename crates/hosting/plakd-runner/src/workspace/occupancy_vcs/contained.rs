//! Whether a repository keeps to itself. Its own files can send `git` and
//! `jj` anywhere: links, pointers to another git directory or object store,
//! lists of files, and configuration that names files. One that is led
//! elsewhere is neither cloned nor described.

use std::collections::BTreeMap;
use std::fs::{File, FileType};
use std::io::{ErrorKind, Read as _};
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Component, Path, PathBuf};

use plakd_wire_types::projects::{CheckoutKind, CloneRemote};
use rustix::fs::{Mode, OFlags};

use super::folder;
use super::git::git_query;
use crate::catalog::WorkspaceRefusal;

/// Entries below one folder that [`walk`] examines.
const ENTRIES: usize = 1_000_000;

/// Longest file [`text`] reads, in bytes.
const TEXT_BYTES: u64 = 65_536;

/// Longest list of file names [`packs`] and [`parent_table`] read, in bytes.
const NAMES_BYTES: u64 = 16 * 1024 * 1024;

/// What git drops from the end of a pointer. jj drops nothing.
pub const GIT_ENDS: &[char] = &['\n', '\r'];

/// A folder `git` and `jj` may run in, and what it belongs to. Only
/// [`checkout`] makes one.
pub struct Checkout {
    /// The main folder; the folder itself unless `kind` links it to another.
    pub main: PathBuf,
    pub kind: Option<CheckoutKind>,
    /// The git directory all its worktrees share.
    pub common: PathBuf,
    /// Its own git directory.
    own: PathBuf,
    /// Whether jj describes it.
    pub jj: bool,
    pub remotes: Vec<CloneRemote>,
}

/// Git directories that checkouts share, by their path and whether jj's files
/// were checked too: what each is set to, or `None` if it is none.
type Seen = BTreeMap<(PathBuf, bool), Result<Option<Settings>, WorkspaceRefusal>>;

/// What the configuration of a git directory that keeps to itself says.
#[derive(Clone)]
struct Settings {
    remotes: Vec<CloneRemote>,
    /// It is not bare and uses nothing an old git could not read.
    ordinary: bool,
}

/// One listing of checkouts. It reads what those of a clone share once, which
/// does for a folder that nothing else is read of.
#[derive(Default)]
pub struct Listing(Seen);

impl Listing {
    /// As [`checkout`], for a folder that is only listed.
    pub fn checkout(
        &mut self,
        roots: &[PathBuf],
        top: &Path,
    ) -> Result<Option<Checkout>, WorkspaceRefusal> {
        look(roots, top, &mut self.0, true)
    }
}

/// The checkout whose top folder is `top`, a resolved path below one of
/// `roots`, if there is one. No other function makes a [`Checkout`], and
/// nothing starts `git` or `jj` in a folder without one: it is refused
/// unless its git directory lies where they put it and neither is led
/// elsewhere from there. All of that is read anew.
pub fn checkout(roots: &[PathBuf], top: &Path) -> Result<Option<Checkout>, WorkspaceRefusal> {
    look(roots, top, &mut Seen::default(), false)
}

fn look(
    roots: &[PathBuf],
    top: &Path,
    seen: &mut Seen,
    listing: bool,
) -> Result<Option<Checkout>, WorkspaceRefusal> {
    let kind = |name| top.join(name).symlink_metadata().ok();
    let (git, jj) = (kind(".git"), kind(".jj"));
    if [&git, &jj]
        .into_iter()
        .flatten()
        .any(std::fs::Metadata::is_symlink)
    {
        return Err(WorkspaceRefusal::LinkedGit);
    }
    // JJ's record decides where both exist, as it does for a session.
    let jj = jj.is_some_and(|kind| kind.is_dir());
    // One that leads nowhere, or out of the roots, leads elsewhere.
    let elsewhere = WorkspaceRefusal::LinkedGit;
    let own = git
        .map(|_| own_git(roots, top).ok_or(elsewhere.clone()))
        .transpose()?;
    let mut checkout = match own {
        own if jj => workspace(roots, top, own),
        Some(own) => clone_or_worktree(roots, top, own),
        None => return Ok(None),
    }
    .ok_or(elsewhere)?;
    let Checkout {
        main, common, own, ..
    } = &checkout;
    let admin = main.join(".jj");
    if *common != main.join(".git") && !(jj && *common == admin.join("repo/store/git"))
        || own != common
            && (own.parent() != Some(&common.join("worktrees"))
                || shared_git(roots, own).as_ref() != Some(common))
    {
        return Err(WorkspaceRefusal::LinkedGit);
    }
    let shared = || {
        if jj {
            links(&admin, &common.join("hooks"))?;
            for table in files(&admin.join("repo/store/extra"))? {
                beside(&table, parent_table)?;
            }
        }
        let settings = git_directory(common)?;
        Ok(is_git_directory(common).then_some(settings))
    };
    let shared = seen.entry((common.clone(), jj)).or_insert_with(shared);
    let Some(settings) = shared.clone()? else {
        return Ok(None);
    };
    if own != common {
        own_files(own)?;
    }
    if jj && top != main {
        links(&top.join(".jj"), &common.join("hooks"))?;
    }
    // A listing can tell what git would say of an ordinary clone. It leaves
    // out what belongs to a main folder git does not accept.
    let told = listing && (settings.ordinary || own != common) && usable(top, own);
    if !jj && !told {
        found_by_git(top, common)?;
    }
    checkout.remotes = settings.remotes;
    Ok(Some(checkout))
}

/// Whether git would trust `top` with the git directory `own`, because both
/// are this user's, and finds a commit or branch checked out there.
fn usable(top: &Path, own: &Path) -> bool {
    let user = rustix::process::geteuid().as_raw();
    [top, &top.join(".git"), own]
        .iter()
        .all(|path| path.metadata().is_ok_and(|kind| kind.uid() == user))
        && is_head(&own.join("HEAD"))
}

/// The git directory the `.git` in `top` is or names.
fn own_git(roots: &[PathBuf], top: &Path) -> Option<PathBuf> {
    let git = place(roots, &top.join(".git"))?;
    if git.is_dir() {
        return Some(git);
    }
    pointer(roots, &git, "gitdir: ", GIT_ENDS)
}

/// The git directory that `own`, of a worktree, says it shares.
fn shared_git(roots: &[PathBuf], own: &Path) -> Option<PathBuf> {
    pointer(roots, &own.join("commondir"), "", GIT_ENDS)
}

/// What the files of jj in `top` say it is. jj opens a `.git` beside them
/// too: `own`, if there is one.
fn workspace(roots: &[PathBuf], top: &Path, own: Option<PathBuf>) -> Option<Checkout> {
    let record = top.join(".jj/repo");
    let linked = record.symlink_metadata().ok()?.is_file();
    let repo = if linked {
        pointer(roots, &record, "", &[])?
    } else {
        place(roots, &record)?
    };
    let common = pointer(roots, &repo.join("store/git_target"), "", &[])?;
    Some(Checkout {
        main: repo
            .ends_with(".jj/repo")
            .then(|| repo.parent()?.parent().map(Path::to_path_buf))??,
        kind: linked.then_some(CheckoutKind::Workspace),
        own: own.unwrap_or_else(|| common.clone()),
        common,
        jj: true,
        remotes: Vec::new(),
    })
}

/// What git's files in `top`, whose git directory is `own`, say it is.
fn clone_or_worktree(roots: &[PathBuf], top: &Path, own: PathBuf) -> Option<Checkout> {
    let clone = own == top.join(".git");
    let common = if clone {
        own.clone()
    } else {
        shared_git(roots, &own)?
    };
    Some(Checkout {
        main: common.parent()?.to_path_buf(),
        kind: (!clone).then_some(CheckoutKind::Worktree),
        common,
        own,
        jj: false,
        remotes: Vec::new(),
    })
}

/// Where the pointer in the file `at` leads: `prefix`, then a path from the
/// folder of `at`, then any of `ends`. Every pointer of git and jj that a
/// project read follows is read here, and refused if [`place`] refuses it.
/// Both write resolved paths, so none they made passes a link.
pub fn pointer(roots: &[PathBuf], at: &Path, prefix: &str, ends: &[char]) -> Option<PathBuf> {
    let text = text(&place(roots, at)?)?;
    let path = text.strip_prefix(prefix)?.trim_end_matches(ends);
    place(roots, &at.parent()?.join(path))
}

/// What the system finds at the absolute `path`, if that is below one of
/// `roots` and no part of the way there is a link. The way may lead over
/// folders that hold a root, from one root to another, but nowhere else.
fn place(roots: &[PathBuf], path: &Path) -> Option<PathBuf> {
    let mut at = PathBuf::new();
    for part in path.components() {
        // What it leaves is no link, so this is where the system goes too.
        if part == Component::ParentDir {
            at.pop();
        } else {
            at.push(part);
        }
        let near = |root: &PathBuf| at.starts_with(root) || root.starts_with(&at);
        if !roots.iter().any(near) || at.symlink_metadata().ok()?.is_symlink() {
            return None;
        }
    }
    let place = path.canonicalize().ok()?;
    roots
        .iter()
        .any(|root| place.starts_with(root))
        .then_some(place)
}

/// The file at `path` itself, never one a link there leads to.
fn open(path: &Path) -> Option<File> {
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = File::from(rustix::fs::open(path, flags, Mode::empty()).ok()?);
    file.metadata().ok()?.is_file().then_some(file)
}

/// The small text file at `path`, which is no link.
pub fn text(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    open(path)?
        .take(TEXT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > TEXT_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Whether the file `head` names a branch or a commit.
fn is_head(head: &Path) -> bool {
    let head = text(head).unwrap_or_default();
    let commit = head.trim_end();
    head.starts_with("ref: refs/")
        || commit.len() >= 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether `git` holds what git asks of a git directory: a `HEAD`, objects
/// and refs. No link is followed.
fn is_git_directory(git: &Path) -> bool {
    is_head(&git.join("HEAD"))
        && ["objects", "refs"].iter().all(|name| {
            git.join(name)
                .symlink_metadata()
                .is_ok_and(|kind| kind.is_dir())
        })
}

/// Refuses the repository at `source` unless it is one git finds there and
/// not elsewhere, and it keeps to itself. git would also try `<source>.git`,
/// and follow a `.git` file.
pub fn source(source: &Path) -> Result<(), WorkspaceRefusal> {
    let source = source
        .canonicalize()
        .map_err(|_| WorkspaceRefusal::NotFound)?;
    let own = source.join(".git");
    let git = match own.symlink_metadata() {
        Ok(kind) if kind.is_dir() => own,
        Ok(_) => return Err(WorkspaceRefusal::LinkedGit),
        Err(_) => source,
    };
    git_directory(&git)?;
    let found = git
        .to_str()
        .and_then(|git| git_query(Path::new("/"), &["rev-parse", "--resolve-git-dir", git]).ok());
    match found {
        Some(output) if output.status.success() => Ok(()),
        _ => Err(WorkspaceRefusal::NotFound),
    }
}

/// The settings of the git directory `common`, which is refused if a link, a
/// pointer or a setting there leads git elsewhere. No ordinary clone has
/// one, so none is followed to see where it goes.
fn git_directory(common: &Path) -> Result<Settings, WorkspaceRefusal> {
    let exists = |path: &Path| path.symlink_metadata().is_ok();
    if ["commondir", "objects/info/alternates"]
        .iter()
        .any(|name| exists(&common.join(name)))
    {
        return Err(WorkspaceRefusal::LinkedGit);
    }
    // Plak's git steps run no hook, and a linked one is common.
    links(common, &common.join("hooks"))?;
    let config = common.join("config");
    let settings = if exists(&config) {
        configuration(&config)?
    } else {
        Settings {
            remotes: Vec::new(),
            ordinary: false,
        }
    };
    own_files(common)?;
    let objects = common.join("objects/pack");
    let list = objects.join("multi-pack-index");
    let mut lists = files(&objects.join("multi-pack-index.d"))?;
    lists.retain(|list| list.extension().is_some_and(|kind| kind == "midx"));
    lists.extend(exists(&list).then_some(list));
    lists.iter().try_for_each(|list| beside(list, packs))?;
    Ok(settings)
}

/// Refuses the git directory `own` if a file git reads there for one
/// checkout, not for all of a clone, leads it elsewhere.
fn own_files(own: &Path) -> Result<(), WorkspaceRefusal> {
    let exists = |path: &Path| path.symlink_metadata().is_ok();
    let config = own.join("config.worktree");
    if exists(&config) {
        configuration(&config)?;
    }
    let tables = own.join("reftable/tables.list");
    if exists(&tables) {
        beside(&tables, |file| piece(file, 0, file.metadata().ok()?.len()))?;
    }
    Ok(())
}

/// The files in `directory`, if there is one.
fn files(directory: &Path) -> Result<Vec<PathBuf>, WorkspaceRefusal> {
    let mut files = Vec::new();
    walk(directory, |path, kind| {
        files.extend(kind.is_file().then(|| path.to_path_buf()));
        Ok(false)
    })?;
    Ok(files)
}

/// Refuses the file `list` unless every name `names` finds in it is that of
/// a file beside it, or where git and jj look for one. They open what such a
/// name leads to.
fn beside(list: &Path, names: impl Fn(&File) -> Option<Vec<u8>>) -> Result<(), WorkspaceRefusal> {
    match open(list).and_then(|file| names(&file)) {
        Some(names) if names.contains(&b'/') => Err(WorkspaceRefusal::LinkedGit),
        Some(_) => Ok(()),
        // git and jj tidy these files while others work.
        None if list.symlink_metadata().is_err() => Ok(()),
        None => Err(WorkspaceRefusal::UncheckedGit),
    }
}

/// The names in git's list of packs: its chunks called `PNAM`. A header of
/// 12 bytes, with the number of chunks in the seventh, comes before a table
/// of each chunk's name and start.
fn packs(file: &File) -> Option<Vec<u8>> {
    const ENTRY: usize = 12;
    let mut header = [0; ENTRY];
    file.read_exact_at(&mut header, 0).ok()?;
    let mut table = vec![0; (usize::from(header[6]) + 1) * ENTRY];
    file.read_exact_at(&mut table, ENTRY as u64).ok()?;
    let (entries, _) = table.as_chunks::<ENTRY>();
    let start = |entry: &[u8]| Some(u64::from_be_bytes(entry[4..].try_into().ok()?));
    let mut names = Vec::new();
    for pair in entries
        .windows(2)
        .filter(|pair| pair[0].starts_with(b"PNAM"))
    {
        names.extend(piece(file, start(&pair[0])?, start(&pair[1])?)?);
    }
    Some(names)
}

/// The table of jj that this one continues: its name follows its length.
fn parent_table(file: &File) -> Option<Vec<u8>> {
    let mut length = [0; 4];
    file.read_exact_at(&mut length, 0).ok()?;
    piece(file, 4, 4 + u64::from(u32::from_le_bytes(length)))
}

/// The bytes of `file` from `start` to `end`, unless they are too many.
fn piece(file: &File, start: u64, end: u64) -> Option<Vec<u8>> {
    let length = end
        .checked_sub(start)
        .filter(|length| *length <= NAMES_BYTES)?;
    let mut bytes = vec![0; usize::try_from(length).ok()?];
    file.read_exact_at(&mut bytes, start).ok()?;
    Some(bytes)
}

/// Refuses `directory` if there is a link below it, other than in `except`.
fn links(directory: &Path, except: &Path) -> Result<(), WorkspaceRefusal> {
    walk(directory, |path, kind| {
        if path == except {
            Ok(false)
        } else if kind.is_symlink() {
            Err(WorkspaceRefusal::LinkedGit)
        } else {
            Ok(kind.is_dir())
        }
    })
}

/// Shows `enter` every entry below `directory`, and goes into the folders it
/// accepts. No link is followed.
pub fn walk(
    directory: &Path,
    mut enter: impl FnMut(&Path, FileType) -> Result<bool, WorkspaceRefusal>,
) -> Result<(), WorkspaceRefusal> {
    let mut left = ENTRIES;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = match std::fs::read_dir(directory) {
            Ok(entries) => entries,
            // git tidies its folders while others work.
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(_) => return Err(WorkspaceRefusal::UncheckedGit),
        };
        for entry in entries {
            let entry = entry.map_err(|_| WorkspaceRefusal::UncheckedGit)?;
            let kind = entry
                .file_type()
                .map_err(|_| WorkspaceRefusal::UncheckedGit)?;
            left = left.checked_sub(1).ok_or(WorkspaceRefusal::UncheckedGit)?;
            let path = entry.path();
            if enter(&path, kind)? {
                pending.push(path);
            }
        }
    }
    Ok(())
}

/// The settings in the file `config`. It is refused if it names more
/// configuration, a working folder, a list of patterns or a store of
/// branches.
fn configuration(config: &Path) -> Result<Settings, WorkspaceRefusal> {
    let output = config
        .to_str()
        .and_then(|config| {
            let names = concat!(
                r"^(include(if\..*)?\.path|core\.(worktree|excludesfile|attributesfile",
                r"|bare|repositoryformatversion)|extensions\..*|remote\..*\.url)$"
            );
            let args = ["config", "--file", config, "--no-includes", "--null"];
            git_query(
                Path::new("/"),
                &[&args[..], &["--get-regexp", names]].concat(),
            )
            .ok()
        })
        .ok_or(WorkspaceRefusal::UncheckedGit)?;
    // 1 when it has none of them.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(WorkspaceRefusal::UncheckedGit);
    }
    let mut remotes = Vec::new();
    let mut ordinary = true;
    for entry in output.stdout.split(|byte| *byte == 0) {
        let (name, value) = entry
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or((entry, &b""[..]), |end| (&entry[..end], &entry[end + 1..]));
        match name {
            b"" => {}
            b"core.bare" => ordinary &= value == b"false",
            b"core.repositoryformatversion" => ordinary &= value == b"0",
            // With an address the branches are elsewhere.
            b"extensions.refstorage" if value.contains(&b':') => {
                return Err(WorkspaceRefusal::RedirectedGit);
            }
            _ if name.starts_with(b"extensions.") => ordinary = false,
            _ if name.starts_with(b"remote.") => remotes.push((name, value)),
            _ => return Err(WorkspaceRefusal::RedirectedGit),
        }
    }
    Ok(Settings {
        remotes: folder::remotes(&remotes),
        ordinary,
    })
}

/// Refuses `top` unless git, run there, finds a checkout whose top folder it
/// is and whose git directory is `common`. A bare repository has none.
fn found_by_git(top: &Path, common: &Path) -> Result<(), WorkspaceRefusal> {
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--show-toplevel",
        "--git-common-dir",
    ];
    git_query(top, &args)
        .ok()
        .filter(|output| {
            let found = format!("{}\n{}\n", top.display(), common.display());
            output.status.success() && output.stdout == found.as_bytes()
        })
        .map(drop)
        .ok_or(WorkspaceRefusal::NoCheckout)
}

/// Whether a `workspace.changes` request stays within the runner's admitted
/// roots and outside protected homes, including any `.git` / `commondir`
/// pointers of a linked worktree or submodule.
pub(crate) fn changes_admitted(
    roots: &[PathBuf],
    protected: &[PathBuf],
    payload: &serde_json::Value,
) -> bool {
    let toplevel = payload
        .get("request")
        .and_then(
            |request| match request.get("query").and_then(serde_json::Value::as_str) {
                Some("status") => request
                    .get("repository")
                    .and_then(serde_json::Value::as_str),
                Some("diff") => request
                    .get("repository")
                    .and_then(|repo| repo.get("toplevel"))
                    .and_then(serde_json::Value::as_str),
                _ => None,
            },
        )
        .or_else(|| payload.get("root").and_then(serde_json::Value::as_str));
    let Some(toplevel) = toplevel.map(Path::new) else {
        return true;
    };
    if !crate::home::admitted(roots, protected, toplevel) {
        return false;
    }
    let Ok(toplevel) = toplevel.canonicalize() else {
        return true;
    };
    let marker = toplevel.join(".git");
    let metadata = match marker.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return true,
        Err(_) => return false,
    };
    if metadata.is_dir() {
        return marker.join("commondir").symlink_metadata().is_err();
    }
    if !metadata.is_file() {
        return false;
    }
    let canonical_roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|root| root.canonicalize().ok())
        .collect();
    let Some(git_dir) = pointer(&canonical_roots, &marker, "gitdir: ", GIT_ENDS) else {
        return false;
    };
    if !crate::home::admitted(roots, protected, &git_dir) {
        return false;
    }
    let common_file = git_dir.join("commondir");
    if common_file.symlink_metadata().is_ok() {
        let Some(common_dir) = pointer(&canonical_roots, &common_file, "", GIT_ENDS) else {
            return false;
        };
        if !crate::home::admitted(roots, protected, &common_dir) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(cwd: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    #[test]
    fn changes_admitted_keeps_linked_git_pointers_inside_runner_roots() {
        let tmp = tempfile::tempdir().unwrap();
        let allowed = tmp.path().join("allowed");
        let outside = tmp.path().join("outside");
        let protected = tmp.path().join("home");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&protected).unwrap();

        let in_repo = allowed.join("main");
        std::fs::create_dir(&in_repo).unwrap();
        git(&in_repo, &["init", "-q"]);
        std::fs::write(in_repo.join("a"), "a\n").unwrap();
        git(&in_repo, &["add", "."]);
        git(&in_repo, &["commit", "-q", "-m", "init"]);

        let in_wt = allowed.join("wt");
        git(
            &in_repo,
            &["worktree", "add", "--detach", in_wt.to_str().unwrap()],
        );

        let out_repo = outside.join("secret");
        std::fs::create_dir(&out_repo).unwrap();
        git(&out_repo, &["init", "-q"]);
        std::fs::write(out_repo.join("s"), "s\n").unwrap();
        git(&out_repo, &["add", "."]);
        git(&out_repo, &["commit", "-q", "-m", "secret"]);

        // A legitimate worktree placed inside `allowed` whose main repo lies outside `roots`.
        let escaping_wt = allowed.join("escaping-wt");
        git(
            &out_repo,
            &["worktree", "add", "--detach", escaping_wt.to_str().unwrap()],
        );

        let roots = vec![allowed];
        let protected = vec![protected];
        let status_for = |root: &Path| {
            serde_json::json!({
                "root": root,
                "cwd": root,
                "request": {"query": "status", "repository": null}
            })
        };
        assert!(changes_admitted(&roots, &protected, &status_for(&in_repo)));
        assert!(changes_admitted(&roots, &protected, &status_for(&in_wt)));
        assert!(!changes_admitted(
            &roots,
            &protected,
            &status_for(&escaping_wt)
        ));
    }
}
