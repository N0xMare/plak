//! The session list: what each session is doing, and how the list groups.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use plakd_wire_types::v14::{AttentionReason, SessionPreview, SessionRow};
use plakd_wire_types::wire::SessionActivity;

/// Seconds without activity after which a quiet session is inactive, unless
/// the user chose another time.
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
    /// When it goes on, in Unix seconds, while it waits for its account's limit
    /// to reset. It needs nobody for that.
    pub continues_at: Option<u64>,
}

impl Session {
    /// `waits` is until when the open session waits, for a row that does not
    /// say it.
    pub(crate) fn new(row: SessionRow, waits: Option<u64>) -> Self {
        let told = row.attention.iter().find_map(|reason| match reason {
            AttentionReason::UsageLimit { continue_at, .. } => *continue_at,
            _ => None,
        });
        let continues_at = told.or(waits);
        let status = if need(&row, continues_at).is_some() {
            Status::NeedsYou
        } else if runs(&row) {
            Status::Working
        } else if row.activity == SessionActivity::Stopped {
            Status::Stopped
        } else {
            Status::Idle
        };
        Self {
            row,
            status,
            continues_at,
        }
    }

    /// Why it needs the user: set exactly when its status is
    /// [`Status::NeedsYou`].
    pub fn need(&self) -> Option<Need<'_>> {
        need(&self.row, self.continues_at)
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

    /// The name of its project. Without one, that is the last folder in its
    /// workspace's path, or the path itself when it names none.
    pub fn project(&self) -> &str {
        if let Some(project) = &self.row.project {
            return &project.name;
        }
        let path = &self.row.workspace;
        path.trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(path)
    }

