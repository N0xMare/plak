//! Attachment correlation tags and attach/replay classification.

use plakous_host_protocol::observation::Delivery;
use plakous_host_protocol::views::transcript::TranscriptStreamDelta;
use plakous_host_protocol::wire::{NodeAddress, RequestRefusal};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::queue::MAX_QUEUE_BYTES;
use super::retained::{ViewportBase, ViewportRead, ViewportStart};
use super::{
    Attachment, AttachmentId, Face, HostService, LOCAL_ATTACHMENT, ObservationClass, Payload,
    Pending, ProtocolExtension, Queue, REMOTE_ATTACHMENT, SessionObservation, TranscriptScope,
    same_kind,
};

const STATUS_INTERVAL: Duration = Duration::from_secs(10);

/// Counters and current producer-queue gauges for one attachment.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AttachmentStatus {
    /// Owed text deltas rejected by queue pressure or removed from the queue
    /// before delivery. Excludes unnumbered previews withheld until a baseline
    /// or patch makes their scope usable, and teardown of the entire queue.
    pub deltas_evicted: u64,
    /// Patches not delivered because the attachment needed a new base.
    pub patches_skipped: u64,
    /// Queued states superseded by a newer state of the same kind.
    pub states_replaced: u64,
    /// Droppable observations lost other than text deltas.
    pub events_dropped: u64,
    /// Complete logical baselines sent by the writer.
    pub baselines_sent: u64,
    /// Discontinuities observed by the writer in delivered sequences.
    pub seq_gaps: u64,
    /// Bytes charged to the attachment's producer queue.
    pub bytes_queued: u64,
    /// Entries in the attachment's producer queue.
    pub queue_len: u64,
}

#[derive(Clone, Copy)]
enum Loss {
    Delta,
    Patch,
    State,
    Event,
}

impl Loss {
    fn event<P: ProtocolExtension>(event: &SessionObservation<P>) -> Self {
        if is_delta(event) {
            Self::Delta
        } else {
            Self::Event
        }
    }
}

struct LostRun {
    last: u64,
    counts: [u64; 4],
}

impl LostRun {
    fn extend(&mut self, next: Self) {
        self.last = next.last;
        for (total, added) in self.counts.iter_mut().zip(next.counts) {
            *total += added;
        }
    }
}

#[derive(Default)]
pub(super) struct AttachmentMeter {
    values: AttachmentStatus,
    last_periodic: AttachmentStatus,
    next_periodic: Option<Instant>,
    seq: u64,
    // One run per discontinuity still ahead of the committed writer. Adjacent
    // losses coalesce even when the queue evicted them out of sequence.
    pending: BTreeMap<u64, LostRun>,
}

impl AttachmentMeter {
    fn lose(&mut self, seq: u64, loss: Loss) {
        let mut run = LostRun {
            last: seq,
            counts: [0; 4],
        };
        run.counts[loss as usize] = 1;
        if let Some(next) = self.pending.remove(&(seq + 1)) {
            run.extend(next);
        }
        if let Some((_, previous)) = self.pending.range_mut(..seq).next_back()
            && previous.last + 1 == seq
        {
            previous.extend(run);
        } else {
            self.pending.insert(seq, run);
        }
    }

    pub(super) fn commit_unmetered<P: ProtocolExtension>(&mut self, items: &[Pending<P>]) {
        if self.next_periodic.is_none()
            && let Some(through) = items.iter().rev().find_map(|item| match item {
                Pending::Event { seq, .. } => *seq,
                _ => None,
            })
        {
            self.commit_losses(through);
        }
    }

    fn commit_losses(&mut self, through: u64) {
        while let Some(first) = self
            .pending
            .first_entry()
            .filter(|entry| entry.get().last < through)
        {
            let [deltas, patches, states, events] = first.remove().counts;
            self.values.deltas_evicted += deltas;
            self.values.patches_skipped += patches;
            self.values.states_replaced += states;
            self.values.events_dropped += events;
        }
    }

