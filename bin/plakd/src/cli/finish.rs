use super::{Command, NATIVE_RUN_MAX_PROMPT_BYTES, RunEffort, RunPrompt, parse_oauth_account};

impl RunPrompt {
    /// Joins the words and reads every image; a refusal names the file.
    fn into_draft(self) -> Result<(String, Vec<plakous_host_protocol::DraftImage>), String> {
        if self.images.len() > plakous_hosted::attachments::MAX_IMAGES {
            return Err(format!(
                "run accepts at most {} --image files",
                plakous_hosted::attachments::MAX_IMAGES
            ));
        }
        let images = self
            .images
            .iter()
            .map(|path| {
                plakous_hosted::attachments::read_image(path).map_err(|error| error.to_string())
            })
            .collect::<Result<Vec<_>, _>>()?;
        let text = self.words.join(" ");
        plakous_hosted::attachments::check_message_budget(&text, &images)
            .map_err(|error| format!("run refused: {error}"))?;
        for image in images
            .iter()
            .filter(|image| image.source_dimensions.is_some())
        {
            eprintln!(
                "plakd: attached {}",
                plakous_hosted::attachments::chip(image)
            );
        }
        Ok((text, images))
    }
}

pub(super) fn finish_continue_session(
    session_id: String,
    prompt: RunPrompt,
    print_session_id: bool,
    limits: plakous_hosted::runtime::RunBounds,
) -> Result<Command, String> {
    if session_id.trim().is_empty() {
        return Err("run --session requires an exact session uuid".to_owned());
    }
    let (prompt, images) = prompt.into_draft()?;
    validate_run_prompt(&prompt, images.is_empty())?;
    Ok(Command::ContinueSession {
        limits,
        session_id,
        prompt: plakous_host_protocol::Draft::new(prompt, images),
        print_session_id,
    })
}

pub(super) fn finish_run(
    account: String,
    accounts: Vec<plakous_host_protocol::wire::AccountChoice>,
    model: String,
    effort: Option<String>,
    composition: Option<String>,
    protocol: Option<String>,
    prompt: RunPrompt,
    print_session_id: bool,
    limits: plakous_hosted::runtime::RunBounds,
) -> Result<Command, String> {
    if model.is_empty() {
        return Err("run requires --model".to_owned());
    }
    if account == "openai-compat" {
        let (prompt, images) = prompt.into_draft()?;
        if !images.is_empty()
            || !accounts.is_empty()
            || effort.is_some()
            || composition.is_some()
            || protocol.is_some()
            || print_session_id
            || limits.leave_jobs_running
        {
            return Err(
                "openai-compat runs accept only a text prompt, a model literal and a timeout"
                    .to_owned(),
            );
        }
        validate_run_prompt(&prompt, true)?;
        return Ok(Command::RunOpenAiCompat {
            model,
            prompt,
            deadline: limits.deadline,
        });
    }
    let account: super::AccountRef = account
        .parse()
        .map_err(|error: plakous_hosted::capabilities::AccountAdmissionError| error.to_string())?;
    let (prompt, images) = prompt.into_draft()?;
    if let Some(provider) = account.vertical().capability().platform_provider() {
        if protocol.is_some() {
            return Err("--protocol is available only with --account openrouter".into());
        }
        let effort = effort
            .as_deref()
            .map(|value| RunEffort::parse(value).ok_or_else(crate::command::run_effort_usage))
            .transpose()?
            .map(RunEffort::as_reasoning_effort);
        let composition = composition
            .as_deref()
            .map(crate::product_config::ProductCompositionSelection::parse)
            .transpose()?
            .unwrap_or(crate::product_config::ProductCompositionSelection::FollowCatalog);
        crate::platform_catalog::validate(provider, &model, effort, composition)?;
        if (prompt.trim().is_empty() && images.is_empty())
            || prompt.len() > NATIVE_RUN_MAX_PROMPT_BYTES
        {
            return Err("run requires a non-empty prompt within the supported size bound".into());
        }
        return Ok(Command::RunPlatform {
            account,
            limits,
            provider,
            model,
            effort: effort.ok_or_else(crate::command::run_effort_usage)?,
            composition,
            prompt: plakous_host_protocol::Draft::new(prompt, images),
            print_session_id,
            accounts,
        });
    }
    if account.vertical() == super::Vertical::OpenRouter {
        let effort = effort
            .map(|value| {
                RunEffort::parse(&value)
                    .map(RunEffort::as_reasoning_effort)
                    .ok_or_else(crate::command::run_effort_usage)
            })
            .transpose()?;
        let composition = composition
            .map(|value| crate::product_config::ProductCompositionSelection::parse(&value))
            .transpose()?
            .unwrap_or(crate::product_config::ProductCompositionSelection::FollowCatalog);
        if composition == crate::product_config::ProductCompositionSelection::NativePtc {
            return Err(plakous_hosted::binding::OPENROUTER_NATIVE_PTC_REFUSAL.to_owned());
        }
        let selection = protocol
            .as_deref()
            .map(crate::product_config::ProductProtocolSelection::parse)
            .transpose()?
            .unwrap_or_default();
        let wire = crate::product_config::ProductWireBinding::resolve(selection);
        validate_run_prompt(&prompt, images.is_empty())?;
        return Ok(Command::RunOpenRouter {
            account,
            limits,
            model,
            effort,
            composition,
            wire,
            prompt: plakous_host_protocol::Draft::new(prompt, images),
            print_session_id,
            accounts,
        });
    }
    if protocol.is_some() {
        return Err("--protocol is available only with --account openrouter".to_owned());
    }
    let provider = parse_oauth_account(account.as_str())?;
    // No silent default: the catalog decides whether an effort is required, and
    // `plakd run` says so by name when it is (see `PlakousApplication::run`).
    let effort = effort
        .map(|value| RunEffort::parse(&value).ok_or_else(crate::command::run_effort_usage))
        .transpose()?;
    let composition = composition
        .map(|value| crate::product_config::ProductCompositionSelection::parse(&value))
        .transpose()?;
    validate_run_prompt(&prompt, images.is_empty())?;
    Ok(Command::Run {
        limits,
        provider,
        model,
        effort: effort.map(RunEffort::as_reasoning_effort),
        composition,
        prompt: plakous_host_protocol::Draft::new(prompt, images),
        print_session_id,
        accounts,
    })
}

