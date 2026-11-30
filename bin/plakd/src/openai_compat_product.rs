//! Home-scoped configuration and the standalone compatible Chat run.

use std::io;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Instant;

use plakous::agent::{
    AgentBuilder, AgentConfig, AgentRequestPolicy, GenerationLimits, HarnessProfileId,
    HarnessProfileSpecBuilder, InstructionCompositionStrategy, ReasoningPolicy,
    ToolExposureStrategy, TurnResultOutcome, compile_explicit_runtime_profile,
};
use plakous::application::{ApplicationExecutor, TurnDriveOutcome, run_once_until_signal};
use plakous::model::{
    ConfiguredTool, ContentBlock, LocalDurabilityDisposition, ToolCallerDisposition,
    ToolExecutionDisposition,
};
use plakous::openai_compat::{ApiKey, ChatClient, ChatProfile, Endpoint};
use plakous::sessions::{
    AgentSessions, CreateSessionOutcome, CreateSessionRequest, SessionBackend, SessionOperationId,
    SessionRuntimeBinding,
};
use plakous::tools::{
    CodingPresentation, CodingPresentationExt, ExecutionBackendDescriptor, LocalJobHost,
    ToolRegistryBuilder, WorkspacePolicy,
};

use crate::home::{paths::PlakPaths, secrets::read_named_secret};
use crate::{CliFailure, CliFailureKind, CliResult, ProcessOutcome, product_config::ProductConfig};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Settings {
    pub(crate) base_url: Option<String>,
    pub(crate) api_key_secret: Option<String>,
    pub(crate) context_window: Option<i64>,
    pub(crate) max_output_tokens: Option<NonZeroU32>,
    pub(crate) reasoning_field: Option<bool>,
    pub(crate) strict_tool_schemas: Option<bool>,
}

impl Settings {
    fn output_bound(&self) -> NonZeroU32 {
        self.max_output_tokens
            .unwrap_or(NonZeroU32::new(4096).unwrap_or(NonZeroU32::MIN))
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self
            .context_window
            .is_some_and(|window| window <= i64::from(self.output_bound().get()))
        {
            return Err("openai_compat.context_window must exceed max_output_tokens".to_owned());
        }
        Ok(())
    }
}

pub(crate) fn run(
    paths: &PlakPaths,
    config: &ProductConfig,
    model: &str,
    prompt: String,
    deadline: Option<Instant>,
    stdout: &mut dyn io::Write,
) -> CliResult<ProcessOutcome> {
    let usage = |message| CliFailure::classified(CliFailureKind::Usage, message);
    let settings = &config.openai_compat;
    let endpoint = Endpoint::parse(
        settings
            .base_url
            .as_deref()
            .ok_or_else(|| usage("set openai_compat.base_url in the home config"))?,
    )
    .map_err(failure)?;
    let window = settings
        .context_window
        .and_then(|window| u64::try_from(window).ok())
        .ok_or_else(|| usage("set openai_compat.context_window for the selected model"))?;
    let key = settings
        .api_key_secret
        .as_deref()
        .map(|name| {
            let secret = read_named_secret(paths, name)
                .map_err(|_| {
                    CliFailure::classified(
                        CliFailureKind::Auth,
                        "could not read the configured API key secret",
                    )
                })?
                .ok_or_else(|| {
                    CliFailure::classified(
                        CliFailureKind::Auth,
                        "configured API key secret is absent",
                    )
                })?;
            ApiKey::new(secret.expose_secret()).map_err(|_| {
                CliFailure::classified(CliFailureKind::Auth, "configured API key secret is invalid")
            })
        })
        .transpose()?;
    let client = ChatClient::connect(endpoint, key).map_err(failure)?;

    let mut registry = ToolRegistryBuilder::default();
    plakous::tools::register_packs(
        &plakous::tools::standard_coding_packs_in_memory().map_err(failure)?,
        &mut registry,
    )
    .map_err(failure)?;
    let registry = registry.freeze();
    let presentation = CodingPresentation::Pi;
    let tools = registry
        .definitions()
        .iter()
        .filter(|definition| {
            presentation
                .configured_canonical_names()
                .contains(&definition.name().as_str())
        })
        .cloned()
        .map(|definition| {
            ConfiguredTool::new(
                definition,
                ToolExecutionDisposition::Local,
                ToolCallerDisposition::DirectOnly,
            )
        })
        .collect();
    let configured = client
        .configure(
            model,
            window,
            settings.output_bound(),
            ChatProfile {
                reasoning_field: settings.reasoning_field.unwrap_or(false),
                strict_tool_schemas: settings.strict_tool_schemas.unwrap_or(false),
            },
            tools,
            LocalDurabilityDisposition::DurableRequired,
        )
        .map_err(failure)?;
    let target =
        plakous::construction::provider_model_projection_identity(configured.configuration())
            .map_err(failure)?;
    let job_config = config.job_config().map_err(failure)?;
    let surface = presentation
        .compile_surface(job_config, registry.clone(), target, &[])
        .map_err(failure)?;
    let root = paths.workspace().map_err(failure)?;
    let workspace = Arc::new(WorkspacePolicy::host(root, ".").map_err(failure)?);
    let profile = HarnessProfileSpecBuilder::new()
        .id(HarnessProfileId::new("plak.openai-compat.pi.v1").map_err(failure)?)
        .base_instructions(plakous::prompts::bases::pi_base_instructions(
            surface.exposed_names(),
        ))
        .instruction_strategy(InstructionCompositionStrategy::BaseOnly)
        .tool_exposure_strategy(ToolExposureStrategy::None)
        .build()
        .map_err(failure)?;
    let plan = compile_explicit_runtime_profile(
        &profile,
        configured.model().as_ref(),
        configured.configuration(),
        &registry,
        &workspace,
        &ExecutionBackendDescriptor::local_runner(),
        Vec::new(),
    )
    .map_err(failure)?;
    let generation =
        GenerationLimits::new(Some(settings.output_bound()), Vec::new()).map_err(failure)?;
    let builder = AgentBuilder::new(configured, registry, workspace)
        .config(
            AgentConfig::default()
                .with_max_model_rounds(usize::from(config.max_model_rounds))
                .with_scheduled_compaction_enabled(config.compaction_enabled),
        )
        .request_policy(AgentRequestPolicy::new(
            generation,
            ReasoningPolicy::Disabled,
        ))
        .tool_projection(surface.into_projection())
        .harness_plan(plan)
        .job_config(job_config)
        .job_host(Arc::new(LocalJobHost::new()));

    let temporary = tempfile::tempdir().map_err(failure)?;
    let database = temporary
        .path()
        .canonicalize()
        .map_err(failure)?
        .join("session.sqlite");
    let executor = ApplicationExecutor::new().map_err(failure)?;
    let outcome = executor
        .block_on(async {
            let sessions = AgentSessions::new(SessionBackend::sqlite(database).map_err(failure)?)
                .map_err(failure)?;
            let operation = SessionOperationId::new("openai-compat-one-shot").map_err(failure)?;
            let CreateSessionOutcome::Created { session, .. } = sessions
                .create(CreateSessionRequest::new(
                    operation,
                    SessionRuntimeBinding::new(builder),
                ))
                .await
                .map_err(failure)?
            else {
                return Err(CliFailure::new("could not create compatible Chat session"));
            };
            run_once_until_signal(
                session.agent().clone(),
                prompt,
                async {
                    if let Some(deadline) = deadline {
                        if Instant::now() >= deadline {
                            return Ok(());
                        }
                        tokio::select! {
                            signal = tokio::signal::ctrl_c() => signal,
                            () = tokio::time::sleep_until(deadline.into()) => Ok(()),
                        }
                    } else {
                        tokio::signal::ctrl_c().await
                    }
                },
                |_| Ok(()),
            )
            .await
            .map_err(failure)
        })
        .map_err(failure)??;
    match outcome {
        TurnDriveOutcome::Completed(result) => match result.outcome() {
            TurnResultOutcome::Completed(response) => {
                let answer = response
                    .output()
                    .iter()
                    .flat_map(plakous::model::ConversationItem::blocks)
                    .filter_map(|block| match block {
                        ContentBlock::Text(text) => Some(text.text()),
                        _ => None,
                    })
                    .collect::<String>();
                writeln!(
                    stdout,
                    "{}",
                    crate::cli_output::safe_terminal_block(&answer)
                )
                .map_err(failure)?;
                Ok(ProcessOutcome::Success)
            }
            TurnResultOutcome::Cancelled(_) => Ok(ProcessOutcome::Interrupted),
            TurnResultOutcome::Failed(error) | TurnResultOutcome::RecoveryRequired(error) => {
                Err(failure(error))
            }
        },
        TurnDriveOutcome::Interrupted
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) =>
        {
            Ok(ProcessOutcome::Bounded)
        }
        TurnDriveOutcome::Interrupted => Ok(ProcessOutcome::Interrupted),
    }
}

