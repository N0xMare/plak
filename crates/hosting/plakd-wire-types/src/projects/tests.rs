use serde_json::json;

use super::*;

#[test]
fn an_address_git_could_misread_is_refused() {
    for address in [
        "https://github.com/o/r",
        "https://github.com/o/r.git",
        "https://git.example.com:8443/team/r.git",
        "ssh://git@github.com/o/r.git",
        "ssh://git.example.com:2222/o/r",
        "git@github.com:o/r.git",
        "file:///srv/git/r.git",
    ] {
        let repository = Repository::parse(address).unwrap();
        assert_eq!(
            (repository.as_str(), repository.directory()),
            (address, "r")
        );
    }
    for address in [
        "",
        "--upload-pack=touch /tmp/x",
        "-oProxyCommand=x@h:o/r",
        "-v@h:o/r",
        "ssh://-v@h/o/r",
        "ext::sh -c id",
        "ext::sh%20-c%20id@h:o/r",
        "https://token@github.com/o/r",
        "https://user:token@github.com/o/r",
        "ssh://git:secret@github.com/o/r",
        "http://github.com/o/r",
        "git://github.com/o/r",
        "https://-oProxyCommand=x/o/r",
        "ssh://-oProxyCommand=x/o/r",
        "git@-oProxyCommand=x:o/r",
        "https://github.com/o/r?token=1",
        "https://github.com/o/r#x",
        "https://github.com/o/../r",
        "https://github.com/o/..",
        "https://github.com/o/.git",
        "https://github.com/o/-r",
        "https://github.com",
        "https://github.com/",
        "file://host/srv/r",
        // git decodes these to `..`, after the path was checked as written.
        "file:///srv/%2e%2e/r",
        "file:///srv/%2E%2e%2fr",
        "@h:o/r",
        "ssh://@h/o/r",
        "/srv/git/r",
        "./r",
        "github.com:o/r",
        "https://github.com/o/r\n--config=x",
        "https://github.com/o/$(id)",
        "https://github.com:0/o/r",
        "https://github.com:99999/o/r",
    ] {
        assert!(Repository::parse(address).is_err(), "{address}");
        assert!(
            serde_json::from_value::<Repository>(json!(address)).is_err(),
            "{address}"
        );
    }
    assert!(Repository::parse(&format!("https://h/{}", "a/".repeat(600))).is_err());
}

#[test]
fn two_addresses_of_one_repository_share_a_key() {
    let key = |address: &str| Repository::parse(address).unwrap().key();
    let https = key("https://github.com/Owner/Repo.git");
    assert_eq!(https, "github.com/owner/repo");
    for same in [
        "https://GitHub.com/owner/repo",
        "git@github.com:Owner/Repo.git",
        "ssh://git@github.com:22/owner/repo/",
    ] {
        assert_eq!(key(same), https, "{same}");
    }
    // Elsewhere two paths that differ in case can be two repositories.
    assert_ne!(key("https://h.example/A/r"), key("https://h.example/a/r"));
    assert_ne!(
        key("https://h.example:8443/a/r"),
        key("https://h.example/a/r")
    );
    assert_ne!(key("file:///srv/a/r"), key("file:///srv/b/r"));
    // Only the port a scheme has anyway goes unsaid.
    let plain = key("https://h.example/a/r");
    assert_eq!(key("https://h.example:443/a/r"), plain);
    assert_eq!(key("ssh://git@h.example:22/a/r"), plain);
    assert_ne!(key("https://h.example:22/a/r"), plain);
    assert_ne!(key("ssh://git@h.example:443/a/r"), plain);
}

#[test]
fn a_draft_names_one_folder_per_machine() {
    let draft = |change: serde_json::Value| {
        let mut body = json!({"name":"Plak","repository":"https://github.com/o/r"});
        for (key, value) in change.as_object().unwrap() {
            body[key] = value.clone();
        }
        serde_json::from_value::<ProjectDraft>(body)
            .unwrap()
            .validate()
    };
    let folder = |machine: &str, path: &str| json!({"runner_id":machine,"path":path});
    assert_eq!(draft(json!({})), Ok(()));
    assert_eq!(
        draft(json!({"folders":[folder("a","/r"),folder("b","/r")],
            "profile":"coder","needs":["macos","nvidia-gpu"]})),
        Ok(())
    );
    for refused in [
        json!({"name":" "}),
        json!({"name":"a\nb"}),
        json!({"name":"x".repeat(129)}),
        json!({"profile":""}),
        json!({"needs":["macOS"]}),
        json!({"needs":[""]}),
        json!({"needs":vec!["a"; 17]}),
        json!({"folders":[folder("a","/r"),folder("a","/s")]}),
        json!({"folders":[folder("a","r")]}),
        json!({"folders":[folder("","/r")]}),
    ] {
        assert!(draft(refused.clone()).is_err(), "{refused}");
    }
}

#[test]
fn machine_reads_say_how_they_ended() {
    let spelled = |read: &MachineRead<CloneListing>| serde_json::to_value(read).unwrap();
    assert_eq!(
        spelled(&MachineRead::Answered(CloneListing::default())),
        json!({"kind":"answered","answer":{"clones":[],"truncated":false}})
    );
    assert_eq!(
        spelled(&MachineRead::Refused("outside_roots".into())),
        json!({"kind":"refused","answer":"outside_roots"})
    );
    assert_eq!(
        spelled(&MachineRead::Unsupported),
        json!({"kind":"unsupported"})
    );
    assert_eq!(
        spelled(&MachineRead::Unavailable),
        json!({"kind":"unavailable"})
    );
}
