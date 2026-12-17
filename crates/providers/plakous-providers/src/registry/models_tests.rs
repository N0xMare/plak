use serde_json::{Value, json};

use super::*;

/// The three reviewed tables the merged table replaces, as checked in.
const OLD_TABLES: [(&str, &str); 3] = [
    (
        "anthropic_api",
        include_str!("../anthropic/api_models.json"),
    ),
    (
        "openai_api",
        include_str!("../../tests/openai/fixtures/reviewed_models.json"),
    ),
    (
        "xai_api",
        include_str!("../../tests/xai/fixtures/reviewed_models.json"),
    ),
];

fn merged_json() -> Value {
    serde_json::from_str(BUNDLED).unwrap()
}

#[test]
fn registry_models_keep_every_old_row_and_field_byte_for_byte() {
    let merged = merged_json();
    for (table, text) in OLD_TABLES {
        let old: Value = serde_json::from_str(text).unwrap();
        // Review metadata: every key except the rows, unchanged.
        let mut review = old.as_object().unwrap().clone();
        review.remove("models");
        assert_eq!(merged["tables"][table], Value::Object(review), "{table}");
        // Rows: same order, same keys, same values; only the tag is added.
        let rows: Vec<Value> = merged["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["table"] == table)
            .map(|row| {
                let mut row = row.as_object().unwrap().clone();
                row.remove("table");
                Value::Object(row)
            })
            .collect();
        assert_eq!(&rows, old["models"].as_array().unwrap(), "{table}");
    }
    let counts: Vec<usize> = [
        "anthropic_api",
        "openai_api",
        "xai_api",
        "claude_oauth",
        "supergrok",
    ]
    .iter()
    .map(|table| {
        merged["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["table"] == *table)
            .count()
    })
    .collect();
    assert_eq!(counts, [15, 25, 7, 7, 4]);
    assert_eq!(merged["models"].as_array().unwrap().len(), 58);
}

#[test]
fn registry_models_load_every_old_row_identically() {
    let tables = bundled().unwrap();
    for (table, text) in OLD_TABLES {
        let old: Value = serde_json::from_str(text).unwrap();
        for row in old["models"].as_array().unwrap() {
            let mut tagged = row.as_object().unwrap().clone();
            tagged.insert("table".to_owned(), json!(table));
            let typed: ModelRow = serde_json::from_value(Value::Object(tagged)).unwrap();
            let loaded = tables.row(typed.table(), typed.id()).unwrap();
            assert_eq!(loaded, &typed, "{table} {}", typed.id());
        }
    }
    for (table, review) in &tables.tables {
        assert!(!review.sources.is_empty(), "{table:?}");
    }
}

#[cfg(all(
    feature = "anthropic",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
#[test]
fn registry_anthropic_rows_match_the_old_loader() {
    let tables = bundled().unwrap();
    let old = crate::anthropic::anthropic_api_models(
        &crate::anthropic::anthropic_api_bundled_listing().unwrap(),
        0,
    )
    .unwrap();
    let rows: Vec<_> = tables.rows(ModelTable::AnthropicApi).collect();
    assert_eq!(rows.len(), old.len());
    for (row, old) in rows.iter().zip(&old) {
        assert_eq!(row.id(), old.id());
        assert_eq!(row.efforts(), old.efforts(), "{}", old.id());
        assert_eq!(row.max_tokens(), old.max_tokens(), "{}", old.id());
        assert_eq!(row.max_input_tokens(), Some(old.max_input_tokens()));
        assert_eq!(
            row.price_threshold_input_tokens(),
            old.price_threshold_input_tokens()
        );
    }
    // Claude OAuth enrollments, in picker order.
    let enrolled: Vec<_> = crate::anthropic::claude_oauth_enrolled_models().collect();
    let oauth: Vec<_> = tables.rows(ModelTable::ClaudeOAuth).collect();
    assert_eq!(
        oauth.iter().map(|row| row.id()).collect::<Vec<_>>(),
        enrolled
    );
    for row in oauth {
        let ModelRow::ClaudeOAuth(row) = row else {
            panic!("table")
        };
        let old = crate::anthropic::claude_enrollment(&row.id).unwrap();
        assert_eq!(row.family, old.family);
        assert_eq!(row.max_input_tokens, old.context_window);
        assert_eq!(row.max_tokens, old.max_output_tokens);
        assert_eq!(row.request_max_tokens, old.request_max_tokens);
        assert_eq!(row.anthropic_beta, old.oauth_betas, "{}", row.id);
        assert_eq!(
            row.efforts,
            crate::anthropic::claude_oauth_reasoning_effort_options(&row.id)
        );
    }
}

#[cfg(feature = "openai")]
#[test]
fn registry_openai_rows_match_the_old_loader() {
    let tables = bundled().unwrap();
    let old = crate::routes::openai_api::openai_api_models(
        &crate::routes::openai_api::openai_api_bundled_listing().unwrap(),
    )
    .unwrap();
    let rows: Vec<_> = tables.rows(ModelTable::OpenAiApi).collect();
    assert_eq!(rows.len(), old.len());
    for (row, old) in rows.iter().zip(&old) {
        assert_eq!(row.id(), old.id());
        assert_eq!(row.efforts(), old.efforts(), "{}", old.id());
        assert_eq!(row.max_tokens(), old.max_tokens());
        assert_eq!(row.max_input_tokens(), Some(old.max_input_tokens()));
        // Includes the Codex-window fallback (gpt-daybreak-blue-latest).
        assert_eq!(
            row.price_threshold_input_tokens(),
            old.price_threshold_input_tokens(),
            "{}",
            old.id()
        );
    }
}

#[cfg(all(
    feature = "xai",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
#[test]
fn registry_xai_rows_match_the_old_loader() {
    let tables = bundled().unwrap();
    let old = crate::routes::xai_api::xai_api_models(
        &crate::routes::xai_api::xai_api_bundled_listing().unwrap(),
    )
    .unwrap();
    let rows: Vec<_> = tables.rows(ModelTable::XaiApi).collect();
    assert_eq!(rows.len(), old.len());
    for (row, old) in rows.iter().zip(&old) {
        assert_eq!(row.id(), old.id());
        assert_eq!(row.max_tokens(), old.max_tokens(), "{}", old.id());
        assert_eq!(row.max_input_tokens(), Some(old.max_input_tokens()));
        assert_eq!(
            row.price_threshold_input_tokens(),
            old.price_threshold_input_tokens()
        );
        // The old loader withholds efforts from ids it does not drive.
        if *old.status() == crate::routes::xai_api::XaiApiModelStatus::Usable {
            assert_eq!(row.efforts(), old.efforts(), "{}", old.id());
        }
    }
}

#[cfg(feature = "xai")]
#[test]
fn registry_supergrok_rows_keep_the_reviewed_enrollments() {
    use crate::routes::supergrok_oauth as grok;
    use plakous_model::ReasoningEffort::{High, Low, Medium, XHigh};
    let build = "5163763e703c319e4554c2f455535c5adb6e51e8";
    let reference = "grok-build-5163763e703c319e4554c2f455535c5adb6e51e8";
    let fast = "grok-4.7-build-fast-enrollment.2026-09-26.r1";
    let grok_47 = "grok-4.7-model-enrollment.2026-09-21.r1";
    let expected = [
        ("grok-4.7-build-fast", 4, 85, fast, fast, &[][..]),
        ("grok-4.7", 4, 85, grok_47, grok_47, &["grok-4.7-build"][..]),
        ("grok-4.6", 4, 80, build, reference, &[][..]),
        ("grok-4.5", 3, 80, build, reference, &[][..]),
    ];
    let tables = bundled().unwrap();
    let rows: Vec<_> = tables.rows(ModelTable::SuperGrok).collect();
    assert_eq!(rows.len(), expected.len());
    assert!(grok::subscription_coding_model_ids().eq(expected.iter().map(|row| row.0)));
    for (row, (id, efforts, compact, source, revision, served)) in rows.into_iter().zip(expected) {
        let ModelRow::SuperGrok(row) = row else {
            panic!("table")
        };
        assert_eq!(row.id, id);
        assert_eq!(row.efforts, [Low, Medium, High, XHigh][..efforts]);
        assert_eq!(
            grok::subscription_model_reasoning_effort_options(id),
            row.efforts
        );
        assert_eq!(grok::grok_max_output_tokens(id), Some(128_000));
        assert_eq!(row.auto_compact_percent, Some(compact));
        assert_eq!(row.catalog_source_revision, source);
        assert_eq!(row.reference_revision, revision);
        assert_eq!(
            row.capacity_evidence_id,
            format!("xai-{id}-subscription-capacity")
        );
        assert_eq!(row.same_served_models, served);
    }
    assert!(!grok::is_subscription_coding_model_id("grok-build-0.1"));
}

#[test]
fn registry_merge_attests_existence_only() {
    let tables = bundled().unwrap();
    for table in tables.tables.keys().copied() {
        // Reversed provider order, with an unreviewed id in the middle.
        let mut listed: Vec<String> = tables.rows(table).map(|row| row.id().to_owned()).collect();
        listed.reverse();
        listed.insert(1, "zz-unreviewed-model".to_owned());
        let merged = tables.merge(table, &listed).unwrap();
        assert_eq!(merged.len(), listed.len());
        for (id, entry) in listed.iter().zip(&merged) {
            match entry {
                Listed::Reviewed(row) => {
                    assert!(std::ptr::eq(*row, tables.row(table, id).unwrap()));
                }
                Listed::Unreviewed(unreviewed) => assert_eq!(unreviewed, id),
            }
        }
        assert_eq!(merged[1], Listed::Unreviewed("zz-unreviewed-model"));
    }
    // A listed id merges only within its own table, and an omitted reviewed
    // row is not offered.
    let listed = vec!["grok-4.7".to_owned()];
    let xai = tables.merge(ModelTable::XaiApi, &listed).unwrap();
    let Listed::Reviewed(ModelRow::XaiApi(row)) = xai[0] else {
        panic!("reviewed xAI row")
    };
    assert_eq!(
        (row.context_length, row.long_context_threshold),
        (500_000, Some(200_000))
    );
    let grok = tables.merge(ModelTable::SuperGrok, &listed).unwrap();
    assert_eq!(
        grok[0],
        Listed::Reviewed(tables.row(ModelTable::SuperGrok, "grok-4.7").unwrap())
    );
    assert_eq!(
        tables.merge(ModelTable::OpenAiApi, &listed).unwrap(),
        [Listed::Unreviewed("grok-4.7")]
    );
    let repeated = vec!["grok-4.7".to_owned(), "grok-4.7".to_owned()];
    assert!(tables.merge(ModelTable::XaiApi, &repeated).is_err());
}

#[test]
fn registry_models_refuse_malformed_tables() {
    let edits: [fn(&mut Value); 7] = [
        |table| table["models"][0]["context_window"] = json!(1),
        |table| table["models"][0]["efforts"] = json!(["ultra"]),
        |table| table["models"][0]["efforts"] = json!(["low", "low"]),
        |table| table["models"][0]["hosted_features"] = json!(["image_gen"]),
        |table| table["models"][1]["id"] = table["models"][0]["id"].clone(),
        |table| table["models"][0]["id"] = json!("claude/../x"),
        |table| {
            table["tables"].as_object_mut().unwrap().remove("supergrok");
        },
    ];
    assert!(parse(BUNDLED).is_ok());
    for edit in edits {
        let mut table = merged_json();
        edit(&mut table);
        assert!(parse(&table.to_string()).is_err(), "{table:#}");
    }
}
