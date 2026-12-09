use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};

use plakd_wire_types::{PlakExtension, v14};
use plakous_host_protocol::observation::{
    Delivery, ObservationClass, QueueDrainState, QueueItem, TurnLifecycle, TurnPhase,
};
use plakous_host_protocol::views::TreeView;
use plakous_host_protocol::views::transcript::{
    Lane, RowKey, TranscriptItem, TranscriptPatch, TranscriptRow, TranscriptScope,
};
use plakous_host_protocol::wire::{
    AttachmentId, ClientDraftId, FramedTranscriptRow, RequestId, RequestRefusal, WireError,
};
use plakous_host_protocol::{SessionIntent, SessionObservation};
use serde::{Deserialize, Serialize};

use super::{answer, refused, text};
use crate::hosted::sessions::projector::{LastRootOutcome, LastRootTurn};

/// Internal request for an exact attachment and last delivered cursor.
#[derive(Deserialize)]
pub struct AttachmentRead {
    attachment: AttachmentId,
    generation: String,
    id: Option<String>,
    retained: Option<v14::RetainedRevision>,
    cursor: Option<String>,
    turn: Option<String>,
    terminal: Option<String>,
    seq: u64,
    history: Option<HistoryRead>,
    seed: Option<LineDelta>,
}

/// The Line's unkeyed live projection.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LineDelta {
    /// One UTF-8 assistant text segment, fenced to a turn.
    Text(LiveText),
}

/// Text before it is assigned to a v14 presentation row.
#[derive(Deserialize)]
pub struct LiveText {
    turn: String,
    text: String,
}

// Native provisional rows also use the upper half of the key space, away
// from committed feed sequence numbers.
const LIVE_ROW: RowKey = RowKey::new(1 << 63, Lane::Runtime, 0);

/// One read scoped to the active attachment.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum HistoryRead {
    Older { cursor: v14::HistoryCursor },
    Row { row: RowKey, offset: u64 },
}

/// Current committed cursor and encoded socket frames.
#[derive(Serialize)]
pub struct AttachmentView {
    cursor: String,
    seq: u64,
    line: Option<String>,
    turn: Option<String>,
    terminal: Option<String>,
    baseline: bool,
    live_bytes: Option<u64>,
    frames: Vec<String>,
}

pub(in crate::hosted::cloud) struct Viewport<'a> {
    pub scope: TranscriptScope,
    pub revision: u64,
    pub line: Option<String>,
    pub node_key: &'a str,
    pub active: Option<&'a str>,
    pub latest: Option<&'a LastRootTurn>,
    pub rows: BTreeMap<RowKey, TranscriptRow>,
}

