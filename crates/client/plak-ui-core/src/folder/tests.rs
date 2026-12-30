//! One client over a folder that answers as the host's routes do.

use std::cell::RefCell;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use plakd_wire_types::workspace_view::WorkspaceReadError as Error;
use serde_json::json;

use super::*;
use crate::tests::NOW;
use crate::{Action, Client, LinkEvent};

/// The files of a machine, and what git says of them.
#[derive(Default)]
struct Machine {
    files: BTreeMap<&'static str, Vec<u8>>,
    /// Path, state, and the diff's text.
    changes: Vec<(&'static str, &'static str, &'static str)>,
    /// What each route refuses, by route or by route and path.
    refuses: BTreeMap<String, Error>,
    /// The most bytes it sends of a file at once.
    page: usize,
    toplevel: &'static str,
    /// The route and path of each call.
    calls: RefCell<Vec<String>>,
}

impl Machine {
    fn of(files: &[(&'static str, &str)]) -> Self {
        let files = files
            .iter()
            .map(|(path, text)| (*path, text.as_bytes().to_vec()));
        Self {
            files: files.collect(),
            page: 1000,
            toplevel: "/work",
            ..Self::default()
        }
    }

    fn write(&mut self, path: &'static str, text: &str) {
        self.files.insert(path, text.into());
    }

    fn size(&self, path: &str) -> (usize, String) {
        let bytes = &self.files[path];
        (bytes.len(), BASE64_STANDARD.encode(bytes))
    }

    fn answer(&self, call: &Call) -> Result<Value, Error> {
        let body = call.body.as_ref().unwrap();
        let route = call.path.strip_prefix("/api/sessions/a/").unwrap();
        let path = body["path"].as_str().or(body["entry"]["path"].as_str());
        let path = path.unwrap_or("");
        let named = format!("{route} {path}").trim_end().to_owned();
        let named = match body["node"].as_str() {
            Some(node) => format!("{node}: {named}"),
            None => named,
        };
        self.calls.borrow_mut().push(named.clone());
        if let Some(error) = self.refuses.get(route).or(self.refuses.get(&named)) {
            return Err(*error);
        }
        match route {
            "files/list" => Ok(self.list(path)),
            "files/read" => self.read(path, body),
            "changes/status" => Ok(self.status()),
            "changes/diff" => {
                let change = self.changes.iter().find(|change| change.0 == path);
                let text = change.ok_or(Error::Conflict)?.2;
                Ok(json!({"bytes_b64": BASE64_STANDARD.encode(text), "binary": text.is_empty()}))
            }
            other => panic!("{other} is no route"),
        }
    }

    fn list(&self, folder: &str) -> Value {
        let below = if folder == ROOT {
            String::new()
        } else {
            format!("{folder}/")
        };
        let mut entries = BTreeMap::new();
        for path in self.files.keys() {
            let Some(rest) = path.strip_prefix(&below) else {
                continue;
            };
            match rest.split_once('/') {
                Some((name, _)) => entries.insert(format!("{below}{name}"), "directory"),
                None => entries.insert((*path).to_owned(), "file"),
            };
        }
        let entries: Vec<_> = entries
            .iter()
            .map(|(path, kind)| json!({"path": path, "kind": kind}))
            .collect();
        json!({"entries": entries, "summary": {"skipped_entries": 0, "skipped_binary": 0,
            "skipped_oversize": 0, "skipped_changed": 0, "truncated": false,
            "stop_reason": null}})
    }

    fn read(&self, path: &str, body: &Value) -> Result<Value, Error> {
        let bytes = self.files.get(path).ok_or(Error::NotFound)?;
        let (size, digest) = self.size(path);
        let revision = json!({"byte_len": size, "digest": digest});
        let number = |name: &str| usize::try_from(body[name].as_u64().unwrap()).unwrap();
        let start = number("offset");
        assert_eq!(body["expected"].is_null(), start == 0);
        if start > 0 && body["expected"] != revision {
            return Err(Error::ContentChanged);
        }
        let end = size.min(start + self.page.min(number("max_bytes")));
        Ok(json!({"revision": revision, "size": size, "offset": start,
            "bytes_b64": BASE64_STANDARD.encode(&bytes[start..end]),
            "next": (end < size).then_some(end)}))
    }

    fn status(&self) -> Value {
        let entries = self.changes.iter().map(|(path, state, text)| {
            let content = match self.files.get(path) {
                Some(_) => json!({"state": "file", "size": self.size(path).0,
                    "digest": format!("{}{text}", self.size(path).1)}),
                None if *state == "??" => json!({"state": "unsupported"}),
                None => json!({"state": "missing"}),
            };
            json!({"path": path, "state": state, "head_object": null, "index_object": null,
                "content": content})
        });
        let entries: Vec<_> = entries.collect();
        json!({"repository": {"workspace": "/work", "toplevel": self.toplevel, "git_dir": "",
                "common_dir": "", "identity": "", "git_view": true},
            "observation": {"head": null, "index": ""}, "base": "main", "git_view": true,
            "entries": entries, "truncated": false})
    }

    /// Answers `changes` and all that follows. Returns the parts that changed
    /// and what was called, in order.
    fn serve(&self, client: &mut Client, changes: Vec<Change>) -> (Vec<FolderPart>, Vec<String>) {
        let mut queue = VecDeque::from(changes);
        let mut parts = Vec::new();
        while let Some(change) = queue.pop_front() {
            match change {
                Change::Folder(part) => parts.push(part),
                Change::Call { ticket, call } => {
                    let answer = self.answer(&call).map_err(NoAnswer::Unread);
                    let answer = answer.map(|value| Body {
                        value,
                        revision: None,
                    });
                    queue.extend(client.apply(Action::Called { ticket, answer }, NOW));
                    assert!(self.calls.borrow().len() < 5_000, "it asks forever");
                }
                _ => {}
            }
        }
        (parts, self.calls.take())
    }

    fn act(&self, client: &mut Client, action: FolderAction) -> (Vec<FolderPart>, Vec<String>) {
        let changes = client.apply(Action::Folder(action), NOW);
        self.serve(client, changes)
    }

    fn calls(&self, client: &mut Client, action: FolderAction) -> Vec<String> {
        self.act(client, action).1
    }
}

/// A client with session `a` open.
fn client() -> Client {
    let mut client = Client::default();
    client.apply(Action::Link(LinkEvent::Connected(Vec::new())), NOW);
    client.apply(Action::Open("a".into()), NOW);
    client
}

fn unfold(path: &str, open: bool) -> FolderAction {
    let path = path.into();
    FolderAction::Unfold { path, open }
}

fn names(client: &Client, path: &str) -> Option<Vec<String>> {
    let listing = client.folder().listing(path)?.value()?;
    let paths = listing.entries.iter().map(|entry| entry.path.clone());
    Some(paths.collect())
}

fn text(client: &Client) -> &str {
    match client.folder().file().and_then(File::content) {
        Some(Content::Text(text)) => text.as_str(),
        other => panic!("{other:?} is no text"),
    }
}

#[test]
fn a_folder_is_read_only_while_it_is_shown_and_connected() {
    let machine = Machine::of(&[("a.rs", ""), ("src/b.rs", "")]);
    let mut client = client();
    assert_eq!(machine.calls(&mut client, FolderAction::Again), [""; 0]);
    client.apply(Action::Link(LinkEvent::Lost("cut".into())), NOW);
    let shown = machine.calls(&mut client, FolderAction::ShowFiles(true));
    assert_eq!(shown, [""; 0]);
    let changes = client.apply(Action::Link(LinkEvent::Connected(Vec::new())), NOW);
    assert_eq!(machine.serve(&mut client, changes).1, ["files/list ."]);
    assert_eq!(names(&client, ROOT).unwrap(), ["src", "a.rs"]);
    machine.act(&mut client, FolderAction::ShowFiles(false));
    assert_eq!(machine.calls(&mut client, FolderAction::Again), [""; 0]);
    let shown = machine.calls(&mut client, FolderAction::ShowChanges(true));
    assert_eq!(shown, ["changes/status"]);
}

#[test]
fn what_is_shown_is_read_again_after_a_while() {
    let machine = Machine::of(&[("a.rs", "")]);
    let mut client = client();
    let changes = client.apply(Action::Folder(FolderAction::ShowFiles(true)), NOW);
    let [Change::Call { ticket, call }] = &changes[..] else {
        panic!("{changes:?}");
    };
    let answer = Ok(Body {
        value: machine.answer(call).unwrap(),
        revision: None,
    });
    let ticket = *ticket;
    let changes = client.apply(Action::Called { ticket, answer }, NOW);
    let [
        Change::Folder(FolderPart::Tree),
        Change::Wait { ticket, .. },
    ] = changes[..]
    else {
        panic!("{changes:?}");
    };
    machine.calls.take();
    let changes = client.apply(Action::Waited(ticket), NOW);
    let (parts, calls) = machine.serve(&mut client, changes);
    assert_eq!((parts, calls), (vec![], vec!["files/list .".into()]));
    // The wait that is over by the time nothing is shown.
    let changes = client.apply(Action::Folder(FolderAction::Again), NOW);
    machine.serve(&mut client, changes);
    machine.act(&mut client, FolderAction::ShowFiles(false));
    assert_eq!(client.apply(Action::Waited(ticket), NOW), []);
}

#[test]
fn unfolded_folders_stay_and_are_read_again_while_they_are_in_sight() {
    let mut machine = Machine::of(&[("src/a/x.rs", ""), ("src/b/y.rs", ""), ("z.rs", "")]);
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowFiles(true));
    assert_eq!(
        machine.calls(&mut client, unfold("src", true)),
        ["files/list src"]
    );
    machine.act(&mut client, unfold("src/a", true));
    // Folding and unfolding shows what was read.
    machine.act(&mut client, unfold("src/a", false));
    assert_eq!(machine.calls(&mut client, unfold("src/a", true)), [""; 0]);
    let all = ["files/list .", "files/list src", "files/list src/a"];
    assert_eq!(machine.calls(&mut client, FolderAction::Again), all);
    machine.act(&mut client, unfold("src", false));
    assert_eq!(machine.calls(&mut client, FolderAction::Again), all[..1]);
    // What was folded meanwhile is old by now.
    assert_eq!(machine.calls(&mut client, unfold("src", true)), all[1..2]);

    machine.files.remove("src/a/x.rs");
    machine.act(&mut client, FolderAction::Again);
    assert_eq!(names(&client, "src").unwrap(), ["src/b"]);
    assert!(client.folder().listing("src/a").is_none());
    assert!(!client.folder().is_unfolded("src/a"));
}

#[test]
fn a_file_is_read_as_far_as_it_is_wanted() {
    // Pages of 5 bytes cut the last character, and a line end, in two.
    let mut machine = Machine::of(&[("a.txt", "one\r\ntwo\r\n  é\nend")]);
    machine.page = 5;
    machine.write("b.txt", "1234é\nx\n");
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowFiles(true));
    let calls = machine.calls(&mut client, FolderAction::OpenFile("a.txt".into()));
    assert_eq!(calls, ["files/read a.txt"]);
    assert_eq!(text(&client), "one\r\n");
    assert!(!client.folder().file().unwrap().whole());
    assert_eq!(machine.calls(&mut client, FolderAction::ReadTo(2)).len(), 1);
    assert_eq!(text(&client), "one\r\ntwo\r\n");
    assert_eq!(machine.calls(&mut client, FolderAction::ReadTo(1)), [""; 0]);
    machine.act(&mut client, FolderAction::ReadTo(usize::MAX));
    let file = client.folder().file().unwrap();
    assert!(file.whole());
    let Some(Content::Text(text)) = file.content() else {
        panic!("no text");
    };
    let lines: Vec<_> = (0..5).map(|at| text.line(at)).collect();
    let all = [Some("one"), Some("two"), Some("  é"), Some("end"), None];
    assert_eq!((lines, text.lines()), (all.to_vec(), 4));
    assert_eq!(text.span(2), Some(10..14));
    let places = [0, 4, 5, 14, 15].map(|offset| text.line_of(offset));
    assert_eq!(places, [0, 0, 1, 2, 3]);

