//! `plakd doctor`: gathers the product, state, credential and sidecar checks into one report.

use std::env;
use std::io;
use std::path::{Path, PathBuf};

use plakous::subscriptions::NativeProvider;

use crate::presentation::{cli_human_output, title_case_token};
use crate::shell::services::Services;
use crate::{
    CliFailure, CliFailureKind, CliResult, ProcessOutcome, cli_output, home, platform_catalog,
    presentation, product_config, product_doctor, roster_input, sidecars, store, telemetry_sink,
    telemetry_store,
};

pub(crate) fn run_doctor(
    services: &Services,
    json: bool,
    audit_runtime: bool,
    stdout: &mut dyn io::Write,
) -> CliResult<ProcessOutcome> {
    let paths = services.paths()?;
    let _cut = crate::store_cut::activation::doctor_guard(paths)?;
    let doctor_paths = product_doctor::DoctorPaths::under(paths.home().to_path_buf());
    let loaded = product_config::ProductConfig::load(paths);
    let config = product_doctor::inspect_config(&paths.config_file(), |_| {
        loaded.as_ref().map_err(Clone::clone).and_then(|config| {
            crate::admission::admit_config(config).map_err(|error| error.to_string())
        })
    });
    let config = match (&loaded, config) {
        (Err(error), product_doctor::ConfigStatus::Missing) => {
            product_doctor::ConfigStatus::Invalid(error.clone())
        }
        (_, config) => config,
    };
    let selected = loaded.unwrap_or_else(|_| product_config::ProductConfig::default_product());
    let product_database =
        product_doctor::inspect_state_database(&paths.product_database(), store::SCHEMA_VERSION);
    let runtime_database = product_doctor::inspect_runtime_database(&paths.runtime_database());
    let runtime_store = match services.runtime_store_bounds() {
        Ok(bounds) => {
            product_doctor::inspect_runtime_store_with_bounds(&paths.runtime_database(), bounds)
        }
        Err(error) => product_doctor::RuntimeStoreStatus::Unavailable(error.to_string()),
    };
    let selected_composition = platform_catalog::root_composition(&selected);
    let telemetry = telemetry_sink::inspect_product_telemetry(paths);
    let local_composition_required = selected_composition.requires_python_worker()
        || matches!(
            selected_composition,
            product_config::ProductCompositionSelection::JsPtc
                | product_config::ProductCompositionSelection::NativePtc
        )
        || (selected_composition == product_config::ProductCompositionSelection::FollowCatalog
            && selected.default_account() == Some("codex"));
    let composition_host = match selected_composition {
        composition if composition.requires_python_worker() => {
            match sidecars::python_bundle::locate() {
                Ok(path) => product_doctor::CompositionHostStatus::Included {
                    identity: path.display().to_string(),
                },
                Err(error) => product_doctor::CompositionHostStatus::Unavailable(error),
            }
        }
        product_config::ProductCompositionSelection::JsPtc
        | product_config::ProductCompositionSelection::NativePtc => {
            match sidecars::js_host::locate() {
                Ok(path) => product_doctor::CompositionHostStatus::Included {
                    identity: path.display().to_string(),
                },
                Err(error) => product_doctor::CompositionHostStatus::Unavailable(error),
            }
        }
        product_config::ProductCompositionSelection::FollowCatalog
            if selected.default_account() == Some("codex") =>
        {
            match sidecars::js_host::locate() {
                Ok(path) => product_doctor::CompositionHostStatus::Included {
                    identity: path.display().to_string(),
                },
                Err(error) => product_doctor::CompositionHostStatus::Unavailable(error),
            }
        }
        _ => product_doctor::CompositionHostStatus::Included {
            identity: "not required by the selected composition".to_owned(),
        },
    };
    // Under a gateway this process reads no store and no key file: credential
    // rows come from the gateway's admin status, and a custody that does not
    // resolve fails those rows instead of reading local state.
    let custody = services.custody();
    // `config OK` means the effective config and all template files parsed. Say before launch
    // whether the template new sessions bind is actually attachable. Both
    // inputs are local — the persisted catalog and the offline credential
    // posture — so this adds no network I/O to `doctor`.
    let root_template = match selected.root_agent.as_deref() {
        None => product_doctor::RootTemplateStatus::Unset,
        Some(name) => match selected.templates.get(name) {
            None => product_doctor::RootTemplateStatus::Undefined {
                name: name.to_owned(),
            },
            Some(template) => {
                let binding = match template.effort.as_deref() {
                    Some(effort) => format!("{}/{} · {effort}", template.account, template.model),
                    None => format!("{}/{}", template.account, template.model),
                };
                match custody
                    .as_ref()
                    .map_err(Clone::clone)
                    .and_then(|custody| presentation::catalog_values(paths, custody))
                {
                    Err(error) => product_doctor::RootTemplateStatus::Unknown {
                        detail: error.message().to_owned(),
                    },
                    Ok((_, sections)) => {
                        let credential = product_config::catalog_credential_readiness(
                            &template.account,
                            &sections,
                        );
                        match product_config::template_readiness(template, credential, &sections) {
                            product_config::TemplateReadiness::Ready => {
                                product_doctor::RootTemplateStatus::Ready {
                                    name: name.to_owned(),
                                    binding,
                                }
                            }
                            product_config::TemplateReadiness::NotReady(reason) => {
                                product_doctor::RootTemplateStatus::NotReady {
                                    name: name.to_owned(),
                                    binding,
                                    reason: reason.reason(),
                                }
                            }
                        }
                    }
                }
            }
        },
    };
    let spawn_templates = doctor_spawn_templates(paths, custody.as_ref(), &selected);
    let accounts = crate::gateway::AdminLink::for_cli(paths);
    let credential = |provider| {
        let name = crate::commands::support::cli_provider_name(provider);
        accounts
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|link| link.credential_status(name))
    };
    let path = env::var_os("PATH");
    let report = product_doctor::diagnose(product_doctor::DoctorInputs {
        storage_admission: crate::storage_space::admission(paths.home()),
        version: plakous::VERSION.to_owned(),
        jj_cli: product_doctor::jj_cli::probe(
            path.as_deref(),
            &paths.workspace().map_or_default(Path::to_path_buf),
        ),
        paths: doctor_paths,
        config,
        product_database,
        runtime_database,
        runtime_store,
        retention_failure_at_ns: telemetry_store::TelemetryStore::unresolved_retention_failure(
            paths,
        )
        .ok()
        .flatten(),
        telemetry,
        working_directory: paths.workspace().map(Path::to_path_buf),
        terminals: product_doctor::TerminalFacts::capture(),
        composition_requirement: if local_composition_required {
            product_doctor::Requirement::Required
        } else {
            product_doctor::Requirement::Optional
        },
        composition_host,
        python_containment_required: selected_composition.requires_python_worker(),
        runtime_directory: env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        root_template,
        spawn_templates,
        runner_ssh: product_doctor::runner_ssh::probe(
            &selected
                .runners
                .iter()
                .filter_map(|(name, runner)| match runner {
                    product_config::RunnerConfig::Ssh { ssh, .. } => {
                        Some((name.clone(), ssh.clone()))
                    }
                    product_config::RunnerConfig::Edge(_) => None,
                })
                .collect::<Vec<_>>(),
            &crate::commands::runner::STRICT_SSH_OPTIONS,
            path.as_deref(),
        ),
        oauth: product_doctor::OauthCredentialProbes {
            codex: product_doctor::probe_gateway_credential(
                "codex",
                credential(NativeProvider::Codex),
            ),
            xai: product_doctor::probe_gateway_credential("xai", credential(NativeProvider::Xai)),
            claude: product_doctor::probe_gateway_credential(
                "claude",
                credential(NativeProvider::Claude),
            ),
        },
    });

    let mut checks = report.checks;
    if audit_runtime {
        checks.push(product_doctor::inspect_runtime_audit(
            &paths.runtime_database(),
        ));
    }
    let report = product_doctor::DoctorReport::from_checks(checks);
    if json {
        return write_json(services, &report, stdout);
    }
    writeln!(stdout, "plakd doctor\n").map_err(|_| CliFailure::new("stdout failed"))?;
    let mut table = cli_output::Table::new(["CHECK", "RESULT", "DETAIL", "FIX"]);
    for check in &report.checks {
        table
            .push([
                check_label(check.kind),
                check.severity.label().to_ascii_uppercase(),
                format!("{} · {}", check.result, check.detail),
                check.remediation.as_deref().unwrap_or("—").to_owned(),
            ])
            .map_err(CliFailure::new)?;
    }
    cli_human_output()
        .write_table(stdout, &table)
        .map_err(|_| CliFailure::new("stdout failed"))?;
    let legacy_warnings = home::state::report_legacy_state(paths, stdout)
        .map_err(|_| CliFailure::new("stdout failed"))?;
    let revision_copies = store::revisions::backup_count(paths);
    if revision_copies != 0 {
        writeln!(stdout, "Store revision copies: {revision_copies} retained in the current state directory for manual disaster recovery.")
            .map_err(|_| CliFailure::new("stdout failed"))?;
    }
    let review_warnings = crate::provider_review::write_warnings(
        stdout,
        crate::provider_review::notices(services.now_unix_seconds(), None),
    )
    .map_err(|_| CliFailure::new("stdout failed"))?;
    // A gateway that does not answer, or that holds some other store, is a
    // failure: this host's credentials go nowhere else.
    let gateway_failures = match crate::gateway::doctor_line(services) {
        Ok(line) => {
            writeln!(stdout, "{line}").map_err(|_| CliFailure::new("stdout failed"))?;
            0
        }
        Err(error) => {
            writeln!(stdout, "{error}").map_err(|_| CliFailure::new("stdout failed"))?;
            1
        }
    };
    let errors = report.summary.errors + gateway_failures;
    writeln!(
        stdout,
        "\nResult: {} passed · {} warnings · {} failures\nProvider credentials: run `plakd status`",
        report.summary.ok,
        report.summary.warnings + legacy_warnings + review_warnings,
        errors
    )
    .map_err(|_| CliFailure::new("stdout failed"))?;
    doctor_outcome(errors)
}

