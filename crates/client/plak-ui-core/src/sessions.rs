//! The session list: what each session is doing, and how the list groups.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;

use plakd_wire_types::v14::{AttentionReason, SessionPreview, SessionRow};
use plakd_wire_types::wire::SessionActivity;

/// Seconds without activity after which a quiet session is inactive.
pub const INACTIVE_AFTER: u64 = 24 * 60 * 60;

/// What a session is doing, most urgent first.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Status {
    /// It waits for the user, even while something else in it runs.
    NeedsYou,
    /// Its turn, a sub-agent or a background process runs.
    Working,
    /// Its last turn was stopped.
    Stopped,
    Idle,
}

/// One session of the list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Session {
    pub row: SessionRow,
    pub status: Status,
}

impl Session {
    fn new(row: SessionRow) -> Self {
        let status = if need(&row).is_some() {
            Status::NeedsYou
        } else if runs(&row) {
            Status::Working
        } else if row.activity == SessionActivity::Stopped {
            Status::Stopped
        } else {
            Status::Idle
        };
        Self { row, status }
    }

    /// Why it needs the user: set exactly when its status is
    /// [`Status::NeedsYou`].
    pub fn need(&self) -> Option<Need<'_>> {
        need(&self.row)
    }

    /// Whether its turn, a sub-agent or a background process runs, as far as
    /// its row tells, which [`Status::NeedsYou`] hides. Archiving it stops none
    /// of them. A host that does not know its runner's processes lists none:
    /// only the session's `processes` route tells of those.
    pub fn runs(&self) -> bool {
        runs(&self.row)
    }

    /// Whether its turn or a sub-agent runs. The root agent goes on when its
    /// sub-agents end; a process, such as a server, can run for good.
    pub(crate) fn agents_run(&self) -> bool {
        agents_run(&self.row)
    }

    /// Whether its agents ended their work, and neither the user nor a problem
    /// did. At a usage limit they did not, even when it goes on by itself.
    pub(crate) fn finished(&self) -> bool {
        let mut reasons = self.row.attention.iter();
        let limited = reasons.any(|reason| matches!(reason, AttentionReason::UsageLimit { .. }));
        let idle = self.row.activity == SessionActivity::Idle && !self.agents_run();
        idle && !limited && self.need().is_none()
    }

    /// Its title, else the start of what was last said in it, else nothing.
    pub fn title(&self) -> Option<&str> {
        let preview = self.row.preview.as_ref();
        (self.row.title.as_deref()).or_else(|| preview.map(SessionPreview::as_str))
    }

    /// The name of its project: the last folder in its workspace's path, or the
    /// path itself when it names none.
    pub fn project(&self) -> &str {
        let path = &self.row.workspace;
        path.trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(path)
    }

    /// Whether it did nothing for [`INACTIVE_AFTER`] and waits for nobody.
    fn inactive(&self, now: u64) -> bool {
        self.status >= Status::Stopped && now.saturating_sub(self.row.updated_at) >= INACTIVE_AFTER
    }

    /// Its place in a group. A working session's last activity moves with each
    /// of its agents' turns, so two of them would keep swapping places by it.
    fn order(&self) -> (Status, Reverse<u64>) {
        let at = if self.status == Status::Working {
            self.row.created_at
        } else {
            self.row.updated_at
        };
        (self.status, Reverse(at))
    }
}

fn runs(row: &SessionRow) -> bool {
    agents_run(row) || row.live_work.processes > 0
}

fn agents_run(row: &SessionRow) -> bool {
    let turn = matches!(
        row.activity,
        SessionActivity::Busy | SessionActivity::Continuing
    );
    turn || row.live_work.children > 0
}

/// Why a session needs the user.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Need<'a> {
    /// It asks for an approval.
    Approval,
    /// An account must sign in.
    SignIn,
    /// Its context is full.
    ContextFull,
    /// It must be recovered.
    Recovery,
    /// Its machine, [`SessionRow::runner`], is offline.
    MachineOffline,
    /// This account reached its limit.
    UsageLimit { account: &'a str },
    /// One of its sub-agents waits for the user.
    SubAgent,
    /// It stopped when its host was lost.
    HostLost,
}

