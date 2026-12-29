use plakd_wire_types::CompositionSelection;
use plakd_wire_types::projects::{ProjectDraft, ProjectRefusalKind, Repository};
use plakd_wire_types::wire::RunnerLabel;
use rusqlite::Connection;
use serde_json::{Value, json};

use super::super::tests::{pin, settings};
use super::super::{
    ForkSession, Home, IngressIdentity, NewSession, PairingChange, PairingProof, RowFields,
    SessionCreation, SessionPlace,
};
use super::*;
use crate::hosted::cloud::sql::{Database as _, NativeDatabase, NativeTransaction};
use crate::hosted::cloud::tree::{CreateTree, TreeRequest};
use crate::hosted::cloud::{Receipt, Settlement, Stream};

const PLAK: &str = "00000000-0000-4000-8000-0000000000a1";
const RUNE: &str = "00000000-0000-4000-8000-0000000000a2";
const TREE: &str = "00000000-0000-4000-8000-0000000000b1";
const FORK: &str = "00000000-0000-4000-8000-0000000000b2";
const REQUEST: &str = "00000000-0000-4000-8000-0000000000c1";
const FORK_REQUEST: &str = "00000000-0000-4000-8000-0000000000c2";
const PLAK_URL: &str = "https://github.com/n0xmare/plak";

type Tx<'a, 'b> = HomeTransaction<'a, NativeTransaction<'b>>;

struct Fixture(NativeDatabase, Home);

impl Fixture {
    fn new() -> Self {
        let db = NativeDatabase::hosted(Connection::open_in_memory().unwrap());
        let home = Home::open(&db, "home-id", 0).unwrap();
        let fixture = Self(db, home);
        fixture.run(|tx| {
            let mut document = settings(&["browser"]);
            let mut careful = document.default_profile.clone();
            careful.display_name = Some("Careful".into());
            // Unlike the default, which a session would be named after.
            careful.root_composition = Some(CompositionSelection::CodeModeJs);
            document.profiles.insert("careful".into(), careful);
            tx.put_settings(0, &document)?;
            tx.apply_pairing_proof(
                PairingChange::Pair("remote"),
                None,
                &PairingProof::Bound(pin()),
            )
        });
        fixture
    }

    fn run<T>(&self, run: impl FnOnce(Tx<'_, '_>) -> Result<T>) -> T {
        self.0.transaction(|tx| run(self.1.bind(tx)?)).unwrap()
    }
}

fn draft(name: &str, repository: &str, folders: &[(&str, &str)]) -> ProjectDraft {
    ProjectDraft {
        name: name.into(),
        repository: Repository::parse(repository).unwrap(),
        folders: folders
            .iter()
            .map(|(runner_id, path)| ProjectFolder {
                runner_id: (*runner_id).into(),
                path: (*path).into(),
            })
            .collect(),
        profile: None,
        needs: vec!["macos".into()],
    }
}

fn put(tx: &Tx<'_, '_>, id: &str, expected: u64, draft: &ProjectDraft) -> Project {
    match tx.put_project(id, expected, draft, 7_000).unwrap() {
        ProjectSave::Saved(project) => *project,
        other => panic!("not saved: {other:?}"),
    }
}

fn refused(save: ProjectSave) -> ProjectRefusalKind {
    match save {
        ProjectSave::Refused(refused) => refused.error,
        other => panic!("not refused: {other:?}"),
    }
}

/// A Tree's directory row for a session at `workspace` on `machine`.
fn row(
    tree: &str,
    revision: u64,
    machine: &str,
    workspace: &str,
    cloned: bool,
) -> DirectoryProjection {
    DirectoryProjection {
        proto: 1,
        stream: Stream {
            src: format!("tree:{tree}"),
            dst: "home".into(),
        },
        revision,
        body: Some(json!({
            "session": tree, "workspace": workspace, "cloned": cloned,
            "runner": {"name": "remote", "runner_id": machine},
        })),
    }
}

/// The project each row names for a connection that asked for them.
fn named(tx: &Tx<'_, '_>) -> Vec<(String, Value)> {
    let fields = RowFields {
        projects: true,
        ..RowFields::default()
    };
    tx.directory_rows(None, fields)
        .unwrap()
        .into_iter()
        .map(|row| {
            let body = row.body.unwrap();
            (
                body["session"].as_str().unwrap().to_owned(),
                body["project"]["id"].clone(),
            )
        })
        .collect()
}

