use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::task::{Poll, Waker};

use plakous::model::CancellationToken;
use plakous::runner::protocol::frame::{self, FrameReader};
use plakous::runner::protocol::{Hello, LineOwner, VersionTriple, WireError};
use plakous::tools::runner::{ServeFailure, serve};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, OperationContext,
};
use sha2::{Digest as _, Sha256};

use super::super::{RunnerChannel, RunnerPin};
use super::*;
use crate::hosted::cloud::line::actor::{HostError, LocalFuture};

type Answer = dyn Fn(&Request) -> Option<RunnerFrame>;

/// A runner that answers the handshake, each request with `answer` and the
/// line table with `lines`.
struct FakeRunner {
    capabilities: Vec<String>,
    answer: Box<Answer>,
    lines: Vec<LineStatus>,
    requests: RefCell<Vec<Request>>,
    reader: RefCell<FrameReader>,
    started: Cell<bool>,
    inbox: RefCell<VecDeque<Vec<u8>>>,
    waker: RefCell<Option<Waker>>,
    closed: Cell<bool>,
}

impl FakeRunner {
    fn new(
        capabilities: &[&str],
        lines: Vec<LineStatus>,
        answer: impl Fn(&Request) -> Option<RunnerFrame> + 'static,
    ) -> Rc<Self> {
        Rc::new(Self {
            capabilities: capabilities.iter().map(|&name| name.to_owned()).collect(),
            answer: Box::new(answer),
            lines,
            requests: RefCell::default(),
            reader: RefCell::new(FrameReader::new()),
            started: Cell::new(false),
            inbox: RefCell::default(),
            waker: RefCell::default(),
            closed: Cell::new(false),
        })
    }

    fn reply(&self, frame: &RunnerFrame) {
        self.inbox
            .borrow_mut()
            .push_back(frame::encode(frame).unwrap());
        if let Some(waker) = self.waker.borrow_mut().take() {
            waker.wake();
        }
    }
}

impl RunnerChannel for FakeRunner {
    fn send(&self, bytes: Vec<u8>) -> Result<(), HostError> {
        let mut bytes = bytes.as_slice();
        if !self.started.replace(true) {
            bytes = &bytes[1..];
            self.reply(&RunnerFrame::Hello(Hello {
                version: VersionTriple::current("runner-rev", "debug"),
                binary_id: None,
                runner_id: "runner-a".into(),
                instance: "runner-instance".into(),
                boot_id: "boot".into(),
                machine_id: Some("machine-a".into()),
                descriptor: json!({}),
                capabilities: self.capabilities.clone(),
                path: None,
                home: None,
                job_bound: 4,
            }));
        }
        self.reader.borrow_mut().push(bytes);
        while let Some(body) = self.reader.borrow_mut().next_frame().unwrap() {
            match frame::decode(&body).unwrap() {
                HostFrame::Bind(_) => {}
                HostFrame::Lines { request_id } => self.reply(&RunnerFrame::Lines {
                    request_id,
                    lines: self.lines.clone(),
                }),
                HostFrame::Request(request) => {
                    if let Some(answer) = (self.answer)(&request) {
                        self.reply(&answer);
                    }
                    self.requests.borrow_mut().push(request);
                }
                other => panic!("unexpected host frame {other:?}"),
            }
        }
        Ok(())
    }

    fn recv(&self) -> LocalFuture<'_, Option<Vec<u8>>> {
        Box::pin(std::future::poll_fn(move |context| {
            if let Some(bytes) = self.inbox.borrow_mut().pop_front() {
                return Poll::Ready(Some(bytes));
            }
            if self.closed.get() {
                return Poll::Ready(None);
            }
            *self.waker.borrow_mut() = Some(context.waker().clone());
            Poll::Pending
        }))
    }

    fn close(&self) {
        self.closed.set(true);
        if let Some(waker) = self.waker.borrow_mut().take() {
            waker.wake();
        }
    }
}

struct Host(Rc<FakeRunner>);

