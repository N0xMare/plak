//! The sub-agents of the open session: their list, and the one whose
//! transcript is open.

use std::cmp::Reverse;
use std::collections::HashMap;

use plak_client::Answer;
use plakd_wire_types::SessionObservation;
use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::topology::{AttemptStatus, NodeStatus, WorkspaceMode, WorkspaceStatus};
use plakd_wire_types::v14::{self, HostFrame, HostFrameV14, ObservationV14};
use plakd_wire_types::views::transcript::RowKey;
use plakd_wire_types::views::{LossContinuationView, NodeView, ResultState};
use plakd_wire_types::wire::ClientDraftId;

use crate::{Change, NoAnswer, Open, Out, Ticket, intent_op};

/// Something to do with the sub-agents of the open session.
#[derive(Clone, Debug)]
pub enum AgentAction {
    /// Follow [`Client::agents`](crate::Client::agents) of the open session,
    /// for as long as it is open.
    Watch,
    /// Show this sub-agent's transcript, in place of another's: the host
    /// follows one per connection. Opening the one already open changes
    /// nothing, except that it tries again after it ended or failed.
    Open(String),
    /// Show no sub-agent's transcript.
    Close,
    /// [`Action::LoadOlder`](crate::Action::LoadOlder) of its transcript.
    LoadOlder,
    /// [`Action::ReadRow`](crate::Action::ReadRow) of its transcript.
    ReadRow(RowKey),
    /// Send a message to a sub-agent once its transcript is open. It steers one
    /// that works, and starts one that finished again. Only a host that offers
    /// [`AGENT_UPDATES`](v14::AGENT_UPDATES) passes one to every sub-agent.
    Send { agent: String, text: String },
    /// [`Action::SendAgain`](crate::Action::SendAgain) for a sub-agent.
    SendAgain { agent: String, id: ClientDraftId },
    /// [`Action::Discard`](crate::Action::Discard) for a sub-agent.
    Discard { agent: String, id: ClientDraftId },
}

/// What a sub-agent is doing, as a reader wants to know it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AgentState {
    /// It goes on only after the user did something.
    NeedsYou,
    Working,
    /// It ended with its work done.
    Done,
    Failed,
    /// It was stopped or closed before its work was done.
    Stopped,
}

impl AgentState {
    fn of(node: &NodeView) -> Self {
        let signs_in = (node.live_progress.as_ref())
            .is_some_and(|progress| progress.credential_wait.is_some());
        match (node.status, node.continuation) {
            (_, Some(LossContinuationView::Held)) => Self::NeedsYou,
            (NodeStatus::RecoveryRequired, _) if !node.recovery_abandoned => Self::NeedsYou,
            (_, Some(LossContinuationView::Pending | LossContinuationView::Running)) => {
                Self::Working
            }
            (NodeStatus::Running, _) if signs_in => Self::NeedsYou,
            (
                NodeStatus::Pending
                | NodeStatus::Running
                | NodeStatus::Paused
                | NodeStatus::Sealing,
                _,
            ) => Self::Working,
            (NodeStatus::Completed, _) => Self::Done,
            (NodeStatus::Failed | NodeStatus::RecoveryRequired, _) => Self::Failed,
            (NodeStatus::Interrupted, _) => Self::Stopped,
            // Its parent closes it also once its work is done.
            (NodeStatus::Closed, _) => match node.attempt_status {
                Some(
                    AttemptStatus::Completed
                    | AttemptStatus::CompletedWithoutSubmission
                    | AttemptStatus::Adopted,
                ) => Self::Done,
                Some(
                    AttemptStatus::Failed
                    | AttemptStatus::Blocked
                    | AttemptStatus::RecoveryRequired,
                ) => Self::Failed,
                _ => Self::Stopped,
            },
        }
    }

    /// Whether it is over, unless someone gives it a new task.
    const fn finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Stopped)
    }
}

/// Where a sub-agent works, and what became of the result of its last task.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AgentWork {
    /// The host does not say whether it has a copy of its own.
    Unknown,
    /// In a folder itself, that of the agent above it or one on another
    /// machine, so there is nothing to apply.
    NoCopy,
    /// In a copy of its own, with no result from this task so far.
    OwnCopy,
    /// Its copy has a result that nobody applied yet.
    Waiting,
    /// It is being applied, or how that ended is not known.
    Applying,
    Applied,
    /// The last try to apply it met a conflict and changed nothing.
    Conflicts,
    /// Its copy is being removed, or could not be: it may still be there.
    Discarding,
    /// Its copy was given up and is gone.
    Discarded,
    /// It was not applied. An older host does not say whether it conflicts.
    NotApplied,
    /// Its copy had a result, and an older host does not say what became of it.
    ResultUnknown,
}

