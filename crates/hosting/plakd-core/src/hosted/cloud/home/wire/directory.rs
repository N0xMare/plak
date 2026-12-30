use std::collections::{BTreeMap, BTreeSet};

use plakd_wire_types::HostedSettings;
use plakd_wire_types::hosted_settings::HostedTemplate;
use plakd_wire_types::topology::NodeStatus;
use plakd_wire_types::v14::{
    self, AttentionReason, Cost, LiveWork, PlacementReasonV14, ProfileRole, ProfileRow,
    ProfilesView, RunnerPhase, ServiceTier, SessionRow, TemplateReadiness, TemplateRow, TreeCost,
};
use plakd_wire_types::views::ReadyCatalog;
use plakd_wire_types::wire::{
    AccountOption, AttachmentId, KindAccounts, NodeAddress,
    PlacementReason as SharedPlacementReason, RecentWorkspace, RequestId, RunnerLabel,
    SessionActivity, SessionEnvironment, SessionResidency, WireError, WorkspaceProbe,
    WorkspaceRefusalKind,
};
use serde::Deserialize;

use super::{MAX_DIRECTORY_BYTES, answer};
use crate::hosted::account::AccountRef;
use crate::hosted::cloud::home::{DirectoryProjection, RunnerPin};
use crate::hosted::line_settings::default_profile_name;
use crate::hosted::sessions::RunnerDisplay;

const RECENT_WORKSPACE_LIMIT: usize = 20;

/// List filters, applied before the directory row bound.
#[derive(Deserialize, serde::Serialize)]
pub struct DirectoryRead {
    pub(in crate::hosted::cloud::home) runner: Option<String>,
    pub(in crate::hosted::cloud::home) workspace: Option<String>,
    pub(in crate::hosted::cloud::home) include_archived: bool,
}

/// Directory publication cursor and, for a delta, the changed Tree.
#[derive(Deserialize)]
pub struct DirectoryWatch {
    pub(in crate::hosted::cloud::home) attachment: AttachmentId,
    pub(in crate::hosted::cloud::home) seq: u64,
    pub(in crate::hosted::cloud::home) include_archived: bool,
    pub(in crate::hosted::cloud::home) changed: Option<String>,
}

#[derive(Deserialize)]
struct ProjectionRow {
    session: String,
    node: NodeAddress,
    title: Option<String>,
    workspace: String,
    runner: RunnerDisplay,
    profile: Option<String>,
    source_kind: Option<v14::SessionSource>,
    settings_revision: Option<u64>,
    status: NodeStatus,
    created_at: u64,
    updated_at: u64,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    busy: Option<bool>,
    // Absent from a row stored before the tree sent them.
    #[serde(default)]
    attention: Vec<AttentionReason>,
    #[serde(default)]
    working_children: u32,
    // Home adds it for a connection that asked for projects.
    #[serde(default)]
    project: Option<plakd_wire_types::projects::SessionProject>,
    // Also absent for a connection that did not ask for it.
    account: Option<String>,
}