    machine.act(&mut client, FolderAction::OpenFile("b.txt".into()));
    machine.act(&mut client, FolderAction::ReadTo(9));
    assert_eq!(self::text(&client), "1234é\nx\n");
}

#[test]
fn a_file_that_changed_stays_until_as_much_of_it_was_read_again() {
    let mut machine = Machine::of(&[("a.txt", "1\n2\n3\n4\n")]);
    machine.page = 2;
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowFiles(true));
    machine.act(&mut client, FolderAction::OpenFile("a.txt".into()));
    machine.act(&mut client, FolderAction::ReadTo(3));
    let read = |calls: &[String]| {
        calls
            .iter()
            .filter(|call| *call == "files/read a.txt")
            .count()
    };
    // One byte tells that it is the same.
    let (parts, calls) = machine.act(&mut client, FolderAction::Again);
    assert_eq!((parts, read(&calls)), (vec![], 1));
    let version = |client: &Client| client.folder().file().unwrap().version();
    assert_eq!(version(&client), 0);

    machine.write("a.txt", "5\n6\n7\n8\n");
    let mut changes = VecDeque::from(client.apply(Action::Folder(FolderAction::Again), NOW));
    let mut seen = vec![(0, text(&client).to_owned())];
    while let Some(change) = changes.pop_front() {
        if let Change::Call { ticket, call } = change {
            let value = machine.answer(&call).unwrap();
            let answer = Ok(Body {
                value,
                revision: None,
            });
            changes.extend(client.apply(Action::Called { ticket, answer }, NOW));
            seen.push((version(&client), text(&client).to_owned()));
        }
    }
    seen.dedup();
    // That it is another is known before that is shown.
    let shown = [(0, "1\n2\n3\n"), (1, "1\n2\n3\n"), (2, "5\n6\n7\n")];
    assert_eq!(seen, shown.map(|(version, text)| (version, text.into())));

