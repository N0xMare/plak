use super::*;
use crate::connection::FrameStream;
use crate::protocol::{
    Bind, HostFrame, LineOwner, Operation, RunnerFrame, StreamFrame, TransferOwner, frame,
};
use crate::service::lock;
use crate::{FileOwnerFloors, OwnerFloors, RunnerIdentity, RunnerOptions, WorkspaceCatalog};
use plakous_tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, RunnerId,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncWriteExt as _, DuplexStream, ReadHalf, WriteHalf};

struct Fixture {
    root: tempfile::TempDir,
    service: RunnerService,
    floors: Arc<FileOwnerFloors>,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let home = root.path().join("home");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(workspace.join("marker"), "unchanged").unwrap();
        let floors = Arc::new(FileOwnerFloors::open(home.join("floors.json")).unwrap());
        let catalog =
            Arc::new(WorkspaceCatalog::machine(vec![workspace.clone()], &home, false).unwrap());
        let probe_root = workspace.clone();
        let service = RunnerService::with_options(
            ExecutionEnvironment::host(
                ExecutionEnvironmentScope::Run(
                    "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                ),
                &workspace,
                ".",
                ExecutionEnvironmentConfig::default(),
            )
            .unwrap(),
            RunnerIdentity {
                runner_id: RunnerId::new("qualification-fixture").unwrap(),
                version: VersionTriple::current("review", "test"),
                boot_id: "boot".into(),
                binary_id: None,
            },
            RunnerOptions {
                hosts: Some(Arc::new(|host| host == "paired")),
                probe_paths: Some(Arc::new(move |path| path.starts_with(&probe_root))),
                workspace_catalog: Some(catalog),
                floors: Some(floors.clone()),
                ..RunnerOptions::default()
            },
        )
        .unwrap();
        Self {
            root,
            service,
            floors,
        }
    }

    fn first(&self, host: &str) -> HostFrame {
        HostFrame::Qualify {
            host_id: host.into(),
            version: self.service.hello().version.clone(),
        }
    }

    fn request(&self, verb: RunnerVerb) -> Request {
        let operation = Operation {
            verb: verb.as_str().into(),
            payload: json!({"op":"canonicalize", "path":self.root.path().join("workspace")}),
        };
        Request {
            request_id: "read".into(),
            class: RequestClass::BuildRead,
            owner: None,
            deadline_ms: Some(1000),
            digest: crate::wire::digest(&operation),
            replay: false,
            age_ms: None,
            operation,
        }
    }

