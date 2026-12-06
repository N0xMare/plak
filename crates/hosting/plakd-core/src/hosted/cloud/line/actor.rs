//! The hosted session actor: drives one line's facade session from the
//! committed line state. In-memory handles are caches; every durable step
//! is recorded before the next one, so a reset resumes from storage.
//!
//! A start is keyed by the tree's stable command ID, so a resumed actor
//! re-issues it and receives the original admission. A reset after the paid
//! fence is settled by the next open under spec 01 §5.5 and never
//! redispatched. Each admitted turn's single terminal reaches the tree in
//! the committed feed.

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::{Pin, pin};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::{Either, select};
use plakous::agent::{
    Agent, AgentBuilder, AgentErrorKind, AgentEventKind, CommandAckDisposition, CommandId,
    TurnCommand, TurnControl, TurnEvents, TurnResultOutcome,
};
use plakous::construction::AgentBuilderSessionExt as _;
use plakous::model::{ModelEvent, TurnId};
use plakous::sessions::feed::{
    FeedCursor, FeedPage, FeedPageRequest, FeedSeq, FeedTerminalOutcome, FeedTerminalRequest,
};
use plakous::sessions::{
    AgentSessions, CreateSessionOutcome, OpenSessionOutcome, OpenSessionRequest, OpenedSession,
    SessionLocator, SessionOperationId, SessionRuntimeBinding,
};
use serde_json::json;

use super::{ActiveTurn, AlarmWork, FIRST_RETRY_MS, LINE_REVISION, LineBinding, LineState, Phase};
use crate::hosted::cloud::sql::Database;
use crate::hosted::cloud::tree::{HistorySeed, LineDeltas, TreeProjection};
use crate::hosted::cloud::{
    Acknowledgement, Delivery, Envelope, Error, Object, ObjectTransaction, Result, Stream,
};
use crate::hosted::sessions::projector::{ReadCache, load_reads};

/// A boxed local future; hosted objects run on one thread.
pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
/// A platform failure.
pub type HostError = Box<dyn std::error::Error>;

/// A point at which a test harness may reset the object.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LineCut {
    /// The turn is admitted and the session is open; the start is not issued.
    BeforeStart,
    /// The provider stream has delivered output: the paid fence is behind.
    Streaming,
    /// The runtime committed the terminal; the line has not settled it.
    BeforeSettle,
}

/// Platform services for one line object.
pub trait LineHost {
    /// The object's SQL database.
    type Database: Database;

    /// The object's database.
    fn database(&self) -> &Self::Database;

    /// Wall time in Unix milliseconds.
    fn now_ms(&self) -> i64;

    /// Builds the line's agent over the gateway-custodied model route.
    fn configure<'a>(
        &'a self,
        binding: &'a LineBinding,
    ) -> LocalFuture<'a, std::result::Result<AgentBuilder, HostError>>;

    /// Creates a seeded fork or rebind: fetches the recorded source line's
    /// export at its head, admits it only if it matches `seed`, and creates
    /// the session under `operation` from that history. The returned
    /// store replaces the line's: seeding re-admits the session store.
    fn seed<'a>(
        &'a self,
        seed: &'a HistorySeed,
        operation: &'a str,
        builder: AgentBuilder,
    ) -> LocalFuture<'a, std::result::Result<(AgentSessions, OpenedSession), HostError>>;

    /// Delivers one committed outbox batch by RPC.
    fn deliver<'a>(
        &'a self,
        dst: &'a str,
        batch: &'a [Envelope],
        ack: i64,
    ) -> LocalFuture<'a, std::result::Result<Vec<Delivery>, HostError>>;

    /// Sends latest-wins live deltas; loss is repaired by the committed feed.
    fn live(&self, deltas: &LineDeltas);

    /// Programs or clears the object's single alarm.
    fn alarm(&self, at: Option<i64>);

    /// Reports a redacted failure.
    fn report(&self, message: &str);

    /// Resolves unless a harness reset was armed at this cut; then it never
    /// resolves and the platform resets the object.
    fn cut(&self, cut: LineCut) -> LocalFuture<'_, ()>;
}

/// Bytes of live text that force a batch.
const LIVE_BATCH_BYTES: usize = 2048;
/// Milliseconds after which buffered live text is sent with the next delta.
const LIVE_BATCH_MS: i64 = 100;
/// Outbox frames per delivery.
const OUTBOX_BATCH: u32 = 32;
/// Feed records read per page, one facts message each.
const FEED_PAGE: usize = super::FACTS_RECORDS;

