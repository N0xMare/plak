//! Projects on the real host and runner: what the machine reports of its
//! clones, a session cloned from a local bare repository at its start, and
//! one whose clone fails. `gh` is a script.

use futures_util::{SinkExt as _, StreamExt as _};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::Message;

use super::*;

const PLAK: &str = "00000000-0000-4000-8000-0000000000a1";
const TOOLS: &str = "00000000-0000-4000-8000-0000000000a2";
const REPOSITORIES: &str = r#"[{"full_name":"n0x/plak","private":true,"clone_url":"https://github.com/n0x/plak.git","ssh_url":"git@github.com:n0x/plak.git"}]"#;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.email=e2e@example.test", "-c", "user.name=E2E"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// Fills the runner's root with the bare repositories `remotes/plak.git` and
/// `remotes/tools.git`, and with a clone of the second that has a worktree,
/// is one commit behind and holds an uncommitted file. Returns that clone.
pub(super) fn init(code: &Path) -> PathBuf {
    let remotes = code.join("remotes");
    let seed = code.with_file_name("seed");
    init_git_workspace(&seed);
    fs::create_dir_all(&remotes).unwrap();
    for name in ["plak.git", "tools.git"] {
        let target = remotes.join(name);
        git(
            &seed,
            &["clone", "-q", "--bare", ".", target.to_str().unwrap()],
        );
    }
    let remote = format!("file://{}/tools.git", remotes.display());
    git(code, &["clone", "-q", &remote, "tools"]);
    let tools = code.join("tools");
    git(
        &tools,
        &["worktree", "add", "-q", "-b", "fix", "../tools-fix"],
    );
    git(&seed, &["commit", "-q", "--allow-empty", "-m", "second"]);
    git(&seed, &["push", "-q", &remote, "HEAD"]);
    git(&tools, &["fetch", "-q"]);
    fs::write(tools.join("new.txt"), "uncommitted\n").unwrap();
    tools
}

/// One browser API request, as its status and JSON body.
async fn api(
    stack: &E2eStack,
    method: &str,
    path: &str,
    revision: Option<u64>,
    body: Option<&Value>,
) -> (u16, Value) {
    let config = &stack.host_cfg;
    let bearer = bearer(stack);
    let origin = format!("http://{}", config.listen);
    let tag = revision.map(|revision| format!("\"{revision}\""));
    let mut headers = vec![("authorization", bearer.as_str()), ("origin", &origin)];
    if let Some(tag) = &tag {
        headers.push(("if-match", tag));
    }
    if body.is_some() {
        headers.push(("content-type", "application/json"));
    }
    let body = body.map(Value::to_string);
    let reply = raw_http_request(config.listen, method, path, &headers, body.as_deref()).await;
    let body = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
    (reply.status, body)
}

fn bearer(stack: &E2eStack) -> String {
    let token = stack
        .host_cfg
        .state_dir
        .with_file_name("client-bearer.token");
    format!("Bearer {}", fs::read_to_string(token).unwrap().trim())
}

/// The session list of a client that says `caps`, by session.
async fn listed(stack: &E2eStack, caps: &[&str]) -> BTreeMap<String, Value> {
    let listen = stack.host_cfg.listen;
    let mut request = format!("ws://{listen}/wire").into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert("origin", format!("http://{listen}").parse().unwrap());
    headers.insert("authorization", bearer(stack).parse().unwrap());
    let stream = TcpStream::connect(listen).await.unwrap();
    let (mut socket, _) = tokio_tungstenite::client_async(request, stream)
        .await
        .unwrap();
    for frame in [
        json!({"frame": "hello", "proto": 14, "binary_id": "e2e-raw", "caps": caps}),
        json!({"frame": "request", "id": 1,
            "op": {"op": "list_sessions", "include_archived": true}}),
    ] {
        let frame = Message::Text(frame.to_string().into());
        socket.send(frame).await.unwrap();
    }
    loop {
        let message = tokio::time::timeout(Duration::from_secs(10), socket.next());
        let message = message.await.unwrap().unwrap().unwrap();
        let Ok(text) = message.to_text() else {
            continue;
        };
        let frame: Value = serde_json::from_str(text).unwrap();
        if frame["frame"] == "response" {
            return frame["outcome"]["ok"]["rows"]
                .as_array()
                .unwrap_or_else(|| panic!("no list: {frame}"))
                .iter()
                .map(|row| (row["session"].as_str().unwrap().to_owned(), row.clone()))
                .collect();
        }
    }
}

