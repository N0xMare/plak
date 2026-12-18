use super::{
    CompositionSelection, OpenRouterRoutingSelection, ProtocolSelection, ResolvedProtocol,
    TargetSelection, WIRE_RESOLUTION_REVISION, WireBinding,
};

const COMPOSITIONS: [CompositionSelection; 4] = [
    CompositionSelection::Direct,
    CompositionSelection::FollowCatalog,
    CompositionSelection::CodeModeJs,
    CompositionSelection::CodeModePy,
];
const PROTOCOLS: [ProtocolSelection; 4] = [
    ProtocolSelection::Auto,
    ProtocolSelection::Chat,
    ProtocolSelection::Responses,
    ProtocolSelection::Messages,
];

#[test]
fn config_labels_round_trip_through_the_binding_vocabulary() {
    for composition in COMPOSITIONS {
        assert_eq!(
            CompositionSelection::parse_config(composition.as_str()),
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
        assert_eq!(CompositionSelection::parse_config(token), Ok(expected));
        let quoted = format!("\"{token}\"");
        let read: CompositionSelection = serde_json::from_str(&quoted).unwrap();
        assert_eq!(read, expected, "{token} loads from a stored record");
        assert!(serde_json::from_str::<plakd_wire_types::CompositionSelection>(&quoted).is_err());
    }
    assert!(CompositionSelection::parse_config("js_ptc").is_err());
    for protocol in PROTOCOLS {
        assert_eq!(ProtocolSelection::parse(protocol.as_str()), Ok(protocol));
        let wire = plakd_wire_types::ProtocolSelection::from(protocol);
        assert_eq!(wire.as_str(), protocol.as_str());
        assert_eq!(ProtocolSelection::from(wire), protocol);
    }
}

#[test]
fn wire_binding_resolves_once_and_validates_its_revision() {
    for protocol in PROTOCOLS {
        let binding = WireBinding::resolve(protocol);
        assert_eq!(binding.resolution_revision, WIRE_RESOLUTION_REVISION);
        assert!(binding.validate().is_ok());
        let expected = match protocol {
            ProtocolSelection::Auto | ProtocolSelection::Chat => ResolvedProtocol::Chat,
            ProtocolSelection::Responses => ResolvedProtocol::Responses,
            ProtocolSelection::Messages => ResolvedProtocol::Messages,
        };
        assert_eq!(binding.resolved, expected);
        let decoded: WireBinding =
            serde_json::from_str(&serde_json::to_string(&binding).unwrap()).unwrap();
        assert_eq!(decoded, binding);
    }
    let mut stale = WireBinding::resolve(ProtocolSelection::Auto);
    stale.resolution_revision = "other".into();
    assert!(stale.validate().is_err());
    let mut contradicted = WireBinding::resolve(ProtocolSelection::Responses);
    contradicted.resolved = ResolvedProtocol::Chat;
    assert!(contradicted.validate().is_err());
}

#[test]
fn target_selection_persists_its_exact_serde_shape() {
    let native: TargetSelection = serde_json::from_str("\"native\"").unwrap();
    assert_eq!(native, TargetSelection::Native);
    assert_eq!(
        serde_json::to_string(&TargetSelection::NativePriority).unwrap(),
        "\"native_priority\""
    );
    assert_eq!(
        serde_json::from_str::<TargetSelection>("\"native_ultrafast\"").unwrap(),
        TargetSelection::NativeUltrafast
    );
    let openrouter = TargetSelection::OpenRouter {
        wire: WireBinding::resolve(ProtocolSelection::Messages),
        routing: OpenRouterRoutingSelection::GatewayManaged,
    };
    let encoded = serde_json::to_string(&openrouter).unwrap();
    assert_eq!(
        encoded,
        r#"{"open_router":{"wire":{"selection":"messages","resolved":"messages","resolution_revision":"plak-openrouter-wire-resolution-v1"},"routing":"gateway_managed"}}"#
    );
    let decoded: TargetSelection = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, openrouter);
    assert!(decoded.validate().is_ok());
    assert!(serde_json::from_str::<TargetSelection>(r#"{"open_router":{"wire":{"selection":"auto","resolved":"chat","resolution_revision":"plak-openrouter-wire-resolution-v1"},"routing":"gateway_managed","extra":1}}"#).is_err());
}
