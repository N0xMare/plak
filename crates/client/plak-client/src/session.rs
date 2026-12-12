//! Sessions over a [`Connection`]: the directory, a transcript view built
//! from snapshot pages and patches, prompts, and waiting for a turn to end.

use std::collections::BTreeMap;

use plakd_wire_types::SessionObservation;
use plakd_wire_types::intent::{Draft, DraftImage, SessionIntent};
use plakd_wire_types::observation::{QueueDrainState, QueueItem, TurnLifecycle, TurnPhase};
use plakd_wire_types::v14::{
    self, HistoryCursor, HostFrame, HostFrameV14, ObservationV14, OpV14, SessionRow,
    TranscriptStream,
};
use plakd_wire_types::views::TreeView;
use plakd_wire_types::views::transcript::{RowKey, TranscriptRow, TranscriptScope};
use plakd_wire_types::wire::{self, ClientDraftId, NodeAddress};
use serde::Serialize;
use tokio::time::Instant;

use crate::{Answer, Connection, Error, Result};

/// How long an attach may take to deliver its first page.
const ATTACH_WAIT: std::time::Duration = std::time::Duration::from_secs(45);
/// How many times one wait opens a new connection.
const RECONNECTS: u32 = 4;
/// How long the idle state may trail a turn's terminal lifecycle.
const SETTLE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// What an event frame observed, by attachment.
pub enum Seen<'a> {
    /// A common session observation.
    Session(&'a SessionObservation),
    /// Live assistant or reasoning text at a row.
    Stream(&'a TranscriptStream),
    /// A protocol 14 observation the client does not read.
    Other,
}

/// The attachment and observation of an event frame.
pub fn seen(frame: &HostFrame) -> Option<(u64, Seen<'_>)> {
    let HostFrame::Draft(draft) = frame else {
        return None;
    };
    let HostFrameV14::Event {
        attachment,
        observation,
        ..
    } = &**draft
    else {
        return None;
    };
    Some((
        *attachment,
        match &**observation {
            v14::Observation::Shared(shared) => Seen::Session(&shared.as_inner().0),
            v14::Observation::Draft(ObservationV14::TranscriptStream(stream)) => {
                Seen::Stream(stream)
            }
            v14::Observation::Draft(_) => Seen::Other,
        },
    ))
}

/// The attachment a frame ended, and why: `detached`, `moved` or
/// `resync_required`.
pub fn ended(frame: &HostFrame) -> Option<(u64, &'static str)> {
    let HostFrame::Shared(shared) = frame else {
        return None;
    };
    match shared.as_inner() {
        wire::HostFrame::Detached { attachment } => Some((*attachment, "detached")),
        wire::HostFrame::Moved { attachment, .. } => Some((*attachment, "moved")),
        wire::HostFrame::ResyncRequired { attachment } => Some((*attachment, "resync_required")),
        _ => None,
    }
}

/// Token counts of the latest turn, as the host reported them.
#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cached_input_tokens: u64,
}

/// One transcript row in a view.
#[derive(Clone, Debug)]
pub struct Row {
    pub key: RowKey,
    pub row: TranscriptRow,
    /// Body bytes the page omitted; read them with [`Connection::row_text`].
    pub truncated: Option<u64>,
}

/// One attachment's transcript and state, as its frames left them.
#[derive(Debug)]
pub struct View {
    pub attachment: u64,
    /// The node attached.
    pub node: NodeAddress,
    pub scope: TranscriptScope,
    rows: BTreeMap<RowKey, Row>,
    parts: Option<Vec<Row>>,
    pub has_older: bool,
    pub older_cursor: Option<HistoryCursor>,
    /// Whether a first page has been assembled.
    pub paged: bool,
    /// The latest `set_busy`.
    pub busy: Option<bool>,
    /// The latest queue snapshot.
    pub queue: Option<(Vec<QueueItem>, QueueDrainState)>,
    pub usage: Option<Usage>,
}

impl View {
    fn new(attachment: u64, node: NodeAddress) -> Self {
        Self {
            attachment,
            node,
            scope: TranscriptScope::Root,
            rows: BTreeMap::new(),
            parts: None,
            has_older: false,
            older_cursor: None,
            paged: false,
            busy: None,
            queue: None,
            usage: None,
        }
    }

