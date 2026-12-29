//! What a real runner reports of its machine, read as the Machines page
//! reads it, and the `list_machines` tool as agents call it.

use plakd_wire_types::machines::{Machine as Row, Machines, Process};

use super::*;

const LIMIT: Duration = Duration::from_secs(30);
/// Longer than one live period and shorter than two.
const PERIOD_MS: std::ops::RangeInclusive<u64> = 1_500..=3_500;

/// The scripted turns that call the tool, and one command that runs until
/// the file `done` appears.
pub(super) fn script(prompt: &str, calls: &[&Value], output: Option<String>) -> Option<ScriptStep> {
    let call = |name: &str, args: Value| ScriptStep::ToolCall {
        text: None,
        name: name.to_owned(),
        args,
    };
    let last = calls.last().and_then(|call| call["name"].as_str());
    Some(match (prompt, last) {
        ("machines" | "survey the machines", None) => call("list_machines", json!({})),
        ("machines in a cell", None) => ScriptStep::CustomToolCall {
            text: None,
            name: "exec".to_owned(),
            input: "const seen = await tools.list_machines({});\ntext(`cell saw ${seen.machines[0].machine}, online ${seen.machines[0].online}`);".to_owned(),
        },
        ("machines through a child", None) => call(
            "spawn_agent",
            json!({ "template": "helper", "prompt": "survey the machines" }),
        ),
        ("machines through a child", Some("spawn_agent")) => call("wait_agents", json!({})),
        ("machines at work", None) => call(
            "bash",
            json!({ "command": "for i in $(seq 1500); do [ -e done ] && break; sleep 0.02; done" }),
        ),
        (prompt, Some(_)) if prompt.contains("machines") => ScriptStep::Text(output?),
        _ => return None,
    })
}

async fn one(stack: &E2eStack) -> Row {
    let body = routes::get(&stack.client_host, "/api/machines/devbox")
        .await
        .unwrap();
    serde_json::from_value(body).unwrap()
}

