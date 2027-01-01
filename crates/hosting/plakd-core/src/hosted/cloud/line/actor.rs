//! The hosted session actor: drives one line's facade session from the
//! committed line state. In-memory handles are caches; every durable step
//! is recorded before the next one, so a reset resumes from storage.
//!
//! A start is keyed by the tree's stable command ID, so a resumed actor
//! re-issues it and receives the original admission. A reset after the paid
//! fence is settled by the next open under spec 01 §5.5 and never
//! redispatched. Each admitted turn's single terminal reaches the tree in
//! the committed feed.

mod activity;
mod effects;
mod unfinished;

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::{Pin, pin};
use std::rc::Rc;

use futures_channel::mpsc::{UnboundedReceiver, UnboundedSender};
use futures_util::StreamExt as _;
use futures_util::future::{Either, select};
use plakd_wire_types::notice_remedy::AccountTarget;
use plakd_wire_types::v14::{TimingPhase, TurnMark, TurnTiming};
use plakous::agent::NormalizedModelEventKind;
use plakous::agent::{
    Agent, AgentBuilder, AgentEventKind, CommandAckDisposition, CommandId, CompactionEventOutcome,
    ControlErrorKind, EventDelivery, TurnCommand, TurnControl, TurnEventError, TurnEvents,
};
use plakous::construction::AgentBuilderSessionExt as _;
use plakous::model::{ModelEvent, TurnId};
use plakous::runner::protocol::LineOwner;
use plakous::sessions::feed::{
    FeedCursor, FeedPage, FeedPageRequest, FeedRecord, FeedSeq, FeedSubscription,
};
use plakous::sessions::{
    AgentSessions, AgentSessionsError, AgentSessionsErrorKind, CompactReason,
    CompactSessionOutcome, CompactSessionRequest, CreateSessionOutcome, OpenSessionOutcome,
    OpenSessionRequest, OpenedSession, SessionLocator, SessionOperationId, SessionRuntimeBinding,
};
use serde_json::json;

use super::link::{LinkJob, RunnerTools};
use super::topology::{TopologyMessage, TopologyRequest};
use super::{
    ActiveTurn, AlarmWork, ExportReply, FIRST_RETRY_MS, LINE_REVISION, LineBinding, LineState,
    Phase, TurnFact,
};
use crate::hosted::cloud::runner::{Link, LinkError, RunnerBusy, RunnerHost, RunnerRoute};
use crate::hosted::cloud::sql::Database;
use crate::hosted::cloud::tree::{HistorySeed, HoldOutcome, LineDeltas, TreeProjection};
use crate::hosted::cloud::tree::{NestedCallFact, UnfinishedReply};
use crate::hosted::cloud::{
    Acknowledgement, Delivery, Envelope, Error, Object, ObjectTransaction, Result, Stream,
};
use crate::hosted::sessions::projector::{ReadCache, load_reads, plan_reads};
use plakd_wire_types::CompositionSelection;

/// A boxed local future; hosted objects run on one thread.
pub type LocalFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
/// A platform failure.
pub type HostError = Box<dyn std::error::Error>;

/// Why a seeded create did not install.
#[derive(Debug)]
pub enum SeedFailure {
    /// The source cannot export the recorded head, or the history does not
    /// match the recorded commitment. Final: the line settles `seed_refused`.
    Refused(String),
    /// The export or create may succeed later; retried with backoff.
    Transient(HostError),
}

/// What a start refusal without a published `CommandRejected` means.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartRefusal {
    /// The driver is gone or its outcome is unknown: release the session,
    /// reopen it and re-issue the same command.
    Reopen,
    /// Admission is temporarily unavailable: retry on the drive timer.
    Retry,
}

/// Classifies a start refusal the runtime did not record. Nothing here
/// settles the turn; only a published fact naming the command does.
#[must_use]
pub const fn start_refusal(kind: ControlErrorKind) -> StartRefusal {
    match kind {
        ControlErrorKind::Shutdown | ControlErrorKind::OutcomeUnknown => StartRefusal::Reopen,
        _ => StartRefusal::Retry,
    }
}

/// A point at which a test harness may reset the object.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LineCut {
    /// The turn is admitted and the session is open; the start is not issued.
    BeforeStart,
    /// The provider stream has delivered output: the paid fence is behind.
    Streaming,
    /// The runtime committed the terminal; the line has not settled it.
    BeforeSettle,
    /// A runner effect call is claimed and sent; its answer is not recorded.
    RunnerSent,
    /// A runner effect call's answer is recorded; it is not acknowledged.
    RunnerAnswered,
}

/// Platform services for one line object.
pub trait LineHost {
    /// The object's SQL database.
    type Database: Database;

    /// The object's database.
    fn database(&self) -> &Self::Database;

    /// Wall time in Unix milliseconds.
    fn now_ms(&self) -> i64;

    /// Builds the line's agent over the gateway-custodied model route with
    /// the tree's topology tools and the line's runner tools, adding the
    /// spans it waited on to `setup`. `existing_line` is true when the line
    /// already has a created session and must reopen with a matching tool
    /// surface rather than silently dropping an unreachable MCP server.
    fn configure<'a>(
        &'a self,
        binding: &'a LineBinding,
        runner: RunnerTools,
        existing_line: bool,
        setup: &'a SetupTimes,
    ) -> LocalFuture<'a, std::result::Result<AgentBuilder, ConfigureFailure>>;

    /// The paired runner named `runner`, or none when the home has no proven
    /// pairing for it.
    fn runner(&self, runner: &str) -> Option<RunnerRoute>;

    /// Creates a seeded fork or rebind: fetches the recorded source line's
    /// export at its head, admits it only if it matches `seed`, and creates
    /// the session under `operation` from that history. The returned
    /// store replaces the line's: seeding re-admits the session store.
    fn seed<'a>(
        &'a self,
        seed: &'a HistorySeed,
        operation: &'a str,
        builder: AgentBuilder,
    ) -> LocalFuture<'a, std::result::Result<(AgentSessions, OpenedSession), SeedFailure>>;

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

    /// Schedules a detached [`LineActor::flush`] of the committed outbox.
    /// A caller that may be dropped records its work and asks for this
    /// instead of awaiting delivery.
    fn wake_flush(&self);

    /// Counts one failed due redelivery and returns the consecutive
    /// failures so far. The count outlives the activation: a line waiting on
    /// its redelivery alarm is released, and the next one must back off
    /// further, not start again.
    fn delivery_failed(&self) -> u32;

    /// Clears the failure count once a delivery settled.
    fn delivery_settled(&self);

    /// Reads staged image attachments for a submitted command from Home.
    fn command_images<'a>(
        &'a self,
        _command_id: &'a str,
    ) -> LocalFuture<'a, std::result::Result<Vec<super::super::home::StoredImage>, HostError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Reclaims staged image blobs in Home once a command has settled or been applied.
    fn delete_command_images<'a>(
        &'a self,
        _command_id: &'a str,
    ) -> LocalFuture<'a, std::result::Result<(), HostError>> {
        Box::pin(async { Ok(()) })
    }

    /// Reports one settled turn's token and cost usage to Home (idempotent, best-effort).
    fn record_usage(&self, _event: &super::super::home::UsageEvent) {}

    /// Sends committed root prose to Home's history index (idempotent,
    /// best-effort: a lost batch only leaves those turns unsearchable).
    fn index_history(&self, _batch: &super::super::home::HistoryBatch) {}
}

/// The recorded name of a manual compaction's outcome.
const fn compaction_label(outcome: &CompactSessionOutcome) -> &'static str {
    match outcome {
        CompactSessionOutcome::Compacted { .. } => "compacted",
        CompactSessionOutcome::NotNeeded { .. } => "not_needed",
        CompactSessionOutcome::NoEligibleRange { .. } => "no_eligible_range",
        CompactSessionOutcome::Failed { .. } => "failed",
        CompactSessionOutcome::Abandoned { .. } => "abandoned",
        CompactSessionOutcome::RecoveryRequired { .. } => "recovery_required",
        CompactSessionOutcome::Unavailable { .. } => "unavailable",
        _ => "unknown",
    }
}

/// The numbers of the session's jobs that still run.
fn running_jobs(agent: &Agent) -> Vec<u32> {
    agent
        .jobs()
        .iter()
        .filter(|job| job.status == plakous::tools::JobStatus::Running)
        .map(|job| job.number)
        .collect()
}

/// The delay before redelivery after `failures` consecutive failures: the
/// first retry is as fast as before, then each doubles up to the cap.
fn redelivery_delay_ms(failures: u32) -> i64 {
    let (first, cap) = REDELIVERY_MS;
    first
        .saturating_mul(1_i64 << failures.saturating_sub(1).min(16))
        .min(cap)
}

/// Whether no retry can open the session: it names a frozen binding input
/// this build reconstructs differently or another provider account, or its
/// kind is one that holds until something outside the line changes. Busy,
/// ownership, quiescence, storage and plain revalidation failures may pass
/// on a later attempt.
fn open_is_final(error: &AgentSessionsError) -> bool {
    use AgentSessionsErrorKind as Kind;
    error.binding_change().is_some()
        || error.account_changed()
        || matches!(
            error.kind(),
            Kind::InvalidInput
                | Kind::NotFound
                | Kind::Pruned
                | Kind::IdentityConflict
                | Kind::UnsafeStorePath
                | Kind::Integrity
                | Kind::IncompatibleBuild
                | Kind::Internal
        )
}

/// Why the line's agent could not be configured.
#[derive(Debug)]
pub enum ConfigureFailure {
    /// The settings, template, account or model cannot serve this line; no
    /// retry can change that. The line refuses with this reason.
    Refused(String),
    /// The settings read, gateway or discovery may succeed later.
    Transient(HostError),
    /// As [`Self::Transient`], once somebody signs in to the line's account.
    LoginRequired,
}