impl RunnerHost for Host {
    fn open(&self) -> LocalFuture<'_, Result<Rc<dyn RunnerChannel>, HostError>> {
        let runner = Rc::clone(&self.0);
        Box::pin(async move { Ok(runner as Rc<dyn RunnerChannel>) })
    }

    fn spawn(&self, task: LocalFuture<'static, ()>) {
        tokio::task::spawn_local(task);
    }

    fn sleep(&self, ms: u64) -> LocalFuture<'static, ()> {
        Box::pin(tokio::time::sleep(std::time::Duration::from_millis(ms)))
    }

    fn nonce(&self) -> String {
        "nonce".into()
    }
}

fn expected() -> Expected {
    Expected {
        home: "home-1".into(),
        instance: "home:read".into(),
        version: VersionTriple::current("rev", "release"),
        machine: hex(&Sha256::digest(b"machine-a")),
        pin: Some(RunnerPin {
            runner_id: "runner-a".into(),
            machine_id: "machine-a".into(),
        }),
    }
}

const VERBS: &str = capabilities::WORKSPACE_VERBS;

async fn run(
    runner: &Rc<FakeRunner>,
    placement: &Placement,
    read: &SessionRead,
) -> Result<Value, Failure> {
    let host = Host(Rc::clone(runner));
    tokio::task::LocalSet::new()
        .run_until(super::read(&host, expected(), placement, read))
        .await
}

fn parse(route: &str, body: Value) -> Result<SessionRead, Failure> {
    SessionRead::parse(SessionRoute::parse(route).unwrap(), &body.to_string())
}

/// A runner that must not be asked anything.
fn silent() -> Rc<FakeRunner> {
    FakeRunner::new(&[VERBS], Vec::new(), |request| {
        panic!("nothing is sent for a refused read: {request:?}")
    })
}

/// Sends `read` through this end, answers the request it built with the real
/// runner decoder over `environment`, and returns the request and the answer
/// this end passes on.
async fn through_runner(
    environment: &ExecutionEnvironment,
    placement: &Placement,
    read: &SessionRead,
) -> (Request, Result<Value, Failure>) {
    let probe = FakeRunner::new(&[VERBS], Vec::new(), |request| {
        Some(RunnerFrame::Refused {
            request_id: Some(request.request_id.clone()),
            refusal: Refusal::Unsupported {
                what: "probe".into(),
            },
        })
    });
    assert_eq!(
        run(&probe, placement, read).await,
        Err(Failure::Unsupported)
    );
    let request = probe.requests.borrow()[0].clone();
    let served = serve(
        environment,
        &request.operation.verb,
        request.operation.payload.clone(),
        OperationContext::new(CancellationToken::new()),
    )
    .await;
    let runner = FakeRunner::new(&[VERBS], Vec::new(), move |request| {
        let request_id = request.request_id.clone();
        Some(match &served {
            Ok(payload) => RunnerFrame::Result {
                request_id,
                payload: payload.clone(),
            },
            Err(ServeFailure::Backend {
                error,
                proven_no_effect,
            }) => RunnerFrame::Error {
                request_id,
                error: WireError {
                    error: error.clone(),
                    proven_no_effect: *proven_no_effect,
                },
            },
            Err(ServeFailure::Unsupported) => panic!("the runner does not serve {request:?}"),
        })
    });
    (request, run(&runner, placement, read).await)
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A committed repository with one modified, one untracked and one
/// multi-page file, and the session placement on it.
fn workspace() -> (tempfile::TempDir, ExecutionEnvironment, Placement) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    git(&root, &["init", "-q"]);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn one() {}\n").unwrap();
    std::fs::write(root.join("README.md"), "needle here\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);
    std::fs::write(root.join("src/lib.rs"), "fn one() {}\nfn two() {}\n").unwrap();
    std::fs::write(root.join("notes.txt"), "a needle too\n").unwrap();
    std::fs::write(root.join("big.bin"), vec![7_u8; 300_000]).unwrap();
    let scope =
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000041".parse().unwrap());
    let environment =
        ExecutionEnvironment::host(scope, &root, ".", ExecutionEnvironmentConfig::default())
            .unwrap();
    let root = root.to_str().unwrap().to_owned();
    let placement = Placement {
        cwd: root.clone(),
        root,
        lines: BTreeMap::new(),
    };
    (dir, environment, placement)
}

fn decoded(text: &Value) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(text.as_str().unwrap())
        .unwrap()
}

