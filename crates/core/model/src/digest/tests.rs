use super::*;

#[test]
fn streamed_single_part_is_exact_and_length_bound() -> Result<(), Box<dyn std::error::Error>> {
    let bytes = vec![0x5a; 65_537];
    let expected = Digest::sha256(DigestDomain::Blob, 7, &[&bytes])?;
    let mut complete = io::Cursor::new(&bytes);
    assert_eq!(
        Digest::sha256_reader(
            DigestDomain::Blob,
            7,
            u64::try_from(bytes.len())?,
            &mut complete,
        )?,
        expected,
    );
    let mut short = io::Cursor::new(&bytes[..bytes.len() - 1]);
    assert!(matches!(
        Digest::sha256_reader(
            DigestDomain::Blob,
            7,
            u64::try_from(bytes.len())?,
            &mut short,
        ),
        Err(DigestStreamError::LengthMismatch)
    ));
    Ok(())
}

#[test]
fn domain_and_version_are_part_of_identity() -> Result<(), DigestError> {
    let replay = Digest::sha256(DigestDomain::ReplayEnvelope, 1, &[b"same"])?;
    let blob = Digest::sha256(DigestDomain::Blob, 1, &[b"same"])?;
    let authorization = Digest::sha256(DigestDomain::EffectAuthorization, 1, &[b"same"])?;
    let environment = Digest::sha256(DigestDomain::ExecutionEnvironment, 1, &[b"same"])?;
    let upgraded = Digest::sha256(DigestDomain::ReplayEnvelope, 2, &[b"same"])?;
    assert_ne!(replay, blob);
    assert_ne!(authorization, environment);
    assert_ne!(replay, upgraded);
    assert_eq!(replay.domain(), DigestDomain::ReplayEnvelope);
    Ok(())
}

#[test]
fn framing_distinguishes_part_boundaries() -> Result<(), DigestError> {
    let split = Digest::sha256(DigestDomain::Blob, 1, &[b"a", b"bc"])?;
    let joined = Digest::sha256(DigestDomain::Blob, 1, &[b"ab", b"c"])?;
    assert_ne!(split, joined);
    Ok(())
}

#[test]
fn complete_identity_encoding_includes_domain_and_version() -> Result<(), Box<dyn std::error::Error>>
{
    let original = Digest::sha256(DigestDomain::ModelBinding, 1, &[b"producer"])?;
    let foreign_domain = Digest::from_sha256_bytes(DigestDomain::Blob, 1, *original.bytes())?;
    let upgraded = Digest::from_sha256_bytes(DigestDomain::ModelBinding, 2, *original.bytes())?;

    assert_ne!(original.identity_bytes(), foreign_domain.identity_bytes());
    assert_ne!(original.identity_bytes(), upgraded.identity_bytes());
    Ok(())
}

#[test]
fn digest_framing_has_a_frozen_vector() -> Result<(), DigestError> {
    let digest = Digest::sha256(
        DigestDomain::ReplayEnvelope,
        1,
        &[b"protocol", b"family", b"{\"opaque\":true}"],
    )?;
    assert_eq!(
        digest.to_string(),
        "0eb6819a6ea55fa9dc8f1dbc7d51bae38f68cef4e929df3b1651531fe28127b8"
    );
    Ok(())
}