/// Asks as an open view does until `found` answers.
async fn until<T>(stack: &E2eStack, what: &str, mut found: impl FnMut(Row) -> Option<T>) -> T {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(value) = found(one(stack).await) {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

impl E2eStack {
    fn presence(&self) -> plakd_native::runner_link::RunnerPresenceInfo {
        let link = self.host.as_ref().unwrap().runner_link().unwrap();
        let machine = sha256_hex(os_machine_id().as_bytes());
        link.runner_presence("local", &machine, &self.home_id)
    }

    async fn session(&self, conn: &mut Connection, template: &str) -> wire::NodeAddress {
        let runner = conn.runner("devbox").await.unwrap();
        conn.create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner,
            workspace: self.workspace.display().to_string(),
            profile: None,
            template: Some(template.to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap()
        .1
    }
}

/// An open view gets a reading every two seconds, over one channel however
/// many views ask, and the runner stops when the last one is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_readings_are_live_only_while_someone_asks() {
    let stack = E2eStack::start().await;
    // The runner reports once a minute by itself: its first report is there
    // without anybody asking, and asking for sessions or status changes
    // nothing.
    wait_until(LIMIT, "the first minute report", || {
        stack
            .presence()
            .load
            .is_some_and(|load| load.readings.is_some())
    })
    .await;
    routes::get(&stack.client_host, "/api/runners/status")
        .await
        .unwrap();
    assert_eq!(stack.presence().channels, 0);

    let list: Machines = serde_json::from_value(
        routes::get(&stack.client_host, "/api/machines")
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(list.machines.len(), 1);
    assert_eq!(list.machines[0].name, "devbox");
    assert_eq!(list.machines[0].online, Some(true));
    assert!(!list.machines[0].live, "nobody watched before");
    let readings = list.machines[0].readings.as_ref().unwrap();
    assert!(readings.memory_total.unwrap() > 0);
    assert!(readings.system.threads.unwrap() > 0);

    let mut taken = Vec::new();
    until(&stack, "five live readings", |row| {
        if let Some(readings) = row.readings.filter(|_| row.live)
            && taken.last() != Some(&readings.sampled_at)
        {
            assert!(row.detail.is_some());
            taken.push(readings.sampled_at);
        }
        assert!(stack.presence().channels <= 1);
        (taken.len() == 5).then_some(())
    })
    .await;
    for pair in taken.windows(2) {
        assert!(PERIOD_MS.contains(&(pair[1] - pair[0])), "{taken:?}");
    }

    // The channel is what keeps the runner at it.
    wait_until(LIMIT, "the watch to end", || stack.presence().channels == 0).await;
    let row = one(&stack).await;
    assert!(!row.live && row.detail.is_none());
    stack.shutdown().await;
}

/// A command an agent runs is listed with its session; a process nobody in
/// Plak started never shows its arguments.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_process_names_the_session_that_runs_it() {
    let stack = E2eStack::start().await;
    let other = tokio::process::Command::new("bash")
        .args([
            "-c",
            "i=0; while [ $i -lt 50000000 ]; do i=$((i+1)); done",
            "--token=not-for-the-page",
        ])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut conn = Connection::open(&stack.client_host, "e2e-machines")
        .await
        .unwrap();
    let node = stack.session(&mut conn, "coder").await;
    let mut view = conn.attach(&node).await.unwrap();
    let sent = conn
        .submit(&mut view, Mode::Prompt, "machines at work".into(), vec![])
        .await
        .unwrap();
    let mine = |row: &Row, of: &dyn Fn(&&Process) -> bool| {
        let detail = row.detail.as_ref()?;
        detail.processes.iter().flatten().find(of).cloned()
    };
    let (row, process) = until(&stack, "the session's process", |row| {
        let process = mine(&row, &|process| {
            process
                .plak
                .as_ref()
                .is_some_and(|plak| plak.session.is_some())
        })?;
        Some((row, process))
    })
    .await;
    let plak = process.plak.unwrap();
    assert_eq!(plak.agent.as_deref(), Some("root"));
    assert!(plak.command.starts_with("for i in"), "{plak:?}");
    let sessions = routes::get(&stack.client_host, "/api/machines")
        .await
        .unwrap();
    assert_eq!(sessions["machines"][0]["working_sessions"], 1);
    assert_eq!(row.working_sessions, 1);
    // A command a call waits for counts for the machine. The runner status
    // still counts background jobs alone.
    assert_eq!(row.readings.unwrap().jobs, Some(1));
    let load = stack.presence().load.unwrap();
    assert_eq!(load.jobs, Some(0));

    let pid = other.id().unwrap();
    let seen = until(&stack, "the other process", |row| {
        let seen = mine(&row, &|process| process.pid == pid)?;
        let text = serde_json::to_string(&row).unwrap();
        assert!(!text.contains("not-for-the-page"), "{text}");
        Some(seen)
    })
    .await;
    assert_eq!((seen.name.as_str(), &seen.plak), ("bash", &None));

    fs::write(stack.workspace.join("done"), "").unwrap();
    conn.wait(
        &mut view,
        Some((sent, Until::Ended)),
        Some(Instant::now() + LIMIT),
        &mut |_| {},
    )
    .await
    .unwrap();
    stack.shutdown().await;
}

/// A root, a child and a cell all see the machine through `list_machines`,
/// and reading it keeps nothing live.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_every_agent_can_list_the_machines() {
    let stack = E2eStack::start_with(
        WorkspaceInit::Git,
        subagents_settings_json(&["alice@example.test"], false),
    )
    .await;
    wait_until(LIMIT, "the first minute report", || {
        stack
            .presence()
            .load
            .is_some_and(|load| load.readings.is_some())
    })
    .await;
    let mut conn = Connection::open(&stack.client_host, "e2e-machines")
        .await
        .unwrap();
    let node = stack.session(&mut conn, "coder").await;
    let mut view = conn.attach(&node).await.unwrap();
    let answer = run_prompt_and_settle(&mut conn, &mut view, "machines").await;
    let answer: Value = serde_json::from_str(&answer).unwrap();
    let seen: Value = serde_json::from_str(answer["result"].as_str().unwrap()).unwrap();
    let machine = &seen["machines"][0];
    assert_eq!(machine["machine"], "devbox", "{seen}");
    assert_eq!(machine["online"], true);
    assert_eq!(machine["working_sessions"], 1);
    assert!(machine["memory_free_gib"].as_f64().unwrap() > 0.0, "{seen}");
    // The first second of a busy machine is too little to judge it by.
    assert_eq!(machine["state"].is_string(), machine["reason"].is_string());

    let answer = run_prompt_and_settle(&mut conn, &mut view, "machines through a child").await;
    assert!(
        answer.contains("devbox") && answer.contains("memory_free_gib"),
        "{answer}"
    );
    let page = routes::get(&stack.client_host, "/api/machines")
        .await
        .unwrap();
    assert_eq!(
        page["machines"][0]["live"], false,
        "the tool watches nothing"
    );
    stack.shutdown().await;

    let stack = E2eStack::start_with(
        WorkspaceInit::Git,
        code_mode_settings_json(&["alice@example.test"]),
    )
    .await;
    let mut conn = Connection::open(&stack.client_host, "e2e-machines")
        .await
        .unwrap();
    let node = stack.session(&mut conn, "coder-js").await;
    let mut view = conn.attach(&node).await.unwrap();
    let answer = run_prompt_and_settle(&mut conn, &mut view, "machines in a cell").await;
    assert!(answer.contains("cell saw devbox, online true"), "{answer}");
    stack.shutdown().await;
}
