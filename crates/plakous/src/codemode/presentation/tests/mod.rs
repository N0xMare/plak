//! Goldens: every presentation's model-visible bytes equal what
//! `9ff2386e4^` (the last build with the native compositions) presented.
//!
//! `fixture_9ff2386e4.json` holds that build's nested catalogs as its
//! compiler handed them to the renderers, and its `exec` pragma parses. The
//! digests below are SHA-256 of the text that build presented over them;
//! schema digests are over compact JSON with sorted keys.

use std::time::Duration;

use serde_json::Value;

use super::*;
use crate::codemode::PythonInput;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FIXTURE: &str = include_str!("fixture_9ff2386e4.json");

fn fixture() -> Result<Value, serde_json::Error> {
    serde_json::from_str(FIXTURE)
}

fn catalog(fixture: &Value, name: &str) -> Result<Vec<CatalogTool>, String> {
    fixture["catalogs"][name]
        .as_array()
        .ok_or_else(|| format!("no catalog {name}"))?
        .iter()
        .map(|tool| {
            Ok(CatalogTool {
                name: tool["name"].as_str().ok_or("name")?.to_owned(),
                description: tool["description"]
                    .as_str()
                    .ok_or("description")?
                    .to_owned(),
                input: match &tool["input"] {
                    Value::Null => CatalogInput::Text,
                    schema => CatalogInput::Structured(schema.clone()),
                },
                returns: match tool["returns"].as_str() {
                    Some("text") => CatalogReturns::Text,
                    Some("object") => CatalogReturns::Object,
                    Some("unknown") => CatalogReturns::Unknown,
                    other => return Err(format!("returns {other:?}")),
                },
            })
        })
        .collect()
}

fn digest(text: &str) -> String {
    plakous_model::sha256_hex(&[text.as_bytes()])
}

fn schema_digest(schema: &Value) -> Result<String, serde_json::Error> {
    Ok(digest(&serde_json::to_string(schema)?))
}

#[test]
fn codex_exec_and_wait_text_grammar_and_schema_are_unchanged() -> TestResult {
    let fixture = fixture()?;
    for (name, style, exec) in [
        (
            "codex_exact",
            CodexCatalog::Exact,
            "e78aa5401e754ccc0a4281633c3d71b45215774dc515271435fe4a0169555c29",
        ),
        (
            "codex_minimal",
            CodexCatalog::Minimal,
            "72e7e6e5afe28da97c52f28ceec515741a2ae7861769ee5b25d7162930ac72cb",
        ),
        (
            "codex_minimal_extended",
            CodexCatalog::Minimal,
            "35317634fff7dd703e82a1078414c3c202fb48e062bf132d6fe2491bee1e8a2d",
        ),
    ] {
        let tools = catalog(&fixture, name)?;
        assert_eq!(
            digest(&codex_exec_description(&tools, style)),
            exec,
            "{name}"
        );
    }
    assert_eq!(
        digest(CODEX_WAIT_DESCRIPTION),
        "ed096972f728ad4735701a0fae8572e74dba4106ebd51c9e64d4b155b85634b8"
    );
    assert_eq!(
        schema_digest(&codex_wait_schema())?,
        "d39e5a056623b679c9b41b489c6e149dfcaeb6d696456a6e7728ac161d852d74"
    );
    assert_eq!(
        digest(CODEX_EXEC_GRAMMAR),
        "8eead048e20069c17fcd0b6fe5ee9ed29364868723f8e08889de146a2b4b7a8e"
    );
    assert_eq!(CODEX_EXEC_MAX_BYTES, 1_048_576);
    Ok(())
}

/// The reviewed upstream-derived preamble, every whitespace byte included,
/// and the wait text: the vendored upstream wording plus the stated clamp.
#[test]
fn codex_text_derives_from_the_vendored_protocol() -> TestResult {
    let tools = catalog(&fixture()?, "codex_exact")?;
    let description = codex_exec_description(&tools, CodexCatalog::Exact);
    let (preamble, _) = description
        .split_once("\n\nNested tool declarations, all members of `declare const tools`:")
        .ok_or("missing nested declaration header")?;
    assert_eq!(
        digest(preamble),
        "ccfe79dea88b7da1eb6c4e6b400af49c64fea045d20038e5cb69401450abcc4c"
    );
    assert_eq!(
        CODEX_WAIT_DESCRIPTION,
        format!(
            "Waits on a yielded `exec` cell and returns new output or completion.\n{}",
            plakous_codex_code_mode_protocol::build_wait_tool_description()
                .trim()
                .replace(
                    "Defaults to 10000 ms.",
                    "Defaults to 10000 ms; clamped to at most 600000 ms."
                )
        )
    );
    Ok(())
}

#[test]
fn exec_pragma_parses_as_before() -> TestResult {
    let fixture = fixture()?;
    let cases = fixture["pragma"].as_array().ok_or("pragma")?;
    assert!(cases.len() >= 10);
    for case in cases {
        let input = case["input"].as_str().ok_or("input")?;
        let expected = &case["result"];
        match parse_exec_source(input) {
            Ok(parsed) => {
                assert_eq!(
                    parsed.code,
                    expected["code"].as_str().ok_or("code")?,
                    "{input:?}"
                );
                assert_eq!(
                    parsed.yield_time_ms,
                    expected["yield_time_ms"].as_u64(),
                    "{input:?}"
                );
                assert_eq!(
                    parsed.max_output_tokens.map(|n| n as u64),
                    expected["max_output_tokens"].as_u64(),
                    "{input:?}"
                );
            }
            Err(error) => assert_eq!(
                Some(error.as_str()),
                expected["error"].as_str(),
                "{input:?}"
            ),
        }
    }
    Ok(())
}

