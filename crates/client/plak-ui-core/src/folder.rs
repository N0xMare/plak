//! The folder the open session works in: its files, and what changed in them.
//!
//! Only what is on screen is read, and it is read again when the session may
//! have changed it. What was read stays until the new answer is there.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Range;
use std::time::Duration;

use plak_client::{Body, Call};
use plakd_wire_types::workspace_view::{
    ChangesEntry, ChangesStatusResponse, FileEntry, FileKind, FilesListRequest, FilesListResponse,
    NodeRequest, WorkspaceReadError,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{Change, Fetched, NoAnswer, Out, Ticket};

mod changes;
mod file;
mod named;

use changes::{Ask, Diffs};
pub use changes::{ChangeKind, Diff};
pub use file::{Content, File, Text};
pub use named::file_named;

/// The path of the folder itself. Every other path is below it.
pub const ROOT: &str = ".";

/// The most reads that run at the same time. Each takes one of the few
/// channels a machine has.
const AT_ONCE: usize = 4;
/// The most folders whose names are searched.
const SEARCHED: usize = 2_000;
/// How long what is on screen stands before it is read again. The user, a
/// sub-agent or a command that still runs can change files unseen.
const AGAIN: Duration = Duration::from_secs(10);

/// What a UI asks of the open session's folder.
#[derive(Clone, Debug)]
pub enum FolderAction {
    /// Show the folder this sub-agent works in, or the root agent's.
    Of(Option<String>),
    /// Whether the files are on screen. They are read again when they come up.
    ShowFiles(bool),
    /// Whether the changes are on screen. They are read again as the files.
    ShowChanges(bool),
    Unfold {
        path: String,
        open: bool,
    },
    /// Whether a file is looked for by its name. It takes reading every folder
    /// below once, while the files are on screen.
    Find(bool),
    /// Choose this file.
    OpenFile(String),
    /// Read the chosen file on until it has this many lines.
    ReadTo(usize),
    /// Choose the changed file with this path.
    OpenChange(String),
    /// Read the lines of these changes too, by their place in the list.
    SeeChanges(Range<usize>),
    /// Read the whole chosen changed file, for what its diff leaves out.
    ReadBehind,
    /// Read again what is on screen.
    Again,
}

/// What of the folder an action changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FolderPart {
    /// Another folder is shown: nothing of the one before is left.
    All,
    /// [`Folder::listing`] of a folder, or [`Folder::unreachable`].
    Tree,
    /// [`Folder::file`].
    File,
    /// [`Folder::changes`] or [`Folder::lines`].
    Changes,
    /// [`Folder::change`], [`Folder::diff`] or [`Folder::behind`].
    Diff,
}

/// What is in a folder, one level deep: folders first, then by name.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Listing {
    pub entries: Vec<FileEntry>,
    /// Whether the host left some out, as it does in a large folder.
    pub cut: bool,
}

impl Listing {
    fn parse(body: &Body) -> Option<Self> {
        let FilesListResponse {
            mut entries,
            summary,
        } = parse(body)?;
        entries.sort_by_cached_key(|entry| {
            let name = entry.path.to_lowercase();
            (entry.kind == FileKind::File, name, entry.path.clone())
        });
        Some(Self {
            entries,
            cut: summary.truncated,
        })
    }

    fn folders(&self) -> impl Iterator<Item = &str> {
        let folders = |entry: &&FileEntry| entry.kind == FileKind::Directory;
        let folders = self.entries.iter().filter(folders);
        folders.map(|entry| entry.path.as_str())
    }
}

#[derive(Debug, Default)]
struct Listed {
    told: Fetched<Listing>,
    /// [`Folder::age`] when it was last asked for.
    age: Option<u64>,
}

/// One thing to ask the host for.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Read {
    List(String),
    File,
    Status,
    Diff(String),
    Behind,
}

