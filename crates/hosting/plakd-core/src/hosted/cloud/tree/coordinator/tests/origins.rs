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

/// A tree whose root runs `turn(50)` for the prompt `first`.
fn running_root(dir: &Path) -> (TreeCoordinator<NativeDatabase>, String) {
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 10);
    send(&tree, "home", 2, root_submission("first", "go"), 20);
    drain(&tree, dir, 20);
    let root = line_object(&line_for_node(ID, ID).unwrap());
    let started = facts(ID, 1, vec![accepted("first", turn(50))]);
    send(&tree, &root, 1, started, 21);
    (tree, root)
}

fn steer(command: &str) -> FeedFact {
    FeedFact::CommandAccepted {
        command_id: CommandId::new(command).unwrap(),
        kind: FeedCommandKind::Steer,
        turn_id: Some(turn(50)),
        sequence: 2,
        operation_id: None,
    }
}

const TURN: &str = "SELECT value FROM session_open_turn_views";

/// The build that keeps origins can be rolled back to this one: it goes on
/// with a tree at revision 4, and drops what was noted of an open turn once
/// it would no longer be true.
#[test]
fn a_tree_at_revision_four_goes_on_without_origins() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let (tree, root) = running_root(dir);
    assert_eq!(tree.schema_revision(), 3);
    drop(tree);
    for table in ["operator_notices", "transcript_rows"] {
        change(
            dir,
            &format!("ALTER TABLE {table} ADD COLUMN origin TEXT"),
            &[],
        );
    }
    change(
        dir,
        "UPDATE cloud_admission SET schema_revision=?1",
        &[Bind::U64(4)],
    );
    change(
        dir,
        "UPDATE session_open_turn_views SET value=json_set(value,'$.attempt','a','$.steers',json('[\"left\"]'))",
        &[],
    );

    let tree = reopen(dir, 30);
    assert_eq!(tree.schema_revision(), 4);
    let noted = texts(dir, TURN)[0].clone().unwrap();
    assert!(noted.contains(r#""steers":["left"]"#), "{noted}");
    send(&tree, &root, 2, facts(ID, 2, vec![steer("next")]), 31);
    let noted = texts(dir, TURN)[0].clone().unwrap();
    assert!(
        !noted.contains("steers") && !noted.contains("attempt"),
        "{noted}"
    );
    let said = says_and_ends(ID, 3, "first", turn(50), "done");
    assert_eq!(
        send(&tree, &root, 3, said, 32).settlement,
        Settlement::Applied(json!(3))
    );
    assert_eq!(texts(dir, "SELECT origin FROM transcript_rows"), [None]);
    assert_eq!(reopen(dir, 40).schema_revision(), 4);

    change(
        dir,
        "UPDATE cloud_admission SET schema_revision=?1",
        &[Bind::U64(5)],
    );
    let opened = TreeCoordinator::open(ID.to_owned(), sql(&dir.join("tree.sqlite")), 50);
    assert!(opened.is_err_and(|error| error.to_string().contains("exceeds readable revision 4")));
}