/// The spans one cold session setup waited on, in milliseconds, which the
/// `configured` mark reports as `name=Nms` words: fixed names, no content.
#[derive(Debug, Default)]
pub struct SetupTimes(RefCell<Vec<(&'static str, i64)>>);

impl SetupTimes {
    /// Adds the time from `since` to `now` to the span `name`.
    pub fn add(&self, name: &'static str, since: i64, now: i64) {
        let spent = now.saturating_sub(since).max(0);
        let mut spans = self.0.borrow_mut();
        match spans.iter_mut().find(|(span, _)| *span == name) {
            Some((_, total)) => *total = total.saturating_add(spent),
            None => spans.push((name, spent)),
        }
    }

    fn summary(&self) -> String {
        let spans = self.0.borrow();
        let words: Vec<String> = spans
            .iter()
            .map(|(name, spent)| format!("{name}={spent}ms"))
            .collect();
        words.join(" ")
    }
}

/// Bytes of live text that force a batch.
const LIVE_BATCH_BYTES: usize = 2048;
/// Milliseconds after which buffered live text is sent with the next delta.
const LIVE_BATCH_MS: i64 = 100;
/// Outbox frames per delivery.
const OUTBOX_BATCH: u32 = 32;
/// Feed records read per page, one facts message each.
const FEED_PAGE: usize = super::FACTS_RECORDS;
/// How long after a turn settles a line without a next turn releases its
/// runner channel.
pub(super) const IDLE_RELEASE_MS: i64 = 2_000;
/// Bounds for the backoff after a transient seed failure.
const SEED_RETRY_MS: (i64, i64) = (2_000, 300_000);
/// Bounds for the backoff after consecutive failed outbox deliveries.
const REDELIVERY_MS: (i64, i64) = (FIRST_RETRY_MS, 300_000);
/// Session reopens one drive pass makes before waiting for the timer.
const MAX_REOPENS: u32 = 3;

/// The bound runner connection and the platform that opened it.
type HeldLink = (Rc<Link>, Rc<dyn RunnerHost>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum AlarmPublication {
    Unknown,
    Published(Option<i64>),
}

/// One line object's actor for one admitted generation.
pub struct LineActor<H: LineHost> {
    host: H,
    object: Object,
    sessions: RefCell<Rc<AgentSessions>>,
    session: RefCell<Option<OpenedSession>>,
    pub(in crate::hosted::cloud::line) running: RefCell<Option<(String, TurnControl)>>,
    driving: Cell<bool>,
    again: Cell<bool>,
    /// Tasks waiting for the running drive to end.
    drive_waiters: RefCell<Vec<std::task::Waker>>,
    published_alarm: Cell<AlarmPublication>,
    /// A user stop found no open session or held owner: the drive opens
    /// the idle line's session, whose newer owner the stop runs as.
    open_for_stop: Cell<bool>,
    flushing: Cell<bool>,
    flush_again: Cell<bool>,
    opens: Cell<u32>,
    live_revision: Cell<u64>,
    /// Revisions of the turn's account-slot waits, a sequence apart from
    /// live text so a wait never breaks a text segment's run.
    wait_revision: Cell<u64>,
    /// What the running turn does now, and the revisions it is sent under.
    activity: activity::Activity,
    activity_revision: Cell<u64>,
    /// Whether the running turn's model request was sent as waiting and not
    /// yet as going on.
    live_waiting: Cell<bool>,
    live_pending: RefCell<Vec<u8>>,
    /// The running turn's model response that live text belongs to.
    live_segment: Cell<u32>,
    /// Whether text of that response was sent.
    live_begun: Cell<bool>,
    /// The feed position the current model response started from.
    live_after: Cell<Option<u64>>,
    /// The id of the current model response, which the feed gives its rows.
    live_reply: RefCell<Option<String>>,
    /// What the current model response has said.
    reply: RefCell<unfinished::Reply>,
    /// The command whose turn's terminal is not published yet: the events
    /// before it can still be unread, and the tree takes a terminal once.
    held: RefCell<Option<String>>,
    /// What the turn that just ended had said of the reply it ended without.
    unfinished: RefCell<Option<UnfinishedReply>>,
    /// How many of the user's stops of processes are on their way, and how many
    /// ended here. A read of the runner that one overlaps can miss its end.
    pub(in crate::hosted::cloud::line) user_stops: Cell<(u32, u64)>,
    /// The jobs whose ends the session took and whose acknowledgement waits
    /// until the tree was told of the stops.
    pub(in crate::hosted::cloud::line) kept_acks: RefCell<BTreeSet<u32>>,
    /// What the session's feed sequences are past this line's own.
    feed_base: Cell<u64>,
    /// The command whose turn is timed and the phases this activation saw.
    timing: RefCell<(String, TurnTiming)>,
    seed_failures: Cell<u32>,
    reclaimed: Cell<bool>,
    topology: RefCell<Vec<TopologyRequest>>,
    requests: RefCell<Option<UnboundedReceiver<TopologyMessage>>>,
    /// Call identities whose answers the line's cells stored, not yet
    /// published to the tree. Lost with the activation, which costs at most
    /// one extra root wake.
    cell_answers: RefCell<Vec<String>>,
    /// Nested call steps of the line's cells, not yet published to the
    /// tree. Lost with the activation: a restored cell reports its stored
    /// answers again, and the tree ends a step left running at the turn's
    /// terminal.
    nested_calls: RefCell<Vec<NestedCallFact>>,
    /// Records-free facts messages this activation queued, for their ids.
    cells_sent: Cell<u64>,
    /// The runner queue every link of this actor sends to: one channel for
    /// the actor's life, so a call in flight is never stranded.
    jobs: RefCell<UnboundedReceiver<LinkJob>>,
    jobs_sender: UnboundedSender<LinkJob>,
    /// One task at a time serves the runner queue; a task waiting here
    /// takes over when the one serving stops.
    serve_gate: futures_util::lock::Mutex<()>,
    /// Held by one publication at a time: the turn's feed and its cells'
    /// nested calls both publish, and each drains what it sent.
    publish_gate: futures_util::lock::Mutex<()>,
    /// A tool call's keyed runner calls run one at a time; reads run beside
    /// them.
    keyed_gate: futures_util::lock::Mutex<()>,
    /// Owner controls run one at a time, never behind a tool call.
    control_gate: futures_util::lock::Mutex<()>,
    /// A job ended while the line was idle: the drive releases the session
    /// and reopens it before its next step, so it reads the line's jobs.
    reopen: Cell<bool>,
    /// One caller at a time connects the link and adopts its owner.
    link_gate: futures_util::lock::Mutex<()>,
    link: RefCell<Option<HeldLink>>,
    owner: RefCell<Option<LineOwner>>,
    accepted: RefCell<Option<LineOwner>>,
    /// The last failure of a runner call's link, which a failed reopen
    /// takes to tell its runner's failure from its own.
    link_failure: RefCell<Option<LinkError>>,
    lease_ms: Cell<u64>,
    steer_pending: Cell<bool>,
    steer_waker: RefCell<Option<std::task::Waker>>,
    /// A steer is with the runtime and its answer has not come back.
    steering: Cell<bool>,
    /// The warm turn's channel open met a runner with no free channel: its
    /// runner calls wait for one.
    channel_busy: Cell<bool>,
}

enum Step {
    Idle,
    Progress,
    /// Release the session, then reopen it on the next pass.
    Reopen,
    /// Wait for the drive timer at this time.
    RetryAt(i64),
    /// The drive timer was already moved durably.
    Deferred,
}

/// Clears the flushing mark when a flush ends or is dropped.
struct Flushing<'a>(&'a Cell<bool>);

impl Drop for Flushing<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Holds the terminal of one turn back until this is dropped.
struct Held<'a>(&'a RefCell<Option<String>>);

impl<'a> Held<'a> {
    fn new<H: LineHost>(line: &'a LineActor<H>, command: &str) -> Self {
        line.reply.take();
        line.unfinished.take();
        line.held.replace(Some(command.to_owned()));
        Self(&line.held)
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.0.take();
    }
}

/// State shared across live event forwarding and post-turn event draining.
#[derive(Default)]
struct LiveForwardState {
    streamed: bool,
    sent_at: Option<i64>,
    first: bool,
}

enum Ensured {
    /// The open session's agent and how it got there: `warm` when it was
    /// already open, else its setup spans.
    Ready(Agent, String),
    Step(Step),
}

enum Opened {
    Session(Box<OpenedSession>),
    Step(Step),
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
        let (jobs_sender, jobs) = futures_channel::mpsc::unbounded();
        Self {
            host,
            object,
            sessions: RefCell::new(Rc::new(sessions)),
            session: RefCell::new(None),
            running: RefCell::new(None),
            driving: Cell::new(false),
            again: Cell::new(false),
            drive_waiters: RefCell::new(Vec::new()),
            open_for_stop: Cell::new(false),
            published_alarm: Cell::new(AlarmPublication::Unknown),
            flushing: Cell::new(false),
            flush_again: Cell::new(false),
            opens: Cell::new(0),
            live_revision: Cell::new(0),
            wait_revision: Cell::new(0),
            activity: activity::Activity::default(),
            activity_revision: Cell::new(0),
            live_waiting: Cell::new(false),
            live_pending: RefCell::new(Vec::new()),
            live_segment: Cell::new(0),
            live_begun: Cell::new(false),
            live_after: Cell::new(None),
            live_reply: RefCell::default(),
            reply: RefCell::default(),
            held: RefCell::default(),
            unfinished: RefCell::default(),
            user_stops: Cell::new((0, 0)),
            kept_acks: RefCell::default(),
            feed_base: Cell::new(0),
            timing: RefCell::default(),
            seed_failures: Cell::new(0),
            reclaimed: Cell::new(false),
            topology: RefCell::new(Vec::new()),
            requests: RefCell::new(None),
            cell_answers: RefCell::new(Vec::new()),
            nested_calls: RefCell::new(Vec::new()),
            cells_sent: Cell::new(0),
            jobs: RefCell::new(jobs),
            jobs_sender,
            serve_gate: futures_util::lock::Mutex::new(()),
            publish_gate: futures_util::lock::Mutex::new(()),
            keyed_gate: futures_util::lock::Mutex::new(()),
            control_gate: futures_util::lock::Mutex::new(()),
            reopen: Cell::new(false),
            link_gate: futures_util::lock::Mutex::new(()),
            link: RefCell::new(None),
            owner: RefCell::new(None),
            accepted: RefCell::new(None),
            link_failure: RefCell::new(None),
            lease_ms: Cell::new(0),
            steer_pending: Cell::new(false),
            steer_waker: RefCell::new(None),
            steering: Cell::new(false),
            channel_busy: Cell::new(false),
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

    /// Replaces the active session store handle (e.g. so a native host can
    /// drop an exclusive SQLite lock before opening a seeded store on the same
    /// path, and restore it if seeding fails transiently).
    pub fn replace_sessions(&self, sessions: AgentSessions) {
        *self.sessions.borrow_mut() = Rc::new(sessions);
    }

    pub(in crate::hosted::cloud::line) fn inspect<T>(
        &self,
        operation: impl FnOnce(&ObjectTransaction<'_, <H::Database as Database>::Tx<'_>>) -> Result<T>,
    ) -> Result<T> {
        self.host
            .database()
            .transaction(|tx| operation(&self.object.bind(tx)?))
    }

    pub(in crate::hosted::cloud::line) fn transaction<T>(
        &self,
        operation: impl FnOnce(&ObjectTransaction<'_, <H::Database as Database>::Tx<'_>>) -> Result<T>,
    ) -> Result<T> {
        let (value, alarm) = self.host.database().transaction(|tx| {
            let protocol = self.object.bind(tx)?;
            let value = operation(&protocol)?;
            Ok::<_, Error>((value, protocol.next_alarm()?))
        })?;
        let next = AlarmPublication::Published(alarm);
        if self.published_alarm.replace(next) != next {
            self.host.alarm(alarm);
        }
        Ok(value)
    }

    /// The committed line state.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub fn state(&self) -> Result<Option<LineState>> {
        self.inspect(|protocol| super::state(protocol))
    }

    /// Applies one tree command exactly once.
    ///
    /// # Errors
    /// Returns an error if the frame is invalid or SQL fails; the sequence
    /// stays pending.
    pub fn receive(&self, envelope: &Envelope, ack: i64) -> Result<Delivery> {
        let now = self.host.now_ms();
        let delivery = self.transaction(|protocol| super::receive(protocol, envelope, ack, now))?;
        if let Some(turn) = self.state()?.and_then(|state| state.turn) {
            self.time_turn(&turn.command);
        }
        // A wait result may complete a parked topology call.
        self.answer_topology();
        // A mid-turn steer may be waiting for the active turn loop.
        self.wake_steers();
        Ok(delivery)
    }

    /// The queued follow-ups behind the active turn, and whether their
    /// drain is paused. An empty queue is never reported paused.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub fn queue(&self) -> Result<super::QueueView> {
        self.inspect(|protocol| super::queue(protocol))
    }

    /// Unsettled root commands on this line that a session delete may close
    /// without dropping work that is running or starting.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub fn closable_for_delete(&self) -> Result<Vec<String>> {
        let idle = !self.driving.get()
            && self.running.borrow().is_none()
            && self.session.borrow().is_none();
        let now = self.host.now_ms();
        self.inspect(|protocol| super::closable_for_delete(protocol, idle, now))
    }

    /// Applies one operator queue change under its revision check and
    /// returns whether it applied. A deletion's withdrawal is flushed to the
    /// tree in the background.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub fn edit_queue(&self, edit: &super::QueueEdit) -> Result<bool> {
        let now = self.host.now_ms();
        let applied = self.transaction(|protocol| super::edit_queue(protocol, edit, now))?;
        if applied {
            match edit {
                super::QueueEdit::Delete { .. }
                | super::QueueEdit::DiscardHeld
                | super::QueueEdit::Recover => self.host.wake_flush(),
                super::QueueEdit::Resume => {
                    let record = self.inspect(|protocol| super::runner::host(protocol))?;
                    if !record.watched.is_empty() || record.user_stopped {
                        self.reopen_before_next_turn();
                    }
                }
                _ => {}
            }
        }
        Ok(applied)
    }

    /// Records one manual compaction; the caller wakes the actor to run it.
    ///
    /// # Errors
    /// Returns an error if the operation is invalid or SQL fails.
    pub fn request_compaction(&self, operation: &str) -> Result<super::CompactAdmission> {
        let now = self.host.now_ms();
        self.transaction(|protocol| super::request_compaction(protocol, operation, now))
    }

    /// Recorded manual compactions and their outcomes, oldest first.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub fn compactions(&self) -> Result<Vec<(String, Option<String>)>> {
        self.inspect(|protocol| super::compactions(protocol))
    }

    pub(in crate::hosted::cloud::line) fn wake_steers(&self) {
        self.steer_pending.set(true);
        if let Some(waker) = self.steer_waker.borrow_mut().take() {
            waker.wake();
        }
    }

    /// Takes the receiving half of the line's topology port. Calls are
    /// served while a turn runs, in the turn's own task.
    pub fn attach_topology(&self, requests: UnboundedReceiver<TopologyMessage>) {
        *self.requests.borrow_mut() = Some(requests);
    }

    /// Serves topology tool calls for the running turn: records each for the
    /// tree, delivers it, and answers it from the committed reply. A nested
    /// call step of a cell is published to the tree at once, so the call's
    /// row moves while the cell runs. Never completes; the turn's end drops
    /// it.
    async fn serve_topology(&self) {
        loop {
            let next = std::future::poll_fn(|context| {
                self.requests
                    .borrow_mut()
                    .as_mut()
                    .map_or(std::task::Poll::Pending, |requests| {
                        requests.poll_next_unpin(context)
                    })
            })
            .await;
            let Some(message) = next else {
                return std::future::pending().await;
            };
            let nested = matches!(message, TopologyMessage::Nested(_));
            self.take_topology(vec![message]);
            if nested {
                if let Err(error) = self.publish_feed().await {
                    self.host.report(&format!("line nested calls: {error}"));
                }
                // This future is dropped when the turn ends; delivery must
                // not run inside it.
                self.host.wake_flush();
            }
        }
    }

    /// Takes what the line's tool executors sent: records each call for the
    /// tree and asks for its delivery, and keeps each stored cell answer
    /// for the next facts.
    fn take_topology(&self, messages: Vec<TopologyMessage>) {
        let mut called = false;
        for message in messages {
            match message {
                TopologyMessage::Call(request) => {
                    self.topology.borrow_mut().push(request);
                    called = true;
                }
                TopologyMessage::Stored(call) => {
                    // The cell's journal holds the answer now.
                    if let Err(error) =
                        self.transaction(|protocol| super::reap_cell_answer(protocol, &call))
                    {
                        self.host.report(&format!("line topology: {error}"));
                    }
                    self.cell_answers.borrow_mut().push(call);
                }
                TopologyMessage::Nested(step) => self.nested_calls.borrow_mut().push(step),
            }
        }
        if called {
            self.answer_topology();
            // The serving future is dropped when the turn ends; delivery
            // must not run inside it.
            self.host.wake_flush();
        }
    }

    /// Takes every message already sent without waiting, so a cell answer
    /// stored before a feed record committed is published with it.
    fn take_sent_topology(&self) {
        let mut messages = Vec::new();
        if let Some(requests) = self.requests.borrow_mut().as_mut() {
            while let Ok(message) = requests.try_recv() {
                messages.push(message);
            }
        }
        self.take_topology(messages);
    }

    /// Answers every parked call whose reply is committed; drops calls whose
    /// tool execution ended.
    fn answer_topology(&self) {
        let pending = std::mem::take(&mut *self.topology.borrow_mut());
        let now = self.host.now_ms();
        let mut kept = Vec::new();
        for request in pending {
            if request.reply.is_canceled() {
                continue;
            }
            match self.transaction(|protocol| {
                super::topology_call(protocol, &request.call, &request.tool, request.nested, now)
            }) {
                Ok(Some(reply)) => {
                    let _ = request.reply.send(reply);
                }
                Ok(None) => kept.push(request),
                Err(error) => {
                    self.host.report(&format!("line topology: {error}"));
                    kept.push(request);
                }
            }
        }
        self.topology.borrow_mut().extend(kept);
    }

    /// Claims the timers due at an alarm.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub fn take_alarm(&self) -> Result<AlarmWork> {
        self.published_alarm.set(AlarmPublication::Unknown);
        let now = self.host.now_ms();
        let mut work = self.transaction(|protocol| super::take_due(protocol, now))?;
        if let Some((tree, seq)) = work.retry_head.take() {
            self.back_off_delivery(&tree, seq, now)?;
        }
        Ok(work)
    }

    /// Only a successful, idempotent Home deletion retires a release timer.
    pub async fn release_images(&self, commands: impl IntoIterator<Item = impl AsRef<str>>) {
        for command in commands {
            let command = command.as_ref();
            if let Err(error) = self.host.delete_command_images(command).await {
                self.host.report(&format!("line image release: {error}"));
            } else if let Err(error) = self.transaction(|protocol| {
                protocol.cancel_timer(super::LocalTimerKind::ImageRelease, command)
            }) {
                self.host
                    .report(&format!("line image acknowledgement: {error}"));
            }
        }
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
    /// calls coalesce into the running one. The session survives transient
    /// failures; it is dropped only when the driver lost ownership, and then
    /// released before it is reopened.
    pub async fn drive(&self) {
        if self.driving.replace(true) {
            self.again.set(true);
            return;
        }
        if !self.reclaimed.replace(true) {
            self.reclaim().await;
        }
        // Opening, compacting and releasing a session also reach the runner.
        self.served(Box::pin(self.drive_steps())).await;
        self.driving.set(false);
        for waker in self.drive_waiters.take() {
            waker.wake();
        }
    }

    /// Has the drive open the idle line's session and waits until it ran:
    /// a drive already running opens it in a further step.
    pub(in crate::hosted::cloud::line) async fn open_session_for_stop(&self) {
        self.open_for_stop.set(true);
        self.drive().await;
        std::future::poll_fn(|cx| {
            if self.driving.get() {
                self.drive_waiters.borrow_mut().push(cx.waker().clone());
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        })
        .await;
        self.open_for_stop.set(false);
    }

    async fn drive_steps(&self) {
        let mut reopens = 0;
        loop {
            self.again.set(false);
            match self.step().await {
                Ok(Step::Progress) => {
                    self.flush().await;
                    continue;
                }
                Ok(Step::Reopen) => {
                    self.drop_session().await;
                    reopens += 1;
                    if reopens <= MAX_REOPENS {
                        self.flush().await;
                        continue;
                    }
                    self.host
                        .report("line drive: reopen limit; waiting for the drive timer");
                }
                Ok(Step::RetryAt(at)) => {
                    if let Err(error) =
                        self.transaction(|protocol| super::defer_drive(protocol, at))
                    {
                        self.host.report(&format!("line drive: {error}"));
                    }
                }
                Ok(Step::Idle | Step::Deferred) => {}
                Err(error) => self.host.report(&format!("line drive: {error}")),
            }
            self.flush().await;
            if !self.again.get() {
                break;
            }
        }
    }

    /// The open session's runner owner, in the runner protocol's terms.
    pub(in crate::hosted::cloud::line) fn session_owner(&self) -> Option<LineOwner> {
        self.session
            .borrow()
            .as_ref()
            .and_then(OpenedSession::runner_owner)
            .map(|owner| super::link::wire_owner(&owner))
    }

    /// Has the drive release the session before its next step, so the
    /// next turn reopens it. Only the drive touches the session: a released
    /// session hands its promoted jobs to the runner, which keeps them.
    pub(in crate::hosted::cloud::line) fn reopen_before_next_turn(&self) {
        self.reopen.set(true);
    }

    /// Whether this activation holds an open session, which its object
    /// releases once nothing else holds the actor.
    pub fn holds_session(&self) -> bool {
        self.session.borrow().is_some()
    }

    /// Whether this activation is worth keeping in memory while idle, so the
    /// next turn finds its session open: a root line's open session with no
    /// turn or compaction. A spawned child, or a turn parked on the durable
    /// alarm, is released at once.
    pub fn warm(&self) -> bool {
        if !self.holds_session() {
            return false;
        }
        // A plain read: unlike `state`, it leaves the alarm alone.
        let state = self
            .host
            .database()
            .transaction(|tx| super::state(&self.object.bind(tx)?));
        state.ok().flatten().is_some_and(|state| {
            state.phase == Phase::Open
                && !state.binding.spawned_child
                && state.turn.is_none()
                && !state.unsettled()
        })
    }

    /// Releases and forgets the in-memory session, awaiting the release.
    async fn drop_session(&self) {
        self.running.borrow_mut().take();
        let session = self.session.borrow_mut().take();
        if let Some(session) = session
            && let Err(error) = session.release().await
        {
            self.host.report(&format!("line release: {error}"));
        }
    }

    /// Reclaims unreferenced store objects; failures only defer it. The
    /// platform calls it after a prune; the actor after settle, close and
    /// its first drive of an activation.
    pub async fn reclaim(&self) {
        if let Err(error) = self.sessions().reclaim().await {
            self.host.report(&format!("line reclaim: {error}"));
        }
    }

    async fn step(&self) -> Result<Step> {
        let Some(state) = self.state()? else {
            return Ok(Step::Idle);
        };
        // Between steps nothing runs on the session. The driver of a turn that
        // needs recovery stopped.
        if self.reopen.replace(false) || state.recovering {
            self.drop_session().await;
        }
        match state.phase {
            Phase::Closed | Phase::SeedRefused | Phase::Refused => {
                // A create that raced a close leaves nothing held.
                self.drop_session().await;
                Ok(Step::Idle)
            }
            Phase::Holding(move_no) => self.hold(&state, move_no).await,
            // The session's next line may own the runner's checkout now.
            Phase::Held(_) => {
                self.drop_session().await;
                Ok(Step::Idle)
            }
            // The session was created, and a stop or a failure came before
            // its first record was published.
            Phase::Open if state.created && state.feed_seq == 0 => {
                self.publish_feed().await?;
                Ok(Step::Progress)
            }
            // A compaction is admitted only while no turn is unsettled, so a
            // turn that arrived since waits for it.
            Phase::Open if state.created && state.compaction.is_some() => {
                self.compact(&state).await
            }
            // The operator interrupted a turn that has not started: it is
            // withdrawn before anything configures or opens for it.
            Phase::Open
                if state.turn.as_ref().is_some_and(|turn| {
                    turn.interrupt && !turn.held && turn.turn.is_none() && turn.fact.is_none()
                }) =>
            {
                self.withdraw(&state).await
            }
            // A follow-up the paused drain holds waits for the operator.
            _ if !state.created || state.turn.as_ref().is_some_and(|turn| !turn.held) => {
                // A warm or wasm32 session follows no job events while idle:
                // reopen before starting a turn whenever background jobs are
                // watched or stopped, even if `job_watch` has not fired yet.
                if self.session.borrow().is_some() {
                    let record = self.inspect(|protocol| super::runner::host(protocol))?;
                    if !record.watched.is_empty() || record.user_stopped {
                        self.drop_session().await;
                    }
                }
                let reopened = self.session.borrow().is_none();
                match self.ensure_session(&state).await? {
                    Ensured::Step(step) => Ok(step),
                    Ensured::Ready(agent, setup) => {
                        let owner = self.session_owner();
                        self.mark(TimingPhase::Configured, Some(setup));
                        // A reopened session holds a newer lease: it adopts
                        // the line on the runner and replays the calls a
                        // reset interrupted.
                        if reopened && let Some(owner) = &owner {
                            self.reconcile_runner(owner).await;
                        }
                        let Some(turn) = self.state()?.and_then(|state| state.turn) else {
                            return Ok(Step::Progress);
                        };
                        if turn.held {
                            return Ok(Step::Progress);
                        }
                        // A session still open from an earlier turn gave its
                        // channel back since: the turn starts at once while
                        // the channel opens beside it. The open is polled
                        // first, so it holds `link_gate` before the turn can
                        // reach its settle.
                        let warm = owner.filter(|_| !reopened);
                        let ((), step) = futures_util::future::join(
                            self.prewarm_channel(warm.as_ref()),
                            Box::pin(self.run_turn(&state, &agent, turn)),
                        )
                        .await;
                        self.channel_busy.set(false);
                        step
                    }
                }
            }
            Phase::Closing => self.close().await,
            // An evicted activation's owner is not this one's to adopt: the
            // runner refuses it to a successor. A user stop on the idle line
            // opens its session, which holds a newer owner.
            // A recovery opens it to close the turn that needed it.
            Phase::Open
                if state.created && (state.recovering || self.open_for_stop.replace(false)) =>
            {
                match self.ensure_session(&state).await? {
                    Ensured::Step(step) => Ok(step),
                    Ensured::Ready(..) => Ok(Step::Idle),
                }
            }
            Phase::Open => Ok(Step::Idle),
        }
    }

    /// Settles the line for an account move or in-place build-upgrade
    /// continuation: everything it committed is published and its session
    /// released before it answers, so the tree's record of the session is
    /// complete at the head it names.
    async fn hold(&self, state: &LineState, move_no: u64) -> Result<Step> {
        self.publish_feed().await?;
        let upgrade = self.inspect(|protocol| super::is_upgrade_hold(protocol))?;
        if upgrade {
            self.settle_finished_turn().await?;
        }
        let head = self.state()?.map_or(state.head, |state| state.head);
        let reply = super::ops::export_history(self, &head.to_string())
            .await
            .map_err(|error| failure(error.to_string()))?;
        let outcome = match serde_json::from_str(&reply)? {
            ExportReply::Export(export) => {
                self.drop_session().await;
                self.publish_feed().await?;
                let (pinned_composition, pinned_mcp) = if upgrade {
                    let comp = super::composition::pinned(self.host.database())?;
                    let mcp = super::composition::pinned_mcp(self.host.database())?
                        .filter(|map| !map.is_empty());
                    (comp, mcp)
                } else {
                    (None, None)
                };
                HoldOutcome::Held {
                    head: export.head,
                    history_digest: export.history_digest,
                    pinned_composition,
                    pinned_mcp,
                }
            }
            ExportReply::Refused { processes, reason } if upgrade => {
                let fallback = format!(
                    "the session cannot be continued on this build: {reason}; start a new session"
                );
                let msg = self
                    .unrecoverable_incompatible_reason(head, processes, &reason, &fallback)
                    .await;
                HoldOutcome::Refused {
                    reason: msg,
                    unrecoverable: true,
                }
            }
            ExportReply::Refused {
                processes: true, ..
            } => HoldOutcome::Refused {
                reason: "a background process of the session has no recorded end yet".to_owned(),
                unrecoverable: false,
            },
            ExportReply::Refused { reason, .. } => HoldOutcome::Refused {
                reason,
                unrecoverable: false,
            },
        };
        let now = self.host.now_ms();
        self.transaction(|protocol| super::answer_hold(protocol, move_no, outcome, now))?;
        Ok(Step::Progress)
    }

    /// Withdraws the interrupted turn unless the session's feed shows the
    /// runtime recorded its start, say before a reset: then the turn is
    /// left to run, and its interrupt cancels it once it starts.
    async fn withdraw(&self, state: &LineState) -> Result<Step> {
        let Some(command) = state.turn.as_ref().map(|turn| turn.command.clone()) else {
            return Ok(Step::Progress);
        };
        if state.created {
            self.publish_feed().await?;
        }
        let now = self.host.now_ms();
        self.transaction(|protocol| super::withdraw_unstarted(protocol, &command, now))?;
        Ok(Step::Progress)
    }

    async fn ensure_session(&self, state: &LineState) -> Result<Ensured> {
        if let Some(session) = self.session.borrow().as_ref() {
            return Ok(Ensured::Ready(session.agent().clone(), "warm".to_owned()));
        }
        let create = SessionOperationId::new(state.operation.as_str()).map_err(failure)?;
        // A wake before a transient configure failure's retry time waits;
        // only the durable drive timer tries again.
        let now = self.host.now_ms();
        if self
            .inspect(|protocol| super::configure_not_before(protocol))?
            .is_some_and(|not_before| now < not_before)
        {
            return Ok(Ensured::Step(Step::Deferred));
        }
        let setup = SetupTimes::default();
        let builder = match self.configure(state, &setup).await? {
            Ok(builder) => builder,
            Err(step) => return Ok(Ensured::Step(step)),
        };
        // A close that landed while configure was in flight cancels unstarted
        // work before the session is created or reopened.
        if self.state()?.is_none_or(|state| {
            state.phase != Phase::Open && !(state.phase == Phase::Closing && state.turn.is_some())
        }) {
            return Ok(Ensured::Step(Step::Progress));
        }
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
            // The session acknowledges again what the one before it took.
            self.kept_acks.take();
            match self.open(head, builder, state, &setup).await? {
                Opened::Session(session) => *session,
                Opened::Step(step) => return Ok(Ensured::Step(step)),
            }
        } else if let Some(seed) = &state.seed {
            let since = self.host.now_ms();
            let seeded = self.host.seed(seed, &state.operation, builder).await;
            setup.add("seed", since, self.host.now_ms());
            match seeded {
                Ok((sessions, session)) => {
                    *self.sessions.borrow_mut() = Rc::new(sessions);
                    self.seed_failures.set(0);
                    self.transaction(|protocol| super::record_created(protocol))?;
                    session
                }
                Err(SeedFailure::Refused(reason)) => {
                    let now = self.host.now_ms();
                    self.transaction(|protocol| super::refuse_seed(protocol, &reason, now))?;
                    return Ok(Ensured::Step(Step::Progress));
                }
                Err(SeedFailure::Transient(error)) => {
                    self.host.report(&format!("line seed: {error}"));
                    let failures = self.seed_failures.get().saturating_add(1);
                    self.seed_failures.set(failures);
                    let (first, cap) = SEED_RETRY_MS;
                    let delay = first.saturating_mul(1_i64 << failures.min(16)).min(cap);
                    return Ok(Ensured::Step(Step::RetryAt(self.host.now_ms() + delay)));
                }
            }
        } else {
            let since = self.host.now_ms();
            let created = builder.create_session(&self.sessions(), create).await;
            setup.add("create", since, self.host.now_ms());
            let CreateSessionOutcome::Created { session, .. } = created.map_err(failure)? else {
                return Err(Error::Protocol("line session create did not attach"));
            };
            self.transaction(|protocol| super::record_created(protocol))?;
            session
        };
        // The configure backoff spans configure and open, so an open that
        // keeps failing on an outage keeps backing off.
        self.transaction(|protocol| super::clear_configure_retry(protocol))?;
        let agent = session.agent().clone();
        *self.session.borrow_mut() = Some(session);
        self.publish_feed().await?;
        let now = self.host.now_ms();
        self.transaction(|protocol| super::finish_recovery(protocol, now))?;
        Ok(Ensured::Ready(agent, setup.summary()))
    }

    async fn open(
        &self,
        mut head: SessionLocator,
        builder: AgentBuilder,
        state: &LineState,
        setup: &SetupTimes,
    ) -> Result<Opened> {
        let mut builder = Some(builder);
        loop {
            let builder = match builder.take() {
                Some(builder) => builder,
                None => match self.configure(state, setup).await? {
                    Ok(builder) => builder,
                    Err(step) => return Ok(Opened::Step(step)),
                },
            };
            self.link_failure.take();
            let attempt = self.opens.get() + 1;
            self.opens.set(attempt);
            let operation = SessionOperationId::new(format!(
                "{}:open:{}:{attempt}",
                self.object.id(),
                self.object.generation()
            ))
            .map_err(failure)?;
            let since = self.host.now_ms();
            let runtime = SessionRuntimeBinding::new(builder);
            let current_account =
                plakous::model::hex_lower(runtime.target_binding().account_binding().bytes());
            let opened = self
                .sessions()
                .open(OpenSessionRequest::new(operation, head, runtime))
                .await;
            setup.add("open", since, self.host.now_ms());
            let outcome = match opened {
                Ok(outcome) => outcome,
                Err(error) => {
                    let runner = self.link_failure.take();
                    self.drop_unowned().await;
                    return self
                        .open_failed(&error, runner, state, &current_account)
                        .await
                        .map(Opened::Step);
                }
            };
            match outcome {
                // A quiescent session ran its last turn to the end, so no
                // tool can still take a journaled call: a call the reset or
                // an unknown outcome left untaken is consumed, and an answer
                // the reconciliation replay brings reaches the model as a
                // steer.
                OpenSessionOutcome::Opened { session, .. } => {
                    self.transaction(|protocol| super::runner::consume_all(protocol))?;
                    return Ok(Opened::Session(Box::new(session)));
                }
                OpenSessionOutcome::RestoredWorking { session, .. } => {
                    return Ok(Opened::Session(Box::new(session)));
                }
                OpenSessionOutcome::RecoveryRequired {
                    retry_after_seconds: Some(seconds),
                    ..
                } => {
                    let delay = i64::try_from(seconds.saturating_mul(1000)).unwrap_or(i64::MAX);
                    return Ok(Opened::Step(Step::RetryAt(
                        self.host.now_ms().saturating_add(delay),
                    )));
                }
                // A reset interrupted a runner call: finalize it from its
                // journal claim, never by running it again.
                OpenSessionOutcome::RecoveryRequired { recovery, .. } => {
                    match self.recover_effect(&recovery).await {
                        Ok(next) => head = next,
                        Err(error) => {
                            self.host.report(&format!("line effect recovery: {error}"));
                            return self
                                .back_off("line session requires operator recovery")
                                .map(Opened::Step);
                        }
                    }
                }
                _ => {
                    return self
                        .back_off("line session requires operator recovery")
                        .map(Opened::Step);
                }
            }
        }
    }

    /// Publishes the committed records the tree has not got. The terminal of
    /// the turn that is [held](Self::held) waits, and what follows it.
    async fn publish_feed(&self) -> Result<()> {
        let _gate = self.publish_gate.lock().await;
        let Some(state) = self.state()? else {
            return Ok(());
        };
        // A cell stores its answer before the call driving it returns, so
        // before any record that call's turn commits later.
        self.take_sent_topology();
        let presentation =
            super::composition::pinned(self.host.database())?.map(CompositionSelection::as_str);
        let mut seq = state.feed_seq;
        let page_size = NonZeroUsize::new(FEED_PAGE).ok_or(Error::Protocol("zero feed page"))?;
        loop {
            let mut request = FeedPageRequest::after(FeedCursor::new(
                state.genesis.session_id(),
                FeedSeq::new(seq),
            ));
            request.max_records = page_size;
            let page = self.sessions().feed_page(request).await.map_err(failure)?;
            let mut records = match page {
                FeedPage::Records { records, .. } => records,
                // The tree asked for records the feed no longer has. It
                // refuses the rest, which stops the node.
                FeedPage::BehindRetention { retained_from, .. } => {
                    seq = retained_from.get().saturating_sub(1);
                    continue;
                }
                _ => return Err(Error::Protocol("unknown line feed page")),
            };
            let held = self.held.borrow().as_ref().and_then(|command| {
                let ends = |record: &FeedRecord| super::ends_turn(record, command);
                records.iter().position(ends)
            });
            records.truncate(held.unwrap_or(records.len()));
            let Some(last) = records.last() else {
                break;
            };
            seq = last.header().seq.get();
            let mut reads = ReadCache::default();
            load_reads(
                &self.sessions(),
                state.genesis.session_id(),
                records.iter().flat_map(plan_reads),
                &mut reads,
            )
            .await
            .map_err(failure)?;
            let now = self.host.now_ms();
            let (_, published) = self.transaction(|protocol| {
                let (timing, unfinished) = (self.timing.borrow(), self.unfinished.borrow());
                let active = state
                    .turn
                    .as_ref()
                    .is_some_and(|turn| turn.command == timing.0);
                super::publish_feed(
                    protocol,
                    &records,
                    &reads,
                    &self.cell_answers.borrow(),
                    presentation,
                    active.then_some((&timing.1, unfinished.as_ref())),
                    now,
                )
            })?;
            self.cell_answers.borrow_mut().drain(..published);
            // A root's prose is the session's history; a child's is its
            // parent's assignment.
            if !state.binding.spawned_child {
                for batch in super::history::history_batches(&state.tree, &records, &reads) {
                    self.host.index_history(&batch);
                }
            }
            for record in &records {
                let recorded_at = i64::try_from(record.header().committed_at_ms).unwrap_or(now);
                for fact in record.facts() {
                    if let plakous::sessions::feed::FeedFact::TurnTerminal {
                        turn_id, usage, ..
                    } = fact
                    {
                        let model = usage.model();
                        self.host.record_usage(&super::super::home::UsageEvent {
                            id: format!("{}:{}", state.line.as_str(), turn_id),
                            account: state.binding.account.clone(),
                            recorded_at,
                            input_tokens: model.input_tokens(),
                            output_tokens: model.output_tokens(),
                            reasoning_tokens: model.reasoning_tokens(),
                            cached_input_tokens: model.cached_input_tokens(),
                            cache_write_tokens: model.cache_write_tokens(),
                            model_calls: usage.model_operations(),
                            cost_micros: model.cost_micros(),
                        });
                    }
                }
            }
            if held.is_some() {
                break;
            }
        }
        // Every record a cell's call has a row from is queued; a page without
        // records carries the steps.
        while !self.nested_calls.borrow().is_empty() {
            let sent = self.cells_sent.get() + 1;
            let msg_id = format!(
                "cells:{}:{}:{sent}",
                state.genesis.session_id(),
                self.object.generation()
            );
            let now = self.host.now_ms();
            let (steps, published) = self.transaction(|protocol| {
                super::publish_cells(
                    protocol,
                    &self.nested_calls.borrow(),
                    &self.cell_answers.borrow(),
                    presentation,
                    &msg_id,
                    now,
                )
            })?;
            self.cells_sent.set(sent);
            self.nested_calls.borrow_mut().drain(..steps);
            self.cell_answers.borrow_mut().drain(..published);
        }
        Ok(())
    }

    async fn build_user_input(
        &self,
        command_id: &str,
        text: &str,
    ) -> std::result::Result<plakous::agent::UserInput, HostError> {
        let images = self.host.command_images(command_id).await?;
        if images.is_empty() {
            return Ok(text.into());
        }
        let mut parts = Vec::with_capacity(1 + images.len());
        if !text.trim().is_empty() {
            parts.push(plakous::agent::UserPart::Text(text.to_owned()));
        }
        for image in images {
            parts.push(plakous::agent::UserPart::Image {
                media_type: image.media_type,
                bytes: image.bytes,
            });
        }
        Ok(plakous::agent::UserInput::new(parts))
    }

    /// Keeps serving the ended turn's `live` work while a steer it sent is
    /// still with the runtime, so the line learns the runtime's answer. The
    /// runtime records every steer it receives: one the line forgot would
    /// be promoted to a turn under a command id the runtime already holds,
    /// which it refuses.
    async fn finish_steer(&self, live: impl Future<Output = impl Sized> + Unpin) {
        if !self.steering.get() {
            return;
        }
        let answered = std::future::poll_fn(|_| {
            if self.steering.get() {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        });
        let _ = select(live, pin!(answered)).await;
    }

    fn settle_steer(
        &self,
        command: &str,
        disposition: CommandAckDisposition,
        receipt: Option<FeedSeq>,
    ) {
        // A recorded rejection consumes the command id. An unrecorded one
        // leaves both the prompt and its images available for promotion.
        if disposition == CommandAckDisposition::Rejected && receipt.is_none() {
            self.host
                .report("line steer rejected without a durable receipt");
            return;
        }
        if let Err(error) = self.transaction(|protocol| {
            super::mark_steer_applied(protocol, command)?;
            protocol.set_timer(
                super::LocalTimerKind::ImageRelease,
                command,
                self.host.now_ms(),
            )
        }) {
            self.host.report(&format!("line mark steer: {error}"));
        }
    }

    async fn serve_steers(&self, agent: &Agent, turn_id: TurnId) {
        let turn_text = turn_id.to_string();
        loop {
            let pending = match self.inspect(|protocol| super::pending_steers(protocol, &turn_text))
            {
                Ok(rows) => rows,
                Err(error) => {
                    self.host.report(&format!("line pending steers: {error}"));
                    Vec::new()
                }
            };
            for steer in pending {
                let Ok(command_id) = CommandId::new(steer.command.as_str()) else {
                    self.host.report("invalid pending steer command id");
                    continue;
                };
                let input = match self.build_user_input(&steer.command, &steer.text).await {
                    Ok(input) => input,
                    Err(error) => {
                        self.host.report(&format!("line steer images: {error}"));
                        continue;
                    }
                };
                self.steering.set(true);
                let sent = agent
                    .command(TurnCommand::Steer {
                        command_id,
                        turn_id,
                        input,
                    })
                    .await;
                self.steering.set(false);
                match sent {
                    Ok(submission) => {
                        let ack = submission.acknowledgement();
                        self.settle_steer(&steer.command, ack.disposition(), ack.feed_seq());
                    }
                    Err(error) => {
                        // Leave applied=0 so a subsequent wake or settle_turn promotes it
                        // cleanly without dropping the user's message.
                        self.host.report(&format!("line steer: {error}"));
                    }
                }
            }
            std::future::poll_fn(|cx| {
                if self.steer_pending.replace(false) {
                    std::task::Poll::Ready(())
                } else {
                    *self.steer_waker.borrow_mut() = Some(cx.waker().clone());
                    std::task::Poll::Pending
                }
            })
            .await;
        }
    }

    async fn run_turn(&self, state: &LineState, agent: &Agent, turn: ActiveTurn) -> Result<Step> {
        // A published fact already names this command: settle it. An earlier
        // activation may have reset before it stored the watch of the jobs
        // the turn left running, so the reopened session's jobs are watched.
        if turn.fact.is_some() {
            return self
                .settle(
                    &turn.command,
                    turn.turn.as_deref(),
                    Some(running_jobs(agent)),
                )
                .await;
        }
        // A turn an earlier activation took is timed from here.
        self.time_turn(&turn.command);
        self.host.cut(LineCut::BeforeStart).await;
        let command_id = CommandId::new(turn.command.as_str()).map_err(failure)?;
        // A host wake or corrective round is the host's instruction, so the
        // runtime records it with a host-wake origin rather than as input.
        let text = self.inspect(|protocol| super::turn_text(protocol, state, &turn))?;
        let start = if turn.instruction {
            TurnCommand::StartInstruction { command_id, text }
        } else {
            match self.build_user_input(&turn.command, &text).await {
                Ok(input) => TurnCommand::Start { command_id, input },
                Err(error) => {
                    self.host.report(&format!("line command images: {error}"));
                    return Err(failure(error));
                }
            }
        };
        // Subscribed before the start, so no commit of the turn falls between
        // the publication below and the first change it reports.
        let feed = match self
            .sessions()
            .subscribe_feed(state.genesis.session_id())
            .await
        {
            Ok(feed) => Some(feed),
            Err(error) => {
                self.host
                    .report(&format!("line feed subscription: {error}"));
                None
            }
        };
        let submission = match agent.command(start).await {
            Ok(submission) => submission,
            Err(error) => return self.refused(&turn.command, Some(error.kind())).await,
        };
        let ack = submission.acknowledgement();
        let turn_id = match (ack.disposition(), ack.turn_id()) {
            (CommandAckDisposition::Rejected, _) | (_, None) => {
                let kind = ack.rejection().map(plakous::agent::ControlError::kind);
                return self.refused(&turn.command, kind).await;
            }
            (_, Some(turn_id)) => turn_id,
        };
        let held = Held::new(self, &turn.command);
        let turn_text = turn_id.to_string();
        self.live_pending.borrow_mut().clear();
        self.live_segment.set(0);
        self.live_begun.set(false);
        self.live_after.set(None);
        self.live_reply.take();
        self.feed_base.set(state.feed_base());
        self.live_waiting.set(false);
        self.activity.reset(state);
        self.transaction(|protocol| {
            super::record_turn(protocol, &turn.command, &turn_text)?;
            super::clear_failures(protocol)
        })?;
        // The tree learns the turn identity from the acceptance it records.
        self.publish_feed().await?;
        self.flush().await;
        if let Some(control) = agent.turn_control(turn_id) {
            *self.running.borrow_mut() = Some((turn.command.clone(), control));
        }
        if let Some(control) = self.interrupt_target()? {
            let _ = control.cancel().await;
        }
        // Both fresh and duplicate starts observe the same result handle.
        // Only a fresh turn carries live events. The feed settles both.
        if let Some(handle) = submission.result().cloned() {
            let mut events = submission
                .into_turn()
                .and_then(|mut turn| turn.take_events().ok());
            let mut live = LiveForwardState::default();
            {
                let result = pin!(handle.result());
                let serve = pin!(futures_util::future::join(
                    self.serve_activity(&state.tree, &turn_text, &state.binding.account),
                    futures_util::future::join5(
                        self.forward_live(&mut events, &mut live, &state.tree, &turn_text),
                        // Boxed: a publication's reads would bloat the turn future.
                        Box::pin(self.serve_feed(feed)),
                        self.serve_topology(),
                        self.serve_tools(),
                        self.serve_steers(agent, turn_id),
                    )
                ));
                if let Either::Left((ended, serve)) = select(result, serve).await {
                    // Only this live error says when a limit resets, so a
                    // line that dies before this never offers it.
                    let resets_at = ended.ok().and_then(|ended| {
                        ended
                            .error()
                            .and_then(plakous::agent::AgentError::model_error)
                            .and_then(plakous::model::ModelError::quota_resets_at)
                    });
                    if let Some(at) = resets_at.filter(|_| !state.binding.spawned_child) {
                        let now = self.host.now_ms();
                        self.transaction(|protocol| {
                            super::publish_limit_reset(protocol, &turn_text, at, now)
                        })?;
                    }
                    self.finish_steer(serve).await;
                }
            }
            // Drain any remaining turn events (live text, ResponseSettled,
            // CompactionFinished, timing marks) buffered before the terminal
            // when handle.result() won select() ahead of forward_live.
            if let Some(mut events) = events {
                self.drain_live_events(&mut events, &mut live, &state.tree, &turn_text, false)
                    .await;
            }
        }
        self.running.borrow_mut().take();
        // Jobs that outlive the turn are watched while the line is idle.
        let running = running_jobs(agent);
        self.send_live(&state.tree, &turn_text, false);
        self.live_pending.borrow_mut().clear();
        // A turn can end before its live events are all read: a wait they
        // would have ended is ended here.
        if self.live_waiting.take() {
            self.send_wait(&state.tree, &turn_text, None);
        }
        self.end_activity(&state.tree);
        // Every event of the turn is read, so its terminal can go.
        let reply = self.live_reply.borrow().clone();
        self.unfinished
            .replace(self.reply.take().unfinished(&turn_text, reply));
        drop(held);
        self.publish_feed().await?;
        if !self.published_fact(&turn.command)? {
            // No terminal is committed: the driver lost ownership. Reopen and
            // let recovery commit the terminal; the start is never re-sent
            // under another identity.
            return Ok(Step::Reopen);
        }
        self.host.cut(LineCut::BeforeSettle).await;
        self.settle(&turn.command, Some(&turn_text), Some(running))
            .await
    }

    /// A start the runtime refused. It settles only when the published feed
    /// records `CommandRejected` for the command.
    async fn refused(&self, command: &str, kind: Option<ControlErrorKind>) -> Result<Step> {
        self.publish_feed().await?;
        if self.published_fact(command)? {
            return self.settle(command, None, None).await;
        }
        if kind.map(start_refusal) == Some(StartRefusal::Reopen) {
            self.drop_session().await;
        }
        self.back_off("the runtime refused the start")
    }

    /// Builds the line's agent with its runner tools. A refusal settles the
    /// line. A transient failure, including runner tools that cannot be
    /// offered yet, defers the next configure without counting toward the
    /// refusal bound.
    async fn configure(
        &self,
        state: &LineState,
        setup: &SetupTimes,
    ) -> Result<std::result::Result<AgentBuilder, Step>> {
        let binding = &state.binding;
        let since = self.host.now_ms();
        let tools = Box::pin(self.tools()).await;
        setup.add("tools", since, self.host.now_ms());
        let configured = match tools {
            Ok(tools) => {
                self.host
                    .configure(binding, tools, state.created, setup)
                    .await
            }
            // A runner whose channels are all in use is waited for on a
            // short pace, apart from the configure backoff.
            Err(Error::Operation(error)) if error.downcast_ref::<RunnerBusy>().is_some() => {
                self.drop_unowned().await;
                return self.wait_for_channel("configure", &error).map(Err);
            }
            Err(error) => Err(ConfigureFailure::Transient(
                format!("runner tools: {error}").into(),
            )),
        };
        if configured.is_err() {
            self.drop_unowned().await;
        }
        let account = &binding.account;
        let (reason, login) = match configured {
            Ok(builder) => return Ok(Ok(builder)),
            Err(ConfigureFailure::Refused(reason)) => {
                self.host
                    .report(&format!("line configure refused: {reason}"));
                let now = self.host.now_ms();
                self.transaction(|protocol| super::refuse_line(protocol, &reason, now))?;
                return Ok(Err(Step::Progress));
            }
            Err(ConfigureFailure::LoginRequired) => (
                format!("{account} needs a sign-in"),
                Some(AccountTarget::from_account(account)),
            ),
            Err(ConfigureFailure::Transient(error)) => (error.to_string(), None),
        };
        self.host.report(&format!("line configure: {reason}"));
        self.mark(TimingPhase::ConfigureRetry, None);
        let now = self.host.now_ms();
        self.transaction(|protocol| super::defer_configure(protocol, &reason, login, now))?;
        Ok(Err(Step::Deferred))
    }

    /// Waits for a free channel on the line's runner, which had none for
    /// its `stage`: the drive tries again on a short pace, apart from the
    /// line's backoffs, and the tree hears once why the turn waits.
    fn wait_for_channel(&self, stage: &str, busy: &dyn std::fmt::Display) -> Result<Step> {
        let reason = format!("waiting for a free channel on the line's runner: {busy}");
        self.host.report(&format!("line {stage}: {reason}"));
        self.mark(TimingPhase::RunnerWait, None);
        let now = self.host.now_ms();
        self.transaction(|protocol| super::defer_busy(protocol, &reason, now))?;
        Ok(Step::Deferred)
    }

    /// Opens a runner channel holding `owner` for a turn on a session still
    /// open from an earlier turn, which gave its channel back since, while
    /// the turn starts beside it. It holds `link_gate` while it opens, so a
    /// tool call that needs the channel first awaits this open rather than
    /// making another, and the turn's settle sees the channel it held. A
    /// runner with no free channel leaves the turn's runner calls to wait
    /// for one, as the turn would have before it started; any other failure
    /// is left to them as any of their calls would meet it.
    async fn prewarm_channel(&self, owner: Option<&LineOwner>) {
        let Some(owner) = owner else {
            return;
        };
        if self.owned_link(Some(owner)).await.is_err() {
            let failure = self.link_failure.take();
            self.channel_busy
                .set(matches!(failure, Some(LinkError::Busy(_))));
            self.host.report(&format!(
                "line runner channel: {}",
                failure.map_or_else(|| "not opened".to_owned(), |error| error.to_string())
            ));
        }
    }

    /// A refused open. One no retry can change refuses the line now, with
    /// its reason; any other backs off within the line's failure bound.
    ///
    /// A reopen reads the line's jobs on its runner. When that read fails,
    /// the open fails as an internal error, which says nothing final about
    /// the line: `runner`, the link failure the open met, tells it apart. A
    /// runner without a free channel is waited for as configure waits for
    /// it; any other runner failure backs off.
    async fn open_failed(
        &self,
        error: &AgentSessionsError,
        runner: Option<LinkError>,
        state: &LineState,
        current_account: &str,
    ) -> Result<Step> {
        let runner = runner.filter(|_| error.kind() == AgentSessionsErrorKind::Internal);
        if let Some(LinkError::Busy(busy)) = &runner {
            return self.wait_for_channel("open", busy);
        }
        let reason = match error.binding_change() {
            Some(change) => format!(
                "the session cannot be reopened: its {change} changed since it was recorded"
            ),
            None => format!("the session cannot be reopened: {error}"),
        };
        self.host.report(&format!("line open: {reason}"));
        // An outage of the credential's authority is no fault of the line:
        // it defers like a configure and never counts toward refusal.
        if error.authority_unavailable() && !open_is_final(error) {
            let now = self.host.now_ms();
            self.transaction(|protocol| super::defer_configure(protocol, &reason, None, now))?;
            return Ok(Step::Deferred);
        }
        if runner.is_some() || !open_is_final(error) {
            return self.back_off(&reason);
        }
        if error.kind() == AgentSessionsErrorKind::IncompatibleBuild && !error.account_changed() {
            return self
                .handle_incompatible_open(state, &reason, current_account)
                .await;
        }
        let now = self.host.now_ms();
        self.transaction(|protocol| super::refuse_line(protocol, &reason, now))?;
        Ok(Step::Progress)
    }

    /// Handles an `IncompatibleBuild` reopen refusal: if the line is a
    /// quiescent, exportable root line on the same underlying provider account
    /// (no mid-turn working checkpoint and no unsettled background processes),
    /// asks the tree to continue the session in place on a fresh compatible
    /// line seeded from its portable history. Otherwise fails closed without
    /// silently crossing an account boundary or offering a dead-end recovery.
    async fn handle_incompatible_open(
        &self,
        state: &LineState,
        reason: &str,
        current_account: &str,
    ) -> Result<Step> {
        let now = self.host.now_ms();
        if state.binding.spawned_child || !state.created {
            self.transaction(|protocol| super::refuse_line_unrecoverable(protocol, reason, now))?;
            return Ok(Step::Progress);
        }
        // Publish any already-committed feed facts first and settle a finished
        // turn (`BeforeSettle` crash) so a completed quiescent session is not
        // misclassified as mid-turn.
        self.publish_feed().await?;
        self.settle_finished_turn().await?;
        let state = self.state()?.unwrap_or_else(|| state.clone());
        let head = state.head;
        if state
            .turn
            .as_ref()
            .is_some_and(|turn| turn.turn.is_some() || turn.fact.is_some())
        {
            let msg = "the session stopped mid-turn on an incompatible build and cannot be recovered in place; start a new session";
            self.transaction(|protocol| super::refuse_line_unrecoverable(protocol, msg, now))?;
            return Ok(Step::Progress);
        }
        let reply = match super::ops::export_history(self, &head.to_string()).await {
            Ok(reply) => reply,
            Err(error) => {
                self.host
                    .report(&format!("line incompatible-open export check: {error}"));
                return self.back_off(reason);
            }
        };
        let now = self.host.now_ms();
        match serde_json::from_str::<ExportReply>(&reply)? {
            ExportReply::Export(export) => {
                if export.history.account != current_account {
                    // An account alias rebound to a different provider account
                    // must still cross an explicit account-move boundary
                    // (spec 02 §4.6), never a silent same-account build upgrade.
                    let msg = "the session cannot be reopened: the provider account changed since this session was recorded";
                    self.transaction(|protocol| super::refuse_line(protocol, msg, now))?;
                    return Ok(Step::Progress);
                }
                self.drop_session().await;
                self.transaction(|protocol| super::refuse_line_for_reseed(protocol, reason, now))?;
            }
            ExportReply::Refused {
                processes,
                reason: export_reason,
            } => {
                let msg = self
                    .unrecoverable_incompatible_reason(head, processes, &export_reason, reason)
                    .await;
                self.transaction(|protocol| super::refuse_line_unrecoverable(protocol, &msg, now))?;
            }
        }
        Ok(Step::Progress)
    }

    /// Settles an active turn whose terminal feed fact was already published
    /// (for example after a crash at `LineCut::BeforeSettle`), scheduling and
    /// attempting durable staged-image cleanup identically to normal settle.
    async fn settle_finished_turn(&self) -> Result<()> {
        let now = self.host.now_ms();
        let settled = self.transaction(|protocol| {
            let Some(turn) = super::state(protocol)?
                .and_then(|state| state.turn)
                .filter(|turn| turn.fact.is_some())
            else {
                return Ok(None);
            };
            super::settle_turn(protocol, &turn.command, turn.turn.as_deref())?;
            protocol.set_timer(
                super::LocalTimerKind::ImageRelease,
                &turn.command,
                now + super::DRIVE_INTERVAL_MS,
            )?;
            Ok(Some(turn.command))
        })?;
        if let Some(command) = settled {
            self.release_images([command.as_str()]).await;
            self.reclaim().await;
        }
        Ok(())
    }

    async fn unrecoverable_incompatible_reason(
        &self,
        head: SessionLocator,
        processes: bool,
        export_reason: &str,
        fallback: &str,
    ) -> String {
        if processes {
            return "the session cannot be reopened on this build while background processes are unsettled; start a new session".to_owned();
        }
        if matches!(self.sessions().head_is_quiescent(head).await, Ok(false))
            || export_reason.contains("unfinished turn")
        {
            return "the session stopped mid-turn on an incompatible build and cannot be recovered in place; start a new session".to_owned();
        }
        fallback.to_owned()
    }

    /// Retries with exponential backoff, or at the bound records a typed
    /// refusal for the tree and stops driving. The count is durable.
    fn back_off(&self, reason: &str) -> Result<Step> {
        let now = self.host.now_ms();
        Ok(
            match self.transaction(|protocol| super::back_off(protocol, reason, now))? {
                super::Backoff::RetryAt(_) => Step::Deferred,
                super::Backoff::Refused => Step::Progress,
            },
        )
    }

    fn published_fact(&self, command: &str) -> Result<bool> {
        Ok(self
            .state()?
            .and_then(|state| state.turn)
            .is_some_and(|turn| {
                turn.command == command
                    && matches!(turn.fact, Some(TurnFact::Rejected | TurnFact::Terminal))
            }))
    }

    /// Settles `command`. A turn that ran stores the watch of the jobs it
    /// left `running` with its settlement; a refused start changes no watch.
    async fn settle(
        &self,
        command: &str,
        turn: Option<&str>,
        running: Option<Vec<u32>>,
    ) -> Result<Step> {
        self.publish_feed().await?;
        // A channel still opening for this turn finishes first, so a turn
        // that ends before its channel opens gives that channel back below.
        drop(self.link_gate.lock().await);
        // A line that runs no next turn soon gives its runner channel back
        // at this renewal, not a third of a lease later: the runner serves a
        // bounded number of channels, and a held one keeps this object in
        // memory. A turn that starts first renews the lease instead, and a
        // line whose jobs still run keeps renewing at its lease's cadence.
        let now = self.host.now_ms();
        let release = self
            .link
            .borrow()
            .is_some()
            .then_some(now + IDLE_RELEASE_MS);
        self.transaction(|protocol| {
            // Only the parent can start another attempt on a child line.
            if let Some(running) = running
                && !super::require_state(protocol)?.binding.spawned_child
            {
                super::jobs::watch_running(protocol, running, now)?;
            }
            super::settle_turn(protocol, command, turn)?;
            // Try before releasing the idle activation. Only a failure or
            // reset should need to wake the line again for cleanup.
            protocol.set_timer(
                super::LocalTimerKind::ImageRelease,
                command,
                now + super::DRIVE_INTERVAL_MS,
            )?;
            if let Some(at) = release
                && !super::runner::busy(protocol)?
            {
                super::runner::arm_renewal(protocol, at)?;
            }
            Ok(())
        })?;
        self.release_images([command]).await;
        self.reclaim().await;
        Ok(Step::Progress)
    }

    /// Runs the recorded manual compaction to its single outcome. The
    /// operation and its first source are durable before the dispatch, so a
    /// resumed compaction reads the facade's receipt instead of paying again.
    async fn compact(&self, state: &LineState) -> Result<Step> {
        let Some(operation) = state.compaction.clone() else {
            return Ok(Step::Progress);
        };
        if let Ensured::Step(step) = self.ensure_session(state).await? {
            return Ok(step);
        }
        let Some(head) = self.session.borrow().as_ref().map(OpenedSession::locator) else {
            return Ok(Step::Reopen);
        };
        let builder = match self.configure(state, &SetupTimes::default()).await? {
            Ok(builder) => builder,
            Err(step) => return Ok(step),
        };
        let source =
            self.transaction(|protocol| super::compaction_source(protocol, &operation, head))?;
        let id = SessionOperationId::new(operation.as_str()).map_err(failure)?;
        // The facade admits only the coding binding's compaction role.
        let runtime = SessionRuntimeBinding::new(builder)
            .with_compaction_output_limit()
            .map_err(failure)?;
        let outcome = self
            .sessions()
            .compact(CompactSessionRequest::new(
                id,
                source,
                CompactReason::Manual,
                runtime,
            ))
            .await;
        let mut failure = None;
        let outcome = match outcome {
            Ok(outcome) => {
                // The transcript's own row is one fixed line for every
                // failure, so the facade's diagnostic reaches the session
                // as its own warning.
                if let CompactSessionOutcome::Failed {
                    diagnostic: Some(diagnostic),
                    ..
                } = &outcome
                {
                    self.host
                        .report(&format!("line compact failed: {diagnostic}"));
                    failure = Some(diagnostic.clone());
                }
                compaction_label(&outcome)
            }
            // Nothing was decided: back off under the same operation up to the
            // failure cap so a stuck compaction cannot wedge queued turns forever.
            Err(error)
                if matches!(
                    error.kind(),
                    AgentSessionsErrorKind::Busy | AgentSessionsErrorKind::OutcomeUnknown
                ) =>
            {
                self.host.report(&format!("line compact: {error}"));
                self.drop_session().await;
                let now = self.host.now_ms();
                return match self
                    .transaction(|protocol| super::back_off_compaction(protocol, &operation, now))?
                {
                    Some(at) => Ok(Step::RetryAt(at)),
                    None => Ok(Step::Progress),
                };
            }
            Err(error) => {
                self.host.report(&format!("line compact refused: {error}"));
                "refused"
            }
        };
        // The successor head is published, and the next turn reopens there.
        self.drop_session().await;
        self.publish_feed().await?;
        let now = self.host.now_ms();
        self.transaction(|protocol| {
            if let Some(diagnostic) = &failure {
                super::publish_compaction_failure(protocol, &operation, diagnostic, now)?;
            }
            super::settle_compaction(protocol, &operation, outcome)
        })?;
        Ok(Step::Progress)
    }

    async fn close(&self) -> Result<Step> {
        self.drop_session().await;
        self.publish_feed().await?;
        self.transaction(|protocol| super::settle_close(protocol))?;
        // A closed line runs nothing again, so it holds no runner channel,
        // whatever its jobs are doing: a deleted session's object may be
        // freed next without closing it. The runner keeps the promoted jobs.
        self.stop_watching()?;
        self.clear_link();
        self.reclaim().await;
        Ok(Step::Idle)
    }

    /// Publishes the turn's commits as they land: each change the store
    /// reports is published and its delivery woken, so the tree projects
    /// tool calls, results and prose before the turn ends. Changes that land
    /// during a publication coalesce into the next one. Only it and
    /// `serve_topology`, for its cells' nested calls, publish during a turn,
    /// one at a time; never completes, and the turn's end drops it.
    async fn serve_feed(&self, feed: Option<FeedSubscription>) {
        let Some(mut feed) = feed else {
            return std::future::pending().await;
        };
        while feed.changed().await.is_ok() {
            if let Err(error) = self.publish_feed().await {
                self.host.report(&format!("line feed: {error}"));
            }
            // This future is dropped when the turn ends; delivery must not
            // run inside it.
            self.host.wake_flush();
        }
        std::future::pending::<()>().await;
    }

    fn record_turn_event(&self, kind: &AgentEventKind, first: &mut bool) {
        match kind {
            AgentEventKind::ModelStarted => {
                self.mark(TimingPhase::ModelStarted, None);
                *first = true;
            }
            AgentEventKind::Model { kind, .. }
                if *first
                    && matches!(
                        kind,
                        NormalizedModelEventKind::TextDelta
                            | NormalizedModelEventKind::ReasoningDelta
                            | NormalizedModelEventKind::ToolInputDelta
                    ) =>
            {
                self.mark(TimingPhase::FirstToken, None);
                *first = false;
            }
            AgentEventKind::ResponseSettled { .. } => self.mark(TimingPhase::ModelEnded, None),
            AgentEventKind::ToolStarted { identity, .. } => self.mark(
                TimingPhase::ToolStarted,
                Some(
                    identity
                        .exposed_name()
                        .unwrap_or(identity.canonical_name())
                        .to_string(),
                ),
            ),
            AgentEventKind::ToolCompleted { identity, .. } => self.mark(
                TimingPhase::ToolEnded,
                Some(
                    identity
                        .exposed_name()
                        .unwrap_or(identity.canonical_name())
                        .to_string(),
                ),
            ),
            // A turn's own compaction that failed: its diagnostic
            // reaches the session as a warning, as a manual one's does.
            AgentEventKind::CompactionFinished {
                workflow_id,
                outcome: CompactionEventOutcome::Failed,
                detail: Some(detail),
                ..
            } => {
                let workflow = plakous::model::hex_lower(workflow_id.as_bytes());
                let now = self.host.now_ms();
                if let Err(error) = self.transaction(|protocol| {
                    super::publish_compaction_failure(protocol, &workflow, detail, now)
                }) {
                    self.host
                        .report(&format!("line compaction notice: {error}"));
                }
                self.host
                    .report(&format!("line turn compaction failed: {detail}"));
            }
            _ => {}
        }
    }

    /// Forwards live text for one turn until its subscription ends. Each
    /// model response is its own segment, so a later round's text never
    /// extends an earlier round's committed prose. The first text of a
    /// segment goes at once; later text is batched by size and age. A
    /// settled response sends its remainder marked settled, before the
    /// runtime commits it. A request sent again after its response broke off
    /// streams from the start, so its text is a new segment, which starts
    /// empty at once in place of the old text. A model request that waits for
    /// a slot in its account's request budget is sent as waiting, and as going
    /// on once its dispatch or response starts.
    async fn forward_live(
        &self,
        events: &mut Option<TurnEvents>,
        live: &mut LiveForwardState,
        tree: &str,
        turn: &str,
    ) {
        let Some(events) = events.as_mut() else {
            return std::future::pending().await;
        };
        self.drain_live_events(events, live, tree, turn, true).await;
        std::future::pending::<()>().await;
    }

    async fn drain_live_events(
        &self,
        events: &mut TurnEvents,
        live: &mut LiveForwardState,
        tree: &str,
        turn: &str,
        allow_cut: bool,
    ) {
        loop {
            let event = match events.recv_delivery().await {
                Ok(EventDelivery::Event(event)) => event,
                Ok(_) => {
                    self.reply.borrow_mut().mark_lost();
                    continue;
                }
                Err(TurnEventError::Closed) => break,
                Err(_) => {
                    self.reply.borrow_mut().mark_lost();
                    break;
                }
            };
            self.record_turn_event(event.kind(), &mut live.first);
            self.activity.observe(&event);
            if matches!(event.kind(), AgentEventKind::ModelStarted) {
                self.live_after
                    .set(event.feed_seq().map(|seq| seq.get() + self.feed_base.get()));
                self.reply.take();
                self.live_reply
                    .replace(event.attempt_id().map(|id| id.to_string()));
            }
            match event.kind() {
                AgentEventKind::ModelRequestQueued { slots } => {
                    self.send_wait(tree, turn, Some(slots));
                    self.mark(
                        TimingPhase::ModelQueued,
                        Some(slots.clone()).filter(|slots| !slots.is_empty()),
                    );
                    self.live_waiting.set(true);
                    continue;
                }
                // A parked dispatch started before it waited, so only what
                // follows the wait ends it.
                AgentEventKind::ModelDispatchStarted
                | AgentEventKind::Model { .. }
                | AgentEventKind::ResponseSettled { .. }
                    if self.live_waiting.get() =>
                {
                    self.send_wait(tree, turn, None);
                    self.mark(TimingPhase::ModelDispatched, None);
                    self.live_waiting.set(false);
                }
                _ => {}
            }
            let delta = match event.kind() {
                AgentEventKind::Model {
                    event: Some(event), ..
                } => match event.as_ref() {
                    ModelEvent::TextDelta(delta) => delta,
                    ModelEvent::Retry(retry) if retry.output_discarded() => {
                        self.reply.take();
                        if live.sent_at.is_none() {
                            continue;
                        }
                        self.live_pending.borrow_mut().clear();
                        self.live_segment.set(self.live_segment.get() + 1);
                        self.live_begun.set(false);
                        self.send_text(tree, turn, "", false);
                        continue;
                    }
                    _ => continue,
                },
                AgentEventKind::ResponseSettled { .. } => {
                    if live.sent_at.is_some() {
                        self.send_live(tree, turn, true);
                        self.live_segment.set(self.live_segment.get() + 1);
                        self.live_begun.set(false);
                        live.sent_at = None;
                    }
                    continue;
                }
                _ => continue,
            };
            self.reply.borrow_mut().push(delta.bytes());
            if allow_cut && !live.streamed {
                self.host.cut(LineCut::Streaming).await;
                live.streamed = true;
            }
            self.live_pending
                .borrow_mut()
                .extend_from_slice(delta.bytes());
            let now = self.host.now_ms();
            if self.live_pending.borrow().len() >= LIVE_BATCH_BYTES
                || live.sent_at.is_none_or(|sent| now - sent >= LIVE_BATCH_MS)
            {
                self.send_live(tree, turn, false);
                live.sent_at = Some(now);
            }
        }
        self.send_live(tree, turn, false);
        if self.live_waiting.take() {
            self.send_wait(tree, turn, None);
        }
    }

    /// Starts timing `command`'s turn unless it is already timed.
    fn time_turn(&self, command: &str) {
        if self.timing.borrow().0 != command {
            *self.timing.borrow_mut() = (command.to_owned(), TurnTiming::default());
            self.mark(TimingPhase::Admitted, None);
        }
    }

    /// Notes when a phase of the timed turn happened.
    fn mark(&self, phase: TimingPhase, detail: Option<String>) {
        let at_ms = u64::try_from(self.host.now_ms()).unwrap_or_default();
        self.timing.borrow_mut().1.push(TurnMark {
            phase,
            at_ms,
            detail,
        });
    }

    /// Tells Home whether the turn's model request waits for an account
    /// slot: `Some` with the budget's label when it starts waiting, `None`
    /// once it goes on.
    fn send_wait(&self, tree: &str, turn: &str, slots: Option<&str>) {
        let delta = match slots {
            Some(slots) => json!({"kind": "queued", "turn": turn, "slots": slots}),
            None => json!({"kind": "started", "turn": turn}),
        };
        self.project(tree, &self.wait_revision, delta);
    }

    /// Sends the pending live text of the current segment. A settled send
    /// goes even without text: it tells Home the segment is complete.
    fn send_live(&self, tree: &str, turn: &str, settled: bool) {
        let text = {
            let mut pending = self.live_pending.borrow_mut();
            let valid = match std::str::from_utf8(&pending) {
                Ok(text) => text.len(),
                Err(error) => error.valid_up_to(),
            };
            if valid == 0 && !settled {
                return;
            }
            let text = String::from_utf8_lossy(&pending[..valid]).into_owned();
            pending.drain(..valid);
            text
        };
        self.send_text(tree, turn, &text, settled);
    }

    /// Sends `text` as the next of the current segment. The first send says
    /// so: batches can be lost or overtake each other, and Home shows only
    /// text it holds from the segment's start on.
    fn send_text(&self, tree: &str, turn: &str, text: &str, settled: bool) {
        let mut delta = json!({
            "kind": "text",
            "turn": turn,
            "segment": self.live_segment.get(),
            "first": !self.live_begun.replace(true),
            "after": self.live_after.get(),
            "reply": *self.live_reply.borrow(),
            "text": text,
        });
        if settled {
            delta["settled"] = json!(true);
        }
        self.project(tree, &self.live_revision, delta);
    }

    fn project(&self, tree: &str, sequence: &Cell<u64>, delta: serde_json::Value) {
        let counter = sequence.get() + 1;
        sequence.set(counter);
        // Strictly increasing across activations and exact in a JS Number.
        let revision = (self.object.generation() << 24) | (counter & 0xff_ffff);
        self.host.live(&TreeProjection {
            proto: LINE_REVISION,
            stream: Stream {
                src: self.object.id().to_owned(),
                dst: tree.to_owned(),
            },
            revision,
            body: vec![delta],
        });
    }

    /// Delivers committed facts to the tree, acknowledging receipts in order.
    /// A failed due redelivery backs the next one off; the alarm retries.
    pub async fn flush(&self) {
        if self.flushing.replace(true) {
            self.flush_again.set(true);
            return;
        }
        // A dropped flush must not leave the outbox marked as flushing.
        let _flushing = Flushing(&self.flushing);
        loop {
            self.flush_again.set(false);
            if let Err(error) = self.flush_once().await {
                self.host.report(&format!("line outbox: {error}"));
            }
            if !self.flush_again.get() {
                break;
            }
        }
    }

    async fn flush_once(&self) -> Result<()> {
        loop {
            let batch = self.inspect(|protocol| {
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
            let (settled, resend) = self.transaction(|protocol| {
                let mut settled = 0;
                let mut resend = false;
                for delivery in &deliveries {
                    if let Delivery::Receipt(receipt) = delivery
                        && protocol.acknowledge(
                            receipt,
                            now + FIRST_RETRY_MS,
                            |protocol, envelope, receipt| {
                                resend |= super::rewind_feed(protocol, receipt)?;
                                super::recheck_reported(protocol, &envelope.msg_id, now)?;
                                super::clear_unaccepted_upgrade_hold(
                                    protocol, envelope, receipt, now,
                                )?;
                                super::record_topology_receipt(protocol, envelope, receipt)
                            },
                        )? == Acknowledgement::Settled
                    {
                        settled += 1;
                    }
                }
                Ok((settled, resend))
            })?;
            self.answer_topology();
            if resend {
                self.publish_feed().await?;
            }
            if settled == 0 {
                self.retry(&tree, first)?;
                return Ok(());
            }
            self.host.delivery_settled();
        }
    }

    /// Delivers committed facts to the tree now, ahead of any redelivery
    /// backoff, and answers whether the line runs no turn. A turn can end
    /// here while its terminal still waits out a failed delivery's backoff.
    ///
    /// # Errors
    /// Returns an error if SQL fails.
    pub async fn deliver_now(&self) -> Result<bool> {
        self.flush().await;
        Ok(self.state()?.is_none_or(|state| {
            state.turn.as_ref().is_none_or(|turn| {
                turn.held
                    || (turn.turn.is_none()
                        && turn.fact.is_none()
                        && self.running.borrow().is_none())
            })
        }))
    }

    /// Moves the head's redelivery back by the consecutive failures once a
    /// due redelivery failed. A delivery that fails earlier, as each commit
    /// of a turn tries one, keeps the schedule: an outage the turn's end
    /// runs into costs the next scheduled retry, and only one that outlasts
    /// scheduled retries backs off further.
    fn retry(&self, tree: &str, seq: i64) -> Result<()> {
        let now = self.host.now_ms();
        if !self.inspect(|protocol| protocol.redelivery_due(tree, now))? {
            return Ok(());
        }
        self.back_off_delivery(tree, seq, now)
    }

    fn back_off_delivery(&self, tree: &str, seq: i64, now: i64) -> Result<()> {
        let failures = self.host.delivery_failed();
        let deadline = now + redelivery_delay_ms(failures);
        self.transaction(|protocol| protocol.retry_at(tree, seq, deadline).map(|_| ()))
    }
}

#[cfg(test)]
mod tests;
