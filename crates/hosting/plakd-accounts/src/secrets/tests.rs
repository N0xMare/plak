use super::*;
use crate::home::{self, AccountHome};
use proptest::prelude::*;
use std::fs;
use std::path::Path;
use tempfile::tempdir;

#[test]
fn every_account_remedy_names_the_gateway_command() {
    let directory = tempdir().unwrap();
    let paths = AccountHome::new(directory.path().join("home"));
    let remedies = [
        resolve_api_key(&paths, "codex").unwrap_err(),
        set_api_key(&paths, "codex", zeroize::Zeroizing::new("key".into()))
            .unwrap_err()
            .to_string(),
        AccountAdmissionError::AccountSignedIn {
            account: "codex".into(),
        }
        .to_string(),
    ];
    for remedy in remedies {
        assert!(remedy.contains("`plak-gateway "), "{remedy}");
        assert!(!remedy.contains("plakd"), "{remedy}");
    }
}

#[test]
fn clear_refuses_a_redirected_secrets_directory() {
    let directory = tempdir().unwrap();
    let paths = AccountHome::new(directory.path().join("home"));
    let secrets = home::secrets_dir(paths.home());
    let outside = directory.path().join("outside");
    for account in ["amp", "openai/work"] {
        set_api_key(&paths, account, zeroize::Zeroizing::new("fixture".into())).unwrap();
    }
    fs::rename(&secrets, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &secrets).unwrap();
    for account in ["amp", "openai/work"] {
        assert!(clear_api_key(&paths, account).is_err());
    }
    fs::remove_file(&secrets).unwrap();
    fs::rename(outside, secrets).unwrap();
    for account in ["amp", "openai/work"] {
        assert!(clear_api_key(&paths, account).unwrap());
    }
}

#[test]
fn named_api_keys_are_disjoint_from_defaults_and_siblings() {
    let directory = tempdir().unwrap();
    let paths = AccountHome::new(directory.path().join("home"));
    for vertical in ["openai", "anthropic", "xai-api", "openrouter"] {
        let account = format!("{vertical}/work");
        let sibling = format!("{vertical}/personal");
        assert_eq!(env_var_for_account(&account), None);
        assert!(resolve_api_key(&paths, &account).unwrap().is_none());
        set_api_key(
            &paths,
            &account,
            zeroize::Zeroizing::new((format!("{vertical}-work-key")).to_string()),
        )
        .unwrap();
        set_api_key(
            &paths,
            &sibling,
            zeroize::Zeroizing::new((format!("{vertical}-personal-key")).to_string()),
        )
        .unwrap();
        assert_eq!(
            resolve_api_key(&paths, &account).unwrap().unwrap(),
            format!("{vertical}-work-key")
        );
        assert_eq!(
            resolve_api_key(&paths, &sibling).unwrap().unwrap(),
            format!("{vertical}-personal-key")
        );
        assert_eq!(
            key_status(&paths, &account).unwrap().source,
            KeySource::File
        );
        assert!(clear_api_key(&paths, &account).unwrap());
        assert!(resolve_api_key(&paths, &account).unwrap().is_none());
        assert_eq!(
            resolve_api_key(&paths, &sibling).unwrap().unwrap(),
            format!("{vertical}-personal-key")
        );
    }
}

fn unshadowed_api_key_account() -> Option<&'static str> {
    ["openai", "xai-api", "anthropic", "openrouter"]
        .into_iter()
        .find(|account| {
            env_var_for_account(account).is_some_and(|name| std::env::var_os(name).is_none())
        })
}

