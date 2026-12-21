use plakous::runner::protocol::{Hello, HostFrame, RunnerFrame, VersionTriple, frame};
use sha2::{Digest as _, Sha256};

use super::{Expected, HostSession, LinkError, RunnerPin, hex};

fn version() -> VersionTriple {
    VersionTriple::current("rev", "release")
}

fn expected(pin: Option<RunnerPin>) -> Expected {
    Expected {
        home: "home-1".into(),
        instance: "line:l1:3".into(),
        version: version(),
        machine: hex(&Sha256::digest(b"machine-a")),
        pin,
    }
}

fn hello(machine: Option<&str>, version: VersionTriple) -> Vec<u8> {
    frame::encode(&RunnerFrame::Hello(Hello {
        version,
        binary_id: None,
        runner_id: "runner-a".into(),
        instance: "runner-instance".into(),
        boot_id: "boot".into(),
        machine_id: machine.map(str::to_owned),
        descriptor: serde_json::json!({}),
        capabilities: Vec::new(),
        path: None,
        home: None,
        job_bound: 4,
    }))
    .unwrap_or_default()
}

#[test]
fn binds_the_object_instance_after_a_matching_hello() {
    let mut session = HostSession::new(expected(Some(RunnerPin {
        runner_id: "runner-a".into(),
        machine_id: "machine-a".into(),
    })));
    assert_eq!(session.take_output(), vec![1]);
    // The runner's revision and flavor are evidence; its protocol binds.
    let bytes = hello(
        Some("machine-a"),
        VersionTriple::current("runner-rev", "debug"),
    );
    // Split delivery is reassembled.
    assert!(matches!(session.receive(&bytes[..3]), Ok(frames) if frames.is_empty()));
    assert!(matches!(session.receive(&bytes[3..]), Ok(frames) if frames.is_empty()));
    let output = session.take_output();
    let bind: HostFrame = frame::decode(&output[4..]).unwrap_or(HostFrame::Ping { nonce: 0 });
    let HostFrame::Bind(bind) = bind else {
        panic!("expected a bind, got {bind:?}");
    };
    assert_eq!(bind.host_id, "home-1");
    assert_eq!(bind.host_instance, "line:l1:3");
    assert!(!bind.inspect);
}

#[test]
fn refuses_another_machine_version_or_runner() {
    let cases = [
        (expected(None), hello(Some("machine-b"), version())),
        (expected(None), hello(None, version())),
        (
            expected(Some(RunnerPin {
                runner_id: "runner-b".into(),
                machine_id: "machine-a".into(),
            })),
            hello(Some("machine-a"), version()),
        ),
    ];
    for (expected, bytes) in cases {
        let mut session = HostSession::new(expected);
        assert!(matches!(
            session.receive(&bytes),
            Err(LinkError::Refused(_))
        ));
        assert!(session.hello().is_none());
    }
}

/// A runner and a host one protocol apart, in either order, are refused at
/// the Hello, before any frame reaches the runner, with both protocols named
/// and the older side to upgrade.
#[test]
fn a_runner_of_another_protocol_is_refused_in_either_direction() {
    let current = version().protocol;
    for (host, runner, advice) in [
        (
            current,
            current - 1,
            "upgrade the runner to the host's release",
        ),
        (
            current - 1,
            current,
            "upgrade the host to the runner's release",
        ),
    ] {
        let mut expected = expected(None);
        expected.version.protocol = host;
        let mut session = HostSession::new(expected);
        let preamble = session.take_output();
        let bytes = hello(
            Some("machine-a"),
            VersionTriple {
                protocol: runner,
                ..version()
            },
        );
        let error = session.receive(&bytes).err();
        assert_eq!(error, Some(LinkError::ProtocolMismatch { host, runner }));
        let message = error.map(|error| error.to_string()).unwrap_or_default();
        assert!(
            message.starts_with("the host refused the runner")
                && message.contains(&format!("runner protocol {runner}"))
                && message.contains(&format!("this host speaks {host}"))
                && message.ends_with(advice),
            "{message}"
        );
        assert!(session.hello().is_none());
        assert!(session.take_output().is_empty(), "nothing is bound");
        assert_eq!(preamble, vec![1]);
    }
}

#[test]
fn the_runner_speaks_first() {
    let mut session = HostSession::new(expected(None));
    let pong = frame::encode(&RunnerFrame::Pong { nonce: 1 }).unwrap_or_default();
    assert!(matches!(session.receive(&pong), Err(LinkError::Refused(_))));
    assert!(session.push(&HostFrame::Ping { nonce: 1 }).is_err());
}

/// A relay channel whose queue holds `limit` unsent bytes: more fails it,
/// and it is writable only once the test drains it.
struct Bounded {
    limit: usize,
    held: std::cell::Cell<usize>,
    closed: std::cell::Cell<bool>,
    writers: std::cell::RefCell<Vec<std::task::Waker>>,
    reads: std::cell::RefCell<futures_channel::mpsc::UnboundedReceiver<Vec<u8>>>,
    sent: std::cell::RefCell<Vec<Vec<u8>>>,
}

impl Bounded {
    fn drain(&self) {
        self.held.set(0);
        self.writers
            .borrow_mut()
            .drain(..)
            .for_each(std::task::Waker::wake);
    }
}

