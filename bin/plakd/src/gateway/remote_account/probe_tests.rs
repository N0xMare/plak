use super::{probe_outcome, render_probe};
use crate::CliResult;
use crate::hosted::error::CliFailureKind;
use plakous::gateway::CredentialProbeFailure as F;
use plakous::gateway::custody::CustodyStatus as S;

#[test]
fn probe_rows_render_remedies_and_expected_exit_codes() -> CliResult<()> {
    for (account, selected, check, code, status, reason) in [
        ("openai", true, Ok(()), 0, "ok", ""),
        (
            "openai",
            false,
            Err(F::NotConfigured),
            0,
            "not configured",
            "credential-missing; run `plakd key set openai`",
        ),
        (
            "openai",
            true,
            Err(F::NotConfigured),
            3,
            "not configured",
            "credential-missing; run `plakd key set openai`",
        ),
        (
            "openai-compat",
            false,
            Err(F::Unsupported),
            0,
            "not verifiable",
            "no-pinned-probe",
        ),
        (
            "codex/work",
            true,
            Err(F::NotReady(S::RefreshRequired)),
            3,
            "expired",
            "`plakd refresh codex/work`",
        ),
        (
            "grok/work",
            true,
            Err(F::NotReady(S::Revoked)),
            3,
            "unauthorized",
            "`plakd login grok/work`",
        ),
        (
            "claude/work",
            true,
            Err(F::NotReady(S::LoginRequired)),
            3,
            "unauthorized",
            "`plakd login claude/work`",
        ),
        (
            "claude",
            false,
            Err(F::NotReady(S::Quarantined)),
            3,
            "unauthorized",
            "uncertain refresh",
        ),
        (
            "codex",
            false,
            Err(F::NotReady(S::WrittenByNewerBuild)),
            3,
            "unauthorized",
            "use that build",
        ),
        (
            "claude",
            true,
            Err(F::ScopeNotVerifiable),
            1,
            "not verifiable",
            "usage-scope-forbidden",
        ),
        (
            "grok",
            true,
            Err(F::FenceMoved),
            1,
            "unreachable",
            "credential-changed",
        ),
        (
            "openai",
            false,
            Err(F::ScopeDenied),
            1,
            "unreachable",
            "gateway-scope-denied",
        ),
        (
            "openrouter",
            false,
            Err(F::ProvisioningKey { environment: true }),
            3,
            "unauthorized",
            "unset it at the gateway and run `plakd key set openrouter`",
        ),
        (
            "openai",
            true,
            Err(F::Unauthorized { environment: true }),
            3,
            "unauthorized",
            "OPENAI_API_KEY overrides the stored key",
        ),
        (
            "openrouter",
            true,
            Err(F::LimitExhausted),
            3,
            "unauthorized",
            "key-limit-exhausted",
        ),
        (
            "xai-api",
            true,
            Err(F::Transport),
            1,
            "unreachable",
            "transport",
        ),
    ] {
        let mut rendered = Vec::new();
        let kind = render_probe(&mut rendered, account, selected, check)?;
        let output = String::from_utf8(rendered).unwrap();
        assert!(
            output.starts_with(&format!("{account}\t{status}")),
            "{output}"
        );
        assert!(output.contains(reason), "{output}");
        assert_eq!(kind.map_or(0, CliFailureKind::exit_code), code, "{output}");
        assert_eq!(probe_outcome(kind).is_ok(), code == 0, "{output}");
    }
    Ok(())
}
