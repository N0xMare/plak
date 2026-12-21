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
    // A suggestion that cannot help is dropped: on another verdict, equal to
    // the submitted spelling, or holding control characters.
    for (answer, path) in [
        (
            json!({"Err": {"kind": "not_found", "canonical": "/real/app"}}),
            "/work/app",
        ),
        (
            json!({"Err": {"kind": "not_canonical", "canonical": "/work/app"}}),
            "/work/app",
        ),
        (
            json!({"Err": {"kind": "not_canonical", "canonical": "/real/\u{1b}[2J"}}),
            "/work/app",
        ),
    ] {
        let Ok(WorkspaceVerdict::Refused { canonical, .. }) = decode_verdict(answer.clone(), path)
        else {
            panic!("{answer}")
        };
        assert_eq!(canonical, None, "{answer}");
    }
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

#[test]
fn a_root_is_absolute_and_never_traverses() {
    assert!(valid_root("/") && valid_root("/work/sub/"));
    assert!(!valid_root("/work/./sub") && !valid_root("/work/../etc") && !valid_root("relative"));
}
