//! Projects Home stores (schema revision 7): a repository and its main
//! folder on each machine.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use plakd_wire_types::projects::{
    MAX_FOLDERS, MAX_PROJECTS, Project, ProjectDraft, ProjectFolder, ProjectList, ProjectRefusal,
    ProjectRefusalKind, SessionProject,
};
use serde_json::Value;

use super::super::runner::workspace::WorkspaceVerdict;
use super::super::sql::Bind::{Null, Text};
use super::super::sql::Sql;
use super::super::{Error, Result};
use super::{DirectoryProjection, HomeTransaction};

/// The tables schema revision 7 adds. `home_project` keeps each project's
/// document, one per repository, and under a [`folder_key`] the id of the
/// project that has that folder, so a session's project is found by its
/// folder. Both are in one table because the build that first read revision
/// 7 admits no other. `home_session_folder` keeps the main folder of a
/// session's checkout, as its runner reported it, and the project it is
/// being cloned for until the clone is there.
pub(super) const V7_SCHEMA: &[(&str, &str)] = &[
    (
        "home_project",
        "CREATE TABLE home_project(id TEXT PRIMARY KEY, repository TEXT NOT NULL UNIQUE,
         document TEXT NOT NULL) WITHOUT ROWID",
    ),
    (
        "home_session_folder",
        "CREATE TABLE home_session_folder(tree TEXT PRIMARY KEY, main TEXT NOT NULL,
         cloning TEXT) WITHOUT ROWID",
    ),
];

/// Where the folder rows of `home_project` start: after every project, whose
/// id is a UUID.
const FOLDERS: &str = "folder:";

/// The key of the folder `path` on `machine`, both as its runner spells them.
fn folder_key(machine: &str, path: &str) -> String {
    format!("{FOLDERS}{machine}:{path}")
}

/// The keys one statement looks up. A path is at most 4 KiB, so they fit in
/// one bound value.
const KEYS: usize = 256;

/// What may name the project of the session of a directory `row`, first to
/// last.
fn keys(row: &Value, kept: Option<&SessionFolder>) -> Vec<String> {
    if let Some(cloning) = kept.and_then(|kept| kept.cloning.as_ref()) {
        return vec![cloning.clone()];
    }
    let Some(machine) = row["runner"]["runner_id"].as_str() else {
        return Vec::new();
    };
    // The runner said where the checkout's main folder is, and only that one
    // is the project's: a clone inside it is a repository of its own.
    if let Some(kept) = kept {
        return vec![folder_key(machine, &kept.main)];
    }
    let Some(at) = row["workspace"].as_str() else {
        return Vec::new();
    };
    // Rebuilt from its parts: a client may have named the workspace with a
    // slash at its end.
    let at: PathBuf = Path::new(at).components().collect();
    at.ancestors()
        .filter_map(Path::to_str)
        .map(|folder| folder_key(machine, folder))
        .collect()
}

/// What became of one change to a project.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProjectSave {
    /// The stored project as it now is.
    Saved(Box<Project>),
    /// The expected revision is not the stored one; nothing changed.
    Stale,
    /// The change breaks a rule; nothing changed.
    Refused(ProjectRefusal),
}

/// Where Home's reads place a new session on its runner.
#[derive(Clone, Debug)]
pub enum SessionPlace {
    /// In this folder.
    At {
        /// The session's workspace.
        workspace: String,
        /// The runner's verdict on it.
        verdict: WorkspaceVerdict,
        /// The main folder of the checkout it lies in, when the runner said.
        main: Option<String>,
        /// The project a project session starts in, as it was read.
        project: Option<Box<Project>>,
        /// Whether the project's repository is cloned there first.
        clone: bool,
    },
    /// Nowhere, for this reason.
    Refused(String),
}

impl SessionPlace {
    /// A folder the client named, under the runner's `verdict`.
    #[must_use]
    pub fn folder(workspace: &str, verdict: WorkspaceVerdict, main: Option<String>) -> Self {
        Self::At {
            workspace: workspace.to_owned(),
            verdict,
            main,
            project: None,
            clone: false,
        }
    }
}

/// What Home keeps about the folder of one session.
pub(super) struct SessionFolder {
    /// The main folder of its checkout.
    pub(super) main: String,
    /// The project it is being cloned for.
    pub(super) cloning: Option<String>,
}