fn check_label(kind: product_doctor::CheckKind) -> String {
    match kind {
        product_doctor::CheckKind::OauthCodex => "OAuth codex".to_owned(),
        product_doctor::CheckKind::OauthXai => "OAuth grok".to_owned(),
        product_doctor::CheckKind::OauthClaude => "OAuth claude".to_owned(),
        product_doctor::CheckKind::OpenRouterCatalog => "OpenRouter catalog".to_owned(),
        _ => title_case_token(kind.key()),
    }
}

fn doctor_outcome(errors: usize) -> CliResult<ProcessOutcome> {
    if errors > 0 {
        Err(CliFailure::classified(
            CliFailureKind::Agent,
            format!("doctor found {errors} blocking failures"),
        ))
    } else {
        Ok(ProcessOutcome::Success)
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;
    use crate::commands::application::{AccountOps, PlakousApplication};
    use plakous::model::{FixedClock, Timestamp};
    use plakous::subscriptions::{CompatibilityNotice, NativeSubscriptions};
    use std::sync::Arc;

    #[test]
    fn overdue_reviews_warn_without_fencing_ready_host_accounts()
    -> Result<(), Box<dyn std::error::Error>> {
        let (directory, paths) = home::paths::PlakPaths::isolated_test_home();
        let state = directory.path().join("credentials");
        let providers = [
            NativeProvider::Codex,
            NativeProvider::Xai,
            NativeProvider::Claude,
        ];
        let due = providers
            .into_iter()
            .map(|provider| {
                NativeSubscriptions::notice(provider).map(CompatibilityNotice::review_due_at)
            })
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .max()
            .ok_or("missing OAuth reviews")?;
        let after = Timestamp::new(due + 1, 0)?;
        let clock: Arc<dyn plakous::model::Clock> = Arc::new(FixedClock::new(after));
        let mut application =
            PlakousApplication::for_test_accounts_with_clock(state.clone(), clock.clone())?;
        for (provider, account) in providers.into_iter().zip(["codex", "grok", "claude"]) {
            crate::gateway::gateway_seed::seed(&state, provider, None, after.seconds() + 3_600);
            let status = application.offline_status(&account.parse()?)?;
            assert_eq!(
                status.compatibility,
                presentation::CompatibilityState::Current
            );
            assert_eq!(status.credential, presentation::CredentialState::Ready);
        }

        let services = Services::for_home(paths).with_test_clock(clock);
        let report = product_doctor::DoctorReport::from_checks(Vec::new());
        let mut output = Vec::new();
        // The isolated home has no gateway; the overdue reviews must not add
        // to that independent failure.
        let _outcome = write_json(&services, &report, &mut output);
        let value: serde_json::Value = serde_json::from_slice(&output)?;
        assert_eq!(value["summary"]["failures"], 1);
        for route in ["codex", "grok", "claude"] {
            assert!(value["provider_reviews"].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|row| row["route"] == route && row["state"] == "overdue")
            }));
        }
        Ok(())
    }
}