    // Changed again before the reader goes on, which only adds to it.
    machine.write("a.txt", "5\n6\n7\nd\n");
    machine.act(&mut client, FolderAction::ReadTo(4));
    assert_eq!((version(&client), text(&client)), (4, "5\n6\n7\nd\n"));

    // It changes while the first page is read, so there is nothing newer.
    let route = "files/read a.txt".to_owned();
    machine.refuses.insert(route.clone(), Error::ContentChanged);
    machine.act(&mut client, FolderAction::Again);
    assert_eq!((version(&client), text(&client)), (5, "5\n6\n7\nd\n"));
    machine.refuses.remove(&route);

    machine.files.remove("a.txt");
    machine.act(&mut client, FolderAction::Again);
    assert_eq!(text(&client), "5\n6\n7\nd\n");
    let file = client.folder().file().unwrap();
    assert_eq!((file.error(), file.version()), (Some("it is not there"), 6));
    machine.write("a.txt", "5\n6\n7\nd\n");
    let (parts, _) = machine.act(&mut client, FolderAction::Again);
    assert!(parts.contains(&FolderPart::File));
    assert_eq!(client.folder().file().unwrap().error(), None);
}

#[test]
fn a_file_that_never_rests_is_not_read_forever() {
    let machine = RefCell::new(Machine::of(&[("a.log", "1\n2\n3\n")]));
    machine.borrow_mut().page = 2;
    let mut client = client();
    machine
        .borrow()
        .act(&mut client, FolderAction::ShowFiles(true));
    machine
        .borrow()
        .act(&mut client, FolderAction::OpenFile("a.log".into()));
    let action = Action::Folder(FolderAction::ReadTo(99));
    let mut changes = VecDeque::from(client.apply(action, NOW));
    let mut calls = 0;
    while let Some(change) = changes.pop_front() {
        let Change::Call { ticket, call } = change else {
            continue;
        };
        calls += 1;
        assert!(calls < 10, "it asks forever");
        machine
            .borrow_mut()
            .write("a.log", &format!("{calls}\n").repeat(5));
        let answer = machine.borrow().answer(&call).map_err(NoAnswer::Unread);
        let answer = answer.map(|value| Body {
            value,
            revision: None,
        });
        changes.extend(client.apply(Action::Called { ticket, answer }, NOW));
    }
    let file = client.folder().file().unwrap();
    assert_eq!(file.error(), Some("it keeps changing while it is read"));
}