    /// Applies one frame of this attachment; other frames are ignored.
    pub fn apply(&mut self, frame: &HostFrame) {
        if let HostFrame::Draft(draft) = frame
            && let HostFrameV14::Snapshot(page) = &**draft
        {
            if page.attachment != self.attachment {
                return;
            }
            // A child attachment pages its agent scope; the first part names it.
            if page.part == 0 {
                self.scope = page.scope.clone();
                self.parts = Some(Vec::new());
            } else if page.scope != self.scope {
                return;
            }
            if let Some(parts) = &mut self.parts {
                parts.extend(page.items.iter().map(|item| Row {
                    key: item.key,
                    row: item.row.0.clone(),
                    truncated: item.truncated_bytes,
                }));
            }
            if page.last
                && let Some(parts) = self.parts.take()
            {
                self.rows = parts.into_iter().map(|row| (row.key, row)).collect();
                self.has_older = page.has_older;
                self.older_cursor.clone_from(&page.older_cursor);
                self.paged = true;
            }
            return;
        }
        let Some((attachment, observed)) = seen(frame) else {
            return;
        };
        if attachment != self.attachment {
            return;
        }
        match observed {
            Seen::Session(SessionObservation::TranscriptPatch(patch))
                if patch.scope == self.scope =>
            {
                for key in &patch.deletes {
                    self.rows.remove(key);
                }
                for item in &patch.upserts {
                    self.rows.insert(
                        item.key,
                        Row {
                            key: item.key,
                            row: item.row.clone(),
                            truncated: None,
                        },
                    );
                }
            }
            Seen::Stream(stream) => self.append(stream),
            Seen::Session(SessionObservation::SetBusy(busy)) => self.busy = Some(*busy),
            Seen::Session(SessionObservation::QueueSnapshot { items, drain }) => {
                self.queue = Some((items.clone(), *drain));
            }
            Seen::Session(SessionObservation::TurnUsage {
                input_tokens,
                output_tokens,
                reasoning_tokens,
                cached_input_tokens,
                ..
            }) => {
                self.usage = Some(Usage {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    reasoning_tokens: *reasoning_tokens,
                    cached_input_tokens: *cached_input_tokens,
                });
            }
            _ => {}
        }
    }

    /// Live text: only the suffix past the bytes already held is appended.
    fn append(&mut self, stream: &TranscriptStream) {
        let Some(row) = self.rows.get_mut(&stream.row) else {
            return;
        };
        let text = match &mut row.row {
            TranscriptRow::Assistant { text } => text,
            TranscriptRow::Thinking(thinking) => &mut thinking.text,
            _ => return,
        };
        let have = text.len() as u64;
        if stream.offset <= have && stream.end > have {
            let skip = usize::try_from(have - stream.offset).unwrap_or(usize::MAX);
            if let Some(suffix) = stream.text.get(skip..) {
                text.push_str(suffix);
            }
        }
    }

    /// Every row, in transcript order.
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.rows.values()
    }

    /// The rows of the last turn: from its user row to the end.
    pub fn last_turn(&self) -> Vec<&Row> {
        let rows: Vec<&Row> = self.rows.values().collect();
        let start = rows
            .iter()
            .rposition(|row| matches!(row.row, TranscriptRow::User { .. }))
            .unwrap_or(0);
        rows[start..].to_vec()
    }

    /// The rows of the turn the prompt `text` started: from the last user
    /// row with that text, else the last user row, to the end.
    pub fn turn_of(&self, text: &str) -> Vec<&Row> {
        let rows: Vec<&Row> = self.rows.values().collect();
        let start = rows
            .iter()
            .rposition(|row| matches!(&row.row, TranscriptRow::User { text: sent, .. } if sent.trim() == text.trim()));
        match start {
            Some(start) => rows[start..].to_vec(),
            None => self.last_turn().into_iter().collect(),
        }
    }
}

/// The last assistant prose of `rows`.
pub fn final_text(rows: &[&Row]) -> Option<String> {
    rows.iter().rev().find_map(|row| match &row.row {
        TranscriptRow::Assistant { text } => Some(text.clone()),
        _ => None,
    })
}

