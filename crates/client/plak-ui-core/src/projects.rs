//! The host's projects: a repository and its main folder on each machine.

use std::collections::{BTreeMap, HashSet, VecDeque};

use plak_client::{Body, Call};
use plakd_wire_types::projects::{
    CloneListing, FolderRequest, FolderState, FoundClone, GithubListing, MachineRead, Project,
    ProjectDraft, ProjectFolder, ProjectList, Repository,
};
use plakd_wire_types::wire::{ClientDraftId, RunnerLabel};
use serde::de::DeserializeOwned;

use crate::fetched::reason;
use crate::{Fetched, NoAnswer, Out, Place, Ticket};

/// A repository that can become a project.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Found {
    pub name: String,
    pub repository: Repository,
    /// The clone it was found in; `None` for one of GitHub.
    pub place: Option<Place>,
}

/// A project on its way to the host.
#[derive(Debug)]
struct Save {
    id: String,
    draft: ProjectDraft,
    /// `None` once there was an answer that leaves it open whether it worked.
    ticket: Option<Ticket>,
    error: String,
}

/// The projects of a host that [has them].
///
/// [has them]: crate::Client::offers
#[derive(Debug, Default)]
pub struct Projects {
    list: Fetched<Vec<Project>>,
    /// The clones on each machine, by its name.
    clones: BTreeMap<String, (RunnerLabel, Fetched<MachineRead<CloneListing>>)>,
    github: Fetched<MachineRead<GithubListing>>,
    /// The machines to ask for the GitHub repositories, once the one before
    /// has none to tell.
    ask: VecDeque<String>,
    /// Whether the repositories were asked for since the last [`Self::load`].
    sought: bool,
    found: Vec<Found>,
    /// A folder and what git says of it.
    folder: Option<(Place, Fetched<MachineRead<FolderState>>)>,
    saves: Vec<Save>,
    /// Why projects were not saved, by the ID that was sent.
    refused: BTreeMap<String, String>,
    /// The ID that a project was sent with, and the one it has.
    stored: Vec<(String, String)>,
}

impl Projects {
    /// All of them, by name. `None` until the host told.
    pub fn list(&self) -> Option<&[Project]> {
        self.list.value().map(Vec::as_slice)
    }

    /// Why they could not be read, until they are.
    pub fn error(&self) -> Option<&str> {
        self.list.error()
    }

    /// The repositories on the machines and of GitHub that are no project yet,
    /// as of the last [`Action::FindRepositories`].
    ///
    /// [`Action::FindRepositories`]: crate::Action::FindRepositories
    pub fn found(&self) -> &[Found] {
        &self.found
    }

    /// Whether a machine is still to tell its repositories.
    pub fn looking(&self) -> bool {
        self.github.loading() || self.clones.values().any(|(_, clones)| clones.loading())
    }

    /// Whether a machine listed the repositories of its GitHub login.
    pub fn has_github(&self) -> bool {
        matches!(
            self.github.value(),
            Some(MachineRead::Answered(GithubListing::Listed { .. }))
        )
    }

    /// What git says of the folder at `place`, once it is read.
    pub fn folder(&self, place: &Place) -> Option<&FolderState> {
        let (_, state) = self.folder.as_ref().filter(|(at, _)| at == place)?;
        match state.value()? {
            MachineRead::Answered(state) => Some(state),
            _ => None,
        }
    }

    /// Whether the project `id` is on its way to the host.
    pub(crate) fn saves(&self, id: &str) -> bool {
        self.saves.iter().any(|save| save.id == id)
    }

    /// Why the project `id` was not saved, until it is saved again.
    pub(crate) fn refused(&self, id: &str) -> Option<&str> {
        self.refused.get(id).map(String::as_str)
    }

    pub(crate) fn get(&self, id: &str) -> Option<&Project> {
        self.list()?.iter().find(|project| project.id == id)
    }

    /// The project whose main folder `place` is.
    pub fn at(&self, place: &Place) -> Option<&Project> {
        let mut all = self.list()?.iter();
        all.find(|project| main(project, &place.runner) == Some(&place.path))
    }

    /// The clones of `project` on the machine named `runner`. `None` until it
    /// told, or did not.
    pub(crate) fn clones(&self, project: &Project, runner: &str) -> Option<Vec<String>> {
        let (_, clones) = self.clones.get(runner)?;
        let Some(MachineRead::Answered(listing)) = clones.value() else {
            return (!clones.loading()).then(Vec::new);
        };
        let key = project.repository.key();
        let of = |clone: &&FoundClone| clone.remotes.iter().any(|at| at.repository.key() == key);
        let here = listing.clones.iter().filter(of);
        Some(here.map(|clone| clone.path.clone()).collect())
    }

