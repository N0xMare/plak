use super::*;
use crate::hosted::runtime::host_loop::HostStep;
use crate::hosted::runtime::recover_tests::{script, scripted_host_with};
use crate::hosted::runtime::test_kit::TestExtension;
use crate::hosted::sessions::queue;
use crate::hosted::surface_protocol::HostEvent;
use serde_json::json;

type Host<'a> = RootActor<'a, TestExtension>;

fn answers(
    root: &std::path::Path,
    count: usize,
) -> crate::hosted::runtime::HostConfig<TestExtension> {
    let steps: Vec<_> = (0..count)
        .map(|turn| json!({"output": {"text": format!("answer {turn}")}}))
        .collect();
    scripted_host_with(root, script(&json!(steps))).0
}

fn step(host: &mut Host<'_>) -> HostStep {
    host.block(async |host| host.next_prompt(None).await)
        .unwrap()
}

/// Runs the prompt `step` chose and returns its queued item's text.
fn run(host: &mut Host<'_>, step: HostStep) -> String {
    let HostStep::Prompt {
        text,
        queued_delivery,
        user_echoed,
    } = step
    else {
        panic!("expected a started prompt");
    };
    host.block(async |host| {
        host.run_prompt(text.clone(), queued_delivery, user_echoed, None)
            .await
    })
    .unwrap();
    text
}

/// Selects and runs the next prompt.
fn run_next(host: &mut Host<'_>) -> String {
    let next = step(host);
    run(host, next)
}

fn queued(host: &Host<'_>) -> Vec<String> {
    host.role
        .config
        .session
        .pending_queue
        .iter()
        .map(|item| item.text.clone())
        .collect()
}

fn held_notices(
    events: &crate::hosted::surface_protocol::HostEventReceiver<TestExtension>,
) -> usize {
    events
        .try_iter()
        .filter(|event| matches!(event, HostEvent::Row(row) if format!("{row:?}").contains(HELD_FOR_UPGRADE)))
        .count()
}

#[test]
fn prompts_during_a_hold_queue_and_the_release_admits_them_in_order() {
    let root = tempfile::tempdir().unwrap();
    let config = answers(root.path(), 3);
    let hold = config.state_roots.admission_hold().clone();
    let (actions, action_rx) =
        crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let (event_tx, events) = crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = Host::open_blocking(
        config,
        &action_rx,
        crate::hosted::runtime::Sender::over(event_tx),
        None,
    )
    .unwrap();
    let session = host.role.config.session.id.clone();

    // A turn admitted before the hold runs to its end.
    actions.send(UserAction::Prompt("before".into())).unwrap();
    let first = step(&mut host);
    hold.hold();
    assert_eq!(run(&mut host, first), "before");

    actions.send(UserAction::Prompt("one".into())).unwrap();
    assert!(matches!(step(&mut host), HostStep::Continue));
    actions.send(UserAction::Prompt("two".into())).unwrap();
    assert!(matches!(step(&mut host), HostStep::Continue));
    assert!(matches!(step(&mut host), HostStep::Continue));
    assert_eq!(queued(&host), ["one", "two"]);
    let ids: Vec<_> = host
        .role
        .config
        .session
        .pending_queue
        .iter()
        .map(|item| item.id.clone())
        .collect();
    assert_eq!(
        hold.recorded()[&session],
        ids,
        "the host can carry what it holds"
    );
    assert_eq!(
        held_notices(&events),
        2,
        "each held prompt says why it waits"
    );

    hold.release();
    assert_eq!(run_next(&mut host), "one");
    assert_eq!(run_next(&mut host), "two");
    assert_eq!(queued(&host), [] as [String; 0]);
    assert!(matches!(step(&mut host), HostStep::Continue));
    host.block(async |host| host.release().await).unwrap();
}

