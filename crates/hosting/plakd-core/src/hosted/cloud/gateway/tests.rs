use std::{collections::VecDeque, sync::Mutex};

use futures_util::stream;
use plakous::runtime::{
    HttpResponse, HttpResponseFuture, HttpTransportError, HttpTransportErrorKind,
};
use tokio::time::Instant;

use super::*;

#[derive(Default)]
pub(in super::super) struct Script {
    replies: Mutex<VecDeque<HttpResponseFuture>>,
    pub(in super::super) calls: Mutex<Vec<(String, Value)>>,
}

impl Script {
    fn push(&self, reply: HttpResponseFuture) {
        self.replies.lock().unwrap().push_back(reply);
    }

    pub(in super::super) fn reply(&self, status: u16, body: Value) {
        self.chunks(status, vec![body.to_string().into_bytes()]);
    }

    fn chunks(&self, status: u16, chunks: Vec<Vec<u8>>) {
        let stream = stream::iter(chunks.into_iter().map(Ok));
        self.push(Box::pin(async move {
            Ok(HttpResponse::new(status, vec![], Box::pin(stream)))
        }));
    }

    fn versions(&self) {
        self.reply(200, json!({"versions":[2,3]}));
    }

    fn rows(&self, facts: Vec<Value>) {
        let rows: Vec<_> = facts
            .into_iter()
            .map(|facts| json!({"facts":facts}))
            .collect();
        self.reply(200, json!({"response":"status","rows":rows}));
    }

    async fn one(&self, refresh: bool) -> Value {
        json!(read_gateway_account(self, "fixture", "codex", refresh).await)
    }
}

impl HttpTransport for Script {
    fn send(&self, request: HttpRequest) -> HttpResponseFuture {
        let path = request
            .url()
            .strip_prefix("http://gateway.invalid")
            .unwrap();
        let body = if path == "/versions" {
            assert_eq!(request.method(), "GET");
            assert_eq!(request.body_bytes(), b"");
            Value::Null
        } else {
            assert_eq!(request.method(), "POST");
            serde_json::from_slice(request.body_bytes()).unwrap()
        };
        self.calls.lock().unwrap().push((path.to_owned(), body));
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected gateway call")
    }
}

fn facts(status: &str) -> Value {
    json!({"account":"codex", "credential":{"status":status}})
}

#[tokio::test]
async fn discovery_failures_are_redacted() {
    let script = Script::default();
    assert_eq!(
        json!(read_gateway_accounts(&script, "", || 0).await),
        json!({"ok":false,"body":{"gateway":"unconfigured"}})
    );
    assert_eq!(
        json!(read_gateway_account(&script, "", "codex", true).await)["status"],
        503
    );
    script.push(Box::pin(async {
        Err(HttpTransportError::new(
            HttpTransportErrorKind::Exchange,
            "offline",
        ))
    }));
    assert_eq!(
        json!(read_gateway_status(&script, "fixture", || 0, false).await),
        json!({"ok":false,"body":{"gateway":"unreachable"}})
    );
    script.reply(
        401,
        json!({"gateway_error":{"code":"unauthenticated"},"detail":"omitted"}),
    );
    let time = std::cell::Cell::new(10);
    assert_eq!(
        json!(read_gateway_accounts(&script, "fixture", || time.replace(14)).await),
        json!({"ok":false,"body":{"gateway":"refused","latency_ms":4,"error":"unauthenticated"}})
    );
    script.reply(
        200,
        json!({"versions":[2,"3",null,1.5,9_007_199_254_740_992_u64]}),
    );
    assert_eq!(
        json!(read_gateway_accounts(&script, "fixture", || 0).await),
        json!({"ok":false,"body":{"gateway":"incompatible","latency_ms":0,"versions":[2]}})
    );
}