/// How a draft enters the session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// Start a turn.
    Prompt,
    /// Queue a follow-up behind the running turn.
    FollowUp,
    /// Steer the running turn.
    Steer,
}

/// What a wait waits for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Until {
    /// The terminal lifecycle of the first turn admitted after the wait began.
    Turn,
    /// The session going idle after it was seen busy.
    Idle,
}

/// How a wait ended.
#[derive(Clone, Debug)]
pub struct End {
    /// The terminal lifecycle seen, if one was.
    pub lifecycle: Option<TurnLifecycle>,
    /// Whether the connection dropped and the client attached again; a
    /// terminal lost with the connection is not inferred.
    pub reconnected: bool,
}

impl End {
    /// The terminal phase, if a lifecycle was seen.
    pub fn phase(&self) -> Option<TurnPhase> {
        self.lifecycle.as_ref().map(|lifecycle| lifecycle.phase)
    }
}

/// The settings of a new session.
#[derive(Clone, Debug)]
pub struct NewSession {
    pub request_id: String,
    pub runner: wire::RunnerLabel,
    pub workspace: String,
    pub profile: Option<String>,
    pub template: Option<String>,
    pub model: Option<wire::CreationModel>,
    pub accounts: Vec<wire::AccountChoice>,
}

impl Connection {
    /// The session directory, most recently active first.
    pub async fn sessions(&mut self, include_archived: bool) -> Result<Vec<SessionRow>> {
        match self
            .call(wire::Op::ListSessions {
                workspace: None,
                runner: None,
                include_archived,
            })
            .await?
        {
            Answer::V14(v14::AnswerV14::Sessions { rows }) => Ok(rows),
            other => Err(unexpected("list_sessions", &other)),
        }
    }

    /// The session `arg` names: a full ID, a unique prefix of one, or
    /// `@last` for the most recently active unarchived session. The
    /// directory has one-second resolution; a tie goes to the later created.
    pub async fn resolve(&mut self, arg: &str) -> Result<SessionRow> {
        if arg == "@last" {
            return self
                .sessions(false)
                .await?
                .into_iter()
                .max_by_key(|row| (row.updated_at, row.created_at))
                .ok_or_else(|| Error::Config("there is no session; try: plak run PROMPT".into()));
        }
        let mut matches: Vec<SessionRow> = self
            .sessions(true)
            .await?
            .into_iter()
            .filter(|row| row.session.starts_with(arg))
            .collect();
        if let Some(exact) = matches.iter().position(|row| row.session == arg) {
            return Ok(matches.swap_remove(exact));
        }
        match matches.len() {
            1 => Ok(matches.remove(0)),
            0 => Err(Error::Config(format!(
                "no session matches {arg}; try: plak ls --all"
            ))),
            n => Err(Error::Config(format!(
                "{n} sessions match {arg}; give more of the ID"
            ))),
        }
    }

    /// The machines, profiles, templates and accounts a new session can use.
    pub async fn options(&mut self) -> Result<v14::SessionOptions> {
        match self
            .call(wire::Op::SessionOptions { workspace: None })
            .await?
        {
            Answer::V14(v14::AnswerV14::Options { options }) => Ok(*options),
            other => Err(unexpected("session_options", &other)),
        }
    }

    /// The paired runner `name` (or alias) as `session_options` names it.
    pub async fn runner(&mut self, name: &str) -> Result<wire::RunnerLabel> {
        self.options()
            .await?
            .runners
            .into_iter()
            .find(|row| {
                row.runner.name == name
                    || row.runner.runner_id == name
                    || row.aliases.iter().any(|alias| alias == name)
            })
            .map(|row| row.runner)
            .ok_or_else(|| {
                Error::Config(format!(
                    "no paired machine named {name}; try: plak machines"
                ))
            })
    }

