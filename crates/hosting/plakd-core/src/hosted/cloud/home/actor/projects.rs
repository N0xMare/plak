use std::collections::BTreeMap;

use futures_util::future::{join, join_all};
use plakd_wire_types::projects::{
    CloneListing, CloneTarget, FolderRequest, FolderState, GithubListing, MAX_CLONES, MachineRead,
    Project, ProjectDraft, ProjectFolder, ProjectRefusal, ProjectRefusalKind, ProjectsRead,
    Repository,
};
use serde::de::DeserializeOwned;

use super::super::projects::refusal;
use super::super::{NewSession, ProjectSave, SessionPlace};
use super::{HomeActor, HomePlatform, HomeResponse, Result};
use crate::hosted::cloud::runner::{directories::absolute_path, projects};

const fn status(kind: ProjectRefusalKind) -> u16 {
    use ProjectRefusalKind as Kind;
    match kind {
        Kind::Invalid => 400,
        Kind::RepositoryTaken | Kind::FolderTaken | Kind::Full => 409,
        Kind::UnknownMachine
        | Kind::MachineUnavailable
        | Kind::MachineUnsupported
        | Kind::FolderRefused
        | Kind::NotMainFolder
        | Kind::OtherRepository => 422,
    }
}

fn saved(save: &ProjectSave) -> Result<HomeResponse> {
    match save {
        ProjectSave::Saved(project) => HomeResponse::encoded(200, project),
        ProjectSave::Stale => Ok(HomeResponse::empty(412)),
        ProjectSave::Refused(refused) => HomeResponse::encoded(status(refused.error), refused),
    }
}

impl<P: HomePlatform> HomeActor<P> {
    async fn project_read<T: DeserializeOwned>(
        &self,
        name: &str,
        machine: &str,
        read: &ProjectsRead,
    ) -> MachineRead<T> {
        match self.route(name, machine) {
            Some(route) => projects::read(route.host.as_ref(), self.expected(&route), read).await,
            None => MachineRead::Unavailable,
        }
    }

    pub(super) fn list_projects(&self) -> Result<HomeResponse> {
        HomeResponse::encoded(200, &self.run(|tx| tx.projects())?)
    }

    /// Saves a project once each machine has confirmed the folder it is
    /// newly given there.
    pub(super) async fn put_project(
        &self,
        id: &str,
        expected: Option<u64>,
        body: Option<&str>,
    ) -> Result<HomeResponse> {
        let Some(expected) = expected else {
            return Ok(HomeResponse::empty(428));
        };
        let refused = |rule: String| {
            let refused = refusal(ProjectRefusalKind::Invalid, rule);
            HomeResponse::encoded(status(refused.error), &refused)
        };
        let Some(text) = body else {
            return refused("the project is empty or too large".to_owned());
        };
        let draft: ProjectDraft = match serde_json::from_str(text) {
            Ok(draft) => draft,
            Err(error) => return refused(error.to_string()),
        };
        if let Err(rule) = draft.validate() {
            return refused(rule.to_owned());
        }
        let (current, pins) = self.run(|tx| Ok((tx.project(id)?, tx.runner_pins()?)))?;
        if current.as_ref().map_or(0, |project| project.revision) != expected {
            return Ok(HomeResponse::empty(412));
        }
        let machines: BTreeMap<_, _> = pins
            .into_iter()
            .map(|(name, pin)| (pin.machine, name))
            .collect();
        let confirmed = |folder: &ProjectFolder| {
            current.as_ref().is_some_and(|project| {
                project.repository.key() == draft.repository.key()
                    && project.folders.contains(folder)
            })
        };
        let checks = draft
            .folders
            .iter()
            .filter(|folder| !confirmed(folder))
            .map(|folder| {
                let name = machines.get(&folder.runner_id).map(String::as_str);
                self.check_folder(name, &draft.repository, folder)
            });
        if let Some(refused) = join_all(checks).await.into_iter().flatten().next() {
            return saved(&ProjectSave::Refused(refused));
        }
        let save = self.run(|tx| tx.put_project(id, expected, &draft, self.now()))?;
        if matches!(save, ProjectSave::Saved(_)) {
            self.projects_changed()?;
        }
        saved(&save)
    }

