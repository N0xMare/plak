//! What changed in the folder since its last commit, and how.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use plak_client::Body;
use plakd_wire_types::workspace_view::{
    ChangesContent, ChangesDiffRequest, ChangesDiffResponse, ChangesEntry, ChangesStatusResponse,
    FilesReadRequest, PAGE_BYTES, WorkspaceReadError,
};

use super::{file, parse};
use crate::{Fetched, NoAnswer, Ticket};

/// What happened to a changed file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    /// A merge left it with parts of both sides.
    Conflicted,
}

impl ChangeKind {
    pub fn of(entry: &ChangesEntry) -> Self {
        match entry.state.as_str() {
            "AA" | "DD" => Self::Conflicted,
            state if state.contains('U') => Self::Conflicted,
            _ if entry.content == ChangesContent::Missing => Self::Deleted,
            state if state.contains(['?', 'A']) => Self::Added,
            _ => Self::Modified,
        }
    }
}

/// How one file changed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diff {
    /// The lines added and removed; `None` for a file that is not text.
    pub lines: Option<(usize, usize)>,
    /// A unified diff, while the file is chosen or on screen.
    pub patch: Option<String>,
}

impl Diff {
    fn new(patch: String) -> Self {
        let hunks = patch.lines().skip_while(|line| !line.starts_with("@@"));
        let mut lines = (0, 0);
        for line in hunks {
            lines.0 += usize::from(line.starts_with('+'));
            lines.1 += usize::from(line.starts_with('-'));
        }
        Self {
            lines: Some(lines),
            patch: Some(patch),
        }
    }

    const BINARY: Self = Self {
        lines: None,
        patch: Some(String::new()),
    };
}

/// The host has no diff for a file that git does not know yet.
fn is_new(entry: &ChangesEntry) -> bool {
    entry.state == "??"
}

/// Why `entry` cannot be compared, for what the host would refuse.
fn refused(changes: &ChangesStatusResponse, entry: &ChangesEntry) -> Option<&'static str> {
    let repository = &changes.repository;
    match entry.content {
        ChangesContent::TooLarge { .. } => Some(TOO_LARGE),
        ChangesContent::Unsupported if is_new(entry) => {
            Some("this is a new folder or a link, so it has no lines")
        }
        ChangesContent::Unsupported => Some("this is not a regular file, so it has no lines"),
        _ if !is_new(entry) && repository.toplevel != repository.workspace => Some(
            "the host compares files only for a session that works in the top folder of its \
             repository",
        ),
        _ => None,
    }
}

const TOO_LARGE: &str = "the change is too large to show";

/// What to ask for how `entry` changed: a route and its body.
pub(super) enum Ask {
    Diff(Box<ChangesDiffRequest>),
    Read(FilesReadRequest),
}

/// How one entry changed, and which one that was.
#[derive(Debug)]
struct Held {
    /// `None` when it has to be asked again.
    entry: Option<ChangesEntry>,
    told: Fetched<Diff>,
    /// Whether the last answer said that the list was out of date.
    outdated: bool,
}

/// How the changed files changed, by path.
#[derive(Debug, Default)]
pub(super) struct Diffs(BTreeMap<String, Held>);

impl Diffs {
    pub(super) fn get(&self, path: &str) -> Option<&Fetched<Diff>> {
        self.0.get(path).map(|held| &held.told)
    }

    /// Whether `entry` is to be asked for: for its `patch` too, or only for
    /// its lines.
    pub(super) fn missing(&self, entry: &ChangesEntry, patch: bool) -> bool {
        let Some(held) = self.0.get(&entry.path) else {
            return true;
        };
        let dropped = held.told.value().is_some_and(|diff| diff.patch.is_none());
        let asked = held.told.loading() || !(patch && dropped);
        held.entry.as_ref() != Some(entry) || !asked
    }

