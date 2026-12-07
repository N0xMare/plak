//! One evaluator thread that drives in-process cells for one session.
//!
//! The thread owns the interpreter: a fresh djs VM per JavaScript cell, or
//! one micro-monty session whose globals persist across Python cells. The
//! engines run in fuel slices, so the thread sees host commands and a stop
//! request between slices however long a cell computes.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;
use tokio::sync::{Mutex, mpsc, oneshot, watch};

use super::{CellOutcome, CellPrelude, CellValue, Language, OutputItem};
use crate::codemode::{
    Cell, JavaScriptCell, JavaScriptSetup, Limits, MAX_CELL_VALUE_DEPTH, PythonSession, Request,
    Settings, Status, json_depth,
};

/// Host commands a thread may have queued.
const COMMAND_QUEUE_ITEMS: usize = 64;
/// Events the thread may queue before it waits for the session to read.
const EVENT_QUEUE_ITEMS: usize = 256;
/// How long a stop waits for the thread to finish its slice and exit.
const STOP_SETTLE: Duration = Duration::from_secs(2);
/// How often an idle thread looks at its stop flag.
const IDLE_POLL: Duration = Duration::from_millis(50);

/// One event of a running cell, in the order the thread produced it.
#[derive(Debug)]
pub(crate) enum CellEvent {
    /// A nested tool call awaiting a correlated result.
    NestedCall {
        cell: u64,
        call: u64,
        name: String,
        input: Value,
    },
    /// One ordered output item.
    Output { cell: u64, item: OutputItem },
    /// The cell waits on these nested calls (Python).
    Waiting { cell: u64, calls: Vec<u64> },
    /// The cell parked at a yield until the host resumes it (JavaScript).
    Yielded { cell: u64 },
    /// The cell's one terminal.
    Done { cell: u64, outcome: CellOutcome },
}

impl CellEvent {
    /// The cell the event names.
    pub(crate) const fn cell(&self) -> u64 {
        match self {
            Self::NestedCall { cell, .. }
            | Self::Output { cell, .. }
            | Self::Waiting { cell, .. }
            | Self::Yielded { cell }
            | Self::Done { cell, .. } => *cell,
        }
    }
}

/// What one nested result delivery proved about the evaluator.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum NestedDeliveryOutcome {
    /// The cell took the exact correlated result.
    Accepted,
    /// The result named no pending call of the cell; the cell is undisturbed.
    Refused(String),
    /// The result never reached the cell.
    NotDelivered(String),
    /// The cell ended before it observed the result.
    NotObserved(String),
    /// The evaluator was lost with the result handed over.
    Lost(String),
}

enum Command {
    Start {
        cell: u64,
        source: String,
        prelude: CellPrelude,
        window: Option<u64>,
    },
    Result {
        cell: u64,
        call: u64,
        outcome: Result<CellValue, String>,
        ack: oneshot::Sender<NestedDeliveryOutcome>,
    },
    Resume {
        cell: u64,
        window: u64,
    },
    Shutdown,
}

/// The parent side of one evaluator thread.
pub(crate) struct CellClient {
    commands: std_mpsc::SyncSender<Command>,
    events: Mutex<mpsc::Receiver<CellEvent>>,
    loss: watch::Receiver<Option<String>>,
    loss_tx: Arc<watch::Sender<Option<String>>>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
    stopped: Mutex<Option<Result<(), String>>>,
}