#[test]
fn file_revision_digests_accept_only_the_display_spelling() {
    let hex = "a".repeat(64);
    let text = format!("sha256:v12:{hex}");
    assert_eq!(DigestWire::parse(&text).unwrap().text(), text);
    for version in ["0", "01", "+1", "", "4294967296"] {
        assert!(DigestWire::parse(&format!("sha256:v{version}:{hex}")).is_none());
    }
    for first in ["A", "+", ""] {
        assert!(DigestWire::parse(&format!("sha256:v1:{first}{}", &hex[1..])).is_none());
    }
}

#[test]
fn a_path_outside_the_workspace_or_in_vcs_metadata_is_refused_before_anything_is_sent() {
    let long = "a/".repeat(2048) + "b";
    for (path, refusal) in [
        ("/etc/passwd", Failure::InvalidPath),
        ("../outside", Failure::InvalidPath),
        ("src/../../outside", Failure::InvalidPath),
        (long.as_str(), Failure::InvalidPath),
        ("a\0b", Failure::InvalidPath),
        (".git/config", Failure::ProtectedPath),
        ("src/.GIT/HEAD", Failure::ProtectedPath),
        ("deep/.jj/repo", Failure::ProtectedPath),
        (".jj", Failure::ProtectedPath),
    ] {
        for route in ["files/list", "files/search"] {
            let body = json!({"path": path, "literal": "x"});
            let body = if route == "files/list" {
                json!({"path": path})
            } else {
                body
            };
            assert_eq!(parse(route, body), Err(refusal), "{route} {path}");
        }
        let read = json!({"path": path, "offset": 0, "max_bytes": 10});
        assert_eq!(parse("files/read", read), Err(refusal), "read {path}");
    }
    // The runner's own normal form: a `.git`-like name that is not one passes.
    let SessionRead::FilesList(list) =
        parse("files/list", json!({"path": "./src//.github/"})).unwrap()
    else {
        unreachable!()
    };
    assert_eq!(list.path, "src/.github");
    let SessionRead::FilesList(root) = parse("files/list", json!({"path": "."})).unwrap() else {
        unreachable!()
    };
    assert_eq!(root.path, "");
    assert_eq!(
        parse(
            "files/read",
            json!({"path": ".", "offset": 0, "max_bytes": 1})
        ),
        Err(Failure::InvalidPath),
        "the root is not a file"
    );
}

#[test]
fn a_body_outside_its_bounds_is_refused() {
    let read = |offset: u64, max_bytes: u64, expected: Value| {
        parse(
            "files/read",
            json!({"path": "a", "offset": offset, "max_bytes": max_bytes, "expected": expected}),
        )
    };
    let revision = json!({"byte_len": 10, "digest": format!("sha256:v1:{}", "ab".repeat(32))});
    assert!(read(0, PAGE_BYTES, Value::Null).is_ok(), "a 256 KiB page");
    assert_eq!(
        read(0, PAGE_BYTES + 1, Value::Null),
        Err(Failure::InvalidRequest)
    );
    assert_eq!(read(0, 0, Value::Null), Err(Failure::InvalidRequest));
    assert_eq!(
        read(4, 10, Value::Null),
        Err(Failure::InvalidCursor),
        "a later page names its revision"
    );
    assert!(read(4, 10, revision.clone()).is_ok());
    assert_eq!(read(0, 10, revision.clone()), Err(Failure::InvalidCursor));
    assert_eq!(
        read(10, 10, revision),
        Err(Failure::InvalidCursor),
        "no page at the end"
    );
    let forged = json!({"byte_len": 10, "digest": "AB".repeat(32)});
    assert_eq!(read(4, 10, forged), Err(Failure::InvalidCursor));

    let search = |literal: &str, match_case: bool| {
        parse(
            "files/search",
            json!({"path": ".", "literal": literal, "match_case": match_case}),
        )
    };
    assert!(search(&"x".repeat(LITERAL_BYTES), true).is_ok());
    assert_eq!(
        search(&"x".repeat(LITERAL_BYTES + 1), true),
        Err(Failure::InvalidRequest)
    );
    assert_eq!(search("", true), Err(Failure::InvalidRequest));
    assert_eq!(
        search("é", false),
        Err(Failure::InvalidRequest),
        "case folding is ASCII"
    );

    for body in [
        json!({"path": ".", "depth": 3}),
        json!(["."]),
        json!({"path": ".", "node": ""}),
        json!({"path": ".", "node": "n".repeat(NODE_BYTES + 1)}),
    ] {
        assert_eq!(
            parse("files/list", body.clone()),
            Err(Failure::InvalidRequest),
            "{body}"
        );
    }
    assert_eq!(
        parse("processes", json!({"runner": "mac"})),
        Err(Failure::InvalidRequest),
        "the browser never names a runner"
    );
}

