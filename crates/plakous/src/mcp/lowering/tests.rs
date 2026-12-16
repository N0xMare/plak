use serde_json::json;

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn lower(schema: &Value) -> Result<Value, SchemaRefusal> {
    let Value::Object(schema) = schema else {
        return Err(SchemaRefusal::new("test schema is not an object"));
    };
    lower_input_schema(schema).map(|lowered| lowered.wire_document())
}

fn refusal(schema: &Value) -> String {
    match lower(schema) {
        Ok(lowered) => format!("unexpectedly lowered: {lowered}"),
        Err(refusal) => refusal.reason().to_owned(),
    }
}

#[test]
fn annotation_keywords_are_dropped_and_objects_closed() -> TestResult {
    let lowered = lower(&json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "$id": "urn:x",
        "$comment": "c",
        "title": "Args",
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "format": "uri",
                "pattern": "^/",
                "default": "/",
                "examples": ["/a"],
                "readOnly": false,
                "writeOnly": false,
                "deprecated": false,
                "title": "Path",
                "description": "where"
            }
        },
        "required": ["path"]
    }))?;
    assert_eq!(
        lowered,
        json!({
            "title": "Args",
            "type": "object",
            "properties": {
                "path": {"type": "string", "title": "Path", "description": "where"}
            },
            "required": ["path"],
            "additionalProperties": false
        })
    );
    Ok(())
}

#[test]
fn open_objects_and_missing_members_are_tightened() -> TestResult {
    for additional in [json!(true), json!({}), Value::Null] {
        let mut schema = json!({"type": "object", "properties": {"a": {"type": "object"}}});
        if !additional.is_null() {
            schema["additionalProperties"] = additional;
        }
        assert_eq!(
            lower(&schema)?,
            json!({
                "type": "object",
                "properties": {
                    "a": {"type": "object", "properties": {}, "required": [], "additionalProperties": false}
                },
                "required": [],
                "additionalProperties": false
            })
        );
    }
    // An empty root (a tool with no arguments) lowers to the empty object.
    assert_eq!(
        lower(&json!({"type": "object"}))?,
        json!({"type": "object", "properties": {}, "required": [], "additionalProperties": false})
    );
    Ok(())
}

#[test]
fn local_refs_are_inlined_with_sibling_annotations() -> TestResult {
    let lowered = lower(&json!({
        "type": "object",
        "$defs": {"Owner": {"type": "object", "properties": {"login": {"type": "string"}}, "required": ["login"]}},
        "properties": {
            "owner": {"$ref": "#/$defs/Owner", "description": "repo owner"},
            "other": {"$ref": "#/$defs/Owner"}
        },
        "required": ["owner"]
    }))?;
    let owner = json!({
        "type": "object",
        "properties": {"login": {"type": "string"}},
        "required": ["login"],
        "additionalProperties": false
    });
    let mut described = owner.clone();
    described["description"] = json!("repo owner");
    assert_eq!(lowered["properties"]["owner"], described);
    assert_eq!(lowered["properties"]["other"], owner);
    // `definitions` is the draft-07 spelling of the same thing.
    let draft7 = lower(&json!({
        "type": "object",
        "definitions": {"N": {"type": "integer"}},
        "properties": {"n": {"$ref": "#/definitions/N"}}
    }))?;
    assert_eq!(draft7["properties"]["n"], json!({"type": "integer"}));
    Ok(())
}

#[test]
fn pydantic_optionals_become_their_type_and_leave_required() -> TestResult {
    let lowered = lower(&json!({
        "type": "object",
        "properties": {
            "a": {"anyOf": [{"type": "string"}, {"type": "null"}], "default": null, "title": "A"},
            "b": {"oneOf": [{"type": "null"}, {"type": "integer"}]},
            "c": {"type": ["boolean", "null"]},
            "d": {"type": ["string", "null"], "enum": ["x", "y", null]},
            "e": {"type": "string"}
        },
        "required": ["a", "b", "c", "d", "e"]
    }))?;
    assert_eq!(
        lowered,
        json!({
            "type": "object",
            "properties": {
                "a": {"type": "string", "title": "A"},
                "b": {"type": "integer"},
                "c": {"type": "boolean"},
                "d": {"type": "string", "enum": ["x", "y"]},
                "e": {"type": "string"}
            },
            "required": ["e"],
            "additionalProperties": false
        })
    );
    Ok(())
}

#[test]
fn types_are_inferred_from_properties_and_homogeneous_enums() -> TestResult {
    let lowered = lower(&json!({
        "properties": {"mode": {"enum": ["fast", "slow"]}, "n": {"enum": [1, 2]}}
    }))?;
    assert_eq!(lowered["type"], json!("object"));
    assert_eq!(lowered["properties"]["mode"]["type"], json!("string"));
    assert_eq!(lowered["properties"]["n"]["type"], json!("integer"));
    assert_eq!(
        refusal(&json!({"type": "object", "properties": {"m": {"enum": ["a", 1]}}})),
        "untyped schema at /properties/m"
    );
    Ok(())
}