/// The folder of the open session, or of one of its sub-agents.
#[derive(Debug, Default)]
pub struct Folder {
    /// None is open while this is empty.
    session: String,
    agent: Option<String>,
    files_shown: bool,
    changes_shown: bool,
    /// Goes up each time the session may have changed something.
    age: u64,
    listings: BTreeMap<String, Listed>,
    unfolded: BTreeSet<String>,
    /// While names are looked for: the age at which that began.
    finding: Option<u64>,
    file: Option<File>,
    changes: Fetched<Option<ChangesStatusResponse>>,
    /// The changed file chosen.
    change: Option<String>,
    diffs: Diffs,
    /// The changes on screen, by place.
    seen: Range<usize>,
    behind: Option<File>,
    unreachable: Option<String>,
    wanted: VecDeque<Read>,
    running: Vec<(Ticket, Read)>,
    /// The wait before all is read again.
    pause: Option<Ticket>,
}

impl Folder {
    /// The folder of `agent` in `session`, with what is on screen as in `self`.
    pub(crate) fn of(&self, session: String, agent: Option<String>) -> Self {
        let mut folder = Self {
            session,
            agent,
            files_shown: self.files_shown,
            changes_shown: self.changes_shown,
            ..Self::default()
        };
        folder.refresh();
        folder
    }

    /// The sub-agent whose folder this is; `None` for the root agent.
    pub fn agent(&self) -> Option<&str> {
        self.agent.as_deref()
    }

    /// Whether the files are on screen, as [`FolderAction::ShowFiles`] told.
    pub const fn files_shown(&self) -> bool {
        self.files_shown
    }

    /// Why the machine cannot be asked, as of the last answer. What was read
    /// before stays.
    pub fn unreachable(&self) -> Option<&str> {
        self.unreachable.as_deref()
    }

    /// What is in the folder at `path`, once it was asked for.
    pub fn listing(&self, path: &str) -> Option<&Fetched<Listing>> {
        self.listings.get(path).map(|listed| &listed.told)
    }

    pub fn is_unfolded(&self, path: &str) -> bool {
        path == ROOT || self.unfolded.contains(path)
    }

    /// Whether [`Folder::find`] leaves files out for good: the host leaves
    /// some out of a large folder, a folder cannot be read, and only so many
    /// are.
    pub fn partly_found(&self) -> bool {
        let cut = |told: &Fetched<Listing>| told.value().is_some_and(|listing| listing.cut);
        let mut told = self.listings.values().map(|held| &held.told);
        self.listings.len() >= SEARCHED || told.any(|told| cut(told) || told.error().is_some())
    }

    /// Whether folders are still to be read for [`Folder::find`].
    pub fn finding(&self) -> bool {
        let list = |read: &Read| matches!(read, Read::List(_));
        let running = self.running.iter().map(|(_, read)| read);
        self.finding.is_some() && self.wanted.iter().chain(running).any(list)
    }

    /// The paths of the `most` files that fit `query` best, among the folders
    /// read so far. Every letter has to be in the path, in order. A file whose
    /// name starts with them comes first, then one whose name or path has them
    /// together.
    pub fn find(&self, query: &str, most: usize) -> Vec<&str> {
        let query = query.to_lowercase().replace(' ', "");
        let listings = self.listings.values().filter_map(|held| held.told.value());
        let entries = listings.flat_map(|listing| &listing.entries);
        let files = entries.filter(|entry| entry.kind == FileKind::File);
        let ranked = files.filter_map(|entry| Some((named::rank(&entry.path, &query)?, entry)));
        let mut ranked: Vec<_> = ranked
            .map(|(rank, entry)| (rank, entry.path.len(), entry.path.as_str()))
            .collect();
        if ranked.len() > most {
            ranked.select_nth_unstable(most);
            ranked.truncate(most);
        }
        ranked.sort_unstable();
        ranked.into_iter().map(|(.., path)| path).collect()
    }

    /// The file chosen.
    pub fn file(&self) -> Option<&File> {
        self.file.as_ref()
    }

    /// What changed since the last commit; `None` where nothing keeps track, as
    /// without git.
    pub fn changes(&self) -> &Fetched<Option<ChangesStatusResponse>> {
        &self.changes
    }

    fn listed_changes(&self) -> &[ChangesEntry] {
        let changes = self.changes.value().and_then(Option::as_ref);
        changes.map_or(&[], |changes| &changes.entries)
    }

