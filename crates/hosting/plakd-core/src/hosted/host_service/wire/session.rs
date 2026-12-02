//! One session's wire side shared by many connections: its host service,
//! fed by a pump thread that is the session's only observation consumer,
//! and a change signal the connections wait on. A connection that leaves
//! detaches; the session runs until it ends on its own. When the session
//! switches to another (`/new`, `/resume`, a rebind), every attachment ends
//! with `moved` naming the new session's root and the service serves that
//! session; a later connection is welcomed to it.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use crate::hosted::error::{CliFailure, CliResult};
#[cfg(any(test, feature = "test-support"))]
use plakous_host_protocol::SessionIntent;
use plakous_host_protocol::wire::{ClientFrame, HostFrame, NodeAddress};
use plakous_host_protocol::{
    IntentSender, ObservationReceiver, ProtocolExtension, SessionObservation,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::sync::watch;

use super::super::{AttachmentCount, HostService, TreeNodes};
use super::served::{self, ServedSession, Shared};
use super::{ATTACHMENT_CAPACITY, Face, Leave, LostTranscripts, POLL, WireConnection};

/// A session served to any number of connections over time.
pub struct WireSession<P: ProtocolExtension> {
    pub(super) root_transcript: Option<crate::hosted::runtime::RootTranscript>,
    runner_pending: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    actions: IntentSender<P>,
    served: Shared<P>,
    changes: watch::Receiver<u64>,
    notify: watch::Sender<u64>,
    ended: Arc<AtomicBool>,
    /// Bumped by each `release_session`: every connection attached before
    /// it detaches.
    releases: std::sync::atomic::AtomicU64,
    attachments: AttachmentCount,
    reopening: AtomicBool,
    lifecycle_retired: AtomicBool,
}

fn directory_event<P: ProtocolExtension>(event: &SessionObservation<P>) -> bool {
    matches!(
        event,
        SessionObservation::Binding { .. }
            | SessionObservation::SetBusy(_)
            | SessionObservation::Processes { .. }
            | SessionObservation::ContextCapacityRecovery(_)
            | SessionObservation::ApprovalRequired { .. }
            | SessionObservation::ApprovalResolved { .. }
            | SessionObservation::CredentialWait { .. }
            | SessionObservation::TurnLifecycle(_)
            | SessionObservation::SessionOpening
            | SessionObservation::SessionOpened { .. }
            | SessionObservation::TopologyNavigatorSnapshot(_)
    )
}

impl<P: ProtocolExtension> std::fmt::Debug for WireSession<P> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WireSession")
            .finish_non_exhaustive()
    }
}

impl<P: ProtocolExtension> WireSession<P> {
    /// Read-only runner debt projected after durable cancellation.
    #[must_use]
    pub fn with_runner_pending(
        mut self,
        pending: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Self {
        self.runner_pending = pending;
        self
    }
    /// Serves the session `session_id` that `actions` sends to and `events`
    /// observes, whose root node is `root`, starting its pump; `roots` finds
    /// the root of a session it switches to. A switch whose root cannot be
    /// found ends the service as the session's end does.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub fn start(
        root: NodeAddress,
        session_id: String,
        actions: IntentSender<P>,
        events: ObservationReceiver<P>,
        roots: impl Fn(&str) -> Option<NodeAddress> + Send + Sync + 'static,
    ) -> Self
    where
        P: 'static,
        P::Intent: Send,
        P::Observation: Send,
    {
        Self::start_counted(
            root,
            session_id,
            actions,
            events,
            roots,
            &AttachmentCount::default(),
        )
    }

