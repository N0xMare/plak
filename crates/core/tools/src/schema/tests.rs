use super::*;
use plakous_model::{
    PortableToolSchemaV2, ToolConcurrency, ToolEffect, ToolInputContract, ToolName,
    ToolOutputContract,
};
use serde_json::json;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn definition() -> TestResult<ToolDefinition> {
    definition_with_schema(json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object",
        "properties":{"value":{"type":"integer"}},
        "required":["value"],
        "additionalProperties":false
    }))
}

fn definition_with_schema(schema: Value) -> TestResult<ToolDefinition> {
    Ok(ToolDefinition::new(
        ToolName::new("lookup")?,
        "1",
        "lookup",
        ToolInputContract::Structured(PortableToolSchemaV2::new(schema)?),
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Parallel,
        ToolEffect::ReadOnly,
    )?)
}

#[test]
fn numeric_rejection_names_the_limit_without_echoing_other_arguments() -> TestResult {
    let definition = definition_with_schema(json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object", "properties":{
            "timeout":{"type":"integer","minimum":0,"maximum":300_000},
            "command":{"type":"string"}
        }, "required":["command"], "additionalProperties":false
    }))?;
    let schema = ValidatedToolSchema::compile(
        &definition,
        SchemaLimits::default(),
        ArgumentLimits::default(),
    )?;
    let error = schema
        .validate_arguments(r#"{"command":"private-command-sentinel","timeout":600000}"#)
        .err()
        .ok_or("an excessive timeout must fail validation")?;
    assert_eq!(error.kind(), ToolRuntimeErrorKind::InvalidArguments);
    assert!(
        error
            .message()
            .as_str()
            .contains("timeout must be at most 300000")
    );
    assert!(
        !error
            .message()
            .as_str()
            .contains("private-command-sentinel")
    );
    assert!(
        schema
            .validate_arguments(r#"{"command":"ok","timeout":300000}"#)
            .is_ok()
    );
    Ok(())
}

#[test]
fn local_validation_accepts_an_exact_portable_instance() -> TestResult {
    let schema = ValidatedToolSchema::compile(
        &definition()?,
        SchemaLimits::default(),
        ArgumentLimits::default(),
    )?;
    assert!(schema.validate_arguments(r#"{"value":2}"#).is_ok());
    assert!(
        schema
            .validate_arguments(r#"{"value":2,"value":3}"#)
            .is_err()
    );
    assert!(
        schema
            .validate_arguments(r#"{"value":2,"optional":null}"#)
            .is_err()
    );
    assert!(
        schema
            .validate_arguments(r#"{"value":2,"optional":"x"}"#)
            .is_err()
    );
    Ok(())
}

#[test]
fn compile_rejects_zero_or_wider_argument_limits() -> TestResult {
    let defaults = ArgumentLimits::default();
    let invalid_limits = [
        ArgumentLimits {
            max_bytes: 0,
            ..defaults
        },
        ArgumentLimits {
            max_depth: 0,
            ..defaults
        },
        ArgumentLimits {
            max_nodes: 0,
            ..defaults
        },
        ArgumentLimits {
            max_string_bytes: 0,
            ..defaults
        },
        ArgumentLimits {
            max_bytes: defaults.max_bytes + 1,
            ..defaults
        },
        ArgumentLimits {
            max_depth: defaults.max_depth + 1,
            ..defaults
        },
        ArgumentLimits {
            max_nodes: defaults.max_nodes + 1,
            ..defaults
        },
        ArgumentLimits {
            max_string_bytes: defaults.max_string_bytes + 1,
            ..defaults
        },
    ];
    for limits in invalid_limits {
        let error = ValidatedToolSchema::compile(&definition()?, SchemaLimits::default(), limits)
            .err()
            .ok_or("invalid argument limits compiled")?;
        assert_eq!(error.kind(), ToolRuntimeErrorKind::InvalidDefinition);
    }
    Ok(())
}

#[test]
fn structured_byte_limit_accepts_exactly_at_limit_and_rejects_plus_one() -> TestResult {
    let schema = ValidatedToolSchema::compile(
        &definition_with_schema(json!({
            "$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"object",
            "properties":{},
            "required":[],
            "additionalProperties":false
        }))?,
        SchemaLimits::default(),
        ArgumentLimits {
            max_bytes: 2,
            ..ArgumentLimits::default()
        },
    )?;
    assert!(schema.validate_arguments("{}").is_ok());
    assert_eq!(
        schema
            .validate_arguments(" {}")
            .err()
            .map(|error| error.kind()),
        Some(ToolRuntimeErrorKind::ResourceLimit)
    );
    Ok(())
}

#[test]
fn structured_depth_limit_accepts_exactly_at_limit_and_rejects_plus_one() -> TestResult {
    let limits = ArgumentLimits {
        max_depth: 2,
        ..ArgumentLimits::default()
    };
    let at_limit = ValidatedToolSchema::compile(
        &definition_with_schema(array_definition(1))?,
        SchemaLimits::default(),
        limits,
    )?;
    let plus_one = ValidatedToolSchema::compile(
        &definition_with_schema(array_definition(2))?,
        SchemaLimits::default(),
        limits,
    )?;
    assert!(at_limit.validate_arguments(r#"{"value":[1]}"#).is_ok());
    assert_eq!(
        plus_one
            .validate_arguments(r#"{"value":[[1]]}"#)
            .err()
            .map(|error| error.kind()),
        Some(ToolRuntimeErrorKind::ResourceLimit)
    );
    Ok(())
}

#[test]
fn structured_node_limit_accepts_exactly_at_limit_and_rejects_plus_one() -> TestResult {
    let schema = ValidatedToolSchema::compile(
        &definition_with_schema(array_definition(1))?,
        SchemaLimits::default(),
        ArgumentLimits {
            max_nodes: 4,
            ..ArgumentLimits::default()
        },
    )?;
    assert!(schema.validate_arguments(r#"{"value":[1,2]}"#).is_ok());
    assert_eq!(
        schema
            .validate_arguments(r#"{"value":[1,2,3]}"#)
            .err()
            .map(|error| error.kind()),
        Some(ToolRuntimeErrorKind::ResourceLimit)
    );
    Ok(())
}

#[test]
fn structured_string_limit_accepts_exactly_at_limit_and_rejects_plus_one() -> TestResult {
    let limits = ArgumentLimits {
        max_string_bytes: 4,
        ..ArgumentLimits::default()
    };
    let value_schema = ValidatedToolSchema::compile(
        &definition_with_schema(json!({
            "$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"object",
            "properties":{"v":{"type":"string"}},
            "required":["v"],
            "additionalProperties":false
        }))?,
        SchemaLimits::default(),
        limits,
    )?;
    assert!(value_schema.validate_arguments(r#"{"v":"1234"}"#).is_ok());
    assert_eq!(
        value_schema
            .validate_arguments(r#"{"v":"12345"}"#)
            .err()
            .map(|error| error.kind()),
        Some(ToolRuntimeErrorKind::ResourceLimit)
    );

    let at_limit_key = ValidatedToolSchema::compile(
        &definition_with_schema(key_definition("1234"))?,
        SchemaLimits::default(),
        limits,
    )?;
    let plus_one_key = ValidatedToolSchema::compile(
        &definition_with_schema(key_definition("12345"))?,
        SchemaLimits::default(),
        limits,
    )?;
    assert!(at_limit_key.validate_arguments(r#"{"1234":1}"#).is_ok());
    assert_eq!(
        plus_one_key
            .validate_arguments(r#"{"12345":1}"#)
            .err()
            .map(|error| error.kind()),
        Some(ToolRuntimeErrorKind::ResourceLimit)
    );
    Ok(())
}

fn array_definition(nested_arrays: usize) -> Value {
    let mut item = json!({"type":"integer"});
    for _ in 0..nested_arrays {
        item = json!({"type":"array", "items":item});
    }
    json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object",
        "properties":{"value":item},
        "required":["value"],
        "additionalProperties":false
    })
}

fn key_definition(key: &str) -> Value {
    json!({
        "$schema":"https://json-schema.org/draft/2020-12/schema",
        "type":"object",
        "properties":{key:{"type":"integer"}},
        "required":[key],
        "additionalProperties":false
    })
}

fn coercion_schema() -> TestResult<ValidatedToolSchema> {
    Ok(ValidatedToolSchema::compile(
        &definition_with_schema(json!({
            "$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"object",
            "properties":{
                "count":{"type":"integer","maximum":10},
                "ratio":{"type":"number"},
                "flag":{"type":"boolean"},
                "label":{"type":"string"},
                "tags":{"type":"array","items":{"type":"string"}},
                "points":{"type":"array","items":{
                    "type":"object",
                    "properties":{"x":{"type":"integer"}},
                    "required":["x"],
                    "additionalProperties":false
                }}
            },
            "required":["count"],
            "additionalProperties":false
        }))?,
        SchemaLimits::default(),
        ArgumentLimits::default(),
    )?)
}

/// Coerced input carries the same value, bytes and digest as input the model
/// should have sent.
fn assert_coerces_to(schema: &ValidatedToolSchema, sent: &str, expected: &str) -> TestResult {
    let coerced = schema.validate_arguments(sent)?;
    let exact = schema.validate_arguments(expected)?;
    assert_eq!(coerced.value(), exact.value(), "{sent}");
    assert_eq!(coerced.canonical(), exact.canonical(), "{sent}");
    assert_eq!(coerced.digest(), exact.digest(), "{sent}");
    assert_eq!(coerced.raw_bytes(), sent.len());
    Ok(())
}

#[test]
fn common_model_argument_shapes_coerce_to_the_declared_types() -> TestResult {
    let schema = coercion_schema()?;
    for (sent, expected) in [
        // An optional property sent as null is omitted, at any depth.
        (r#"{"count":1,"label":null,"flag":null}"#, r#"{"count":1}"#),
        (
            r#"{"count":1,"points":[{"x":"2"}]}"#,
            r#"{"count":1,"points":[{"x":2}]}"#,
        ),
        // Exact JSON scalar literals become the declared scalar type.
        (r#"{"count":"7"}"#, r#"{"count":7}"#),
        (r#"{"count":"-3"}"#, r#"{"count":-3}"#),
        (r#"{"count":1,"ratio":"2.5"}"#, r#"{"count":1,"ratio":2.5}"#),
        (r#"{"count":1,"ratio":"1e2"}"#, r#"{"count":1,"ratio":100}"#),
        (r#"{"count":1,"flag":"true"}"#, r#"{"count":1,"flag":true}"#),
        (
            r#"{"count":1,"flag":"false"}"#,
            r#"{"count":1,"flag":false}"#,
        ),
        // A single value where an array is declared becomes one element,
        // and that element is coerced too.
        (r#"{"count":1,"tags":"a"}"#, r#"{"count":1,"tags":["a"]}"#),
        (
            r#"{"count":1,"points":{"x":"4"}}"#,
            r#"{"count":1,"points":[{"x":4}]}"#,
        ),
    ] {
        assert_coerces_to(&schema, sent, expected)?;
    }
    Ok(())
}

#[test]
fn coercion_refuses_every_ambiguous_or_contract_breaking_shape() -> TestResult {
    let schema = coercion_schema()?;
    for sent in [
        // Required properties stay required; null never stands in for them.
        r#"{"count":null}"#,
        r#"{"label":"x"}"#,
        // A null for an undeclared property still breaks the closed object.
        r#"{"count":1,"other":null}"#,
        r#"{"count":1,"other":"7"}"#,
        // Only an exact literal of the declared type converts.
        r#"{"count":"4.5"}"#,
        r#"{"count":" 7"}"#,
        r#"{"count":"7 "}"#,
        r#"{"count":""}"#,
        r#"{"count":"0x07"}"#,
        r#"{"count":"07"}"#,
        r#"{"count":"+7"}"#,
        r#"{"count":"7abc"}"#,
        r#"{"count":"NaN"}"#,
        r#"{"count":1,"ratio":"Infinity"}"#,
        r#"{"count":1,"flag":"True"}"#,
        r#"{"count":1,"flag":"1"}"#,
        r#"{"count":1,"flag":1}"#,
        // A string is never produced from another type.
        r#"{"count":1,"label":42}"#,
        // A wrapped element must still match its items; a stringified array
        // is not one element, and null is not an element.
        r#"{"count":1,"tags":5}"#,
        r#"{"count":1,"tags":"[\"a\"]"}"#,
        r#"{"count":1,"tags":null,"label":7}"#,
        r#"{"count":1,"points":{"x":1,"y":2}}"#,
        // Duplicate keys are refused before any coercion.
        r#"{"count":"1","count":"2"}"#,
    ] {
        let error = schema
            .validate_arguments(sent)
            .err()
            .ok_or_else(|| format!("{sent} must be rejected"))?;
        assert_eq!(
            error.kind(),
            ToolRuntimeErrorKind::InvalidArguments,
            "{sent}"
        );
    }
    // Input that already validates is used byte for byte, not normalized.
    let exact = schema.validate_arguments(r#"{"count":1,"label":"7"}"#)?;
    assert_eq!(exact.value().as_ref(), &json!({"count":1,"label":"7"}));
    Ok(())
}

#[test]
fn coerced_input_keeps_bound_diagnostics_and_structural_limits() -> TestResult {
    let error = coercion_schema()?
        .validate_arguments(r#"{"count":"11","label":"private-sentinel"}"#)
        .err()
        .ok_or("a coerced value above its maximum must fail")?;
    assert_eq!(error.kind(), ToolRuntimeErrorKind::InvalidArguments);
    assert!(
        error
            .message()
            .as_str()
            .contains("count must be at most 10")
    );
    assert!(!error.message().as_str().contains("private-sentinel"));

    // Wrapping adds a level: the depth limit binds the coerced value.
    let shallow = ValidatedToolSchema::compile(
        &definition_with_schema(array_definition(1))?,
        SchemaLimits::default(),
        ArgumentLimits {
            max_depth: 1,
            ..ArgumentLimits::default()
        },
    )?;
    assert_eq!(
        shallow
            .validate_arguments(r#"{"value":1}"#)
            .err()
            .map(|error| error.kind()),
        Some(ToolRuntimeErrorKind::ResourceLimit)
    );

    // String coercion enforces the same SemanticJsonV1 number-lexeme rules as bare numbers.
    let numeric = ValidatedToolSchema::compile(
        &definition_with_schema(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": { "x": { "type": "number" } },
            "required": ["x"],
            "additionalProperties": false
        }))?,
        SchemaLimits::default(),
        ArgumentLimits::default(),
    )?;
    assert_eq!(
        numeric
            .validate_arguments(r#"{"x":"1e-400"}"#)
            .err()
            .map(|error| error.kind()),
        Some(ToolRuntimeErrorKind::InvalidArguments)
    );
    Ok(())
}
