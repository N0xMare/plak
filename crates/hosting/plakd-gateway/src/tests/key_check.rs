//! `key check` relays each account's read-only provider request through the
//! running gateway: a stored key the provider accepts reads `ok`, a refused
//! one fails the verb, accounts without a credential are skipped unless
//! named, and no credential reaches the output.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;

use plakd_accounts::Vertical;
use plakd_accounts::home::{SecretHome as _, secret_shelf_dir};
use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse};
use plakous::gateway::protocol::{GatewayAccount, SecretText};

use super::home;
use crate::address::GatewayAddress;
use crate::tests::fixture::GatewayFixture;
use crate::{FailureKind, admin, client};

const GOOD: &str = "synthetic-accepted-key";
const BAD: &str = "synthetic-refused-key";

/// An Anthropic upstream that lists models for `GOOD` and refuses any other
/// key; returns its loopback port.
fn upstream() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut good = false;
            for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                good |= line.eq_ignore_ascii_case(&format!("x-api-key: {GOOD}"));
            }
            let (status, body) = if good {
                ("200 OK", r#"{"data":[]}"#)
            } else {
                ("401 Unauthorized", r#"{"type":"error"}"#)
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    port
}

#[test]
fn key_check_reports_each_credential_and_fails_when_one_is_refused() {
    let (dir, paths) = home();
    let gateway =
        GatewayFixture::start_with_anthropic_at(&paths, &dir.path().join("state"), upstream());
    let address = gateway.address();
    for (account, secret) in [("anthropic/good", GOOD), ("anthropic/bad", BAD)] {
        let stored: AdminResponse = client::admin(
            &address,
            &AdminRequest::KeySet {
                account: GatewayAccount::new(account).unwrap(),
                secret: SecretText::new(zeroize::Zeroizing::new(secret.to_owned())).unwrap(),
            },
        )
        .unwrap();
        assert!(
            matches!(stored, AdminResponse::Changed { .. }),
            "{stored:?}"
        );
    }
    let check = |account| {
        let mut out = Vec::new();
        let result = admin::key_check(&address, account, &mut out);
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains(GOOD) && !out.contains(BAD), "{out}");
        (result.map_err(|failure| failure.message().to_owned()), out)
    };

    let (result, out) = check(None);
    assert_eq!(result, Err("1 credential check failed".to_owned()));
    let mut lines: Vec<_> = out.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "anthropic/bad: the provider refused the credential",
            "anthropic/good: ok"
        ]
    );

    assert_eq!(
        check(Some("anthropic/good")),
        (Ok(()), "anthropic/good: ok\n".to_owned())
    );
    assert_eq!(
        check(Some("openai/none")),
        (
            Err("1 credential check failed".to_owned()),
            "openai/none: no key or login is stored\n".to_owned()
        )
    );
}

#[test]
fn key_set_asks_for_no_key_while_the_gateway_does_not_answer() {
    let (dir, _) = home();
    let address = GatewayAddress::Unix(dir.path().join("admin.sock"));
    let (mut typed, mut asked) = (GOOD.as_bytes(), Vec::new());
    let failure = admin::key_set(&address, "openai", &mut typed, &mut asked).unwrap_err();
    assert_eq!(failure.kind(), FailureKind::GatewayUnavailable);
    assert_eq!(typed, GOOD.as_bytes());
    assert_eq!(String::from_utf8(asked).unwrap(), "");
}

#[test]
fn key_set_stores_a_key_beside_accounts_that_cannot_be_read() {
    let (dir, paths) = home();
    let gateway = GatewayFixture::start(&paths, &dir.path().join("state"));
    let address = gateway.address();
    let key = format!("{GOOD}\n");
    let set = |account| admin::key_set(&address, account, &mut key.as_bytes(), &mut Vec::new());
    set("anthropic/work").unwrap();
    let shelf = secret_shelf_dir(paths.home(), Vertical::Anthropic);
    std::fs::set_permissions(&shelf, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(admin::listed_accounts(&address).is_err());
    set("openai").unwrap();
    let mut out = Vec::new();
    admin::status(&address, Some("openai"), &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("source=file"), "{out}");
}