#[test]
fn file_round_trip_and_fingerprint() {
    let dir = tempdir().unwrap();
    let paths = AccountHome::new(dir.path().join(".plak"));
    paths.ensure_layout().unwrap();
    let Some(account) = unshadowed_api_key_account() else {
        let error = set_api_key(
            &paths,
            "openai",
            zeroize::Zeroizing::new(("sk-test-secret-key-9999").to_string()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("OPENAI_API_KEY"));
        assert!(error.to_string().contains("still wins over the file store"));
        return;
    };
    set_api_key(
        &paths,
        account,
        zeroize::Zeroizing::new(("sk-test-secret-key-9999").to_string()),
    )
    .unwrap();
    let got = resolve_api_key(&paths, account).unwrap().unwrap();
    assert_eq!(got, "sk-test-secret-key-9999");
    let status = key_status(&paths, account).unwrap();
    assert_eq!(status.source, KeySource::File);
    let fingerprint = status.fingerprint.unwrap();
    assert!(fingerprint.starts_with("sha256:"));
    assert_eq!(fingerprint.len(), "sha256:".len() + 8);
    assert!(!fingerprint.contains("9999"));
    assert!(clear_api_key(&paths, account).unwrap());
}

#[test]
fn xai_api_product_account_shares_only_the_xai_key_store() {
    let dir = tempdir().unwrap();
    let paths = AccountHome::new(dir.path().to_owned());
    paths.ensure_layout().unwrap();
    set_api_key(
        &paths,
        "xai-api",
        zeroize::Zeroizing::new(("offline-fixture-key").to_string()),
    )
    .unwrap();
    assert!(home::api_key_file(paths.home(), "xai").is_file());
    assert!(!home::api_key_file(paths.home(), "xai-api").exists());
    assert!(clear_api_key(&paths, "xai-api").unwrap());
    assert!(!clear_api_key(&paths, "xai-api").unwrap());
    assert_eq!(env_var_for_account("xai-api"), Some("XAI_API_KEY"));
    assert_eq!(env_var_for_account("grok"), None);
}

#[test]
fn the_amp_token_is_a_default_only_service_key_file() {
    use std::os::unix::fs::PermissionsExt as _;

    assert!(is_api_key_account("amp"));
    assert_eq!(env_var_for_account("amp"), Some("AMP_PAT"));
    assert!(!is_api_key_account("amp/work"));
    assert_eq!(env_var_for_account("amp/work"), None);
    // A service key is not a model route.
    assert!("amp".parse::<AccountRef>().is_err());
    let dir = tempdir().unwrap();
    let paths = AccountHome::new(dir.path().join(".plak"));
    paths.ensure_layout().unwrap();
    let key = || zeroize::Zeroizing::new("sgamp_fixture-token".to_owned());
    assert!(set_api_key(&paths, "amp/work", key()).is_err());
    if std::env::var_os("AMP_PAT").is_some() {
        let error = set_api_key(&paths, "amp", key()).unwrap_err();
        assert!(error.to_string().contains("AMP_PAT"));
        return;
    }
    assert_eq!(
        key_status(&paths, "amp").unwrap().source,
        KeySource::Missing
    );
    set_api_key(&paths, "amp", key()).unwrap();
    let file = home::api_key_file(paths.home(), "amp");
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        resolve_api_key(&paths, "amp").unwrap().unwrap(),
        "sgamp_fixture-token"
    );
    let status = key_status(&paths, "amp").unwrap();
    assert_eq!(status.source, KeySource::File);
    assert!(!status.fingerprint.unwrap().contains("fixture"));
    assert!(clear_api_key(&paths, "amp").unwrap());
    assert!(resolve_api_key(&paths, "amp").unwrap().is_none());
}

#[test]
fn rejects_oauth_account_names() {
    let dir = tempdir().unwrap();
    let paths = AccountHome::new(dir.path().join(".plak"));
    assert!(set_api_key(&paths, "grok", zeroize::Zeroizing::new(("x").to_string())).is_err());
    assert!(set_api_key(&paths, "codex", zeroize::Zeroizing::new(("x").to_string())).is_err());
}