impl CellClient {
    /// Starts the evaluator thread for `language`.
    ///
    /// # Errors
    /// The thread could not be started.
    pub(crate) fn spawn(language: Language) -> Result<Self, String> {
        let (commands, command_rx) = std_mpsc::sync_channel(COMMAND_QUEUE_ITEMS);
        let (event_tx, events) = mpsc::channel(EVENT_QUEUE_ITEMS);
        let (loss_tx, loss) = watch::channel(None);
        let loss_tx = Arc::new(loss_tx);
        let stop = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            language,
            commands: command_rx,
            events: event_tx,
            stop: Arc::clone(&stop),
            python: None,
        };
        let thread_loss = Arc::clone(&loss_tx);
        let thread = thread::Builder::new()
            .name(format!("plakous-cell-{}", language.engine()))
            .spawn(move || {
                let ended = worker
                    .run()
                    .err()
                    .unwrap_or_else(|| "cell worker stopped".into());
                thread_loss.send_if_modified(|loss| {
                    let unset = loss.is_none();
                    if unset {
                        *loss = Some(ended);
                    }
                    unset
                });
            })
            .map_err(|error| format!("failed to start the cell evaluator thread: {error}"))?;
        Ok(Self {
            commands,
            events: Mutex::new(events),
            loss,
            loss_tx,
            stop,
            thread: Mutex::new(Some(thread)),
            stopped: Mutex::new(None),
        })
    }

    /// Starts one cell; `window` is the engine-parked yield interval.
    ///
    /// # Errors
    /// The evaluator is gone or its command queue is full.
    pub(crate) fn start_cell(
        &self,
        cell: u64,
        source: &str,
        prelude: CellPrelude,
        window: Option<u64>,
    ) -> Result<(), String> {
        self.send(Command::Start {
            cell,
            source: source.to_owned(),
            prelude,
            window,
        })
    }

    /// Resumes an engine-parked yield for another window.
    ///
    /// # Errors
    /// The evaluator is gone or its command queue is full.
    pub(crate) fn resume(&self, cell: u64, window: u64) -> Result<(), String> {
        self.send(Command::Resume { cell, window })
    }

    /// Delivers a nested outcome and waits for the cell's answer.
    pub(crate) async fn deliver(
        &self,
        cell: u64,
        request: u64,
        outcome: Result<CellValue, String>,
    ) -> NestedDeliveryOutcome {
        let (ack, answer) = oneshot::channel();
        if let Err(error) = self.send(Command::Result {
            cell,
            call: request,
            outcome,
            ack,
        }) {
            return NestedDeliveryOutcome::NotDelivered(error);
        }
        tokio::select! {
            biased;
            answer = answer => answer.unwrap_or_else(|_| {
                NestedDeliveryOutcome::Lost("cell result acknowledgement lost".into())
            }),
            loss = self.wait_loss() => NestedDeliveryOutcome::Lost(loss),
        }
    }

    /// Whether the evaluator was stopped or killed.
    pub(crate) fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Whether the evaluator is already lost.
    pub(crate) fn is_lost(&self) -> bool {
        self.loss.borrow().is_some()
    }

    /// The evaluator's loss, once it happens.
    pub(crate) async fn wait_loss(&self) -> String {
        let mut loss = self.loss.clone();
        loop {
            if let Some(error) = loss.borrow().clone() {
                return error;
            }
            if loss.changed().await.is_err() {
                return "cell worker control closed".into();
            }
        }
    }

    /// The next cell event, or the evaluator's loss once its queued events
    /// are drained.
    pub(crate) async fn read_event(&self) -> Result<CellEvent, String> {
        let mut events = self.events.lock().await;
        tokio::select! {
            biased;
            event = events.recv() => event.ok_or_else(|| {
                self.loss.borrow().clone().unwrap_or_else(|| "cell worker closed".into())
            }),
            loss = self.wait_loss() => Err(loss),
        }
    }

    /// Stops the evaluator and joins its thread within the settle bound.
    ///
    /// # Errors
    /// A thread that did not finish its slice in time, or that panicked, or
    /// an evaluator already killed.
    pub(crate) async fn stop(&self) -> Result<(), String> {
        self.stop_with(None).await
    }

    /// Stops the evaluator with `reason` as its sticky loss: a later stop
    /// reports it.
    pub(crate) async fn kill(&self, reason: &str) {
        self.loss_tx.send_if_modified(|loss| {
            let unset = loss.is_none();
            if unset {
                *loss = Some(reason.to_owned());
            }
            unset
        });
        let _ = self.stop_with(Some(reason)).await;
    }

    async fn stop_with(&self, killed: Option<&str>) -> Result<(), String> {
        let mut stopped = self.stopped.lock().await;
        if let Some(receipt) = stopped.as_ref() {
            return receipt.clone();
        }
        self.stop.store(true, Ordering::Release);
        let _ = self.commands.try_send(Command::Shutdown);
        // Nobody reads events any more: a thread blocked on a full queue
        // sees the closed channel and exits.
        self.events.lock().await.close();
        let receipt = match (self.join().await, killed) {
            (Ok(()), None) => Ok(()),
            (Ok(()), Some(reason)) => Err(reason.to_owned()),
            (Err(error), None) => Err(error),
            (Err(error), Some(reason)) => Err(format!("{reason}; {error}")),
        };
        *stopped = Some(receipt.clone());
        receipt
    }

    async fn join(&self) -> Result<(), String> {
        let mut owner = self.thread.lock().await;
        let deadline = tokio::time::Instant::now() + STOP_SETTLE;
        while owner.as_ref().is_some_and(|thread| !thread.is_finished()) {
            if tokio::time::Instant::now() >= deadline {
                return Err("cell worker did not stop within 2s".into());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        match owner.take().map(thread::JoinHandle::join) {
            Some(Err(_)) => Err("cell worker panicked".into()),
            _ => Ok(()),
        }
    }

    fn send(&self, command: Command) -> Result<(), String> {
        if let Some(loss) = self.loss.borrow().as_ref() {
            return Err(loss.clone());
        }
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                std_mpsc::TrySendError::Full(_) => "resource limit: cell command queue".into(),
                std_mpsc::TrySendError::Disconnected(_) => "cell worker closed".into(),
            })
    }
}