fn start(project: Option<&str>) -> NewSession {
    NewSession {
        request_id: REQUEST.into(),
        runner: RunnerLabel {
            name: "remote".into(),
            runner_id: pin().machine,
        },
        workspace: if project.is_some() { "" } else { "/work/plak" }.into(),
        profile: None,
        template: None,
        model: None,
        accounts: Vec::new(),
        project: project.map(str::to_owned),
    }
}

fn place(project: &Project, workspace: &str, clone: bool) -> SessionPlace {
    SessionPlace::At {
        workspace: workspace.into(),
        verdict: WorkspaceVerdict::Unchecked,
        main: Some(workspace.into()),
        project: Some(Box::new(project.clone())),
        clone,
    }
}

fn create(tx: &Tx<'_, '_>, request: &NewSession, place: &SessionPlace) -> SessionCreation {
    let browser = IngressIdentity {
        principal: "browser".into(),
        exp: 3,
    };
    tx.new_session(&browser, request, place, TREE, TREE, 0)
        .unwrap()
}

fn sent(tx: &Tx<'_, '_>) -> CreateTree {
    let envelope = tx
        .protocol()
        .pending(&format!("tree:{TREE}"), 1)
        .unwrap()
        .remove(0);
    match serde_json::from_value(envelope.body).unwrap() {
        TreeRequest::CreateTree(create) => *create,
        other => panic!("not a create: {other:?}"),
    }
}

#[test]
fn a_project_is_edited_under_its_revision_and_survives_a_reopen() {
    let fixture = Fixture::new();
    let edited = fixture.run(|tx| {
        assert_eq!(tx.projects()?.projects, []);
        let mut plak = draft("Plak", PLAK_URL, &[("machine", "/work/plak")]);
        // Nothing is created under a revision, or over another device's edit.
        assert_eq!(tx.put_project(PLAK, 1, &plak, 1)?, ProjectSave::Stale);
        let first = put(&tx, PLAK, 0, &plak);
        assert_eq!((first.revision, first.created_at), (1, 7_000));
        assert_eq!(tx.put_project(PLAK, 0, &plak, 1)?, ProjectSave::Stale);
        plak.profile = Some("careful".into());
        plak.folders.push(ProjectFolder {
            runner_id: "laptop".into(),
            path: "/srv/plak".into(),
        });
        let edited = put(&tx, PLAK, 1, &plak);
        assert_eq!((edited.revision, edited.folders.len()), (2, 2));
        assert_eq!(tx.put_project(PLAK, 1, &plak, 1)?, ProjectSave::Stale);
        put(
            &tx,
            RUNE,
            0,
            &draft("a rune", "git@example.com:n0x/rune.git", &[]),
        );
        Ok(edited)
    });
    let Fixture(db, _) = fixture;
    let home = Home::open(&db, "ignored", 8_000).unwrap();
    let reopened = Fixture(db, home);
    reopened.run(|tx| {
        let stored = tx.projects()?.projects;
        let names: Vec<_> = stored.iter().map(|project| project.name.as_str()).collect();
        assert_eq!(names, ["a rune", "Plak"]);
        assert_eq!(stored[1], edited);
        assert_eq!(tx.delete_project(PLAK, 1)?, Some(ProjectSave::Stale));
        assert!(matches!(
            tx.delete_project(PLAK, 2)?,
            Some(ProjectSave::Saved(_))
        ));
        assert_eq!(tx.delete_project(PLAK, 2)?, None);
        assert_eq!(tx.projects()?.projects.len(), 1);
        Ok(())
    });
}

#[test]
fn projects_share_no_repository_and_no_folder() {
    Fixture::new().run(|tx| {
        put(
            &tx,
            PLAK,
            0,
            &draft("Plak", PLAK_URL, &[("machine", "/work/plak")]),
        );
        // The same repository over SSH, in GitHub's folded spelling.
        let ssh = draft("Copy", "git@github.com:N0xMare/Plak.git", &[]);
        assert_eq!(
            refused(tx.put_project(RUNE, 0, &ssh, 1)?),
            ProjectRefusalKind::RepositoryTaken
        );
        let mut rune = draft(
            "Rune",
            "https://github.com/n0xmare/rune",
            &[("machine", "/work/plak")],
        );
        assert_eq!(
            refused(tx.put_project(RUNE, 0, &rune, 1)?),
            ProjectRefusalKind::FolderTaken
        );
        // The same path on another machine is another folder.
        rune.folders[0].runner_id = "laptop".into();
        put(&tx, RUNE, 0, &rune);
        rune.needs = vec!["NVIDIA GPU".into()];
        assert_eq!(
            refused(tx.put_project(RUNE, 1, &rune, 1)?),
            ProjectRefusalKind::Invalid
        );
        Ok(())
    });
}

