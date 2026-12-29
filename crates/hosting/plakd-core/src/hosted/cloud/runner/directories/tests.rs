use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::task::{Poll, Waker};

use plakous::runner::protocol::frame::{self, FrameReader};
use plakous::runner::protocol::{
    Hello, HostFrame, Refusal, Request, RequestClass, RunnerFrame, VersionTriple,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::super::{RunnerChannel, digest, hex};
use super::*;
use crate::hosted::cloud::line::actor::{HostError, LocalFuture};

/// How a fake runner answers one request; `None` leaves it unanswered.
type Answer = dyn Fn(&Request) -> Option<RunnerFrame>;

/// A runner that answers the handshake and then each request with `answer`.
pub(in super::super) struct FakeRunner {
    capabilities: Vec<String>,
    answer: Box<Answer>,
    pub(in super::super) requests: RefCell<Vec<Request>>,
    binds: RefCell<Vec<String>>,
    reader: RefCell<FrameReader>,
    started: Cell<bool>,
    inbox: RefCell<VecDeque<Vec<u8>>>,
    waker: RefCell<Option<Waker>>,
    closed: Cell<bool>,
}

impl FakeRunner {
    pub(in super::super) fn new(
        capabilities: &[&str],
        answer: impl Fn(&Request) -> Option<RunnerFrame> + 'static,
    ) -> Rc<Self> {
        Rc::new(Self {
            capabilities: capabilities.iter().map(|&name| name.to_owned()).collect(),
            answer: Box::new(answer),
            requests: RefCell::default(),
            binds: RefCell::default(),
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
            assert_eq!(bytes[0], 1, "the host declares a bind");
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
        loop {
            let Some(body) = self.reader.borrow_mut().next_frame().unwrap() else {
                return Ok(());
            };
            match frame::decode(&body).unwrap() {
                HostFrame::Bind(bind) => self.binds.borrow_mut().push(bind.host_instance),
                HostFrame::Request(request) => {
                    if let Some(answer) = (self.answer)(&request) {
                        self.reply(&answer);
                    }
                    self.requests.borrow_mut().push(request);
                }
                other => panic!("unexpected host frame {other:?}"),
            }
        }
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

pub(in super::super) struct Host(pub(in super::super) Option<Rc<FakeRunner>>);

impl RunnerHost for Host {
    fn open(&self) -> LocalFuture<'_, Result<Rc<dyn RunnerChannel>, HostError>> {
        let runner = self.0.clone();
        Box::pin(async move {
            let runner = runner.ok_or("runner relay is unavailable")?;
            Ok(runner as Rc<dyn RunnerChannel>)
        })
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

pub(in super::super) fn expected() -> Expected {
    Expected {
        home: "home-1".into(),
        instance: "home:picker".into(),
        version: VersionTriple::current("rev", "release"),
        machine: hex(&Sha256::digest(b"machine-a")),
        pin: Some(super::super::RunnerPin {
            runner_id: "runner-a".into(),
            machine_id: "machine-a".into(),
        }),
    }
}

pub(in super::super) fn result(payload: Value) -> impl Fn(&Request) -> Option<RunnerFrame> {
    move |request| {
        Some(RunnerFrame::Result {
            request_id: request.request_id.clone(),
            payload: payload.clone(),
        })
    }
}

async fn list(
    runner: Option<&Rc<FakeRunner>>,
    query: &DirectoryQuery,
) -> Result<Directories, LinkError> {
    let host = Host(runner.cloned());
    tokio::task::LocalSet::new()
        .run_until(list_directories(&host, expected(), query))
        .await
}

fn entry(path: &str, name: &str, root: &str) -> Value {
    json!({"path": path, "name": name, "root": root, "is_git": true, "is_jj": false})
}

const DIRECTORIES: &str = capabilities::WORKSPACE_DIRECTORIES;

#[tokio::test(start_paused = true)]
async fn a_listing_is_one_unkeyed_read_on_a_bound_connection_that_is_then_closed() {
    let listing = json!({"Ok": {
        "roots": ["/work"],
        "entries": [entry("/work/dev/plak", "plak", "/work")],
        "truncated": true,
    }});
    let runner = FakeRunner::new(&["workspace-verbs", DIRECTORIES], result(listing));
    let query = DirectoryQuery {
        query: Some("plak".into()),
        prefix: Some("/work/dev".into()),
    };
    let answer = list(Some(&runner), &query).await.unwrap();
    assert_eq!(
        serde_json::to_value(&answer).unwrap(),
        json!({
            "kind": "listed",
            "roots": ["/work"],
            "entries": [entry("/work/dev/plak", "plak", "/work")],
            "truncated": true,
        })
    );
    assert_eq!(*runner.binds.borrow(), ["home:picker"]);
    let requests = runner.requests.take();
    let [request] = requests.as_slice() else {
        panic!("expected one request, got {requests:?}");
    };
    assert_eq!(request.class, RequestClass::BuildRead);
    assert_eq!(
        (request.owner.as_ref(), request.replay, request.age_ms),
        (None, false, None)
    );
    assert_eq!(request.operation.verb, "workspace.directories");
    assert_eq!(
        request.operation.payload,
        json!({"query": "plak", "prefix": "/work/dev"})
    );
    assert_eq!(request.digest, digest(&request.operation).unwrap());
    assert!(runner.closed.get(), "the connection is released");
    // An absent filter is sent as an explicit null.
    let runner = FakeRunner::new(
        &[DIRECTORIES],
        result(json!({"Ok": {"roots": [], "entries": [], "truncated": false}})),
    );
    let answer = list(Some(&runner), &DirectoryQuery::default()).await;
    assert_eq!(answer, Ok(Directories::Listed(DirectoryListing::default())));
    assert_eq!(
        runner.requests.borrow()[0].operation.payload,
        json!({"query": null, "prefix": null})
    );
}

#[tokio::test(start_paused = true)]
async fn a_runner_without_the_capability_is_sent_no_request() {
    for capabilities in [&[][..], &["workspace-verbs", "streams"][..]] {
        let runner = FakeRunner::new(capabilities, |_| panic!("no request is sent"));
        let answer = list(Some(&runner), &DirectoryQuery::default()).await;
        assert_eq!(answer, Ok(Directories::Unsupported));
        assert!(runner.requests.borrow().is_empty() && runner.closed.get());
        assert_eq!(
            serde_json::to_value(Directories::Unsupported).unwrap(),
            json!({"kind": "unsupported"})
        );
    }
    // A runner that advertises it and then refuses the verb is unsupported too.
    let runner = FakeRunner::new(&[DIRECTORIES], |request| {
        Some(RunnerFrame::Refused {
            request_id: Some(request.request_id.clone()),
            refusal: Refusal::Unsupported {
                what: "verb".into(),
            },
        })
    });
    let answer = list(Some(&runner), &DirectoryQuery::default()).await;
    assert_eq!(answer, Ok(Directories::Unsupported));
}

#[tokio::test(start_paused = true)]
async fn a_refused_prefix_passes_on_only_the_refusal_kind() {
    let refused = json!({"Err": {"kind": "not_canonical", "canonical": "/work/real"}});
    let runner = FakeRunner::new(&[DIRECTORIES], result(refused));
    let answer = list(Some(&runner), &DirectoryQuery::default())
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(&answer).unwrap(),
        json!({"kind": "refused", "reason": "not_canonical"})
    );
    for kind in ["", "Outside Roots", "outside-roots", &"x".repeat(33)] {
        let runner = FakeRunner::new(&[DIRECTORIES], result(json!({"Err": {"kind": kind}})));
        let answer = list(Some(&runner), &DirectoryQuery::default()).await;
        assert!(matches!(answer, Err(LinkError::Refused(_))), "{kind}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_listing_keeps_only_well_formed_entries_below_its_roots() {
    let listing = json!({"Ok": {
        "roots": ["/work", "relative", "/second"],
        "entries": [
            entry("/work/a", "a", "/work"),
            entry("/work/a/b", "b", "/work"),
            entry("/second/c", "c", "/second"),
            entry("/elsewhere/d", "d", "/work"),
            entry("/work/e", "e", "/unlisted"),
            entry("/workspace/f", "f", "/work"),
            entry("/work/g", "other", "/work"),
            entry("/work", "work", "/work"),
            entry("/work/h\n", "h\n", "/work"),
            entry("relative/i", "i", "relative"),
        ],
        "truncated": false,
    }});
    let runner = FakeRunner::new(&[DIRECTORIES], result(listing));
    let Directories::Listed(listing) = list(Some(&runner), &DirectoryQuery::default())
        .await
        .unwrap()
    else {
        panic!("expected a listing");
    };
    assert_eq!(listing.roots, ["/work", "/second"]);
    assert_eq!(
        listing
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        ["/work/a", "/work/a/b", "/second/c"]
    );
    let many = (0..=ENTRY_LIMIT)
        .map(|index| entry(&format!("/work/d{index}"), &format!("d{index}"), "/work"))
        .collect::<Vec<_>>();
    for malformed in [
        json!({"Ok": {"roots": ["/work"], "entries": many, "truncated": true}}),
        json!({"Ok": {"roots": ["/work"], "entries": [], "truncated": false, "extra": 1}}),
        json!({"Ok": {"roots": ["/work"], "entries": [{"path": "/work/a"}], "truncated": false}}),
        json!({"roots": [], "entries": [], "truncated": false}),
        json!(null),
    ] {
        let runner = FakeRunner::new(&[DIRECTORIES], result(malformed.clone()));
        let answer = list(Some(&runner), &DirectoryQuery::default()).await;
        assert!(matches!(answer, Err(LinkError::Refused(_))), "{malformed}");
        assert!(runner.closed.get());
    }
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_silent_or_failing_runner_is_an_error_not_a_listing() {
    let answer = list(None, &DirectoryQuery::default()).await;
    assert!(matches!(answer, Err(LinkError::Unavailable(_))));
    // The runner binds and then never answers: the read ends at its window.
    let silent = FakeRunner::new(&[DIRECTORIES], |_| None);
    let answer = list(Some(&silent), &DirectoryQuery::default()).await;
    assert_eq!(answer, Err(LinkError::TimedOut));
    assert!(silent.closed.get());
    let failing = FakeRunner::new(&[DIRECTORIES], |request| {
        Some(RunnerFrame::Refused {
            request_id: Some(request.request_id.clone()),
            refusal: Refusal::NotPaired {
                host_id: "home-1".into(),
            },
        })
    });
    let answer = list(Some(&failing), &DirectoryQuery::default()).await;
    assert!(matches!(answer, Err(LinkError::Refused(_))));
}

#[test]
fn a_query_is_bounded_before_it_is_sent() {
    let parse = |value: Value| DirectoryQuery::parse(&value.to_string());
    assert_eq!(parse(json!({})), Some(DirectoryQuery::default()));
    assert_eq!(
        parse(json!({"query": null, "prefix": null})),
        Some(DirectoryQuery::default())
    );
    assert_eq!(
        parse(json!({"query": "plák", "prefix": "/work/dev"})),
        Some(DirectoryQuery {
            query: Some("plák".into()),
            prefix: Some("/work/dev".into()),
        })
    );
    assert!(parse(json!({"query": "q".repeat(QUERY_BYTES)})).is_some());
    assert!(parse(json!({"prefix": format!("/{}", "p".repeat(PATH_BYTES - 1))})).is_some());
    for invalid in [
        json!({"query": "q".repeat(QUERY_BYTES + 1)}),
        json!({"query": "line\nbreak"}),
        json!({"prefix": "relative/path"}),
        json!({"prefix": ""}),
        json!({"prefix": "/nul\u{0}"}),
        json!({"prefix": format!("/{}", "p".repeat(PATH_BYTES))}),
        json!({"max_depth": 9}),
        json!({"query": 7}),
        json!({"prefix": ["/work"]}),
        json!([]),
        json!(["plak", "/work"]),
        json!(null),
        json!("plak"),
    ] {
        assert_eq!(parse(invalid.clone()), None, "{invalid}");
    }
    assert_eq!(DirectoryQuery::parse(""), None);
    assert_eq!(DirectoryQuery::parse("{"), None);
}
