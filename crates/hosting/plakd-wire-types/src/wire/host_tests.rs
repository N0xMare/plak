use super::*;

fn welcome() -> Welcome {
    Welcome {
        state_key: String::new(),
        proto: WIRE_VERSION,
        binary_id: "fixture".to_owned(),
        host_generation: 1,
        caps: Vec::new(),
        session: None,
        extension: None,
    }
}

#[test]
fn host_slots_are_uninhabited_and_the_welcome_extension_is_required_and_null() {
    // No value decodes into the attachment-free request and response slots.
    for request in ["true", "null", "{}"] {
        assert!(
            decode_line::<ClientFrame>(&format!(
                r#"{{"frame":"request","id":7,"op":{{"op":"host","request":{request}}}}}"#
            ))
            .is_err()
        );
        assert!(
            decode_line::<HostFrame>(&format!(
                r#"{{"frame":"response","id":7,"outcome":{{"ok":{{"answer":"host","response":{request}}}}}}}"#
            ))
            .is_err()
        );
    }

    let mut value = serde_json::to_value(welcome()).unwrap();
    assert!(value["extension"].is_null());
    assert_eq!(
        serde_json::from_value::<Welcome>(value.clone()).unwrap(),
        welcome()
    );
    let mut missing_key = value.clone();
    missing_key.as_object_mut().unwrap().remove("state_key");
    assert!(serde_json::from_value::<Welcome>(missing_key).is_err());
    let mut inhabited = value.clone();
    inhabited["extension"] = serde_json::json!(true);
    assert!(serde_json::from_value::<Welcome>(inhabited).is_err());
    value.as_object_mut().unwrap().remove("extension");
    assert!(serde_json::from_value::<Welcome>(value).is_err());
}

#[cfg(feature = "schema")]
#[test]
fn welcome_schema_requires_a_null_extension() {
    let schema = schemars::schema_for!(Welcome).to_value();
    assert!(
        schema["required"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("extension"))
    );
    let extension = &schema["properties"]["extension"];
    assert!(
        extension["type"] == "null"
            || extension["anyOf"]
                .as_array()
                .is_some_and(|branches| branches.iter().any(|branch| branch["type"] == "null")),
        "{schema}"
    );
}

#[test]
fn protocol_fourteen_rejects_both_adjacent_versions_without_negotiation() {
    assert_eq!(WIRE_VERSION, 14);
    for proto in [WIRE_VERSION - 1, WIRE_VERSION + 1] {
        let hello = Hello {
            proto,
            binary_id: "fixture".to_owned(),
            caps: Vec::new(),
        };
        assert_eq!(
            admit_hello(&hello, welcome()),
            Err(HandshakeRefusal::VersionMismatch {
                host: WIRE_VERSION,
                client: proto
            })
        );
    }
    let hello = Hello {
        proto: WIRE_VERSION,
        binary_id: "fixture".to_owned(),
        caps: Vec::new(),
    };
    assert_eq!(admit_hello(&hello, welcome()), Ok(welcome()));
}
