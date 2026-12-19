use super::ResolvedProtocol;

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