    /// Reads all again that was read before, and the list.
    pub(crate) fn load(&mut self, out: &mut Out) {
        self.sought = false;
        self.list.read(Call::get("/api/projects"), out);
        for (name, (_, clones)) in &mut self.clones {
            clones.read(clones_of(name), out);
        }
        if let Some((place, state)) = &mut self.folder {
            state.read(state_of(place), out);
        }
    }

    /// Looks for repositories on `machines`, which are online.
    pub(crate) fn find(&mut self, machines: &[RunnerLabel], out: &mut Out) {
        if std::mem::replace(&mut self.sought, true) {
            return;
        }
        self.ask = machines.iter().map(|runner| runner.name.clone()).collect();
        for runner in machines {
            self.read_clones(runner, out);
        }
        self.ask_github(out);
    }

    fn ask_github(&mut self, out: &mut Out) {
        if let Some(name) = self.ask.pop_front() {
            let call = Call::get(format!("/api/runners/{name}/repositories"));
            self.github.read(call, out);
        }
    }

    /// Reads the clones on the machine `runner`, unless they were.
    pub(crate) fn read_clones(&mut self, runner: &RunnerLabel, out: &mut Out) {
        let name = &runner.name;
        self.clones.entry(name.clone()).or_insert_with(|| {
            let mut clones = Fetched::default();
            clones.read(clones_of(name), out);
            (runner.clone(), clones)
        });
    }

    /// Reads what git says of the folder at `place`, unless that was read.
    pub(crate) fn read_folder(&mut self, place: Place, out: &mut Out) {
        if self.folder.as_ref().is_none_or(|(at, _)| *at != place) {
            let mut state = Fetched::default();
            state.read(state_of(&place), out);
            self.folder = Some((place, state));
        }
    }

    /// Makes a project of `repository`, with the clone at `place` if any, and
    /// returns its ID.
    pub(crate) fn add(
        &mut self,
        repository: Repository,
        place: Option<Place>,
        out: &mut Out,
    ) -> String {
        let draft = ProjectDraft {
            name: repository.directory().to_owned(),
            repository,
            folders: Vec::new(),
            profile: None,
            needs: Vec::new(),
        };
        let id = ClientDraftId::new().to_string();
        self.save(id.clone(), 0, draft, place, out);
        id
    }

    /// Makes `place` the main folder of the project `id` on its machine.
    pub(crate) fn confirm(&mut self, id: &str, place: Place, out: &mut Out) {
        if let Some(project) = self.get(id).cloned() {
            let draft = ProjectDraft {
                name: project.name,
                repository: project.repository,
                folders: project.folders,
                profile: project.profile,
                needs: project.needs,
            };
            self.save(project.id, project.revision, draft, Some(place), out);
        }
    }

    fn save(
        &mut self,
        id: String,
        revision: u64,
        mut draft: ProjectDraft,
        place: Option<Place>,
        out: &mut Out,
    ) {
        draft
            .folders
            .extend(place.map(|Place { runner, path }| ProjectFolder {
                runner_id: runner.runner_id,
                path,
            }));
        // Nothing in it can fail to become JSON.
        let Ok(body) = serde_json::to_value(&draft) else {
            return;
        };
        let call = Call::put(project_of(&id), revision.to_string(), body);
        self.refused.remove(&id);
        self.saves.push(Save {
            id,
            draft,
            ticket: Some(out.call(call)),
            error: String::new(),
        });
    }

    /// Takes the answer to a call; whether `ticket` was for one.
    pub(crate) fn called(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        out: &mut Out,
    ) -> bool {
        let list = |body: &Body| Some(json::<ProjectList>(body)?.projects);
        let mut clones = self.clones.values_mut();
        let mut saves = self.saves.iter();
        if let Some(at) = saves.position(|save| save.ticket == Some(ticket)) {
            let save = self.saves.remove(at);
            self.saved(save, answer, out);
        } else if self.list.answered(ticket, answer, list) {
            let answered = |save: &mut Save| save.ticket.is_none();
            for save in self.saves.extract_if(.., answered).collect::<Vec<_>>() {
                self.settle(save);
            }
        } else if self.github.answered(ticket, answer, json) {
            if !self.has_github() {
                self.ask_github(out);
            }
        } else if !clones.any(|(_, clones)| clones.answered(ticket, answer, json)) {
            let folder = self.folder.as_mut();
            return folder.is_some_and(|(_, state)| state.answered(ticket, answer, json));
        }
        self.sort();
        true
    }