    /// Creates a session; a repeat with the same request ID answers the
    /// session it created. Returns its ID and root node.
    pub async fn create(&mut self, new: NewSession) -> Result<(String, NodeAddress)> {
        match self
            .call(wire::Op::NewSession {
                runner: new.runner,
                workspace: new.workspace,
                profile: new.profile,
                template: new.template,
                model: new.model,
                request_id: new.request_id,
                accounts: new.accounts,
            })
            .await?
        {
            Answer::Wire(wire::Answer::Created { session, node, .. }) => Ok((session, node)),
            other => Err(unexpected("new_session", &other)),
        }
    }

    /// Attaches `node` and waits for its first page and busy state.
    pub async fn attach(&mut self, node: &NodeAddress) -> Result<View> {
        let attachment = match self
            .request(v14::Op::Draft(OpV14::Attach {
                node: node.clone(),
                retained: None,
            }))
            .await?
        {
            Answer::V14(v14::AnswerV14::Attached { attachment, .. }) => attachment,
            other => return Err(unexpected("attach", &other)),
        };
        let mut view = View::new(attachment, node.clone());
        let deadline = Instant::now() + ATTACH_WAIT;
        while !view.paged || view.busy.is_none() {
            let frame = self.until(deadline, "the first page").await?;
            check_ended(&view, &frame)?;
            view.apply(&frame);
        }
        Ok(view)
    }

    /// Sends an intent on the view's attachment and waits for its answer.
    pub async fn intent(
        &mut self,
        view: &mut View,
        intent: SessionIntent,
        client_id: Option<ClientDraftId>,
        blobs: Vec<String>,
    ) -> Result<Answer> {
        let id = self
            .send_request(crate::wire::op(wire::Op::Intent {
                attachment: view.attachment,
                intent,
                client_id,
                blobs,
            })?)
            .await?;
        self.answer(id).await
    }

    /// Submits a draft once. A lost answer is never retried: the caller
    /// attaches again and reads what the transcript shows.
    pub async fn submit(
        &mut self,
        view: &mut View,
        mode: Mode,
        text: String,
        mut images: Vec<DraftImage>,
    ) -> Result<()> {
        let client_id = ClientDraftId::new();
        let mut intent = match mode {
            Mode::Prompt => SessionIntent::Prompt(Draft::new(text, std::mem::take(&mut images))),
            Mode::FollowUp => {
                SessionIntent::FollowUp(Draft::new(text, std::mem::take(&mut images)))
            }
            Mode::Steer => SessionIntent::Steer(Draft::new(text, std::mem::take(&mut images))),
        };
        let taken = wire::take_images(&mut intent, &client_id.to_string());
        for chunk in taken.chunks {
            self.send_blob(chunk).await?;
        }
        match self
            .intent(view, intent, Some(client_id), taken.ids)
            .await?
        {
            Answer::Wire(wire::Answer::Accepted { .. }) => Ok(()),
            other => Err(unexpected("intent", &other)),
        }
    }

    /// Reads frames into `view` until the wait ends or `deadline` passes.
    /// `progress` sees the view after each frame.
    pub async fn wait(
        &mut self,
        view: &mut View,
        until: Until,
        deadline: Option<Instant>,
        progress: &mut dyn FnMut(&View),
    ) -> Result<End> {
        let mut turn: Option<String> = None;
        let mut terminal: Option<TurnLifecycle> = None;
        let mut worked = view.busy == Some(true);
        let mut settle: Option<Instant> = None;
        loop {
            if let Some(lifecycle) = &terminal
                && (view.busy == Some(false) || settle.is_some_and(|at| Instant::now() >= at))
            {
                return Ok(End {
                    lifecycle: Some(lifecycle.clone()),
                    reconnected: false,
                });
            }
            let limit = match (deadline, settle) {
                (Some(deadline), Some(settle)) => Some(deadline.min(settle)),
                (deadline, settle) => deadline.or(settle),
            };
            let frame = match limit {
                Some(limit) => match self.until(limit, "the turn").await {
                    Err(Error::Timeout(_)) if settle.is_some_and(|at| Instant::now() >= at) => {
                        continue;
                    }
                    other => other?,
                },
                None => self.next().await?,
            };
            check_ended(view, &frame)?;
            view.apply(&frame);
            progress(view);
            let Some((attachment, Seen::Session(observed))) = seen(&frame) else {
                continue;
            };
            if attachment != view.attachment {
                continue;
            }
            match observed {
                SessionObservation::TurnLifecycle(lifecycle)
                    if lifecycle.phase == TurnPhase::Admitted =>
                {
                    worked = true;
                    turn.get_or_insert_with(|| lifecycle.turn_id.clone());
                }
                SessionObservation::TurnLifecycle(lifecycle) => {
                    worked = true;
                    let ours = turn.as_ref().is_none_or(|turn| *turn == lifecycle.turn_id);
                    if until == Until::Turn && ours {
                        terminal = Some(lifecycle.clone());
                        settle = Some(Instant::now() + SETTLE_WAIT);
                        // Busy may already read false from before the turn.
                        view.busy = None;
                    } else if until == Until::Idle {
                        terminal = Some(lifecycle.clone());
                    }
                }
                SessionObservation::SetBusy(true) => worked = true,
                SessionObservation::SetBusy(false) if until == Until::Idle && worked => {
                    return Ok(End {
                        lifecycle: terminal,
                        reconnected: false,
                    });
                }
                _ => {}
            }
        }
    }