impl Viewport<'_> {
    pub fn render(self, read: &AttachmentRead) -> Result<AttachmentView, WireError> {
        let generation = read.generation.parse::<u64>().map_err(|_| invalid())?;
        let id = read
            .id
            .as_deref()
            .map(str::parse::<RequestId>)
            .transpose()
            .map_err(|_| invalid())?;
        let live = read
            .seed
            .as_ref()
            .map(|LineDelta::Text(seed)| seed)
            .filter(|seed| Some(seed.turn.as_str()) == self.active);
        let token = self.token(&read.generation, "committed")?;
        let revision = v14::RetainedRevision {
            host_generation: generation,
            revision: self.revision,
            token: if live.is_some() {
                self.token(&read.generation, "live")?
            } else {
                token.clone()
            },
        };
        let cursor = self.revision.to_string();
        let mut seq = read.seq;
        let mut frames = Vec::new();
        let mut baseline = false;
        let terminal = self.latest.filter(|latest| latest.outcome.is_some());
        if let Some(history) = &read.history {
            frames = self.history(
                read.attachment,
                id.ok_or_else(invalid)?,
                history,
                &revision.token,
            )?;
        } else if read.cursor.as_ref() != Some(&cursor) || id.is_some() || live.is_some() {
            let replay = read.retained.as_ref() == Some(&revision);
            if let Some(id) = id {
                frames.push(answer(
                    id,
                    v14::AnswerV14::Attached {
                        attachment: read.attachment,
                        transcript: if replay {
                            v14::AttachTranscript::Replay {
                                from: revision.clone(),
                                to: revision.clone(),
                            }
                        } else {
                            v14::AttachTranscript::FirstPage
                        },
                    },
                )?);
            }
            if !replay {
                baseline = true;
                let mut page = page(&self.rows, None, &token)?;
                let live_rows = if let Some(seed) = live {
                    page.items.push(v14::PageItem {
                        key: LIVE_ROW,
                        row: FramedTranscriptRow(TranscriptRow::assistant(seed.text.clone())),
                        truncated_bytes: None,
                    });
                    vec![v14::LiveRowLength {
                        row: LIVE_ROW,
                        len: seed.text.len() as u64,
                    }]
                } else {
                    Vec::new()
                };
                frames.push(text(&v14::HostFrameV14::Snapshot(v14::Baseline {
                    attachment: read.attachment,
                    scope: self.scope,
                    revision,
                    part: 0,
                    last: true,
                    items: page.items,
                    has_older: page.cursor.is_some(),
                    older_rows: page.older_rows,
                    older_bytes: page.older_bytes,
                    older_cursor: page.cursor,
                    live_rows,
                }))?);
            }
            // Initial attach seeds the terminal watermark from the baseline.
            // A repair reports a new terminal once, even if admission and
            // settlement coalesced into one observation.
            if let Some(latest) = terminal
                && id.is_none()
                && Some(latest.turn_id.as_str()) != read.terminal.as_deref()
                && let Some(outcome) = latest.outcome
            {
                seq += 1;
                frames.push(lifecycle(
                    read.attachment,
                    seq,
                    &latest.turn_id,
                    match outcome {
                        LastRootOutcome::Completed => TurnPhase::Completed,
                        LastRootOutcome::Failed => TurnPhase::Failed,
                        LastRootOutcome::Cancelled => TurnPhase::Cancelled,
                        LastRootOutcome::RecoveryRequired => TurnPhase::RecoveryRequired,
                    },
                )?);
            }
            if read.turn.as_deref() != self.active || id.is_some() {
                if let Some(turn) = self.active {
                    seq += 1;
                    frames.push(lifecycle(read.attachment, seq, turn, TurnPhase::Admitted)?);
                }
                seq += 1;
                frames.push(event(
                    read.attachment,
                    seq,
                    SessionObservation::SetBusy(self.active.is_some()),
                )?);
            }
        }
        Ok(AttachmentView {
            cursor,
            seq,
            line: self.line,
            turn: self.active.map(str::to_owned),
            terminal: terminal
                .map(|turn| turn.turn_id.clone())
                .or_else(|| read.terminal.clone()),
            baseline,
            live_bytes: live.map(|seed| seed.text.len() as u64),
            frames,
        })
    }

    fn token(&self, generation: &str, scope: &str) -> Result<String, WireError> {
        let digest = crate::hosted::sessions::digest_parts(&[
            self.node_key,
            self.line.as_deref().unwrap_or_default(),
            generation,
            scope,
        ]);
        digest
            .get(..32)
            .and_then(|key| uuid::Uuid::parse_str(key).ok())
            .map(|key| key.to_string())
            .ok_or_else(invalid)
    }

    fn history(
        &self,
        attachment: AttachmentId,
        id: RequestId,
        read: &HistoryRead,
        token: &str,
    ) -> Result<Vec<String>, WireError> {
        match read {
            HistoryRead::Older { cursor } => {
                let before = cursor
                    .0
                    .strip_prefix(token)
                    .and_then(|rest| rest.strip_prefix(':'))
                    .and_then(|key| serde_json::from_str::<RowKey>(key).ok())
                    .filter(|key| self.rows.contains_key(key));
                let Some(before) = before else {
                    return Ok(vec![text(&v14::HostFrameV14::Response {
                        id,
                        outcome: v14::Outcome::Refused(Box::new(v14::RequestRefusal::Draft(
                            v14::RequestRefusalV14::CursorExpired,
                        ))),
                    })?]);
                };
                let page = page(&self.rows, Some(before), token)?;
                Ok(vec![
                    answer(id, v14::AnswerV14::HistoryStarted)?,
                    text(&v14::HostFrameV14::HistoryPage {
                        attachment,
                        id,
                        part: 0,
                        last: true,
                        items: page.items,
                        has_older: page.cursor.is_some(),
                        older_rows: page.older_rows,
                        older_bytes: page.older_bytes,
                        older_cursor: page.cursor,
                    })?,
                ])
            }
            HistoryRead::Row { row, offset } => {
                let result = self.rows.get(row).and_then(body).and_then(|body| {
                    let start = usize::try_from(*offset).ok()?;
                    if !body.is_char_boundary(start) {
                        return None;
                    }
                    let end =
                        body.floor_char_boundary(start.saturating_add(32 * 1024).min(body.len()));
                    Some(v14::AnswerV14::TranscriptRow {
                        row: *row,
                        offset: *offset,
                        end: end as u64,
                        text: body[start..end].to_owned(),
                        last: end == body.len(),
                    })
                });
                Ok(vec![if let Some(result) = result {
                    answer(id, result)?
                } else {
                    refused(
                        id,
                        RequestRefusal::Malformed {
                            detail: "invalid transcript row or offset".into(),
                        },
                    )?
                }])
            }
        }
    }
}

