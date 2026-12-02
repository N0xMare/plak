use plakd_wire_types::v14;
use plakous_host_protocol::{views, wire};

pub(super) fn phase(p: wire::RunnerPhase) -> Option<v14::RunnerPhase> {
    use v14::{ReconcileSubphase as S, RunnerPhase as R};
    use wire::RunnerPhase as P;
    Some(match p {
        P::Ssh => R::Ssh,
        P::Daemon => R::Daemon,
        P::Bind => R::Bind,
        P::Options => R::Options,
        P::Discovery => R::Discovery,
        P::Reconcile => return None,
        P::ReconcileStore => R::Reconcile {
            subphase: Some(S::Store),
        },
        P::ReconcileObsoleteLines => R::Reconcile {
            subphase: Some(S::ObsoleteLines),
        },
        P::ReconcileTerminals => R::Reconcile {
            subphase: Some(S::Terminals),
        },
        P::ReconcileJobs => R::Reconcile {
            subphase: Some(S::Jobs),
        },
        P::ReconcileStops => R::Reconcile {
            subphase: Some(S::Stops),
        },
        P::ReconcileForeground => R::Reconcile {
            subphase: Some(S::Foreground),
        },
        P::LinkLost => R::LinkLost,
    })
}

fn placement(reason: wire::PlacementReason) -> Option<v14::PlacementReason> {
    if let wire::PlacementReason::RunnerUnreachable {
        phase: failed,
        timed_out,
    } = reason
    {
        return Some(v14::PlacementReason::Draft(
            v14::PlacementReasonV14::RunnerUnreachable {
                phase: phase(failed).unwrap_or(v14::RunnerPhase::Reconcile { subphase: None }),
                timed_out,
            },
        ));
    }
    reason.try_into().ok()
}

pub(super) fn refusal(reason: wire::RequestRefusal) -> v14::RequestRefusal {
    match reason.try_into() {
        Ok(shared) => shared,
        Err(wire::RequestRefusal::PlacementRefused { runner, reason }) => {
            match placement(*reason) {
                Some(reason) => {
                    v14::RequestRefusal::Draft(v14::RequestRefusalV14::PlacementRefused {
                        runner,
                        reason: Box::new(reason),
                    })
                }
                None => v14::RequestRefusal::session_unavailable(format!(
                    "runner {}: reconciliation unavailable",
                    runner.name
                )),
            }
        }
        Err(_) => v14::RequestRefusal::session_unavailable("session unavailable".into()),
    }
}

pub(super) fn runner(row: wire::RunnerOptions) -> v14::RunnerOptions {
    v14::RunnerOptions {
        runner: row.runner,
        aliases: row.aliases,
        status: match row.status {
            wire::RunnerStatus::Ready => v14::RunnerStatus::Ready,
            wire::RunnerStatus::Unknown => v14::RunnerStatus::Unknown,
            wire::RunnerStatus::Blocked { reason } => placement(reason)
                .map_or(v14::RunnerStatus::Unknown, |reason| {
                    v14::RunnerStatus::Blocked { reason }
                }),
        },
        checked_at: row.checked_at,
        blocked_since: row.blocked_since,
        roots: row.roots,
        default_workspace: row.default_workspace,
        recent_workspaces: row.recent_workspaces,
        discovered_workspaces: row.discovered_workspaces,
        discovery_truncated: row.discovery_truncated,
    }
}

pub(super) fn options(value: wire::SessionOptions) -> v14::SessionOptions {
    v14::SessionOptions {
        runners: value.runners.into_iter().map(runner).collect(),
        models: value.models,
        profiles: profiles(value.profiles),
        templates: value.templates.into_iter().map(template).collect(),
        workspace: value.workspace.and_then(|value| match value {
            wire::WorkspaceOptions::Valid {
                canonical_path,
                profiles: choices,
                templates,
                models,
            } => Some(v14::WorkspaceOptions::Valid {
                canonical_path,
                profiles: profiles(choices),
                templates: templates.into_iter().map(template).collect(),
                models,
            }),
            wire::WorkspaceOptions::Refused { refusal } => Some(v14::WorkspaceOptions::Refused {
                refusal: placement(refusal)?,
            }),
        }),
        accounts: value.accounts,
    }
}