    /// [`Connection::wait`] that survives a dropped connection: it opens a
    /// new one, attaches the node again and keeps waiting while the session
    /// is busy. Nothing is resent; an idle session after a reconnect ends the
    /// wait with no terminal.
    pub async fn follow(
        &mut self,
        view: &mut View,
        until: Until,
        deadline: Option<Instant>,
        progress: &mut dyn FnMut(&View),
    ) -> Result<End> {
        let mut reconnected = false;
        loop {
            match self.wait(view, until, deadline, progress).await {
                Ok(mut end) => {
                    end.reconnected = reconnected;
                    return Ok(end);
                }
                Err(Error::Closed(_)) if !reconnected || self.reconnects < RECONNECTS => {}
                Err(error) => return Err(error),
            }
            reconnected = true;
            *view = self.reattach(&view.node.clone()).await?;
            progress(view);
            if view.busy == Some(false) {
                return Ok(End {
                    lifecycle: None,
                    reconnected,
                });
            }
        }
    }

    /// Opens a new connection to the same host and attaches `node`, trying
    /// a few times with a growing pause.
    async fn reattach(&mut self, node: &NodeAddress) -> Result<View> {
        let (host, binary_id) = (self.host().clone(), self.binary_id().to_owned());
        let mut reconnects = self.reconnects;
        let mut pause = std::time::Duration::from_secs(1);
        loop {
            reconnects += 1;
            let attempt = match Connection::open(&host, &binary_id).await {
                Ok(connection) => {
                    *self = connection;
                    self.reconnects = reconnects;
                    self.attach(node).await
                }
                Err(error) => Err(error),
            };
            match attempt {
                Err(Error::Closed(_) | Error::Connect { .. }) if reconnects < RECONNECTS => {
                    tokio::time::sleep(pause).await;
                    pause *= 2;
                }
                other => return other,
            }
        }
    }

    async fn until(&mut self, deadline: Instant, what: &'static str) -> Result<HostFrame> {
        tokio::time::timeout_at(deadline, self.next())
            .await
            .map_err(|_| Error::Timeout(what))?
    }

    /// Prepends older pages until `enough` holds or none is left.
    pub async fn older(&mut self, view: &mut View, enough: &dyn Fn(&View) -> bool) -> Result<()> {
        while view.has_older && !enough(view) {
            let Some(cursor) = view.older_cursor.clone() else {
                break;
            };
            let id = self
                .send_request(v14::Op::Draft(OpV14::OlderHistory {
                    attachment: view.attachment,
                    cursor,
                }))
                .await?;
            match self.answer(id).await? {
                Answer::V14(v14::AnswerV14::HistoryStarted) => {}
                other => return Err(unexpected("older_history", &other)),
            }
            let deadline = Instant::now() + ATTACH_WAIT;
            let mut items = Vec::new();
            loop {
                let frame = self.until(deadline, "an older page").await?;
                if let HostFrame::Draft(draft) = &frame
                    && let HostFrameV14::HistoryPage {
                        id: page_id,
                        last,
                        items: page,
                        has_older,
                        older_cursor,
                        ..
                    } = &**draft
                    && *page_id == id
                {
                    items.extend(page.iter().map(|item| Row {
                        key: item.key,
                        row: item.row.0.clone(),
                        truncated: item.truncated_bytes,
                    }));
                    if *last {
                        view.has_older = *has_older;
                        view.older_cursor.clone_from(older_cursor);
                        break;
                    }
                    continue;
                }
                check_ended(view, &frame)?;
                view.apply(&frame);
            }
            for row in items {
                view.rows.entry(row.key).or_insert(row);
            }
        }
        Ok(())
    }