/// Rows at the end of an open agent view that a patch may still rewrite.
/// Rows before them are sealed by a digest; a change there re-baselines.
const AGENT_TAIL_ROWS: usize = 16;
/// Largest patch an open agent view sends; a larger change is a new baseline.
const MAX_AGENT_PATCH_BYTES: usize = 256 * 1024;

/// What an open agent transcript last delivered, kept on the socket: the
/// revision the client holds, the first and last key of the rows a patch may
/// still rewrite, and digests of the sealed rows before them, of the tail's
/// keys, and of the tail's rows. Small enough for a hibernating socket.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct AgentMark {
    revision: u64,
    start: Option<RowKey>,
    end: Option<RowKey>,
    sealed: String,
    keys: String,
    tail: String,
}

/// One refresh of an open agent transcript on the root attachment.
#[derive(Deserialize)]
pub struct AgentRead {
    attachment: AttachmentId,
    generation: String,
    seq: u64,
    /// The mark the last view returned, as it returned it; `None` asks for
    /// a baseline: a fresh open or a resync.
    mark: Option<String>,
}

/// Frames for an open agent transcript and what the socket keeps after them.
#[derive(Serialize)]
pub struct AgentView {
    seq: u64,
    /// Opaque to the socket, so row keys above 2^53 survive JavaScript.
    mark: String,
    frames: Vec<String>,
}

