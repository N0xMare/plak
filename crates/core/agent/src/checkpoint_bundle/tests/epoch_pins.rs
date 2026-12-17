use super::*;

type ClosurePins = [[&'static str; 3]; 4];

// BEGIN GENERATED RUNTIME EPOCH PINS
const EXACT_41: ClosurePins = [
    [
        "ea0946168cb7f04593803b0544762ef77be8094d65152f8a8c983a57bdc9bea6",
        "48c068f4fbb576dd90b0082343e099273282dfcbcaa463f1f5b451b798ea37a4",
        "497a2925501eccdce88a7562b1b05cde8153525adb451ff5684d8ab2f7943b1a",
    ],
    [
        "128b2273e36c703916a40c64a6e4437a23c82269d9acc48c0f5a8faf64e642c9",
        "9445a3aaff19cee7b9973f41acc23e28b304f318ea141db371dcc997fbc078f9",
        "9ee567acb4994633c9b9a65db31fd4135bc8a20d7c16367102bdce49421ff7b6",
    ],
    [
        "e971957f5c430b4e620964ca5904bd68ef8d8fcb947cb376ddd7163ac21a4bfe",
        "a638d655772e440f73ee0d2b28cfde8a791a9e7e2b262dcdd18e1a05d2051ee4",
        "18d99ddccdfa5a5ab63e52ae5967faf905ebe795d62e0de173e4135f81f5065b",
    ],
    [
        "c6cc9fb16551f71640369d16a93df4598b97b4cef7c398077036cf92d96eb304",
        "a52aefcc4ac1259ecb92144cf16ce8576cce452ab79a2771425b9ca7d487f9fc",
        "204a22a65eeea9fd18ea9b1e6cbc33ecc72c6748bf861f1c1eb3ea4b46ad4245",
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
