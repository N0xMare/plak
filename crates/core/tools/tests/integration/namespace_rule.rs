//! Completeness and determinism of the namespace clash rule.

#![allow(clippy::expect_used, reason = "integration tests")]

use plakous_model::ToolName;
use plakous_tools::{
    NamespaceClashReason, NamespacePresentation, PresentationProvider, resolve_namespace,
};

fn name(value: &str) -> ToolName {
    ToolName::new(value).expect("valid tool name")
}

fn p(id: &'static str, exposed: &str, slots: &[&str]) -> NamespacePresentation {
    NamespacePresentation::new(
        PresentationProvider::Pack(id),
        name(exposed),
        slots.iter().map(|slot| name(slot)),
    )
}

/// The first clash in declaration order is the one reported, whatever the
/// names sort to.
#[test]
fn the_first_reported_clash_is_in_declaration_order() {
    let clash = resolve_namespace(&[
        p("z1", "zz", &["s1"]),
        p("z2", "zz", &["s2"]),
        p("a1", "aa", &["s3"]),
        p("a2", "aa", &["s4"]),
    ])
    .expect_err("two clashes");
    assert_eq!(clash.name().as_str(), "zz");
    assert_eq!(clash.first(), PresentationProvider::Pack("z1"));
    assert_eq!(clash.second(), PresentationProvider::Pack("z2"));
}

#[test]
fn partially_shared_slots_are_same_slot() {
    let clash = resolve_namespace(&[p("a", "run", &["s1", "s2"]), p("b", "run", &["s2", "s3"])])
        .expect_err("shared slot s2");
    assert_eq!(clash.reason(), NamespaceClashReason::SameSlot);
}