    fn discarded<P: ProtocolExtension>(&mut self, item: &Pending<P>) {
        if let Pending::Event {
            observation,
            seq: Some(seq),
            ..
        } = item
        {
            let loss = match observation {
                Payload::Patch(_) => Loss::Patch,
                Payload::Other(event) => Loss::event(event),
                Payload::Snapshot(_) => return,
            };
            self.lose(*seq, loss);
        }
    }
}

fn is_delta<P: ProtocolExtension>(event: &SessionObservation<P>) -> bool {
    matches!(
        event,
        SessionObservation::TranscriptStream {
            delta: TranscriptStreamDelta::Assistant(_)
                | TranscriptStreamDelta::Reasoning { .. }
                | TranscriptStreamDelta::Keyed { .. },
            ..
        } | SessionObservation::AssistantDelta(_)
            | SessionObservation::ReasoningDelta { .. }
    )
}

#[derive(Clone, Copy)]
pub(super) enum SentTranscript {
    Sequence(u64),
    Baseline,
}

impl SentTranscript {
    pub(super) const fn sequence(self) -> Option<u64> {
        match self {
            Self::Sequence(seq) => Some(seq),
            Self::Baseline => None,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct SentBatch {
    sequences: Option<(u64, u64)>,
    gaps: u64,
    baselines: u64,
}

impl SentBatch {
    pub(super) fn record(&mut self, sent: SentTranscript) {
        if matches!(sent, SentTranscript::Baseline) {
            self.baselines = self.baselines.saturating_add(1);
        }
        if let Some(seq) = sent.sequence() {
            let first = self.sequences.map_or(seq, |(first, last)| {
                if last.checked_add(1) != Some(seq) {
                    self.gaps = self.gaps.saturating_add(1);
                }
                first
            });
            self.sequences = Some((first, seq));
        }
    }
}

impl<P: ProtocolExtension> HostService<P> {
    pub(super) fn viewport_read(
        &self,
        node: &NodeAddress,
        generation: u64,
    ) -> Option<ViewportRead> {
        if node != self.root() {
            return None;
        }
        let mut state = self.lock();
        let tip = state.root_revision;
        Some(state.snapshot.viewports.read(node.clone(), generation, tip))
    }

    pub(super) fn install_viewport(
        &self,
        read: &ViewportRead,
        line: Arc<str>,
        base: ViewportBase<'_>,
        face: Face,
    ) -> Result<Option<ViewportStart>, RequestRefusal> {
        if read.node != *self.root() {
            return Ok(None);
        }
        let mailbox = self.mailbox().ok_or(RequestRefusal::Disconnected)?;
        let mut state = self.lock();
        if state.holding {
            return Ok(None);
        }
        let first_page = matches!(base, ViewportBase::FirstPage(_));
        // Appends are not revisions. A later keyed offset exposes any bytes
        // missed while reading the page or reconnecting; the client can read
        // that suffix by row without waiting for a patch to end the live run.
        let Some((revision, patches)) = state.snapshot.viewports.plan(read, &line, base) else {
            return Ok(None);
        };
        let (attachment, held, _) =
            self.admission(&mut state, Some(mailbox), face, true, Some(patches.len()));
        if held.dropped {
            return Err(RequestRefusal::Backpressure);
        }
        state.insert_counted(attachment, held)?;
        if first_page {
            state.snapshot.viewports.remember(revision.clone(), line);
        }
        Ok(Some(ViewportStart {
            attachment,
            revision,
            patches,
        }))
    }

    pub(super) fn resync_viewport(&self, id: AttachmentId) {
        if let Some(held) = self.lock().attachments.get_mut(&id) {
            held.dropped = true;
            held.queue.clear();
            held.queue.push_boundary(Pending::ResyncRequired);
        }
    }

    pub(super) fn enable_attachment_status(&self, id: AttachmentId, now: Instant, seq: u64) {
        if let Some(held) = self.lock().attachments.get_mut(&id) {
            let meter = &mut held.meter;
            if meter.next_periodic.is_none() {
                meter.next_periodic = Some(now + STATUS_INTERVAL);
                meter.seq = seq;
                meter.commit_losses(seq);
            }
        }
    }

    pub(super) fn status_deadline(&self, id: AttachmentId) -> Option<Instant> {
        let state = self.lock();
        let held = state.attachments.get(&id)?;
        let meter = &held.meter;
        if held.status_values() == meter.last_periodic {
            return None;
        }
        meter.next_periodic
    }

    pub(super) fn attachment_status(
        &self,
        id: AttachmentId,
        now: Instant,
        requested: bool,
    ) -> Option<AttachmentStatus> {
        let mut state = self.lock();
        let held = state.attachments.get_mut(&id)?;
        let values = held.status_values();
        let meter = &mut held.meter;
        let deadline = meter.next_periodic?;
        if requested {
            return Some(values);
        }
        if now < deadline || values == meter.last_periodic {
            return None;
        }
        meter.last_periodic = values;
        meter.next_periodic = Some(now + STATUS_INTERVAL);
        Some(values)
    }

    pub(super) fn transcript_sent(&self, id: AttachmentId, sent: SentBatch) {
        if let Some(held) = self.lock().attachments.get_mut(&id) {
            let meter = &mut held.meter;
            meter.values.baselines_sent =
                meter.values.baselines_sent.saturating_add(sent.baselines);
            if let Some((first, last)) = sent.sequences {
                let leading_gap = u64::from(meter.seq.checked_add(1) != Some(first));
                meter.values.seq_gaps = meter
                    .values
                    .seq_gaps
                    .saturating_add(leading_gap)
                    .saturating_add(sent.gaps);
                meter.commit_losses(last);
                meter.seq = last;
            }
        }
    }
}

/// The origin tag an attachment's intents carry, so the session's
/// `IntentStarted` names the attachment its answers belong to.
pub(super) fn origin(attachment: AttachmentId, face: Face) -> String {
    let prefix = if face == Face::Remote {
        REMOTE_ATTACHMENT
    } else {
        LOCAL_ATTACHMENT
    };
    format!("{prefix}{attachment}")
}

/// The attachment a correlation names, and the client's own correlation
/// inside it.
pub(super) fn attachment_of(correlation: &str) -> Option<(AttachmentId, Option<String>)> {
    let rest = correlation
        .strip_prefix(REMOTE_ATTACHMENT)
        .or_else(|| correlation.strip_prefix(LOCAL_ATTACHMENT))?;
    let (id, client) = match rest.split_once(':') {
        Some((id, client)) => (id, Some(client.to_owned())),
        None => (rest, None),
    };
    Some((id.parse().ok()?, client))
}

/// Whether an attach re-emits `observation` from what the service keeps
/// (states, the root baseline, approvals, the credential wait), so a
/// replay must not send it again.
pub(super) fn kept_for_attach<P: ProtocolExtension>(observation: &SessionObservation<P>) -> bool {
    observation.class() == ObservationClass::State
        || keyed_append_scope(observation).is_some()
        || matches!(
            observation,
            SessionObservation::ApprovalRequired { .. }
                | SessionObservation::ApprovalResolved { .. }
                | SessionObservation::CredentialWait { .. }
                | SessionObservation::ClearView
                | SessionObservation::SessionOpening
                | SessionObservation::SessionOpened { .. }
        )
        || matches!(
            observation,
            SessionObservation::PresentationSnapshot(snapshot)
                if snapshot.scope == TranscriptScope::Root
        )
        || matches!(
            observation,
            SessionObservation::TranscriptPatch(patch) if patch.scope == TranscriptScope::Root
        )
}

pub(super) const fn keyed_append_scope<P: ProtocolExtension>(
    observation: &SessionObservation<P>,
) -> Option<&TranscriptScope> {
    match observation {
        SessionObservation::TranscriptStream {
            scope,
            delta: TranscriptStreamDelta::Keyed { .. },
        } => Some(scope),
        _ => None,
    }
}

impl<P: ProtocolExtension> Attachment<P> {
    fn status_values(&self) -> AttachmentStatus {
        AttachmentStatus {
            bytes_queued: self.queue.bytes() as u64,
            queue_len: self.queue.len() as u64,
            ..self.meter.values
        }
    }

    pub(super) fn note_patch_skipped(&mut self, seq: u64) {
        self.meter.lose(seq, Loss::Patch);
    }

    pub(super) fn miss_patch(&mut self, scope: &TranscriptScope) {
        self.gapped.insert(scope.clone());
        if self.fresh.insert(scope.clone()) {
            self.discard_transcript(scope);
        }
    }

    pub(super) fn discard_transcript(&mut self, scope: &TranscriptScope) {
        self.queue.retain(|item| {
            let keep = queued_scope(item) != Some(scope);
            if !keep {
                self.meter.discarded(item);
            }
            keep
        });
    }

    pub(super) fn queued_baseline(&self, scope: &TranscriptScope) -> bool {
        self.queue.iter().any(|item| {
            matches!(item, Pending::Event {
            observation: Payload::Snapshot(snapshot), ..
        } if snapshot.scope == *scope)
        })
    }

    /// How many items this attachment's queue holds: a face's is unbounded,
    /// since the face reads it on its own thread and the session's mailbox
    /// is the bound it meets.
    pub(super) const fn capacity(&self, service: usize) -> usize {
        if self.sender.is_some() {
            service
        } else {
            usize::MAX
        }
    }

    pub(super) const fn byte_limit(&self) -> usize {
        if self.sender.is_some() {
            MAX_QUEUE_BYTES
        } else {
            usize::MAX
        }
    }

    /// Records the transcript a dropped observation belonged to, so the
    /// attachment's view of it is repaid with a fresh baseline.
    fn note_loss(&mut self, lost: &SessionObservation<P>) {
        let scope = match lost {
            SessionObservation::TranscriptStream { scope, .. } => scope.clone(),
            SessionObservation::AssistantDelta(_)
            | SessionObservation::AssistantDone
            | SessionObservation::ReasoningDelta { .. }
            | SessionObservation::ReasoningSealed { .. }
            | SessionObservation::UserMessage { .. }
            | SessionObservation::Row(_) => TranscriptScope::Root,
            _ => return,
        };
        if !self.keyed.contains(&scope) {
            self.gapped.insert(scope);
        }
    }

    /// Queues `observation`, making room by its class, or drops the
    /// attachment when what it may not lose finds none.
    pub(super) fn offer(
        &mut self,
        observation: Payload<P>,
        class: ObservationClass,
        capacity: usize,
        encoded: usize,
    ) {
        if self.dropped || self.waiting || !observation.received_by(self.face) {
            return;
        }
        if self.fence_root_preview && observation.is_root_preview() {
            // An attaching viewer cannot use a suffix before the first baseline
            // that will cover it. Do not number observations it was never owed.
            return;
        }
        if let Payload::Other(event) = &observation
            && let Some(scope) = keyed_append_scope(event)
            && (!self.keyed.contains(scope) || self.fresh.contains(scope))
        {
            // A delta cannot open a row or bridge a missing revision.
            return;
        }
        let scope = payload_scope(&observation);
        if matches!(&observation, Payload::Patch(patch) if self.fresh.contains(&patch.scope)) {
            self.seq += 1;
            self.note_patch_skipped(self.seq);
            return;
        }
        if let Payload::Snapshot(snapshot) = &observation {
            // The snapshot covers everything queued for its scope. Its
            // replacement takes its own turn after surviving observations.
            self.discard_transcript(&snapshot.scope);
        }
        let droppable = class == ObservationClass::Event(Delivery::Droppable);
        let replacement = if class == ObservationClass::State
            && let Payload::Other(new) = &observation
        {
            self.queue.iter().position(|item| {
                matches!(item, Pending::Event { class: ObservationClass::State, observation: Payload::Other(held), .. }
                    if same_kind(held, new))
            })
        } else {
            None
        };
        if let Some(index) = replacement
            && let Some(Pending::Event { seq: Some(seq), .. }) = self.queue.remove(index)
        {
            self.meter.lose(seq, Loss::State);
        }
        // Baselines already have a multipart ordered wire boundary of their
        // own. Neither a sent baseline nor a superseded one consumes a number.
        let seq = (!matches!(observation, Payload::Snapshot(_))).then(|| {
            self.seq += 1;
            self.seq
        });
        let cost = Queue::<P>::charge(encoded);
        if !self.make_room(cost, capacity, !droppable && scope.is_none()) {
            if let Some(scope) = scope {
                if let Some(seq) = seq {
                    self.note_patch_skipped(seq);
                }
                self.miss_patch(scope);
            } else if droppable {
                if let Payload::Other(lost) = &observation
                    && let Some(seq) = seq
                {
                    self.meter.lose(seq, Loss::event(lost));
                    self.note_loss(lost);
                }
            } else {
                self.dropped = true;
                self.queue.clear();
                self.queue.push_boundary(Pending::ResyncRequired);
            }
            return;
        }
        if let Payload::Snapshot(snapshot) = &observation {
            // The baseline includes any transcript evicted to make room for it.
            self.gapped.remove(&snapshot.scope);
            self.fresh.remove(&snapshot.scope);
            self.repairing.remove(&snapshot.scope);
            self.keyed.insert(snapshot.scope.clone());
            if snapshot.scope == TranscriptScope::Root {
                self.fence_root_preview = false;
            }
        }
        if matches!(
            observation,
            Payload::Other(SessionObservation::ClearView | SessionObservation::SessionOpening)
        ) {
            self.keyed.clear();
        }
        self.queue.push(
            Pending::Event {
                client_id: None,
                seq,
                class,
                observation,
            },
            cost,
        );
    }

    fn make_room(&mut self, cost: usize, capacity: usize, may_discard_transcript: bool) -> bool {
        let limit = self.byte_limit();
        if cost > limit {
            return false;
        }
        while !self.queue.fits(cost, capacity, limit) {
            let oldest = self.queue.iter().position(|item| {
                matches!(
                    item,
                    Pending::Event {
                        class: ObservationClass::Event(Delivery::Droppable),
                        ..
                    }
                )
            });
            if let Some(index) = oldest {
                if let Some(Pending::Event {
                    observation: Payload::Other(lost),
                    seq: Some(seq),
                    ..
                }) = self.queue.remove(index)
                {
                    self.meter.lose(seq, Loss::event(&lost));
                    self.note_loss(&lost);
                }
            } else if let Some(scope) = may_discard_transcript
                .then(|| self.queue.iter().find_map(queued_scope).cloned())
                .flatten()
            {
                // Keep counted answers and ordered boundaries even if
                // their admission requires dropping a transcript replay.
                self.discard_transcript(&scope);
                self.miss_patch(&scope);
            } else {
                return false;
            }
        }
        true
    }
}

fn payload_scope<P: ProtocolExtension>(payload: &Payload<P>) -> Option<&TranscriptScope> {
    match payload {
        Payload::Snapshot(snapshot) => Some(&snapshot.scope),
        Payload::Patch(patch) => Some(&patch.scope),
        Payload::Other(_) => None,
    }
}

fn queued_scope<P: ProtocolExtension>(item: &Pending<P>) -> Option<&TranscriptScope> {
    match item {
        Pending::Event {
            observation: Payload::Other(event),
            ..
        } => keyed_append_scope(event),
        Pending::Event { observation, .. } => payload_scope(observation),
        _ => None,
    }
}
