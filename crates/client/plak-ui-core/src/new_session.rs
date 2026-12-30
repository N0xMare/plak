//! A session about to start: where it runs, with which profile and accounts,
//! and its creation, which never happens twice.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use plak_client::{Answer, Body, Call};
use plakd_wire_types::machines::{Readings, StateKind};
use plakd_wire_types::projects::{Project, Repository};
use plakd_wire_types::v14::{
    self, AnswerV14, ProfileRow, RunnerOptions, RunnerStatus, SessionOptions, SessionRow,
};
use plakd_wire_types::wire::{self, AccountChoice, AccountOption, ClientDraftId, RunnerLabel};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::limit::choice;
use crate::projects::main;
use crate::{
    Accounts, Fetched, Monitor, Monitored, NoAnswer, Out, Projects, Session, Sessions, Ticket,
    UNEXPECTED,
};

/// How long typing rests before folders are looked up.
const REST: Duration = Duration::from_millis(120);

/// A folder on a machine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Place {
    pub runner: RunnerLabel,
    pub path: String,
}

/// Something the user chose. It stays until the session starts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Pick {
    /// The project with this `id`, on the machine it was used on last.
    Project(String),
    /// This folder, on its machine.
    Folder(Place),
    /// The machine with this `runner_id`, in the project's folder or the one
    /// of the same name.
    Machine(String),
    /// Whichever machine suits best.
    AnyMachine,
    /// The one with this `id`. `None` leaves it to the project and the host.
    Profile(Option<String>),
    Account(AccountChoice),
}

/// Why [`Pick::AnyMachine`] led to a machine. Of several, it is the least busy
/// and then the one with the most free memory. It is never one that is strained
/// or lacks what the project needs, as far as the machines tell.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Suits {
    /// It has the folder, and no other session uses it.
    Unused,
    /// It has the folder, which is in use on every machine that has it.
    InUse,
    /// No machine that fits has the project.
    New,
}

/// Something that a project needs of a machine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Requirement {
    pub name: String,
    /// Whether the planned machine has it. `None` when nobody can tell.
    pub met: Option<bool>,
}

/// Something the user picked that the host does not have, by its name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Gone {
    /// Also while [`Plan::saving`].
    Project(String),
    Machine(String),
    /// The project's main folder on the machine is not this one. Also while
    /// [`Plan::saving`].
    Folder(String),
    Profile(String),
    /// It is not ready.
    Account(String),
}

/// What a session started now would get: the user's picks, and defaults for
/// the rest.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Plan {
    /// `None` when no machine is known or suits.
    pub runner: Option<RunnerLabel>,
    pub project: Option<Project>,
    /// Where it works. `None` when the machine has no folder of the chosen
    /// one's name or of the project, or it is not known.
    pub path: Option<String>,
    /// Whether the session first clones the project, into `path`.
    pub clones: bool,
    /// The project's clones on the machine, while none is its main folder.
    pub found: Vec<String>,
    /// Set when the machine was left open and one was found.
    pub suits: Option<Suits>,
    /// The project's needs, while there is a machine.
    pub needs: Vec<Requirement>,
    /// `None` is the host's default when that has no name. Its accounts and
    /// its machine are not known then.
    pub profile: Option<String>,
    /// The machine that the profile's root template is bound to, by name. The
    /// host refuses every other one.
    pub bound: Option<String>,
    /// One for each kind the profile uses and an account is ready for.
    pub accounts: Vec<AccountChoice>,
    /// The kinds the profile uses of which the host has an account but none is
    /// ready.
    pub unready: Vec<String>,
    /// The other sessions in the same folder, the last used one first and
    /// archived ones left out.
    pub sharing: Vec<Arc<Session>>,
    /// Whether the project is still on its way to the host.
    pub saving: bool,
    /// The picks that are not possible. Nothing takes their place until the
    /// user picks again.
    pub gone: Vec<Gone>,
}

impl Plan {
    /// Whether a session can start as planned.
    pub const fn starts(&self) -> bool {
        self.runner.is_some()
            && (self.path.is_some() || self.clones)
            && !self.saving
            && self.gone.is_empty()
    }
}