#[test]
fn direct_key_file_enforces_raw_size_limit() {
    let Some(account) = unshadowed_api_key_account() else {
        return;
    };
    let dir = tempdir().unwrap();
    let paths = AccountHome::new(dir.path().to_owned());
    paths.ensure_layout().unwrap();
    let path = home::api_key_file(paths.home(), account);

    fs::write(&path, vec![b'x'; MAX_API_KEY_BYTES]).unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert_eq!(
        resolve_api_key(&paths, account).unwrap().unwrap().len(),
        MAX_API_KEY_BYTES
    );
    assert!(file_fingerprint_if_present(&paths, account).is_some());

    fs::write(&path, vec![b'x'; MAX_API_KEY_BYTES + 1]).unwrap();
    assert!(
        resolve_api_key(&paths, account)
            .unwrap_err()
            .contains("too large")
    );
    assert_eq!(file_fingerprint_if_present(&paths, account), None);
}

#[test]
fn secret_names_follow_the_template_name_grammar() {
    for good in ["a", "github", "linear-ws", "a1-b2", &"a".repeat(32)] {
        assert_eq!(validate_secret_name(good), Ok(()), "{good}");
    }
    for bad in [
        "",
        "1a",
        "-a",
        "A",
        "a_b",
        "a.b",
        "a/b",
        "../x",
        &"a".repeat(33),
    ] {
        assert!(validate_secret_name(bad).is_err(), "{bad}");
    }
    assert_eq!(
        validate_secret_name("Bad").unwrap_err(),
        "secret name \"Bad\" must match [a-z][a-z0-9-]{0,31}"
    );
}

#[test]
fn named_api_keys_are_private_files_listed_by_name_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempdir().unwrap();
    let paths = AccountHome::new(dir.path().join("home"));
    let key = |value: &str| zeroize::Zeroizing::new(value.to_owned());
    let openai = Vertical::OpenAi;
    assert_eq!(
        list_shelf_secrets(&paths, openai).unwrap(),
        Vec::<String>::new()
    );
    assert!(resolve_api_key(&paths, "openai/github").unwrap().is_none());
    assert!(!clear_api_key(&paths, "openai/github").unwrap());

    set_api_key(&paths, "openai/github", key("  sk-offline-fixture\n")).unwrap();
    set_api_key(&paths, "openai/linear", key("sk-linear-fixture")).unwrap();
    let file = home::secret_shelf_file(paths.home(), openai, "github");
    assert_eq!(
        file,
        home::secrets_dir(paths.home()).join("api/openai/github.secret")
    );
    let shelf = home::secret_shelf_dir(paths.home(), openai);
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(&shelf), 0o700);
    assert_eq!(
        resolve_api_key(&paths, "openai/github").unwrap().unwrap(),
        "sk-offline-fixture"
    );
    assert_eq!(
        list_shelf_secrets(&paths, openai).unwrap(),
        ["github", "linear"]
    );
    let debug = format!("{:?}", read_shelf_secret(&paths, openai, "github").unwrap());
    assert!(!debug.contains("sk-offline-fixture"), "{debug}");

    // Rotation also works when the private shelf inherits setgid.
    // Match the process's primary group so BSD/macOS chmod keeps S_ISGID under /tmp.
    std::os::unix::fs::chown(&shelf, None, Some(rustix::process::getegid().as_raw())).unwrap();
    fs::set_permissions(&shelf, fs::Permissions::from_mode(0o2700)).unwrap();
    assert_eq!(
        fs::metadata(&shelf).unwrap().permissions().mode() & 0o7777,
        0o2700
    );
    set_api_key(&paths, "openai/github", key("sk-second")).unwrap();
    assert_eq!(
        fs::metadata(&shelf).unwrap().permissions().mode() & 0o7777,
        0o2700
    );
    assert_eq!(
        resolve_api_key(&paths, "openai/github").unwrap().unwrap(),
        "sk-second"
    );
    assert_eq!(fs::read_dir(&shelf).unwrap().count(), 2);

    // A file other users can read is refused, not used.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    let refused = resolve_api_key(&paths, "openai/github").unwrap_err();
    assert!(
        refused.contains("is not a private single-link file"),
        "{refused}"
    );
    assert!(refused.contains("chmod 600"), "{refused}");
    // So is a permissive shelf directory.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&shelf, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        resolve_api_key(&paths, "openai/github")
            .unwrap_err()
            .contains("chmod 700")
    );
    assert!(list_shelf_secrets(&paths, openai).is_err());
    assert!(set_api_key(&paths, "openai/github", key("x")).is_err());
    fs::set_permissions(&shelf, fs::Permissions::from_mode(0o700)).unwrap();

    // A hard link could alias the secret elsewhere: refused too.
    let alias = dir.path().join("alias");
    fs::hard_link(&file, &alias).unwrap();
    assert!(
        resolve_api_key(&paths, "openai/github")
            .unwrap_err()
            .contains("single-link")
    );
    fs::remove_file(&alias).unwrap();

    assert!(clear_api_key(&paths, "openai/github").unwrap());
    assert!(!clear_api_key(&paths, "openai/github").unwrap());
    assert_eq!(list_shelf_secrets(&paths, openai).unwrap(), ["linear"]);

    for (account, value) in [
        ("openai/Bad", "v"),
        ("openai/ok", ""),
        ("openai/ok", "a\u{7}b"),
    ] {
        assert!(
            set_api_key(&paths, account, key(value)).is_err(),
            "{account}"
        );
    }
    let big = "x".repeat(MAX_NAMED_SECRET_BYTES + 1);
    assert!(set_api_key(&paths, "openai/big", key(&big)).is_err());
}