    /// Why `folder`, on the runner paired as `name`, is not the main folder
    /// of a clone of `repository` now.
    async fn check_folder(
        &self,
        name: Option<&str>,
        repository: &Repository,
        folder: &ProjectFolder,
    ) -> Option<ProjectRefusal> {
        use ProjectRefusalKind as Kind;
        let path = &folder.path;
        let Some(name) = name else {
            return Some(refusal(
                Kind::UnknownMachine,
                format!("no paired machine has the id `{}`", folder.runner_id),
            ));
        };
        let (kind, message) = match self.main_checkout(name, &folder.runner_id, path).await {
            MachineRead::Answered(state) => {
                if state.path != *path || state.main.as_ref() != Some(path) {
                    (
                        Kind::NotMainFolder,
                        format!("`{path}` on `{name}` is not the main folder of a clone"),
                    )
                } else if state
                    .remotes
                    .iter()
                    .all(|remote| remote.repository.key() != repository.key())
                {
                    (
                        Kind::OtherRepository,
                        format!("`{path}` on `{name}` is a clone of another repository"),
                    )
                } else {
                    return None;
                }
            }
            MachineRead::Refused(kind) => (
                Kind::FolderRefused,
                match git_refusal(&kind) {
                    Some(why) => {
                        format!("`{path}` on `{name}` cannot be a project's folder: {why}")
                    }
                    None => format!("`{name}` does not serve `{path}`: {kind}"),
                },
            ),
            MachineRead::Unsupported => (Kind::MachineUnsupported, outdated(name)),
            MachineRead::Unavailable => (
                Kind::MachineUnavailable,
                format!("`{name}` did not answer, so `{path}` could not be checked"),
            ),
        };
        Some(refusal(kind, message))
    }

    pub(super) fn delete_project(&self, id: &str, expected: Option<u64>) -> Result<HomeResponse> {
        let Some(expected) = expected else {
            return Ok(HomeResponse::empty(428));
        };
        match self.run(|tx| tx.delete_project(id, expected))? {
            None => Ok(HomeResponse::empty(404)),
            Some(ProjectSave::Saved(_)) => {
                self.projects_changed()?;
                Ok(HomeResponse::empty(204))
            }
            Some(save) => saved(&save),
        }
    }

    /// One read of runner `name`, or 404 when none is paired under it.
    async fn machine_read<T: DeserializeOwned + serde::Serialize>(
        &self,
        name: &str,
        read: &ProjectsRead,
        finish: impl FnOnce(&mut T) -> Result<()>,
    ) -> Result<HomeResponse> {
        let Some(pin) = self.run(|tx| tx.runner_pin(name))? else {
            return Ok(HomeResponse::empty(404));
        };
        let mut answer = self.project_read::<T>(name, &pin.machine, read).await;
        if let MachineRead::Answered(answer) = &mut answer {
            finish(answer)?;
        }
        HomeResponse::encoded(200, &answer)
    }

