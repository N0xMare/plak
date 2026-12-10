use super::*;

#[test]
fn a_validate_answer_admits_only_the_exact_spelling() {
    assert_eq!(
        decode_verdict(json!({"Ok": "/work/app"}), "/work/app"),
        Ok(WorkspaceVerdict::Valid)
    );
    // A canonical spelling other than the request's is not the request.
    assert_eq!(
        decode_verdict(json!({"Ok": "/real/app"}), "/work/app"),
        Ok(WorkspaceVerdict::Refused {
            refusal: WorkspaceRefusalKind::NotCanonical,
            canonical: Some("/real/app".into()),
        })
    );
    assert_eq!(
        decode_verdict(
            json!({"Err": {"kind": "not_canonical", "canonical": "/real/app"}}),
            "/work/app"
        ),
        Ok(WorkspaceVerdict::Refused {
            refusal: WorkspaceRefusalKind::NotCanonical,
            canonical: Some("/real/app".into()),
        })
    );
    assert_eq!(
        decode_verdict(json!({"Err": {"kind": "outside_roots"}}), "/etc"),
        Ok(WorkspaceVerdict::Refused {
            refusal: WorkspaceRefusalKind::OutsideRoots,
            canonical: None,
        })
    );
    for malformed in [
        json!({"Err": {"kind": "on_fire"}}),
        json!({"Ok": 7}),
        json!("/work/app"),
    ] {
        assert!(
            decode_verdict(malformed.clone(), "/work/app").is_err(),
            "{malformed}"
        );
    }
}

#[test]
fn a_verdict_round_trips_through_home() -> serde_json::Result<()> {
    for verdict in [
        WorkspaceVerdict::Valid,
        WorkspaceVerdict::Unchecked,
        WorkspaceVerdict::Refused {
            refusal: WorkspaceRefusalKind::NotFound,
            canonical: None,
        },
    ] {
        let text = serde_json::to_string(&verdict)?;
        assert_eq!(serde_json::from_str::<WorkspaceVerdict>(&text)?, verdict);
    }
    assert_eq!(
        serde_json::to_value(WorkspaceVerdict::Refused {
            refusal: WorkspaceRefusalKind::NotFound,
            canonical: None,
        })?,
        json!({"kind": "refused", "refusal": "not_found"})
    );
    Ok(())
}