#[test]
fn a_session_belongs_to_the_project_whose_folder_holds_its_checkout() {
    Fixture::new().run(|tx| {
        put(
            &tx,
            PLAK,
            0,
            &draft("Plak", PLAK_URL, &[("machine", "/work/plak")]),
        );
        let inner = draft(
            "Inner",
            "https://example.com/inner",
            &[("machine", "/work/plak/vendor/inner")],
        );
        put(&tx, RUNE, 0, &inner);
        for (tree, machine, workspace) in [
            ("at", "machine", "/work/plak"),
            ("below", "machine", "/work/plak/crates"),
            ("beside", "machine", "/work/plak-2"),
            ("elsewhere", "laptop", "/work/plak"),
            ("innermost", "machine", "/work/plak/vendor/inner/src"),
            ("linked", "machine", "/work/trees/fix"),
        ] {
            tx.project_directory(&row(tree, 1, machine, workspace, false))?;
        }
        // The runner said which main folder this worktree belongs to, and
        // that this clone inside the project's folder has its own.
        tx.keep_folder("linked", "/work/plak", None)?;
        tx.project_directory(&row("nested", 1, "machine", "/work/plak/second/src", false))?;
        tx.keep_folder("nested", "/work/plak/second", None)?;
        let own = |tree: &str, project: Value| (tree.to_owned(), project);
        assert_eq!(
            named(&tx),
            [
                own("at", json!(PLAK)),
                own("below", json!(PLAK)),
                own("beside", Value::Null),
                own("elsewhere", Value::Null),
                own("innermost", json!(RUNE)),
                own("linked", json!(PLAK)),
                own("nested", Value::Null),
            ]
        );
        // Nothing is added for a client that did not ask.
        assert!(
            tx.directory()?
                .iter()
                .all(|row| row.body.as_ref().unwrap().get("project").is_none())
        );
        // A folder a project no longer has names it no longer.
        let mut moved = inner.clone();
        moved.folders[0].path = "/work/trees".into();
        put(&tx, RUNE, 1, &moved);
        assert_eq!(named(&tx)[4], own("innermost", json!(PLAK)));
        tx.delete_project(PLAK, 1)?;
        assert_eq!(named(&tx)[0], own("at", Value::Null));
        // Nor does one stored anew under the id of a removed project.
        put(&tx, PLAK, 0, &draft("Plak", PLAK_URL, &[]));
        assert_eq!(named(&tx)[0], own("at", Value::Null));
        tx.delete_project(PLAK, 1)?;
        // The folder is free for another.
        moved.folders[0].path = "/work/plak".into();
        put(&tx, RUNE, 2, &moved);
        assert_eq!(named(&tx)[0], own("at", json!(RUNE)));
        assert_eq!(tx.projects()?.projects.len(), 1);
        Ok(())
    });
}

/// A row is made without reading a project it does not name, so its cost does
/// not grow with their number.
#[test]
fn a_session_row_reads_no_other_project() {
    Fixture::new().run(|tx| {
        let plak = draft("Plak", PLAK_URL, &[("machine", "/work/plak")]);
        put(&tx, PLAK, 0, &plak);
        tx.project_directory(&row("at", 1, "machine", "/work/plak/src/", false))?;
        tx.project_directory(&row("elsewhere", 1, "machine", "/work/other", false))?;
        tx.object.sql().run(
            "INSERT INTO home_project VALUES(?1,'r','unreadable')",
            &[Text(RUNE)],
        )?;
        assert!(tx.projects().is_err());
        assert_eq!(
            named(&tx),
            [
                ("at".to_owned(), json!(PLAK)),
                ("elsewhere".to_owned(), Value::Null)
            ]
        );
        Ok(())
    });
}