fn validate_run_prompt(prompt: &str, no_images: bool) -> Result<(), String> {
    if prompt.trim().is_empty() && no_images {
        return Err("run requires a non-empty prompt after `--`".to_owned());
    }
    if prompt.len() > NATIVE_RUN_MAX_PROMPT_BYTES {
        return Err("run prompt exceeds the maximum supported size".to_owned());
    }
    Ok(())
}

pub(super) fn finish_agent(
    account: Option<String>,
    accounts: Vec<plakous_host_protocol::wire::AccountChoice>,
    model: Option<String>,
    effort: Option<String>,
    composition: Option<String>,
    protocol: Option<String>,
    session: Option<String>,
) -> Result<Command, String> {
    if let Some(session_id) = session {
        if account.is_some()
            || !accounts.is_empty()
            || model.is_some()
            || effort.is_some()
            || composition.is_some()
            || protocol.is_some()
        {
            return Err(
                "agent --session uses the recorded binding and composition; omit --account/--model/--effort/--composition/--protocol"
                    .to_owned(),
            );
        }
        if session_id.trim().is_empty() {
            return Err("agent --session requires an exact session uuid".to_owned());
        }
        return Ok(Command::Agent {
            account: None,
            session_id: Some(session_id),
            provider: None,
            platform: None,
            wire: None,
            model: None,
            effort: None,
            effort_explicit: false,
            composition: None,
            wire_v2: false,
            accounts: Vec::new(),
        });
    }
    let account: Option<super::AccountRef> = account
        .map(|value| {
            value.parse().map_err(
                |error: plakous_hosted::capabilities::AccountAdmissionError| error.to_string(),
            )
        })
        .transpose()?;
    if let Some(account) = account.as_ref() {
        if let Some(platform) = account.vertical().capability().platform_provider() {
            if protocol.is_some() {
                return Err("--protocol is available only with --account openrouter".into());
            }
            return finish_platform_agent(account, platform, model, effort, composition, accounts);
        }
        if account.vertical() == super::Vertical::OpenRouter {
            return finish_openrouter_agent(
                account.clone(),
                model,
                effort,
                composition,
                protocol,
                accounts,
            );
        }
        if protocol.is_some() {
            return Err("--protocol is available only with --account openrouter".to_owned());
        }
    } else if protocol.is_some() {
        return Err("--protocol is available only with --account openrouter".to_owned());
    }
    let provider = account
        .as_ref()
        .and_then(|account| account.vertical().capability().native_provider());
    let effort_explicit = effort.is_some();
    let effort = match effort {
        None => None,
        Some(value) => Some(
            RunEffort::parse(&value)
                .ok_or_else(crate::command::run_effort_usage)?
                .as_reasoning_effort(),
        ),
    };
    let composition = composition
        .map(|value| crate::product_config::ProductCompositionSelection::parse(&value))
        .transpose()?;
    Ok(Command::Agent {
        account,
        session_id: None,
        provider,
        platform: None,
        wire: None,
        model,
        effort,
        effort_explicit,
        composition,
        wire_v2: false,
        accounts,
    })
}