    /// The changed file chosen: the first until one is.
    pub fn change(&self) -> Option<&str> {
        self.change.as_deref()
    }

    /// The lines added to and removed from the changed file at `path`, once
    /// they were counted.
    pub fn lines(&self, path: &str) -> Option<(usize, usize)> {
        self.diffs.get(path)?.value()?.lines
    }

    /// How the chosen file changed. Its text is there once it was read.
    pub fn diff(&self) -> Option<&Fetched<Diff>> {
        self.diffs.get(self.change()?)
    }

    /// The whole chosen changed file, after [`FolderAction::ReadBehind`].
    pub fn behind(&self) -> Option<&File> {
        self.behind.as_ref()
    }

    pub(crate) fn act(&mut self, action: FolderAction, out: &mut Out) {
        match action {
            FolderAction::Of(agent) => {
                if self.agent != agent {
                    *self = self.of(self.session.clone(), agent);
                    out.changes.push(Change::Folder(FolderPart::All));
                }
            }
            FolderAction::ShowFiles(shown) => {
                if !std::mem::replace(&mut self.files_shown, shown) && shown {
                    self.refresh_files();
                }
            }
            FolderAction::ShowChanges(shown) => {
                if !std::mem::replace(&mut self.changes_shown, shown) && shown {
                    self.refresh_changes();
                }
            }
            FolderAction::Unfold { path, open: false } => {
                self.unfolded.remove(&path);
            }
            FolderAction::Unfold { path, .. } => {
                let held = self.listings.get(&path);
                let current =
                    |held: &Listed| held.age == Some(self.age) && held.told.error().is_none();
                if !held.is_some_and(current) {
                    self.want(Read::List(path.clone()));
                }
                self.unfolded.insert(path);
            }
            FolderAction::Find(true) => {
                if self.finding.is_none() {
                    self.finding = Some(self.age);
                    self.look(ROOT);
                }
            }
            FolderAction::Find(false) => self.finding = None,
            FolderAction::OpenFile(path) => {
                match &mut self.file {
                    Some(file) if file.path() == path => file.again(),
                    file => {
                        *file = Some(File::new(path, 1));
                        out.changes.push(Change::Folder(FolderPart::File));
                    }
                }
                self.read_anew(Read::File);
            }
            FolderAction::ReadTo(lines) => {
                if let Some(file) = &mut self.file {
                    file.read_to(lines);
                    self.read_on(Read::File);
                }
            }
            FolderAction::OpenChange(path) => {
                if self.change.as_ref() != Some(&path) {
                    self.change = Some(path);
                    self.behind = None;
                    out.changes.push(Change::Folder(FolderPart::Diff));
                    self.want_diffs();
                }
            }
            FolderAction::SeeChanges(seen) => {
                self.seen = seen;
                self.want_diffs();
            }
            FolderAction::ReadBehind => {
                if let Some(path) = &self.change {
                    self.behind = Some(File::new(path.clone(), usize::MAX));
                    self.read_anew(Read::Behind);
                }
            }
            FolderAction::Again => self.refresh(),
        }
        self.forget_hidden();
    }

    /// The session may have changed something: reads what is on screen again.
    pub(crate) fn refresh(&mut self) {
        // What was found can be gone, however deep it is.
        self.finding = self.finding.map(|_| self.age + 1);
        self.refresh_shown();
    }

    fn refresh_shown(&mut self) {
        self.age += 1;
        self.pause = None;
        if self.files_shown {
            self.refresh_files();
        }
        if self.changes_shown {
            self.refresh_changes();
        }
    }

    fn refresh_files(&mut self) {
        self.want(Read::List(ROOT.into()));
        for path in self.unfolded.clone() {
            // One inside a folded folder is read when it is unfolded.
            if above(&path).all(|above| self.unfolded.contains(above)) {
                self.want(Read::List(path));
            }
        }
        if let Some(file) = &mut self.file {
            file.again();
            self.read_anew(Read::File);
        }
        if self.finding.is_some() {
            self.look(ROOT);
        }
    }

    fn refresh_changes(&mut self) {
        self.diffs.retry();
        self.want(Read::Status);
    }