#[tokio::test]
async fn list_filters_accounts_and_never_calls_providers() {
    let script = Script::default();
    script.versions();
    script.rows(vec![
        json!({"account":"a/b/c"}),json!({"account":"Bad"}),
        json!({"account":"codex/dev-1","identity":{"email":" a@example.invalid\n","plan":"a".repeat(65),"account_binding":"omitted"},
            "credential":{"status":"ready"},"wire_identity":"omitted","unknown":true}),
        json!({"account":"other","credential":{"status":"ready"},"key":{"fingerprint":"omitted"},
            "profile":{"consent":"required"},"identity":{"email":"a\u{7}b"}}),
        json!({"account":"new","credential":{"status":"future"}}),
    ]);
    let read = json!(read_gateway_accounts(&script, "fixture", || 0).await);
    assert_eq!(
        read["body"]["accounts"],
        json!([
            {"account":"codex/dev-1","provider":"codex","credential":"subscription","status":"ready","consent":null,"ready":true,"email":"a@example.invalid","plan":null},
            {"account":"other","provider":"other","credential":"api_key","status":"ready","consent":"required","ready":false,"email":null,"plan":null},
            {"account":"new","provider":"new","credential":null,"status":"unknown","consent":null,"ready":false,"email":null,"plan":null}
        ])
    );
    assert_eq!(
        script.calls.lock().unwrap()[1].1,
        json!({"request":"status","accounts":[]})
    );
}

#[tokio::test]
async fn subscription_projects_meters_amounts_and_balances() {
    let script = Script::default();
    script.rows(vec![facts("ready")]);
    script.reply(200,json!({"response":"allowance","observed_at_unix_ms":123,"view":{
        "account_email":" a@example.invalid ","plan_label":"Pro","repair":{"url":"omitted"},
        "state":{"ready":{"meters":[
            {"label":" window ","group":"group","reading":{"percent":{"floored_percent":12,"percent_left":102,"exact_percent":"12.4%"}}},
            {"label":"credits","resets_at":"soon","reading":{"amounts":{"entries":[{"label":"spent","value":"$5","other":true},{}]}}},
            {"label":"bad\nlabel"}
        ]}},"balances":[{"label":"left","value":" $2 "},{"label":"bad"}]
    }}));
    let read = script.one(false).await;
    assert_eq!(read["status"], 200);
    let row = &read["body"]["account"];
    assert_eq!(row["email"], "a@example.invalid");
    assert_eq!(row["plan"], "Pro");
    assert_eq!(
        row["allowance"],
        json!({"kind":"meters","observed_at":123,"unavailable":null,
        "meters":[{"label":"window","group":"group","percent_used":12,"percent_left":88,"exact_percent":"12.4%","amounts":null,"resets_at":null},
        {"label":"credits","resets_at":"soon","amounts":[{"label":"spent","value":"$5"}],"group":null,"percent_used":null,"percent_left":null,"exact_percent":null}],
        "balances":[{"label":"left","value":"$2"}]})
    );
}

#[tokio::test]
async fn openrouter_projects_only_usage_and_limits() {
    let script = Script::default();
    script.versions();
    script.rows(vec![
        json!({"account":"openrouter/team","credential":{"status":"ready"},"key":{}}),
    ]);
    script.reply(200,json!({"response":"allowance","observed_at_unix_ms":-1,"view":{
        "limit":12.5,"limit_remaining":-1,"limit_reset":" monthly ","usage":1.5,"usage_daily":"2",
        "usage_weekly":0.5,"usage_monthly":1.25,"is_free_tier":false,"account_email":"omitted","other":true}}));
    let read = json!(read_gateway_status(&script, "fixture", || 0, true).await);
    let row = &read["body"]["accounts"][0];
    assert!(row["email"].is_null());
    assert_eq!(
        row["allowance"],
        json!({"kind":"openrouter","observed_at":null,"unavailable":null,
        "limit_usd":12.5,"remaining_usd":null,"limit_reset":"monthly","usage_usd":1.5,"usage_daily_usd":null,
        "usage_weekly_usd":0.5,"usage_monthly_usd":1.25,"is_free_tier":false})
    );
}