#[tokio::test]
async fn reads_are_pinned_to_the_session_workspace_and_decode_as_the_runner_answers() {
    let (_dir, environment, placement) = workspace();

    let listing = parse("files/list", json!({"path": "."})).unwrap();
    let (request, listed) = through_runner(&environment, &placement, &listing).await;
    assert_eq!(request.class, RequestClass::BuildRead);
    assert!(request.owner.is_none() && !request.replay && request.age_ms.is_none());
    assert_eq!(request.deadline_ms, Some(FILE_WINDOW_MS));
    assert_eq!(request.operation.payload["root"], placement.root);
    assert_eq!(request.operation.payload["cwd"], placement.cwd);
    let listed = listed.unwrap();
    let mut entries: Vec<_> = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["path"].as_str().unwrap(),
                entry["kind"].as_str().unwrap(),
            )
        })
        .collect();
    entries.sort_unstable();
    assert_eq!(
        entries,
        [
            ("README.md", "file"),
            ("big.bin", "file"),
            ("notes.txt", "file"),
            ("src", "directory"),
        ],
        "one level, without .git: {listed}"
    );

    // The first page, then the next one echoing its revision.
    let first = parse(
        "files/read",
        json!({"path": "big.bin", "offset": 0, "max_bytes": PAGE_BYTES}),
    )
    .unwrap();
    let (_, page) = through_runner(&environment, &placement, &first).await;
    let page = page.unwrap();
    assert_eq!(page["size"], 300_000);
    assert_eq!(page["revision"]["byte_len"], 300_000);
    assert_eq!(page["offset"], 0);
    assert_eq!(page["next"], PAGE_BYTES);
    assert_eq!(decoded(&page["bytes_b64"]).len() as u64, PAGE_BYTES);
    let revision = page["revision"].clone();
    assert!(
        revision["digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:v1:")
    );
    let second = parse(
        "files/read",
        json!({"path": "big.bin", "offset": PAGE_BYTES, "max_bytes": PAGE_BYTES, "expected": revision}),
    )
    .unwrap();
    let (_, final_page) = through_runner(&environment, &placement, &second).await;
    let final_page = final_page.unwrap();
    assert_eq!(
        final_page["revision"], revision,
        "every page carries the first page's revision"
    );
    assert_eq!(final_page["offset"], PAGE_BYTES);
    assert_eq!(final_page["next"], Value::Null);
    assert_eq!(decoded(&final_page["bytes_b64"]).len(), 300_000 - 262_144);

    // A file changed since the first page is refused, not stitched.
    std::fs::write(
        Path::new(&placement.root).join("big.bin"),
        vec![8_u8; 300_000],
    )
    .unwrap();
    let (_, changed) = through_runner(&environment, &placement, &second).await;
    assert_eq!(changed, Err(Failure::ContentChanged));
    let (_, missing) = through_runner(
        &environment,
        &placement,
        &parse(
            "files/read",
            json!({"path": "gone.txt", "offset": 0, "max_bytes": 10}),
        )
        .unwrap(),
    )
    .await;
    assert_eq!(missing, Err(Failure::NotFound));

    let search = parse(
        "files/search",
        json!({"path": ".", "literal": "NEEDLE", "match_case": false}),
    )
    .unwrap();
    let (_, found) = through_runner(&environment, &placement, &search).await;
    let found = found.unwrap();
    let mut hits: Vec<_> = found["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["path"].as_str().unwrap(),
                hit["line"].as_u64().unwrap(),
                decoded(&hit["bytes_b64"]),
            )
        })
        .collect();
    hits.sort_unstable();
    assert_eq!(
        hits,
        [
            ("README.md", 1, b"needle here".to_vec()),
            ("notes.txt", 1, b"a needle too".to_vec()),
        ],
        "{found}"
    );
}

