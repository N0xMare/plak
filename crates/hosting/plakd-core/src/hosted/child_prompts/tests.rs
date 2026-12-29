use super::*;

const KINDS: [ChildAssignmentStartKind; 3] = [
    ChildAssignmentStartKind::Direct,
    ChildAssignmentStartKind::CodeModeJs,
    ChildAssignmentStartKind::CodeModePy,
];

fn start<'a>(
    kind: ChildAssignmentStartKind,
    tier: AgentTier,
    schema: Option<&'a str>,
    workspace: ChildWorkspace<'a>,
) -> ChildAssignmentStart<'a> {
    ChildAssignmentStart {
        kind,
        template: "reviewer",
        tier,
        description: "",
        prompt: "check it",
        schema,
        workspace,
        message: None,
    }
}

/// A child without an output schema is told its final message is the
/// result, in every composition, and is never told to call a tool it is
/// not given.
#[test]
fn a_freeform_start_names_no_submit_tool_or_token() {
    for kind in KINDS {
        let rendered = start(
            kind,
            AgentTier::ReadOnly,
            None,
            ChildWorkspace::Shared("/repo"),
        )
        .render();
        assert!(rendered.contains("final message"), "{rendered}");
        for absent in ["submit_result", "turn_token", "Turn token", "schema", "{"] {
            assert!(!rendered.contains(absent), "{absent} in {rendered}");
        }
    }
}

/// A schema-bound child is told its schema and its own composition's call
/// form, with no token to copy.
#[test]
fn a_schema_start_names_its_composition_call_and_no_token() {
    let schema = r#"{"type":"object","properties":{"ok":{"type":"boolean"}}}"#;
    for (kind, call, other) in [
        (
            ChildAssignmentStartKind::Direct,
            "call submit_result with the result object as its arguments",
            "tools.submit_result",
        ),
        (
            ChildAssignmentStartKind::CodeModeJs,
            "await tools.submit_result({...}) in a cell",
            "keyword arguments",
        ),
        (
            ChildAssignmentStartKind::CodeModePy,
            "await submit_result(field=value, ...) in a cell",
            "tools.submit_result",
        ),
    ] {
        let rendered = start(
            kind,
            AgentTier::Mutate,
            Some(schema),
            ChildWorkspace::Shared("/repo"),
        )
        .render();
        assert!(rendered.contains(call), "{rendered}");
        assert!(!rendered.contains(other), "{other} in {rendered}");
        assert!(rendered.contains(schema));
        assert!(!rendered.contains("turn_token") && !rendered.contains("output_json"));
    }
}

/// The Start names the workspace the child actually has: a forked child is
/// not told it shares the parent's checkout, and a child on another runner
/// is told the machine and directory.
#[test]
fn the_start_names_the_childs_actual_workspace() {
    let shared = start(
        ChildAssignmentStartKind::Direct,
        AgentTier::Mutate,
        None,
        ChildWorkspace::Shared("/repo"),
    )
    .render();
    assert!(shared.contains("Workspace: /repo (your parent's checkout, shared)"));
    assert!(shared.ends_with(PLAK_CHILD_TIER_LINE_MUTATE));

    let fork = start(
        ChildAssignmentStartKind::Direct,
        AgentTier::Mutate,
        None,
        ChildWorkspace::Fork("/repo/.plak/copies/c1"),
    )
    .render();
    assert!(fork.contains("Workspace: /repo/.plak/copies/c1 (your own fork)"));
    assert!(fork.ends_with(PLAK_CHILD_TIER_LINE_MUTATE_FORK));
    assert!(!fork.contains("live checkout") && !fork.contains("shared"));

    let remote = start(
        ChildAssignmentStartKind::CodeModeJs,
        AgentTier::ReadOnly,
        None,
        ChildWorkspace::Directory {
            machine: Some("mac"),
            path: "/Users/me/src/app",
        },
    )
    .render();
    assert!(remote.contains("Machine: mac\nWorkspace: /Users/me/src/app\n"));
    assert!(remote.ends_with(PLAK_CHILD_TIER_LINE_READ_ONLY_DIRECTORY));
    assert!(!remote.contains("live checkout"));

    let local_directory = start(
        ChildAssignmentStartKind::Direct,
        AgentTier::ReadOnly,
        None,
        ChildWorkspace::Directory {
            machine: None,
            path: "/srv/other",
        },
    )
    .render();
    assert!(local_directory.contains("Workspace: /srv/other\n"));
    assert!(!local_directory.contains("Machine:"));
}

/// Exactly one tier line, and only `mutate` lines allow file writes.
#[test]
fn each_tier_and_workspace_renders_one_tier_line() {
    for workspace in [
        ChildWorkspace::Shared("/repo"),
        ChildWorkspace::Fork("/copy"),
        ChildWorkspace::Directory {
            machine: None,
            path: "/dir",
        },
    ] {
        for tier in [AgentTier::ReadOnly, AgentTier::Execute, AgentTier::Mutate] {
            let line = child_tier_line(tier, workspace);
            assert_eq!(line.matches("Your tier is").count(), 1);
            assert_eq!(
                line.contains("File-writing tools are not presented"),
                tier != AgentTier::Mutate,
                "{line}"
            );
        }
    }
}

#[test]
fn a_message_rides_after_the_assignment() {
    let mut start = start(
        ChildAssignmentStartKind::Direct,
        AgentTier::ReadOnly,
        None,
        ChildWorkspace::Shared("/repo"),
    );
    start.message = Some("hello");
    let rendered = start.render();
    assert!(rendered.ends_with("\n\nMessage:\nhello"));
    for placeholder in [
        "{template}",
        "{tier}",
        "{workspace_line}",
        "{tier_line}",
        "{description}",
        "{prompt}",
        "{result}",
    ] {
        assert!(!rendered.contains(placeholder), "{placeholder}");
    }
}

#[test]
fn submit_nudge_escalates_once_and_names_no_token() {
    assert_eq!(SubmitNudge::after(0), SubmitNudge::Reminder);
    assert_eq!(SubmitNudge::after(1), SubmitNudge::Reminder);
    assert_eq!(SubmitNudge::after(2), SubmitNudge::Force);
    for nudge in [SubmitNudge::Reminder, SubmitNudge::Force] {
        let rendered = nudge.render("{\"type\":\"object\"}");
        assert!(rendered.contains("{\"type\":\"object\"}"));
        assert!(!rendered.contains("turn_token") && !rendered.contains("{schema}"));
    }
}

/// Up to 500 characters the notice has the whole message; past that its
/// first 300 and last 150, counting characters and not bytes.
#[test]
fn a_notice_quotes_500_characters_whole_and_cuts_a_longer_message() {
    let whole = "é".repeat(500);
    assert_eq!(cut_user_message(&whole), whole);
    let long = format!("{}{}{}", "a".repeat(300), "é".repeat(51), "z".repeat(150));
    assert_eq!(
        cut_user_message(&long),
        format!(
            "{} [… 51 characters left out …] {}",
            "a".repeat(300),
            "z".repeat(150)
        )
    );
    let notice = user_message_notice("c4", "use {agent}");
    assert!(notice.contains("your sub-agent c4"), "{notice}");
    assert!(notice.ends_with("use {agent}"), "{notice}");
}