fn failure(error: impl std::fmt::Display) -> CliFailure {
    CliFailure::classified(CliFailureKind::Agent, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_admits_exported_settings_and_rejects_invalid_overrides() -> Result<(), String> {
        let text = r#"
[openai_compat]
base_url = "http://127.0.0.1:8080/v1"
api_key_secret = "local-inference"
context_window = 16384
max_output_tokens = 512
reasoning_field = true
strict_tool_schemas = false
"#;
        let parsed = ProductConfig::parse(text)?;
        parsed.validate()?;
        assert_eq!(parsed, ProductConfig::parse(&parsed.render())?);
        assert_eq!(parsed.openai_compat.context_window, Some(16_384));
        assert_eq!(parsed.openai_compat.reasoning_field, Some(true));
        assert_eq!(parsed.openai_compat.strict_tool_schemas, Some(false));
        for row in [
            "base_url = \"http://192.168.0.2/v1\"",
            "context_window = 0",
            "max_output_tokens = 4294967296",
            "reasoning_field = \"true\"",
            "api_key = \"unexpected\"",
        ] {
            assert!(
                ProductConfig::parse(&format!("[openai_compat]\n{row}")).is_err(),
                "{row}"
            );
        }
        let invalid = ProductConfig::parse(&text.replace("16384", "512"))?;
        assert!(invalid.validate().is_err());
        Ok(())
    }

    #[test]
    fn standalone_pi_projection_admits_before_the_first_dispatch() -> CliResult<()> {
        let (temporary, paths) = PlakPaths::isolated_test_home();
        let workspace = temporary.path().canonicalize().map_err(failure)?;
        let paths = paths.for_workspace(&workspace);
        let config = ProductConfig::parse(
            "[openai_compat]\nbase_url = \"http://127.0.0.1:1/v1\"\ncontext_window = 32768\n",
        )
        .map_err(failure)?;
        let mut output = Vec::new();
        let outcome = run(
            &paths,
            &config,
            "local-model",
            "Read the example.".to_owned(),
            Some(Instant::now()),
            &mut output,
        )?;
        assert_eq!(outcome, ProcessOutcome::Bounded);
        assert_eq!(output, [] as [u8; 0]);
        Ok(())
    }
}