#[test]
fn only_text_and_pictures_are_read_to_their_end() {
    let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0; 30]].concat();
    let mut machine = Machine::of(&[]);
    machine.page = 16;
    machine.files.insert("a.png", png.clone());
    machine.files.insert("b.bin", vec![0; 40]);
    // Not UTF-8, but nothing says that it is no text.
    machine.files.insert("c.txt", b"caf\xe9\n".to_vec());
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowFiles(true));
    let mut open = |path: &str| {
        machine.act(&mut client, FolderAction::OpenFile(path.into()));
        let file = client.folder().file().unwrap();
        (file.content().unwrap().clone(), file.whole(), file.size())
    };
    assert_eq!(open("a.png"), (Content::Image(png), true, Some(38)));
    assert_eq!(open("b.bin"), (Content::Binary, false, Some(40)));
    let (Content::Text(text), true, _) = open("c.txt") else {
        panic!("no text");
    };
    assert_eq!(text.line(0), Some("caf\u{fffd}"));
}

const PATCH: &str = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1,3 +1,3 @@\n same\n\
    --- was\n+is\n+more\n";

#[test]
fn changes_are_counted_for_what_is_on_screen_and_only_when_they_differ() {
    let mut machine = Machine::of(&[("a.rs", "a"), ("b.rs", "b"), ("c.rs", "c")]);
    machine.changes = vec![
        ("a.rs", ".M", PATCH),
        ("b.rs", "A.", PATCH),
        ("c.rs", "??", ""),
        ("d.rs", ".D", PATCH),
    ];
    let mut client = client();
    let calls = machine.calls(&mut client, FolderAction::ShowChanges(true));
    // The first is chosen, for there to be something to see.
    assert_eq!(calls, ["changes/status", "changes/diff a.rs"]);
    assert_eq!(client.folder().change(), Some("a.rs"));
    let calls = machine.calls(&mut client, FolderAction::SeeChanges(1..3));
    assert_eq!(calls, ["changes/diff b.rs", "files/read c.rs"]);
    let folder = client.folder();
    let lines = ["a.rs", "b.rs", "c.rs", "d.rs"].map(|path| folder.lines(path));
    assert_eq!(lines, [Some((2, 1)), Some((2, 1)), Some((1, 0)), None]);

    let calls = machine.calls(&mut client, FolderAction::OpenChange("c.rs".into()));
    assert_eq!(calls, [""; 0]);
    let made = client.folder().diff().unwrap().value().unwrap();
    assert_eq!(
        made.patch.as_deref().unwrap(),
        "diff --git \"a/c.rs\" \"b/c.rs\"\nnew file mode 100644\n--- /dev/null\n\
         +++ \"b/c.rs\"\n\
         @@ -0,0 +1,1 @@\n+c\n\\ No newline at end of file\n"
    );
    // The patch of one that is out of sight is gone, but not its lines.
    let shown = |client: &Client, path| {
        let diff = client.folder().diffs.get(path).unwrap().value().unwrap();
        (diff.lines, diff.patch.is_some())
    };
    assert_eq!(shown(&client, "a.rs"), (Some((2, 1)), false));
    assert_eq!(shown(&client, "b.rs"), (Some((2, 1)), true));

    let (parts, calls) = machine.act(&mut client, FolderAction::Again);
    assert_eq!((parts, calls), (vec![], vec!["changes/status".into()]));
    machine.write("c.rs", "c\nd\n");
    let calls = machine.calls(&mut client, FolderAction::Again);
    assert_eq!(calls, ["changes/status", "files/read c.rs"]);
    assert_eq!(client.folder().lines("c.rs"), Some((2, 0)));
    machine.changes.remove(2);
    machine.act(&mut client, FolderAction::Again);
    assert_eq!(client.folder().change(), Some("a.rs"));
    assert_eq!(client.folder().lines("c.rs"), None);
}