#[tokio::test]
async fn a_diff_echo_is_validated_and_pinned_to_the_session_root() {
    let (_dir, environment, placement) = workspace();
    let (request, status) = through_runner(
        &environment,
        &placement,
        &parse("changes/status", json!({})).unwrap(),
    )
    .await;
    assert_eq!(request.deadline_ms, Some(CHANGES_WINDOW_MS));
    let status = status.unwrap();
    assert_eq!(status["repository"]["workspace"], placement.root);
    assert_eq!(status["truncated"], false);
    let porcelain: Vec<_> = status["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["path"].as_str().unwrap(),
                entry["state"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(
        porcelain.contains(&("src/lib.rs", ".M")) && porcelain.contains(&("notes.txt", "??")),
        "{status}"
    );
    let entry = status["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["path"] == "src/lib.rs")
        .unwrap()
        .clone();

    // A browser naming another workspace still reads the session's own.
    let mut repository = status["repository"].clone();
    repository["workspace"] = json!("/etc");
    let echo =
        json!({"repository": repository, "observation": status["observation"], "entry": entry});
    let read = parse("changes/diff", echo.clone()).unwrap();
    let (request, diff) = through_runner(&environment, &placement, &read).await;
    assert_eq!(
        request.operation.payload["request"]["repository"]["workspace"],
        placement.root
    );
    let diff = diff.unwrap();
    assert_eq!(diff["binary"], false);
    let text = String::from_utf8(decoded(&diff["bytes_b64"])).unwrap();
    assert!(text.contains("+fn two() {}"), "{text}");

    // A session root outside the echoed repository is a conflict; nothing is sent.
    let elsewhere = Placement {
        root: "/srv/other".into(),
        cwd: "/srv/other".into(),
        lines: BTreeMap::new(),
    };
    assert_eq!(
        run(&silent(), &elsewhere, &read).await,
        Err(Failure::Conflict)
    );
    // An echo naming an ancestor of the session root as its top level would
    // probe the ancestor's `.git`; it is a conflict and nothing is sent.
    let parent = Path::new(&placement.root)
        .parent()
        .unwrap()
        .to_str()
        .unwrap();
    for toplevel in [parent, "/"] {
        let mut ancestor = echo.clone();
        ancestor["repository"]["toplevel"] = json!(toplevel);
        let read = parse("changes/diff", ancestor).unwrap();
        assert_eq!(
            run(&silent(), &placement, &read).await,
            Err(Failure::Conflict),
            "{toplevel}"
        );
    }

    // An echo the runner's status could not have answered is refused here.
    for (field, value) in [
        ("/entry/path", json!("../escape")),
        ("/entry/path", json!(".git/config")),
        ("/entry/path", json!(".")),
        ("/entry/state", json!("M")),
        ("/observation/index", json!("not-a-digest")),
        ("/repository/toplevel", json!("relative")),
    ] {
        let mut bad = echo.clone();
        *bad.pointer_mut(field).unwrap() = value.clone();
        assert!(parse("changes/diff", bad).is_err(), "{field} = {value}");
    }

    // Moving on is the runner's conflict.
    git(Path::new(&placement.root), &["add", "src/lib.rs"]);
    let (_, moved) = through_runner(&environment, &placement, &read).await;
    assert_eq!(moved, Err(Failure::Conflict));
}

#[tokio::test]
async fn changes_outside_a_repository_and_a_runner_without_the_verbs_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let scope =
        ExecutionEnvironmentScope::Run("00000000-0000-0000-0000-000000000042".parse().unwrap());
    let environment =
        ExecutionEnvironment::host(scope, &root, ".", ExecutionEnvironmentConfig::default())
            .unwrap();
    let root = root.to_str().unwrap().to_owned();
    let placement = Placement {
        cwd: root.clone(),
        root,
        lines: BTreeMap::new(),
    };
    let status = parse("changes/status", json!({})).unwrap();
    let (_, refused) = through_runner(&environment, &placement, &status).await;
    assert_eq!(refused, Err(Failure::NotARepository));

    let older = FakeRunner::new(&[], Vec::new(), |_| {
        panic!("an older runner is asked nothing")
    });
    assert_eq!(
        run(&older, &placement, &status).await,
        Err(Failure::Unsupported)
    );
}

fn query(matches: Vec<Value>, stop: Option<&str>) -> Value {
    json!({"matches": matches, "files_considered": 1, "files_scanned": 1, "bytes_scanned": 1,
        "skipped_binary": 2, "skipped_oversize": 0, "skipped_changed": 0, "entries_skipped": 0,
        "lossy_lines": 0, "stop_reason": stop})
}

fn row(path: &str, bytes: usize) -> Value {
    json!({"is_directory": false, "entry_size": 3, "path": path, "line": 1, "column": 1,
        "bytes": "61".repeat(bytes), "truncated": false, "content": {}})
}

fn scripted(payload: Value) -> Rc<FakeRunner> {
    FakeRunner::new(&[VERBS], Vec::new(), move |request| {
        Some(RunnerFrame::Result {
            request_id: request.request_id.clone(),
            payload: payload.clone(),
        })
    })
}

#[tokio::test]
async fn an_answer_over_its_bounds_is_cut_or_refused() {
    let placement = Placement {
        root: "/w".into(),
        cwd: "/w".into(),
        lines: BTreeMap::new(),
    };
    // Matches whose JSON exceeds 256 KiB are cut and say so.
    let search = parse("files/search", json!({"path": ".", "literal": "a"})).unwrap();
    let wide = (0..SEARCH_MATCHES)
        .map(|n| row(&format!("f{n}"), 2048))
        .collect();
    let cut = run(&scripted(query(wide, None)), &placement, &search)
        .await
        .unwrap();
    let kept = cut["matches"].as_array().unwrap().len();
    assert!(kept > 0 && kept < SEARCH_MATCHES, "{kept}");
    assert!(serde_json::to_vec(&cut).unwrap().len() <= RESULT_BYTES);
    assert_eq!(cut["summary"]["truncated"], true);
    assert_eq!(cut["summary"]["stop_reason"], "result_bytes");
    assert_eq!(cut["summary"]["skipped_binary"], 2);

    // More rows than the request allowed is not a runner answer.
    let list = parse("files/list", json!({"path": "."})).unwrap();
    let many = (0..=LIST_ENTRIES)
        .map(|n| row(&format!("f{n}"), 0))
        .collect();
    assert_eq!(
        run(&scripted(query(many, None)), &placement, &list).await,
        Err(Failure::Io)
    );
    // Rows naming VCS metadata are never passed on.
    let rows = vec![row(".git", 0), row("src/.jj/x", 0), row("ok", 0)];
    let listed = run(&scripted(query(rows, None)), &placement, &list)
        .await
        .unwrap();
    assert_eq!(
        listed["entries"],
        json!([{"path": "ok", "kind": "file", "size": 3}])
    );

    // A page longer than asked, or not at the asked offset, is not passed on.
    let read = parse(
        "files/read",
        json!({"path": "a", "offset": 0, "max_bytes": 2}),
    )
    .unwrap();
    let digest = format!("sha-256:blob:1:{}", "01".repeat(32));
    let slice = |bytes: &str, offset: u64| json!({"content": {"byte_len": 3, "digest": digest}, "offset": offset, "bytes": bytes, "next": null});
    assert_eq!(
        run(&scripted(slice("616263", 0)), &placement, &read).await,
        Err(Failure::Io)
    );
    assert_eq!(
        run(&scripted(slice("6263", 1)), &placement, &read).await,
        Err(Failure::Io)
    );
}

#[tokio::test]
async fn a_later_page_the_runner_finds_invalid_is_a_bad_cursor() {
    let placement = Placement {
        root: "/w".into(),
        cwd: "/w".into(),
        lines: BTreeMap::new(),
    };
    let invalid = || {
        FakeRunner::new(&[VERBS], Vec::new(), |request| {
            Some(RunnerFrame::Error {
                request_id: request.request_id.clone(),
                error: WireError {
                    error: json!({"kind": "invalid_request"}),
                    proven_no_effect: true,
                },
            })
        })
    };
    let first = parse(
        "files/read",
        json!({"path": "a", "offset": 0, "max_bytes": 2}),
    )
    .unwrap();
    assert_eq!(
        run(&invalid(), &placement, &first).await,
        Err(Failure::InvalidPath)
    );
    let later = parse(
        "files/read",
        json!({"path": "a", "offset": 1, "max_bytes": 2,
            "expected": {"byte_len": 3, "digest": format!("sha256:v1:{}", "11".repeat(32))}}),
    )
    .unwrap();
    assert_eq!(
        run(&invalid(), &placement, &later).await,
        Err(Failure::InvalidCursor)
    );
}

/// A channel whose runner never sends its Hello.
#[derive(Default)]
struct Mute {
    closed: Cell<bool>,
    waker: RefCell<Option<Waker>>,
}

impl RunnerChannel for Mute {
    fn send(&self, _bytes: Vec<u8>) -> Result<(), HostError> {
        Ok(())
    }

    fn recv(&self) -> LocalFuture<'_, Option<Vec<u8>>> {
        Box::pin(std::future::poll_fn(move |context| {
            if self.closed.get() {
                return Poll::Ready(None);
            }
            *self.waker.borrow_mut() = Some(context.waker().clone());
            Poll::Pending
        }))
    }

    fn close(&self) {
        self.closed.set(true);
        if let Some(waker) = self.waker.borrow_mut().take() {
            waker.wake();
        }
    }
}

struct MuteHost(Rc<Mute>);

impl RunnerHost for MuteHost {
    fn open(&self) -> LocalFuture<'_, Result<Rc<dyn RunnerChannel>, HostError>> {
        let channel = Rc::clone(&self.0);
        Box::pin(async move { Ok(channel as Rc<dyn RunnerChannel>) })
    }

    fn spawn(&self, task: LocalFuture<'static, ()>) {
        tokio::task::spawn_local(task);
    }

    fn sleep(&self, ms: u64) -> LocalFuture<'static, ()> {
        Box::pin(tokio::time::sleep(std::time::Duration::from_millis(ms)))
    }

    fn nonce(&self) -> String {
        "nonce".into()
    }
}

