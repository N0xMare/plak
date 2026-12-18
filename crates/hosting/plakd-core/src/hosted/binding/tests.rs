use super::{CompositionSelection, ResolvedProtocol};

const COMPOSITIONS: [CompositionSelection; 4] = [
    CompositionSelection::Direct,
    CompositionSelection::FollowCatalog,
    CompositionSelection::CodeModeJs,
    CompositionSelection::CodeModePy,
];

#[test]
fn config_labels_round_trip_through_the_binding_vocabulary() {
    for composition in COMPOSITIONS {
        assert_eq!(
            CompositionSelection::parse(composition.as_str()),
            Ok(composition)
        );
        let wire = plakd_wire_types::CompositionSelection::from(composition);
        assert_eq!(wire.as_str(), composition.as_str());
        assert_eq!(CompositionSelection::from(wire), composition);
        assert_eq!(
            serde_json::to_string(&composition).unwrap(),
            serde_json::to_string(&wire).unwrap(),
            "config and protocol serialize the same label"
        );
    }
    assert_eq!(
        CompositionSelection::parse("plakous-default"),
        Ok(CompositionSelection::FollowCatalog),
        "plakous-default is an explicit CLI token as well as the default"
    );
    assert!(
        CompositionSelection::parse("follow-catalog").is_err(),
        "the retired follow-catalog spelling is refused everywhere"
    );
    // Tree `sessions` rows and version-15 exports hold these; settings,
    // which spell the wire type, refuse them.
    for (token, expected) in [
        ("native-ptc", CompositionSelection::CodeModeJs),
        ("js-ptc", CompositionSelection::CodeModeJs),
        ("py-ptc", CompositionSelection::CodeModePy),
        ("py-sdk", CompositionSelection::CodeModePy),
    ] {
        assert_eq!(CompositionSelection::parse(token), Ok(expected));
        let quoted = format!("\"{token}\"");
        let read: CompositionSelection = serde_json::from_str(&quoted).unwrap();
        assert_eq!(read, expected, "{token} loads from a stored record");
        assert!(serde_json::from_str::<plakd_wire_types::CompositionSelection>(&quoted).is_err());
    }
    assert!(CompositionSelection::parse("js_ptc").is_err());
}

/// An `OpenRouter` line resolves `auto` to chat once; an explicit choice
/// keeps its wire.
#[test]
fn a_protocol_selection_resolves_to_one_wire() {
    use plakd_wire_types::ProtocolSelection as Selection;
    for (selection, expected) in [
        (Selection::Auto, ResolvedProtocol::Chat),
        (Selection::Chat, ResolvedProtocol::Chat),
        (Selection::Responses, ResolvedProtocol::Responses),
        (Selection::Messages, ResolvedProtocol::Messages),
    ] {
        assert_eq!(ResolvedProtocol::for_selection(selection), expected);
    }
}