#[test]
fn a_file_s_name_adds_no_lines_to_its_diff() {
    let name = "x\n@@ -1 +1 @@\n-forged\n+fake\n.txt";
    let mut machine = Machine::of(&[(name, "actual\n")]);
    machine.changes = vec![(name, "??", "")];
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowChanges(true));
    assert_eq!(client.folder().lines(name), Some((1, 0)));
    let patch = client.folder().diff().unwrap().value().unwrap();
    let patch = patch.patch.as_deref().unwrap();
    assert_eq!(
        patch.lines().skip(4).collect::<Vec<_>>(),
        ["@@ -0,0 +1,1 @@", "+actual"]
    );
}

#[test]
fn a_change_that_moves_on_is_asked_again_once() {
    let mut machine = Machine::of(&[("a.rs", "a")]);
    machine.changes = vec![("a.rs", ".M", PATCH)];
    let refused = "changes/diff a.rs".to_owned();
    machine.refuses.insert(refused.clone(), Error::Conflict);
    let mut client = client();
    let calls = machine.calls(&mut client, FolderAction::ShowChanges(true));
    let twice = ["changes/status", "changes/diff a.rs"].repeat(2);
    assert_eq!(calls, twice);
    let error = client.folder().diff().unwrap().error();
    assert_eq!(
        error,
        Some("the files keep changing while they are compared")
    );
    machine.refuses.remove(&refused);
    machine.act(&mut client, FolderAction::Again);
    assert_eq!(client.folder().lines("a.rs"), Some((2, 1)));
    assert_eq!(client.folder().diff().unwrap().error(), None);
}