#[cfg(test)]
#[test]
fn a_broad_reconcile_workspace_refusal_retains_the_timeout_fact() {
    let result = options(wire::SessionOptions {
        runners: Vec::new(),
        models: views::ReadyCatalog::default(),
        profiles: views::ProfilesView::default(),
        templates: Vec::new(),
        workspace: Some(wire::WorkspaceOptions::Refused {
            refusal: wire::PlacementReason::RunnerUnreachable {
                phase: wire::RunnerPhase::Reconcile,
                timed_out: true,
            },
        }),
        accounts: Vec::new(),
    });
    assert!(matches!(
        result.workspace,
        Some(v14::WorkspaceOptions::Refused {
            refusal: v14::PlacementReason::Draft(v14::PlacementReasonV14::RunnerUnreachable {
                phase: v14::RunnerPhase::Reconcile { subphase: None },
                timed_out: true,
            }),
        })
    ));
}

pub(super) fn tier(tier: Option<&str>) -> Option<v14::ServiceTier> {
    match tier {
        Some("fast" | "priority") => Some(v14::ServiceTier::Fast),
        Some("ultrafast") => Some(v14::ServiceTier::Ultrafast),
        _ => None,
    }
}

pub(super) fn template(mut row: views::TemplateRow) -> v14::TemplateRow {
    let readiness = row
        .unready_reason
        .take()
        .map_or(v14::TemplateReadiness::Ready, |reason| {
            v14::TemplateReadiness::NotReady { reason }
        });
    template_with_readiness(row, readiness)
}

pub(super) fn definition_template(row: views::TemplateRow) -> v14::TemplateRow {
    template_with_readiness(row, v14::TemplateReadiness::NotEvaluated)
}

fn template_with_readiness(
    row: views::TemplateRow,
    readiness: v14::TemplateReadiness,
) -> v14::TemplateRow {
    v14::TemplateRow {
        name: row.name,
        account: row.account,
        model: row.model,
        effort: row.effort,
        composition: row.composition,
        service_tier: tier(Some(&row.tier)),
        readiness,
    }
}

pub(super) fn profiles(view: views::ProfilesView) -> v14::ProfilesView {
    v14::ProfilesView {
        rows: view.rows.into_iter().map(profile).collect(),
        current: view.current,
        diagnostics: view.diagnostics,
    }
}

pub(super) fn profile(row: views::ProfileRow) -> v14::ProfileRow {
    fn role(row: views::ProfileRole) -> v14::ProfileRole {
        v14::ProfileRole {
            label: row.label,
            template: row.template,
            account: row.account,
            model: row.model,
            effort: row.effort,
            service_tier: tier(row.service_tier.as_deref()),
            depth: row.depth,
        }
    }
    use v14::ProfileDifference as D;
    use views::ProfileDifference as S;
    v14::ProfileRow {
        id: row.id,
        differences: row
            .differences
            .into_iter()
            .filter_map(|difference| {
                Some(match difference {
                    S::RootAccount { session, profile } => D::RootAccount { session, profile },
                    S::RootModel { session, profile } => D::RootModel { session, profile },
                    S::RootEffort { session, profile } => D::RootEffort { session, profile },
                    S::RootFast { .. } => return None,
                    S::RootServiceTier { session } => D::RootServiceTier {
                        session: tier(session.as_deref()),
                    },
                    S::WorkingSet => D::WorkingSet,
                    S::Card(card) => D::Card(card),
                    S::Roster => D::Roster,
                })
            })
            .collect(),
        aliases: row.aliases,
        root: role(row.root),
        cards: row.cards.into_iter().map(role).collect(),
        account_kinds: row.account_kinds,
    }
}