impl Viewport<'_> {
    /// An agent-scoped baseline, or the patch from the revision the client
    /// holds when only the view's tail changed. Nothing when this agent's
    /// rows did not move. The root attachment's own state is not touched:
    /// no answer, lifecycle or busy frame is sent for the agent.
    pub fn render_agent(self, read: &AgentRead) -> Result<AgentView, WireError> {
        let generation = read.generation.parse::<u64>().map_err(|_| invalid())?;
        let token = self.token(&read.generation, "committed")?;
        let page = page(&self.rows, None, &token)?;
        let start = page
            .items
            .get(page.items.len().saturating_sub(AGENT_TAIL_ROWS))
            .map(|item| item.key);
        let fresh = agent_mark(
            self.revision,
            &self.rows,
            start,
            self.rows.keys().next_back().copied(),
        )?;
        // An unreadable mark is answered with a baseline.
        let held = read
            .mark
            .as_deref()
            .and_then(|mark| serde_json::from_str::<AgentMark>(mark).ok());
        if let Some(held) = &held {
            let unchanged = || AgentView {
                seq: read.seq,
                mark: read.mark.clone().unwrap_or_default(),
                frames: Vec::new(),
            };
            if held.revision == self.revision {
                return Ok(unchanged());
            }
            let now = agent_mark(held.revision, &self.rows, held.start, held.end)?;
            if now.sealed == held.sealed && now.keys == held.keys {
                if now.tail == held.tail {
                    return Ok(unchanged());
                }
                let patch = TranscriptPatch {
                    scope: self.scope.clone(),
                    from_revision: held.revision,
                    to_revision: self.revision,
                    upserts: tail(&self.rows, held.start)
                        .map(|(&key, row)| TranscriptItem {
                            key,
                            row: row.clone(),
                        })
                        .collect(),
                    deletes: Vec::new(),
                };
                if patch.validate().is_ok() {
                    let seq = read.seq + 1;
                    let frame = event(
                        read.attachment,
                        seq,
                        SessionObservation::TranscriptPatch(patch),
                    )?;
                    if frame.len() <= MAX_AGENT_PATCH_BYTES {
                        return Ok(AgentView {
                            seq,
                            mark: text(&fresh)?,
                            frames: vec![frame],
                        });
                    }
                }
            }
        }
        let snapshot = text(&v14::HostFrameV14::Snapshot(v14::Baseline {
            attachment: read.attachment,
            scope: self.scope,
            revision: v14::RetainedRevision {
                host_generation: generation,
                revision: self.revision,
                token,
            },
            part: 0,
            last: true,
            items: page.items,
            has_older: page.cursor.is_some(),
            older_rows: page.older_rows,
            older_bytes: page.older_bytes,
            older_cursor: page.cursor,
            live_rows: Vec::new(),
        }))?;
        Ok(AgentView {
            seq: read.seq,
            mark: text(&fresh)?,
            frames: vec![snapshot],
        })
    }
}

/// Rows from `start` on; every row when nothing was delivered yet.
fn tail(
    rows: &BTreeMap<RowKey, TranscriptRow>,
    start: Option<RowKey>,
) -> impl Iterator<Item = (&RowKey, &TranscriptRow)> {
    rows.range((
        start.map_or(Unbounded, std::ops::Bound::Included),
        Unbounded,
    ))
}

/// The mark of `rows` split at `start`, with the tail's keys read up to `end`.
fn agent_mark(
    revision: u64,
    rows: &BTreeMap<RowKey, TranscriptRow>,
    start: Option<RowKey>,
    end: Option<RowKey>,
) -> Result<AgentMark, WireError> {
    let digest = |items: &mut dyn Iterator<Item = Result<String, WireError>>| {
        let mut bytes = Vec::new();
        for item in items {
            let item = item?;
            bytes.extend_from_slice(&(item.len() as u64).to_be_bytes());
            bytes.extend_from_slice(item.as_bytes());
        }
        let mut digest = plakous::model::sha256_hex(&[&bytes]);
        digest.truncate(32);
        Ok::<_, WireError>(digest)
    };
    let sealed = match start {
        Some(start) => digest(&mut rows.range(..start).map(|row| text(&row)))?,
        None => digest(&mut std::iter::empty())?,
    };
    let keys = match (start, end) {
        (Some(start), Some(end)) if start <= end => {
            digest(&mut rows.range(start..=end).map(|(key, _)| text(key)))?
        }
        _ => digest(&mut std::iter::empty())?,
    };
    let tail = digest(&mut tail(rows, start).map(|row| text(&row)))?;
    Ok(AgentMark {
        revision,
        start,
        end,
        sealed,
        keys,
        tail,
    })
}

fn lifecycle(
    attachment: AttachmentId,
    seq: u64,
    turn: &str,
    phase: TurnPhase,
) -> Result<String, WireError> {
    event(
        attachment,
        seq,
        SessionObservation::TurnLifecycle(TurnLifecycle {
            turn_id: turn.to_owned(),
            phase,
            model_error_kind: None,
            http_status: None,
            usage_limit: None,
        }),
    )
}

fn event(
    attachment: AttachmentId,
    seq: u64,
    observation: SessionObservation<PlakExtension>,
) -> Result<String, WireError> {
    let class = observation.class();
    let observation = v14::Observation::unchanged(observation).ok_or_else(invalid)?;
    event_frame(attachment, seq, class, observation)
}