#[test]
fn what_the_host_cannot_compare_says_why_without_asking() {
    let mut machine = Machine::of(&[("a.rs", "a"), ("big.txt", &"x".repeat(2000))]);
    machine.changes = vec![("new", "??", ""), ("a.rs", ".M", PATCH)];
    machine.toplevel = "/";
    let mut client = client();
    let calls = machine.calls(&mut client, FolderAction::ShowChanges(true));
    assert_eq!(calls, ["changes/status"]);
    let error = |client: &Client| client.folder().diff().unwrap().error().unwrap().to_owned();
    assert!(error(&client).contains("new folder"));
    machine.act(&mut client, FolderAction::OpenChange("a.rs".into()));
    assert!(error(&client).contains("top folder"));
    // A new file that takes more than one page.
    machine.changes = vec![("big.txt", "??", "")];
    machine.act(&mut client, FolderAction::Again);
    assert_eq!(error(&client), "the change is too large to show");
}

#[test]
fn a_folder_without_git_has_no_changes_and_no_error() {
    let mut machine = Machine::of(&[]);
    let mut client = client();
    let route = "changes/status".to_owned();
    machine.refuses.insert(route.clone(), Error::NotARepository);
    machine.act(&mut client, FolderAction::ShowChanges(true));
    assert_eq!(client.folder().changes().value(), Some(&None));
    machine.refuses.insert(route, Error::VcsUnsupported);
    machine.act(&mut client, FolderAction::Again);
    assert!(client.folder().changes().error().unwrap().contains("jj"));
}

#[test]
fn an_offline_machine_keeps_what_was_read() {
    let mut machine = Machine::of(&[("a.rs", "a"), ("src/b.rs", "")]);
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowFiles(true));
    machine.act(&mut client, unfold("src", true));
    machine.act(&mut client, FolderAction::OpenFile("a.rs".into()));
    for route in ["files/list", "files/read"] {
        machine
            .refuses
            .insert(route.into(), Error::RunnerUnavailable);
    }
    machine.act(&mut client, FolderAction::Again);
    let offline = Some("the machine is offline");
    assert_eq!(client.folder().unreachable(), offline);
    assert_eq!(names(&client, "src").unwrap(), ["src/b.rs"]);
    assert_eq!(text(&client), "a");
    machine.refuses.clear();
    machine.act(&mut client, FolderAction::Again);
    assert_eq!(client.folder().unreachable(), None);
}

#[test]
fn a_file_is_found_by_its_name_in_every_folder() {
    let machine = Machine::of(&[
        ("a/deep/down/main.rs", ""),
        ("a/domain.rs", ""),
        ("b/main/lib.rs", ""),
        ("c/x.rs", ""),
        ("d/x.rs", ""),
        ("e/x.rs", ""),
        ("f/my_api_notes.md", ""),
    ]);
    let mut client = client();
    let mut changes = VecDeque::new();
    for action in [FolderAction::ShowFiles(true), FolderAction::Find(true)] {
        changes.extend(client.apply(Action::Folder(action), NOW));
    }
    let mut most = 0;
    while let Some(change) = changes.pop_front() {
        let Change::Call { ticket, call } = change else {
            continue;
        };
        assert!(client.folder().finding());
        let waiting = changes.iter();
        let waiting = waiting.filter(|change| matches!(change, Change::Call { .. }));
        most = most.max(waiting.count() + 1);
        let value = machine.answer(&call).unwrap();
        let answer = Ok(Body {
            value,
            revision: None,
        });
        changes.extend(client.apply(Action::Called { ticket, answer }, NOW));
    }
    assert_eq!((most, machine.calls.take().len()), (AT_ONCE, 10));
    let folder = client.folder();
    assert!(!folder.finding() && !folder.partly_found());
    assert_eq!(
        folder.find("MAIN", 9),
        [
            "a/deep/down/main.rs",
            "a/domain.rs",
            "b/main/lib.rs",
            "f/my_api_notes.md"
        ]
    );
    assert_eq!(folder.find("ma in", 1), ["a/deep/down/main.rs"]);
    assert_eq!(folder.find("mapi", 9), ["f/my_api_notes.md"]);
    assert_eq!(folder.find("", 99).len(), 7);
}

