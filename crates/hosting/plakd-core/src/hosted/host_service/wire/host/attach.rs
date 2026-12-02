use std::time::{Duration, Instant};

use plakous_host_protocol::wire::RequestId;
use tokio::runtime::Handle;
use tokio::sync::oneshot::{self, error::TryRecvError};

use super::super::slot::HeldSession;
use super::archived::StoredAttachment;
use super::{
    Arc, CliFailure, CliResult, ClientFrame, DeserializeOwned, Forwarded, HostConnection,
    HostFrame, NodeAddress, NodeLink, Outcome, PreparedViewport, ProtocolExtension, RequestRefusal,
    Serialize, SessionHost, ViewportMode, ViewportRead, ViewportRevision, Write, stopping,
};

const MAX_QUEUED_ATTACHES: usize = 4;
const VIEWPORT_WARN_INTERVAL: Duration = Duration::from_secs(60);
pub(super) const VIEWPORT_CAPTURE_WAIT: Duration = Duration::from_secs(10);

fn released_during_attach() -> RequestRefusal {
    RequestRefusal::SessionUnavailable {
        detail: "the session released during attach".into(),
    }
}

struct BufferedWait<'a, P: ProtocolExtension> {
    runtime: &'a Handle,
    reply: &'a mut oneshot::Sender<Target<P>>,
}

enum Target<P: ProtocolExtension> {
    Resident(
        Undelivered<P>,
        Option<(ViewportRead, Box<dyn PreparedViewport>)>,
    ),
    Stored(StoredAttachment<P>),
    Refused(RequestRefusal),
}

struct Undelivered<P: ProtocolExtension> {
    held: Option<HeldSession<P>>,
    from_open: bool,
}

impl<P: ProtocolExtension> Drop for Undelivered<P> {
    fn drop(&mut self) {
        if self.from_open
            && let Some((session, _, _)) = &self.held
        {
            // Unlike ReleaseSession this cannot detach a different client
            // that attached while this request was being cancelled.
            session.release_unattached();
        }
    }
}

pub(super) struct AttachRequest {
    id: RequestId,
    node: NodeAddress,
    text: String,
    allow_open: bool,
    retained: Option<ViewportRevision>,
}

pub(super) struct PendingAttach<P: ProtocolExtension> {
    request: AttachRequest,
    result: oneshot::Receiver<Target<P>>,
    runtime: Handle,
    retry: bool,
}