#[test]
fn secret_shelves_accept_owner_read_only_and_refuse_shared_or_unreadable_modes() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempdir().unwrap();
    let paths = AccountHome::new(root.path().join("home"));
    set_api_key(
        &paths,
        "openai/work",
        zeroize::Zeroizing::new("synthetic-secret".to_owned()),
    )
    .unwrap();
    // The runner shelf has no writer here; lay it out as the runner reads it.
    let runner = home::secrets_dir(paths.home()).join("runner");
    fs::create_dir(&runner).unwrap();
    fs::set_permissions(&runner, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(runner.join("work.secret"), "synthetic-secret").unwrap();
    let api = home::secret_shelf_dir(paths.home(), Vertical::OpenAi);
    assert_private_modes(&api, || read_shelf_secret(&paths, Vertical::OpenAi, "work"));
    assert_private_modes(&runner, || {
        private_read::read_runner_secret(paths.home(), "work")
    });
}

/// `read` returns the shelf's `work` secret only while the file is the
/// owner's alone and readable by them.
fn assert_private_modes(shelf: &Path, read: impl Fn() -> Result<Option<NamedSecret>, String>) {
    use std::os::unix::fs::PermissionsExt as _;
    let path = shelf.join("work.secret");
    for mode in [0o400, 0o600] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(read().unwrap().unwrap().expose_secret(), "synthetic-secret");
    }
    for mode in [0o000, 0o200, 0o440, 0o604, 0o644] {
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        assert!(read().is_err(), "{}: {mode:o}", shelf.display());
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(24))]

    #[test]
    fn api_key_file_round_trip_prop(suffix in "[a-zA-Z0-9]{8,32}") {
        let dir = tempdir().unwrap();
        let paths = AccountHome::new(dir.path().join(".plak"));
        paths.ensure_layout().unwrap();
        let key = format!("sk-test-{suffix}");
        if let Some(account) = unshadowed_api_key_account() {
            set_api_key(&paths, account, zeroize::Zeroizing::new(key.clone())).unwrap();
            let got = resolve_api_key(&paths, account).unwrap().unwrap();
            prop_assert_eq!(got, key.clone());
            let status = key_status(&paths, account).unwrap();
            prop_assert_eq!(status.source, KeySource::File);
            let fp = status.fingerprint.unwrap();
            prop_assert!(!fp.contains(&key));
            prop_assert!(clear_api_key(&paths, account).unwrap());
            prop_assert!(resolve_api_key(&paths, account).unwrap().is_none());
        } else {
            let error = set_api_key(&paths, "openai", zeroize::Zeroizing::new(key.clone())).unwrap_err();
            prop_assert!(error.to_string().contains("OPENAI_API_KEY"));
        }
    }
}