#[test]
fn a_project_session_starts_in_its_folder_with_the_projects_profile() {
    let fixture = Fixture::new();
    fixture.run(|tx| {
        let mut plak = draft("Plak", PLAK_URL, &[("machine", "/work/plak")]);
        plak.profile = Some("careful".into());
        let project = put(&tx, PLAK, 0, &plak);
        let request = start(Some(PLAK));
        let at = place(&project, "/work/plak", false);
        // One changed since the runner was asked would start elsewhere.
        let mut stale = project.clone();
        stale.revision = 9;
        assert!(matches!(
            create(&tx, &request, &place(&stale, "/work/plak", false)),
            SessionCreation::Refused { message: Some(message), .. } if message.contains("changed")
        ));
        let pending = create(&tx, &request, &at);
        assert_eq!(
            pending,
            SessionCreation::Pending {
                tree_id: TREE.into()
            }
        );
        let sent = sent(&tx);
        assert_eq!(sent.runner.workspace_root.to_str(), Some("/work/plak"));
        assert_eq!(sent.profile.name.as_deref(), Some("careful"));
        assert_eq!(sent.profile.composition, CompositionSelection::CodeModeJs);
        assert_eq!(sent.clone, None);
        // The retried action answers its session, whatever became of the
        // project; the id under another project is refused.
        tx.delete_project(PLAK, 1)?;
        let gone = SessionPlace::Refused("gone".into());
        assert_eq!(create(&tx, &request, &gone), pending);
        assert_eq!(
            create(&tx, &start(Some(RUNE)), &gone),
            SessionCreation::REFUSED
        );
        Ok(())
    });
    // An explicit template wins over the project's profile.
    Fixture::new().run(|tx| {
        let mut plak = draft("Plak", PLAK_URL, &[("machine", "/work/plak")]);
        plak.profile = Some("careful".into());
        let project = put(&tx, PLAK, 0, &plak);
        let mut request = start(Some(PLAK));
        request.template = Some("coder".into());
        create(&tx, &request, &place(&project, "/work/plak", false));
        assert_eq!(sent(&tx).profile.name.as_deref(), Some("coder"));
        Ok(())
    });
}

#[test]
fn a_finished_clone_becomes_the_projects_folder_on_that_machine() {
    Fixture::new().run(|tx| {
        let project = put(&tx, PLAK, 0, &draft("Plak", PLAK_URL, &[]));
        create(
            &tx,
            &start(Some(PLAK)),
            &place(&project, "/work/plak", true),
        );
        assert_eq!(sent(&tx).clone, Some(project.repository.clone()));
        let own = [(TREE.to_owned(), json!(PLAK))];

        // While it is cloned the session is the project's, the folder is not.
        let cloning = row(TREE, 1, "machine", "/work/plak", false);
        tx.project_directory(&cloning)?;
        assert!(!tx.settle_clone(&cloning, 8_000)?);
        assert_eq!(named(&tx), own);
        assert_eq!(tx.projects()?.projects, std::slice::from_ref(&project));

        let cloned = row(TREE, 2, "machine", "/work/plak", true);
        tx.project_directory(&cloned)?;
        assert!(tx.settle_clone(&cloned, 8_000)?);
        let stored = tx.projects()?.projects.remove(0);
        assert_eq!((stored.revision, stored.updated_at), (2, 8_000));
        assert_eq!(
            stored.folders,
            draft("", PLAK_URL, &[("machine", "/work/plak")]).folders
        );
        assert_eq!(named(&tx), own);
        // The same row again, after the user removed the folder, adds nothing.
        put(&tx, PLAK, 2, &draft("Plak", PLAK_URL, &[]));
        assert!(!tx.settle_clone(&cloned, 9_000)?);
        assert_eq!(named(&tx)[0].1, Value::Null);
        Ok(())
    });
}

