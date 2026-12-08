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
            expected(None),
            hello(
                Some("machine-a"),
                VersionTriple {
                    protocol: version().protocol + 1,
                    ..version()
                },
            ),
        ),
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

#[test]
fn the_runner_speaks_first() {
    let mut session = HostSession::new(expected(None));
    let pong = frame::encode(&RunnerFrame::Pong { nonce: 1 }).unwrap_or_default();
    assert!(matches!(session.receive(&pong), Err(LinkError::Refused(_))));
    assert!(session.push(&HostFrame::Ping { nonce: 1 }).is_err());
}