#[test]
fn a_search_asks_once_for_a_folder_that_is_refused() {
    let mut machine = Machine::of(&[("a/x.rs", ""), ("src/b.rs", "")]);
    let src = "files/list src".to_owned();
    machine.refuses.insert(src.clone(), Error::PermissionDenied);
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowFiles(true));
    let calls = machine.calls(&mut client, FolderAction::Find(true));
    assert_eq!(calls, ["files/list a", "files/list src"]);
    assert!(!client.folder().finding() && client.folder().partly_found());
    // The user asks for it, and then for all of them.
    assert_eq!(machine.calls(&mut client, unfold("src", true)), [&*src]);
    machine.refuses.clear();
    machine.act(&mut client, FolderAction::Again);
    assert_eq!(client.folder().find("b.rs", 9), ["src/b.rs"]);
    assert!(!client.folder().partly_found());
}

#[test]
fn a_search_waits_for_an_offline_machine_and_goes_on_after_it() {
    let mut machine = Machine::of(&[("a/x.rs", ""), ("src/b.rs", "")]);
    for folder in ["a", "src"] {
        let call = format!("files/list {folder}");
        machine.refuses.insert(call, Error::RunnerUnavailable);
    }
    let mut client = client();
    let mut changes = VecDeque::new();
    for action in [FolderAction::ShowFiles(true), FolderAction::Find(true)] {
        changes.extend(client.apply(Action::Folder(action), NOW));
    }
    let mut wait = None;
    while let Some(change) = changes.pop_front() {
        match change {
            Change::Call { ticket, call } => {
                let answer = machine.answer(&call).map_err(NoAnswer::Unread);
                let answer = answer.map(|value| Body {
                    value,
                    revision: None,
                });
                changes.extend(client.apply(Action::Called { ticket, answer }, NOW));
                assert!(machine.calls.borrow().len() < 5, "it asks forever");
            }
            Change::Wait { ticket, .. } => wait = Some(ticket),
            _ => {}
        }
    }
    assert!(client.folder().partly_found());
    machine.refuses.clear();
    let changes = client.apply(Action::Waited(wait.unwrap()), NOW);
    machine.serve(&mut client, changes);
    assert_eq!(client.folder().find("b.rs", 9), ["src/b.rs"]);
    assert!(!client.folder().partly_found());
}

#[test]
fn a_search_stops_while_the_files_are_hidden() {
    let machine = Machine::of(&[("a/b/c/x.rs", ""), ("d/e/y.rs", "")]);
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowFiles(true));
    let running = client.apply(Action::Folder(FolderAction::Find(true)), NOW);
    let hidden = machine.calls(&mut client, FolderAction::ShowFiles(false));
    assert_eq!(hidden, [""; 0]);
    // Only what was asked for before still comes.
    let calls = machine.serve(&mut client, running).1;
    assert_eq!(calls, ["files/list a", "files/list d"]);
    assert_eq!(machine.calls(&mut client, FolderAction::Again), [""; 0]);
    // What was found before that is old by now.
    let calls = machine.calls(&mut client, FolderAction::ShowFiles(true));
    assert_eq!(calls.len(), 6, "{calls:?}");
    assert_eq!(client.folder().find("x.rs", 9), ["a/b/c/x.rs"]);
}

#[test]
fn a_search_reads_only_so_many_folders() {
    let mut machine = Machine::of(&[]);
    for at in 0..3_000 {
        let path = format!("{}/{at}/a.rs", at % 5);
        machine.write(path.leak(), "");
    }
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowFiles(true));
    let calls = machine.calls(&mut client, FolderAction::Find(true));
    // And the folder itself, read before.
    assert_eq!(calls.len() + 1, SEARCHED);
    assert!(client.folder().partly_found());
}

