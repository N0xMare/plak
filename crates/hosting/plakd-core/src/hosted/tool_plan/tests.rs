use plakous::tools::McpServerName;

use super::*;
use crate::hosted::account::Vertical;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[test]
fn hosted_plan_refuses_native_fetch_and_mcp_even_with_other_capabilities() -> TestResult {
    for name in ["fetch_url", "web_fetch", "mcp:github"] {
        let selection = TemplateToolSelection::parse(["web_search", name])?;
        let refused = selection
            .hosted_plan(Vertical::Anthropic, &OptionalTool::ALL)
            .expect_err("native tool cannot bind on a hosted line");
        assert_eq!(refused.to_string(), name);
    }
    Ok(())
}

fn server(id: &str) -> TestResult<McpServerName> {
    Ok(McpServerName::new(id)?)
}

#[test]
fn selection_parse_table() -> TestResult {
    let accepted: [(&str, SelectedTool); 8] = [
        (
            "web_search",
            SelectedTool::Optional(OptionalTool::WebSearch),
        ),
        ("web_fetch", SelectedTool::Optional(OptionalTool::WebFetch)),
        ("x_search", SelectedTool::Optional(OptionalTool::XSearch)),
        ("fetch_url", SelectedTool::Optional(OptionalTool::FetchUrl)),
        ("image_gen", SelectedTool::Optional(OptionalTool::ImageGen)),
        ("mcp:github", SelectedTool::McpServer(server("github")?)),
        (
            "mcp:linear/list_issues",
            SelectedTool::McpTool {
                server: server("linear")?,
                tool: "list_issues".to_owned(),
            },
        ),
        (
            "mcp:my_srv/a/b.c-d",
            SelectedTool::McpTool {
                server: server("my_srv")?,
                tool: "a/b.c-d".to_owned(),
            },
        ),
    ];
    for (name, expected) in accepted {
        let parsed = SelectedTool::parse(name)?;
        assert_eq!(parsed, expected, "{name}");
        assert_eq!(parsed.to_string(), name, "round trip {name}");
    }

    let unknown = |name: &str| ToolSelectionError::Unknown {
        name: name.to_owned(),
    };
    let bad_server = |name: &str| ToolSelectionError::InvalidMcpServer {
        name: name.to_owned(),
    };
    let bad_tool = |name: &str| ToolSelectionError::InvalidMcpTool {
        name: name.to_owned(),
    };
    let long_tool = format!("mcp:github/{}", "t".repeat(MAX_MCP_TOOL_NAME_BYTES + 1));
    let refused = [
        ("", unknown("")),
        ("WEB_SEARCH", unknown("WEB_SEARCH")),
        ("websearch", unknown("websearch")),
        ("code_execution", unknown("code_execution")),
        ("mcp", unknown("mcp")),
        ("mcp:", bad_server("mcp:")),
        ("mcp:GitHub", bad_server("mcp:GitHub")),
        ("mcp:git__hub", bad_server("mcp:git__hub")),
        ("mcp:git-hub", bad_server("mcp:git-hub")),
        ("mcp:/tool", bad_server("mcp:/tool")),
        ("mcp:github/", bad_tool("mcp:github/")),
        ("mcp:github/a b", bad_tool("mcp:github/a b")),
        ("mcp:github/a\nb", bad_tool("mcp:github/a\nb")),
        (long_tool.as_str(), bad_tool(&long_tool)),
    ];
    for (name, expected) in refused {
        assert_eq!(SelectedTool::parse(name), Err(expected), "{name:?}");
    }
    let at_limit = format!("mcp:github/{}", "t".repeat(MAX_MCP_TOOL_NAME_BYTES));
    assert!(SelectedTool::parse(&at_limit).is_ok());
    Ok(())
}

#[test]
fn selection_refuses_duplicates_and_covered_tools() -> TestResult {
    let parsed = TemplateToolSelection::parse([
        "mcp:linear/list_issues",
        "web_search",
        "mcp:github",
        "mcp:linear/create_issue",
    ])?;
    assert_eq!(parsed.entries().len(), 4);
    assert_eq!(
        parsed
            .mcp_servers()
            .map(McpServerName::as_str)
            .collect::<Vec<_>>(),
        ["github", "linear"]
    );
    assert!(TemplateToolSelection::parse(Vec::<String>::new())?.is_empty());

    assert_eq!(
        TemplateToolSelection::parse(["web_search", "fetch_url", "web_search"]),
        Err(ToolSelectionError::Duplicate {
            name: "web_search".to_owned()
        })
    );
    assert_eq!(
        TemplateToolSelection::parse(["mcp:github/a", "mcp:github/a"]),
        Err(ToolSelectionError::Duplicate {
            name: "mcp:github/a".to_owned()
        })
    );
    for names in [
        ["mcp:github/create_issue", "mcp:github"],
        ["mcp:github", "mcp:github/create_issue"],
    ] {
        assert_eq!(
            TemplateToolSelection::parse(names),
            Err(ToolSelectionError::CoveredByServer {
                name: "mcp:github/create_issue".to_owned(),
                server: server("github")?,
            })
        );
    }
    Ok(())
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "test fixtures retain the fallible helper signature used by their callers"
)]
#[test]
fn selection_error_text_pins() -> TestResult {
    let text = |names: &[&str]| {
        TemplateToolSelection::parse(names)
            .err()
            .map(|error| error.to_string())
    };
    assert_eq!(
        text(&["web-search"]).as_deref(),
        Some(
            "unknown tool \"web-search\"; expected one of web_search, web_fetch, x_search, \
                 fetch_url, image_gen, mcp:<id> or mcp:<id>/<tool>"
        )
    );
    assert_eq!(
        text(&["x_search", "x_search"]).as_deref(),
        Some("tool \"x_search\" is listed twice")
    );
    assert_eq!(
        text(&["mcp:github", "mcp:github/create_issue"]).as_deref(),
        Some(
            "tool \"mcp:github/create_issue\" is already included by mcp:github; \
                 list one or the other"
        )
    );
    assert_eq!(
        text(&["mcp:Git"]).as_deref(),
        Some(
            "tool \"mcp:Git\" names an invalid MCP server id; an id matches \
                 [a-z][a-z0-9]{0,15}(_[a-z0-9]+)* within 32 bytes"
        )
    );
    assert_eq!(
        text(&["mcp:git/"]).as_deref(),
        Some(
            "tool \"mcp:git/\" names an invalid MCP tool; the tool part is 1 to 128 bytes \
                 without whitespace"
        )
    );
    Ok(())
}