fn rows(view: &plak_client::session::View) -> Vec<Value> {
    view.rows()
        .map(|row| serde_json::to_value(&row.row).unwrap())
        .collect()
}

/// Runs this test again with a scripted `gh` first in `PATH`, which the
/// runner in the test's own process looks it up in.
fn with_scripted_gh(test: &str) -> bool {
    if std::env::var_os("PLAK_E2E_SCRIPTED_GH").is_some() {
        return false;
    }
    let dir = tempfile::tempdir().unwrap();
    let gh = dir.path().join("gh");
    fs::write(&gh, format!("#!/bin/sh\necho '{REPOSITORIES}'\n")).unwrap();
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::iter::once(dir.path().to_owned()).chain(std::env::split_paths(&path));
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("PATH", std::env::join_paths(path).unwrap())
        .env("PLAK_E2E_SCRIPTED_GH", "1")
        .status()
        .unwrap();
    assert!(status.success());
    true
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_machine_reports_its_clones_and_a_project_is_saved_from_one() {
    if with_scripted_gh(
        "projects::e2e_a_machine_reports_its_clones_and_a_project_is_saved_from_one",
    ) {
        return;
    }
    let settings = e2e_settings_json(&["alice@example.test"]);
    let stack = E2eStack::start_with(WorkspaceInit::Projects, settings).await;
    let tools = stack.workspace.display().to_string();
    let code = stack.workspace.parent().unwrap().display().to_string();
    let remote = format!("file://{code}/remotes/tools.git");

    let (status, projects) = api(&stack, "GET", "/api/projects", None, None).await;
    assert_eq!((status, projects), (200, json!({"projects": []})));
    let (status, found) = api(&stack, "GET", "/api/runners/devbox/clones", None, None).await;
    assert_eq!(status, 200);
    let clone = json!({"path": tools, "remotes": [{"name": "origin", "repository": remote}],
        "checkouts": [{"path": format!("{code}/tools-fix"), "kind": "worktree"}]});
    let clones = json!({"kind": "answered", "answer": {"clones": [clone], "truncated": false}});
    assert_eq!(found, clones);
    let (status, _) = api(&stack, "GET", "/api/runners/nobody/clones", None, None).await;
    assert_eq!(status, 404);

    let (status, state) = api(
        &stack,
        "POST",
        "/api/runners/devbox/folder",
        None,
        Some(&json!({"path": tools})),
    )
    .await;
    assert_eq!(status, 200, "{state}");
    let state = &state["answer"];
    assert_eq!(state["uncommitted"], 1, "{state}");
    assert_eq!(
        state["branch"],
        git(&stack.workspace, &["branch", "--show-current"])
    );
    assert_eq!(
        (&state["remote"]["behind"], &state["remote"]["ahead"]),
        (&json!(1), &json!(0))
    );
    let (_, outside) = api(
        &stack,
        "POST",
        "/api/runners/devbox/folder",
        None,
        Some(&json!({"path": "/etc"})),
    )
    .await;
    assert_eq!(
        outside,
        json!({"kind": "refused", "answer": "outside_roots"})
    );

    let (status, github) = api(
        &stack,
        "GET",
        "/api/runners/devbox/repositories",
        None,
        None,
    )
    .await;
    assert_eq!(status, 200);
    let listing = json!({"kind": "listed", "truncated": false, "repositories": [{
        "name": "n0x/plak", "private": true, "https": "https://github.com/n0x/plak.git",
        "ssh": "git@github.com:n0x/plak.git"}]});
    assert_eq!(github, json!({"kind": "answered", "answer": listing}));

    // The machine confirms the folder before it is stored.
    let machine = os_machine_id();
    let draft = |repository: &str, path: &str| {
        json!({"name": "Tools", "repository": repository, "needs": ["linux"],
            "folders": [{"runner_id": machine, "path": path}]})
    };
    let project = format!("/api/projects/{TOOLS}");
    let plak = format!("file://{code}/remotes/plak.git");
    for (draft, reason) in [
        (draft(&plak, &tools), "other_repository"),
        (
            draft(&remote, &format!("{code}/tools-fix")),
            "not_main_folder",
        ),
        (draft(&remote, &code), "not_main_folder"),
        (draft(&remote, "/etc"), "folder_refused"),
    ] {
        let (status, refused) = api(&stack, "PUT", &project, Some(0), Some(&draft)).await;
        assert_eq!(
            (status, &refused["error"]),
            (422, &json!(reason)),
            "{refused}"
        );
    }
    let mut saved = draft(&remote, &tools);
    let (status, _) = api(&stack, "PUT", &project, None, Some(&saved)).await;
    assert_eq!(status, 428);
    let (status, stored) = api(&stack, "PUT", &project, Some(0), Some(&saved)).await;
    assert_eq!((status, &stored["revision"]), (200, &json!(1)), "{stored}");
    let (_, found) = api(&stack, "GET", "/api/runners/devbox/clones", None, None).await;
    assert_eq!(found["answer"]["clones"][0]["project"], TOOLS);
    saved["name"] = json!("Toolbox");
    let (status, _) = api(&stack, "PUT", &project, Some(0), Some(&saved)).await;
    assert_eq!(status, 412);
    let (status, _) = api(&stack, "PUT", &project, Some(1), Some(&saved)).await;
    assert_eq!(status, 200);

    // A session started from any folder is the project's through its folder,
    // and an older client sees the row it knows.
    let mut conn = Connection::open(&stack.client_host, "e2e-client")
        .await
        .unwrap();
    let runner = conn.runner("devbox").await.unwrap();
    let (session, _) = conn
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner,
            workspace: format!("{code}/tools-fix"),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap();
    let own = json!({"id": TOOLS, "name": "Toolbox"});
    assert_eq!(
        listed(&stack, &["projects"]).await[&session]["project"],
        own
    );
    assert_eq!(listed(&stack, &[]).await[&session].get("project"), None);

    // Removing the project touches no file and leaves the session.
    let (status, _) = api(&stack, "DELETE", &project, Some(1), None).await;
    assert_eq!(status, 412);
    let (status, _) = api(&stack, "DELETE", &project, Some(2), None).await;
    assert_eq!(status, 204);
    assert!(stack.workspace.join("new.txt").is_file());
    assert_eq!(
        listed(&stack, &["projects"]).await[&session].get("project"),
        None
    );
    stack.shutdown().await;
}

/// Stores a project of `repository` without a folder.
async fn unplaced(stack: &E2eStack, id: &str, repository: &str) {
    let draft = json!({"name": "Plak", "repository": repository});
    let path = format!("/api/projects/{id}");
    let (status, stored) = api(stack, "PUT", &path, Some(0), Some(&draft)).await;
    assert_eq!(status, 200, "{stored}");
}

/// Asks for a session of `project` on `devbox`.
async fn ask(
    conn: &mut Connection,
    project: &str,
) -> Result<plak_client::Answer, plak_client::Error> {
    let runner = conn.runner("devbox").await?;
    let new = wire::Op::NewProjectSession {
        runner,
        project: project.to_owned(),
        profile: None,
        template: None,
        model: None,
        request_id: uuid::Uuid::new_v4().to_string(),
        accounts: Vec::new(),
    };
    conn.call(new).await
}

/// Starts a session of `project` on `devbox` and attaches it.
async fn start(
    stack: &E2eStack,
    project: &str,
) -> (Connection, plak_client::session::View, String) {
    let mut conn = Connection::open(&stack.client_host, "e2e-client")
        .await
        .unwrap();
    let created = ask(&mut conn, project).await.unwrap();
    let plak_client::Answer::Wire(wire::Answer::Created { session, node, .. }) = created else {
        panic!("not created: {created:?}");
    };
    let view = conn.attach(&node).await.unwrap();
    (conn, view, session)
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// The files of trees and lines the host stores.
fn stored(stack: &E2eStack) -> usize {
    ["trees", "lines"]
        .iter()
        .filter_map(|kind| fs::read_dir(stack.host_cfg.state_dir.join(kind)).ok())
        .map(Iterator::count)
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_session_clones_its_projects_repository_first() {
    let settings = e2e_settings_json(&["alice@example.test"]);
    let stack = E2eStack::start_with(WorkspaceInit::Projects, settings).await;
    let code = stack.workspace.parent().unwrap().to_owned();
    let remote = format!("file://{}/remotes/plak.git", code.display());
    let own = json!({"id": PLAK, "name": "Plak"});
    unplaced(&stack, PLAK, &remote).await;

    let (mut conn, mut view, session) = start(&stack, PLAK).await;
    assert_eq!(
        listed(&stack, &["projects"]).await[&session]["project"],
        own
    );
    let answer = run_prompt_and_settle(&mut conn, &mut view, "hello").await;
    assert_eq!(answer, "echo hello");
    let rows = rows(&view);
    assert_eq!(rows[0]["name"], "clone_repository", "{rows:?}");
    assert_eq!(
        (&rows[0]["state"], &rows[0]["subject"]),
        (&json!("done"), &json!(remote))
    );
    assert_eq!(rows[1]["kind"], "user", "{rows:?}");
    let clone = code.join("plak");
    assert!(clone.join("README.md").is_file());
    assert_eq!(git(&clone, &["remote", "get-url", "origin"]), remote);

    // The clone is the project's folder there from now on, and the next
    // session starts in it without another.
    let (_, projects) = api(&stack, "GET", "/api/projects", None, None).await;
    let folder = json!([{"runner_id": os_machine_id(), "path": clone}]);
    assert_eq!(projects["projects"][0]["folders"], folder);
    assert_eq!(projects["projects"][0]["revision"], 2);
    let (mut conn, mut view, next) = start(&stack, PLAK).await;
    let row = listed(&stack, &["projects"]).await[&next].clone();
    assert_eq!((&row["project"], &row["workspace"]), (&own, &json!(clone)));
    run_prompt_and_settle(&mut conn, &mut view, "again").await;
    assert_eq!(self::rows(&view)[0]["kind"], "user");
    assert_eq!(names(&code), ["plak", "remotes", "tools", "tools-fix"]);
    stack.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_failed_clone_says_why_and_leaves_nothing() {
    let settings = e2e_settings_json(&["alice@example.test"]);
    let stack = E2eStack::start_with(WorkspaceInit::Projects, settings).await;
    let code = stack.workspace.parent().unwrap().to_owned();
    // git repeats this setting, which it cannot read, in its error.
    let remote = code.join("remotes/plak.git");
    let setting = "https://user:it's_private@example.test/remote";
    git(&remote, &["config", "uploadpack.allowFilter", setting]);
    unplaced(&stack, PLAK, &format!("file://{}", remote.display())).await;
    // The folder a clone would go to is taken by something else.
    unplaced(&stack, TOOLS, "https://example.test/other/tools.git").await;

    let (mut conn, mut view, session) = start(&stack, PLAK).await;
    while rows(&view)[0]["state"] == "running" {
        let frame = tokio::time::timeout(Duration::from_secs(10), conn.next());
        view.apply(&frame.await.unwrap().unwrap());
    }
    let rows = rows(&view);
    assert_eq!(rows[0]["name"], "clone_repository", "{rows:?}");
    assert_eq!(rows[0]["state"], "failed");
    let detail = rows[0]["detail"].as_str().unwrap();
    let expected = format!(
        "file://{} could not be cloned: git failed; run `git clone` there to see why",
        remote.display()
    );
    assert_eq!(detail, expected);
    assert_eq!(names(&code), ["remotes", "tools", "tools-fix"]);
    let (_, projects) = api(&stack, "GET", "/api/projects", None, None).await;
    assert_eq!(projects["projects"][0]["folders"], json!([]));

    conn.call(wire::Op::DeleteSession {
        session: session.clone(),
        abandon_children: false,
        abandon_jobs: false,
    })
    .await
    .unwrap();
    wait_until(
        Duration::from_secs(15),
        "the deleted session's files",
        || stored(&stack) == 0,
    )
    .await;

    let refused = format!("{:?}", ask(&mut conn, TOOLS).await);
    assert!(refused.contains("already exists"), "{refused}");
    assert_eq!(stored(&stack), 0);
    stack.shutdown().await;
}

/// The machine is asked again each time a project's folder is used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_projects_folder_is_its_repositorys_main_folder_whenever_it_is_used() {
    let settings = e2e_settings_json(&["alice@example.test"]);
    let mut stack = E2eStack::start_with(WorkspaceInit::Projects, settings).await;
    let code = stack.workspace.parent().unwrap().to_owned();
    let remote = format!("file://{}/remotes/tools.git", code.display());
    let path = format!("/api/projects/{TOOLS}");
    let draft = |folder: &Path| {
        json!({"name": "Tools", "repository": remote,
            "folders": [{"runner_id": os_machine_id(), "path": folder}]})
    };
    let fake = code.join("fake");
    fs::create_dir_all(fake.join(".git")).unwrap();
    let config = format!("[remote \"origin\"]\n\turl = {remote}\n");
    fs::write(fake.join(".git/config"), config).unwrap();
    let (status, refused) = api(&stack, "PUT", &path, Some(0), Some(&draft(&fake))).await;
    assert_eq!(
        (status, &refused["error"]),
        (422, &json!("not_main_folder"))
    );
    let tools = draft(&stack.workspace);
    let (status, stored) = api(&stack, "PUT", &path, Some(0), Some(&tools)).await;
    assert_eq!(status, 200, "{stored}");

    // One whose git works on a sibling is refused to a project, says why, and
    // is no part of the project it lies in.
    git(&stack.workspace, &["clone", "-q", &remote, "led"]);
    let led = stack.workspace.join("led");
    git(&led, &["config", "core.worktree", fake.to_str().unwrap()]);
    let mut moved = draft(&led);
    moved["name"] = json!("Moved");
    let (status, refused) = api(&stack, "PUT", &path, Some(1), Some(&moved)).await;
    assert_eq!((status, &refused["error"]), (422, &json!("folder_refused")));
    let why = refused["message"].as_str().unwrap();
    assert!(why.contains("another working folder"), "{why}");
    let asked = json!({"path": led});
    let (_, state) = api(
        &stack,
        "POST",
        "/api/runners/devbox/folder",
        None,
        Some(&asked),
    )
    .await;
    assert_eq!(
        state,
        json!({"kind": "refused", "answer": "redirected_git"})
    );

    // A second clone inside the project's folder is a repository of its own.
    git(&stack.workspace, &["clone", "-q", &remote, "second"]);
    let mut conn = Connection::open(&stack.client_host, "e2e-client")
        .await
        .unwrap();
    let runner = conn.runner("devbox").await.unwrap();
    for inner in ["second", "led"] {
        let (session, _) = conn
            .create(NewSession {
                request_id: uuid::Uuid::new_v4().to_string(),
                runner: runner.clone(),
                workspace: stack.workspace.join(inner).display().to_string(),
                profile: None,
                template: Some("coder".to_owned()),
                model: None,
                accounts: Vec::new(),
            })
            .await
            .unwrap();
        let rows = listed(&stack, &["projects"]).await;
        assert_eq!(rows[&session].get("project"), None, "{inner}");
    }

    // A saved folder that git works elsewhere for starts nothing.
    let worktree = ["config", "core.worktree", fake.to_str().unwrap()];
    git(&stack.workspace, &worktree);
    let refused = format!("{:?}", ask(&mut conn, TOOLS).await);
    assert!(refused.contains("another working folder"), "{refused}");
    let own = format!("--git-dir={}/.git", stack.workspace.display());
    git(&code, &[&own, "config", "--unset", "core.worktree"]);

    // Another repository lies in the project's folder now.
    fs::rename(&stack.workspace, code.join("moved")).unwrap();
    let plak = format!("file://{}/remotes/plak.git", code.display());
    git(&code, &["clone", "-q", &plak, "tools"]);
    let refused = format!("{:?}", ask(&mut conn, TOOLS).await);
    assert!(
        refused.contains("a clone of another repository"),
        "{refused}"
    );
    assert_eq!(listed(&stack, &[]).await.len(), 2);
    assert_eq!(
        git(&stack.workspace, &["remote", "get-url", "origin"]),
        plak
    );

    // Back in place it starts, unless the machine cannot say so.
    fs::rename(&stack.workspace, code.join("other")).unwrap();
    fs::rename(code.join("moved"), &stack.workspace).unwrap();
    assert!(matches!(
        ask(&mut conn, TOOLS).await.unwrap(),
        plak_client::Answer::Wire(wire::Answer::Created { .. })
    ));
    stack.runner.take().unwrap().stop();
    let refused = format!("{:?}", ask(&mut conn, TOOLS).await);
    assert!(refused.contains("did not answer"), "{refused}");
    assert_eq!(listed(&stack, &[]).await.len(), 3);
    stack.shutdown().await;
}