    /// When it will have done nothing for `after`, unless it works or waits for
    /// somebody.
    fn inactive_at(&self, after: Option<u64>) -> Option<u64> {
        let quiet = self.status >= Status::Stopped && self.continues_at.is_none();
        after
            .filter(|_| quiet)
            .map(|after| self.row.updated_at.saturating_add(after))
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
/// interruption by an upgrade is only a note, and so is a limit whose reset it
/// waits for.
fn need(row: &SessionRow, continues_at: Option<u64>) -> Option<Need<'_>> {
    let reasons = row.attention.iter().filter_map(|reason| {
        Some(match reason {
            AttentionReason::ApprovalNeeded { since } => (since, Need::Approval),
            AttentionReason::CredentialWait { since } => (since, Need::SignIn),
            AttentionReason::ContextCapacity { since } => (since, Need::ContextFull),
            AttentionReason::RecoveryRequired { since } => (since, Need::Recovery),
            AttentionReason::RunnerUnavailable { since } => (since, Need::MachineOffline),
            AttentionReason::ChildNeedsOperator { since } => (since, Need::SubAgent),
            AttentionReason::UsageLimit { .. } if continues_at.is_some() => return None,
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

/// What a group of sessions shares. Projects and folders list by name, and
/// other groups in this order.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum GroupKey {
    /// Their project, by its ID, on any machine.
    Project(String),
    /// The name of their folder, on any machine, when they have no project.
    Folder(String),
    Status(Status),
    /// Quiet for [`Sessions::inactive_after`]; always last.
    Inactive,
}

/// Sessions listed together.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionGroup {
    pub key: GroupKey,
    pub sessions: Vec<Arc<Session>>,
}

impl SessionGroup {
    /// The [`Session::project`] of a project or folder.
    pub fn project(&self) -> Option<&str> {
        match self.key {
            GroupKey::Project(_) | GroupKey::Folder(_) => Some(self.sessions.first()?.project()),
            GroupKey::Status(_) | GroupKey::Inactive => None,
        }
    }
}

/// The unarchived sessions of a host.
#[derive(Debug)]
pub struct Sessions {
    by: GroupBy,
    inactive_after: Option<u64>,
    held: BTreeMap<String, Arc<Session>>,
    /// The open session while it waits for a limit to reset, and until when.
    waits: Option<(String, u64)>,
    groups: Option<Vec<SessionGroup>>,
    /// The times at which the same sessions are inactive as in `groups`.
    settled: Range<u64>,
    /// The sessions that changed or left since [`Self::changed`], and how they
    /// were before.
    changed: Vec<(String, Option<Arc<Session>>)>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            by: GroupBy::default(),
            inactive_after: Some(INACTIVE_AFTER),
            held: BTreeMap::new(),
            waits: None,
            groups: None,
            settled: 0..0,
            changed: Vec::new(),
        }
    }
}

impl Sessions {
    /// Seconds after which a quiet session is inactive; `None` for never.
    pub const fn inactive_after(&self) -> Option<u64> {
        self.inactive_after
    }

    pub(crate) fn set_inactive_after(&mut self, time: Option<u64>, now: u64) -> bool {
        let changed = self.inactive_after != time;
        self.inactive_after = time;
        self.arrange_again(now) || changed
    }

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

    /// The listed sessions by the account their root agent runs on, those the
    /// host does not tell it of under `None`. In each the ones that need the
    /// user or work come first, and then what was active last.
    pub fn by_account(&self) -> BTreeMap<Option<String>, Vec<Arc<Session>>> {
        let mut all: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for session in self.held.values() {
            let on = all.entry(session.row.account.clone()).or_default();
            on.push(Arc::clone(session));
        }
        for sessions in all.values_mut() {
            sessions.sort_by_key(|session| session.order());
        }
        all
    }

    /// The listed sessions by ID.
    pub(crate) const fn all(&self) -> &BTreeMap<String, Arc<Session>> {
        &self.held
    }

    /// The sessions that changed or left since the last call, and how they were
    /// before, if they were listed.
    pub(crate) fn changed(&mut self) -> Vec<(String, Option<Arc<Session>>)> {
        std::mem::take(&mut self.changed)
    }

    /// Takes the whole directory, or the rows of it that changed.
    pub(crate) fn receive(&mut self, snapshot: bool, rows: Vec<SessionRow>, now: u64) -> bool {
        let mut last = if snapshot {
            std::mem::take(&mut self.held)
        } else {
            BTreeMap::new()
        };
        let noted = self.changed.len();
        for row in rows {
            let id = row.session.clone();
            let was = self.held.remove(&id).or_else(|| last.remove(&id));
            if row.archived {
                if was.is_some() {
                    self.changed.push((id, was));
                }
                continue;
            }
            let session = Session::new(row, self.until(&id));
            if let Some(same) = was.as_ref().filter(|was| ***was == session) {
                self.held.insert(id, Arc::clone(same));
            } else {
                self.held.insert(id.clone(), Arc::new(session));
                self.changed.push((id, was));
            }
        }
        let left = last.into_iter().map(|(id, was)| (id, Some(was)));
        self.changed.extend(left);
        if self.groups.is_none() || self.changed.len() > noted {
            self.arrange(now)
        } else {
            self.tick(now)
        }
    }

    fn until(&self, session: &str) -> Option<u64> {
        let waits = self.waits.as_ref().filter(|(waits, _)| waits == session);
        waits.map(|(_, until)| *until)
    }

    /// Takes which session waits for a limit to reset, and until when.
    pub(crate) fn wait(&mut self, waits: Option<(&str, u64)>, now: u64) -> bool {
        let held = self.waits.as_ref();
        if held.map(|(session, until)| (&**session, *until)) == waits {
            return false;
        }
        let waits = waits.map(|(session, until)| (session.to_owned(), until));
        let was = std::mem::replace(&mut self.waits, waits.clone());
        for (session, _) in was.into_iter().chain(waits) {
            let until = self.until(&session);
            if let Some(held) = self.held.get_mut(&session) {
                let now = Arc::new(Session::new(held.row.clone(), until));
                let was = std::mem::replace(held, now);
                self.changed.push((session, Some(was)));
            }
        }
        self.arrange_again(now)
    }

    pub(crate) fn group_by(&mut self, by: GroupBy, now: u64) -> bool {
        let changed = self.by != by;
        self.by = by;
        self.arrange_again(now) || changed
    }

    /// Moves the sessions that became inactive by `now`. It costs nothing
    /// until one does, as a UI asks this in every frame.
    pub(crate) fn tick(&mut self, now: u64) -> bool {
        !self.settled.contains(&now) && self.arrange_again(now)
    }

    /// Arranges the list once the host sent it.
    fn arrange_again(&mut self, now: u64) -> bool {
        self.groups.is_some() && self.arrange(now)
    }

    fn arrange(&mut self, now: u64) -> bool {
        let mut groups: BTreeMap<GroupKey, Vec<Arc<Session>>> = BTreeMap::new();
        self.settled = 0..u64::MAX;
        for session in self.held.values() {
            let inactive_at = session.inactive_at(self.inactive_after);
            let key = if let Some(at) = inactive_at.filter(|at| *at <= now) {
                self.settled.start = self.settled.start.max(at);
                GroupKey::Inactive
            } else {
                self.settled.end = self.settled.end.min(inactive_at.unwrap_or(u64::MAX));
                match self.by {
                    GroupBy::Project => match &session.row.project {
                        Some(project) => GroupKey::Project(project.id.clone()),
                        None => GroupKey::Folder(session.project().into()),
                    },
                    GroupBy::Status => GroupKey::Status(session.status),
                }
            };
            groups.entry(key).or_default().push(Arc::clone(session));
        }
        let mut groups: Vec<_> = groups
            .into_iter()
            .map(|(key, mut sessions)| {
                sessions.sort_by_key(|session| session.order());
                SessionGroup { key, sessions }
            })
            .collect();
        groups.sort_by(|a, b| {
            let place = |group: &SessionGroup| group.project().is_none();
            (place(a), a.project()).cmp(&(place(b), b.project()))
        });
        let groups = Some(groups);
        let changed = self.groups != groups;
        self.groups = groups;
        changed
    }
}