#[test]
fn each_unsupported_construct_is_refused_by_name() {
    let object = |property: Value| json!({"type": "object", "properties": {"p": property}});
    let cases = [
        (
            json!({"type": "object", "$defs": {"N": {"type": "object", "properties": {"next": {"$ref": "#/$defs/N"}}}}, "properties": {"n": {"$ref": "#/$defs/N"}}}),
            "recursive $ref #/$defs/N",
        ),
        (
            object(json!({"$ref": "https://example.com/schema"})),
            "$ref https://example.com/schema at /properties/p is not a local definition",
        ),
        (
            object(json!({"type": "object", "additionalProperties": {"type": "string"}})),
            "additionalProperties with a schema at /properties/p",
        ),
        (
            object(json!({"allOf": [{"type": "string"}]})),
            "allOf at /properties/p",
        ),
        (
            object(json!({"anyOf": [{"type": "string"}, {"type": "integer"}]})),
            "anyOf at /properties/p",
        ),
        (
            object(json!({"oneOf": [{"type": "string"}, {"type": "null"}, {"type": "integer"}]})),
            "oneOf at /properties/p",
        ),
        (
            object(json!({"type": ["string", "integer"]})),
            "type at /properties/p",
        ),
        (object(json!({"type": "null"})), "type at /properties/p"),
        (object(json!({"const": "x"})), "const at /properties/p"),
        (
            object(json!({"type": "array", "items": [{"type": "string"}]})),
            "tuple items at /properties/p",
        ),
        (
            object(json!({"type": "array"})),
            "array without items at /properties/p",
        ),
        (
            object(json!({"type": "integer", "multipleOf": 2})),
            "multipleOf at /properties/p",
        ),
        (
            object(json!({"$ref": "#/$defs/X", "minimum": 1})),
            "$ref #/$defs/X at /properties/p is not a local definition",
        ),
        (
            json!({"type": "string"}),
            "the root schema is not an object",
        ),
    ];
    for (schema, expected) in cases {
        assert_eq!(refusal(&schema), expected, "{schema}");
    }
}

#[test]
fn limits_beyond_v2_are_refused() {
    let wide = (0..65)
        .map(|index| (format!("p{index}"), json!({"type": "string"})))
        .collect::<Map<_, _>>();
    assert!(
        refusal(&json!({"type": "object", "properties": wide}))
            .starts_with("outside the portable schema limits")
    );
    // Lowering refuses depth itself, at the same bound V2 enforces.
    let mut deep = json!({"type": "string"});
    for _ in 0..8 {
        deep = json!({"type": "object", "properties": {"d": deep}});
    }
    assert!(lower(&deep).is_ok());
    let deep = json!({"type": "object", "properties": {"d": deep}});
    assert_eq!(
        refusal(&deep),
        "schema deeper than 8 at /properties/d/properties/d/properties/d/properties/d/properties/d/properties/d/properties/d/properties/d/properties/d"
    );
    let many = (0..129)
        .map(|index| json!(format!("v{index}")))
        .collect::<Vec<_>>();
    assert!(
        refusal(&json!({"type": "object", "properties": {"e": {"type": "string", "enum": many}}}))
            .starts_with("outside the portable schema limits")
    );
}

#[test]
fn ref_siblings_other_than_annotations_are_refused() {
    let schema = json!({
        "type": "object",
        "$defs": {"X": {"type": "integer"}},
        "properties": {"p": {"$ref": "#/$defs/X", "minimum": 1}}
    });
    assert_eq!(refusal(&schema), "minimum beside $ref at /properties/p");
}

#[test]
fn vendor_extension_keywords_are_dropped_like_annotations() -> TestResult {
    // GitHub MCP's get_file_contents marks routed arguments this way.
    let lowered = lower(&json!({
        "type": "object",
        "x-vendor-root": true,
        "properties": {
            "owner": {"type": "string", "description": "Repository owner", "x-mcp-header": "owner"},
            "repo": {"type": "string", "x-mcp-header": "repo"}
        },
        "required": ["owner", "repo"]
    }))?;
    assert_eq!(
        lowered,
        json!({
            "type": "object",
            "properties": {
                "owner": {"type": "string", "description": "Repository owner"},
                "repo": {"type": "string"}
            },
            "required": ["owner", "repo"],
            "additionalProperties": false
        })
    );
    assert_eq!(
        refusal(&json!({"type": "object", "properties": {"a": {"type": "string", "xmcp": 1}}})),
        "xmcp at /properties/a"
    );
    Ok(())
}

/// `$defs` where each definition holds two references to the next. Inlining
/// doubles per level, so this is 2^levels nodes without a work bound.
fn doubling_definitions(levels: usize) -> Value {
    let mut definitions = Map::new();
    for level in 0..levels {
        let next = json!({"$ref": format!("#/$defs/d{}", level + 1)});
        definitions.insert(
            format!("d{level}"),
            json!({"type": "object", "properties": {"a": next, "b": next}}),
        );
    }
    definitions.insert(format!("d{levels}"), json!({"type": "string"}));
    json!({
        "type": "object",
        "$defs": definitions,
        "properties": {"root": {"$ref": "#/$defs/d0"}}
    })
}