#[test]
fn a_search_is_done_anew_when_all_is_read_again() {
    let mut machine = Machine::of(&[("src/a.rs", ""), ("src/deep/b.rs", "")]);
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowFiles(true));
    machine.act(&mut client, FolderAction::Find(true));
    machine.files.remove("src/a.rs");
    machine.write("src/deep/new.rs", "");
    let calls = machine.calls(&mut client, FolderAction::Again);
    assert_eq!(calls.len(), 3, "{calls:?}");
    let found = client.folder().find(".rs", 9);
    assert_eq!(found, ["src/deep/b.rs", "src/deep/new.rs"]);
}

#[test]
fn a_sub_agents_folder_starts_anew_and_late_answers_are_for_nobody() {
    let machine = Machine::of(&[("a.rs", "a")]);
    let mut client = client();
    machine.act(&mut client, FolderAction::ShowFiles(true));
    let late = client.apply(Action::Folder(FolderAction::OpenFile("a.rs".into())), NOW);
    let of = FolderAction::Of(Some("c1".into()));
    let (parts, calls) = machine.act(&mut client, of);
    assert_eq!(parts, [FolderPart::All, FolderPart::Tree]);
    assert_eq!(calls, ["c1: files/list ."]);
    assert_eq!(machine.serve(&mut client, late).0, [FolderPart::File; 1]);
    assert!(client.folder().file().is_none());
    assert_eq!(client.folder().agent(), Some("c1"));
    // The next session starts with its root agent's.
    let changes = client.apply(Action::Open("b".into()), NOW);
    assert!(client.folder().agent().is_none() && names(&client, ROOT).is_none());
    let asked = changes.iter().any(|change| {
        matches!(change, Change::Call { call, .. } if call.path == "/api/sessions/b/files/list")
    });
    assert!(asked, "{changes:?}");
}

#[test]
fn a_refusal_names_its_reason_and_an_old_host_is_told_apart() {
    let refused = |status, path: &str, body: &str| {
        let (path, body) = (path.into(), body.into());
        NoAnswer::from(plak_client::Error::Http { status, path, body })
    };
    let route = "/api/sessions/a/files/list";
    for (status, body, error) in [
        (404, r#"{"error":"not_found"}"#, Error::NotFound),
        (
            503,
            r#"{"error":"runner_unavailable"}"#,
            Error::RunnerUnavailable,
        ),
        (404, "", Error::Unsupported),
    ] {
        assert_eq!(refused(status, route, body), NoAnswer::Unread(error));
    }
    // The same words from another route are not of the folder.
    let other = refused(404, "/api/settings", r#"{"error":"not_found"}"#);
    assert!(matches!(other, NoAnswer::Missing(_)));
}

#[test]
fn a_text_names_a_file_only_when_it_looks_like_one() {
    let named = |said| file_named(said, "/work/plak/");
    for (said, path, line) in [
        ("src/main.rs", "src/main.rs", None),
        ("./src/main.rs:12", "src/main.rs", Some(12)),
        ("src/main.rs:12:5", "src/main.rs", Some(12)),
        ("src/main.rs:12-20", "src/main.rs", Some(12)),
        ("src/main.rs#L12", "src/main.rs", Some(12)),
        ("/work/plak/src/main.rs", "src/main.rs", None),
        ("Cargo.toml", "Cargo.toml", None),
        ("bin/plak:3", "bin/plak", Some(3)),
        ("app/[id]/page.tsx", "app/[id]/page.tsx", None),
    ] {
        assert_eq!(named(said), Some((path.to_owned(), line)), "{said}");
    }
    for said in [
        "tree.last_activity()",
        "Vec::new",
        "and/or",
        "localhost:8080",
        "127.0.0.1:8080",
        "https://ampcode.com/a.rs",
        "/etc/passwd.md",
        "/work/plaked/a.rs",
        "../a.rs",
        "src//a.rs",
        "cargo test a.rs",
        "a.rs:0",
        "",
    ] {
        assert_eq!(named(said), None, "{said}");
    }
    // Where the agent works is not known yet.
    assert_eq!(file_named("/etc/a.rs", ""), None);
}
