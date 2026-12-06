use super::*;

const FRAME: u32 = 39;

type ClosurePins = [[&'static str; 3]; 4];

const EXACT_39: ClosurePins = [
    [
        "c1926de28e8abcb13e56075837a017568511d3bb355edf97a17eae5466fa44f5",
        "02a87a1372598fa2b71d8c5375909490240f6ca11fd24f2ed2f970a5e41ec704",
        "6db4843fa8f6ffd907942631877a729daeb7f987910292343ca4c9d97ff83362",
    ],
    [
        "b741f8f81eeec3cf408698d89e8299f940eba49dd6bf6ed20b7e5c44dd2ed61c",
        "a7bfeda7ab4ff0d43ddf6856e9568dec9edbc26686b5a3800aa9274d2a4874c3",
        "3d5eda11dafd19e312788c3b142756a7495b0c284ee9ca7a1bca73f393f5fa42",
    ],
    [
        "cfa9b41936d40e6a074c06fa2decc130ef30f6b343cc2171f851b0b5c8894990",
        "16c3bd2db45f03cb5148e80d018dfc559582f2a7a93555cdf79d4cc583feecb1",
        "b41775a827fd12e45102d326fd0fbf217d1a761338995668678fee6a454c2dd2",
    ],
    [
        "f2a761cfc798c56bd6ca178f8571891d69a39c40b544c623a96c904c7a96331e",
        "71a361361a1d5ed09de9c2903cf4ae2e259b796f927146811a10f0898552bf1d",
        "0d45adfc1b762ca304f2b090defcfcc2adb35b662b794493aececd3d3f7908fc",
    ],
];

// BEGIN GENERATED RUNTIME EPOCH PINS
const EXACT_40: ClosurePins = [
    [
        "39e41b98b83e8862b9794029ecf258d05b4f3991ae45d80d5368fd23042fc96a",
        "3158d9070a478e2954f43a8d1620041e09c530309d694ba03a6e11b3861493c0",
        "e5df7d21ffde37d66ae070665b82a2cbdbdfc4152917b818edcd544c585b82e0",
    ],
    [
        "8b96320d5b3d561529ca9bd91a3dc45beae7bd1852825be5bf042d15b04ccc32",
        "d944bb95d2b415102cefd21fe9a74d2a8e888ea7b4996c4827c62f056ff92bdc",
        "00c41dad7b7677f1284c47c775187b869c47531b1c16d9078eec54558e144c5a",
    ],
    [
        "e612362c1ee6b188b2e27aea67e949c9688d6cfc789d0a8d2de205cd0b5292ec",
        "11e279de8ec7effa0f86a2c43df080a1bba7c2bb0ce06f6a5193ac2b6c97be1d",
        "8416fddaeb281b63e83b235d913906c2b48e6860bdcc47e00ed72af2c25f51b4",
    ],
    [
        "33fc66038f175802d55b7792be89aadbe92e090fda6fd560eb5fec3570c8da12",
        "bb21d6d6e21055ab0e6c6c97ef915b0fc15e08bcf2eeb9260c364891f847e5b6",
        "62b354932a0f26ce55208328b6603a010133ad8eb8216d460f74bfbb4428f9fe",
    ],
];
// END GENERATED RUNTIME EPOCH PINS

struct Pins {
    epoch: u32,
    exact: ClosurePins,
    // Exact closures at FRAME, including rederived named-state and ledger proofs.
    fixed: ClosurePins,
}

const PINS: [Pins; 2] = [
    Pins {
        epoch: 39,
        exact: EXACT_39,
        fixed: EXACT_39,
    },
    Pins {
        epoch: 40,
        exact: EXACT_40,
        fixed: EXACT_39,
    },
];

fn pins(epoch: u32) -> TestResult<&'static Pins> {
    PINS.iter()
        .find(|pin| pin.epoch == epoch)
        .ok_or_else(|| format!("no checkpoint pin for encoding epoch {epoch}").into())
}

fn fixtures() -> TestResult<[RuntimeCheckpoint; 4]> {
    Ok([
        named_state_fixture(3)?,
        fixture(3, 3, false)?,
        compaction_working_fixture(5)?,
        anchored_quiescent_fixture()?,
    ])
}

fn fingerprints(bundle: &CheckpointObjectBundle, frame: u32) -> TestResult<[String; 3]> {
    let mut exact = Vec::new();
    for object in bundle.objects() {
        let address = object.address();
        exact.push(address.kind() as u8);
        exact.extend_from_slice(&address.codec_revision().to_be_bytes());
        exact.extend_from_slice(address.digest().bytes());
        exact.extend_from_slice(&u32::try_from(object.canonical_bytes().len())?.to_be_bytes());
        exact.extend_from_slice(object.canonical_bytes());
        exact.extend_from_slice(&u32::try_from(object.children().len())?.to_be_bytes());
        for child in object.children() {
            exact.push(child.kind() as u8);
            exact.extend_from_slice(&child.codec_revision().to_be_bytes());
            exact.extend_from_slice(child.digest().bytes());
        }
    }
    let closure = Digest::sha256(
        DigestDomain::Blob,
        frame,
        &[
            b"plakous-agent/runtime-checkpoint-exact-closure-golden-v1",
            &exact,
        ],
    )?;
    Ok([
        bundle.root().digest().to_string(),
        bundle.checkpoint_integrity().to_string(),
        closure.to_string(),
    ])
}

#[test]
fn checkpoint_pins_bind_exact_bytes_at_each_readable_epoch() -> TestResult {
    assert_eq!(PREVIOUS_RUNTIME_FORMAT_EPOCH + 1, RUNTIME_FORMAT_EPOCH);
    for epoch in [PREVIOUS_RUNTIME_FORMAT_EPOCH, RUNTIME_FORMAT_EPOCH] {
        for (checkpoint, expected) in fixtures()?.into_iter().zip(pins(epoch)?.exact) {
            let fixture = RuntimeCheckpoint::new_at(checkpoint.manifest().clone(), epoch)?;
            let bundle = if epoch == RUNTIME_FORMAT_EPOCH {
                RuntimeCheckpointCodec::bundle(&fixture, None)?
            } else {
                RuntimeCheckpointCodec::bundle_full(&fixture)?
            };
            assert_eq!(
                bundle.objects().len(),
                34 + checkpoint.manifest().named_state().values().len()
            );
            assert_eq!(fingerprints(&bundle, epoch)?, expected);
            assert_eq!(RuntimeCheckpointCodec::materialize(&bundle)?, fixture);
        }
    }
    Ok(())
}

#[test]
fn print_runtime_epoch_pins() -> TestResult {
    if std::env::var_os("PLAK_PRINT_RUNTIME_EPOCH_PINS").is_some() {
        println!(
            "\nRUNTIME_EPOCH_PINS:{}",
            serde_json::to_string(
                &fixtures()?
                    .iter()
                    .map(|fixture| framed_graph(fixture, RUNTIME_FORMAT_EPOCH))
                    .collect::<TestResult<Vec<_>>>()?
            )?
        );
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
struct Payload {
    graph: Vec<[String; 3]>,
    feed: Vec<String>,
}

fn framed_graph(checkpoint: &RuntimeCheckpoint, epoch: u32) -> TestResult<[String; 3]> {
    let fixture = RuntimeCheckpoint::new_at(checkpoint.manifest().clone(), epoch)?;
    fingerprints(&RuntimeCheckpointCodec::bundle_full(&fixture)?, epoch)
}

fn allows_epoch_change(previous: &Payload, candidate: &Payload) -> bool {
    previous != candidate
}

#[test]
fn changed_epoch_requires_a_real_payload_change_under_fixed_framing() -> TestResult {
    let current = pins(RUNTIME_FORMAT_EPOCH)?;
    let previous = pins(PREVIOUS_RUNTIME_FORMAT_EPOCH)?;
    let graph = fixtures()?
        .iter()
        .map(|cp| framed_graph(cp, FRAME))
        .collect::<TestResult<Vec<_>>>()?;
    assert_eq!(graph, current.fixed);
    let current_payload = Payload {
        graph,
        feed: crate::feed::fixed_feed_fingerprints()?,
    };
    let previous_payload = Payload {
        graph: previous.fixed.map(|row| row.map(str::to_owned)).to_vec(),
        feed: crate::feed::feed_pins(previous.epoch)?
            .map(str::to_owned)
            .to_vec(),
    };
    // Old records keep their exact grammar. The new dispatch tag has its own
    // epoch boundary test below.
    assert_eq!(previous_payload, current_payload);

    let fixture = named_state_fixture(3)?;
    let bumped_epoch = current.epoch + 1;
    assert_ne!(
        framed_graph(&fixture, bumped_epoch)?,
        framed_graph(&fixture, current.epoch)?,
        "addresses and proofs change if the tag alone changes"
    );
    let synthetic = Payload {
        graph: fixtures()?
            .iter()
            .map(|cp| {
                let bumped = RuntimeCheckpoint::new_at(cp.manifest().clone(), bumped_epoch)?;
                framed_graph(&bumped, FRAME)
            })
            .collect::<TestResult<Vec<_>>>()?,
        feed: crate::feed::fixed_feed_fingerprints()?,
    };
    assert!(!allows_epoch_change(&current_payload, &synthetic));
    Ok(())
}

#[test]
fn relay_dispatch_is_only_decodable_at_epoch_40() -> TestResult {
    use crate::manifest::OperationRecordWire;
    let request = component(RuntimeComponentKind::Operation, 1, b"prepared call")?;
    let locator = component(RuntimeComponentKind::Operation, 1, b"journal locator")?;
    let record = DurableOperationRecord::new(
        1,
        DurableOperationKind::Provider {
            root: RuntimeOperationRoot::Turn(id(501)?),
            attempt_id: id(502)?,
        },
        request.clone(),
        vec![
            DurableOperationTransition::new(id(503)?, DurableOperationState::Prepared),
            DurableOperationTransition::relay_dispatch(id(504)?, locator.clone()),
        ],
    )?;
    let wire = OperationRecordWire::new(&record, |component| {
        component_object_digest_at(component, RUNTIME_FORMAT_EPOCH)
    })?
    .encode()?;
    assert!(OperationRecordWire::decode(&wire, PREVIOUS_RUNTIME_FORMAT_EPOCH).is_err());
    let decoded = OperationRecordWire::decode(&wire, RUNTIME_FORMAT_EPOCH)?.resolve(
        |digest| -> Result<_, RuntimeManifestError> {
            Ok(
                if digest == component_object_digest_at(&request, RUNTIME_FORMAT_EPOCH)? {
                    request.clone()
                } else {
                    locator.clone()
                },
            )
        },
    )?;
    assert_eq!(decoded, record);
    Ok(())
}