    /// Reads all again when `ticket` is for the wait before that, and tells
    /// whether it was.
    pub(crate) fn waited(&mut self, ticket: Ticket) -> bool {
        let over = self.pause.take_if(|pause| *pause == ticket).is_some();
        if over {
            // To read every folder of a search each time would keep the machine
            // busy.
            self.refresh_shown();
        }
        over
    }

    /// Asks for the folders below `path` that were not asked for since names are
    /// looked for.
    fn look(&mut self, path: &str) {
        let unlisted = self
            .wanted
            .iter()
            .filter(|read| matches!(read, Read::List(path) if !self.listings.contains_key(path)));
        let mut held = self.listings.len() + unlisted.count();
        let mut paths = VecDeque::from([path.to_owned()]);
        while let Some(path) = paths.pop_front() {
            match self.listings.get(&path) {
                Some(held) if held.age >= self.finding => {
                    let listing = held.told.value().into_iter();
                    paths.extend(listing.flat_map(Listing::folders).map(str::to_owned));
                }
                Some(_) => self.want(Read::List(path)),
                None if held < SEARCHED => {
                    held += 1;
                    self.want(Read::List(path));
                }
                None => {}
            }
        }
    }

    fn want(&mut self, read: Read) {
        if !self.wanted.contains(&read) {
            self.wanted.push_back(read);
        }
    }

    /// Wants it before all else: the user waits for it.
    fn want_first(&mut self, read: Read) {
        self.wanted.retain(|wanted| *wanted != read);
        self.wanted.push_front(read);
    }

    /// Reads on in a file, one page at a time.
    fn read_on(&mut self, read: Read) {
        if !self.running.iter().any(|(_, running)| *running == read) {
            self.want_first(read);
        }
    }

    /// Reads a file from its start. The answer still to come is for nothing.
    fn read_anew(&mut self, read: Read) {
        self.running.retain(|(_, running)| *running != read);
        self.want_first(read);
    }

    /// Wants the diffs on screen that are not there yet, the chosen one first.
    fn want_diffs(&mut self) {
        // What scrolled out of sight can wait until it is back.
        self.wanted.retain(|read| !matches!(read, Read::Diff(_)));
        let entries = self.listed_changes();
        let seen = entries.iter().skip(self.seen.start).take(self.seen.len());
        let chosen = self.change.as_deref();
        let is_chosen = |entry: &&ChangesEntry| chosen == Some(&*entry.path);
        let missing = seen.clone().filter(|entry| !is_chosen(entry));
        let missing = missing.filter(|entry| self.diffs.missing(entry, false));
        let missing: Vec<_> = missing.map(|entry| entry.path.clone()).collect();
        let first = entries.iter().find(is_chosen);
        let first = first.filter(|entry| self.diffs.missing(entry, true));
        let first = first.map(|entry| entry.path.clone());
        let seen: BTreeSet<_> = seen.map(|entry| entry.path.clone()).collect();
        self.diffs
            .trim(|path| chosen == Some(path) || seen.contains(path));
        self.wanted.extend(missing.into_iter().map(Read::Diff));
        if let Some(path) = first {
            self.want_first(Read::Diff(path));
        }
    }

    /// Drops what is wanted only for what is no longer on screen.
    fn forget_hidden(&mut self) {
        let (files, changes) = (self.files_shown, self.changes_shown);
        let finding = self.finding.is_some();
        self.wanted.retain(|read| match read {
            Read::List(path) => files && (finding || path == ROOT || self.unfolded.contains(path)),
            Read::File => files,
            Read::Status | Read::Diff(_) | Read::Behind => changes,
        });
    }

    /// Asks for what is wanted, as far as the machine has room, and later
    /// again. Without a connection it waits for the next one.
    pub(crate) fn ask(&mut self, connected: bool, out: &mut Out) {
        let shown = self.files_shown || self.changes_shown;
        if self.session.is_empty() || !connected || !shown {
            self.pause = None;
            return;
        }
        while self.running.len() < AT_ONCE
            && let Some(read) = self.wanted.pop_front()
        {
            if let Some(ticket) = self.send(&read, out) {
                self.running.push((ticket, read));
            }
        }
        if self.running.is_empty() {
            self.pause.get_or_insert_with(|| out.wait(AGAIN));
        }
    }

