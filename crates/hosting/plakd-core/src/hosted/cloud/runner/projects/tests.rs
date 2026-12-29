use plakd_wire_types::projects::{CloneTarget, FolderState, GithubListing};
use plakous::runner::protocol::{Refusal, RequestClass, RunnerFrame};
use serde_json::{Value, json};

use super::super::directories::tests::{FakeRunner, Host, expected, result};
use super::*;

const PROJECTS: &str = capabilities::WORKSPACE_PROJECTS;

async fn ask_for<T: DeserializeOwned>(
    runner: Option<&std::rc::Rc<FakeRunner>>,
    read: &ProjectsRead,
) -> MachineRead<T> {
    let host = Host(runner.cloned());
    tokio::task::LocalSet::new()
        .run_until(super::read(&host, expected(), read))
        .await
}

fn folder() -> ProjectsRead {
    ProjectsRead::MainFolder {
        path: "/work/plak/crates".into(),
    }
}

#[tokio::test(start_paused = true)]
async fn a_read_is_one_unkeyed_request_and_its_answer_is_passed_on() {
    let state = json!({"path": "/work/plak/crates", "main": "/work/plak", "remotes": []});
    let runner = FakeRunner::new(&[PROJECTS], result(json!({"Ok": state})));
    let main: MachineRead<FolderState> = ask_for(Some(&runner), &folder()).await;
    assert_eq!(
        main,
        MachineRead::Answered(serde_json::from_value(state).unwrap())
    );
    let requests = runner.requests.take();
    let [request] = requests.as_slice() else {
        panic!("expected one request, got {requests:?}");
    };
    assert_eq!(request.class, RequestClass::BuildRead);
    assert_eq!(request.owner, None);
    assert_eq!(request.operation.verb, "workspace.projects");
    let sent: ProjectsRead = serde_json::from_value(request.operation.payload.clone()).unwrap();
    assert_eq!(sent, folder());

    let refused = json!({"Err": {"kind": "outside_roots", "path": "/etc"}});
    let runner = FakeRunner::new(&[PROJECTS], result(refused));
    let main: MachineRead<FolderState> = ask_for(Some(&runner), &folder()).await;
    assert_eq!(main, MachineRead::Refused("outside_roots".into()));
}

#[tokio::test(start_paused = true)]
async fn an_older_runner_is_named_as_one_and_is_sent_nothing() {
    let old = FakeRunner::new(
        &["workspace-verbs", capabilities::WORKSPACE_DIRECTORIES],
        |_| panic!("no request is sent"),
    );
    let main: MachineRead<FolderState> = ask_for(Some(&old), &folder()).await;
    assert_eq!(main, MachineRead::Unsupported);
    // One that advertises the reads and then refuses the verb is older too.
    let refusing = FakeRunner::new(&[PROJECTS], |request| {
        Some(RunnerFrame::Refused {
            request_id: Some(request.request_id.clone()),
            refusal: Refusal::Unsupported {
                what: "verb".into(),
            },
        })
    });
    let main: MachineRead<FolderState> = ask_for(Some(&refusing), &folder()).await;
    assert_eq!(main, MachineRead::Unsupported);
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_silent_or_malformed_runner_is_unavailable() {
    let read = ProjectsRead::Repositories;
    let none: MachineRead<GithubListing> = ask_for(None, &read).await;
    assert_eq!(none, MachineRead::Unavailable);
    let silent = FakeRunner::new(&[PROJECTS], |_| None);
    let none: MachineRead<GithubListing> = ask_for(Some(&silent), &read).await;
    assert_eq!(none, MachineRead::Unavailable);
    for malformed in [
        Value::Null,
        json!({"path": "/work/plak", "exists": false}),
        json!({"Ok": {"path": 7}}),
        json!({"Err": {"kind": "Not A Kind"}}),
    ] {
        let runner = FakeRunner::new(&[PROJECTS], result(malformed.clone()));
        let answer: MachineRead<CloneTarget> = ask_for(Some(&runner), &read).await;
        assert_eq!(answer, MachineRead::Unavailable, "{malformed}");
    }
}