#[test]
fn javascript_and_python_cell_text_is_unchanged() -> TestResult {
    let fixture = fixture()?;
    // (catalog, exec_js, structured exec_py, custom exec_py, bootstrap source)
    for (name, js, py, custom, bootstrap) in [
        (
            "coding_codex",
            "94f53472e9962193aabad42061ef757e4e98484b456ed0ee9cc0fd660495e735",
            "35be076f47a2166af998b3549030126f9cae9cb3412199cc16be337640f00f39",
            "6bed5c3b0e13a06a8d040daeaec54b09b564a3cc184dd4b2ea031d73bab35b7a",
            "41b43edff8743fcf445e1dbb096a454cc87a00c79722995f8bf42fa98ed0cc9c",
        ),
        (
            "coding_pi",
            "6bc89a3d00f6e416e4d30501282abeecd15dc4d42008e22fa0a46f058893af43",
            "705adb658baf0f58e28b50e607e24abd6b00125f781b119cbecad152a42d1a98",
            "a9a87855a7aa3e4a7c3b3ea42abca9c47ee418eebbd70dae386a7fd2217e3f79",
            "1f0fd8025c4d59c37ebe8b00df3a56d3fb038fabdda3fecd5c1a4679c1204462",
        ),
        (
            "coding_claude",
            "69ef87519757709fe90e6310497da92bd567bc3626997173d2fc2fab9f56ab55",
            "e596ddd0111f824598028b0d7185817a63481e1c091cba32f5bdd6297015eea3",
            "28e39f9aed55176195eed06850b1daa0a4fb30e8606b8c5ff3384efe8d3424ba",
            "392c22b5cda0757d9a8974b3ab9d634665b5b1b1900aa57cada27f671e3c5851",
        ),
        (
            "coding_grok",
            "5a626315237466f67ca16abf903a85e5a6fad1ac097245159bcf979492f480d3",
            "ba13c287ded75fa649d8370b06ddd40ce2d95d0c09165b5beb9ed027182d5444",
            "21e61c466de49d6e5b79f1f987c6cac2e471b675ca044261962def83bd95a3df",
            "fd7c12b849221c06d997f74d889b27db25b630ddf0ffb08ee10c0de10420d1b0",
        ),
    ] {
        let tools = catalog(&fixture, name)?;
        assert_eq!(digest(&javascript_exec_description(&tools)), js, "{name}");
        assert_eq!(digest(&python_exec_description(&tools)), py, "{name}");
        assert_eq!(
            digest(&python_custom_exec_description(&tools)),
            custom,
            "{name}"
        );
        let generated = python_bootstrap(&tools)?.ok_or("no bootstrap")?;
        assert_eq!(digest(&generated.source), bootstrap, "{name}");
    }
    let tools = catalog(&fixture, "coding_codex")?;
    let bindings = python_bootstrap(&tools)?
        .ok_or("no bootstrap")?
        .bindings
        .into_iter()
        .map(|binding| {
            (
                binding.function,
                binding.tool,
                binding.input == PythonInput::String,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        bindings,
        [
            ("_plakous_host_0".to_owned(), "apply_patch".to_owned(), true),
            (
                "_plakous_host_1".to_owned(),
                "exec_command".to_owned(),
                false
            ),
            (
                "_plakous_host_2".to_owned(),
                "update_plan".to_owned(),
                false
            ),
            ("_plakous_host_3".to_owned(), "view_image".to_owned(), false),
            (
                "_plakous_host_4".to_owned(),
                "write_stdin".to_owned(),
                false
            ),
        ]
    );
    for (schema, pinned) in [
        (
            javascript_exec_schema(),
            "cefadf568784bc255fac51f6ec9d9b1d26fc4990e6f9e25ac164f3932263fb9b",
        ),
        (
            javascript_wait_schema(),
            "bea8bd1ab070286e372f38edbbcc783309fcb9a18557f7ec0eed94fd5147ce73",
        ),
        (
            python_exec_schema(),
            "5dd6b2f3e058153e42f0542c74f6a07fb1170ddd5f1de4cc58152acca8816794",
        ),
        (
            python_wait_schema(),
            "b753ad3e2e3304b377733da9b7a6de112dfcb2cd56c447343af373038c792c28",
        ),
        (
            python_sdk_run_schema(),
            "8c2d5b6448890fa210e8026ac4d5fa15874fbac7feae1b10170fd2a11691b933",
        ),
    ] {
        assert_eq!(schema_digest(&schema)?, pinned);
    }
    assert_eq!(
        digest(JAVASCRIPT_WAIT_DESCRIPTION),
        "60d18f036c419a576160ac460f4399211db6e8f0bd90101c039ef74b69a3cc0c"
    );
    assert_eq!(
        digest(PYTHON_WAIT_DESCRIPTION),
        "29f8bddc671852f8335f4501cc733397ffc7687f8a26a087f7f0dadeb0aee29f"
    );
    assert_eq!(PYTHON_CUSTOM_EXEC_GRAMMAR, "start: /(?s).+/");
    assert_eq!(PYTHON_SOURCE_BYTES, 262_144);
    Ok(())
}

/// The SDK `run_py` text over the predecessor's 300 s foreground limit.
#[test]
fn python_sdk_text_is_unchanged() {
    assert_eq!(
        digest(&python_sdk_description(Duration::from_secs(300))),
        "75287570a466b14914c8834093b3509d89de94adf72b26310b0cd1e17fed0c19"
    );
}
