//! Whether a repository keeps to itself. Its own files can send `git`
//! anywhere: links, pointers to another git directory or object store, and
//! configuration that names files. One with any of them is neither cloned
//! nor described.

use std::fs::FileType;
use std::io::{ErrorKind, Read as _};
use std::path::Path;

use rustix::fs::{Mode, OFlags};

use super::git::git_query;
use crate::catalog::WorkspaceRefusal;

/// Entries below one folder that [`walk`] examines.
const ENTRIES: usize = 1_000_000;

/// Longest file [`text`] reads, in bytes.
const TEXT_BYTES: u64 = 65_536;

/// The small text file at `path` itself, never one a link there leads to.
pub fn text(path: &Path) -> Option<String> {
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = std::fs::File::from(rustix::fs::open(path, flags, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(TEXT_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > TEXT_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Whether `git` holds what git asks of a git directory: a `HEAD`, objects
/// and refs. No link is followed.
pub fn is_git_directory(git: &Path) -> bool {
    let head = text(&git.join("HEAD")).unwrap_or_default();
    let commit = head.trim_end();
    (head.starts_with("ref: refs/")
        || commit.len() >= 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()))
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
    git_directory(&git, &git)?;
    let found = git
        .to_str()
        .and_then(|git| git_query(Path::new("/"), &["rev-parse", "--resolve-git-dir", git]).ok());
    match found {
        Some(output) if output.status.success() => Ok(()),
        _ => Err(WorkspaceRefusal::NotFound),
    }
}

/// Refuses the git directory `common`, and `own` of the checkout git runs
/// for, if a link, a pointer or a setting there leads git elsewhere. No
/// ordinary clone has one, so none is followed to see where it goes.
pub fn git_directory(common: &Path, own: &Path) -> Result<(), WorkspaceRefusal> {
    let exists = |path: &Path| path.symlink_metadata().is_ok();
    if ["commondir", "objects/info/alternates"]
        .iter()
        .any(|name| exists(&common.join(name)))
    {
        return Err(WorkspaceRefusal::LinkedGit);
    }
    // Plak's git steps run no hook, and a linked one is common.
    links(common, &common.join("hooks"))?;
    let mut configs = vec![common.join("config"), common.join("config.worktree")];
    if own != common {
        configs.push(own.join("config.worktree"));
    }
    configs
        .iter()
        .filter(|config| exists(config))
        .try_for_each(|config| configuration(config))
}

/// Refuses `directory` if there is a link below it, other than in `except`.
pub fn links(directory: &Path, except: &Path) -> Result<(), WorkspaceRefusal> {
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

/// Refuses the configuration file `config` if it names more configuration,
/// a working folder, a list of patterns or a store of branches.
fn configuration(config: &Path) -> Result<(), WorkspaceRefusal> {
    let output = config
        .to_str()
        .and_then(|config| {
            let names = concat!(
                r"^(include(if\..*)?\.path|core\.(worktree|excludesfile|attributesfile)",
                r"|extensions\.refstorage)$"
            );
            let args = ["config", "--file", config, "--no-includes", "--null"];
            git_query(
                Path::new("/"),
                &[&args[..], &["--get-regexp", names]].concat(),
            )
            .ok()
        })
        .ok_or(WorkspaceRefusal::UncheckedGit)?;
    let plain = |entry: &[u8]| {
        // `files` or `reftable`; with an address the branches are elsewhere.
        entry.starts_with(b"extensions.refstorage\n") && !entry.contains(&b':')
    };
    match output.status.code() {
        // It names none.
        Some(1) => Ok(()),
        Some(0)
            if output
                .stdout
                .split(|byte| *byte == 0)
                .all(|entry| entry.is_empty() || plain(entry)) =>
        {
            Ok(())
        }
        Some(0) => Err(WorkspaceRefusal::RedirectedGit),
        _ => Err(WorkspaceRefusal::UncheckedGit),
    }
}

/// Refuses `top` unless git, run there, finds a checkout whose top folder it
/// is and whose git directory is `common`. A bare repository has none.
pub fn checkout(top: &Path, common: &Path) -> Result<(), WorkspaceRefusal> {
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
