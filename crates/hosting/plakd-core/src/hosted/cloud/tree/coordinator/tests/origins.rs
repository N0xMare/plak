//! What a tree stores of where its transcript rows came from.

use super::*;

/// Runs `statement` on `dir`'s store.
fn change(dir: &Path, statement: &str, binds: &[Bind<'_>]) {
    sql(&dir.join("tree.sqlite"))
        .transaction(|tx| tx.run(statement, binds).map(drop))
        .unwrap();
}

/// The first column of each row `statement` selects from `dir`'s store.
fn texts(dir: &Path, statement: &str) -> Vec<Option<String>> {
    let mut found = Vec::new();
    sql(&dir.join("tree.sqlite"))
        .transaction(|tx| {
            tx.visit(statement, &[], |row| {
                let text = (!row.is_null(0)?).then(|| row.text(0).map(str::to_owned));
                found.push(text.transpose()?);
                Ok(())
            })
        })
        .unwrap();
    found
}

const FIRST: &str = "00000000-0000-4000-8000-000000000501";
const SECOND: &str = "00000000-0000-4000-8000-000000000502";
const THIRD: &str = "00000000-0000-4000-8000-000000000503";

fn steer(command: &str, turn: TurnId) -> FeedFact {
    FeedFact::CommandAccepted {
        command_id: CommandId::new(command).unwrap(),
        kind: FeedCommandKind::Steer,
        turn_id: Some(turn),
        sequence: 2,
        operation_id: None,
    }
}

fn revision(dir: &Path, revision: u64) {
    let statement = "UPDATE cloud_admission SET schema_revision=?1";
    change(dir, statement, &[Bind::U64(revision)]);
}

const TURN: &str = "SELECT value FROM session_open_turn_views";
const ROWS: &str = "SELECT origin FROM transcript_rows ORDER BY anchor";
const NOTICES: &str = "SELECT origin FROM operator_notices ORDER BY anchor";

/// A tree stored before origins gains them in place. What it holds stays
/// without one, and so do the steers of a turn that was open then, whose order
/// nobody noted.
#[test]
fn a_tree_from_before_origins_gains_them() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    send(&tree, "home", 2, root_submission(FIRST, "go"), 20);
    drain(&tree, dir, 20);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    let started = facts(ID, 1, vec![accepted(FIRST, turn(50))]);
    send(&tree, &root, 1, started, 21);
    drop(tree);
    for table in ["operator_notices", "transcript_rows"] {
        change(dir, &format!("ALTER TABLE {table} DROP COLUMN origin"), &[]);
    }
    let older = "UPDATE session_open_turn_views SET value=json_remove(value,'$.steers')";
    change(dir, older, &[]);
    revision(dir, 3);

    let tree = reopen(dir, 30);
    assert_eq!(tree.schema_revision(), 4);
    send(
        &tree,
        &root,
        2,
        facts(ID, 2, vec![steer(SECOND, turn(50))]),
        31,
    );
    let noted = texts(dir, TURN)[0].clone().unwrap();
    assert!(!noted.contains("steers"), "{noted}");
    let said = says_and_ends(ID, 3, FIRST, turn(50), "done");
    send(&tree, &root, 3, said, 32);
    assert_eq!(texts(dir, ROWS), [None]);

    // The next turn notes them, also across a restart.
    send(&tree, "home", 3, root_submission(THIRD, "more"), 40);
    drain(&tree, dir, 40);
    let next = vec![accepted(THIRD, turn(51)), steer(SECOND, turn(51))];
    send(&tree, &root, 4, facts(ID, 4, next), 41);
    drop(tree);
    assert_eq!(reopen(dir, 50).schema_revision(), 4);
    let noted = texts(dir, TURN)[0].clone().unwrap();
    assert!(
        noted.contains(&format!(r#""steers":["{SECOND}"]"#)),
        "{noted}"
    );

    revision(dir, 5);
    let opened = TreeCoordinator::open(ID.to_owned(), sql(&dir.join("tree.sqlite")), 60);
    assert!(opened.is_err_and(|error| error.to_string().contains("exceeds readable revision 4")));
}

/// A prompt the line refuses, and a message it says nothing more of, are
/// named by the notice that tells the user. Clients go by its words.
#[test]
fn the_notice_of_a_refused_message_names_it() {
    let late = "the session moved on before it arrived";
    for (outcome, why) in [
        (None, late),
        (Some("outcome_unknown"), "its outcome is unknown"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let tree = reopen(dir, 10);
        create(&tree, None);
        drain(&tree, dir, 10);
        send(&tree, "home", 2, root_submission(FIRST, "go"), 20);
        let refused = tree
            .alarm(20)
            .unwrap()
            .into_iter()
            .find(|delivery| decode::<CommandEffect>(&delivery.envelope.body).is_ok())
            .unwrap();
        let mut receipt = fake_line(dir, &refused, false, false);
        if let Some(outcome) = outcome {
            receipt.settlement = Settlement::Applied(json!(outcome));
        }
        tree.acknowledge(&receipt, 20).unwrap();
        assert_eq!(
            texts(dir, NOTICES),
            [Some(format!(r#"{{"message":"{FIRST}"}}"#))]
        );
        // Only a client that asks hears of it.
        for asks in [true, false] {
            let read = json!({"attachment": 1, "generation": "2", "seq": 0, "row_origins": asks});
            let view = tree.wire_attach(ID, &serde_json::from_value(read).unwrap());
            let sent = serde_json::to_string(&view.unwrap().unwrap()).unwrap();
            let says = format!("prompt was not admitted: {why}");
            assert!(sent.contains(&says), "{sent}");
            assert_eq!(sent.contains(FIRST), asks, "{sent}");
        }
    }
}

/// So does the notice of a session whose line never started, unless several
/// messages waited for it: a row has one origin.
#[test]
fn the_notice_of_a_line_that_never_started_names_the_message_that_waited() {
    for waiting in [&[FIRST][..], &[FIRST, SECOND]] {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let tree = reopen(dir, 10);
        create(&tree, Some(seed_fixture()));
        for (seq, message) in (2..).zip(waiting) {
            let sent = send(&tree, "home", seq, root_submission(message, "go"), 11);
            assert_eq!(sent.settlement, Settlement::Applied(json!(message)));
        }
        drain(&tree, dir, 11);
        let line = line_for_node(ID, ID).unwrap();
        let refusal = TreeRequest::SeedRefused {
            line: line.clone(),
            reason: "source head is not exportable".to_owned(),
        };
        send(&tree, &line_object(&line), 1, refusal, 22);
        let named = (waiting.len() == 1).then(|| format!(r#"{{"message":"{FIRST}"}}"#));
        assert_eq!(texts(dir, NOTICES).last(), Some(&named), "{waiting:?}");
    }
}
