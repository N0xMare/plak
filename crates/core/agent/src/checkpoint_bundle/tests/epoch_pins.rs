use super::*;

type ClosurePins = [[&'static str; 3]; 4];

// BEGIN GENERATED RUNTIME EPOCH PINS
const EXACT_41: ClosurePins = [
    [
        "4a0e4358bdbec37a9b10eea6451368a6738546afa82825ccf2164d1712093e58",
        "8e3d17322eb39275133890d32080e6df0147377a63fb8d0defc9bfaa54712455",
        "028067e9d27294509daf98a8d5352e522eef5d73ed317917a7211e886d9a0b08",
    ],
    [
        "2b30c3b16c07069f550888046e5ab3973ab4c7746b3751cf90a6f8189ef7fbe2",
        "ef5166d31d9d46b3b78bebd5b30145ecde1abeab9bdd1968ac4ec4a5459789bf",
        "f85dfa598fa9fdd25a885030b83b657092d5ac98ed2e57c8ab5691365dbb589d",
    ],
    [
        "5199fb6ce9c21737a7eb4e55aaf2dbceeae43a5f139ec4e513726aeae0981aae",
        "63e1982477a4d959b97758ce75f24218d249f3f344e13ec4d1ebf842a16b9631",
        "ca1ab275d9b53b95bddc8f974c08bffb8518ec73e32efebd3b9dc2558a0c267d",
    ],
    [
        "f86c723aa69d139cb6b2d93acb924348ba758899f232dee0f5d9bee6589da291",
        "160a58f11ac356e83aeaab019d0c6a66af6a8e3e55811e4850eb2a22ff9f3e27",
        "abc04684c0ff2c0595af22fd03811af14fa2f974122dccee0dc243371fc88df1",
    ],
];
// END GENERATED RUNTIME EPOCH PINS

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
fn checkpoint_pins_bind_exact_epoch_41_bytes() -> TestResult {
    assert_eq!(RUNTIME_FORMAT_EPOCH, 41);
    for (checkpoint, expected) in fixtures()?.into_iter().zip(EXACT_41) {
        let bundle = RuntimeCheckpointCodec::bundle(&checkpoint, None)?;
        assert_eq!(
            bundle.objects().len(),
            34 + checkpoint.manifest().named_state().values().len()
        );
        assert_eq!(fingerprints(&bundle, RUNTIME_FORMAT_EPOCH)?, expected);
        assert_eq!(RuntimeCheckpointCodec::materialize(&bundle)?, checkpoint);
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
                    .map(|fixture| fingerprints(
                        &RuntimeCheckpointCodec::bundle(fixture, None)?,
                        RUNTIME_FORMAT_EPOCH
                    ))
                    .collect::<TestResult<Vec<_>>>()?
            )?
        );
    }
    Ok(())
}

#[test]
fn relay_dispatch_is_only_decodable_at_epoch_41() -> TestResult {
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
    let wire = encode_bundle_operation_record(&record)?;
    for epoch in [39, 40, 42] {
        assert!(OperationRecordWire::decode(&wire, epoch).is_err());
    }
    let decoded = OperationRecordWire::decode(&wire, RUNTIME_FORMAT_EPOCH)?.resolve(
        |digest| -> Result<_, RuntimeManifestError> {
            Ok(if digest == component_object_digest(&request)? {
                request.clone()
            } else {
                locator.clone()
            })
        },
    )?;
    assert_eq!(decoded, record);
    Ok(())
}