/// Largest `call_detail` event: half the socket's per-send bound, so a
/// detail never closes the connection.
const MAX_CALL_DETAIL_FRAME_BYTES: usize = 1024 * 1024;
/// Smallest side a too-large detail is cut to before it is withdrawn.
const MIN_CALL_DETAIL_SIDE_BYTES: usize = 4 * 1024;

/// The `call_detail` observation for one request, from the Tree's target and
/// the Line's canonical read. Sides are cut until the frame fits.
pub fn call_detail(attachment: AttachmentId, seq: u64, answer: &str) -> Result<String, WireError> {
    use crate::hosted::cloud::call_detail::{CallDetailAnswer, clip_detail, withdraw};
    let answer: CallDetailAnswer = serde_json::from_str(answer).map_err(|_| invalid())?;
    let mut detail = answer.detail();
    let mut limit = plakous::sessions::MAX_CALL_DETAIL_SIDE_BYTES;
    loop {
        let frame = event(
            attachment,
            seq,
            SessionObservation::CallDetail(detail.clone()),
        )?;
        if frame.len() <= MAX_CALL_DETAIL_FRAME_BYTES {
            return Ok(frame);
        }
        limit /= 2;
        if limit < MIN_CALL_DETAIL_SIDE_BYTES {
            withdraw(&mut detail, "call detail is too large to send");
            let frame = event(attachment, seq, SessionObservation::CallDetail(detail))?;
            return (frame.len() <= MAX_CALL_DETAIL_FRAME_BYTES)
                .then_some(frame)
                .ok_or_else(invalid);
        }
        clip_detail(&mut detail, limit);
    }
}

/// Frame bounded Line deltas; malformed delta batches require a baseline.
pub fn live(
    attachment: AttachmentId,
    mut seq: u64,
    deltas: Vec<v14::Observation>,
) -> Result<Vec<String>, WireError> {
    deltas
        .into_iter()
        .map(|observation| {
            if !matches!(
                &observation,
                v14::Observation::Draft(
                    v14::ObservationV14::TranscriptStream(_)
                        | v14::ObservationV14::TranscriptToolStream { .. }
                )
            ) {
                return Err(invalid());
            }
            if let v14::Observation::Draft(v14::ObservationV14::TranscriptStream(delta)) =
                &observation
                && delta.offset.checked_add(delta.text.len() as u64) != Some(delta.end)
            {
                return Err(invalid());
            }
            seq += 1;
            event_frame(
                attachment,
                seq,
                ObservationClass::Event(Delivery::Droppable),
                observation,
            )
        })
        .collect()
}

/// Frame a contiguous Line chunk at the provisional row's delivered offset.
pub fn live_text(
    attachment: AttachmentId,
    seq: u64,
    offset: u64,
    delta: LineDelta,
) -> Result<String, WireError> {
    let LineDelta::Text(delta) = delta;
    let end = offset
        .checked_add(delta.text.len() as u64)
        .ok_or_else(invalid)?;
    event_frame(
        attachment,
        seq,
        ObservationClass::Event(Delivery::Droppable),
        v14::Observation::Draft(v14::ObservationV14::TranscriptStream(
            v14::TranscriptStream {
                row: LIVE_ROW,
                offset,
                end,
                text: delta.text,
            },
        )),
    )
}

fn event_frame(
    attachment: AttachmentId,
    seq: u64,
    class: ObservationClass,
    observation: v14::Observation,
) -> Result<String, WireError> {
    text(&v14::HostFrameV14::Event {
        attachment,
        seq,
        class,
        observation: Box::new(observation),
        client_id: None,
        blobs: Vec::new(),
    })
}

fn invalid() -> WireError {
    WireError::Malformed("invalid hosted viewport".into())
}

/// One queued follow-up as the Line lists it.
#[derive(Deserialize)]
struct QueuedTurn {
    id: String,
    revision: u64,
    text: String,
}

const MAX_QUEUE_ITEM_PREVIEW_BYTES: usize = 32_768;