/// `plakd doctor --json`: the same checks and exit status as the table, as
/// one object keyed by stable check names rather than display labels.
fn write_json(
    services: &Services,
    report: &product_doctor::DoctorReport,
    stdout: &mut dyn io::Write,
) -> CliResult<ProcessOutcome> {
    let paths = services.paths()?;
    let mut notes = Vec::new();
    let legacy_warnings = home::state::report_legacy_state(paths, &mut notes)
        .map_err(|_| CliFailure::new("doctor report failed"))?;
    let provider_reviews: Vec<_> =
        crate::provider_review::notices(services.now_unix_seconds(), None).collect();
    let gateway = crate::gateway::doctor_line(services);
    let errors = report.summary.errors + usize::from(gateway.is_err());
    let value = JsonReport {
        version: 1,
        state_key: home::state::state_key(),
        checks: report
            .checks
            .iter()
            .map(|check| JsonCheck {
                check: check.kind.key(),
                group: check.group,
                severity: check.severity.label(),
                result: &check.result,
                detail: &check.detail,
                remediation: check.remediation.as_deref(),
                admission: check.admission.as_ref(),
            })
            .collect(),
        gateway: match &gateway {
            Ok(line) => JsonGateway {
                ok: true,
                detail: line,
            },
            Err(error) => JsonGateway {
                ok: false,
                detail: error,
            },
        },
        revision_copies: store::revisions::backup_count(paths),
        notes: String::from_utf8_lossy(&notes),
        summary: JsonSummary {
            ok: report.summary.ok,
            warnings: report.summary.warnings + legacy_warnings + provider_reviews.len(),
            failures: errors,
        },
        provider_reviews,
    };
    serde_json::to_writer(&mut *stdout, &value).map_err(|_| CliFailure::new("stdout failed"))?;
    writeln!(stdout).map_err(|_| CliFailure::new("stdout failed"))?;
    doctor_outcome(errors)
}