    /// The clones on runner `name`, each with the project it could serve.
    pub(super) async fn runner_clones(&self, name: &str) -> Result<HomeResponse> {
        self.machine_read(name, &ProjectsRead::Clones, |listing: &mut CloneListing| {
            let by_key: BTreeMap<_, _> = self
                .run(|tx| tx.projects())?
                .projects
                .into_iter()
                .map(|project| (project.repository.key(), project.id))
                .collect();
            listing.truncated |= listing.clones.len() > MAX_CLONES;
            listing.clones.truncate(MAX_CLONES);
            for clone in &mut listing.clones {
                clone.project = clone
                    .remotes
                    .iter()
                    .find_map(|remote| by_key.get(&remote.repository.key()).cloned());
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn runner_folder(
        &self,
        name: &str,
        body: Option<&str>,
    ) -> Result<HomeResponse> {
        let Some(FolderRequest { path }) = body
            .and_then(|text| serde_json::from_str::<FolderRequest>(text).ok())
            .filter(|request| absolute_path(&request.path))
        else {
            return Ok(HomeResponse::empty(400));
        };
        self.machine_read(
            name,
            &ProjectsRead::Folder { path },
            |_: &mut FolderState| Ok(()),
        )
        .await
    }

    pub(super) async fn runner_repositories(&self, name: &str) -> Result<HomeResponse> {
        self.machine_read(
            name,
            &ProjectsRead::Repositories,
            |_: &mut GithubListing| Ok(()),
        )
        .await
    }

    /// The checkout that holds `path`, without the state of its files.
    async fn main_checkout(
        &self,
        name: &str,
        machine: &str,
        path: &str,
    ) -> MachineRead<FolderState> {
        let read = ProjectsRead::MainFolder {
            path: path.to_owned(),
        };
        self.project_read(name, machine, &read).await
    }

    /// The main folder of the checkout that holds `path`, when the machine
    /// can say. A folder it refuses is kept as its own: it is no part of the
    /// project whose folder it may lie in.
    pub(super) async fn main_folder(
        &self,
        name: &str,
        machine: &str,
        path: &str,
    ) -> Option<String> {
        match self.main_checkout(name, machine, path).await {
            MachineRead::Answered(state) => state.main.filter(|main| absolute_path(main)),
            MachineRead::Refused(_) => Some(path.to_owned()),
            MachineRead::Unsupported | MachineRead::Unavailable => None,
        }
    }

    /// Where the session `request` asks for goes: the folder it names, or
    /// its project's on that machine, or a new clone of the project.
    pub(super) async fn place(&self, request: &NewSession) -> Result<SessionPlace> {
        let (name, machine) = (&request.runner.name, &request.runner.runner_id);
        let Some(id) = &request.project else {
            let workspace = &request.workspace;
            let (verdict, main) = join(
                self.placement(name, machine, workspace),
                self.main_folder(name, machine, workspace),
            )
            .await;
            return Ok(SessionPlace::folder(workspace, verdict, main));
        };
        let Some(project) = self.run(|tx| tx.project(id))? else {
            return Ok(SessionPlace::Refused(
                "this host has no such project".to_owned(),
            ));
        };
        if let Some(folder) = project
            .folders
            .iter()
            .find(|folder| folder.runner_id == *machine)
        {
            // Another repository may lie there since the folder was saved.
            let check = self.check_folder(Some(name), &project.repository, folder);
            if let Some(refused) = check.await {
                return Ok(SessionPlace::Refused(refused.message));
            }
            let path = &folder.path;
            return Ok(SessionPlace::At {
                verdict: self.placement(name, machine, path).await,
                workspace: path.clone(),
                main: Some(path.clone()),
                project: Some(Box::new(project)),
                clone: false,
            });
        }
        self.clone_place(name, machine, project).await
    }

    async fn clone_place(
        &self,
        name: &str,
        machine: &str,
        project: Project,
    ) -> Result<SessionPlace> {
        let read = ProjectsRead::CloneTarget {
            repository: project.repository.clone(),
        };
        let reason = match self.project_read::<CloneTarget>(name, machine, &read).await {
            MachineRead::Answered(CloneTarget { path, exists: true }) => format!(
                "`{path}` on `{name}` already exists, so `{}` cannot be cloned there; make it \
                 the project's folder on that machine, or move it away",
                project.repository.as_str()
            ),
            MachineRead::Answered(CloneTarget { path, .. }) if absolute_path(&path) => {
                return Ok(SessionPlace::At {
                    workspace: path.clone(),
                    // The folder is there only once the clone is.
                    verdict: crate::hosted::cloud::runner::workspace::WorkspaceVerdict::Unchecked,
                    main: Some(path),
                    project: Some(Box::new(project)),
                    clone: true,
                });
            }
            MachineRead::Refused(kind) => {
                format!("`{name}` has no folder to clone into: {kind}")
            }
            MachineRead::Unsupported => outdated(name),
            MachineRead::Answered(_) | MachineRead::Unavailable => format!(
                "`{name}` did not answer, and the project has no folder there yet; try again \
                 once it is online"
            ),
        };
        Ok(SessionPlace::Refused(reason))
    }
}

/// Why a machine refuses a checkout for its git data, in words.
fn git_refusal(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "linked_git" => {
            "its git data is linked, shared with another clone, or kept in another folder"
        }
        "redirected_git" => "its git configuration names other files or another working folder",
        "unchecked_git" => "its git data is too large to check, or cannot be read",
        "no_checkout" => "git finds no checkout there, or does not trust its owner",
        _ => return None,
    })
}

fn outdated(name: &str) -> String {
    format!("the runner on `{name}` is too old for projects; update plak-runner there")
}