fn rows(projections: Vec<DirectoryProjection>, read: &DirectoryRead) -> Vec<SessionRow> {
    let runner = read
        .runner
        .as_deref()
        .or_else(|| read.workspace.as_ref().map(|_| "local"));
    let mut rows: Vec<_> = projections
        .into_iter()
        .filter_map(|entry| {
            let mut row: ProjectionRow = serde_json::from_value(entry.body?).ok()?;
            if (!read.include_archived && row.archived)
                || runner.is_some_and(|runner| row.runner.runner_id != runner)
                || read
                    .workspace
                    .as_ref()
                    .is_some_and(|workspace| row.workspace != *workspace)
            {
                return None;
            }
            let updated_at = row.updated_at / 1000;
            // One recovery reason: a stopped turn's pause has its own time and
            // covers a refused line, whose only time is the row's.
            if row.status == NodeStatus::RecoveryRequired
                && !row
                    .attention
                    .iter()
                    .any(|reason| matches!(reason, AttentionReason::RecoveryRequired { .. }))
            {
                row.attention
                    .push(AttentionReason::RecoveryRequired { since: updated_at });
            }
            Some(SessionRow {
                session: row.session,
                node: row.node,
                title: row.title,
                workspace: row.workspace,
                runner: RunnerLabel {
                    name: row.runner.name,
                    runner_id: row.runner.runner_id,
                },
                project: row.project,
                account: row.account,
                runner_status: v14::RunnerStatus::Unknown,
                attention: row.attention,
                preview: None,
                cost_root: Cost::Unknown,
                cost_tree: TreeCost {
                    cost: Cost::Unknown,
                    complete: false,
                },
                activity_seq: entry.revision,
                archived: row.archived,
                superseded_by: None,
                profile: row.profile,
                source_kind: row.source_kind,
                settings_revision: row.settings_revision,
                differences: Vec::new(),
                created_at: row.created_at / 1000,
                updated_at,
                // Home holds every session it lists: an attach renders the
                // tree's committed viewport and wakes nothing. Only an
                // archived session, which runs nothing, is released.
                residency: if row.archived {
                    SessionResidency::Dormant
                } else {
                    SessionResidency::Resident
                },
                activity: if row.busy.unwrap_or(row.status == NodeStatus::Running) {
                    SessionActivity::Busy
                } else if row.status == NodeStatus::Interrupted {
                    SessionActivity::Stopped
                } else {
                    SessionActivity::Idle
                },
                live_work: LiveWork {
                    children: row.working_children,
                    ..LiveWork::default()
                },
                environment: SessionEnvironment::Host,
                hosted_elsewhere: None,
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.session.cmp(&b.session))
    });
    rows
}

/// Answer a one-shot directory read.
pub fn list(
    id: RequestId,
    projections: Vec<DirectoryProjection>,
    read: &DirectoryRead,
) -> Result<String, WireError> {
    let rows = rows(projections, read);
    let frame = answer(id, v14::AnswerV14::Sessions { rows })?;
    if frame.len() > MAX_DIRECTORY_BYTES {
        return super::unavailable(
            id,
            "directory exceeds one frame; filter the list or use session_lookup",
        );
    }
    Ok(frame)
}

// Stop serde before it allocates a full directory larger than the socket
// budget. Ordinary one-row deltas need no up-front megabyte allocation.
struct WatchBuffer(Vec<u8>);

impl std::io::Write for WatchBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_DIRECTORY_BYTES - self.0.len() {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// On a tombstone, overflow or activation change the binding sends a full
/// snapshot; an ordinary change sends the new row only.
pub fn watch(
    projections: Vec<DirectoryProjection>,
    watch: &DirectoryWatch,
) -> Result<String, WireError> {
    let mut rows = rows(
        projections,
        &DirectoryRead {
            runner: None,
            workspace: None,
            include_archived: watch.include_archived,
        },
    );
    let snapshot = watch
        .changed
        .as_ref()
        .is_none_or(|changed| !rows.iter().any(|row| &row.node.tree_id == changed));
    if !snapshot {
        rows.retain(|row| Some(&row.node.tree_id) == watch.changed.as_ref());
    }
    let frame = v14::HostFrameV14::Directory {
        attachment: watch.attachment,
        seq: watch.seq,
        snapshot,
        rows,
    };
    let mut buffer = WatchBuffer(Vec::new());
    serde_json::to_writer(&mut buffer, &frame).map_err(|error| {
        if error.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) {
            WireError::TooLarge
        } else {
            WireError::Malformed(error.to_string())
        }
    })?;
    String::from_utf8(buffer.0).map_err(|error| WireError::Malformed(error.to_string()))
}

/// The relay verdict and last reported roots for one runner pin.
#[derive(Clone, Deserialize, serde::Serialize)]
pub struct RunnerPresence {
    pub(in crate::hosted::cloud::home) runner_id: String,
    pub(in crate::hosted::cloud::home) online: Option<bool>,
    pub(in crate::hosted::cloud::home) roots: Option<Vec<String>>,
}

/// One account the credential gateway reported, with its readiness.
#[derive(Deserialize, serde::Serialize)]
pub struct GatewayAccount {
    pub(in crate::hosted::cloud::home) account: String,
    pub(in crate::hosted::cloud::home) ready: bool,
}

fn service_tier(template: &HostedTemplate) -> Option<ServiceTier> {
    match template.processing_tier.as_deref() {
        Some("fast") => Some(ServiceTier::Fast),
        Some("ultrafast") => Some(ServiceTier::Ultrafast),
        _ => None,
    }
}

/// The provider kind an account reference names, such as `codex` for
/// `codex/work`.
pub fn kind_of(account: &str) -> Option<String> {
    account
        .parse::<AccountRef>()
        .ok()
        .map(|account| account.vertical().as_str().to_owned())
}

/// The gateway's accounts, one row per provider kind.
fn kind_accounts(accounts: &[GatewayAccount]) -> Vec<KindAccounts> {
    let mut grouped: BTreeMap<String, Vec<AccountOption>> = BTreeMap::new();
    for row in accounts {
        let Some(kind) = kind_of(&row.account) else {
            continue;
        };
        grouped.entry(kind).or_default().push(AccountOption {
            account: row.account.clone(),
            ready: row.ready,
            label: None,
        });
    }
    grouped
        .into_iter()
        .map(|(kind, rows)| KindAccounts { kind, rows })
        .collect()
}

/// One row per settings template. A template is ready when the account a
/// session of it binds without a choice, its provider kind's default
/// account, is ready; without a gateway answer (`accounts` is `None`) none
/// is evaluated.
fn build_templates(
    settings: Option<&HostedSettings>,
    accounts: Option<&[KindAccounts]>,
    extended: bool,
) -> Vec<TemplateRow> {
    let Some(settings) = settings else {
        return Vec::new();
    };
    settings
        .templates
        .iter()
        .map(|(name, template)| {
            let readiness = accounts.map_or(TemplateReadiness::NotEvaluated, |accounts| {
                let kind = kind_of(&template.account).unwrap_or_else(|| template.account.clone());
                let rows = accounts
                    .iter()
                    .find(|row| row.kind == kind)
                    .map_or(&[][..], |row| row.rows.as_slice());
                let reason = if rows.iter().any(|row| row.ready && row.account == kind) {
                    return TemplateReadiness::Ready;
                } else if rows.is_empty() {
                    format!("no {kind} account")
                } else if rows.iter().any(|row| row.ready) {
                    format!("the default {kind} account is not ready; a named one is")
                } else {
                    format!("no {kind} account is ready")
                };
                TemplateReadiness::NotReady { reason }
            });
            TemplateRow {
                name: name.clone(),
                runner: template.runner.clone().filter(|_| extended),
                account: template.account.clone(),
                model: template.model.clone(),
                effort: template.effort.clone(),
                composition: template.composition.as_str().to_owned(),
                service_tier: service_tier(template),
                readiness,
            }
        })
        .collect()
}

fn build_role(name: &str, settings: &HostedSettings) -> Option<ProfileRole> {
    let template = settings.templates.get(name)?;
    let service_tier = service_tier(template);
    Some(ProfileRole {
        label: name.to_owned(),
        template: Some(name.to_owned()),
        account: template.account.clone(),
        model: template.model.clone(),
        effort: template
            .effort
            .clone()
            .unwrap_or_else(|| "default".to_owned()),
        service_tier,
        depth: 0,
    })
}

fn build_profiles(settings: Option<&HostedSettings>) -> ProfilesView {
    let Some(settings) = settings else {
        return ProfilesView::default();
    };
    let mut rows = Vec::new();
    let mut current = None;
    let default = default_profile_name(settings);
    for (id, profile) in &settings.profiles {
        let Some(root_name) = profile.root.as_deref() else {
            continue;
        };
        let Some(root) = build_role(root_name, settings) else {
            continue;
        };
        let cards: Vec<ProfileRole> = profile
            .working_set
            .iter()
            .filter_map(|name| build_role(name, settings))
            .collect();
        // The kinds a session of the profile binds, so a client offers an
        // account choice for those alone.
        let account_kinds: BTreeSet<String> = std::iter::once(&root)
            .chain(&cards)
            .filter_map(|role| kind_of(&role.account))
            .collect();
        if default == Some(id.as_str()) {
            current = Some(id.clone());
        }
        rows.push(ProfileRow {
            id: id.clone(),
            differences: Vec::new(),
            aliases: Vec::new(),
            root,
            cards,
            account_kinds: account_kinds.into_iter().collect(),
        });
    }
    ProfilesView {
        rows,
        current,
        diagnostics: Vec::new(),
    }
}

fn validate_workspace_path(path: &str) -> Result<(), (WorkspaceRefusalKind, Option<String>)> {
    if path.is_empty() || !path.starts_with('/') || path.as_bytes().contains(&0) {
        return Err((WorkspaceRefusalKind::InvalidPath, None));
    }
    let mut segments = Vec::new();
    for segment in path.split('/') {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." {
            return Err((WorkspaceRefusalKind::InvalidPath, None));
        }
        segments.push(segment);
    }
    let normalized = if segments.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", segments.join("/"))
    };
    if normalized != path {
        return Err((WorkspaceRefusalKind::NotCanonical, Some(normalized)));
    }
    Ok(())
}