/// A runner stalled before its Hello is a deadline at the read's own
/// window, not the 16 s handshake window, and its channel is closed.
#[tokio::test(start_paused = true)]
async fn a_read_stalled_while_connecting_ends_at_its_window() {
    let placement = Placement {
        root: "/w".into(),
        cwd: "/w".into(),
        lines: BTreeMap::new(),
    };
    for (read, window) in [
        (
            parse("files/list", json!({"path": "."})).unwrap(),
            FILE_WINDOW_MS,
        ),
        (
            parse("changes/status", json!({})).unwrap(),
            CHANGES_WINDOW_MS,
        ),
    ] {
        let channel = Rc::new(Mute::default());
        let host = MuteHost(Rc::clone(&channel));
        let started = tokio::time::Instant::now();
        let answer = tokio::task::LocalSet::new()
            .run_until(super::read(&host, expected(), &placement, &read))
            .await;
        assert_eq!(answer, Err(Failure::Deadline));
        assert_eq!(answer.unwrap_err().status(), 504);
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(window));
        assert!(channel.closed.get(), "the unbound channel is closed");
    }
}

fn line(id: &str, jobs: Value) -> LineStatus {
    LineStatus {
        host_id: "home-1".into(),
        line: id.into(),
        owner: Some(LineOwner {
            line: id.into(),
            generation: 1,
            branch: "b".into(),
            fence: 1,
        }),
        adopted: true,
        jobs,
        foreground: false,
    }
}