impl super::RunnerChannel for Bounded {
    fn send(&self, bytes: Vec<u8>) -> Result<(), super::HostError> {
        if self.closed.get() || self.held.get() + bytes.len() > self.limit {
            self.closed.set(true);
            return Err("send queue exceeds its bound".into());
        }
        self.held.set(self.held.get() + bytes.len());
        self.sent.borrow_mut().push(bytes);
        Ok(())
    }

    fn writable(&self) -> super::LocalFuture<'_, ()> {
        Box::pin(std::future::poll_fn(move |context| {
            if self.closed.get() || self.held.get() == 0 {
                return std::task::Poll::Ready(());
            }
            self.writers.borrow_mut().push(context.waker().clone());
            std::task::Poll::Pending
        }))
    }

    fn recv(&self) -> super::LocalFuture<'_, Option<Vec<u8>>> {
        Box::pin(std::future::poll_fn(move |context| {
            if self.closed.get() {
                return std::task::Poll::Ready(None);
            }
            futures_util::StreamExt::poll_next_unpin(&mut *self.reads.borrow_mut(), context)
        }))
    }

    fn close(&self) {
        self.closed.set(true);
    }
}

struct Opens(std::rc::Rc<Bounded>);

impl super::RunnerHost for Opens {
    fn open(
        &self,
    ) -> super::LocalFuture<'_, Result<std::rc::Rc<dyn super::RunnerChannel>, super::HostError>>
    {
        let channel: std::rc::Rc<dyn super::RunnerChannel> = self.0.clone();
        Box::pin(std::future::ready(Ok(channel)))
    }

    fn spawn(&self, task: super::LocalFuture<'static, ()>) {
        tokio::task::spawn_local(task);
    }

    fn sleep(&self, ms: u64) -> super::LocalFuture<'static, ()> {
        Box::pin(tokio::time::sleep(std::time::Duration::from_millis(ms)))
    }

    fn nonce(&self) -> String {
        "n".into()
    }
}

#[test]
fn a_request_beside_a_queued_large_one_waits_for_room() {
    use plakous::runner::protocol::{Operation, Request, RequestClass};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&runtime, async {
        let (runner, reads) = futures_channel::mpsc::unbounded();
        // Room for one large request, as the relay channel holds one
        // maximal frame.
        let channel = std::rc::Rc::new(Bounded {
            limit: 1 << 20,
            held: std::cell::Cell::new(0),
            closed: std::cell::Cell::new(false),
            writers: std::cell::RefCell::new(Vec::new()),
            reads: std::cell::RefCell::new(reads),
            sent: std::cell::RefCell::new(Vec::new()),
        });
        let host = Opens(std::rc::Rc::clone(&channel));
        runner
            .unbounded_send(hello(Some("machine-a"), version()))
            .unwrap();
        let link = super::Link::connect(
            &host,
            expected(Some(RunnerPin {
                runner_id: "runner-a".into(),
                machine_id: "machine-a".into(),
            })),
        )
        .await
        .unwrap();
        channel.drain();
        let request = |request_id: String| Request {
            request_id,
            class: RequestClass::EffectCall {
                call_id: "call".into(),
                attempt_id: "attempt".into(),
            },
            owner: None,
            deadline_ms: Some(60_000),
            digest: "d".into(),
            replay: false,
            age_ms: None,
            operation: Operation {
                verb: "files.write".into(),
                payload: serde_json::json!({ "content": "x".repeat(700_000) }),
            },
        };
        let (first, second) = (link.next_id(), link.next_id());
        let exchange = |id: String| {
            let link = std::rc::Rc::clone(&link);
            let host = Opens(std::rc::Rc::clone(&channel));
            tokio::task::spawn_local(async move {
                link.exchange(&host, HostFrame::Request(request(id)), 60_000)
                    .await
            })
        };
        let (a, b) = (exchange(first.clone()), exchange(second.clone()));
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        // The second waits while the first is unsent, then leaves.
        assert!(!link.is_closed(), "the second request failed the channel");
        assert_eq!(channel.sent.borrow().len(), 3, "intent, bind, first");
        let call = super::RunnerCall::unkeyed(
            plakous::tools::runner::RunnerVerb::JobsStop,
            serde_json::json!({}),
        );
        let cancelled = request(link.next_id());
        let id = cancelled.request_id.clone();
        let mut waiting = std::pin::pin!(link.rpc(&host, cancelled, Some(&call)));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        call.cancellation().cancel();
        assert_eq!(waiting.await, Ok(RunnerFrame::NotSeen { request_id: id }));
        assert!(matches!(
            link.rpc(&host, request(link.next_id()), Some(&call)).await,
            Ok(RunnerFrame::NotSeen { .. })
        ));
        assert!(matches!(
            link.exchange(
                &host,
                HostFrame::Lines {
                    request_id: link.next_id()
                },
                1
            )
            .await,
            Err(LinkError::TimedOut)
        ));
        assert_eq!(channel.sent.borrow().len(), 3);
        channel.drain();
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(channel.sent.borrow().len(), 4);
        for id in [&first, &second] {
            let answer = RunnerFrame::Result {
                request_id: id.clone(),
                payload: serde_json::json!({ "written": id }),
            };
            runner
                .unbounded_send(frame::encode(&answer).unwrap())
                .unwrap();
        }
        for (task, id) in [(a, first), (b, second)] {
            assert_eq!(
                task.await.unwrap(),
                Ok(RunnerFrame::Result {
                    request_id: id.clone(),
                    payload: serde_json::json!({ "written": id }),
                })
            );
        }
        assert!(!link.is_closed());
    });
}