fn finish_openrouter_agent(
    account: super::AccountRef,
    model: Option<String>,
    effort: Option<String>,
    composition: Option<String>,
    protocol: Option<String>,
    accounts: Vec<plakous_host_protocol::wire::AccountChoice>,
) -> Result<Command, String> {
    let effort = effort
        .map(|value| {
            RunEffort::parse(&value)
                .map(RunEffort::as_reasoning_effort)
                .ok_or_else(crate::command::run_effort_usage)
        })
        .transpose()?;
    let effort_explicit = effort.is_some();
    let composition = composition
        .map(|value| crate::product_config::ProductCompositionSelection::parse(&value))
        .transpose()?
        .unwrap_or(crate::product_config::ProductCompositionSelection::FollowCatalog);
    if composition == crate::product_config::ProductCompositionSelection::NativePtc {
        return Err(plakous_hosted::binding::OPENROUTER_NATIVE_PTC_REFUSAL.to_owned());
    }
    let selection = protocol
        .as_deref()
        .map(crate::product_config::ProductProtocolSelection::parse)
        .transpose()?
        .unwrap_or_default();
    let wire = crate::product_config::ProductWireBinding::resolve(selection);
    Ok(Command::Agent {
        account: Some(account),
        session_id: None,
        provider: None,
        platform: None,
        wire: Some(wire),
        model,
        effort,
        effort_explicit,
        composition: Some(composition),
        wire_v2: false,
        accounts,
    })
}

fn finish_platform_agent(
    account: &super::AccountRef,
    platform: plakous_hosted::binding::PlatformProvider,
    model: Option<String>,
    effort: Option<String>,
    composition: Option<String>,
    accounts: Vec<plakous_host_protocol::wire::AccountChoice>,
) -> Result<Command, String> {
    let effort = effort
        .as_deref()
        .map(|value| {
            RunEffort::parse(value)
                .map(RunEffort::as_reasoning_effort)
                .ok_or_else(crate::command::run_effort_usage)
        })
        .transpose()?;
    let composition = composition
        .as_deref()
        .map(crate::product_config::ProductCompositionSelection::parse)
        .transpose()?;
    if plakous_hosted::capabilities::require(account.as_str()).is_ok() {
        if model
            .as_deref()
            .is_some_and(|model| !crate::platform_catalog::enrolled(platform, model))
        {
            return Err("API model is not enrolled for the selected account".into());
        }
        if let (Some(model), Some(composition)) = (model.as_deref(), composition) {
            plakous_hosted::platform::api_composition(platform, model, composition)
                .map_err(str::to_owned)?;
        }
        if let (Some(model), Some(effort)) = (model.as_deref(), effort) {
            plakous_hosted::platform::bundled_catalog(platform, "offline")
                .admit(model, Some(effort))
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(Command::Agent {
        account: Some(account.clone()),
        session_id: None,
        provider: None,
        platform: Some(platform),
        wire: None,
        model,
        effort,
        effort_explicit: effort.is_some(),
        composition,
        wire_v2: false,
        accounts,
    })
}