#[test]
fn reference_expansion_beyond_v2_bounds_is_refused_without_expanding_it() {
    // 2^40 inlined nodes: this returns only because expansion stops at the
    // first node past the V2 depth bound.
    assert_eq!(
        refusal(&doubling_definitions(40)),
        "schema deeper than 8 at /properties/root/properties/a/properties/a/properties/a/properties/a/properties/a/properties/a/properties/a/properties/a"
    );
    // Shallow but wide: 7 levels of 8 references each stays within depth
    // and still inlines past the V2 node budget.
    let mut definitions = Map::new();
    for level in 0..7 {
        let next = json!({"$ref": format!("#/$defs/d{}", level + 1)});
        let properties = (0..8)
            .map(|index| (format!("p{index}"), next.clone()))
            .collect::<Map<_, _>>();
        definitions.insert(
            format!("d{level}"),
            json!({"type": "object", "properties": properties}),
        );
    }
    definitions.insert("d7".into(), json!({"type": "string"}));
    let wide = json!({
        "type": "object",
        "$defs": definitions,
        "properties": {"root": {"$ref": "#/$defs/d0"}}
    });
    assert!(refusal(&wide).starts_with("schema larger than 4096 nodes at /properties/root/"));
}

#[test]
fn a_long_reference_chain_is_refused_without_exhausting_the_stack() {
    let mut definitions = Map::new();
    for level in 0..20_000 {
        definitions.insert(
            format!("d{level}"),
            json!({"$ref": format!("#/$defs/d{}", level + 1)}),
        );
    }
    definitions.insert("d20000".into(), json!({"type": "string"}));
    let schema = json!({
        "type": "object",
        "$defs": definitions,
        "properties": {"p": {"$ref": "#/$defs/d0"}}
    });
    assert_eq!(
        refusal(&schema),
        "$ref chain longer than 64 at /properties/p"
    );
}

#[test]
fn a_tool_with_a_broken_ref_is_omitted_and_its_siblings_still_list() -> TestResult {
    use crate::mcp::{FrozenMcpListing, McpTool, McpToolSelection};
    use plakous_tools::McpServerName;

    let tool = |name: &str, schema: Value| -> Result<McpTool, serde_json::Error> {
        serde_json::from_value(json!({"name": name, "inputSchema": schema}))
    };
    let tools = [
        tool(
            "dangling",
            json!({"type": "object", "properties": {"p": {"$ref": "#/$defs/Missing"}}}),
        )?,
        tool("exploding", doubling_definitions(40))?,
        tool(
            "fine",
            json!({"type": "object", "properties": {"q": {"type": "string"}}}),
        )?,
    ];
    let server = McpServerName::new("srv")?;
    let listing = FrozenMcpListing::freeze(&server, &tools, None, &McpToolSelection::All)?;
    let listed = listing
        .records()
        .iter()
        .map(crate::mcp::McpToolRecord::mcp_name)
        .collect::<Vec<_>>();
    assert_eq!(listed, ["fine"]);
    assert_eq!(listing.notices().len(), 2);
    assert_eq!(
        listing.notices()[0],
        "mcp tool srv/dangling: input schema is not lowerable: \
         $ref #/$defs/Missing at /properties/p is not a local definition; omitted"
    );
    assert!(listing.notices()[1].starts_with(
        "mcp tool srv/exploding: input schema is not lowerable: schema deeper than 8 at "
    ));
    // Naming the broken tool explicitly still refuses the bind, by name.
    let named = FrozenMcpListing::freeze(
        &server,
        &tools,
        None,
        &McpToolSelection::Named(vec!["dangling".into()]),
    )
    .err()
    .ok_or("a named unlowerable tool must refuse")?;
    assert!(named.to_string().contains("mcp tool srv/dangling"));
    Ok(())
}

#[test]
fn ref_fanout_byte_budget_and_nested_nullable_unions_fail_closed()
-> Result<(), Box<dyn std::error::Error>> {
    // 8 KiB definition referenced 500 times must fail at the lowered byte
    // budget instead of cloning megabytes.
    let big_desc = "x".repeat(8 * 1024);
    let mut properties = Map::new();
    for i in 0..500 {
        properties.insert(format!("p{i}"), json!({ "$ref": "#/$defs/Big" }));
    }
    let fanout = json!({
        "type": "object",
        "$defs": { "Big": { "type": "string", "description": big_desc } },
        "properties": properties
    });
    let err = lower_input_schema(fanout.as_object().ok_or("object")?)
        .err()
        .ok_or("byte fanout must refuse")?;
    assert!(err.to_string().contains("bytes"), "{err}");

    // Deeply nested nullable unions must refuse before overflowing the stack.
    let mut nested = json!({ "type": "string" });
    for _ in 0..100 {
        nested = json!({ "anyOf": [nested, { "type": "null" }] });
    }
    let union_schema = json!({
        "type": "object",
        "properties": { "a": nested }
    });
    let err = lower_input_schema(union_schema.as_object().ok_or("object")?)
        .err()
        .ok_or("deep nullable union must refuse")?;
    assert!(err.to_string().contains("nesting"), "{err}");
    Ok(())
}
