use super::*;

#[test]
fn preview_redaction_mebibyte_smoke() {
    let input = "ordinary readable text ".repeat(48_000);
    assert!(input.len() >= 1024 * 1024);
    let started = std::time::Instant::now();
    assert_eq!(text(&input), input);
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn escaped_quote_assignment_is_redacted_in_raw_text() {
    let raw = r#"{"cmd":"export API_TOKEN=\"hunter2hunter2\""#;
    let redacted = text(raw);
    assert!(!redacted.contains("hunter2"), "{redacted}");
    assert!(redacted.contains("[redacted]"), "{redacted}");
    assert_eq!(text(&redacted), redacted);
    let parsed = text(r#"export API_TOKEN="hunter2hunter2""#);
    assert!(!parsed.contains("hunter2"), "{parsed}");
}

#[test]
fn assignment_rule_stays_fast_on_a_long_backslash_run() {
    let input = format!("password={}", "\\".repeat(200_000));
    // CPU time, not wall time. The regex crate's linear scan of this run is
    // milliseconds of CPU; a backtracking scan is not. Wall time under gate
    // load includes time the scheduler stole and is not the contract.
    let started = process_cpu_time();
    let redacted = text(&input);
    let spent = process_cpu_time().saturating_sub(started);
    assert!(
        spent < std::time::Duration::from_secs(1),
        "backslash run used {spent:?} of CPU"
    );
    assert_eq!(redacted, "password=[redacted]");
    assert_eq!(text(&redacted), redacted);
}

fn process_cpu_time() -> std::time::Duration {
    use std::time::Duration;

    use nix::sys::resource::{UsageWho, getrusage};
    use nix::sys::time::TimeValLike as _;

    let usage = getrusage(UsageWho::RUSAGE_SELF).expect("process CPU time");
    let micros = usage
        .user_time()
        .num_microseconds()
        .saturating_add(usage.system_time().num_microseconds());
    Duration::from_micros(u64::try_from(micros).unwrap_or(0))
}

#[test]
fn credential_key_redacts_string_and_number_leaves_at_any_depth() {
    let mut value = serde_json::json!({
        "password": ["hunter2hunter2", 7],
        "api_key": {"v": "hunter3hunter3", "n": 1, "ok": false, "z": null},
        "cmd": "export API_TOKEN=\"hunter2hunter2\"",
        "token": ["readable"],
        "secret": false,
        "input_tokens": 123
    });
    json(&mut value);
    let rendered = value.to_string();
    assert!(
        !rendered.contains("hunter2") && !rendered.contains("hunter3"),
        "{rendered}"
    );
    assert_eq!(
        value["password"],
        serde_json::json!(["[redacted]", "[redacted]"])
    );
    assert_eq!(value["api_key"]["v"], "[redacted]");
    assert_eq!(value["api_key"]["n"], "[redacted]");
    assert_eq!(value["api_key"]["ok"], false);
    assert_eq!(value["api_key"]["z"], Value::Null);
    assert_eq!(value["token"], serde_json::json!(["[redacted]"]));
    assert_eq!(value["secret"], false);
    assert_eq!(value["input_tokens"], 123);
    let cmd = value["cmd"].as_str().expect("cmd");
    assert!(!cmd.contains("hunter2"), "{cmd}");
}

#[test]
fn token_shaped_keys_use_the_text_rules_in_both_json_paths() {
    let key = concat!("sk-live", "abcdefghijklmnopqrstuvwx");
    let url = "https://user:hunter2hunter2@example.invalid/x";
    let value = serde_json::json!({
        "env": {key: true, url: 1, "PATH": "/bin"},
        "dup": {"[redacted]": "first", key: "second"}
    });
    let mut redacted = value.clone();
    json(&mut redacted);
    let rendered = redacted.to_string();
    assert!(!rendered.contains("abcdefghijklmnop"), "{rendered}");
    assert!(!rendered.contains("hunter2"), "{rendered}");
    assert_eq!(redacted["env"]["[redacted]"], true);
    assert_eq!(
        redacted["env"]["https://user:[redacted]@example.invalid/x"],
        1
    );
    assert_eq!(redacted["env"]["PATH"], "/bin");
    assert_eq!(redacted["dup"], serde_json::json!({"[redacted]": "first"}));

    let (pretty, clipped) = pretty_bounded(&value, 1_000_000);
    assert!(!clipped);
    assert!(!pretty.contains("abcdefghijklmnop"), "{pretty}");
    assert!(!pretty.contains("hunter2"), "{pretty}");
    assert!(pretty.contains("\"[redacted]\": \"first\""), "{pretty}");
    assert!(!pretty.contains("second"), "{pretty}");
    let reparsed: Value = serde_json::from_str(&pretty).expect("pretty is JSON");
    assert_eq!(reparsed, redacted);
}

#[test]
fn pretty_bounded_matches_json_redaction_and_stops_without_the_tail() {
    let value = serde_json::json!({
        "cmd": "cargo test",
        "n": 1,
        "ok": true,
        "empty": {},
        "items": [null, "a\"b"],
        "api_key": {"v": "hunter2hunter2", "n": 3}
    });
    let mut redacted = value.clone();
    json(&mut redacted);
    let (pretty, clipped) = pretty_bounded(&value, 1_000_000);
    assert!(!clipped);
    assert_eq!(pretty, format!("{redacted:#}"));
    assert!(!pretty.contains("hunter2"));

    // The tail past the limit is never visited. Redacting each of these
    // strings is a pass of every text rule, so walking the whole array
    // would cost far more CPU than the bound; the clipped prefix is a few
    // hundred strings.
    let huge = serde_json::json!({"v": vec!["token=abcdefgh12345678"; 200_000]});
    let started = process_cpu_time();
    let (prefix, clipped) = pretty_bounded(&huge, 8 * 1024);
    let spent = process_cpu_time().saturating_sub(started);
    assert!(clipped);
    assert!(prefix.len() <= 8 * 1024);
    assert!(
        spent < std::time::Duration::from_millis(250),
        "bounded pretty of a long array used {spent:?} of CPU"
    );
}

/// A private key cut before its END is redacted from its BEGIN to the end
/// of the text; a whole key before it is redacted alone, and redacting the
/// result again changes nothing.
#[test]
fn a_private_key_without_its_end_is_redacted_to_the_end() {
    let body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";
    let cut = format!("cat > key <<EOF\n-----BEGIN RSA PRIVATE KEY-----\n{body}");
    assert_eq!(text(&cut), "cat > key <<EOF\n[redacted]");
    let whole = format!(
        "-----BEGIN PRIVATE KEY-----\n{body}\n-----END PRIVATE KEY-----\nkept\n\
         -----BEGIN OPENSSH PRIVATE KEY-----\n{body}"
    );
    let redacted = text(&whole);
    assert_eq!(redacted, "[redacted]\nkept\n[redacted]");
    assert_eq!(text(&redacted), redacted);
}

#[test]
fn gateway_keys_cookies_and_oauth_params_are_redacted_idempotently() {
    let cases = [
        (
            "plak-gateway-key: plakgw1.host.secretvalue123",
            "plak-gateway-key: [redacted]",
        ),
        (
            "Set-Cookie: sid=topsecret; HttpOnly",
            "Set-Cookie: [redacted]",
        ),
        (
            "caller key plakgw1.host-a.BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc leaked",
            "caller key [redacted] leaked",
        ),
        (
            "https://example.invalid/cb?code=oauthcode123&state=ok",
            "https://example.invalid/cb?code=[redacted]&state=ok",
        ),
        (
            "grant_type=refresh_token&refresh_token=rt123&client_secret=cs456",
            "grant_type=refresh_token&refresh_token=[redacted]&client_secret=[redacted]",
        ),
        (
            "code=authcode99&grant_type=authorization_code",
            "code=[redacted]&grant_type=authorization_code",
        ),
        (
            "refresh_token=short1&client_secret=sec2",
            "refresh_token=[redacted]&client_secret=[redacted]",
        ),
    ];
    for (input, expected) in cases {
        let redacted = text(input);
        assert_eq!(redacted, expected, "{input}");
        assert_eq!(text(&redacted), redacted, "idempotent: {input}");
    }
    // Plain status prose is not misclassified as an OAuth code.
    let prose = "exit code=1 status=200";
    assert_eq!(text(prose), prose);
}

/// Each command holds `hunter2` as the secret and shows nothing of it.
#[test]
fn a_command_shows_no_value_that_its_name_calls_secret() {
    let cases = [
        (
            "export AWS_SECRET_ACCESS_KEY=hunter2",
            "export AWS_SECRET_ACCESS_KEY=[redacted]",
        ),
        ("SECRET_KEY=hunter2 ./run", "SECRET_KEY=[redacted] ./run"),
        (
            "export PRIVATE_KEY=-hunter2",
            "export PRIVATE_KEY=[redacted]",
        ),
        (
            "export API_KEY_PROD=hunter2; ls",
            "export API_KEY_PROD=[redacted]; ls",
        ),
        (
            "PGPASSWORD=hunter2 psql -h db",
            "PGPASSWORD=[redacted] psql -h db",
        ),
        (
            "export TOKEN=\"my hunter2 token\" && ls",
            "export TOKEN=\"[redacted]\" && ls",
        ),
        ("TOKEN='my hunter2'\"'\"'s' ls", "TOKEN='[redacted]' ls"),
        (
            "deploy --password=\"my hunter2 pass\" -v",
            "deploy --password=\"[redacted]\" -v",
        ),
        (
            "deploy --password=hunter2 -v",
            "deploy --password=[redacted] -v",
        ),
        (
            "deploy --password hunter2 -v",
            "deploy --password [redacted] -v",
        ),
        (
            "deploy --api-key 'a hunter2' -v",
            "deploy --api-key '[redacted]' -v",
        ),
        (
            "deploy --token \\\n  hunter2 -v",
            "deploy --token \\\n  [redacted] -v",
        ),
        (
            "docker run -e \"DB_PASSWORD=hunter2\" -e \"X=1\" db",
            "docker run -e \"DB_PASSWORD=[redacted]\" -e \"X=1\" db",
        ),
        (
            "bash -c \"TOKEN=\\\"a hunter2\\\" ./run\"",
            "bash -c \"TOKEN=[redacted]\"",
        ),
        (
            "curl -u admin:hunter2 https://x.test",
            "curl -u admin:[redacted] https://x.test",
        ),
        (
            "curl -s \"https://x.test/?a=1&b=2\" \\\n --user 'me:hunter2'",
            "curl -s \"https://x.test/?a=1&b=2\" \\\n --user 'me:[redacted]'",
        ),
        (
            "curl 'https://x.test/?page=2&apikey=hunter2'",
            "curl 'https://x.test/?page=2&apikey=[redacted]'",
        ),
        (
            "curl 'https://x.test/?page=2&auth=hunter2'",
            "curl 'https://x.test/?page=2&auth=[redacted]'",
        ),
        (
            "echo hi\nAuthorization: hunter2",
            "echo hi\nAuthorization: [redacted]",
        ),
    ];
    for (input, expected) in cases {
        let shown = command(input);
        assert_eq!(shown, expected);
        assert_eq!(command(&shown), shown, "idempotent: {input}");
    }
}

/// Each command holds `demo` and `end` as parts of its secrets.
#[test]
fn a_command_hides_whole_arguments_and_every_secret() {
    let cases = [
        // One argument, however it is quoted.
        (
            "curl -u 'me:demo end' x.test",
            "curl -u 'me:[redacted]' x.test",
        ),
        ("curl -ume:demo\\ end x.test", "curl -ume:[redacted] x.test"),
        (
            "curl -sSfu \"me:demo end\" x.test",
            "curl -sSfu \"me:[redacted]\" x.test",
        ),
        (
            "env PASSWORD=ab'demo-end' prog",
            "env PASSWORD=[redacted] prog",
        ),
        (
            "deploy --password=demo\"end\"",
            "deploy --password=[redacted]",
        ),
        (
            "MYSQL_PASSWORD=demo\"end\" run",
            "MYSQL_PASSWORD=[redacted] run",
        ),
        (
            "deploy --password $'a\\'demo end' -v",
            "deploy --password $'[redacted]' -v",
        ),
        ("TOKEN=$(echo demo end) run", "TOKEN=[redacted] run"),
        (
            "TOKENS=1 PASSWORD=(demo end) run",
            "TOKENS=1 PASSWORD=[redacted] run",
        ),
        ("PASSWORD='$demo-end' run", "PASSWORD='[redacted]' run"),
        ("PASSWORD='$demo' run", "PASSWORD='[redacted]' run"),
        // Whatever the value looks like.
        (
            "deploy --password -demo-end",
            "deploy --password [redacted]",
        ),
        ("deploy --password id=demo", "deploy --password [redacted]"),
        ("deploy --token id=demo-end", "deploy --token [redacted]"),
        (
            "deploy --show-password --token demo",
            "deploy --show-password [redacted] [redacted]",
        ),
        (
            "docker build --secret demo .",
            "docker build --secret [redacted] .",
        ),
        (
            "deploy build --secret id=demo",
            "deploy build --secret [redacted]",
        ),
        (
            "docker build . && deploy --secret id=demo",
            "docker build . && deploy --secret [redacted]",
        ),
        (
            "aws configure set aws_secret_access_key demo",
            "aws configure set aws_secret_access_key [redacted]",
        ),
        // Every one of them.
        (
            "curl -u me:demo --proxy-user you:end x.test",
            "curl -u me:[redacted] --proxy-user you:[redacted] x.test",
        ),
        (
            "curl -s x.test 2>&1 -u me:demo | tee a; curl --user=me:end x.test",
            "curl -s x.test 2>&1 -u me:[redacted] | tee a; curl --user=me:[redacted] x.test",
        ),
        ("curl -u 'demo:' x.test", "curl -u '[redacted]' x.test"),
        (
            "curl -b sid=demo --oauth2-bearer end x.test",
            "curl -b sid=[redacted] --oauth2-bearer [redacted] x.test",
        ),
        (
            "curl -H 'X-Auth-Token: demo end' x.test",
            "curl -H 'X-Auth-Token: [redacted]' x.test",
        ),
        (
            "curl -d '{\"password\":\"demo end\"}' x.test",
            "curl -d '{\"password\":[redacted]' x.test",
        ),
        (
            "git clone 'https://me:demo'\"end@x.test/a\"",
            "git clone 'https://me:[redacted]'",
        ),
        // A script or a document within shows up to its first secret.
        (
            "bash -c 'cd a; curl -u \"me:demo end\" b'",
            "bash -c 'cd a; curl -u \"me:[redacted]'",
        ),
        (
            "echo \"$(curl -u \"me:demo end\" b)\" c",
            "echo \"$(curl -u \"me:[redacted]\")\" c",
        ),
        (
            "cat > .env <<EOF\nit's PASSWORD=demo\nTOKEN='end'\nEOF",
            "cat > .env <<EOF\nit's PASSWORD=[redacted]",
        ),
        (
            "python3 - <<'EOF'\ntoken = \"demo end\"\nEOF",
            "python3 - <<'EOF'\ntoken = \"[redacted]",
        ),
        (
            "ls # don't\ncurl -u 'me:demo end' x",
            "ls # don't\ncurl -u 'me:[redacted]",
        ),
        (
            "echo 'open\ndeploy --token demo end",
            "echo 'open\ndeploy --token [redacted]'",
        ),
    ];
    for (input, expected) in cases {
        let shown = command(input);
        assert_eq!(shown, expected);
        assert_eq!(command(&shown), shown, "idempotent: {input}");
    }
}

/// Without a shell each argument is one value, whatever it holds.
#[test]
fn arguments_keep_their_bounds() {
    assert_eq!(
        arguments(["deploy", "--password", "demo end", "--as", "a b"]),
        "deploy --password '[redacted]' --as 'a b'"
    );
    assert_eq!(
        arguments(["curl", "-u", "me:it's demo; end", "--token", "$demo", ""]),
        "curl -u 'me:[redacted]' --token '[redacted]' ''"
    );
    assert_eq!(arguments(["cargo", "test", "-p", "a"]), "cargo test -p a");
}

#[test]
fn a_huge_command_is_read_in_linear_time() {
    for unit in [
        "TOKEN=\"",
        "$(",
        "a'b\" ",
        "'\"",
        "--token \\\n",
        "curl -u ",
        "\\",
        "a_",
    ] {
        for (before, after) in [("", ""), ("bash -c '", "'"), ("cat <<EOF\n", "")] {
            let input = format!("{before}{}{after}", unit.repeat(400_000 / unit.len()));
            let started = process_cpu_time();
            let shown = command(&input);
            let spent = process_cpu_time().saturating_sub(started);
            assert!(
                spent < std::time::Duration::from_secs(5),
                "{before}{unit} used {spent:?} of CPU"
            );
            drop(shown);
        }
    }
}

#[test]
fn an_ordinary_command_is_shown_as_it_is() {
    for input in [
        "cargo test -p plakd-runner --all-features -- --nocapture",
        "mkdir -p build/out && cp -p a b",
        "ssh -p 22 host.test uptime",
        "docker run -u 1000:1000 -v \"$PWD:/src\" img make -j8",
        "docker build --secret id=npm,src=.npmrc .",
        "curl -sSu \"$USER:$PASS\" -o out x.test && psql --no-password app",
        "docker login --username me --password-stdin < pass.txt",
        "git clone https://git@github.com/a/b.git",
        "git commit -m \"Rotate the token: keep password prompts\"",
        "TOKENIZERS_PARALLELISM=false python train.py --max-tokens 4096 --token-budget 100",
        "MAX_TOKENS=4096 TOKEN_FILE=/run/token PASSWORD_STORE_DIR=~/.pass ./run",
        "deploy --token \"$DEPLOY_TOKEN\" --password=${PASS} --secret $1",
        "gh auth login --with-token < token.txt",
        "rg -n 'token|secret' src --glob '!target'",
        "make KEY=value KEYS=2 all",
        "for i in $(seq 1500); do [ -e done ] && break; sleep 0.02; done",
    ] {
        assert_eq!(command(input), input);
    }
}