    fn send(&mut self, read: &Read, out: &mut Out) -> Option<Ticket> {
        let node = self.agent.clone();
        let call = |route: &str, body: Value| {
            Call::post(format!("/api/sessions/{}/{route}", self.session), body)
        };
        Some(match read {
            Read::List(path) => {
                let held = self.listings.entry(path.clone()).or_default();
                held.age = Some(self.age);
                let path = path.clone();
                let request = FilesListRequest { node, path };
                held.told.read(call("files/list", json(&request)), out)
            }
            Read::File => {
                let request = self.file.as_ref()?.request(node)?;
                out.call(call("files/read", json(&request)))
            }
            Read::Behind => {
                let request = self.behind.as_ref()?.request(node)?;
                out.call(call("files/read", json(&request)))
            }
            Read::Status => {
                let request = NodeRequest { node };
                (self.changes).read(call("changes/status", json(&request)), out)
            }
            Read::Diff(path) => {
                let changes = self.changes.value()?.as_ref()?;
                let entry = changes.entries.iter().find(|entry| entry.path == *path)?;
                let Some((ask, told)) = self.diffs.ask(changes, entry, node) else {
                    out.changes.push(Change::Folder(FolderPart::Diff));
                    return None;
                };
                let call = match ask {
                    Ask::Diff(request) => call("changes/diff", json(&request)),
                    Ask::Read(request) => call("files/read", json(&request)),
                };
                told.read(call, out)
            }
        })
    }

    /// Takes the answer to one of its reads, and tells whether it was one.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        out: &mut Out,
    ) -> bool {
        let Some(at) = self.running.iter().position(|(held, _)| *held == ticket) else {
            return false;
        };
        let (_, read) = self.running.swap_remove(at);
        let unreachable = match answer {
            Ok(_) => None,
            // What the machine or the host said of this one thing.
            Err(NoAnswer::Unread(error)) if *error != WorkspaceReadError::RunnerUnavailable => None,
            Err(error) => Some(error.to_string()),
        };
        if unreachable.is_some() {
            // The rest would wait for the same machine.
            self.wanted.clear();
        }
        if self.unreachable != unreachable {
            self.unreachable = unreachable;
            out.changes.push(Change::Folder(FolderPart::Tree));
        }
        let part = match read {
            Read::List(path) => {
                let part = self.listed(&path, ticket, answer);
                if self.finding.is_some() && self.unreachable.is_none() {
                    self.look(&path);
                } else if self.unreachable.is_some()
                    && let Some(held) = self.listings.get_mut(&path)
                {
                    // It is not this folder that failed: a search asks again.
                    held.age = None;
                }
                part
            }
            Read::File => {
                let file = self.file.as_mut();
                let changed = file.is_some_and(|file| file.answered(answer));
                self.want_first(Read::File);
                changed.then_some(FolderPart::File)
            }
            Read::Behind => {
                let file = self.behind.as_mut();
                let changed = file.is_some_and(|file| file.answered(answer));
                self.want_first(Read::Behind);
                changed.then_some(FolderPart::Diff)
            }
            Read::Status => self.told_changes(ticket, answer, out),
            Read::Diff(path) => {
                if self.diffs.answered(&path, ticket, answer) {
                    self.want_first(Read::Status);
                }
                out.changes.push(Change::Folder(FolderPart::Changes));
                (self.change.as_ref() == Some(&path)).then_some(FolderPart::Diff)
            }
        };
        out.changes.extend(part.map(Change::Folder));
        self.forget_hidden();
        true
    }

    fn listed(
        &mut self,
        path: &str,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
    ) -> Option<FolderPart> {
        let held = self.listings.get_mut(path)?;
        let listing = answer.as_ref().ok().and_then(Listing::parse);
        let same = listing.is_some() && listing.as_ref() == held.told.value();
        let failed = held.told.error().is_some();
        held.told.answered(ticket, answer, |_| listing);
        if !same && let Some(listing) = self.listings[path].told.value() {
            // Folders that are gone take what was below them along.
            let left: BTreeSet<&str> = listing.folders().collect();
            let gone = |held: &String| {
                let child = child_of(path, held);
                child.is_some_and(|child| !left.contains(child))
            };
            let listings: Vec<_> = self.listings.keys().filter(|path| gone(path)).collect();
            let gone: Vec<String> = listings.into_iter().cloned().collect();
            for path in gone {
                self.listings.remove(&path);
                self.unfolded.remove(&path);
            }
        }
        (!same || failed).then_some(FolderPart::Tree)
    }

    /// Keeps what was read of files that are as they were, and the choice.
    fn told_changes(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        out: &mut Out,
    ) -> Option<FolderPart> {
        let known = self.changes.value().cloned();
        let failed = self.changes.error().is_some();
        // Not a failure: there is nothing to tell.
        let untracked = matches!(
            answer,
            Err(NoAnswer::Unread(WorkspaceReadError::NotARepository))
        );
        let nothing = Ok(Body {
            value: Value::Null,
            revision: None,
        });
        let answer = if untracked { &nothing } else { answer };
        if !self.changes.answered(ticket, answer, parse) {
            return None;
        }
        if let Some(Some(changes)) = self.changes.value() {
            self.diffs.keep(changes);
        }
        let chosen = self.change.take();
        let is_chosen = |entry: &&ChangesEntry| chosen.as_ref() == Some(&entry.path);
        let mut old = known.iter().flatten().flat_map(|known| &known.entries);
        let is = self.listed_changes().iter().find(is_chosen);
        let same = is.is_some() && is == old.find(is_chosen);
        let is = is.or_else(|| self.listed_changes().first());
        self.change = is.map(|entry| entry.path.clone());
        if !same {
            self.behind = None;
        }
        if self.change != chosen {
            out.changes.push(Change::Folder(FolderPart::Diff));
        }
        self.want_diffs();
        let same = self.changes.value() == known.as_ref();
        (!same || failed || self.changes.error().is_some()).then_some(FolderPart::Changes)
    }
}