#[test]
fn a_clone_adds_a_machine_beside_the_one_that_has_the_project() {
    Fixture::new().run(|tx| {
        let laptop = draft("Plak", PLAK_URL, &[("laptop", "/home/me/plak")]);
        let project = put(&tx, PLAK, 0, &laptop);
        let at = place(&project, "/work/plak", true);
        create(&tx, &start(Some(PLAK)), &at);
        let cloned = row(TREE, 1, "machine", "/work/plak", true);
        tx.project_directory(&cloned)?;
        assert!(tx.settle_clone(&cloned, 8_000)?);
        let both = [("laptop", "/home/me/plak"), ("machine", "/work/plak")];
        let stored = tx.projects()?.projects.remove(0);
        assert_eq!(stored.folders, draft("", PLAK_URL, &both).folders);
        tx.project_directory(&row(FORK, 1, "laptop", "/home/me/plak", false))?;
        assert!(named(&tx).iter().all(|(_, project)| project == PLAK));
        Ok(())
    });
}

/// What is being cloned is the repository the session was started for.
#[test]
fn a_clone_under_way_never_becomes_the_folder_of_another_repository() {
    let started = |change: &dyn Fn(&Tx<'_, '_>)| {
        Fixture::new().run(|tx| {
            let project = put(&tx, PLAK, 0, &draft("Plak", PLAK_URL, &[]));
            let at = place(&project, "/work/plak", true);
            create(&tx, &start(Some(PLAK)), &at);
            change(&tx);
            let before = tx.projects()?;
            let cloned = row(TREE, 2, "machine", "/work/plak", true);
            tx.project_directory(&cloned)?;
            let settled = tx.settle_clone(&cloned, 8_000)?;
            assert_eq!(settled, tx.projects()? != before);
            Ok((settled, named(&tx).remove(0).1))
        })
    };
    let own = |settled| (settled, json!(PLAK));
    // A new name, or another address of the same repository, changes nothing.
    let renamed = draft("Plakous", "git@github.com:n0xmare/plak.git", &[]);
    assert_eq!(started(&|tx| drop(put(tx, PLAK, 1, &renamed))), own(true));
    let rune = draft("Rune", "https://example.com/rune", &[]);
    let nobody = (false, Value::Null);
    assert_eq!(started(&|tx| drop(put(tx, PLAK, 1, &rune))), nobody);
    assert_eq!(
        started(&|tx| {
            tx.delete_project(PLAK, 1).unwrap();
            put(tx, PLAK, 0, &rune);
        }),
        nobody
    );
}

#[test]
fn a_fork_keeps_its_sources_folder_and_a_refused_session_leaves_none() {
    let fixture = Fixture::new();
    let kept = |tx: &Tx<'_, '_>| {
        let mut kept = Vec::new();
        tx.object
            .sql()
            .visit(
                "SELECT tree,main FROM home_session_folder ORDER BY tree",
                &[],
                |row| {
                    kept.push((row.text(0)?.to_owned(), row.text(1)?.to_owned()));
                    Ok(())
                },
            )
            .unwrap();
        kept
    };
    let main = |tree: &str| (tree.to_owned(), "/work/plak".to_owned());
    fixture.run(|tx| {
        let linked = SessionPlace::folder(
            "/work/trees/fix",
            WorkspaceVerdict::Valid,
            Some("/work/plak".into()),
        );
        create(&tx, &start(None), &linked);
        let source = sent(&tx);
        tx.project_directory(&row(TREE, 1, "machine", "/work/trees/fix", false))?;
        let browser = IngressIdentity {
            principal: "browser".into(),
            exp: 3,
        };
        let fork: ForkSession = serde_json::from_value(json!({
            "request_id": FORK_REQUEST, "tree_id": TREE,
            "source": {"source_line": REQUEST, "source_head": "h", "settings_revision": 1,
                "profile": source.profile, "runner": source.runner},
            "history_digest": "ab".repeat(32),
        }))?;
        let forked = tx.fork(&browser, &fork, FORK, FORK, 0)?;
        assert_eq!(
            forked,
            SessionCreation::Pending {
                tree_id: FORK.into()
            }
        );
        assert_eq!(kept(&tx), [main(TREE), main(FORK)]);
        let refused = Receipt {
            proto: 1,
            admitted_revision: 1,
            stream: Stream {
                src: "home".into(),
                dst: format!("tree:{FORK}"),
            },
            seq: 1,
            msg_id: FORK_REQUEST.into(),
            settlement: Settlement::Applied(
                json!({"kind": "refused", "code": "capacity", "message": "full"}),
            ),
        };
        tx.settle_delivery(&refused, 1)?;
        assert_eq!(kept(&tx), [main(TREE)]);
        Ok(())
    });
}