#[tokio::test(start_paused = true)]
async fn fences_both_refresh_triggers_and_retries_busy_once() {
    for due in [true, false] {
        let script = Script::default();
        let mut initial = facts(if due { "refresh_required" } else { "ready" });
        initial["identity"] = json!({"plan":"Original"});
        script.rows(vec![initial]);
        if !due {
            script.reply(
                200,
                json!({"response":"allowance","unavailable":"refresh-required"}),
            );
        }
        script.reply(200,json!({"facts":[{"account":"codex","credential":{"generation":7},"identity":{"account_binding":"fixture"}}]}));
        script.reply(200, json!({"facts":facts("ready")}));
        script.reply(
            200,
            json!({"response":"refused","refusal":{"reason":"busy"}}),
        );
        script.reply(200,json!({"response":"allowance","view":{"account_email":"a@example.invalid","plan_label":"Other"}}));
        let start = Instant::now();
        let read = script.one(true).await;
        assert_eq!(start.elapsed(), Duration::from_millis(250));
        let row = &read["body"]["account"];
        assert_eq!(row["ready"], true);
        assert_eq!(row["plan"], "Original");
        assert_eq!(row["email"], "a@example.invalid");
        assert!(row["allowance"]["unavailable"].is_null());
        let calls = script.calls.lock().unwrap();
        assert_eq!(calls[0].1, json!({"request":"status","accounts":["codex"]}));
        let i = if due { 1 } else { 2 };
        assert_eq!(
            calls[i],
            ("/v3/facts".into(), json!({"accounts":["codex"]}))
        );
        assert_eq!(
            calls[i + 1],
            (
                REFRESH.into(),
                json!({"account":"codex","mode":{"mode":"if_due","expected":{"account_binding":"fixture","generation":7}}})
            )
        );
        assert_eq!(
            calls[i + 2].1,
            json!({"request":"allowance","account":"codex"})
        );
        assert_eq!(calls[i + 2], calls[i + 3]);
    }
}

#[tokio::test]
async fn no_refresh_on_get_or_with_an_invalid_fence() {
    let script = Script::default();
    for refresh in [false, true] {
        script.rows(vec![facts("refresh_required")]);
        if refresh {
            script.reply(200,json!({"facts":[{"account":"codex","identity":{"account_binding":"fixture"},"credential":{"generation":9_007_199_254_740_992_u64}}]}));
        }
        let read = script.one(refresh).await;
        assert_eq!(read["body"]["account"]["status"], "refresh_required");
        assert!(read["body"]["account"].get("allowance").is_none());
    }
}

#[tokio::test]
async fn single_account_hides_denials_and_never_reads_another_account() {
    let script = Script::default();
    let unknown = json!({"status":404,"body":{"error":"unknown_account"}});
    assert_eq!(
        json!(read_gateway_account(&script, "fixture", "../codex", false).await),
        unknown
    );
    script.rows(vec![
        json!({"account":"other","credential":{"status":"ready"}}),
    ]);
    assert_eq!(script.one(true).await, unknown);
    script.reply(403, json!({"gateway_error":{"code":"scope_denied"}}));
    assert_eq!(script.one(false).await, unknown);
    script.reply(
        200,
        json!({"response":"refused","refusal":{"reason":"wrong_account_class"}}),
    );
    assert_eq!(script.one(false).await, unknown);
    script.reply(401, json!({"gateway_error":{"code":"invalid-code"}}));
    assert_eq!(
        script.one(false).await,
        json!({"status":503,"body":{"gateway":"reachable","error":"refused"}})
    );
}