    /// [`Self::start`], its service counting its attachments into
    /// `attachments`, which the session's residency reads.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub fn start_counted(
        root: NodeAddress,
        session_id: String,
        actions: IntentSender<P>,
        events: ObservationReceiver<P>,
        roots: impl Fn(&str) -> Option<NodeAddress> + Send + Sync + 'static,
        attachments: &AttachmentCount,
    ) -> Self
    where
        P: 'static,
        P::Intent: Send,
        P::Observation: Send,
    {
        Self::start_counted_filtered(root, session_id, actions, events, roots, attachments, None)
    }

    pub(super) fn start_counted_filtered(
        root: NodeAddress,
        session_id: String,
        actions: IntentSender<P>,
        events: ObservationReceiver<P>,
        roots: impl Fn(&str) -> Option<NodeAddress> + Send + Sync + 'static,
        attachments: &AttachmentCount,
        filter: Option<super::ObservationFilter<P>>,
    ) -> Self
    where
        P: 'static,
        P::Intent: Send,
        P::Observation: Send,
    {
        let service = HostService::new(actions.clone(), root.clone(), ATTACHMENT_CAPACITY)
            .with_nodes(Arc::new(TreeNodes::new(root.tree_id)))
            .with_attachment_count(attachments);
        let mut recovery =
            super::super::test_open_observations::OpeningRecovery::selected(&session_id, &service);
        let served = ServedSession::shared(session_id, Box::new(roots), service);
        let (notify, changes) = watch::channel(0_u64);
        let wake = notify.clone();
        actions.on_stop_settled(move || {
            wake.send_modify(|revision| *revision = revision.wrapping_add(1));
        });
        let ended = Arc::new(AtomicBool::new(false));
        let pumped = Arc::clone(&served);
        let pump_ended = Arc::clone(&ended);
        let host_notify = notify.clone();
        let directory = attachments.clone();
        // The pump is the session's only observation consumer; it ends
        // with the session's observations and is never joined.
        thread::spawn(move || {
            let mut lost = LostTranscripts::default();
            let mut batch = Vec::with_capacity(16);
            loop {
                match events.recv_timeout(POLL) {
                    Ok(event) => {
                        use super::super::fanout::Publication;
                        batch.extend(
                            std::iter::once(event)
                                .chain(events.try_iter().take(15))
                                .filter(|event| filter.is_none_or(|allows| allows(event)))
                                .map(Publication::prepare),
                        );
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        served::lock(&pumped).end();
                        pump_ended.store(true, Ordering::Release);
                        notify.send_modify(|revision| *revision = revision.wrapping_add(1));
                        directory.directory_changed();
                        return;
                    }
                }
                if recovery
                    .as_mut()
                    .is_some_and(|hold| hold.interleave(&mut batch))
                {
                    recovery = None;
                }
                if batch.is_empty() {
                    continue;
                }
                let mut guard = served::lock(&pumped);
                let mut affects_directory = false;
                let mut found = true;
                for publication in batch.drain(..) {
                    affects_directory |= directory_event(&publication.observation);
                    found &= guard.observe(publication);
                }
                lost.check(&guard.service(), &events);
                drop(guard);
                if !found {
                    pump_ended.store(true, Ordering::Release);
                }
                notify.send_modify(|revision| *revision = revision.wrapping_add(1));
                if affects_directory || !found {
                    directory.directory_changed();
                }
            }
        });
        Self {
            runner_pending: None,
            actions,
            served,
            changes,
            notify: host_notify,
            ended,
            releases: std::sync::atomic::AtomicU64::new(0),
            attachments: attachments.clone(),
            reopening: AtomicBool::new(false),
            lifecycle_retired: AtomicBool::new(false),
            root_transcript: None,
        }
    }

    /// The served session's root node: the opened session's, or the one it
    /// last switched to.
    #[must_use]
    pub fn root(&self) -> NodeAddress {
        served::lock(&self.served).root().clone()
    }

    /// The served session: the opened one, or the one it last switched to.
    #[must_use]
    pub fn session_id(&self) -> String {
        served::lock(&self.served).session().to_owned()
    }

    pub(super) fn viewport_read(
        &self,
        node: &NodeAddress,
        generation: u64,
    ) -> Option<super::ViewportRead> {
        served::lock(&self.served).viewport_read(node, generation)
    }

    pub(super) fn request_root_attachment_repair(&self) -> Option<std::time::Instant> {
        served::lock(&self.served)
            .service()
            .request_root_attachment_repair()
    }

    #[cfg(test)]
    pub(super) fn with_pump_paused(&self, f: impl FnOnce()) {
        let _guard = served::lock(&self.served);
        f();
    }

    /// Publishes host-owned observations to the currently served generation,
    /// waking its connections just as a session observation does. A later
    /// session switch does not redirect a retained publisher.
    #[must_use]
    pub fn publisher(&self) -> super::super::FacePublisher<P> {
        let notify = self.notify.clone();
        let directory = self.attachments.clone();
        served::lock(&self.served)
            .service()
            .publisher()
            .waking(move || {
                notify.send_modify(|revision| *revision = revision.wrapping_add(1));
                directory.directory_changed();
            })
    }

    /// A new connection writing its frames to `out`, serving this session
    /// to a client its acceptor marked `face`; it detaches when it leaves,
    /// and ends once `stopped` turns true. Its welcome names
    /// [`WireConnection::welcomed`], taken from the same generation as its
    /// service handle.
    pub fn connect<W: Write>(
        &self,
        out: W,
        face: Face,
        stopped: impl Fn() -> bool + Send + Sync + 'static,
    ) -> WireConnection<P, W>
    where
        HostFrame<P>: Serialize,
        ClientFrame<P>: DeserializeOwned,
    {
        let guard = served::lock(&self.served);
        let (service, generation, session) = (
            guard.service(),
            guard.generation(),
            guard.session().to_owned(),
        );
        drop(guard);
        WireConnection::on_service(service, out, self.actions.clone(), Leave::Detach)
            .with_runner_pending(self.runner_pending.clone())
            .face(face)
            .with_stop(stopped)
            .on_served(Arc::clone(&self.served), generation, session)
    }

    /// What the session's service kept that a directory shows.
    #[must_use]
    pub fn kept_activity(&self) -> super::super::KeptActivity {
        served::lock(&self.served).service().kept_activity()
    }

    pub(super) fn directory_resident(
        &self,
    ) -> (
        String,
        (
            super::super::KeptActivity,
            super::super::KeptDirectoryAttention,
        ),
    ) {
        let guard = served::lock(&self.served);
        let service = guard.service();
        (
            guard.session().to_owned(),
            (service.kept_activity(), service.kept_directory_attention()),
        )
    }

    pub(super) fn lifecycle_busy(&self) -> plakous_host_protocol::wire::LifecycleReason {
        served::lock(&self.served).service().lifecycle_busy()
    }

    /// Changes on publication, release requests, or the session ending.
    #[must_use]
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changes.clone()
    }

    /// Whether the service ended: the session closed, or switched to one
    /// whose root cannot be found.
    #[must_use]
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    /// How many times a host asked for this session's release.
    #[must_use]
    pub fn releases(&self) -> u64 {
        self.releases.load(Ordering::Acquire)
    }

    /// Asks every connection attached now to detach, and the session to
    /// release as soon as nothing else keeps it resident.
    pub fn request_release(&self) {
        self.releases.fetch_add(1, Ordering::AcqRel);
        self.attachments.request_release_now();
        self.notify
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    pub(super) fn release_unattached(&self) {
        self.attachments.request_release_now();
    }

    /// Withdraws [`Self::request_release`]'s release (not its detaches).
    pub fn cancel_release(&self) {
        self.attachments.cancel_release_now();
    }

    /// The attachments and holds counted now.
    #[must_use]
    pub fn attached(&self) -> usize {
        self.attachments.get()
    }

    pub(super) fn reopening(&self) -> bool {
        self.reopening.load(Ordering::Acquire)
    }

    pub(super) fn begin_reopen(
        &self,
        session: &str,
    ) -> CliResult<plakous_host_protocol::StopTicket> {
        self.reopening.store(true, Ordering::Release);
        self.actions
            .request_release_for_reopen(session)
            .map_err(|error| {
                self.reopening.store(false, Ordering::Release);
                CliFailure::new(format!("the reopen could not enter the mailbox: {error:?}"))
            })
    }

    pub(super) fn reopen_settled(
        &self,
        ticket: plakous_host_protocol::StopTicket,
    ) -> Option<Result<(), String>> {
        self.actions.stop_settled(ticket)
    }

    pub(super) fn cancel_reopen(
        &self,
        ticket: plakous_host_protocol::StopTicket,
    ) -> Option<Result<(), String>> {
        self.actions.cancel_release_for_reopen(ticket)
    }

    pub(super) fn end_reopen(&self, moved: Option<(&NodeAddress, u64, &str)>) {
        if let Some((root, attachment, request)) = moved {
            served::lock(&self.served)
                .service()
                .move_attachments(root, Some((attachment, request)));
            self.ended.store(true, Ordering::Release);
        }
        self.reopening.store(false, Ordering::Release);
    }

    pub(super) fn retire_for_lifecycle(&self) {
        self.lifecycle_retired.store(true, Ordering::Release);
        self.ended.store(true, Ordering::Release);
        self.reopening.store(false, Ordering::Release);
    }

    pub(super) fn lifecycle_retired(&self) -> bool {
        self.lifecycle_retired.load(Ordering::Acquire)
    }

    /// Asks the session to quit; it ends once it has.
    #[cfg(any(test, feature = "test-support"))]
    pub fn quit(&self) {
        let _ = self.actions.send(SessionIntent::Quit);
    }

    /// Asks the session to release as a planned handoff
    /// ([`IntentSender::request_handoff_and_release`]); it ends once it has.
    pub fn hand_off(&self) {
        self.actions.request_handoff_and_release();
    }
}
