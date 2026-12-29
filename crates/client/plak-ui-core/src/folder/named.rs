//! Files by their names: those that fit what the user types, and the one a
//! text names.

/// How well `path` fits `query`, which is in lower case and has no spaces: the
/// less, the better.
pub(super) fn rank(path: &str, query: &str) -> Option<u8> {
    let path = path.to_lowercase();
    let name = path.rsplit('/').next().unwrap_or(&path);
    if name.starts_with(query) {
        return Some(0);
    }
    if name.contains(query) {
        return Some(1);
    }
    if path.contains(query) {
        return Some(2);
    }
    let mut left = path.chars();
    let held = query.chars().all(|asked| left.any(|held| held == asked));
    held.then_some(3)
}

/// The endings of files that people name without their folder. Code has many
/// words with a dot in them that are no file.
const ENDINGS: &[&str] = &[
    "c", "cc", "cpp", "cs", "css", "csv", "go", "h", "hpp", "html", "java", "js", "json", "jsx",
    "kt", "lock", "lua", "md", "mjs", "php", "png", "py", "rb", "rs", "scss", "sh", "sql",
    "svelte", "svg", "swift", "toml", "ts", "tsx", "txt", "vue", "xml", "yaml", "yml", "zig",
];

/// The file that `said` names, below the folder at `root`, and the line in it,
/// from 1: such as `src/main.rs`, `src/main.rs:12:5` or `src/main.rs#L12`. The
/// file need not be there.
pub fn file_named(said: &str, root: &str) -> Option<(String, Option<usize>)> {
    let number = |text: &str| {
        let end = text.find(|c: char| !c.is_ascii_digit());
        text[..end.unwrap_or(text.len())].parse::<usize>().ok()
    };
    let (path, line) = match said.split_once("#L").or_else(|| said.split_once(':')) {
        Some((path, place)) => (path, Some(number(place).filter(|line| *line > 0)?)),
        None => (said, None),
    };
    let path = match path.strip_prefix(root.trim_end_matches('/')) {
        Some(below) if path.starts_with('/') && !root.is_empty() => below.strip_prefix('/')?,
        _ => path.strip_prefix("./").unwrap_or(path),
    };
    let plain = |c: char| c.is_alphanumeric() || "/._-+@[]()".contains(c);
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let ending = name.rsplit_once('.').map_or("", |(_, ending)| ending);
    let ends = !ending.is_empty() && ending.chars().all(char::is_alphanumeric);
    let named = path.chars().all(plain)
        && path.split('/').all(|part| !["", ".", ".."].contains(&part))
        && (ENDINGS.contains(&ending) || (!folder.is_empty() && (ends || line.is_some())));
    named.then(|| (path.to_owned(), line))
}