fn job(number: u32, command: &str, status: Value) -> Value {
    json!({"number": number, "command": command, "started_at": {"seconds": 1_700_000_000, "nanoseconds": 5},
        "owner": "driver", "elapsed_ms": 1500, "status": status, "output": "tail\n",
        "session_id": "00".repeat(16), "owner_generation": 1})
}

#[tokio::test]
async fn processes_are_the_jobs_of_the_session_lines_only() {
    let lines = vec![
        line(
            "root-line",
            json!({"instance": "i", "jobs": [
                job(1, "for f in a b; do\n\techo  $f\ndone", json!({"status": "running"})),
                job(2, "make", json!({"status": "exited", "code": 2})),
            ]}),
        ),
        line(
            "child-line",
            json!({"instance": "i", "jobs": [job(1, "cargo test", json!({"status": "stopped", "reason": "user"}))]}),
        ),
        // A newer runner's additive fields still list the job.
        line(
            "newer-line",
            json!({"instance": "i", "generation": 3, "jobs": [{
                "number": 4, "command": "serve", "pid": 77, "cwd": "/w",
                "started_at": {"seconds": 1_700_000_000, "nanoseconds": 5, "zone": "utc"},
                "owner": "driver", "elapsed_ms": 1500, "status": {"status": "running"},
                "output": "tail\n", "session_id": "00".repeat(16), "owner_generation": 1}]}),
        ),
        line(
            "other-session",
            json!({"instance": "i", "jobs": [job(9, "secret", json!({"status": "running"}))]}),
        ),
        line("unreadable", json!([{"line": "unreadable", "job": 1}])),
    ];
    let runner = FakeRunner::new(&[], lines, |_| panic!("the line table is not a request"));
    let placement = Placement {
        root: "/w".into(),
        cwd: "/w".into(),
        lines: BTreeMap::from([
            ("root-line".into(), "root".into()),
            ("child-line".into(), "c1".into()),
            ("unreadable".into(), "c2".into()),
            ("newer-line".into(), "c3".into()),
        ]),
    };
    let read = parse("processes", json!({})).unwrap();
    let answer = run(&runner, &placement, &read).await.unwrap();
    assert_eq!(
        answer,
        json!({"processes": [
            {"id": "root-line:p1", "command": "for f in a b; do\n\techo  $f\ndone", "owner": "root", "started_at": 1_700_000_000_u64,
                "elapsed_ms": 1500, "status": "running", "output": "tail\n"},
            {"id": "root-line:p2", "command": "make", "owner": "root", "started_at": 1_700_000_000_u64,
                "elapsed_ms": 1500, "status": {"exited": 2}, "output": "tail\n"},
            {"id": "child-line:p1", "command": "cargo test", "owner": "c1", "started_at": 1_700_000_000_u64,
                "elapsed_ms": 1500, "status": "stopped", "output": "tail\n"},
            {"id": "newer-line:p4", "command": "serve", "owner": "c3", "started_at": 1_700_000_000_u64,
                "elapsed_ms": 1500, "status": "running", "output": "tail\n"},
        ]}),
        "another session's line and an unreadable snapshot are left out"
    );
    assert!(runner.requests.borrow().is_empty());
}