/// A refused save, with a sentence for the user.
pub(super) fn refusal(error: ProjectRefusalKind, message: impl Into<String>) -> ProjectRefusal {
    ProjectRefusal {
        error,
        message: message.into(),
    }
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Adds to each directory row the project its session belongs to: the one
    /// it is being cloned for, else the one whose folder on the session's
    /// machine is its checkout's main folder. Without that folder it is the
    /// one whose folder most closely holds the session's.
    /// The cost follows the rows and the depth of their folders, whatever
    /// number of projects there is.
    pub(super) fn name_projects(&self, rows: &mut [(Value, Option<SessionFolder>)]) -> Result<()> {
        let keys: Vec<_> = rows
            .iter()
            .map(|(row, kept)| keys(row, kept.as_ref()))
            .collect();
        let distinct: BTreeSet<_> = keys.iter().flatten().collect();
        let distinct: Vec<_> = distinct.into_iter().collect();
        let mut named = BTreeMap::new();
        for keys in distinct.chunks(KEYS) {
            self.object.sql().visit(
                "SELECT k.value,p.id,json_extract(p.document,'$.name') FROM json_each(?1) k
                 CROSS JOIN home_project f ON f.id=k.value
                 CROSS JOIN home_project p ON p.id=iif(f.id<?2,f.id,f.document)",
                &[Text(&serde_json::to_string(keys)?), Text(FOLDERS)],
                |row| {
                    let project = SessionProject {
                        id: row.text(1)?.to_owned(),
                        name: row.text(2)?.to_owned(),
                    };
                    named.insert(row.text(0)?.to_owned(), project);
                    Ok(())
                },
            )?;
        }
        for ((row, _), keys) in rows.iter_mut().zip(&keys) {
            if let Some(project) = keys.iter().find_map(|key| named.get(key))
                && let Some(row) = row.as_object_mut()
            {
                row.insert("project".to_owned(), serde_json::to_value(project)?);
            }
        }
        Ok(())
    }

    /// Every project, by name.
    pub fn projects(&self) -> Result<ProjectList> {
        let mut projects: Vec<Project> = Vec::new();
        self.object.sql().visit(
            "SELECT document FROM home_project WHERE id<?1",
            &[Text(FOLDERS)],
            |row| {
                let project = serde_json::from_str(row.text(0)?);
                projects.push(project.map_err(|_| super::super::sql::Error::Shape)?);
                Ok(())
            },
        )?;
        projects.sort_by(|left, right| {
            let folded = |project: &Project| (project.name.to_lowercase(), project.id.clone());
            folded(left).cmp(&folded(right))
        });
        Ok(ProjectList { projects })
    }

    /// The project `id`.
    pub(super) fn project(&self, id: &str) -> Result<Option<Project>> {
        let document = self.object.sql().optional(
            "SELECT document FROM home_project WHERE id=?1",
            &[Text(id)],
            |row| Ok(row.text(0)?.to_owned()),
        )?;
        Ok(document
            .map(|document| serde_json::from_str(&document))
            .transpose()?)
    }

    /// Replaces the project `id` with `draft` if its revision is still
    /// `expected`, which is 0 for one that does not exist. The caller has
    /// asked each machine about a folder that is new.
    pub fn put_project(
        &self,
        id: &str,
        expected: u64,
        draft: &ProjectDraft,
        now: i64,
    ) -> Result<ProjectSave> {
        use ProjectRefusalKind as Kind;
        let refused = |kind, message: &str| Ok(ProjectSave::Refused(refusal(kind, message)));
        let projects = self.projects()?.projects;
        let current = projects.iter().find(|project| project.id == id);
        if current.map_or(0, |project| project.revision) != expected {
            return Ok(ProjectSave::Stale);
        }
        if let Err(rule) = draft.validate() {
            return refused(Kind::Invalid, rule);
        }
        for other in projects.iter().filter(|project| project.id != id) {
            if other.repository.key() == draft.repository.key() {
                return refused(
                    Kind::RepositoryTaken,
                    &format!("`{}` already has this repository", other.name),
                );
            }
            if let Some(folder) = other
                .folders
                .iter()
                .find(|folder| draft.folders.contains(folder))
            {
                return refused(
                    Kind::FolderTaken,
                    &format!("`{}` already has the folder `{}`", other.name, folder.path),
                );
            }
        }
        if current.is_none() && projects.len() >= MAX_PROJECTS {
            return refused(
                Kind::Full,
                &format!("this host stores at most {MAX_PROJECTS} projects"),
            );
        }
        let now = now.max(0).unsigned_abs();
        let project = Project {
            id: id.to_owned(),
            revision: expected.checked_add(1).ok_or(Error::CounterExhausted)?,
            name: draft.name.clone(),
            repository: draft.repository.clone(),
            folders: draft.folders.clone(),
            profile: draft.profile.clone(),
            needs: draft.needs.clone(),
            created_at: current.map_or(now, |project| project.created_at),
            updated_at: now,
        };
        let before = current.map_or(&[][..], |project| &project.folders);
        if current.is_some_and(|project| project.repository.key() != draft.repository.key()) {
            self.drop_clones(id)?;
        }
        self.write_project(&project, before)?;
        Ok(ProjectSave::Saved(Box::new(project)))
    }

    /// Writes `project` and its folder rows, in place of those of the
    /// folders it had `before`.
    fn write_project(&self, project: &Project, before: &[ProjectFolder]) -> Result<()> {
        self.forget_folders(before)?;
        let write = |id: &str, repository: &str, document: &str| {
            self.object.sql().run(
                "INSERT INTO home_project VALUES(?1,?2,?3)
                 ON CONFLICT(id) DO UPDATE SET repository=excluded.repository,document=excluded.document",
                &[Text(id), Text(repository), Text(document)],
            )
        };
        write(
            &project.id,
            &project.repository.key(),
            &serde_json::to_string(project)?,
        )?;
        for folder in &project.folders {
            let key = folder_key(&folder.runner_id, &folder.path);
            write(&key, &key, &project.id)?;
        }
        Ok(())
    }

    fn forget_folders(&self, folders: &[ProjectFolder]) -> Result<()> {
        for folder in folders {
            let key = folder_key(&folder.runner_id, &folder.path);
            self.object
                .sql()
                .run("DELETE FROM home_project WHERE id=?1", &[Text(&key)])?;
        }
        Ok(())
    }

    /// Forgets the project `id`, or answers whether its revision was not
    /// `expected`. No file on any machine is touched.
    pub fn delete_project(&self, id: &str, expected: u64) -> Result<Option<ProjectSave>> {
        let Some(project) = self.project(id)? else {
            return Ok(None);
        };
        if project.revision != expected {
            return Ok(Some(ProjectSave::Stale));
        }
        self.object
            .sql()
            .run("DELETE FROM home_project WHERE id=?1", &[Text(id)])?;
        self.forget_folders(&project.folders)?;
        self.drop_clones(id)?;
        Ok(Some(ProjectSave::Saved(Box::new(project))))
    }

    /// Parts the clones under way from the project `id`: what they clone is
    /// not its repository any more.
    fn drop_clones(&self, id: &str) -> Result<()> {
        self.object.sql().run(
            "UPDATE home_session_folder SET cloning=NULL WHERE cloning=?1",
            &[Text(id)],
        )?;
        Ok(())
    }

    /// Keeps the main folder of a new session's checkout and, while its
    /// repository is being cloned there, the project it is cloned for.
    pub(super) fn keep_folder(&self, tree: &str, main: &str, cloning: Option<&str>) -> Result<()> {
        self.object.sql().run(
            "INSERT INTO home_session_folder VALUES(?1,?2,?3) ON CONFLICT(tree) DO NOTHING",
            &[Text(tree), Text(main), cloning.map_or(Null, Text)],
        )?;
        Ok(())
    }

    /// A fork runs in its source's folder.
    pub(super) fn copy_folder(&self, source: &str, tree: &str) -> Result<()> {
        self.object.sql().run(
            "INSERT INTO home_session_folder SELECT ?2,main,cloning FROM home_session_folder
             WHERE tree=?1",
            &[Text(source), Text(tree)],
        )?;
        Ok(())
    }

    /// Makes a finished clone its project's folder on that machine, unless
    /// the project has one there by now or another project has this one.
    /// Answers whether a project changed.
    pub(super) fn settle_clone(&self, frame: &DirectoryProjection, now: i64) -> Result<bool> {
        let Some(row) = frame.body.as_ref().filter(|row| row["cloned"] == true) else {
            return Ok(false);
        };
        let tree = frame.stream.src.strip_prefix("tree:").unwrap_or_default();
        let sql = self.object.sql();
        let Some((main, cloning)) = sql.optional(
            "SELECT main,cloning FROM home_session_folder WHERE tree=?1 AND cloning IS NOT NULL",
            &[Text(tree)],
            |row| Ok((row.text(0)?.to_owned(), row.text(1)?.to_owned())),
        )?
        else {
            return Ok(false);
        };
        sql.run(
            "UPDATE home_session_folder SET cloning=NULL WHERE tree=?1",
            &[Text(tree)],
        )?;
        let Some(machine) = row["runner"]["runner_id"].as_str() else {
            return Ok(false);
        };
        let folder = ProjectFolder {
            runner_id: machine.to_owned(),
            path: main,
        };
        let projects = self.projects()?.projects;
        if projects
            .iter()
            .any(|project| project.folders.contains(&folder))
        {
            return Ok(false);
        }
        let Some(mut project) = projects
            .into_iter()
            .find(|project| project.id == cloning)
            .filter(|project| {
                project.folders.len() < MAX_FOLDERS
                    && project
                        .folders
                        .iter()
                        .all(|folder| folder.runner_id != machine)
            })
        else {
            return Ok(false);
        };
        project.folders.push(folder);
        project.revision = project
            .revision
            .checked_add(1)
            .ok_or(Error::CounterExhausted)?;
        project.updated_at = now.max(0).unsigned_abs();
        self.write_project(&project, &[])?;
        Ok(true)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