/// Encode `session_options` from proven runner pins, settings profiles and
/// templates, the gateway's accounts and recent workspaces in the hosted Home
/// directory. `presence` holds the relay's live verdict by runner name; a
/// runner without one keeps the paired default, ready, as when the deployment
/// binds no relay. `accounts` is `None` when the gateway did not answer: the
/// answer then lists no accounts and evaluates no template.
pub fn options(
    id: RequestId,
    extended: bool,
    settings: Option<&HostedSettings>,
    pins: &[(String, RunnerPin)],
    presence: &BTreeMap<String, RunnerPresence>,
    accounts: Option<&[GatewayAccount]>,
    projections: Vec<DirectoryProjection>,
    workspace: Option<&WorkspaceProbe>,
    now_secs: u64,
) -> Result<String, WireError> {
    let mut recent_by_runner: BTreeMap<(String, String), BTreeMap<String, u64>> = BTreeMap::new();
    for entry in projections {
        let Some(body) = entry.body else {
            continue;
        };
        let Ok(row) = serde_json::from_value::<ProjectionRow>(body) else {
            continue;
        };
        let paths = recent_by_runner
            .entry((row.runner.name, row.runner.runner_id))
            .or_default();
        paths
            .entry(row.workspace)
            .and_modify(|ts| *ts = (*ts).max(row.updated_at))
            .or_insert(row.updated_at);
    }

    let runners = pins
        .iter()
        .map(|(name, pin)| {
            let mut recent: Vec<_> = recent_by_runner
                .get(&(name.clone(), pin.machine.clone()))
                .into_iter()
                .flatten()
                .collect();
            // In milliseconds, as the wire's seconds tie.
            recent.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
            recent.truncate(RECENT_WORKSPACE_LIMIT);
            let recent: Vec<_> = recent
                .into_iter()
                .map(|(path, updated_at)| RecentWorkspace {
                    path: path.clone(),
                    updated_at: updated_at / 1000,
                })
                .collect();
            let default_workspace = recent.first().map(|entry| entry.path.clone());
            let seen = presence
                .get(name)
                .filter(|row| row.runner_id == pin.machine);
            v14::RunnerOptions {
                runner: RunnerLabel {
                    name: name.clone(),
                    runner_id: pin.machine.clone(),
                },
                aliases: Vec::new(),
                status: if seen.and_then(|row| row.online) == Some(false) {
                    v14::RunnerStatus::Blocked {
                        reason: v14::PlacementReason::Draft(
                            PlacementReasonV14::RunnerUnreachable {
                                phase: RunnerPhase::LinkLost,
                                timed_out: false,
                            },
                        ),
                    }
                } else {
                    v14::RunnerStatus::Ready
                },
                checked_at: Some(now_secs),
                blocked_since: None,
                roots: seen.and_then(|row| row.roots.clone()),
                default_workspace,
                recent_workspaces: recent,
                discovered_workspaces: Vec::new(),
                discovery_truncated: false,
            }
        })
        .collect();

    let profiles = build_profiles(settings);
    let accounts = accounts.map(kind_accounts);
    let templates = build_templates(settings, accounts.as_deref(), extended);
    let workspace = workspace.map(|probe| {
        let paired = pins
            .iter()
            .any(|(name, pin)| name == &probe.runner.name && pin.machine == probe.runner.runner_id);
        if !paired {
            return v14::WorkspaceOptions::Refused {
                refusal: v14::PlacementReason::try_from(SharedPlacementReason::RunnerNotPaired)
                    .unwrap_or_else(|_| unreachable!("RunnerNotPaired is shared in v14")),
            };
        }
        match validate_workspace_path(&probe.path) {
            Ok(()) => v14::WorkspaceOptions::Valid {
                canonical_path: probe.path.clone(),
                profiles: profiles.clone(),
                templates: templates.clone(),
                models: ReadyCatalog::new(Vec::new()),
            },
            Err((kind, canonical)) => v14::WorkspaceOptions::Refused {
                refusal: v14::PlacementReason::try_from(SharedPlacementReason::WorkspaceRefused {
                    kind,
                    canonical,
                })
                .unwrap_or_else(|_| unreachable!("WorkspaceRefused is shared in v14")),
            },
        }
    });

    answer(
        id,
        v14::AnswerV14::Options {
            options: Box::new(v14::SessionOptions {
                runners,
                models: ReadyCatalog::new(Vec::new()),
                profiles,
                templates,
                workspace,
                accounts: accounts.unwrap_or_default(),
            }),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn row(session: &str, updated: u64, archived: bool) -> DirectoryProjection {
        serde_json::from_value(
            json!({"proto":1, "stream":{"src":format!("tree:{session}"),"dst":"home"},
            "revision":4, "body":{"session":session, "node":{"tree_id":session,"agent_id":session},
            "workspace":"/work", "runner":{"name":"runner","runner_id":"machine",
            "workspace_root":"/work","workspace_cwd":"/work"},"status":"completed",
            "created_at":1000,"updated_at":updated,"archived":archived}}),
        )
        .unwrap()
    }

    #[test]
    fn a_large_directory_keeps_older_sessions() {
        let projections = || {
            (0..300)
                .map(|i| row(&format!("s{i}"), i * 1000, false))
                .collect()
        };
        let list: Value = serde_json::from_str(
            &list(
                1,
                projections(),
                &DirectoryRead {
                    runner: None,
                    workspace: None,
                    include_archived: false,
                },
            )
            .unwrap(),
        )
        .unwrap();
        let watch: Value = serde_json::from_str(
            &watch(
                projections(),
                &DirectoryWatch {
                    attachment: 1,
                    seq: 1,
                    include_archived: false,
                    changed: None,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(list["outcome"]["ok"]["rows"], watch["rows"]);
        assert_eq!(watch["rows"][299]["session"], "s0");
    }

    /// `row` is as a tree stored it before it sent attention and subagents.
    #[test]
    fn a_row_stored_without_attention_still_lists() {
        let mut stored = row("old", 7_900, false);
        stored.body.as_mut().unwrap()["status"] = json!("recovery_required");
        let read = DirectoryRead {
            runner: None,
            workspace: None,
            include_archived: false,
        };
        let list: Value = serde_json::from_str(&list(1, vec![stored], &read).unwrap()).unwrap();
        let listed = &list["outcome"]["ok"]["rows"][0];
        assert_eq!(listed["session"], "old");
        assert_eq!(
            listed["attention"],
            json!([{"reason": "recovery_required", "since": 7}])
        );
        assert_eq!(listed["live_work"]["children"], 0);
    }

    #[test]
    fn watch_uses_a_delta_only_for_a_visible_row() {
        let projection = || vec![row("live", 1000, false), row("archived", 2000, true)];
        let mut input = DirectoryWatch {
            attachment: 1,
            seq: 2,
            include_archived: false,
            changed: Some("live".into()),
        };
        let delta: Value = serde_json::from_str(&watch(projection(), &input).unwrap()).unwrap();
        assert_eq!(delta["snapshot"], false);
        assert_eq!(delta["rows"][0]["environment"], "host");
        assert!(delta["rows"][0].get("hosted_elsewhere").is_none());
        input.changed = Some("archived".into());
        let snapshot: Value = serde_json::from_str(&watch(projection(), &input).unwrap()).unwrap();
        assert_eq!(snapshot["snapshot"], true);
        assert_eq!(snapshot["rows"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_listed_session_is_resident_unless_archived_and_names_its_profile() {
        let mut named = row("named", 3000, false);
        named.body.as_mut().unwrap()["profile"] = json!("coder");
        let listed: Value = serde_json::from_str(
            &list(
                7,
                vec![row("live", 1000, false), row("archived", 2000, true), named],
                &DirectoryRead {
                    runner: None,
                    workspace: None,
                    include_archived: true,
                },
            )
            .unwrap(),
        )
        .unwrap();
        let rows = listed["outcome"]["ok"]["rows"].as_array().unwrap();
        let facts: Vec<_> = rows
            .iter()
            .map(|row| (&row["session"], &row["residency"], row.get("profile")))
            .collect();
        // An attach to a listed session wakes nothing, so a client need not
        // ask before it opens one; an archived session runs nothing.
        assert_eq!(
            facts,
            [
                (&json!("named"), &json!("resident"), Some(&json!("coder"))),
                (&json!("archived"), &json!("dormant"), None),
                (&json!("live"), &json!("resident"), None),
            ]
        );
    }

    #[test]
    fn options_projects_paired_runners_profiles_and_validates_workspaces() {
        let settings: HostedSettings = serde_json::from_value(json!({
            "revision": 1,
            "default_profile": {"root": "coder", "working_set": ["helper"]},
            "profiles": {
                "coder": {"root": "coder", "working_set": ["helper"], "display_name": "Coder"},
                "claude": {"root": "claude", "working_set": []}
            },
            "templates": {
                "coder": {
                    "account": "openai", "model": "gpt-5.4", "effort": "medium",
                    "composition": "direct", "protocol": "auto", "description": "Coder",
                    "max_tier": "mutate", "tools": [], "spawns": ["helper"],
                    "may_adopt": true, "delegation": "explicit",
                    "requires_native_mint": false, "show_model": true
                },
                "claude": {
                    "account": "claude", "model": "claude-sonnet-5-5", "effort": "medium",
                    "composition": "direct", "protocol": "auto", "description": "Claude",
                    "max_tier": "mutate", "tools": [], "spawns": [],
                    "may_adopt": false, "delegation": "explicit",
                    "requires_native_mint": false, "show_model": true
                },
                "helper": {
                    "account": "openai", "model": "gpt-5.4-mini", "effort": "low",
                    "composition": "direct", "protocol": "auto", "description": "Helper",
                    "max_tier": "read_only", "tools": [], "spawns": [],
                    "may_adopt": false, "delegation": "explicit",
                    "requires_native_mint": false, "show_model": true
                }
            },
            "prompts": {"variant": "parity"},
            "principals": ["owner@example.invalid"],
            "subagents": true,
            "max_model_rounds": 16,
            "compaction_enabled": true,
            "tools": {
                "web_search_max_uses": 1,
                "web_search_allowed_domains": [],
                "web_search_blocked_domains": [],
                "x_search_allowed_handles": []
            }
        }))
        .unwrap();
        let pins = vec![(
            "runner".to_owned(),
            RunnerPin {
                machine: "machine".to_owned(),
                runner_key: "rk".to_owned(),
                host_key: "hk".to_owned(),
            },
        )];
        let probe = WorkspaceProbe {
            runner: RunnerLabel {
                name: "runner".into(),
                runner_id: "machine".into(),
            },
            path: "/work/repo".into(),
        };
        // One kind's default account is signed out while a named account of
        // it is ready; the other kind's default account is ready.
        let accounts: Vec<GatewayAccount> = serde_json::from_value(json!([
            {"account": "openai", "ready": false},
            {"account": "claude", "ready": true},
            {"account": "openai/work", "ready": true},
        ]))
        .unwrap();
        // Used in the same second as the other, and first by its name.
        let mut earlier = row("s2", 5100, false);
        earlier.body.as_mut().unwrap()["workspace"] = json!("/earlier");
        let valid: Value = serde_json::from_str(
            &options(
                7,
                true,
                Some(&settings),
                &pins,
                &BTreeMap::new(),
                Some(&accounts),
                vec![earlier, row("s1", 5900, false)],
                Some(&probe),
                1234,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(valid["frame"], "response");
        let mut custom = settings.clone();
        custom.default_profile.working_set.clear();
        assert_eq!(build_profiles(Some(&custom)).current, None);
        custom.templates.get_mut("coder").unwrap().runner = Some("runner".into());
        let eligible = build_templates(Some(&custom), None, true);
        assert_eq!(
            eligible
                .iter()
                .find(|t| t.name == "coder")
                .unwrap()
                .runner
                .as_deref(),
            Some("runner")
        );
        assert_eq!(valid["id"], 7);
        assert_eq!(valid["outcome"]["ok"]["answer"], "options");
        assert_eq!(
            valid["outcome"]["ok"]["options"]["runners"][0]["runner"]["name"],
            "runner"
        );
        assert_eq!(
            valid["outcome"]["ok"]["options"]["runners"][0]["status"]["status"],
            "ready"
        );
        assert_eq!(
            valid["outcome"]["ok"]["options"]["runners"][0]["recent_workspaces"][0]["path"],
            "/work"
        );
        // The default is the profile with its binding, whatever it is called.
        assert_eq!(
            valid["outcome"]["ok"]["options"]["profiles"]["current"],
            "coder"
        );
        assert_eq!(
            valid["outcome"]["ok"]["options"]["workspace"]["canonical_path"],
            "/work/repo"
        );
        // Each profile names the kinds its root and cards bind.
        assert_eq!(
            valid["outcome"]["ok"]["options"]["profiles"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| (&row["id"], &row["account_kinds"]))
                .collect::<Vec<_>>(),
            [
                (&json!("claude"), &json!(["claude"])),
                (&json!("coder"), &json!(["openai"])),
            ]
        );
        // One row per template, ready when its kind's default account is:
        // the account a session binds without a choice.
        let templates = &valid["outcome"]["ok"]["options"]["templates"];
        let readiness: Vec<_> = templates
            .as_array()
            .unwrap()
            .iter()
            .map(|row| (&row["name"], &row["account"], &row["readiness"]))
            .collect();
        assert_eq!(
            readiness,
            [
                (
                    &json!("claude"),
                    &json!("claude"),
                    &json!({"state": "ready"})
                ),
                (
                    &json!("coder"),
                    &json!("openai"),
                    &json!({"state": "not_ready",
                        "reason": "the default openai account is not ready; a named one is"})
                ),
                (
                    &json!("helper"),
                    &json!("openai"),
                    &json!({"state": "not_ready",
                        "reason": "the default openai account is not ready; a named one is"})
                ),
            ]
        );
        assert_eq!(templates[1]["model"], "gpt-5.4");
        assert_eq!(templates[1]["composition"], "direct");
        assert_eq!(
            &valid["outcome"]["ok"]["options"]["workspace"]["templates"],
            templates
        );
        assert_eq!(
            valid["outcome"]["ok"]["options"]["accounts"],
            json!([
                {"kind": "claude", "rows": [{"account": "claude", "ready": true}]},
                {"kind": "openai", "rows": [
                    {"account": "openai", "ready": false},
                    {"account": "openai/work", "ready": true}
                ]}
            ])
        );

        let trailing = WorkspaceProbe {
            path: "/work/repo/".into(),
            ..probe.clone()
        };
        let non_canonical: Value = serde_json::from_str(
            &options(
                8,
                true,
                Some(&settings),
                &pins,
                &BTreeMap::new(),
                None,
                Vec::new(),
                Some(&trailing),
                1234,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            non_canonical["outcome"]["ok"]["options"]["workspace"]["refusal"]["kind"],
            "not_canonical"
        );
        // Without a gateway answer no account is listed and no template
        // is evaluated.
        assert!(
            non_canonical["outcome"]["ok"]["options"]
                .get("accounts")
                .is_none()
        );
        assert!(
            non_canonical["outcome"]["ok"]["options"]["templates"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["readiness"] == json!({"state": "not_evaluated"}))
        );
        assert_eq!(
            non_canonical["outcome"]["ok"]["options"]["workspace"]["refusal"]["canonical"],
            "/work/repo"
        );

        let traversal = WorkspaceProbe {
            path: "/work/../etc".into(),
            ..probe.clone()
        };
        let invalid: Value = serde_json::from_str(
            &options(
                9,
                true,
                Some(&settings),
                &pins,
                &BTreeMap::new(),
                None,
                Vec::new(),
                Some(&traversal),
                1234,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            invalid["outcome"]["ok"]["options"]["workspace"]["refusal"]["kind"],
            "invalid_path"
        );

        let unpaired = WorkspaceProbe {
            runner: RunnerLabel {
                name: "other".into(),
                runner_id: "unknown".into(),
            },
            path: "/work/repo".into(),
        };
        let refused: Value = serde_json::from_str(
            &options(
                10,
                true,
                Some(&settings),
                &pins,
                &BTreeMap::new(),
                None,
                Vec::new(),
                Some(&unpaired),
                1234,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            refused["outcome"]["ok"]["options"]["workspace"]["refusal"]["reason"],
            "runner_not_paired"
        );
    }

    #[test]
    fn options_reports_live_relay_presence_per_runner() {
        let pin = |machine: &str| RunnerPin {
            machine: machine.to_owned(),
            runner_key: "rk".to_owned(),
            host_key: "hk".to_owned(),
        };
        let pins = vec![
            ("away".to_owned(), pin("m-away")),
            ("here".to_owned(), pin("m-here")),
            ("unprobed".to_owned(), pin("m-unprobed")),
        ];
        let presence = serde_json::from_value(json!({
            "away": {"runner_id":"m-away", "online":false, "roots":["/work"]},
            "here": {"runner_id":"m-here", "online":true, "roots":[]},
            "unprobed": {"runner_id":"old", "online":false, "roots":["/old"]}
        }))
        .unwrap();
        let reply: Value = serde_json::from_str(
            &options(1, true, None, &pins, &presence, None, Vec::new(), None, 99).unwrap(),
        )
        .unwrap();
        let runners = &reply["outcome"]["ok"]["options"]["runners"];
        assert_eq!(
            runners[0]["status"],
            json!({"status": "blocked", "reason": {"reason": "runner_unreachable",
                "phase": {"phase": "link_lost"}, "timed_out": false}})
        );
        assert_eq!(runners[0]["runner"]["runner_id"], "m-away");
        assert_eq!(runners[0]["roots"], json!(["/work"]));
        assert_eq!(runners[1]["roots"], json!([]));
        assert!(runners[2]["roots"].is_null());
        assert_eq!(runners[1]["status"], json!({"status": "ready"}));
        assert_eq!(runners[2]["status"], json!({"status": "ready"}));
        // The blocked status round-trips through the wire type.
        let _: v14::RunnerStatus = serde_json::from_value(runners[0]["status"].clone()).unwrap();
    }
}