    fn untouched(&self) {
        let inner = &self.service.inner;
        assert!(lock(&inner.hosts).is_empty());
        assert!(lock(&inner.leases).is_empty());
        assert!(lock(&inner.registered).is_empty());
        assert!(lock(&inner.running).is_empty());
        assert!(lock(&inner.lines).is_empty());
        assert!(lock(&inner.services).is_empty());
        assert_eq!(self.floors.load(), Vec::new());
        assert_eq!(
            std::fs::read_dir(self.root.path().join("home"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            std::fs::read(self.root.path().join("workspace/marker")).unwrap(),
            b"unchanged"
        );
    }
}

struct Peer {
    reader: FrameStream<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    task: tokio::task::JoinHandle<()>,
}

impl Peer {
    async fn connect(fixture: &Fixture, first: HostFrame) -> Self {
        let (host, runner) = tokio::io::duplex(64 * 1024);
        let service = fixture.service.clone();
        let task = tokio::spawn(async move {
            service.serve_connection(runner).await;
        });
        let (reader, writer) = tokio::io::split(host);
        let mut peer = Self {
            reader: FrameStream::new(reader),
            writer,
            task,
        };
        assert!(matches!(peer.next().await, RunnerFrame::Hello(_)));
        peer.send(first).await;
        peer
    }

    async fn send(&mut self, frame: HostFrame) {
        self.writer
            .write_all(&frame::encode(&frame).unwrap())
            .await
            .unwrap();
    }

    async fn next(&mut self) -> RunnerFrame {
        tokio::time::timeout(Duration::from_secs(3), self.reader.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }

    async fn close(mut self) {
        self.writer.shutdown().await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), self.task)
            .await
            .unwrap()
            .unwrap();
    }
}

#[tokio::test]
async fn paired_qualification_reads_under_root_admission_without_persisting_any_authority() {
    let fixture = Fixture::new();
    let mut peer = Peer::connect(&fixture, fixture.first("paired")).await;
    peer.send(HostFrame::Request(
        fixture.request(RunnerVerb::ProbeWorkspace),
    ))
    .await;
    assert!(
        matches!(peer.next().await, RunnerFrame::Result { payload, .. } if payload["path"] == fixture.root.path().join("workspace").to_str().unwrap())
    );
    let mut outside = fixture.request(RunnerVerb::ProbeWorkspace);
    outside.operation.payload["path"] = json!(fixture.root.path().join("home"));
    outside.digest = crate::wire::digest(&outside.operation);
    peer.send(HostFrame::Request(outside)).await;
    assert!(matches!(peer.next().await, RunnerFrame::Error { .. }));
    peer.send(HostFrame::Ping { nonce: 7 }).await;
    assert_eq!(peer.next().await, RunnerFrame::Pong { nonce: 7 });
    fixture.untouched();
    peer.close().await;
    fixture.untouched();
}

/// The picker read is a paired host's unkeyed read on a bound connection. It
/// is advertised, answers inside the roots, and leaves no authority behind.
#[tokio::test]
async fn a_bound_paired_host_lists_directories_and_keeps_no_authority() {
    let fixture = Fixture::new();
    let workspace = fixture.root.path().join("workspace");
    std::fs::create_dir_all(workspace.join("repo/.git")).unwrap();
    let advertised = &fixture.service.hello().capabilities;
    assert!(
        advertised
            .iter()
            .any(|capability| capability == crate::protocol::capabilities::WORKSPACE_DIRECTORIES)
    );
    let bind = |host: &str| {
        HostFrame::Bind(Bind {
            host_id: host.into(),
            host_instance: "picker".into(),
            version: fixture.service.hello().version.clone(),
            inspect: false,
        })
    };
    let request = |payload: Value| {
        let mut request = fixture.request(RunnerVerb::WorkspaceDirectories);
        request.operation.payload = payload;
        request.digest = crate::wire::digest(&request.operation);
        HostFrame::Request(request)
    };
    let mut peer = Peer::connect(&fixture, bind("paired")).await;
    peer.send(request(json!({"query": null, "prefix": null})))
        .await;
    let root = workspace.canonicalize().unwrap();
    let root = root.to_str().unwrap();
    let RunnerFrame::Result { payload, .. } = peer.next().await else {
        panic!("the listing was not answered");
    };
    assert_eq!(
        payload,
        json!({"Ok": {
            "roots": [root],
            "entries": [{"path": format!("{root}/repo"), "name": "repo", "root": root,
                "is_git": true, "is_jj": false}],
            "truncated": false,
        }})
    );
    peer.send(request(
        json!({"query": null, "prefix": fixture.root.path().join("home")}),
    ))
    .await;
    assert!(matches!(
        peer.next().await,
        RunnerFrame::Result { payload, .. } if payload == json!({"Err": {"kind": "outside_roots"}})
    ));
    peer.send(request(json!({"depth": 9}))).await;
    assert!(matches!(
        peer.next().await,
        RunnerFrame::Refused {
            refusal: Refusal::Unsupported { .. },
            ..
        }
    ));
    peer.close().await;
    fixture.untouched();
    // An unpaired host is refused before any request.
    let mut peer = Peer::connect(&fixture, bind("unpaired")).await;
    assert!(matches!(
        peer.next().await,
        RunnerFrame::Refused {
            refusal: Refusal::NotPaired { .. },
            ..
        }
    ));
    peer.close().await;
    fixture.untouched();
}

#[tokio::test]
async fn qualification_requires_pairing_and_the_protocol_version() {
    let fixture = Fixture::new();
    let mut peer = Peer::connect(&fixture, fixture.first("unpaired")).await;
    assert!(matches!(
        peer.next().await,
        RunnerFrame::Refused {
            refusal: Refusal::NotPaired { .. },
            ..
        }
    ));
    peer.close().await;
    let mut version = fixture.service.hello().version.clone();
    version.protocol += 1;
    let mut peer = Peer::connect(
        &fixture,
        HostFrame::Qualify {
            host_id: "paired".into(),
            version,
        },
    )
    .await;
    assert!(matches!(
        peer.next().await,
        RunnerFrame::Refused {
            refusal: Refusal::VersionMismatch { .. },
            ..
        }
    ));
    peer.close().await;
    // Another revision or flavor of the protocol qualifies.
    for part in ["revision", "flavor"] {
        let mut version = fixture.service.hello().version.clone();
        match part {
            "revision" => version.source_revision.push_str("-other"),
            _ => version.flavor.push_str("-other"),
        }
        let (host, runner) = tokio::io::duplex(64 * 1024);
        let service = fixture.service.clone();
        let task = tokio::spawn(async move { service.serve_connection(runner).await });
        let (client, _) = crate::RunnerClient::connect_qualification(
            host,
            "paired".into(),
            version,
            crate::ClientWindows::default(),
        )
        .await
        .unwrap();
        assert!(client.workspace_options().await.is_ok(), "{part}");
        client.disconnect();
        task.await.unwrap();
    }
    fixture.untouched();
}

#[tokio::test]
async fn qualification_client_uses_only_workspace_reads_and_never_registers_a_host() {
    let fixture = Fixture::new();
    let (host, runner) = tokio::io::duplex(64 * 1024);
    let service = fixture.service.clone();
    let task = tokio::spawn(async move {
        service.serve_connection(runner).await;
    });
    let (client, _) = crate::RunnerClient::connect_qualification(
        host,
        "paired".into(),
        fixture.service.hello().version.clone(),
        crate::ClientWindows::default(),
    )
    .await
    .unwrap();
    let options = client.workspace_options().await.unwrap();
    assert_eq!(
        options.roots,
        Some(vec![
            fixture
                .root
                .path()
                .join("workspace")
                .to_str()
                .unwrap()
                .to_owned()
        ])
    );
    assert!(client.lines().await.is_err());
    let workspace = fixture.root.path().join("workspace");
    assert!(
        client
            .workspace_validate(workspace.to_str().unwrap(), true)
            .await
            .unwrap()
            .is_ok()
    );
    assert!(client.is_connected());
    fixture.untouched();
    client.disconnect();
    tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();
    fixture.untouched();
}

#[tokio::test]
async fn paired_operator_controls_are_unsupported() {
    let fixture = Fixture::new();
    let bind = HostFrame::Bind(Bind {
        host_id: "paired".into(),
        host_instance: "instance".into(),
        version: fixture.service.hello().version.clone(),
        inspect: false,
    });
    let mut peer = Peer::connect(&fixture, bind).await;
    let mut request = fixture.request(RunnerVerb::ProbeWorkspace);
    request.class = RequestClass::OperatorControl {
        namespace: crate::protocol::operator::OperatorNamespace {
            state_key: "state".to_owned().try_into().unwrap(),
            principal: "principal".to_owned().try_into().unwrap(),
        },
    };
    request.operation.verb = "operator.terminal.open".into();
    request.digest = crate::wire::digest(&request.operation);
    peer.send(HostFrame::Request(request)).await;
    assert!(matches!(peer.next().await,
        RunnerFrame::Refused { refusal: Refusal::Unsupported { what }, .. }
        if what == "operator.terminal.open"
    ));
}

#[tokio::test]
async fn qualification_refuses_every_non_build_request_class_without_recording_it() {
    let fixture = Fixture::new();
    for class in [
        RequestClass::OperatorControl {
            namespace: crate::protocol::operator::OperatorNamespace {
                state_key: "state".to_owned().try_into().unwrap(),
                principal: "principal".to_owned().try_into().unwrap(),
            },
        },
        RequestClass::EffectCall {
            call_id: "call".into(),
            attempt_id: "attempt".into(),
        },
        RequestClass::ProcessObservation { job: 1, cursor: 0 },
        RequestClass::OwnerControl {
            control_id: "control".into(),
        },
        RequestClass::TreeOperation {
            tree_id: "tree".into(),
            operation_id: "operation".into(),
        },
    ] {
        let mut peer = Peer::connect(&fixture, fixture.first("paired")).await;
        let mut request = fixture.request(RunnerVerb::ProbeWorkspace);
        request.class = class;
        peer.send(HostFrame::Request(request)).await;
        assert!(matches!(
            peer.next().await,
            RunnerFrame::Refused {
                refusal: Refusal::InspectOnly,
                ..
            }
        ));
        peer.close().await;
        fixture.untouched();
    }
}

#[tokio::test]
async fn qualification_refuses_disallowed_verbs_and_malformed_read_envelopes() {
    let fixture = Fixture::new();
    for verb in RunnerVerb::ALL {
        if matches!(
            verb,
            RunnerVerb::WorkspaceOptions
                | RunnerVerb::WorkspaceValidate
                | RunnerVerb::ProbeWorkspace
                | RunnerVerb::ReadWorkspace
                | RunnerVerb::ReadInstructions
        ) {
            continue;
        }
        let mut peer = Peer::connect(&fixture, fixture.first("paired")).await;
        peer.send(HostFrame::Request(fixture.request(verb))).await;
        assert!(matches!(
            peer.next().await,
            RunnerFrame::Refused {
                refusal: Refusal::InspectOnly,
                ..
            }
        ));
        peer.close().await;
    }
    for malformed in ["owner", "replay", "age", "digest"] {
        let mut request = fixture.request(RunnerVerb::ProbeWorkspace);
        match malformed {
            "owner" => {
                request.owner = Some(LineOwner {
                    line: "line".into(),
                    generation: 1,
                    branch: "branch".into(),
                    fence: 1,
                });
            }
            "replay" => request.replay = true,
            "age" => request.age_ms = Some(0),
            _ => request.digest = "wrong".into(),
        }
        let mut peer = Peer::connect(&fixture, fixture.first("paired")).await;
        peer.send(HostFrame::Request(request)).await;
        assert!(matches!(
            peer.next().await,
            RunnerFrame::Refused {
                refusal: Refusal::InspectOnly,
                ..
            }
        ));
        peer.close().await;
    }
    fixture.untouched();
}

#[tokio::test]
async fn qualification_refuses_transfer_and_all_non_read_frames_and_leaves_unpaired_inspection_unchanged()
 {
    let fixture = Fixture::new();
    for frame in [
        HostFrame::TransferOwner(TransferOwner {
            control_id: "control".into(),
            from: None,
            to: LineOwner {
                line: "line".into(),
                generation: 1,
                branch: "branch".into(),
                fence: 1,
            },
        }),
        HostFrame::Ack {
            request_id: "read".into(),
        },
        HostFrame::Lines {
            request_id: "lines".into(),
        },
        HostFrame::OwnerFloors {
            request_id: "floors".into(),
            lines: vec!["line".into()],
        },
        HostFrame::ForgetOwnerWitnesses {
            request_id: "forget".into(),
            lines: vec!["line".into()],
        },
        HostFrame::Cancel {
            request_id: "read".into(),
        },
        HostFrame::Preempt {
            request_id: "read".into(),
            value: json!(null),
        },
        fixture.first("paired"),
        HostFrame::Bind(Bind {
            host_id: "paired".into(),
            host_instance: "must-not-bind".into(),
            version: fixture.service.hello().version.clone(),
            inspect: false,
        }),
        HostFrame::Stream(StreamFrame {
            stream: 1,
            seq: 0,
            event: crate::protocol::StreamEvent::Credit { bytes: 1024 },
        }),
    ] {
        let mut peer = Peer::connect(&fixture, fixture.first("paired")).await;
        peer.send(frame).await;
        assert!(matches!(
            peer.next().await,
            RunnerFrame::Refused {
                refusal: Refusal::InspectOnly,
                ..
            }
        ));
        peer.close().await;
    }
    for frame in [
        HostFrame::Request(fixture.request(RunnerVerb::ProbeWorkspace)),
        HostFrame::OwnerFloors {
            request_id: "floors".into(),
            lines: vec!["line".into()],
        },
        HostFrame::ForgetOwnerWitnesses {
            request_id: "forget".into(),
            lines: vec!["line".into()],
        },
    ] {
        let mut peer = Peer::connect(
            &fixture,
            HostFrame::Bind(Bind {
                host_id: "unpaired".into(),
                host_instance: "inspection".into(),
                version: fixture.service.hello().version.clone(),
                inspect: true,
            }),
        )
        .await;
        peer.send(HostFrame::Lines {
            request_id: "lines".into(),
        })
        .await;
        assert!(matches!(peer.next().await, RunnerFrame::Lines { lines, .. } if lines.is_empty()));
        peer.send(HostFrame::Ping { nonce: 8 }).await;
        assert_eq!(peer.next().await, RunnerFrame::Pong { nonce: 8 });
        peer.send(frame).await;
        assert!(matches!(
            peer.next().await,
            RunnerFrame::Refused {
                refusal: Refusal::InspectOnly,
                ..
            }
        ));
        peer.close().await;
    }
    fixture.untouched();
}

#[tokio::test]
async fn owner_floors_are_bounded_host_scoped_and_do_not_create_authority() {
    let fixture = Fixture::new();
    let owner = LineOwner {
        line: "line".into(),
        generation: 1,
        branch: "branch".into(),
        fence: 7,
    };
    let paired = LineOwner {
        line: "owned".into(),
        ..owner.clone()
    };
    {
        let mut tables = lock(&fixture.service.inner.tables);
        tables.transfer(
            "paired",
            "normal",
            "paired-seed".into(),
            None,
            paired.clone(),
        );
        tables.transfer("other", "other-instance", "seed".into(), None, owner);
    }
    let before = fixture.floors.load();
    let mut peer = Peer::connect(
        &fixture,
        HostFrame::Bind(Bind {
            host_id: "paired".into(),
            host_instance: "normal".into(),
            version: fixture.service.hello().version.clone(),
            inspect: false,
        }),
    )
    .await;
    for lines in [
        vec![],
        vec!["line".into(), "line".into()],
        vec!["line".into(); 257],
        vec!["a".repeat(129)],
        vec!["not a line".into()],
    ] {
        peer.send(HostFrame::OwnerFloors {
            request_id: "bad".into(),
            lines,
        })
        .await;
        assert!(
            matches!(peer.next().await, RunnerFrame::Refused { request_id: Some(id), refusal: Refusal::Malformed { .. } } if id == "bad")
        );
    }
    let lines = (0..256)
        .map(|number| match number {
            0 => "line".into(),
            1 => "owned".into(),
            _ => format!("unknown-{number}"),
        })
        .collect::<Vec<_>>();
    peer.send(HostFrame::OwnerFloors {
        request_id: "bounded".into(),
        lines: lines.clone(),
    })
    .await;
    assert!(
        matches!(peer.next().await, RunnerFrame::OwnerFloors { request_id, floors }
        if request_id == "bounded" && floors.len() == lines.len()
            && floors.iter().zip(&lines).all(|(row, line)| {
                &row.line == line && row.owner.as_ref() == (line == "owned").then_some(&paired)
            }))
    );
    for request_id in ["forget", "again"] {
        peer.send(HostFrame::ForgetOwnerWitnesses {
            request_id: request_id.into(),
            lines: vec!["owned".into(), "unknown".into()],
        })
        .await;
        assert_eq!(
            peer.next().await,
            RunnerFrame::OwnerWitnessesForgotten {
                request_id: request_id.into()
            }
        );
    }
    assert_eq!(fixture.floors.load(), before);
    assert!(lock(&fixture.service.inner.lines).is_empty());
    assert!(lock(&fixture.service.inner.running).is_empty());
    assert!(lock(&fixture.service.inner.services).is_empty());
    peer.close().await;
    assert_eq!(fixture.floors.load(), before);
}

#[tokio::test]
async fn owner_floor_query_refuses_a_failed_reload_without_falling_back_to_cache() {
    let fixture = Fixture::new();
    let mut peer = Peer::connect(
        &fixture,
        HostFrame::Bind(Bind {
            host_id: "paired".into(),
            host_instance: "normal".into(),
            version: fixture.service.hello().version.clone(),
            inspect: false,
        }),
    )
    .await;
    std::fs::write(fixture.floors.path(), b"not json").unwrap();
    peer.send(HostFrame::OwnerFloors {
        request_id: "reload".into(),
        lines: vec!["line".into()],
    })
    .await;
    assert!(
        matches!(peer.next().await, RunnerFrame::Refused { request_id: Some(id), refusal: Refusal::Unsupported { .. } } if id == "reload")
    );
    assert!(lock(&fixture.service.inner.lines).is_empty());
    peer.send(HostFrame::Ping { nonce: 9 }).await;
    assert!(matches!(peer.next().await, RunnerFrame::Pong { nonce: 9 }));
    peer.close().await;
}