/// How far starting the session has come. A start that worked opens it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Start {
    Starting,
    /// The session may exist. [`Action::StartAgain`] cannot make a second one.
    ///
    /// [`Action::StartAgain`]: crate::Action::StartAgain
    Unsure {
        reason: String,
    },
    /// There is no session.
    Refused {
        reason: String,
    },
}

/// A machine's answer to [`Action::FindFolders`].
///
/// [`Action::FindFolders`]: crate::Action::FindFolders
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Folders {
    /// `truncated` when there are more.
    Found {
        folders: Vec<FoundFolder>,
        truncated: bool,
    },
    /// The machine does not serve that place, with its reason, such as
    /// `outside_roots`.
    Refused(String),
    /// The machine's runner is too old to list folders.
    Unsupported,
    /// The machine did not answer.
    Unavailable,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct FoundFolder {
    pub path: String,
    pub name: String,
    pub is_git: bool,
    pub is_jj: bool,
}

#[derive(Debug, Default)]
struct Picks {
    base: Option<Base>,
    machine: Option<PickedMachine>,
    /// The main folder that the project is to have on that machine.
    folder: Option<String>,
    profile: Option<String>,
    /// By kind.
    accounts: BTreeMap<String, String>,
}

/// What a session works on.
#[derive(Clone, Debug)]
enum Base {
    Project { id: String, name: String },
    Folder(Place),
}

#[derive(Debug)]
enum PickedMachine {
    Named(RunnerLabel),
    Any,
}

/// A start and the exact request for it: the host refuses another one with
/// the same request ID.
#[derive(Debug)]
struct Held {
    op: v14::Op,
    text: String,
    state: Start,
    /// The last request, until its answer. That can come after its connection
    /// was given up.
    ticket: Option<Ticket>,
    /// Whether it was sent before, so a refusal says nothing of that time.
    again: bool,
    /// Set when it begins with a clone.
    clones: Option<Started>,
}

/// What the host does not tell of a session that was started here.
#[derive(Debug)]
struct Started {
    text: String,
    accounts: Vec<AccountChoice>,
}

/// The session that the user prepares.
#[derive(Debug, Default)]
pub struct NewSession {
    options: Option<SessionOptions>,
    error: Option<String>,
    asked: Option<Ticket>,
    /// Whether the options are to be read once the connection allows it.
    due: bool,
    folders: Fetched<Folders>,
    /// The machine and text that folders were looked up for last.
    sought: Option<(String, String)>,
    typing: Option<Ticket>,
    projects: Projects,
    picks: Picks,
    plan: Plan,
    start: Option<Held>,
    /// The session that was created, and its first message.
    created: Option<(String, String)>,
    /// The sessions that began with a clone, by ID: it can fail.
    cloned: BTreeMap<String, Started>,
    /// Whether something changed that [`NewSession::update`] did not tell yet.
    changed: bool,
}

impl NewSession {
    /// The machines, profiles and accounts there are, as the host last told.
    pub const fn options(&self) -> Option<&SessionOptions> {
        self.options.as_ref()
    }

    /// Why they could not be read, until they are.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// What a session would get. While a start is not settled, it is what was
    /// sent.
    pub const fn plan(&self) -> &Plan {
        &self.plan
    }

    pub fn start(&self) -> Option<&Start> {
        self.start.as_ref().map(|held| &held.state)
    }

    /// The text that `session` was started with, if it was started here and
    /// began with a clone.
    pub fn task(&self, session: &str) -> Option<&str> {
        Some(&self.cloned.get(session)?.text)
    }

    /// The folders of the last [`Action::FindFolders`]. While
    /// [`NewSession::looking`], they are those found before that fit it.
    ///
    /// [`Action::FindFolders`]: crate::Action::FindFolders
    pub const fn folders(&self) -> &Fetched<Folders> {
        &self.folders
    }

    /// Whether a machine is still to tell [`NewSession::folders`].
    pub fn looking(&self) -> bool {
        self.typing.is_some() || self.folders.loading()
    }

    pub const fn projects(&self) -> &Projects {
        &self.projects
    }

    /// Why the picked project or its folder was not saved, until the host has
    /// it or something else is picked.
    pub fn not_saved(&self) -> Option<&str> {
        let missing = |gone: &Gone| matches!(gone, Gone::Project(_) | Gone::Folder(_));
        match &self.picks.base {
            Some(Base::Project { id, .. }) if self.plan.gone.iter().any(missing) => {
                self.projects.refused(id)
            }
            _ => None,
        }
    }

    /// The host's projects, the one used last first and those never used at
    /// the end, by name.
    pub fn projects_by_use(&self) -> Vec<&Project> {
        let recent = self.recent();
        let used = recent.iter().filter_map(|place| self.projects.at(place));
        let mut all: Vec<&Project> = Vec::new();
        for project in used.chain(self.projects.list().unwrap_or_default()) {
            if !all.iter().any(|other| other.id == project.id) {
                all.push(project);
            }
        }
        all
    }

    /// The [`Plan::bound`] of the profile.
    fn bound(&self) -> Option<&str> {
        let options = self.options.as_ref()?;
        let template = self.profile()?.root.template.as_ref()?;
        let mut rows = options.templates.iter();
        rows.find(|row| row.name == *template)?.runner.as_deref()
    }

    /// The folders sessions ran in, the last one first.
    pub fn recent(&self) -> Vec<Place> {
        let runners = self.options.iter().flat_map(|options| &options.runners);
        let mut all: Vec<_> = runners
            .flat_map(|row| row.recent_workspaces.iter().map(move |at| (row, at)))
            .collect();
        all.sort_by_key(|(_, at)| Reverse(at.updated_at));
        let place = |(row, at): (&RunnerOptions, &wire::RecentWorkspace)| Place {
            runner: row.runner.clone(),
            path: at.path.clone(),
        };
        all.into_iter().map(place).collect()
    }

    fn profile(&self) -> Option<&ProfileRow> {
        let profiles = &self.options.as_ref()?.profiles;
        let named = |id: &Option<String>| {
            let id = id.as_ref()?;
            profiles.rows.iter().find(|row| row.id == *id)
        };
        if self.picks.profile.is_some() {
            return named(&self.picks.profile);
        }
        let project = self.base().and_then(|base| match base {
            Base::Project { id, .. } => self.projects.get(&id),
            Base::Folder(_) => None,
        });
        project
            .and_then(|project| named(&project.profile))
            .or_else(|| named(&profiles.current))
    }

    /// The ready accounts of each kind that the profile uses.
    fn ready(&self) -> impl Iterator<Item = (&str, Vec<&AccountOption>)> {
        let used = self.profile().into_iter();
        used.flat_map(|row| &row.account_kinds).map(|kind| {
            let kinds = self.options.iter().flat_map(|options| &options.accounts);
            let rows = kinds.filter(|row| row.kind == *kind);
            let rows = rows.flat_map(|row| &row.rows).filter(|row| row.ready);
            (kind.as_str(), rows.collect())
        })
    }

    /// Reads the options again.
    pub(crate) fn load(&mut self) {
        self.due = true;
        self.changed = true;
    }

    /// Whether a start is not settled. What was sent stays in sight until
    /// then, and nothing else can start.
    pub fn fixed(&self) -> bool {
        matches!(self.start(), Some(Start::Starting | Start::Unsure { .. }))
    }

    /// Picks what the session of `row` was started with.
    pub(crate) fn pick_again(&mut self, row: &SessionRow) {
        if self.fixed() {
            return;
        }
        if let Some(project) = &row.project {
            let (id, name) = (project.id.clone(), project.name.clone());
            self.pick_base(Base::Project { id, name });
        }
        self.picks.machine = Some(PickedMachine::Named(row.runner.clone()));
        if let Some(profile) = &row.profile {
            self.pick(Pick::Profile(Some(profile.clone())));
        }
        let started = self.cloned.get(&row.session);
        for choice in started.map_or_default(|started| started.accounts.clone()) {
            self.pick(Pick::Account(choice));
        }
    }

    pub(crate) fn pick(&mut self, pick: Pick) {
        if self.fixed() {
            return;
        }
        match pick {
            Pick::Project(id) => {
                let known = self.projects.get(&id);
                let name = known.map_or_else(|| id.clone(), |project| project.name.clone());
                self.pick_base(Base::Project { id, name });
            }
            Pick::Folder(place) => self.pick_base(Base::Folder(place)),
            Pick::Machine(id) => {
                let mut rows = self.options.iter().flat_map(|options| &options.runners);
                let known = rows.find(|row| row.runner.runner_id == id);
                let named = known.map(|row| row.runner.clone());
                let named = named.unwrap_or_else(|| RunnerLabel {
                    name: id.clone(),
                    runner_id: id,
                });
                self.pick_machine(PickedMachine::Named(named));
            }
            Pick::AnyMachine => self.pick_machine(PickedMachine::Any),
            Pick::Profile(id) => self.picks.profile = id,
            Pick::Account(choice) => {
                self.picks.accounts.insert(choice.kind, choice.account);
            }
        }
        self.start = None;
        self.changed = true;
    }

    fn pick_base(&mut self, base: Base) {
        self.picks.base = Some(base);
        self.picks.machine = None;
        self.picks.folder = None;
        self.start = None;
        self.changed = true;
    }

    fn pick_machine(&mut self, machine: PickedMachine) {
        self.picks.machine = Some(machine);
        self.picks.folder = None;
    }

    /// Picks the main folder that is being saved for the picked project.
    fn pick_place(&mut self, place: Place) {
        self.picks.machine = Some(PickedMachine::Named(place.runner));
        self.picks.folder = Some(place.path);
    }

    /// What the user picked, else what was used last.
    fn base(&self) -> Option<Base> {
        self.picks.base.clone().or_else(|| {
            let last = self.recent().into_iter().next()?;
            let project = self.projects.at(&last);
            Some(match project {
                Some(project) => Base::Project {
                    id: project.id.clone(),
                    name: project.name.clone(),
                },
                None => Base::Folder(last),
            })
        })
    }

    pub(crate) fn find_repositories(&mut self, monitor: &Monitor, out: &mut Out) {
        if self.projects.list().is_some() {
            let rows = self.options.iter().flat_map(|options| &options.runners);
            let online = rows.filter(|row| online(row, monitor));
            let online: Vec<_> = online.map(|row| row.runner.clone()).collect();
            self.projects.find(&online, out);
            self.changed = true;
        }
    }

    pub(crate) fn add_project(
        &mut self,
        repository: Repository,
        place: Option<Place>,
        out: &mut Out,
    ) {
        if self.fixed() {
            return;
        }
        let name = repository.directory().to_owned();
        let id = self.projects.add(repository, place.clone(), out);
        self.pick_base(Base::Project { id, name });
        if let Some(place) = place {
            self.pick_place(place);
        }
    }

    pub(crate) fn confirm_folder(&mut self, path: String, out: &mut Out) {
        if self.fixed() {
            return;
        }
        if let (Some(project), Some(runner)) = (&self.plan.project, &self.plan.runner) {
            let (id, name) = (project.id.clone(), project.name.clone());
            let runner = runner.clone();
            let place = Place { runner, path };
            self.projects.confirm(&id, place.clone(), out);
            self.pick_base(Base::Project { id, name });
            self.pick_place(place);
        }
    }

    /// Looks up folders on the machine named `runner`: below the folder that
    /// `text` starts with, or by a part of their name.
    pub(crate) fn find(&mut self, runner: String, text: String, out: &mut Out) {
        let same = matches!(&self.sought, Some((sought, _)) if *sought == runner);
        let part = text.trim().rsplit('/').next().unwrap_or("").to_lowercase();
        self.sought = Some((runner, text));
        if same {
            if let Some(Folders::Found { folders, .. }) = self.folders.value_mut() {
                folders.retain(|folder| folder.path.to_lowercase().contains(&part));
            }
            self.typing = Some(out.wait(REST));
        } else {
            self.folders = Fetched::default();
            self.look_up(out);
        }
        self.changed = true;
    }

    pub(crate) fn waited(&mut self, ticket: Ticket, out: &mut Out) -> bool {
        let over = self.typing.take_if(|typing| *typing == ticket).is_some();
        if over {
            self.look_up(out);
            self.changed = true;
        }
        over
    }

    fn look_up(&mut self, out: &mut Out) {
        self.typing = None;
        let Some((runner, text)) = &self.sought else {
            return;
        };
        let mut rows = self.options.iter().flat_map(|options| &options.runners);
        let roots = rows.find(|row| row.runner.name == *runner);
        let roots = roots.and_then(|row| row.roots.as_deref());
        let path = format!("/api/runners/{runner}/dirs");
        let call = Call::post(path, search(text, roots.unwrap_or_default()));
        self.folders.read(call, out);
    }

    /// Starts the planned session with `text` as its first message, unless a
    /// start is not settled.
    pub(crate) fn begin(&mut self, text: String, connected: bool) {
        let Some(runner) = self.plan.runner.clone() else {
            return;
        };
        if self.fixed() || !self.plan.starts() || text.trim().is_empty() {
            return;
        }
        let profile = self.plan.profile.clone();
        let accounts = self.plan.accounts.clone();
        let started = self.plan.clones.then(|| Started {
            text: text.clone(),
            accounts: accounts.clone(),
        });
        let request_id = ClientDraftId::new().to_string();
        let op = plak_client::wire::op(match &self.plan.project {
            Some(project) => wire::Op::NewProjectSession {
                runner,
                project: project.id.clone(),
                profile,
                template: None,
                model: None,
                request_id,
                accounts,
            },
            None => wire::Op::NewSession {
                runner,
                workspace: self.plan.path.clone().unwrap_or_default(),
                profile,
                template: None,
                model: None,
                request_id,
                accounts,
            },
        });
        // Both forms of the request have the same fields.
        let Ok(op) = op else {
            return;
        };
        let state = if connected {
            Start::Starting
        } else {
            let reason = "there is no connection to the host".into();
            Start::Refused { reason }
        };
        self.start = Some(Held {
            op,
            text,
            state,
            ticket: None,
            again: false,
            clones: started,
        });
        self.changed = true;
    }

    /// Sends the same request again. The host answers with the session that the
    /// first one made, if it did.
    pub(crate) fn again(&mut self, connected: bool) {
        if let Some(held) = &mut self.start
            && connected
            && matches!(held.state, Start::Unsure { .. })
        {
            held.state = Start::Starting;
            held.ticket = None;
            held.again = true;
            self.changed = true;
        }
    }

    /// Lets go of a start that is refused or unsure.
    pub(crate) fn forget(&mut self) {
        let settled = |held: &mut Held| held.state != Start::Starting;
        self.changed |= self.start.take_if(settled).is_some();
    }

    /// Asks for what waits, on a connection that is ready for it.
    /// It has `projects` or not.
    pub(crate) fn send(&mut self, projects: bool, out: &mut Out) {
        if std::mem::take(&mut self.due)
            && let Ok(op) = plak_client::wire::op(wire::Op::SessionOptions { workspace: None })
        {
            self.asked = Some(out.request(op));
            if projects {
                self.projects.load(out);
            } else {
                self.projects = Projects::default();
            }
        }
        if let Some(held) = &mut self.start
            && held.state == Start::Starting
            && held.ticket.is_none()
        {
            held.ticket = Some(out.request(held.op.clone()));
        }
    }

    /// The connection is over, and with it what was asked on it.
    pub(crate) fn detach(&mut self) {
        // The next connection reads them.
        self.due |= self.asked.take().is_some();
        if let Some(held) = &mut self.start
            && held.state == Start::Starting
        {
            let reason = "the connection ended before the host answered".into();
            held.state = if held.ticket.is_some() || held.again {
                Start::Unsure { reason }
            } else {
                Start::Refused { reason }
            };
            self.changed = true;
        }
    }

    /// Takes the answer to a request; whether `ticket` was for one.
    pub(crate) fn answered(&mut self, ticket: Ticket, answer: &Result<Answer, NoAnswer>) -> bool {
        if self.asked.take_if(|asked| *asked == ticket).is_some() {
            match answer {
                Ok(Answer::V14(AnswerV14::Options { options })) => {
                    self.options = Some((**options).clone());
                    self.error = None;
                }
                Ok(_) => self.error = Some(UNEXPECTED.into()),
                Err(error) => self.error = Some(error.to_string()),
            }
            self.changed = true;
            return true;
        }
        let Some(held) = self
            .start
            .as_mut()
            .filter(|held| held.ticket == Some(ticket))
        else {
            return false;
        };
        held.ticket = None;
        self.changed = true;
        held.state = match answer {
            Ok(Answer::Wire(wire::Answer::Created { session, .. })) => {
                if let Some(started) = held.clones.take() {
                    self.cloned.insert(session.clone(), started);
                }
                self.created = Some((session.clone(), std::mem::take(&mut held.text)));
                self.start = None;
                self.picks = Picks::default();
                return true;
            }
            Ok(_) => Start::Unsure {
                reason: UNEXPECTED.into(),
            },
            Err(NoAnswer::Refused(reason)) if !held.again => Start::Refused {
                reason: reason.clone(),
            },
            Err(error) => Start::Unsure {
                reason: error.to_string(),
            },
        };
        true
    }

    /// Takes the answer to a call, if it was for one of these.
    pub(crate) fn called(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        out: &mut Out,
    ) {
        self.changed |= self.folders.answered(ticket, answer, folders)
            || self.projects.called(ticket, answer, out);
        let stored = self.projects.stored();
        if let Some(Base::Project { id, name }) = &mut self.picks.base {
            if let Some((_, has)) = stored.into_iter().find(|(asked, _)| asked == id) {
                *id = has;
            }
            if let Some(project) = self.projects.get(id) {
                name.clone_from(&project.name);
            }
        }
    }

    /// The session that was just created and its first message, once.
    pub(crate) const fn created(&mut self) -> Option<(String, String)> {
        self.created.take()
    }

    /// Plans again after a change here or, if `moved`, of the sessions,
    /// machines or accounts. Tells whether there is something new to show.
    pub(crate) fn update(
        &mut self,
        sessions: &Sessions,
        monitor: &Monitor,
        accounts: &Accounts,
        moved: bool,
        now: u64,
        out: &mut Out,
    ) -> bool {
        let changed = std::mem::take(&mut self.changed);
        if !(changed || moved && self.options.is_some()) {
            return false;
        }
        let mut other = false;
        if !self.fixed() {
            let plan = self.planned(sessions, monitor, accounts, now);
            other = plan != self.plan;
            self.plan = plan;
        }
        if let (Some(runner), Some(_)) = (&self.plan.runner, self.projects.list()) {
            match &self.plan.path {
                Some(path) if !self.plan.clones => {
                    let (runner, path) = (runner.clone(), path.clone());
                    self.projects.read_folder(Place { runner, path }, out);
                }
                _ if self.plan.project.is_some() => self.projects.read_clones(runner, out),
                _ => {}
            }
        }
        changed || other
    }

    fn planned(
        &self,
        sessions: &Sessions,
        monitor: &Monitor,
        accounts: &Accounts,
        now: u64,
    ) -> Plan {
        let base = self.base();
        let mut gone = Vec::new();
        let (project, folder) = match &base {
            Some(Base::Project { id, name }) => {
                let project = self.projects.get(id);
                if project.is_none() {
                    gone.push(Gone::Project(name.clone()));
                }
                (project, None)
            }
            Some(Base::Folder(place)) => (None, Some(place)),
            None => (None, None),
        };
        let bound = self.bound();
        let rows = || self.options.iter().flat_map(|options| &options.runners);
        let row = |found: &dyn Fn(&RunnerLabel) -> bool| rows().find(|row| found(&row.runner));
        // The chosen folder, or the one of its name on another machine. Before
        // any session ran, nothing says which folder is meant.
        let path = |row: &RunnerOptions| {
            if let Some(project) = project {
                return main(project, &row.runner).cloned();
            }
            let Some(folder) = folder else {
                let first = row.default_workspace.clone();
                return first.filter(|_| base.is_none());
            };
            if folder.runner.runner_id == row.runner.runner_id {
                return Some(folder.path.clone());
            }
            let mut there = row.recent_workspaces.iter().map(|at| &at.path);
            there.find(|path| name(path) == name(&folder.path)).cloned()
        };
        let sharing = |row: &RunnerOptions, path: &str| -> Vec<_> {
            let same = |session: &&Arc<Session>| {
                session.row.runner.runner_id == row.runner.runner_id
                    && session.row.workspace.trim_end_matches('/') == path.trim_end_matches('/')
            };
            let mut all: Vec<_> = sessions.all().values().filter(same).cloned().collect();
            all.sort_by_key(|session| Reverse(session.row.updated_at));
            all
        };
        let readings = |row: &RunnerOptions| {
            let last = monitor.get(&row.runner.name)?.last.as_ref();
            last.map(|last| &last.readings)
        };
        let needs = |row: &RunnerOptions| -> Vec<_> {
            let needs = project.into_iter().flat_map(|project| &project.needs);
            let need = |name: &String| Requirement {
                name: name.clone(),
                met: has(readings(row), name),
            };
            needs.map(need).collect()
        };
        let state = |row: &RunnerOptions| {
            let state = readings(row)?.state.as_ref()?;
            Some(state.kind)
        };
        // The higher, the better. What is not known comes last.
        let ease = |row: &RunnerOptions| {
            let known = needs(row).iter().all(|need| need.met.is_some());
            let busy = state(row).unwrap_or(StateKind::Strained);
            let free = monitor
                .get(&row.runner.name)
                .and_then(Monitored::memory_free);
            (known, Reverse(busy), free)
        };
        let mut suits = None;
        let picked = match (&self.picks.machine, &self.picks.base) {
            (Some(PickedMachine::Named(runner)), _) => Some(runner),
            (None, Some(Base::Folder(place))) => Some(&place.runner),
            _ => None,
        };
        let chosen = match (&self.picks.machine, picked, bound) {
            (Some(PickedMachine::Any), ..) => {
                let fits = || {
                    rows().filter(|row| {
                        bound.is_none_or(|bound| row.runner.name == bound)
                            && online(row, monitor)
                            && state(row) != Some(StateKind::Strained)
                            && needs(row).iter().all(|need| need.met != Some(false))
                    })
                };
                let found = fits().filter_map(|row| {
                    let unused = sharing(row, &path(row)?).is_empty();
                    Some((unused, row))
                });
                let best = found.max_by_key(|(unused, row)| {
                    let (known, busy, free) = ease(row);
                    (known, *unused, busy, free)
                });
                let best = best
                    .map(|(unused, row)| (if unused { Suits::Unused } else { Suits::InUse }, row));
                // A project can be cloned to a machine without it.
                let new = || {
                    let best = fits().max_by_key(|row| ease(row));
                    Some((Suits::New, project.and(best)?))
                };
                best.or_else(new).map(|(why, row)| {
                    suits = Some(why);
                    row
                })
            }
            (_, Some(picked), _) => row(&|runner| runner.runner_id == picked.runner_id),
            (_, None, Some(bound)) => row(&|runner| runner.name == bound),
            (_, None, None) => {
                let its = |place: &Place| {
                    project.map_or(gone.is_empty(), |project| {
                        main(project, &place.runner) == Some(&place.path)
                    })
                };
                let last = self.recent().into_iter().find(its);
                last.and_then(|last| row(&|runner| *runner == last.runner))
                    .or_else(|| rows().find(|row| path(row).is_some()))
                    .or_else(|| rows().next())
            }
        };
        let lost = picked.filter(|_| chosen.is_none());
        gone.extend(lost.map(|runner| Gone::Machine(runner.name.clone())));
        let profile = self.profile().map(|row| row.id.clone());
        let lost = self.picks.profile.clone().filter(|_| profile.is_none());
        gone.extend(lost.map(Gone::Profile));
        let accounts = self.accounts(accounts, now, &mut gone);
        let has = |kind: &str| {
            let mut kinds = self.options.iter().flat_map(|options| &options.accounts);
            kinds.any(|row| row.kind == kind && !row.rows.is_empty())
        };
        let unready = self
            .ready()
            .filter(|(kind, rows)| rows.is_empty() && has(kind));
        let unready = unready.map(|(kind, _)| kind.to_owned()).collect();
        let mut plan = Plan {
            runner: chosen.map(|row| row.runner.clone()),
            project: project.cloned(),
            path: match picked {
                Some(_) if chosen.is_none() => folder.map(|place| place.path.clone()),
                _ => chosen.and_then(path),
            },
            suits,
            needs: chosen.map_or_default(needs),
            profile: self.picks.profile.clone().or(profile),
            bound: bound.map(str::to_owned),
            accounts,
            unready,
            saving: matches!(&base, Some(Base::Project { id, .. }) if self.projects.saves(id)),
            gone,
            ..Plan::default()
        };
        match (chosen, &plan.path, project) {
            (Some(row), Some(path), _) => plan.sharing = sharing(row, path),
            (Some(row), None, Some(project)) => {
                // The host clones into the machine's first folder.
                let roots = row.roots.as_ref().and_then(|roots| roots.first());
                let into = roots.map(|root| {
                    let root = root.trim_end_matches('/');
                    format!("{root}/{}", project.repository.directory())
                });
                if let Some(found) = self.projects.clones(project, &row.runner.name) {
                    // It does not clone over one that is there.
                    plan.clones = !found.iter().any(|path| into.as_ref() == Some(path));
                    plan.path = into.filter(|_| plan.clones);
                    plan.found = found;
                }
            }
            _ => {}
        }
        if let (Some(row), Some(project), Some(asked)) = (chosen, project, &self.picks.folder)
            && main(project, &row.runner) != Some(asked)
        {
            plan.gone.push(Gone::Folder(asked.clone()));
            plan.path = Some(asked.clone());
            plan.clones = false;
            plan.sharing = sharing(row, asked);
        }
        plan
    }

    /// The picked account of each kind, else the ready one with the most left.
    /// One whose limits are unknown comes before one with nothing left, and the
    /// host's own default before others like it.
    /// A picked one that is not ready is added to `gone`.
    fn accounts(&self, accounts: &Accounts, now: u64, gone: &mut Vec<Gone>) -> Vec<AccountChoice> {
        let choose = |(kind, rows): (&str, Vec<&AccountOption>)| {
            let picked = self.picks.accounts.get(kind);
            let lost = picked.filter(|account| rows.iter().all(|row| row.account != **account));
            gone.extend(lost.cloned().map(Gone::Account));
            let order = |row: &AccountOption| {
                let left = choice(&row.account, accounts, now).left;
                (left.order(), row.account != kind)
            };
            let most = rows.iter().min_by_key(|row| order(row));
            let account = picked.or_else(|| most.map(|row| &row.account))?;
            Some(AccountChoice {
                kind: kind.to_owned(),
                account: account.clone(),
            })
        };
        self.ready().filter_map(choose).collect()
    }
}

/// The last folder of `path`.
fn name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// Whether nothing says that the machine cannot take a session.
fn online(row: &RunnerOptions, monitor: &Monitor) -> bool {
    !matches!(row.status, RunnerStatus::Blocked { .. })
        && monitor
            .get(&row.runner.name)
            .and_then(|machine| machine.online)
            != Some(false)
}

/// The body that looks up `text`. A machine refuses to look outside its
/// `roots`, so a path there is looked up by its last part.
fn search(text: &str, roots: &[String]) -> Value {
    let text = text.trim();
    let path = text.starts_with('/').then(|| text.rsplit_once('/'));
    let (above, part) = path.flatten().unwrap_or(("", text));
    let above = above.trim_end_matches('/');
    let inside = roots.iter().any(|root| {
        let below = above.strip_prefix(root.trim_end_matches('/'));
        below.is_some_and(|below| below.is_empty() || below.starts_with('/'))
    });
    let above = if inside { above } else { "" };
    let asked = [("prefix", above), ("query", part)].into_iter();
    let asked = asked.filter(|(_, value)| !value.is_empty());
    Value::Object(Map::from_iter(
        asked.map(|(key, value)| (key.to_owned(), value.into())),
    ))
}

fn folders(body: &Body) -> Option<Folders> {
    let body = &body.value;
    let says = |key: &str| body.get(key).and_then(Value::as_bool) == Some(true);
    if says("unsupported") {
        return Some(Folders::Unsupported);
    }
    if says("unavailable") {
        return Some(Folders::Unavailable);
    }
    if let Some(reason) = body.get("refused").and_then(Value::as_str) {
        return Some(Folders::Refused(reason.into()));
    }
    Some(Folders::Found {
        folders: Vec::deserialize(body.get("entries")?).ok()?,
        truncated: says("truncated"),
    })
}

/// Whether a machine with these readings has what a project needs, by the
/// words that the user guide names. `None` when nobody can tell.
fn has(readings: Option<&Readings>, need: &str) -> Option<bool> {
    let readings = readings?;
    let mac = || Some(readings.system.os.as_ref()? == "macOS");
    match need {
        "macos" => mac(),
        "linux" => mac().map(|mac| !mac),
        "nvidia-gpu" => {
            let mut names = readings
                .gpus
                .as_ref()?
                .iter()
                .filter_map(|gpu| gpu.name.as_ref());
            Some(names.any(|name| name.to_lowercase().contains("nvidia")))
        }
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