/// The host's reason that waits longest, or else what the row shows itself. An
/// interruption by an upgrade is only a note.
fn need(row: &SessionRow) -> Option<Need<'_>> {
    let reasons = row.attention.iter().filter_map(|reason| {
        Some(match reason {
            AttentionReason::ApprovalNeeded { since } => (since, Need::Approval),
            AttentionReason::CredentialWait { since } => (since, Need::SignIn),
            AttentionReason::ContextCapacity { since } => (since, Need::ContextFull),
            AttentionReason::RecoveryRequired { since } => (since, Need::Recovery),
            AttentionReason::RunnerUnavailable { since } => (since, Need::MachineOffline),
            AttentionReason::ChildNeedsOperator { since } => (since, Need::SubAgent),
            AttentionReason::UsageLimit { account, since, .. } => {
                (since, Need::UsageLimit { account })
            }
            AttentionReason::InterruptedByUpgrade { .. } => return None,
        })
    });
    let longest = reasons.min_by_key(|(since, _)| **since);
    longest.map(|(_, need)| need).or_else(|| {
        if row.live_work.held_children > 0 {
            Some(Need::SubAgent)
        } else {
            (row.activity == SessionActivity::HeldAfterLoss).then_some(Need::HostLost)
        }
    })
}

/// How the list groups the sessions that are not inactive.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GroupBy {
    #[default]
    Project,
    Status,
}

/// What a group of sessions shares. Groups list in this order.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum GroupKey {
    /// Their [`Session::project`], on any machine.
    Project(String),
    Status(Status),
    /// Quiet for [`INACTIVE_AFTER`]; always last.
    Inactive,
}

/// Sessions listed together.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionGroup {
    pub key: GroupKey,
    pub sessions: Vec<Arc<Session>>,
}

/// The unarchived sessions of a host.
#[derive(Debug, Default)]
pub struct Sessions {
    by: GroupBy,
    held: BTreeMap<String, Arc<Session>>,
    groups: Option<Vec<SessionGroup>>,
}

impl Sessions {
    /// The list in order, without empty groups; `None` until the host sent it.
    pub fn groups(&self) -> Option<&[SessionGroup]> {
        self.groups.as_deref()
    }

    pub const fn grouped_by(&self) -> GroupBy {
        self.by
    }

    /// The listed session with this ID.
    pub fn get(&self, session: &str) -> Option<&Session> {
        self.held.get(session).map(AsRef::as_ref)
    }

    /// How many of them need the user.
    pub fn needing(&self) -> usize {
        let needs = |session: &&Arc<Session>| session.status == Status::NeedsYou;
        self.held.values().filter(needs).count()
    }

    /// The listed sessions by ID.
    pub(crate) const fn all(&self) -> &BTreeMap<String, Arc<Session>> {
        &self.held
    }

    /// Takes the whole directory, or the rows of it that changed.
    pub(crate) fn receive(&mut self, snapshot: bool, rows: Vec<SessionRow>, now: u64) -> bool {
        if snapshot {
            self.held.clear();
        }
        for row in rows {
            if row.archived {
                self.held.remove(&row.session);
            } else {
                self.held
                    .insert(row.session.clone(), Arc::new(Session::new(row)));
            }
        }
        self.arrange(now)
    }

    pub(crate) fn group_by(&mut self, by: GroupBy, now: u64) -> bool {
        let changed = self.by != by;
        self.by = by;
        self.tick(now) || changed
    }

    /// Moves the sessions that became inactive by `now`.
    pub(crate) fn tick(&mut self, now: u64) -> bool {
        self.groups.is_some() && self.arrange(now)
    }

    fn arrange(&mut self, now: u64) -> bool {
        let mut groups: BTreeMap<GroupKey, Vec<Arc<Session>>> = BTreeMap::new();
        for session in self.held.values() {
            let key = if session.inactive(now) {
                GroupKey::Inactive
            } else {
                match self.by {
                    GroupBy::Project => GroupKey::Project(session.project().into()),
                    GroupBy::Status => GroupKey::Status(session.status),
                }
            };
            groups.entry(key).or_default().push(Arc::clone(session));
        }
        let groups = Some(
            groups
                .into_iter()
                .map(|(key, mut sessions)| {
                    sessions.sort_by_key(|session| session.order());
                    SessionGroup { key, sessions }
                })
                .collect(),
        );
        let changed = self.groups != groups;
        self.groups = groups;
        changed
    }
}