impl Drop for CellClient {
    fn drop(&mut self) {
        // The thread notices at its next slice and exits; nothing joins it.
        self.stop.store(true, Ordering::Release);
        let _ = self.commands.try_send(Command::Shutdown);
    }
}

/// The evaluator thread's state between cells.
struct Worker {
    language: Language,
    commands: std_mpsc::Receiver<Command>,
    events: mpsc::Sender<CellEvent>,
    stop: Arc<AtomicBool>,
    /// The Python interpreter whose globals persist across cells.
    python: Option<PythonSession>,
}

/// Whether a JavaScript cell is parked, and by what.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Parked {
    No,
    /// Its yield window elapsed.
    Window,
    /// It called `yield_control()`.
    Explicit,
}

/// One running cell.
struct Running {
    id: u64,
    cell: Cell,
    /// Open tool calls.
    open: BTreeSet<u64>,
    /// Open timers and when they are due.
    timers: BTreeMap<u64, Instant>,
    /// When an engine-parked cell next parks by itself.
    deadline: Option<Instant>,
    parked: Parked,
    /// Whether the current wait was reported.
    waiting_sent: bool,
}

impl Worker {
    fn run(mut self) -> Result<(), String> {
        loop {
            match self.next_command(None)? {
                Some(Command::Start {
                    cell,
                    source,
                    prelude,
                    window,
                }) => self.execute(cell, &source, prelude, window)?,
                Some(Command::Result { ack, .. }) => {
                    let _ = ack.send(NestedDeliveryOutcome::NotObserved(
                        "the cell had already ended when its result was delivered".into(),
                    ));
                }
                Some(Command::Resume { .. }) | None => {}
                Some(Command::Shutdown) => return Ok(()),
            }
        }
    }