#[tokio::test]
async fn cap_counts_all_chunks_including_trailing_whitespace() {
    let script = Script::default();
    for extra in [0, 1] {
        script.versions();
        let bytes = br#"{"response":"status","rows":[]}"#.to_vec();
        let padding = vec![b' '; BODY_BYTES - bytes.len() + extra];
        script.chunks(200, vec![bytes, padding]);
        let read = json!(read_gateway_accounts(&script, "fixture", || 0).await);
        assert_eq!(read["ok"], true);
        if extra == 0 {
            assert_eq!(read["body"]["accounts"], json!([]));
        } else {
            assert_eq!(read["body"]["accounts_error"], "invalid_reply");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn deadlines_cover_the_body_and_allow_longer_for_refresh() {
    let script = Script::default();
    script.push(Box::pin(async {
        Ok(HttpResponse::new(200, vec![], Box::pin(stream::pending())))
    }));
    let start = Instant::now();
    assert_eq!(
        script.one(false).await,
        json!({"status":503,"body":{"gateway":"unreachable"}})
    );
    assert_eq!(start.elapsed(), Duration::from_secs(5));
    script.rows(vec![facts("refresh_required")]);
    script.reply(200,json!({"facts":[{"account":"codex","credential":{"generation":1},"identity":{"account_binding":"fixture"}}]}));
    script.push(Box::pin(std::future::pending()));
    let start = Instant::now();
    assert_eq!(script.one(true).await["body"]["account"]["ready"], false);
    assert_eq!(start.elapsed(), Duration::from_secs(15));
}

#[tokio::test]
async fn status_limits_rows_and_live_reads_without_retrying_read_only_busy() {
    let script = Script::default();
    script.versions();
    script.rows(
        (0..65)
            .map(|i| {
                json!({
                    "account": format!("account-{i}"), "credential": {"status": "ready"}
                })
            })
            .collect(),
    );
    for _ in 0..16 {
        script.reply(200, json!({"response":"allowance", "unavailable":"busy"}));
    }
    let read = json!(read_gateway_status(&script, "fixture", || 0, false).await);
    let rows = read["body"]["accounts"].as_array().unwrap();
    assert_eq!(rows.len(), 64);
    assert_eq!(rows[15]["allowance"]["unavailable"], "busy");
    assert!(rows[16].get("allowance").is_none());
}

#[tokio::test]
async fn status_refusal_preserves_discovery_and_censors_the_reason() {
    let script = Script::default();
    script.versions();
    script.reply(
        200,
        json!({"response":"refused", "refusal":{"reason":"not a code"}}),
    );
    assert_eq!(
        json!(read_gateway_status(&script, "fixture", || 0, true).await),
        json!({
            "ok": true, "body": {
                "gateway": "reachable", "latency_ms": 0, "versions": [2,3],
                "accounts": null, "accounts_error": "invalid_reply"
            }
        })
    );
}

#[tokio::test]
async fn preserves_admin_and_browser_field_order() {
    assert_eq!(
        serde_json::to_string(&Admin::Status { accounts: &[] }).unwrap(),
        r#"{"request":"status","accounts":[]}"#
    );
    let script = Script::default();
    script.rows(vec![facts("ready")]);
    script.reply(
        200,
        json!({"response":"allowance","view":{"state":{"ready":{"meters":[{"label":"limit"}]}}}}),
    );
    let read = read_gateway_account(&script, "fixture", "codex", false).await;
    assert_eq!(
        serde_json::to_string(&read).unwrap(),
        concat!(
            r#"{"status":200,"body":{"account":{"account":"codex","provider":"codex","credential":"subscription","#,
            r#""status":"ready","consent":null,"ready":true,"email":null,"plan":null,"#,
            r#""allowance":{"kind":"meters","observed_at":null,"meters":[{"label":"limit","group":null,"#,
            r#""percent_used":null,"percent_left":null,"exact_percent":null,"amounts":null,"resets_at":null}],"#,
            r#""balances":[],"unavailable":null}}}}"#,
        )
    );
}