#[test]
fn unframed_sha256_matches_a_frozen_vector_and_concatenates() {
    assert_eq!(
        sha256_hex(&[b"abc"]),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(sha256_hex(&[b"ab", b"c"]), sha256_hex(&[b"a", b"bc"]));
    assert_eq!(hex_lower(&sha256_bytes(&[b"abc"])), sha256_hex(&[b"abc"]));
}

#[test]
fn framed_digest_does_not_collide_where_the_unframed_primitive_does() -> Result<(), DigestError> {
    assert_ne!(
        Digest::sha256(DigestDomain::Blob, 1, &[b"ab", b"c"])?,
        Digest::sha256(DigestDomain::Blob, 1, &[b"a", b"bc"])?,
    );
    Ok(())
}

#[test]
fn hex_lower_encodes_every_nibble() {
    assert_eq!(hex_lower(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
    assert_eq!(hex_lower(&[]), "");
}

#[test]
fn serde_writes_and_reads_one_exact_string() -> Result<(), Box<dyn std::error::Error>> {
    let digest = Digest::sha256(
        DigestDomain::ReplayEnvelope,
        1,
        &[b"protocol", b"family", b"{\"opaque\":true}"],
    )?;
    let text = "sha-256:replay-envelope:1:0eb6819a6ea55fa9dc8f1dbc7d51bae38f68cef4e929df3b1651531fe28127b8";
    assert_eq!(serde_json::to_string(&digest)?, format!("\"{text}\""));
    assert_eq!(serde_json::from_value::<Digest>(text.into())?, digest);
    let wide = Digest::from_sha256_bytes(
        DigestDomain::EffectiveProviderConfiguration,
        4_000_000_000,
        [0xa0; 32],
    )?;
    assert_eq!(
        serde_json::from_value::<Digest>(serde_json::to_value(wide)?)?,
        wide
    );

    let hex = "0eb6819a6ea55fa9dc8f1dbc7d51bae38f68cef4e929df3b1651531fe28127b8";
    let refused = [
        // The object spelling this encoding replaced.
        serde_json::json!({
            "algorithm": "Sha256",
            "domain": "ReplayEnvelope",
            "version": 1,
            "bytes": digest.bytes(),
        }),
        serde_json::json!(format!("sha-256:replay-envelope:1:{}", hex.to_uppercase())),
        serde_json::json!(format!("sha-256:replay-envelope:1:0EB6{}", &hex[4..])),
        serde_json::json!(format!("sha-256:replay-envelope:1:{}", &hex[1..])),
        serde_json::json!(format!("sha-256:replay-envelope:1:{hex}0")),
        serde_json::json!(format!("sha-256:replay-envelope:1:g{}", &hex[1..])),
        serde_json::json!(format!("sha-256:replay-envelope:0:{hex}")),
        serde_json::json!(format!("sha-256:replay-envelope:01:{hex}")),
        serde_json::json!(format!("sha-256:replay-envelope:+1:{hex}")),
        serde_json::json!(format!("sha-256:replay-envelope:4294967296:{hex}")),
        serde_json::json!(format!("sha-256:ReplayEnvelope:1:{hex}")),
        serde_json::json!(format!("sha-256:replay:1:{hex}")),
        serde_json::json!(format!("Sha256:replay-envelope:1:{hex}")),
        serde_json::json!(format!("sha-256:replay-envelope:1:{hex}:")),
        serde_json::json!(format!("replay-envelope:1:{hex}")),
        serde_json::json!(hex),
    ];
    for value in refused {
        assert!(
            serde_json::from_value::<Digest>(value.clone()).is_err(),
            "{value}"
        );
    }
    Ok(())
}

#[test]
fn malformed_digest_errors_do_not_echo_input() {
    let bad = "x".repeat(100_000);
    let error = serde_json::from_value::<Digest>(serde_json::json!(bad))
        .unwrap_err()
        .to_string();
    assert_eq!(
        error,
        "invalid digest, expected a digest such as sha-256:blob:1:<64 lowercase hex digits>"
    );
}

#[test]
fn fixed_32_byte_values_are_lowercase_hex() -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = [0_u8; 32];
    bytes[0] = 0xab;
    bytes[31] = 0x01;
    let root = crate::SessionWorkflowRootId::new(bytes)?;
    let text = format!("\"ab{}01\"", "0".repeat(60));
    assert_eq!(serde_json::to_string(&root)?, text);
    assert_eq!(
        serde_json::from_str::<crate::SessionWorkflowRootId>(&text)?,
        root
    );
    for refused in [
        text.to_uppercase(),
        format!("\"{}\"", "0".repeat(64)),
        serde_json::to_string(&bytes)?,
    ] {
        assert!(
            serde_json::from_str::<crate::SessionWorkflowRootId>(&refused).is_err(),
            "{refused}"
        );
    }
    assert_eq!(parse_hex_lower32(&hex_lower(&[0xf0; 32])), Some([0xf0; 32]));
    Ok(())
}