    fn saved(&mut self, mut save: Save, answer: &Result<Body, NoAnswer>, out: &mut Out) {
        let project = answer.as_ref().ok().and_then(json::<Project>);
        let known = match (project, self.list.value_mut()) {
            (Some(project), Some(list)) => {
                list.retain(|other| other.id != project.id);
                let key = (project.name.to_lowercase(), project.id.as_str());
                let at = list
                    .partition_point(|other| (other.name.to_lowercase(), other.id.as_str()) <= key);
                list.insert(at, project);
                true
            }
            _ => false,
        };
        save.ticket = None;
        save.error = match answer {
            Ok(_) => crate::UNEXPECTED.into(),
            Err(NoAnswer::Outdated(_)) => "it changed meanwhile, so try again".into(),
            Err(error) => reason(&error.to_string(), &project_of(&save.id)).to_owned(),
        };
        // The list tells what the host has now, also when the answer was lost.
        if !known || self.list.loading() {
            self.list.read(Call::get("/api/projects"), out);
        }
        if known {
            self.settle(save);
        } else {
            self.saves.push(save);
        }
    }

    /// Ends a save that was answered: the list has it or it failed.
    fn settle(&mut self, save: Save) {
        let key = save.draft.repository.key();
        let mut all = self.list().unwrap_or_default().iter();
        // Somebody else can have made it, which only does with the same folder.
        let holds = |project: &&Project| {
            let mut folders = save.draft.folders.iter();
            project.repository.key() == key
                && folders.all(|folder| project.folders.contains(folder))
        };
        if let Some(project) = all.find(holds) {
            self.stored.push((save.id, project.id.clone()));
        } else {
            self.refused.insert(save.id, save.error);
        }
    }

    /// The IDs that projects were just saved with, and those they have, once.
    pub(crate) fn stored(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.stored)
    }

    /// Finds again which repositories are no project yet.
    fn sort(&mut self) {
        let projects = self.list().unwrap_or_default().iter();
        let taken: HashSet<_> = projects.map(|project| project.repository.key()).collect();
        let free = |repository: &Repository| !taken.contains(&repository.key());
        let mut found = Vec::new();
        for (runner, clones) in self.clones.values() {
            let Some(MachineRead::Answered(listing)) = clones.value() else {
                continue;
            };
            for clone in &listing.clones {
                let origin = clone.remotes.iter().find(|at| at.name == "origin");
                let remote = origin.or_else(|| clone.remotes.first());
                if let Some(remote) = remote
                    && clone.remotes.iter().all(|at| free(&at.repository))
                {
                    found.push(Found {
                        name: remote.repository.directory().to_owned(),
                        repository: remote.repository.clone(),
                        place: Some(Place {
                            runner: runner.clone(),
                            path: clone.path.clone(),
                        }),
                    });
                }
            }
        }
        if let Some(MachineRead::Answered(GithubListing::Listed { repositories, .. })) =
            self.github.value()
        {
            let new = repositories.iter().filter(|row| free(&row.https));
            found.extend(new.map(|row| Found {
                name: row.name.clone(),
                repository: row.https.clone(),
                place: None,
            }));
        }
        self.found = found;
    }
}

/// The main folder of `project` on the machine `runner`.
pub(crate) fn main<'a>(project: &'a Project, runner: &RunnerLabel) -> Option<&'a String> {
    let mut folders = project.folders.iter();
    let folder = folders.find(|folder| folder.runner_id == runner.runner_id)?;
    Some(&folder.path)
}

fn project_of(id: &str) -> String {
    format!("/api/projects/{id}")
}

fn clones_of(runner: &str) -> Call {
    Call::get(format!("/api/runners/{runner}/clones"))
}

fn state_of(Place { runner, path }: &Place) -> Call {
    let path = path.clone();
    let body = serde_json::to_value(FolderRequest { path });
    let to = format!("/api/runners/{}/folder", runner.name);
    Call::post(to, body.unwrap_or_default())
}

fn json<T: DeserializeOwned>(body: &Body) -> Option<T> {
    T::deserialize(&body.value).ok()
}
