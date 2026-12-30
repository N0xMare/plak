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

/// Every `demo` and `end` is a secret, in a form that a list of forms missed.
#[test]
fn a_command_shows_only_what_is_safe_by_its_shape() {
    let cases = [
        (
            "cargo nextest run -p plakd-core --all-features",
            "cargo nextest run -p … --all-features",
        ),
        (
            "cd /src/plak && RUST_LOG=debug timeout 600 cargo test --jobs=4 -- --nocapture | tail -5",
            "cd … && RUST_LOG=… timeout … cargo test --jobs=… … --nocapture | tail …",
        ),
        (
            "/usr/bin/python3 train.py --lr 0.1; ./target/debug/plak serve",
            "python3 … --lr … ; plak …",
        ),
        ("make -j8 all", "make -j… …"),
        // However curl's options are written.
        ("curl -bsid=demo-end x.test", "curl -b… …"),
        ("curl -Eclient.pem:demo x.test", "curl -E… …"),
        ("curl -sb 'sid=demo-end' x.test", "curl -s… …"),
        ("curl --cookie='x=demo-end' x.test", "curl --cookie=… …"),
        ("curl -u 'me:demo end' x.test", "curl -u …"),
        ("curl https://demo-end:@x.test", "curl …"),
        // Nothing is read past what only a shell can follow.
        ("curl -K - <<EOF\nuser = me:demo-end\nEOF", "curl -K …"),
        (
            "gh auth login --with-token <<< demo-end",
            "gh auth login --with-token …",
        ),
        ("bash -c 'curl -bsid=demo x; demo end'", "bash -c …"),
        ("bash -c \"demo \\\"; demo end\"", "bash -c …"),
        ("git log $'a\\'; demo end'", "git log …"),
        ("make a$(demo end); demo", "make …"),
        ("make a`demo end`; demo", "make …"),
        ("make ${A:-a; demo end}; demo", "make …"),
        ("cargo build # it's demo; end", "cargo build …"),
        ("cargo build 2>demo; end", "cargo build …"),
        ("cargo build &>demo; end", "cargo build & …"),
        ("just demo\\ end", "just …"),
        ("just demo'demo end'", "just …"),
        // A line end starts the next program, but not within a document or a
        // script.
        ("cd /src/plak\ncargo build", "cd … ; cargo build"),
        (
            "cd a;\r\n\n  cargo test |\n\ttail -5\n",
            "cd … ; cargo test | tail …",
        ),
        ("cd a\n'demo end'\ncargo build", "cd … ; …"),
        ("cat <<'EOF'\ndemo\ncargo end\nEOF\ncargo build", "cat …"),
        (
            "cd a\npython3 - <<EOF\ndemo\ncargo end\nEOF",
            "cd … ; python3 …",
        ),
        ("bash -c 'cd a\ndemo\ncargo end'\ncargo build", "bash -c …"),
        ("python3 -c \"a\ndemo\ncargo end\"", "python3 -c …"),
        ("make $(\ndemo\n)", "make …"),
        ("make A=(\ndemo\n)", "make …"),
        ("make \\\ndemo", "make …"),
        ("make # it's\ndemo", "make …"),
        // A value is no path to a program.
        (
            "TOKEN+=demo/End42; TOKEN[0]=abc/End43; A[$i]+=demo/End; GIT=/usr/bin/git echo demo",
            "TOKEN=… ; TOKEN=… ; A=… ; GIT=… echo …",
        ),
        (
            "'A'=demo/End; a-b=demo/git end; ./x=demo/End\n--End",
            "… ; … ; … ; …",
        ),
        (
            "export TOKEN=demo/End; env A=demo/git end",
            "export … ; env …",
        ),
        // Not every word after a separator is a program.
        (
            "A=x\ncase $A in\n  Demo|End) make ;;\n Demo) make\nesac",
            "A=… ; case …",
        ),
        (
            "if time -p case x in\nDemo) make;; esac; then x; fi",
            "if time -p …",
        ),
        ("for x do case $x in\nDemo) make;; esac; done", "for …"),
        ("function f case x in\nDemo) make;; esac", "function …"),
        ("[[ -n $A && Demo == $A ]] && make", "…"),
        ("if ! [[ $A =~ ^x|Demo ]]; then make; fi", "if ! …"),
        ("cd a; time -p [[ x ||\nDemo ]]", "cd … ; time -p …"),
        ("make $[ 1 | Demo ]; make $[1|Demo]", "make …"),
        ("A[ 1 | Demo ]=2", "…"),
        ("A[B[0] | Demo ]=2", "…"),
        ("A[']' | Demo ]=2", "…"),
        ("A[1\n| Demo ]=2 make", "…"),
        ("A=(\nDemo\n[End]=Demo\n)", "A=… …"),
        ("declare -a A=(\nDemo\n)", "declare -a …"),
        ("((\nDemo |\nEnd ))", "…"),
        ("if (( 1 &&\nDemo )); then make; fi", "if …"),
        ("for ((A=0;\nDemo;\nEnd))", "for …"),
        ("f() {\nDemo\n}", "f …"),
        ("function f {\nDemo\n}", "function …"),
        ("make @(x|Demo) {x,Demo}", "make …"),
        // The words of a list end at its line end, and a loop's body runs.
        (
            "for x\nin Demo End\ndo make; done; select x\nin Demo; do make; done",
            "for … ; in … ; do make ; done ; select … ; in … ; do make ; done",
        ),
        (
            "[ -n x ] && make; A[0]=x make; ls *.[ch] | tail",
            "… -n … && make ; A=… make ; ls … | tail",
        ),
        // Only a wrapper starts another program, and an option may take a value.
        (
            "echo git demo-end; timeout 5 echo git demo-end",
            "echo … ; timeout …",
        ),
        (
            "curl -H git demo; sudo -u git demo-end",
            "curl -H … ; sudo -u …",
        ),
        (
            "if ! git diff --quiet; then nice -n 10 cargo build; fi",
            "if ! git diff --quiet ; then nice -n … cargo build ; fi",
        ),
        (
            "env A=demo /usr/bin/timeout -k 5 1.5m npm run build:web",
            "env … timeout -k … npm run build:web",
        ),
        ("cargo login demo.test:abc/def", "cargo login …"),
        // A word is shown only for a known program, and only two of them.
        (
            "echo demo-end | docker login -u me --password-stdin",
            "echo … | docker login -u … --password-stdin",
        ),
        ("aws configure set aws_secret_access_key demo", "aws …"),
        ("npm config set token demo", "npm config set …"),
        ("git push Demo", "git push …"),
        (
            "PASSWORD='demo-end' API_KEY=$(demo end) x",
            "PASSWORD=… API_KEY=… …",
        ),
        (
            "deploy --password -demo --password=end --Demo",
            "deploy --password -d… --password=… …",
        ),
    ];
    for (input, expected) in cases {
        assert_eq!(command(input), expected, "{input}");
    }
    // Without a shell a word is one value, whatever it holds.
    for (words, expected) in [
        (
            &["/bin/deploy", "--token", "demo end; x", "a"][..],
            "deploy --token …",
        ),
        (&["curl", "-Ekey.pem:demo", "x.test", "-v"], "curl -E… … -v"),
        (&["cargo", "test", "", "-p", "a"], "cargo test … -p …"),
        (&["demo end"], "…"),
        (&["A=demo", "demo"], "…"),
        (&["A=demo/End", "x"], "…"),
        (&["echo", "git", "demo-end"], "echo …"),
        (&["env", "A=demo/git", "demo"], "env …"),
        (&["sudo", "-u", "git", "demo-end"], "sudo -u …"),
        (&["timeout", "60", "cargo", "test"], "timeout … cargo test"),
        (&["cargo", "login", "demo.test:abc/def"], "cargo login …"),
    ] {
        assert_eq!(arguments(words.iter().copied()), expected);
    }
}

#[test]
fn a_huge_command_is_read_in_linear_time() {
    for unit in [
        "a", "a ", "a;", "'a'", "'", "\"", "-a ", "a=", "\\", "$", "/", "&&",
    ] {
        let input = unit.repeat(1_000_000 / unit.len());
        let started = process_cpu_time();
        let shown = command(&input);
        let spent = process_cpu_time().saturating_sub(started);
        assert!(shown.len() < 1200, "{unit:?} made {} bytes", shown.len());
        let limit = std::time::Duration::from_secs(10);
        assert!(spent < limit, "{unit:?} used {spent:?} of CPU");
    }
}