#[tokio::test]
async fn processes_redact_secrets_in_commands_and_output_while_keeping_line_breaks() {
    let mut with_secret_output = job(
        1,
        "API_KEY=envsecret12345 curl --token=flagsecret12345 -H 'Authorization: Bearer bearertoken1234567890' https://alice:urlpass123@example.invalid/api?token=querysecret",
        json!({"status": "running"}),
    );
    with_secret_output["output"] = json!("Authorization: Bearer outputbearer1234567890\nok\n");
    let lines = vec![line(
        "root-line",
        json!({"instance": "i", "jobs": [
            with_secret_output,
            job(2, "gh auth login --with-token <<EOF\nghp_123456789012345678901234567890\nEOF", json!({"status": "running"})),
            job(3, "gh auth login --with-token <<EOF\\nghp_123456789012345678901234567890\\nEOF", json!({"status": "running"})),
        ]}),
    )];
    let runner = FakeRunner::new(&[], lines, |_| panic!("the line table is not a request"));
    let placement = Placement {
        root: "/w".into(),
        cwd: "/w".into(),
        lines: BTreeMap::from([("root-line".into(), "root".into())]),
    };
    let read = parse("processes", json!({})).unwrap();
    let answer = run(&runner, &placement, &read).await.unwrap();
    let listed = answer["processes"].as_array().unwrap();
    assert_eq!(
        listed[0]["command"],
        "API_KEY=[redacted] curl --token=[redacted] -H 'Authorization: [redacted]' https://alice:[redacted]@example.invalid/api?token=[redacted]"
    );
    assert_eq!(listed[0]["output"], "Authorization: [redacted]\nok\n");
    assert_eq!(
        listed[1]["command"],
        "gh auth login --with-token <<EOF\n[redacted]\nEOF"
    );
    assert_eq!(
        listed[2]["command"],
        "gh auth login --with-token <<EOF\\n[redacted]\\nEOF"
    );
}