#[test]
fn a_carried_hold_admits_exactly_its_items_from_a_paused_queue() {
    let root = tempfile::tempdir().unwrap();
    let config = answers(root.path(), 1);
    let hold = config.state_roots.admission_hold().clone();
    let (_actions, action_rx) =
        crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let (event_tx, _events) =
        crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = Host::open_blocking(
        config,
        &action_rx,
        crate::hosted::runtime::Sender::over(event_tx),
        None,
    )
    .unwrap();
    let session = host.role.config.session.id.clone();
    let paused =
        queue::enqueue(&mut host.role.config.session.pending_queue, "paused before").unwrap();
    let carried = queue::enqueue(&mut host.role.config.session.pending_queue, "carried").unwrap();
    host.role.config.session.queue_drain_state = SessionQueueDrainState::RestoredPaused;
    host.role
        .config
        .store
        .save(&mut host.role.config.session)
        .unwrap();

    hold.carry([(session.clone(), vec![carried.id.clone()])].into());
    hold.hold();
    assert!(matches!(step(&mut host), HostStep::Continue));
    assert_eq!(hold.recorded()[&session], std::slice::from_ref(&carried.id));

    hold.release();
    assert_eq!(run_next(&mut host), "carried");
    assert!(matches!(step(&mut host), HostStep::Continue));
    assert_eq!(
        queued(&host),
        [paused.text],
        "work paused before the hold still waits for the operator"
    );
    assert_eq!(hold.recorded(), std::collections::BTreeMap::new());
    host.block(async |host| host.release().await).unwrap();
}

#[test]
fn the_release_follows_the_live_queue_order_and_later_prompts_queue_behind() {
    let root = tempfile::tempdir().unwrap();
    let config = answers(root.path(), 3);
    let hold = config.state_roots.admission_hold().clone();
    let (actions, action_rx) =
        crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let (event_tx, _events) =
        crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = Host::open_blocking(
        config,
        &action_rx,
        crate::hosted::runtime::Sender::over(event_tx),
        None,
    )
    .unwrap();
    hold.hold();
    actions.send(UserAction::Prompt("one".into())).unwrap();
    assert!(matches!(step(&mut host), HostStep::Continue));
    actions.send(UserAction::Prompt("two".into())).unwrap();
    assert!(matches!(step(&mut host), HostStep::Continue));
    let second = host.role.config.session.pending_queue[1].clone();
    actions
        .send(UserAction::MoveQueued {
            id: second.id.clone(),
            revision: second.revision,
            new_index: 0,
        })
        .unwrap();
    assert!(matches!(step(&mut host), HostStep::Continue));
    assert_eq!(queued(&host), ["two", "one"]);

    hold.release();
    host.sync_upgrade_hold();
    assert!(
        host.queues_behind_hold(),
        "until the release starts what it held, a new idle prompt queues behind it"
    );
    assert_eq!(run_next(&mut host), "two");
    actions.send(UserAction::Prompt("three".into())).unwrap();
    assert_eq!(run_next(&mut host), "one");
    assert!(!host.queues_behind_hold());
    assert_eq!(run_next(&mut host), "three");
    host.block(async |host| host.release().await).unwrap();
}

#[test]
fn an_operator_quit_during_the_hold_forgets_what_it_held() {
    let root = tempfile::tempdir().unwrap();
    let config = answers(root.path(), 1);
    let hold = config.state_roots.admission_hold().clone();
    let (actions, action_rx) =
        crate::hosted::surface_protocol::user_action_channel::<TestExtension>();
    let (event_tx, _events) =
        crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    let mut host = Host::open_blocking(
        config,
        &action_rx,
        crate::hosted::runtime::Sender::over(event_tx),
        None,
    )
    .unwrap();
    hold.hold();
    actions.send(UserAction::Prompt("one".into())).unwrap();
    assert!(matches!(step(&mut host), HostStep::Continue));
    assert_eq!(hold.recorded().len(), 1);
    actions.send(UserAction::Quit).unwrap();
    assert!(matches!(step(&mut host), HostStep::Quit));
    assert_eq!(hold.recorded(), std::collections::BTreeMap::new());
    assert_eq!(queued(&host), ["one"], "the prompt stays queued, paused");
    host.block(async |host| host.release().await).unwrap();
}