#[derive(serde::Serialize)]
struct JsonReport<'a> {
    version: u8,
    state_key: String,
    checks: Vec<JsonCheck<'a>>,
    gateway: JsonGateway<'a>,
    revision_copies: usize,
    notes: std::borrow::Cow<'a, str>,
    provider_reviews: Vec<crate::provider_review::ReviewNotice>,
    summary: JsonSummary,
}

#[derive(serde::Serialize)]
struct JsonCheck<'a> {
    check: &'static str,
    group: &'static str,
    severity: &'static str,
    result: &'a str,
    detail: &'a str,
    remediation: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    admission: Option<&'a product_doctor::RuntimeStoreAdmission>,
}

#[derive(serde::Serialize)]
struct JsonGateway<'a> {
    ok: bool,
    detail: &'a str,
}

#[derive(serde::Serialize)]
struct JsonSummary {
    ok: usize,
    warnings: usize,
    failures: usize,
}

/// Readiness of every template the root can spawn, from the same local
/// inputs as the root template check.
fn doctor_spawn_templates(
    paths: &home::paths::PlakPaths,
    custody: Result<&crate::gateway::HostCustody, &CliFailure>,
    config: &product_config::ProductConfig,
) -> product_doctor::SpawnTemplatesStatus {
    let names = roster_input::nested_spawns(config.working_set.names(), |name| {
        config
            .templates
            .get(name.as_str())
            .map_or_default(|template| template.spawns.clone())
    });
    let mut spawnable: Vec<&str> = names.iter().map(|(_, name)| name.as_str()).collect();
    spawnable.sort_unstable();
    spawnable.dedup();
    if spawnable.is_empty() {
        return product_doctor::SpawnTemplatesStatus::None;
    }
    let sections = match custody
        .map_err(Clone::clone)
        .and_then(|custody| presentation::catalog_values(paths, custody))
    {
        Ok((_, sections)) => sections,
        Err(error) => {
            return product_doctor::SpawnTemplatesStatus::Unknown {
                detail: error.message().to_owned(),
            };
        }
    };
    let templates: Vec<_> = spawnable
        .iter()
        .filter_map(|name| {
            let template = config.templates.get(*name)?;
            let credential =
                product_config::catalog_credential_readiness(&template.account, &sections);
            let reason =
                product_config::template_readiness(template, credential, &sections).reason()?;
            Some(product_doctor::NotReadyTemplate {
                name: (*name).to_owned(),
                account: template.account.clone(),
                reason,
            })
        })
        .collect();
    if templates.is_empty() {
        product_doctor::SpawnTemplatesStatus::Ready {
            count: spawnable.len(),
        }
    } else {
        product_doctor::SpawnTemplatesStatus::NotReady { templates }
    }
}