impl<P: ProtocolExtension> SessionHost<P>
where
    P: 'static,
    P::Intent: Send,
    P::Observation: Send,
    HostFrame<P>: Serialize,
    ClientFrame<P>: DeserializeOwned,
{
    fn viewport_unavailable(&self, id: String, reason: &'static str) -> RequestRefusal {
        let should_warn = {
            let mut warnings = self
                .viewport_warnings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let now = Instant::now();
            warnings.retain(|_, until| now < *until);
            if let std::collections::btree_map::Entry::Vacant(entry) = warnings.entry(id.clone()) {
                entry.insert(now + VIEWPORT_WARN_INTERVAL);
                true
            } else {
                false
            }
        };
        if should_warn {
            tracing::warn!(
                target: "plak.attach", session = %id, reason, "root transcript viewport unavailable"
            );
        }
        RequestRefusal::SessionUnavailable {
            detail: "the session's transcript did not reach a coherent viewport".into(),
        }
    }

    fn prepare_attach(
        &self,
        node: &NodeAddress,
        allow_open: bool,
        retained: Option<&ViewportRevision>,
        wait: Option<BufferedWait<'_, P>>,
    ) -> Target<P> {
        if self.closed() {
            return Target::Refused(stopping());
        }
        let slot = match self.resolve(node) {
            Ok(slot) => slot,
            Err(refusal) => return Target::Refused(refusal),
        };
        // Archiving releases the live slot before publishing the archive
        // flag. A held resident cannot have an archived transcript.
        if let Some(resident) = slot.try_hold_resident() {
            return self.prepare_resident(
                node,
                Undelivered {
                    held: Some(resident),
                    from_open: false,
                },
                retained,
                wait,
            );
        }
        if !allow_open {
            return Target::Refused(RequestRefusal::Backpressure);
        }
        let id = match slot.peek() {
            super::SlotView::Resident(session) => session.session_id(),
            super::SlotView::Dormant(id)
            | super::SlotView::Opening(id)
            | super::SlotView::Releasing(id) => id,
        };
        let cached = slot
            .startup_retrying()
            .then(|| slot.open_failure())
            .flatten();
        if let Some(target) = self.stored_target(node, &id, cached.as_ref()) {
            return target;
        }
        // A start that has not finished its inventories serves saved history
        // without touching the slot, so no open failure is recorded.
        if let Some(deferred) = self.sessions.deferred_open(&id) {
            return match self.stored_target(node, &id, Some(&deferred)) {
                Some(Target::Stored(stored)) => Target::Stored(stored.deferred(self.defer(&id))),
                Some(target) => target,
                None => Target::Refused(self.sessions.refusal(&id, &deferred)),
            };
        }
        match slot.resident_at_handoff() {
            Ok((resident, from_open)) => {
                let opened = Undelivered {
                    held: Some(resident),
                    from_open,
                };
                if self.closed() {
                    return Target::Refused(stopping());
                }
                self.prepare_resident(node, opened, retained, wait)
            }
            Err(failure) => self
                .stored_target(node, &id, Some(&failure))
                .unwrap_or_else(|| Target::Refused(self.sessions.refusal(&id, &failure))),
        }
    }

    /// Records a read-only link whose open was deferred; the link holds
    /// the returned token.
    fn defer(&self, session: &str) -> Arc<()> {
        let token = Arc::new(());
        let mut deferred = self
            .deferred
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        deferred.retain(|(_, link)| link.strong_count() > 0);
        deferred.push((session.to_owned(), Arc::downgrade(&token)));
        token
    }

    /// Opens, on a thread of its own, each session a live read-only link
    /// holds because its open was deferred. Each open moves its links live,
    /// as any background open does; a failed open leaves them read-only.
    pub fn open_deferred(self: &Arc<Self>) -> std::thread::JoinHandle<()> {
        let mut sessions = std::mem::take(
            &mut *self
                .deferred
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
        .into_iter()
        .filter(|(_, link)| link.strong_count() > 0)
        .map(|(session, _)| session)
        .collect::<Vec<_>>();
        sessions.sort();
        sessions.dedup();
        let host = Arc::clone(self);
        std::thread::spawn(move || {
            for session in sessions {
                if host.closed() {
                    return;
                }
                let _ = host.slot(&session).resident();
                host.changed();
            }
        })
    }

    fn prepare_resident(
        &self,
        node: &NodeAddress,
        resident: Undelivered<P>,
        retained: Option<&ViewportRevision>,
        mut wait: Option<BufferedWait<'_, P>>,
    ) -> Target<P> {
        let Some((session, _, releases)) = &resident.held else {
            unreachable!("a prepared attach owns its session hold");
        };
        let Some(root) = &session.root_transcript else {
            return Target::Resident(resident, None);
        };
        let deadline = Instant::now() + self.viewport_capture_wait;
        let mut session_changes = session.changes();
        let Some(mut root_changes) = root.changes() else {
            return Target::Refused(
                self.viewport_unavailable(session.session_id(), "root has no publication signal"),
            );
        };
        let mut captured = None;
        let mut wait_reason = "viewport capture deadline expired";
        loop {
            // Sample both before the capture, so a publication during the
            // store read is still pending when we start waiting.
            session_changes.borrow_and_update();
            root_changes.borrow_and_update();
            if self.closed() {
                return Target::Refused(stopping());
            }
            if session.releases() != *releases {
                // Release must not depend on the other connection consuming
                // its refusal: drop the residency hold on this worker.
                return Target::Refused(released_during_attach());
            }
            if session.root() != *node || session.ended() {
                return Target::Resident(resident, None);
            }
            if wait.as_ref().is_some_and(|wait| wait.reply.is_closed()) {
                return Target::Refused(RequestRefusal::Disconnected);
            }
            if Instant::now() >= deadline {
                return Target::Refused(
                    self.viewport_unavailable(session.session_id(), wait_reason),
                );
            }
            let mut wake_at = deadline;
            let observed = session.viewport_read(node, self.generation);
            // A reset while waiting can acknowledge a newer revision but
            // cannot supply a patch chain from the invalidated capture.
            if let Some((stamp, _, _)) = &captured
                && observed.as_ref().is_some_and(|tip| !tip.same_epoch(stamp))
            {
                captured = None;
            }
            if observed.is_none() {
                wait_reason = "deadline expired before the root opening published its binding";
            } else if let Some((_, _, revision)) = &captured {
                if observed.as_ref().is_some_and(|tip| tip.has_seen(*revision)) {
                    return Target::Resident(
                        resident,
                        captured.map(|(stamp, page, _)| (stamp, page)),
                    );
                }
                if observed.as_ref().is_some_and(ViewportRead::needs_baseline) {
                    // The pump lost its root baseline, but the producer
                    // still has a page. An idle driver may not publish again
                    // unless asked, just as for an unpaged attach.
                    if let Some(retry_at) = session.request_root_attachment_repair() {
                        wake_at = wake_at.min(retry_at);
                    }
                    wait_reason = "deadline expired with no observed root baseline";
                } else {
                    wait_reason = "deadline expired before the pump observed the captured revision";
                }
            } else if let Some(stamp) = observed {
                let id = session.session_id();
                match self
                    .sessions
                    .prepare_viewport(&id, self.generation, Some(root), retained)
                {
                    Ok(Some(page)) => {
                        // The producer can publish a page before the session
                        // pump observes it. Check the epoch and revision
                        // again before offering the page for installation.
                        let ViewportMode::Page(revision) = page.mode() else {
                            return Target::Resident(resident, Some((stamp, page)));
                        };
                        wait_reason =
                            "deadline expired before the pump observed the captured revision";
                        captured = Some((stamp, page, revision));
                        continue;
                    }
                    Ok(None) => return Target::Resident(resident, None),
                    Err(RequestRefusal::Backpressure) => {}
                    Err(refusal) => return Target::Refused(refusal),
                }
                wait_reason = "deadline expired without a capturable root page";
            }
            if let Some(wait) = &mut wait {
                let waiting = async {
                    tokio::select! {
                        biased;
                        () = wait.reply.closed() => Err(RequestRefusal::Disconnected),
                        () = tokio::time::sleep_until(wake_at.into()) => Ok(()),
                        _ = session_changes.changed() => Ok(()),
                        _ = root_changes.changed() => Ok(()),
                    }
                };
                #[cfg(test)]
                let mut pending = std::pin::pin!(waiting);
                #[cfg(test)]
                let waiting = std::future::poll_fn(|cx| {
                    let polled = pending.as_mut().poll(cx);
                    if polled.is_pending()
                        && let Some(entered) = self
                            .viewport_waiting
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take()
                    {
                        let _ = entered.send(());
                    }
                    polled
                });
                if let Err(refusal) = wait.runtime.block_on(waiting) {
                    return Target::Refused(refusal);
                }
            } else {
                // The direct synchronous port has no connection executor.
                std::thread::sleep(Duration::from_millis(4));
            }
        }
    }

    fn stored_target(
        &self,
        node: &NodeAddress,
        id: &str,
        failure: Option<&CliFailure>,
    ) -> Option<Target<P>> {
        // Ownership refusals must be rechecked when their holder goes away.
        let failure = failure.filter(|failure| failure.code() != Some("tree_hosted_elsewhere"));
        let view = match self.sessions.stored_view(id, failure.is_some(), false) {
            Ok(view) => view?,
            Err(refusal) => return Some(Target::Refused(refusal)),
        };
        let refusal = if view.archived {
            RequestRefusal::SessionArchived {
                session: id.to_owned(),
            }
        } else {
            self.sessions.refusal(id, failure?)
        };
        if !matches!(
            refusal,
            RequestRefusal::SessionArchived { .. }
                | RequestRefusal::SessionUnavailable { .. }
                | RequestRefusal::PlacementRefused { .. }
                | RequestRefusal::BindingRefused { .. }
        ) {
            return None;
        }
        if view.root != *node {
            return Some(Target::Refused(if view.archived {
                RequestRefusal::UnknownNode
            } else {
                refusal
            }));
        }
        let page = match self
            .sessions
            .prepare_viewport(id, self.generation, None, None)
        {
            Ok(page) => page,
            Err(reason) => return Some(Target::Refused(reason)),
        };
        // Only a product without a paged viewport needs the whole saved
        // presentation.
        let view = if page.is_none() {
            match self.sessions.stored_view(id, failure.is_some(), true) {
                Ok(Some(view)) => view,
                Ok(None) => return None,
                Err(refusal) => return Some(Target::Refused(refusal)),
            }
        } else {
            view
        };
        Some(Target::Stored(StoredAttachment::new(
            view, refusal, failure, page,
        )))
    }
}

impl<P: ProtocolExtension, W: Write + Clone> HostConnection<P, W>
where
    P: 'static,
    P::Intent: Send,
    P::Observation: Send,
    HostFrame<P>: Serialize,
    ClientFrame<P>: DeserializeOwned,
{
    pub(super) fn attach_in_flight(&self, id: RequestId) -> bool {
        self.attaching
            .as_ref()
            .is_some_and(|attach| attach.request.id == id)
            || self.attach_queue.iter().any(|attach| attach.id == id)
    }

    pub(super) fn start_attach(
        &mut self,
        id: RequestId,
        node: NodeAddress,
        text: &str,
        allow_open: bool,
        retained: Option<ViewportRevision>,
    ) -> CliResult<Forwarded<P>> {
        if self.host_reads.contains_key(&id) {
            return Ok(Forwarded::Answered(Outcome::Refused(
                RequestRefusal::Malformed {
                    detail: "request id is already in flight".into(),
                },
            )));
        }
        if self.attaching.is_some() {
            if self.attach_queue.len() >= MAX_QUEUED_ATTACHES {
                return Ok(Forwarded::Answered(Outcome::Refused(
                    RequestRefusal::Backpressure,
                )));
            }
            self.attach_queue.push_back(AttachRequest {
                id,
                node,
                text: text.to_owned(),
                allow_open,
                retained,
            });
            return Ok(Forwarded::Reading(true));
        }
        let Some(runtime) = Handle::try_current().ok().filter(|_| self.buffered_output) else {
            let target = self
                .host
                .prepare_attach(&node, allow_open, retained.as_ref(), None);
            if let Some(done) = self.finish_attach(id, target, text, true)? {
                return Ok(done);
            }
            let target = self.host.prepare_attach(&node, allow_open, None, None);
            let Some(done) = self.finish_attach(id, target, text, false)? else {
                unreachable!("the second preparation answers");
            };
            return Ok(done);
        };
        self.prepare_buffered(
            AttachRequest {
                id,
                node,
                text: text.to_owned(),
                allow_open,
                retained,
            },
            runtime,
            true,
        );
        Ok(Forwarded::Reading(true))
    }

    fn prepare_buffered(&mut self, request: AttachRequest, runtime: Handle, retry: bool) {
        let (mut send, result) = oneshot::channel();
        let host = Arc::clone(&self.host);
        let wake = Arc::clone(&self.read_ready);
        let node = request.node.clone();
        let allow_open = request.allow_open;
        let retained = request.retained.clone();
        let waiter = runtime.clone();
        runtime.spawn_blocking(move || {
            if send.is_closed() {
                return;
            }
            let result = host.prepare_attach(
                &node,
                allow_open,
                retained.as_ref(),
                Some(BufferedWait {
                    runtime: &waiter,
                    reply: &mut send,
                }),
            );
            if send.is_closed() {
                return;
            }
            let _ = send.send(result);
            wake.notify.notify_one();
        });
        self.attaching = Some(PendingAttach {
            request,
            result,
            runtime,
            retry,
        });
    }

    pub(super) fn flush_attach(&mut self) -> CliResult<()> {
        let Some(attach) = &mut self.attaching else {
            return Ok(());
        };
        let target = match attach.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return Ok(()),
            Err(TryRecvError::Closed) => return Err(CliFailure::new("attach worker ended")),
        };
        let _timing = super::super::test_timing::phase("settle attach").entered();
        let Some(PendingAttach {
            mut request,
            runtime,
            retry,
            ..
        }) = self.attaching.take()
        else {
            unreachable!("the connection owns its pending attach");
        };
        let Some(finished) = self.finish_attach(request.id, target, &request.text, retry)? else {
            request.retained = None;
            self.prepare_buffered(request, runtime, false);
            return Ok(());
        };
        self.complete_attach(request.id, finished)?;
        while let Some(AttachRequest {
            id,
            node,
            text,
            allow_open,
            retained,
        }) = self.attach_queue.pop_front()
        {
            let started = self.start_attach(id, node, &text, allow_open, retained)?;
            self.complete_attach(id, started)?;
            if self.attaching.is_some() {
                break;
            }
        }
        Ok(())
    }

    fn complete_attach(&mut self, id: RequestId, result: Forwarded<P>) -> CliResult<()> {
        if let Forwarded::Answered(outcome) = result {
            self.write(&HostFrame::<P>::Response { id, outcome })?;
        }
        Ok(())
    }

    // None asks for one fresh preparation without yielding the current
    // request's place to another queued attach.
    fn finish_attach(
        &mut self,
        id: RequestId,
        target: Target<P>,
        text: &str,
        retry: bool,
    ) -> CliResult<Option<Forwarded<P>>> {
        match target {
            Target::Resident(mut resident, page) => {
                if self.host.closed() {
                    return Ok(Some(Forwarded::Answered(Outcome::Refused(stopping()))));
                }
                let Some((session, _, releases)) = &resident.held else {
                    unreachable!("a prepared attach owns its session hold");
                };
                if session.ended() || session.releases() != *releases {
                    if retry && session.lifecycle_retired() {
                        return Ok(None);
                    }
                    return Ok(Some(Forwarded::Answered(Outcome::Refused(
                        released_during_attach(),
                    ))));
                }
                let Some(held) = resident.held.take() else {
                    unreachable!("a prepared attach owns its session hold");
                };
                if let Some((stamp, page)) = page {
                    if let Some(link) = self.node.as_mut().filter(|link| {
                        Arc::ptr_eq(&held.0, &link.session) && link.releases == held.2
                    }) {
                        return Self::write_viewport(&self.host, link, id, &stamp, page, retry);
                    }
                    let mut link = self.resident_link(held);
                    let result =
                        Self::write_viewport(&self.host, &mut link, id, &stamp, page, retry)?;
                    if matches!(result, Some(Forwarded::Reading(true))) {
                        self.unlink();
                        self.node = Some(link);
                    }
                    return Ok(result);
                }
                self.attach_resident(held, text).map(Some)
            }
            Target::Stored(stored) => self.attach_stored(id, stored, text).map(Some),
            Target::Refused(refusal) => Ok(Some(Forwarded::Answered(Outcome::Refused(refusal)))),
        }
    }

    fn write_viewport(
        host: &SessionHost<P>,
        link: &mut NodeLink<P, W>,
        id: RequestId,
        stamp: &ViewportRead,
        page: Box<dyn PreparedViewport>,
        retry: bool,
    ) -> CliResult<Option<Forwarded<P>>> {
        let connection = &mut link.connection;
        let start = match page.mode() {
            ViewportMode::Replay(revision) => {
                connection.replay_viewport(stamp, page.fence(), &revision)
            }
            ViewportMode::Page(revision) => {
                connection.install_viewport_page(stamp, page.fence(), revision)
            }
        };
        match start {
            Ok(Some(start)) => {
                let attachment = start.attachment;
                let mut binding = None;
                connection.write_viewport_prefix(attachment, |out| {
                    binding = Some(page.write(out, id, start)?);
                    Ok(())
                })?;
                connection.history = binding.map(|binding| (attachment, binding));
                Ok(Some(Forwarded::Reading(true)))
            }
            Ok(None) if retry => Ok(None),
            Ok(None) => Ok(Some(Forwarded::Answered(Outcome::Refused(
                host.viewport_unavailable(
                    link.session.session_id(),
                    "recaptured viewport could not be installed at the live fence",
                ),
            )))),
            Err(reason) => Ok(Some(Forwarded::Answered(Outcome::Refused(reason)))),
        }
    }
}