    /// The next command, waiting until `until` (or for ever). `None` when the
    /// wait ended without one.
    fn next_command(&self, until: Option<Instant>) -> Result<Option<Command>, String> {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Ok(Some(Command::Shutdown));
            }
            let wait = until.map_or(IDLE_POLL, |until| {
                until
                    .saturating_duration_since(Instant::now())
                    .min(IDLE_POLL)
            });
            match self.commands.recv_timeout(wait) {
                Ok(command) => return Ok(Some(command)),
                Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                    return Ok(Some(Command::Shutdown));
                }
                Err(std_mpsc::RecvTimeoutError::Timeout) => {
                    if until.is_some_and(|until| Instant::now() >= until) {
                        return Ok(None);
                    }
                }
            }
        }
    }

    fn emit(&self, event: CellEvent) -> Result<(), String> {
        self.events
            .blocking_send(event)
            .map_err(|_| "cell event delivery unavailable".to_owned())
    }

    fn start(&mut self, source: &str, prelude: CellPrelude) -> Result<Cell, String> {
        let engine = |error: crate::codemode::Error| error.to_string();
        Ok(match (self.language, prelude) {
            (Language::JavaScript, CellPrelude::JavaScript { tools, stored }) => {
                let setup = JavaScriptSetup {
                    tools,
                    stored,
                    input: Value::Null,
                };
                Cell::JavaScript(Box::new(
                    JavaScriptCell::start(source, &setup, Settings::new(Limits::JAVASCRIPT))
                        .map_err(engine)?,
                ))
            }
            (Language::Python, CellPrelude::Python { bootstrap }) => {
                let mut session = match self.python.take() {
                    Some(session) => session,
                    None => PythonSession::new(bootstrap, Settings::new(Limits::PYTHON))
                        .map_err(engine)?,
                };
                session.start(source).map_err(engine)?;
                Cell::Python(Box::new(session))
            }
            (Language::Python, CellPrelude::PythonFresh { bootstrap }) => {
                let mut session = match self.python.take() {
                    Some(mut session) => {
                        session.reset(Some(bootstrap)).map_err(engine)?;
                        session
                    }
                    None => PythonSession::new(Some(bootstrap), Settings::new(Limits::PYTHON))
                        .map_err(engine)?,
                };
                session.start(source).map_err(engine)?;
                Cell::Python(Box::new(session))
            }
            _ => return Err("a cell prelude names another engine".into()),
        })
    }

    fn execute(
        &mut self,
        id: u64,
        source: &str,
        prelude: CellPrelude,
        window: Option<u64>,
    ) -> Result<(), String> {
        let cell = self.start(source, prelude)?;
        let mut running = Running {
            id,
            cell,
            open: BTreeSet::new(),
            timers: BTreeMap::new(),
            deadline: window.map(arm),
            parked: Parked::No,
            waiting_sent: false,
        };
        let result = self.drive(&mut running);
        if let Cell::Python(session) = running.cell {
            self.python = Some(*session);
        }
        result
    }

    fn drive(&mut self, running: &mut Running) -> Result<(), String> {
        loop {
            if running.parked != Parked::No {
                let command = self.next_command(None)?;
                if !self.command(running, command)? {
                    return Ok(());
                }
                continue;
            }
            let status = running.cell.run();
            self.forward(running)?;
            let wait = match status {
                Status::Done(completion) => {
                    let generation_lost =
                        matches!(&running.cell, Cell::Python(session) if session.is_poisoned());
                    let outcome = match completion.error {
                        Some(message) => CellOutcome::Failed {
                            message,
                            stored: completion.stored,
                            generation_lost,
                        },
                        None => CellOutcome::Completed {
                            value: completion.value,
                            stored: completion.stored,
                        },
                    };
                    self.emit(CellEvent::Done {
                        cell: running.id,
                        outcome,
                    })?;
                    return Ok(());
                }
                Status::Yielded => {
                    running.parked = Parked::Explicit;
                    self.emit(CellEvent::Yielded { cell: running.id })?;
                    continue;
                }
                Status::Running => false,
                Status::Waiting => {
                    if self.language == Language::Python && !running.waiting_sent {
                        running.waiting_sent = true;
                        self.emit(CellEvent::Waiting {
                            cell: running.id,
                            calls: running.open.iter().copied().collect(),
                        })?;
                    }
                    true
                }
            };
            Self::fire_timers(running);
            if running
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                running.deadline = None;
                running.parked = Parked::Window;
                self.emit(CellEvent::Yielded { cell: running.id })?;
                continue;
            }
            // A computing cell only looks at queued commands; a waiting one
            // sleeps until a command, a timer or its yield window.
            let until = wait.then(|| {
                running
                    .timers
                    .values()
                    .copied()
                    .chain(running.deadline)
                    .min()
            });
            let command = match until {
                Some(until) => self.next_command(until)?,
                None => match self.commands.try_recv() {
                    Ok(command) => Some(command),
                    Err(std_mpsc::TryRecvError::Empty) => self
                        .stop
                        .load(Ordering::Acquire)
                        .then_some(Command::Shutdown),
                    Err(std_mpsc::TryRecvError::Disconnected) => Some(Command::Shutdown),
                },
            };
            if !self.command(running, command)? {
                return Ok(());
            }
        }
    }

    /// Applies one command to the running cell; false once the thread must
    /// end.
    fn command(&mut self, running: &mut Running, command: Option<Command>) -> Result<bool, String> {
        match command {
            Some(Command::Shutdown) => return Ok(false),
            Some(Command::Start { .. }) => return Err("cell is already active".into()),
            Some(Command::Resume { cell, window }) if cell == running.id => {
                match running.parked {
                    Parked::Explicit => {
                        if let Cell::JavaScript(cell) = &mut running.cell {
                            cell.resume_yield();
                        }
                    }
                    Parked::Window | Parked::No => {}
                }
                running.parked = Parked::No;
                running.deadline = Some(arm(window));
            }
            None | Some(Command::Resume { .. }) => {}
            Some(Command::Result {
                cell,
                call,
                outcome,
                ack,
            }) => {
                let _ = ack.send(self.deliver(running, cell, call, outcome));
            }
        }
        Ok(true)
    }

    fn deliver(
        &self,
        running: &mut Running,
        cell: u64,
        request: u64,
        outcome: Result<CellValue, String>,
    ) -> NestedDeliveryOutcome {
        if cell != running.id {
            return NestedDeliveryOutcome::NotObserved(
                "the cell had already ended when its result was delivered".into(),
            );
        }
        if !running.open.contains(&request) {
            return NestedDeliveryOutcome::Refused(format!("no pending nested call {request}"));
        }
        if self.language == Language::JavaScript
            && let Ok(value) = &outcome
            && let Err(error) = Value::try_from(value.clone())
        {
            return NestedDeliveryOutcome::NotDelivered(error);
        }
        match running.cell.resolve(request, outcome) {
            Ok(()) => {
                running.open.remove(&request);
                running.waiting_sent = false;
                NestedDeliveryOutcome::Accepted
            }
            Err(error) => NestedDeliveryOutcome::Refused(error.to_string()),
        }
    }

    /// Sends the cell's new output and requests to the session.
    fn forward(&self, running: &mut Running) -> Result<(), String> {
        for item in running.cell.take_output() {
            self.emit(CellEvent::Output {
                cell: running.id,
                item,
            })?;
        }
        for request in running.cell.take_requests() {
            match request {
                Request::Tool {
                    call, ref input, ..
                } if json_depth(input) > MAX_CELL_VALUE_DEPTH => {
                    let refusal = format!(
                        "nested call input nests deeper than {MAX_CELL_VALUE_DEPTH} levels"
                    );
                    running
                        .cell
                        .resolve(call, Err(refusal))
                        .map_err(|error| error.to_string())?;
                }
                Request::Tool { call, tool, input } => {
                    running.open.insert(call);
                    running.waiting_sent = false;
                    self.emit(CellEvent::NestedCall {
                        cell: running.id,
                        call,
                        name: tool,
                        input,
                    })?;
                }
                Request::Timer { call, delay_ms } => {
                    running.timers.insert(call, arm(delay_ms));
                }
            }
        }
        Ok(())
    }

    fn fire_timers(running: &mut Running) {
        let now = Instant::now();
        let due: Vec<_> = running
            .timers
            .iter()
            .filter(|(_, due)| **due <= now)
            .map(|(call, _)| *call)
            .collect();
        for call in due {
            running.timers.remove(&call);
            let _ = running.cell.resolve(call, Ok(CellValue::Null));
        }
    }
}

fn arm(window_ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(window_ms)
}