/// The folders that hold `path`, but for the root.
fn above(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(at, _)| &path[..at])
}

/// The entry of the folder at `path` that holds `below` or is it.
fn child_of<'a>(path: &str, below: &'a str) -> Option<&'a str> {
    let rest = if path == ROOT {
        (below != ROOT).then_some(below)?
    } else {
        below.strip_prefix(path)?.strip_prefix('/')?
    };
    let end = below.len() - rest.len() + rest.find('/').unwrap_or(rest.len());
    Some(&below[..end])
}

fn parse<T: DeserializeOwned>(body: &Body) -> Option<T> {
    T::deserialize(&body.value).ok()
}

fn json(request: &impl Serialize) -> Value {
    serde_json::to_value(request).unwrap_or_default()
}

/// Why the host could not read a folder or file, for a reader.
pub(crate) const fn why(error: WorkspaceReadError) -> &'static str {
    use WorkspaceReadError as Error;
    match error {
        Error::RunnerUnavailable => "the machine is offline",
        Error::Unsupported => "this host is too old to show files; it needs an update",
        Error::UnknownSession => "the host does not have this session",
        Error::UnknownNode => "this agent is not in the session any more",
        Error::NoWorkspace => "this session has no folder",
        Error::NotFound => "it is not there",
        Error::NotRegularFile => "it is not a regular file",
        Error::InvalidPath => "the host does not take this path",
        Error::ProtectedPath => "the machine does not let anyone read it",
        Error::PermissionDenied => "the machine may not read it",
        Error::FileTooLarge | Error::TooLarge => "it is too large to show",
        Error::ContentChanged | Error::InvalidCursor => "it keeps changing while it is read",
        Error::Conflict => "the files keep changing while they are compared",
        Error::NotARepository => "the folder is not in git",
        Error::VcsUnavailable => "git does not work on the machine",
        Error::VcsUnsupported => "only folders with git, or jj on top of git, can be compared",
        Error::Deadline => "the machine took too long",
        Error::Io => "the machine could not read it",
        Error::InvalidRequest => "the host did not understand the app",
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