    /// The whole body of a row the page truncated, read slice by slice.
    pub async fn row_text(&mut self, view: &View, key: RowKey) -> Result<String> {
        let mut text = String::new();
        let mut offset = 0;
        loop {
            match self
                .request(v14::Op::Draft(OpV14::ReadTranscriptRow {
                    attachment: view.attachment,
                    row: key,
                    offset,
                }))
                .await?
            {
                Answer::V14(v14::AnswerV14::TranscriptRow {
                    text: slice,
                    end,
                    last,
                    ..
                }) => {
                    text.push_str(&slice);
                    if last || end <= offset {
                        return Ok(text);
                    }
                    offset = end;
                }
                other => return Err(unexpected("read_transcript_row", &other)),
            }
        }
    }

    /// Reads frames until `pick` returns a value for an observation on the
    /// view's attachment, or `deadline` passes.
    pub async fn observe<T>(
        &mut self,
        view: &mut View,
        deadline: Instant,
        what: &'static str,
        pick: &mut dyn FnMut(&SessionObservation) -> Option<T>,
    ) -> Result<T> {
        loop {
            let frame = self.until(deadline, what).await?;
            check_ended(view, &frame)?;
            view.apply(&frame);
            if let Some((attachment, Seen::Session(observed))) = seen(&frame)
                && attachment == view.attachment
                && let Some(value) = pick(observed)
            {
                return Ok(value);
            }
        }
    }
}

impl Connection {
    /// Sends a control intent that answers `accepted` or `stopped`.
    pub async fn control(&mut self, view: &mut View, intent: SessionIntent) -> Result<()> {
        match self
            .intent(view, intent, Some(ClientDraftId::new()), Vec::new())
            .await?
        {
            Answer::Wire(wire::Answer::Accepted { .. } | wire::Answer::Stopped { .. }) => Ok(()),
            other => Err(unexpected("intent", &other)),
        }
    }

    /// Forks the idle root into a new session; returns its root node.
    pub async fn fork(&mut self, view: &mut View, account: Option<String>) -> Result<NodeAddress> {
        let intent = SessionIntent::ForkSession {
            account,
            compact: false,
        };
        match self
            .intent(view, intent, Some(ClientDraftId::new()), Vec::new())
            .await?
        {
            Answer::Wire(wire::Answer::Moved { node }) => Ok(node),
            other => Err(unexpected("fork", &other)),
        }
    }

    /// The session's agent tree, read fresh.
    pub async fn topology(&mut self, view: &mut View) -> Result<TreeView> {
        self.control(view, SessionIntent::RefreshTopologyTree)
            .await?;
        let deadline = Instant::now() + ATTACH_WAIT;
        self.observe(
            view,
            deadline,
            "the agent tree",
            &mut |observed| match observed {
                SessionObservation::TopologyNavigatorSnapshot(tree) => Some(Ok(tree.clone())),
                SessionObservation::TopologyNavigatorUnavailable { reason } => Some(Err(
                    Error::Protocol(format!("the agent tree is unavailable: {reason}")),
                )),
                _ => None,
            },
        )
        .await?
    }

    /// Applies a queue edit to item `id`; returns whether the host applied
    /// it. A stale revision is refused, not applied.
    pub async fn edit_queue(
        &mut self,
        view: &mut View,
        intent: SessionIntent,
        id: &str,
    ) -> Result<bool> {
        self.control(view, intent).await?;
        let deadline = Instant::now() + ATTACH_WAIT;
        self.observe(
            view,
            deadline,
            "the queue verdict",
            &mut |observed| match observed {
                SessionObservation::QueueEditApplied { id: edited } if edited == id => Some(true),
                SessionObservation::QueueEditRefused { id: edited } if edited == id => Some(false),
                _ => None,
            },
        )
        .await
    }
}

