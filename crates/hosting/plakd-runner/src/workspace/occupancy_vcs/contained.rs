//! Whether a repository keeps to the folders the runner serves. A
//! repository's own files can send `git` anywhere: links, pointers to
//! another git directory or object store, and configuration that names
//! files. One that leads out is neither cloned nor described.

use std::path::{Component, Path, PathBuf};

use super::git::git_query;

/// Entries of a git directory one check examines, and files of
/// configuration it reads.
const ENTRIES: usize = 200_000;
const CONFIGS: usize = 16;

/// Whether the repository at `source` is one git finds there and not
/// elsewhere, and all of it is `admits`ted. git would also try
/// `<source>.git`, and follow a `.git` file.
pub fn source(source: &Path, admits: &dyn Fn(&Path) -> bool) -> bool {
    let own = source.join(".git");
    let git = if own.symlink_metadata().is_ok() {
        own
    } else {
        source.to_path_buf()
    };
    let found = |git: &Path| {
        let git = git.to_str()?;
        let output = git_query(Path::new("/"), &["rev-parse", "--resolve-git-dir", git]).ok()?;
        output.status.success().then_some(())
    };
    git.is_dir()
        && admits(&git)
        && git
            .canonicalize()
            .is_ok_and(|git| git_directory(&git, admits) && found(&git).is_some())
}

/// Whether everything git reads through the canonical git directory `git`
/// is `admits`ted.
pub fn git_directory(git: &Path, admits: &dyn Fn(&Path) -> bool) -> bool {
    let exists = |name: &str| git.join(name).symlink_metadata().is_ok();
    if exists("commondir") || exists("objects/info/alternates") || !links(git, admits) {
        return false;
    }
    let mut pending = vec![git.join("config"), git.join("config.worktree")];
    if let Ok(worktrees) = std::fs::read_dir(git.join("worktrees")) {
        pending.extend(worktrees.flatten().filter_map(|entry| {
            let config = entry.path().join("config.worktree");
            config.symlink_metadata().is_ok().then_some(config)
        }));
    }
    let mut read = 0;
    while let Some(config) = pending.pop() {
        if !admits(&config) {
            return false;
        }
        if !config.exists() {
            continue;
        }
        read += 1;
        let Some(named) = (read <= CONFIGS).then(|| named(&config)).flatten() else {
            return false;
        };
        for (include, path) in named {
            if include {
                pending.push(path);
            } else if !admits(&path) {
                return false;
            }
        }
    }
    true
}

/// Whether every link below `directory` leads to an `admits`ted place.
pub fn links(directory: &Path, admits: &dyn Fn(&Path) -> bool) -> bool {
    let mut left = ENTRIES;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return false;
        };
        for entry in entries {
            let Some((entry, kind)) = entry
                .ok()
                .and_then(|entry| Some((entry.path(), entry.file_type().ok()?)))
                .filter(|_| left > 0)
            else {
                return false;
            };
            left -= 1;
            if kind.is_dir() {
                pending.push(entry);
            } else if kind.is_symlink() && !admits(&entry) {
                return false;
            }
        }
    }
    true
}

/// The files and folders the configuration `config` names, each with
/// whether it is more configuration. None when it cannot be read, or names
/// one in a way only git resolves.
fn named(config: &Path) -> Option<Vec<(bool, PathBuf)>> {
    // Its folder may be reached by a link, and git starts from the real one.
    let config = config.canonicalize().ok().filter(|path| path.is_file())?;
    let output = git_query(
        Path::new("/"),
        &[
            "config",
            "--file",
            config.to_str()?,
            "--no-includes",
            "--null",
            "--get-regexp",
            r"^(include(if\..*)?\.path|core\.(worktree|excludesfile|attributesfile))$",
        ],
    )
    .ok()?;
    // 1: it names none.
    if output.status.code() == Some(1) {
        return Some(Vec::new());
    }
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()?
        .split_terminator('\0')
        .map(|entry| {
            let (key, value) = entry.split_once('\n')?;
            Some((key.starts_with("include"), join(config.parent()?, value)?))
        })
        .collect()
}

/// `value` as git reads it from `base`. None for one that starts from a home
/// or install folder, or that turns back after a folder that may be a link.
fn join(base: &Path, value: &str) -> Option<PathBuf> {
    if value.starts_with(['~', '%', ':']) {
        return None;
    }
    let mut path = base.to_path_buf();
    let mut entered = false;
    for part in Path::new(value).components() {
        match part {
            Component::ParentDir if entered => return None,
            Component::ParentDir => {
                path.pop();
            }
            Component::Normal(name) => {
                entered = true;
                path.push(name);
            }
            Component::RootDir => {
                entered = true;
                path = PathBuf::from("/");
            }
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
    Some(path)
}