impl AgentWork {
    fn of(node: &NodeView) -> Self {
        let copy = match node.workspace_mode {
            // One whose copy is not made yet is told as if it had none.
            WorkspaceMode::Inherit if !node.has_session => return Self::Unknown,
            WorkspaceMode::Inherit => return Self::NoCopy,
            WorkspaceMode::Snapshot | WorkspaceMode::Fork => node.workspace_status,
        };
        match (copy, node.result) {
            (Some(WorkspaceStatus::Adopting), _) => Self::Applying,
            (_, Some(ResultState::Applied)) => Self::Applied,
            // Before its result, which an older host calls discarded by then.
            (Some(WorkspaceStatus::Discarding), _) => Self::Discarding,
            (_, Some(ResultState::Waiting)) => Self::Waiting,
            (_, Some(ResultState::Conflicts)) => Self::Conflicts,
            (Some(WorkspaceStatus::Discarded), _) | (_, Some(ResultState::Discarded)) => {
                Self::Discarded
            }
            _ if node.candidate_id.is_none() => Self::OwnCopy,
            (Some(WorkspaceStatus::Active), None) => Self::NotApplied,
            // The copy stays adopted when its agent gets another task.
            (Some(WorkspaceStatus::Adopted), None) if node.attempts.len() == 1 => Self::Applied,
            // One that was cleaned up may leave a result that still waits.
            (Some(WorkspaceStatus::Adopted | WorkspaceStatus::CleanRemoved) | None, None) => {
                Self::ResultUnknown
            }
        }
    }
}

/// A sub-agent in one of the two lists of [`Agents`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Agent {
    /// What the host tells of it. The token counts of its progress are not
    /// known, although they are zero.
    pub node: NodeView,
    pub state: AgentState,
    pub work: AgentWork,
    /// How many of the agents above it are in the same list.
    pub indent: usize,
}

/// The sub-agents of the open session.
#[derive(Debug, Default)]
pub struct Agents {
    watched: bool,
    /// The attachment that was asked for them, and the request until its
    /// answer. The host sends them again whenever one changes.
    asked: Option<(u64, Option<Ticket>)>,
    error: Option<String>,
    working: Option<Vec<Agent>>,
    finished: Vec<Agent>,
    pub(crate) open: Option<Open>,
    /// The latest request to open or close a transcript, until its answer. The
    /// next one waits for that: the host follows what it is asked for last.
    turning: Option<Ticket>,
    /// Whether the host may still send the transcript of one that was closed.
    leftover: bool,
}

impl Agents {
    /// Those that work or need the user, and the ones above them, in the order
    /// they were started, each before those it started. `None` until the host
    /// sent them.
    pub fn working(&self) -> Option<&[Agent]> {
        self.working.as_deref()
    }

    /// The others, the last one to end first, each before those it started.
    /// The host leaves some out when there are very many.
    pub fn finished(&self) -> &[Agent] {
        &self.finished
    }