fn check_ended(view: &View, frame: &HostFrame) -> Result<()> {
    match ended(frame) {
        Some((attachment, why)) if attachment == view.attachment => {
            Err(Error::Closed(format!("the attachment ended: {why}")))
        }
        _ => Ok(()),
    }
}

fn unexpected(operation: &str, answer: &Answer) -> Error {
    Error::Protocol(format!("unexpected answer to {operation}: {answer:?}"))
}

#[cfg(test)]
mod tests {
    use plakd_wire_types::observation::ObservationClass;
    use plakd_wire_types::views::transcript::Lane;
    use plakd_wire_types::wire::FramedTranscriptRow;

    use super::*;

    fn key(anchor: u64) -> RowKey {
        RowKey::new(anchor, Lane::Runtime, 0)
    }

    fn page(attachment: u64, part: u32, last: bool, rows: &[(u64, &str)]) -> HostFrame {
        HostFrame::Draft(Box::new(HostFrameV14::Snapshot(v14::Baseline {
            attachment,
            scope: TranscriptScope::Root,
            revision: v14::RetainedRevision {
                host_generation: 1,
                revision: 1,
                token: "token".into(),
            },
            part,
            last,
            items: rows
                .iter()
                .map(|(anchor, text)| v14::PageItem {
                    key: key(*anchor),
                    row: FramedTranscriptRow(TranscriptRow::Assistant {
                        text: (*text).into(),
                    }),
                    truncated_bytes: None,
                })
                .collect(),
            has_older: false,
            older_rows: 0,
            older_bytes: 0,
            older_cursor: None,
            live_rows: Vec::new(),
        })))
    }

    fn stream(anchor: u64, offset: u64, text: &str) -> HostFrame {
        HostFrame::Draft(Box::new(HostFrameV14::Event {
            attachment: 1,
            seq: 1,
            class: ObservationClass::State,
            observation: Box::new(v14::Observation::Draft(ObservationV14::TranscriptStream(
                TranscriptStream {
                    row: key(anchor),
                    offset,
                    end: offset + text.len() as u64,
                    text: text.into(),
                },
            ))),
            client_id: None,
            blobs: Vec::new(),
        }))
    }

    fn texts(view: &View) -> Vec<String> {
        view.rows()
            .map(|row| match &row.row {
                TranscriptRow::Assistant { text } => text.clone(),
                other => panic!("unexpected row {other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_baseline_replaces_the_rows_only_with_its_last_part() {
        let mut view = View::new(
            1,
            NodeAddress {
                tree_id: "t".into(),
                agent_id: "t".into(),
            },
        );
        view.apply(&page(1, 0, false, &[(1, "one")]));
        assert!(!view.paged && texts(&view).is_empty());
        // Another attachment's page is not this view's.
        view.apply(&page(2, 1, true, &[(9, "other")]));
        assert!(!view.paged);
        view.apply(&page(1, 1, true, &[(2, "two")]));
        assert!(view.paged);
        assert_eq!(texts(&view), ["one", "two"]);
        // A later single-part baseline replaces every row.
        view.apply(&page(1, 0, true, &[(3, "three")]));
        assert_eq!(texts(&view), ["three"]);
    }

    #[test]
    fn live_text_appends_only_the_unseen_suffix() {
        let mut view = View::new(
            1,
            NodeAddress {
                tree_id: "t".into(),
                agent_id: "t".into(),
            },
        );
        view.apply(&page(1, 0, true, &[(1, "hel")]));
        view.apply(&stream(1, 0, "hello"));
        assert_eq!(texts(&view), ["hello"]);
        // A repeat, and a delta past a gap, add nothing.
        view.apply(&stream(1, 3, "lo"));
        view.apply(&stream(1, 7, "x"));
        assert_eq!(texts(&view), ["hello"]);
        view.apply(&stream(1, 5, " world"));
        assert_eq!(texts(&view), ["hello world"]);
    }
}