/// One line object's actor for one admitted generation.
pub struct LineActor<H: LineHost> {
    host: H,
    object: Object,
    sessions: RefCell<Rc<AgentSessions>>,
    session: RefCell<Option<OpenedSession>>,
    running: RefCell<Option<(String, TurnControl)>>,
    driving: Cell<bool>,
    again: Cell<bool>,
    flushing: Cell<bool>,
    flush_again: Cell<bool>,
    opens: Cell<u32>,
    live_revision: Cell<u64>,
    live_pending: RefCell<Vec<u8>>,
}

enum Step {
    Idle,
    Progress,
}

fn failure(error: impl std::fmt::Display) -> Error {
    Error::Operation(error.to_string().into())
}

// A function path cannot name the transaction's higher-ranked lifetime.
#[expect(
    clippy::redundant_closure,
    reason = "higher-ranked transaction lifetime"
)]
impl<H: LineHost> LineActor<H> {
    /// Composes the actor over an admitted object and its session store.
    #[must_use]
    pub fn new(host: H, object: Object, sessions: AgentSessions) -> Self {
        Self {
            host,
            object,
            sessions: RefCell::new(Rc::new(sessions)),
            session: RefCell::new(None),
            running: RefCell::new(None),
            driving: Cell::new(false),
            again: Cell::new(false),
            flushing: Cell::new(false),
            flush_again: Cell::new(false),
            opens: Cell::new(0),
            live_revision: Cell::new(0),
            live_pending: RefCell::new(Vec::new()),
        }
    }

    /// The platform services.
    pub const fn host(&self) -> &H {
        &self.host
    }

    /// The admitted object.
    pub const fn object(&self) -> &Object {
        &self.object
    }

    /// The line's session store.
    pub fn sessions(&self) -> Rc<AgentSessions> {
        self.sessions.borrow().clone()
    }

    fn transaction<T>(
        &self,
        operation: impl FnOnce(&ObjectTransaction<'_, <H::Database as Database>::Tx<'_>>) -> Result<T>,
    ) -> Result<T> {
        let (value, alarm) = self.host.database().transaction(|tx| {
            let protocol = self.object.bind(tx)?;
            let value = operation(&protocol)?;
            Ok::<_, Error>((value, protocol.next_alarm()?))
        })?;
        self.host.alarm(alarm);
        Ok(value)
    }

