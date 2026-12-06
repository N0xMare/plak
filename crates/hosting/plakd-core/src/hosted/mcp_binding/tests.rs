use std::fmt::Write as _;
use std::path::PathBuf;

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const SECRET_VALUE: &str = "s3cret-value-not-for-logs";

struct Secrets(BTreeMap<&'static str, &'static str>);

impl NamedSecrets for Secrets {
    fn read(&self, name: &str) -> Result<Option<NamedSecretValue>, String> {
        Ok(self
            .0
            .get(name)
            .map(|value| NamedSecretValue::new((*value).to_owned())))
    }
}

fn secrets(entries: &[(&'static str, &'static str)]) -> Arc<dyn NamedSecrets> {
    Arc::new(Secrets(entries.iter().copied().collect()))
}

/// The repository-only fixture server, selected from Cargo's artifact records.
fn fixture() -> TestResult<PathBuf> {
    let server =
        PathBuf::from(std::env::var_os("PLAK_MCP_SERVER").ok_or("PLAK_MCP_SERVER fixture")?);
    if !server.is_file() {
        return Err(format!("{} is missing", server.display()).into());
    }
    Ok(server)
}

/// One stdio table as the product's canonical rendering spells it.
fn stdio(command: &str, secret_env: &str, tools: Option<&str>) -> String {
    let mut out = format!(
        "[mcp_servers.fake]\ntransport = \"stdio\"\ncommand = {command:?}\nargs = []\n\
         env = {{ MODE = \"test\" }}\nsecret_env = {{ {secret_env} }}\n"
    );
    if let Some(tools) = tools {
        let _ = writeln!(out, "tools = [{tools}]");
    }
    out.push_str("startup_seconds = 20\ncall_seconds = 120\n");
    out
}

fn http(url: &str) -> String {
    format!(
        "[mcp_servers.fake]\ntransport = \"http\"\nurl = {url:?}\nbearer_secret = \"tok\"\n\
         headers = {{ X-Lebop-Workspace = \"ws\" }}\nsecret_headers = {{}}\n\
         startup_seconds = 20\ncall_seconds = 120\n"
    )
}

fn sections(table: String) -> BTreeMap<String, String> {
    BTreeMap::from([("mcp_servers.fake".to_owned(), table)])
}

fn fake() -> TestResult<McpServerName> {
    Ok(McpServerName::new("fake")?)
}

#[test]
fn frozen_tables_parse_and_removed_or_misplaced_keys_are_invalid() -> TestResult {
    let table = stdio("fake-server", "TOKEN = \"tok\"", Some("\"echo\""));
    let definition = ServerDefinition::parse(&fake()?, &table, None)?;
    assert_eq!(definition.table.tools.as_deref(), Some(&["echo".to_owned()][..]));
    assert!(ServerDefinition::parse(&fake()?, &http("https://mcp.example/mcp"), None).is_ok());
    let invalid = Some("mcp server fake has an invalid frozen definition");
    for broken in [
        table.replace("[mcp_servers.fake]", "[mcp_servers.other]"),
        format!("{table}resources = true\n"),
        format!("{}auth = \"oauth\"\n", http("https://mcp.example/mcp")),
        format!("{}placement = \"runner\"\n", http("https://mcp.example/mcp")),
        table.replace("transport = \"stdio\"", "transport = \"carrier-pigeon\""),
        "not toml [".to_owned(),
    ] {
        assert_eq!(
            ServerDefinition::parse(&fake()?, &broken, None)
                .err()
                .as_ref()
                .map(CliFailure::message),
            invalid,
            "{broken}"
        );
    }
    Ok(())
}

#[test]
fn a_missing_secret_refuses_before_any_start_with_typed_advice() -> TestResult {
    let workspace = tempfile::tempdir()?;
    for table in [
        stdio("/nonexistent/fake-server", "TOKEN = \"tok\"", None),
        http("https://mcp.example/mcp"),
    ] {
        let refused = probe_mcp_server("fake", &table, workspace.path(), secrets(&[]))
            .err()
            .ok_or("probed")?;
        assert_eq!(
            refused.message(),
            "mcp server fake: secret \"tok\" is not set; supply the named secret"
        );
        assert!(matches!(
            refused.advice(),
            Some(plakous_host_protocol::refusal::RefusalAdvice::SecretMissing { server, name })
                if server == "fake" && name == "tok"
        ));
    }
    let plain = probe_mcp_server(
        "fake",
        &http("http://example.com/mcp"),
        workspace.path(),
        secrets(&[("tok", SECRET_VALUE)]),
    )
    .err()
    .ok_or("a plain-http non-loopback url probed")?;
    assert!(plain.message().starts_with("mcp server fake: mcp server url must be https://"));
    assert!(!plain.message().contains(SECRET_VALUE));
    Ok(())
}

#[test]
fn an_unconfigured_server_refuses_with_its_remedy() -> TestResult {
    let workspace = tempfile::tempdir()?;
    let refused = bind_mcp_tools(
        &TemplateToolSelection::parse(["mcp:github"])?,
        &BTreeMap::new(),
        workspace.path(),
        secrets(&[]),
        None,
        McpNodeServices::default(),
    )
    .err();
    assert_eq!(
        refused.as_ref().map(CliFailure::message),
        Some(
            "mcp server github is not configured; remedy: add [mcp_servers.github] to \
             config.toml or remove mcp:github from the template's tools"
        )
    );
    Ok(())
}

/// A bind against the real fixture freezes the selection; a second bind
/// reuses the live client and rebuilds the same registrations from the
/// frozen records; a verification rebuilds them with no server at all.
#[test]
fn binds_share_a_live_client_and_a_verification_rebuilds_without_a_server() -> TestResult {
    let workspace = tempfile::tempdir()?;
    let server = fixture()?;
    let table = stdio(server.to_str().ok_or("fixture path")?, "", None);
    let selection = TemplateToolSelection::parse(["mcp:fake/echo", "mcp:fake/fail"])?;
    let bind = |frozen: Option<&[McpToolRecord]>| {
        bind_mcp_tools(
            &selection,
            &sections(table.clone()),
            workspace.path(),
            secrets(&[]),
            frozen,
            McpNodeServices::default(),
        )
    };
    let first = bind(None)?;
    let names = first
        .names
        .iter()
        .map(|(_, name)| name.as_str().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(names, ["mcp__fake__echo", "mcp__fake__fail"]);
    let identities = |bound: &BoundMcpTools| {
        bound
            .registrations
            .iter()
            .map(|registration| format!("{registration:?}"))
            .collect::<Vec<_>>()
    };
    let reopened = bind(Some(&first.records))?;
    assert_eq!(identities(&reopened), identities(&first));
    // One live client serves both binds: each holds one per registration.
    let key = (
        "fake".to_owned(),
        table.clone(),
        None,
        workspace.path().to_path_buf(),
    );
    let live = clients().get(&key).and_then(Weak::upgrade).ok_or("no live client")?;
    assert_eq!(Arc::strong_count(&live), 5);

    let missing = sections(table.replace(
        server.to_str().ok_or("fixture path")?,
        "/nonexistent/fake-server",
    ));
    let recorded = recorded_mcp_tools(
        &selection,
        &missing,
        Some(&first.records),
        McpNodeServices::default(),
    )?;
    assert_eq!(recorded.records, first.records);
    assert_eq!(recorded.registrations.len(), 2);
    assert!(
        recorded_mcp_tools(&selection, &missing, None, McpNodeServices::default()).is_err(),
        "a never-frozen selection is refused rather than listed"
    );
    Ok(())
}