    /// Why the host did not send them.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn get(&self, id: &str) -> Option<&Agent> {
        let mut all = self.working.iter().flatten().chain(&self.finished);
        all.find(|agent| agent.node.agent_id == id)
    }

    /// The transcript of the sub-agent opened last.
    pub const fn open(&self) -> Option<&Open> {
        self.open.as_ref()
    }

    pub(crate) fn watch(&mut self) {
        self.watched = true;
        if self.error.take().is_some() {
            self.asked = None;
        }
    }

    pub(crate) fn show(&mut self, session: &str, agent: String, out: &mut Out) {
        self.watch();
        match &mut self.open {
            Some(open) if open.agent() == Some(&agent) => open.retry(),
            open => {
                *open = Some(Open::new(session.to_owned(), Some(agent)));
                out.changes.push(Change::Agent);
                self.leftover = false;
                self.follow_turn(out);
            }
        }
    }

    pub(crate) fn close(&mut self, out: &mut Out) {
        if self.open.take().is_some() {
            self.leftover = true;
            out.changes.push(Change::Agent);
        }
    }

    /// The connection is over, and with it what was asked on it.
    pub(crate) fn detach(&mut self) {
        self.asked = None;
        self.turning = None;
        self.leftover = false;
        if let Some(open) = &mut self.open {
            open.detach();
        }
    }

    /// Asks for what is missing, beside the live transcript of the root.
    pub(crate) fn follow(&mut self, root: &Open, out: &mut Out) {
        let Some(attachment) = root.live().map(|view| view.attachment) else {
            return;
        };
        if self.watched && self.asked.is_none_or(|(on, _)| on != attachment) {
            match intent_op(attachment, SessionIntent::RefreshTopologyTree) {
                Ok(op) => self.asked = Some((attachment, Some(out.request(op)))),
                Err(reason) => self.error = Some(reason),
            }
        }
        if self.turning.is_none() {
            if let Some(open) = &mut self.open {
                self.turning = open.attach_beside(root, out);
            } else if std::mem::take(&mut self.leftover) {
                let op = intent_op(attachment, SessionIntent::CloseAgentTranscript);
                self.turning = op.ok().map(|op| out.request(op));
            }
        }
        if let Some(open) = &mut self.open {
            open.pause(out);
        }
    }

    /// Takes the answer to a request of the list; whether `ticket` was for one.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Answer, NoAnswer>,
        out: &mut Out,
    ) -> bool {
        // Its transcript takes this one too.
        self.turning.take_if(|asked| *asked == ticket);
        let Some((_, asked)) = &mut self.asked else {
            return false;
        };
        if asked.take_if(|asked| *asked == ticket).is_none() {
            return false;
        }
        if let Err(reason) = answer {
            self.error = Some(reason.to_string());
            out.changes.push(Change::Agents);
        }
        true
    }

    /// Takes what the attachment of `root` says of the agents.
    pub(crate) fn event(&mut self, frame: &HostFrame, root: Option<&Open>, out: &mut Out) {
        let HostFrame::Draft(frame) = frame else {
            return;
        };
        let HostFrameV14::Event {
            attachment,
            observation,
            ..
        } = &**frame
        else {
            return;
        };
        let live = root.and_then(Open::live);
        if live.is_none_or(|view| view.attachment != *attachment) {
            return;
        }
        match &**observation {
            v14::Observation::Shared(observed) => {
                let SessionObservation::TopologyNavigatorSnapshot(tree) = &observed.as_inner().0
                else {
                    return;
                };
                self.arrange(tree.nodes.clone());
                self.error = None;
            }
            v14::Observation::Draft(ObservationV14::AgentActivity(all)) => {
                let mut any = false;
                for told in all {
                    let known = self.working.iter_mut().flatten().chain(&mut self.finished);
                    // One the list does not have is in a newer list to come.
                    if let Some(agent) = { known }.find(|agent| agent.node.agent_id == told.agent) {
                        agent.node.live_progress.clone_from(&told.progress);
                        agent.state = AgentState::of(&agent.node);
                        any = true;
                    }
                }
                if !any {
                    return;
                }
            }
            v14::Observation::Draft(_) => return,
        }
        out.changes.push(Change::Agents);
        self.follow_turn(out);
    }

    /// Tells the open transcript whether its agent works.
    fn follow_turn(&mut self, out: &mut Out) {
        let agent = self.open.as_ref().and_then(Open::agent);
        let node = agent.and_then(|id| self.get(id)).map(|agent| &agent.node);
        let runs =
            |node: &&NodeView| matches!(node.status, NodeStatus::Running | NodeStatus::Sealing);
        // A new task is a new attempt.
        let turn = node.filter(runs).map(|node| {
            let attempt = node.attempt_id.as_ref();
            attempt.unwrap_or(&node.agent_id).clone()
        });
        if let Some(open) = &mut self.open {
            open.follow_turn(turn, out);
        }
    }

    /// Takes the whole tree, in which each agent stands before those it
    /// started.
    fn arrange(&mut self, nodes: Vec<NodeView>) {
        let nodes: Vec<NodeView> = nodes
            .into_iter()
            .filter(|node| node.parent_agent_id.is_some())
            .collect();
        let states: Vec<_> = nodes.iter().map(AgentState::of).collect();
        let places: HashMap<_, _> = (nodes.iter().enumerate())
            .map(|(at, node)| (node.agent_id.as_str(), at))
            .collect();
        let parents: Vec<Option<usize>> = nodes
            .iter()
            .map(|node| places.get(node.parent_agent_id.as_deref()?).copied())
            .collect();
        // An agent stays with the working ones while one below it works.
        let mut works: Vec<_> = states.iter().map(|state| !state.finished()).collect();
        for at in (0..nodes.len()).rev() {
            if let Some(parent) = parents[at] {
                works[parent] |= works[at];
            }
        }
        let mut indents = vec![0; nodes.len()];
        let (mut working, mut finished) = (Vec::new(), Vec::<Vec<Agent>>::new());
        for (at, node) in nodes.into_iter().enumerate() {
            let above = parents[at].filter(|parent| works[*parent] == works[at]);
            indents[at] = above.map_or(0, |parent| indents[parent] + 1);
            let agent = Agent {
                work: AgentWork::of(&node),
                node,
                state: states[at],
                indent: indents[at],
            };
            match finished.last_mut() {
                _ if works[at] => working.push(agent),
                Some(family) if above.is_some() => family.push(agent),
                _ => finished.push(vec![agent]),
            }
        }
        finished.sort_by_key(|family| Reverse(family[0].node.ended_at_unix));
        self.working = Some(working);
        self.finished = finished.into_iter().flatten().collect();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
pub(crate) mod tests;