    /// The committed line state.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub fn state(&self) -> Result<Option<LineState>> {
        self.transaction(|protocol| super::state(protocol))
    }

    /// Applies one tree command exactly once.
    ///
    /// # Errors
    /// Returns an error if the frame is invalid or SQL fails; the sequence
    /// stays pending.
    pub fn receive(&self, envelope: &Envelope, ack: i64) -> Result<Delivery> {
        let now = self.host.now_ms();
        self.transaction(|protocol| super::receive(protocol, envelope, ack, now))
    }

    /// Prunes receipts the tree acknowledged.
    ///
    /// # Errors
    /// Returns an error if the watermark is ahead of applied state.
    pub fn prune(&self, src: &str, ack: i64) -> Result<()> {
        self.transaction(|protocol| protocol.prune_receipts(src, ack))
    }

    /// Claims the timers due at an alarm.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub fn take_alarm(&self) -> Result<AlarmWork> {
        let now = self.host.now_ms();
        self.transaction(|protocol| super::take_due(protocol, now))
    }

    /// The running turn's control when its cancellation was requested and
    /// not yet sent. The platform spawns the cancel.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub fn interrupt_target(&self) -> Result<Option<TurnControl>> {
        let Some(ActiveTurn {
            command,
            interrupt: true,
            ..
        }) = self.state()?.and_then(|state| state.turn)
        else {
            return Ok(None);
        };
        Ok(self
            .running
            .borrow()
            .as_ref()
            .filter(|(running, control)| *running == command && !control.is_cancelled())
            .map(|(_, control)| control.clone()))
    }

    /// Runs committed work until the line is idle or waiting. Concurrent
    /// calls coalesce into the running one.
    pub async fn drive(&self) {
        if self.driving.replace(true) {
            self.again.set(true);
            return;
        }
        loop {
            self.again.set(false);
            match self.step().await {
                Ok(Step::Progress) => {
                    self.flush().await;
                    continue;
                }
                Ok(Step::Idle) => {}
                Err(error) => {
                    self.host.report(&format!("line drive: {error}"));
                    self.session.borrow_mut().take();
                }
            }
            self.flush().await;
            if !self.again.get() {
                break;
            }
        }
        self.driving.set(false);
    }

    async fn step(&self) -> Result<Step> {
        let Some(state) = self.state()? else {
            return Ok(Step::Idle);
        };
        match state.phase {
            Phase::Closed => Ok(Step::Idle),
            _ if !state.created || state.turn.is_some() => {
                let agent = self.ensure_session(&state).await?;
                match self.state()?.and_then(|state| state.turn) {
                    Some(turn) => self.run_turn(&state, &agent, turn).await,
                    None => Ok(Step::Progress),
                }
            }
            Phase::Closing => self.close().await,
            Phase::Open => Ok(Step::Idle),
        }
    }

    async fn ensure_session(&self, state: &LineState) -> Result<Agent> {
        if let Some(session) = self.session.borrow().as_ref() {
            return Ok(session.agent().clone());
        }
        let create = SessionOperationId::new(state.operation.as_str()).map_err(failure)?;
        let builder = self
            .host
            .configure(&state.binding)
            .await
            .map_err(|error| failure(format!("configure: {error}")))?;
        let created = state.created
            || self
                .sessions()
                .accepted_create(&create)
                .await
                .map_err(failure)?
                .is_some();
        let session = if created {
            self.transaction(|protocol| super::record_created(protocol))?;
            self.publish_feed().await?;
            let head = self.state()?.map_or(state.head, |state| state.head);
            self.open(head, builder).await?
        } else if let Some(seed) = &state.seed {
            let (sessions, session) = self
                .host
                .seed(seed, &state.operation, builder)
                .await
                .map_err(|error| failure(format!("seed: {error}")))?;
            *self.sessions.borrow_mut() = Rc::new(sessions);
            self.transaction(|protocol| super::record_created(protocol))?;
            session
        } else {
            let CreateSessionOutcome::Created { session, .. } = builder
                .create_session(&self.sessions(), create)
                .await
                .map_err(failure)?
            else {
                return Err(Error::Protocol("line session create did not attach"));
            };
            self.transaction(|protocol| super::record_created(protocol))?;
            session
        };
        let agent = session.agent().clone();
        *self.session.borrow_mut() = Some(session);
        self.publish_feed().await?;
        Ok(agent)
    }

    async fn open(&self, head: SessionLocator, builder: AgentBuilder) -> Result<OpenedSession> {
        let attempt = self.opens.get() + 1;
        self.opens.set(attempt);
        let operation = SessionOperationId::new(format!(
            "{}:open:{}:{attempt}",
            self.object.id(),
            self.object.generation()
        ))
        .map_err(failure)?;
        let outcome = self
            .sessions()
            .open(OpenSessionRequest::new(
                operation,
                head,
                SessionRuntimeBinding::new(builder),
            ))
            .await
            .map_err(failure)?;
        match outcome {
            OpenSessionOutcome::Opened { session, .. }
            | OpenSessionOutcome::RestoredWorking { session, .. } => Ok(session),
            _ => Err(Error::Protocol("line session requires operator recovery")),
        }
    }

    /// Publishes committed feed records the tree has not been sent.
    async fn publish_feed(&self) -> Result<()> {
        let Some(state) = self.state()? else {
            return Ok(());
        };
        let mut seq = state.feed_seq;
        let page_size = NonZeroUsize::new(FEED_PAGE).ok_or(Error::Protocol("zero feed page"))?;
        loop {
            let mut request = FeedPageRequest::after(FeedCursor::new(
                state.genesis.session_id(),
                FeedSeq::new(seq),
            ));
            request.max_records = page_size;
            let page = self.sessions().feed_page(request).await.map_err(failure)?;
            let FeedPage::Records { records, .. } = page else {
                // The tree repairs a retention gap from a snapshot.
                return Err(Error::Protocol("line feed fell behind retention"));
            };
            let Some(last) = records.last() else {
                return Ok(());
            };
            seq = last.header().seq.get();
            let mut reads = ReadCache::default();
            load_reads(
                &self.sessions(),
                state.genesis.session_id(),
                records.iter().flat_map(super::reads_for),
                &mut reads,
            )
            .await
            .map_err(failure)?;
            let now = self.host.now_ms();
            self.transaction(|protocol| super::publish_feed(protocol, &records, &reads, now))?;
        }
    }

    async fn run_turn(&self, state: &LineState, agent: &Agent, turn: ActiveTurn) -> Result<Step> {
        self.host.cut(LineCut::BeforeStart).await;
        let command_id = CommandId::new(turn.command.as_str()).map_err(failure)?;
        let submission = match agent
            .command(TurnCommand::Start {
                command_id,
                input: turn.text.as_str().into(),
            })
            .await
        {
            Ok(submission) => submission,
            Err(error) if error.kind() == plakous::agent::ControlErrorKind::Backpressure => {
                return Err(failure(error));
            }
            // The runtime recorded the refusal in the feed.
            Err(_) => return self.settle(&turn.command, None).await,
        };
        let ack = submission.acknowledgement().clone();
        let turn_id = match (ack.disposition(), ack.turn_id()) {
            (CommandAckDisposition::Rejected, _) | (_, None) => {
                return self.settle(&turn.command, None).await;
            }
            (_, Some(turn_id)) => turn_id,
        };
        let turn_text = turn_id.to_string();
        self.live_pending.borrow_mut().clear();
        self.transaction(|protocol| super::record_turn(protocol, &turn.command, &turn_text))?;
        // The tree learns the turn identity from the acceptance it records.
        self.publish_feed().await?;
        self.flush().await;
        if let Some(control) = agent.turn_control(turn_id) {
            *self.running.borrow_mut() = Some((turn.command.clone(), control));
        }
        if let Some(control) = self.interrupt_target()? {
            let _ = control.cancel().await;
        }
        // A fresh admission carries the live turn; a duplicate only its result.
        let result = if submission.turn().is_some() {
            match submission.into_turn() {
                Some(mut turn) => {
                    let events = turn.take_events().ok();
                    let result = pin!(turn.result());
                    let live = pin!(self.forward_live(events, &state.tree, turn_id));
                    match select(result, live).await {
                        Either::Left((result, _)) => result.ok().map(Arc::new),
                        Either::Right(((), result)) => result.await.ok().map(Arc::new),
                    }
                }
                None => None,
            }
        } else {
            match submission.into_result() {
                Some(handle) => handle.result().await.ok(),
                None => None,
            }
        };
        self.running.borrow_mut().take();
        self.send_live(&state.tree, &turn_text);
        self.live_pending.borrow_mut().clear();
        let lost = match result {
            Some(result) => matches!(result.outcome(),
                TurnResultOutcome::RecoveryRequired(error)
                    if error.kind() == AgentErrorKind::OutcomeUnknown),
            None => !self.terminal_committed(turn_id).await?,
        };
        if lost {
            // The live driver lost ownership; reopen and let recovery settle.
            self.session.borrow_mut().take();
            return Ok(Step::Progress);
        }
        self.publish_feed().await?;
        self.host.cut(LineCut::BeforeSettle).await;
        self.settle(&turn.command, Some(&turn_text)).await
    }

    async fn settle(&self, command: &str, turn: Option<&str>) -> Result<Step> {
        self.publish_feed().await?;
        self.transaction(|protocol| super::settle_turn(protocol, command, turn))?;
        Ok(Step::Progress)
    }

    /// Whether the turn's terminal is in the committed feed at the head.
    async fn terminal_committed(&self, turn_id: TurnId) -> Result<bool> {
        let head = self
            .session
            .borrow()
            .as_ref()
            .map(OpenedSession::locator)
            .ok_or(Error::Protocol("line session is not open"))?;
        let outcome = self
            .sessions()
            .feed_terminal(FeedTerminalRequest {
                session: head.session_id(),
                branch: head.branch_id(),
                checkpoint: head.checkpoint_id(),
                turn_id,
            })
            .await
            .map_err(failure)?;
        Ok(matches!(outcome, FeedTerminalOutcome::Terminal(_)))
    }

    async fn close(&self) -> Result<Step> {
        let session = self.session.borrow_mut().take();
        if let Some(session) = session {
            session.release().await.map_err(failure)?;
        }
        self.publish_feed().await?;
        self.transaction(|protocol| super::settle_close(protocol))?;
        Ok(Step::Idle)
    }

    /// Forwards live text for one turn until its subscription ends. The
    /// first text goes at once; later text is batched by size and age, and
    /// the remainder is sent when the turn settles.
    async fn forward_live(&self, events: Option<TurnEvents>, tree: &str, turn: TurnId) {
        let Some(mut events) = events else {
            return std::future::pending().await;
        };
        let turn = turn.to_string();
        let mut sent_at = None;
        while let Ok(event) = events.recv().await {
            let AgentEventKind::Model {
                event: Some(event), ..
            } = event.kind()
            else {
                continue;
            };
            let ModelEvent::TextDelta(delta) = event.as_ref() else {
                continue;
            };
            if sent_at.is_none() {
                self.host.cut(LineCut::Streaming).await;
            }
            self.live_pending
                .borrow_mut()
                .extend_from_slice(delta.bytes());
            let now = self.host.now_ms();
            if self.live_pending.borrow().len() >= LIVE_BATCH_BYTES
                || sent_at.is_none_or(|sent| now - sent >= LIVE_BATCH_MS)
            {
                self.send_live(tree, &turn);
                sent_at = Some(now);
            }
        }
        self.send_live(tree, &turn);
        std::future::pending::<()>().await;
    }

    fn send_live(&self, tree: &str, turn: &str) {
        let text = {
            let mut pending = self.live_pending.borrow_mut();
            let valid = match std::str::from_utf8(&pending) {
                Ok(text) => text.len(),
                Err(error) => error.valid_up_to(),
            };
            if valid == 0 {
                return;
            }
            let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
            pending.drain(..valid);
            text
        };
        let counter = self.live_revision.get() + 1;
        self.live_revision.set(counter);
        // Strictly increasing across activations and exact in a JS Number.
        let revision = (self.object.generation() << 24) | (counter & 0xff_ffff);
        self.host.live(&TreeProjection {
            proto: LINE_REVISION,
            stream: Stream {
                src: self.object.id().to_owned(),
                dst: tree.to_owned(),
            },
            revision,
            body: vec![json!({"kind": "text", "turn": turn, "text": text})],
        });
    }

    /// Delivers committed facts to the tree, acknowledging receipts in order.
    /// Failures move the redelivery deadline; the alarm retries.
    pub async fn flush(&self) {
        if self.flushing.replace(true) {
            self.flush_again.set(true);
            return;
        }
        loop {
            self.flush_again.set(false);
            if let Err(error) = self.flush_once().await {
                self.host.report(&format!("line outbox: {error}"));
            }
            if !self.flush_again.get() {
                break;
            }
        }
        self.flushing.set(false);
    }

    async fn flush_once(&self) -> Result<()> {
        loop {
            let batch = self.transaction(|protocol| {
                let Some(state) = super::state(protocol)? else {
                    return Ok(None);
                };
                let pending = protocol.pending(&state.tree, OUTBOX_BATCH)?;
                let ack = protocol.ack_watermark(&state.tree)?;
                Ok(Some((state.tree, pending, ack)))
            })?;
            let Some((tree, pending, ack)) = batch else {
                return Ok(());
            };
            let Some(first) = pending.first().map(|frame| frame.seq) else {
                return Ok(());
            };
            let deliveries = match self.host.deliver(&tree, &pending, ack).await {
                Ok(deliveries) => deliveries,
                Err(error) => {
                    self.retry(&tree, first)?;
                    return Err(failure(format!("deliver: {error}")));
                }
            };
            let now = self.host.now_ms();
            let settled = self.transaction(|protocol| {
                let mut settled = 0;
                for delivery in &deliveries {
                    if let Delivery::Receipt(receipt) = delivery
                        && protocol.acknowledge(receipt, now + FIRST_RETRY_MS, |_, _, _| Ok(()))?
                            == Acknowledgement::Settled
                    {
                        settled += 1;
                    }
                }
                Ok(settled)
            })?;
            if settled == 0 {
                self.retry(&tree, first)?;
                return Ok(());
            }
        }
    }

    fn retry(&self, tree: &str, seq: i64) -> Result<()> {
        let deadline = self.host.now_ms() + FIRST_RETRY_MS;
        self.transaction(|protocol| protocol.retry_at(tree, seq, deadline).map(|_| ()))
    }
}