    /// Notes that `entry` is asked for. `None` when the host would refuse it.
    pub(super) fn ask(
        &mut self,
        changes: &ChangesStatusResponse,
        entry: &ChangesEntry,
        node: Option<String>,
    ) -> Option<(Ask, &mut Fetched<Diff>)> {
        let held = self.0.entry(entry.path.clone()).or_insert_with(|| Held {
            entry: None,
            told: Fetched::default(),
            outdated: false,
        });
        held.entry = Some(entry.clone());
        if let Some(reason) = refused(changes, entry) {
            held.told = Fetched::failed(reason);
            return None;
        }
        let ask = if is_new(entry) {
            Ask::Read(FilesReadRequest {
                node,
                path: entry.path.clone(),
                expected: None,
                offset: 0,
                max_bytes: PAGE_BYTES,
            })
        } else {
            Ask::Diff(Box::new(ChangesDiffRequest {
                node,
                repository: changes.repository.clone(),
                observation: changes.observation.clone(),
                entry: entry.clone(),
            }))
        };
        Some((ask, &mut held.told))
    }

    /// Takes the answer, and tells whether the list has to be read again
    /// first.
    pub(super) fn answered(
        &mut self,
        path: &str,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
    ) -> bool {
        let Some(held) = self.0.get_mut(path) else {
            return false;
        };
        let conflict = matches!(
            answer,
            Err(NoAnswer::Unread(
                WorkspaceReadError::Conflict | WorkspaceReadError::NotFound
            ))
        );
        // Once is what an agent that writes meanwhile does.
        let again = !std::mem::replace(&mut held.outdated, conflict) && conflict;
        let new = held.entry.as_ref().is_some_and(is_new);
        let too_large = Err(NoAnswer::Refused(TOO_LARGE.into()));
        let answer = match answer {
            Ok(body) if new && !body.value["next"].is_null() => &too_large,
            answer => answer,
        };
        let read = |body: &Body| if new { added(path, body) } else { diff(body) };
        if again {
            held.entry = None;
        } else {
            held.told.answered(ticket, answer, read);
        }
        again
    }

    /// Forgets the files that are no longer changed.
    pub(super) fn keep(&mut self, changes: &ChangesStatusResponse) {
        let left = changes.entries.iter().map(|entry| entry.path.as_str());
        let left: BTreeSet<&str> = left.collect();
        self.0.retain(|path, _| left.contains(path.as_str()));
    }

    /// Keeps only the lines of the files that `shown` does not hold: together
    /// the patches can be hundreds of megabytes.
    pub(super) fn trim(&mut self, shown: impl Fn(&str) -> bool) {
        for (path, held) in &mut self.0 {
            if !shown(path) {
                held.told.change(|diff| diff.patch = None);
            }
        }
    }

    /// Lets what failed be asked again.
    pub(super) fn retry(&mut self) {
        let failed = |held: &&mut Held| held.told.error().is_some();
        for held in self.0.values_mut().filter(failed) {
            held.entry = None;
        }
    }
}

fn diff(body: &Body) -> Option<Diff> {
    let answer: ChangesDiffResponse = parse(body)?;
    if answer.binary {
        return Some(Diff::BINARY);
    }
    let bytes = BASE64_STANDARD.decode(answer.bytes_b64).ok()?;
    String::from_utf8(bytes).ok().map(Diff::new)
}

/// The diff of a new file, made of all its lines.
fn added(path: &str, body: &Body) -> Option<Diff> {
    let (_, bytes) = file::page(body)?;
    if bytes.contains(&0) {
        return Some(Diff::BINARY);
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines = text.lines().count();
    // In quotes, as git has it: a path can hold line breaks.
    let [old, new] = ["a", "b"].map(|side| format!("{side}/{path}"));
    let mut made =
        format!("diff --git {old:?} {new:?}\nnew file mode 100644\n--- /dev/null\n+++ {new:?}\n");
    if lines > 0 {
        let _ = writeln!(made, "@@ -0,0 +1,{lines} @@");
    }
    for line in text.split_inclusive('\n') {
        made.push('+');
        made.push_str(line);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        made.push_str("\n\\ No newline at end of file\n");
    }
    Some(Diff::new(made))
}