fn truncate_queue_text(text: String) -> String {
    if text.len() <= MAX_QUEUE_ITEM_PREVIEW_BYTES {
        return text;
    }
    let mut end = MAX_QUEUE_ITEM_PREVIEW_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// Replace the attachment's queue view with the Line's queued follow-ups.
/// A hosted queue drains on its own, so it is always live.
pub fn queue_snapshot(
    attachment: AttachmentId,
    seq: u64,
    items: &str,
) -> Result<String, WireError> {
    let items: Vec<QueuedTurn> = serde_json::from_str(items).map_err(|_| invalid())?;
    event(
        attachment,
        seq,
        SessionObservation::QueueSnapshot {
            items: items
                .into_iter()
                .map(|item| QueueItem {
                    rejected: false,
                    id: item.id,
                    revision: item.revision,
                    text: truncate_queue_text(item.text),
                    images: Vec::new(),
                })
                .collect(),
            drain: QueueDrainState::LiveAutoDrain,
        },
    )
}

/// The verdict on one queue change, for the composer that sent it.
pub fn queue_edit(
    attachment: AttachmentId,
    seq: u64,
    id: String,
    applied: bool,
) -> Result<String, WireError> {
    event(
        attachment,
        seq,
        if applied {
            SessionObservation::QueueEditApplied { id }
        } else {
            SessionObservation::QueueEditRefused { id }
        },
    )
}

/// The committed tree for the navigator, re-sent on an explicit refresh.
pub fn topology_snapshot(
    attachment: AttachmentId,
    seq: u64,
    tree: &str,
) -> Result<String, WireError> {
    let tree: TreeView = serde_json::from_str(tree).map_err(|_| invalid())?;
    event(
        attachment,
        seq,
        SessionObservation::TopologyNavigatorSnapshot(tree),
    )
}

/// Correlate the product's durable admission with the originating composer.
pub fn draft_accepted(
    attachment: AttachmentId,
    seq: u64,
    client_id: ClientDraftId,
    draft: &str,
    mode: super::SubmitMode,
) -> Result<String, WireError> {
    let intent = match mode {
        super::SubmitMode::Prompt => SessionIntent::Prompt(draft.into()),
        super::SubmitMode::FollowUp => SessionIntent::FollowUp(draft.into()),
        super::SubmitMode::Steer => SessionIntent::Steer(draft.into()),
    };
    let observation = v14::Observation::unchanged(SessionObservation::DraftAccepted(intent))
        .ok_or_else(invalid)?;
    text(&v14::HostFrameV14::Event {
        attachment,
        seq,
        class: ObservationClass::Addressed,
        observation: Box::new(observation),
        client_id: Some(client_id),
        blobs: Vec::new(),
    })
}

struct Page {
    items: Vec<v14::PageItem>,
    older_rows: u64,
    older_bytes: u64,
    cursor: Option<v14::HistoryCursor>,
}

fn page(
    rows: &BTreeMap<RowKey, TranscriptRow>,
    before: Option<RowKey>,
    token: &str,
) -> Result<Page, WireError> {
    let mut page = Page {
        items: Vec::new(),
        older_rows: 0,
        older_bytes: 0,
        cursor: None,
    };
    let mut size = 0;
    for (&key, row) in rows
        .range((Unbounded, before.map_or(Unbounded, Excluded)))
        .rev()
    {
        if size < v14::PAGE_TARGET_BYTES {
            let mut row = row.clone();
            let truncated_bytes = body_mut(&mut row).and_then(|body| {
                let end = body.floor_char_boundary((24 * 1024).min(body.len()));
                let removed = body.len() - end;
                body.truncate(end);
                (removed > 0).then_some(removed as u64)
            });
            let item = v14::PageItem {
                key,
                row: FramedTranscriptRow(row),
                truncated_bytes,
            };
            size += text(&item)?.len();
            page.items.push(item);
        } else {
            page.older_rows += 1;
            page.older_bytes += body(row).map_or(0, |body| body.len() as u64);
        }
    }
    if page.older_rows != 0
        && let Some(first) = page.items.last()
    {
        page.cursor = Some(v14::HistoryCursor(format!("{token}:{}", text(&first.key)?)));
    }
    page.items.reverse();
    Ok(page)
}

fn body(row: &TranscriptRow) -> Option<&str> {
    match row {
        TranscriptRow::Tool(tool) => tool.detail.as_deref(),
        TranscriptRow::Process(process) => process.subject.as_deref(),
        TranscriptRow::Retry(retry) => Some(&retry.cause),
        TranscriptRow::Milestone(milestone) => milestone.text.as_deref(),
        _ => row.text(),
    }
}

/// Mutable access to the same row body the v14 row-read endpoint slices.
pub fn body_mut(row: &mut TranscriptRow) -> Option<&mut String> {
    match row {
        TranscriptRow::User { text, .. }
        | TranscriptRow::Steer { text, .. }
        | TranscriptRow::Assistant { text } => Some(text),
        TranscriptRow::Thinking(thinking) => Some(&mut thinking.text),
        TranscriptRow::Notice(notice) => Some(&mut notice.text),
        TranscriptRow::Tool(tool) => tool.detail.as_mut(),
        TranscriptRow::Process(process) => process.subject.as_mut(),
        TranscriptRow::Retry(retry) => Some(&mut retry.cause),
        TranscriptRow::Milestone(milestone) => milestone.text.as_mut(),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "viewport fixtures")]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn a_seed_is_only_applied_to_its_current_turn_and_is_not_replayable() {
        let viewport = || Viewport {
            scope: TranscriptScope::Root,
            revision: 7,
            line: Some("line:fixture".into()),
            node_key: "tree:root",
            active: Some("turn"),
            latest: None,
            rows: BTreeMap::new(),
        };
        let mut input = json!({"attachment":1,"generation":"2","seq":1,"cursor":"7",
            "seed":{"kind":"text","turn":"wrong","text":"é"}});
        let render = |value: &Value| {
            viewport()
                .render(&serde_json::from_value(value.clone()).unwrap())
                .unwrap()
        };
        assert_eq!(render(&input).frames, Vec::<String>::new());
        input["seed"]["turn"] = json!("turn");
        let view = render(&input);
        assert_eq!(view.live_bytes, Some(2));
        let snapshot: Value = serde_json::from_str(&view.frames[0]).unwrap();
        assert_eq!(snapshot["live_rows"][0]["len"], 2);
        let attach = json!({"id":"1","attachment":1,"generation":"2","seq":0,
            "retained":snapshot["revision"]});
        let frames = render(&attach).frames;
        let reply: Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(reply["outcome"]["ok"]["transcript"]["mode"], "first_page");
    }

    fn key(anchor: u64) -> RowKey {
        RowKey::new(anchor, Lane::Runtime, 0)
    }

    fn agent_view(revision: u64, rows: &[(u64, &str)], seq: u64, mark: Option<&str>) -> AgentView {
        Viewport {
            scope: TranscriptScope::Agent("c1".into()),
            revision,
            line: Some("line:child".into()),
            node_key: "tree:c1",
            active: None,
            latest: None,
            rows: rows
                .iter()
                .map(|&(anchor, text)| (key(anchor), TranscriptRow::assistant(text.to_owned())))
                .collect(),
        }
        .render_agent(
            &serde_json::from_value(json!({"attachment": 3, "generation": "2", "seq": seq,
                "mark": mark}))
            .unwrap(),
        )
        .unwrap()
    }

    fn frame(view: &AgentView) -> Value {
        assert_eq!(view.frames.len(), 1, "{:?}", view.frames);
        serde_json::from_str(&view.frames[0]).unwrap()
    }

    #[test]
    fn an_open_agent_view_patches_its_tail_and_rebaselines_a_sealed_change() {
        let open = agent_view(5, &[(1, "a")], 9, None);
        let snapshot = frame(&open);
        assert_eq!(snapshot["frame"], "snapshot");
        assert_eq!(snapshot["scope"], json!({"agent": "c1"}));
        assert_eq!(snapshot["revision"]["revision"], 5);
        // A baseline takes no event sequence of the root attachment.
        assert_eq!(open.seq, 9);

        assert_eq!(
            agent_view(5, &[(1, "a")], 9, Some(&open.mark)).frames.len(),
            0
        );
        let moved = agent_view(6, &[(1, "a")], 9, Some(&open.mark));
        assert_eq!(moved.frames.len(), 0);
        assert_eq!(moved.mark, open.mark);

        let grown = agent_view(7, &[(1, "a"), (2, "b")], 9, Some(&open.mark));
        let patch = frame(&grown);
        assert_eq!(
            (patch["frame"].clone(), patch["seq"].clone()),
            (json!("event"), json!(10))
        );
        assert_eq!(grown.seq, 10);
        let body = &patch["observation"]["body"];
        assert_eq!(patch["observation"]["kind"], "transcript_patch");
        assert_eq!(body["scope"], json!({"agent": "c1"}));
        assert_eq!(
            (body["from_revision"].clone(), body["to_revision"].clone()),
            (json!(5), json!(7))
        );
        assert_eq!(body["upserts"].as_array().unwrap().len(), 2);

        // A row before the tail that changed cannot be patched from the tail.
        let rows: Vec<(u64, &str)> = (1..=20).map(|anchor| (anchor, "r")).collect();
        let long = agent_view(8, &rows, 10, None);
        let mut edited = rows.clone();
        edited[0].1 = "rewritten";
        let rebased = frame(&agent_view(9, &edited, 10, Some(&long.mark)));
        assert_eq!(rebased["frame"], "snapshot");
        // A tail edit is a patch of only the tail rows.
        let mut tail = rows.clone();
        tail[19].1 = "last";
        let patched = frame(&agent_view(9, &tail, 10, Some(&long.mark)));
        assert_eq!(
            patched["observation"]["body"]["upserts"]
                .as_array()
                .unwrap()
                .len(),
            AGENT_TAIL_ROWS
        );
        // An unreadable mark is answered with a baseline.
        assert_eq!(
            frame(&agent_view(9, &tail, 10, Some("{}")))["frame"],
            "snapshot"
        );
    }

    #[test]
    fn a_call_detail_event_fits_the_socket_bound() {
        let answer = |output: &str| {
            json!({"session_id": "s", "call_id": "00000000-0000-4000-8000-0000000000c1",
                "agent_id": "c1", "target": {"kind": "line", "line": "line:c", "preview": null},
                "canonical": {"kind": "found", "input": "{}", "output": output,
                    "input_truncated": false, "output_truncated": false}})
            .to_string()
        };
        let frame: Value =
            serde_json::from_str(&call_detail(4, 12, &answer("done")).unwrap()).unwrap();
        assert_eq!(
            (frame["attachment"].clone(), frame["seq"].clone()),
            (json!(4), json!(12))
        );
        assert_eq!(frame["observation"]["kind"], "call_detail");
        let body = &frame["observation"]["body"];
        assert_eq!(body["agent_id"], "c1");
        assert_eq!(body["outcome"]["detail"]["source"], "canonical");
        // Control characters escape to six bytes each, so a full side does
        // not fit one frame until it is cut.
        let large = call_detail(4, 12, &answer(&"\u{1}".repeat(250 * 1024))).unwrap();
        assert!(large.len() <= MAX_CALL_DETAIL_FRAME_BYTES);
        let body: Value = serde_json::from_str(&large).unwrap();
        assert_eq!(
            body["observation"]["body"]["outcome"]["detail"]["output_truncated"],
            true
        );
        // An oversized client identifier cannot fit even after withdrawal and
        // must fail boundedly instead of looping.
        let oversized = json!({
            "session_id": "s",
            "call_id": "x".repeat(MAX_CALL_DETAIL_FRAME_BYTES + 1),
            "agent_id": null,
            "target": null,
            "canonical": null
        })
        .to_string();
        assert!(call_detail(4, 12, &oversized).is_err());
    }
}
