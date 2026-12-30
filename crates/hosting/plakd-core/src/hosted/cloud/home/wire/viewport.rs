use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};

use crate::hosted::cloud::line::QueueView;
use plakd_wire_types::observation::{
    Delivery, ObservationClass, QueueDrainState, TurnLifecycle, TurnPhase,
};
use plakd_wire_types::v14;
use plakd_wire_types::views::TreeView;
use plakd_wire_types::views::transcript::{
    Lane, RowKey, TranscriptItem, TranscriptPatch, TranscriptRow, TranscriptScope,
};
use plakd_wire_types::wire::{
    AttachmentId, ClientDraftId, FramedTranscriptRow, RequestId, RequestRefusal, WireError,
};
use plakd_wire_types::{SessionIntent, SessionObservation};
use serde::{Deserialize, Serialize};

use super::{answer, refused, text};
use crate::hosted::sessions::projector::{LastRootOutcome, LastRootTurn, Origin};

/// Internal request for an exact attachment and last delivered cursor.
#[derive(Deserialize, Serialize)]
pub struct AttachmentRead {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(in crate::hosted::cloud::home) extensions: bool,
    /// The client takes the root's account.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(in crate::hosted::cloud::home) root_account: bool,
    /// The client takes the origins of rows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(in crate::hosted::cloud::home) row_origins: bool,
    pub(in crate::hosted::cloud::home) attachment: AttachmentId,
    pub(in crate::hosted::cloud::home) generation: String,
    pub(in crate::hosted::cloud::home) id: Option<String>,
    pub(in crate::hosted::cloud::home) retained: Option<v14::RetainedRevision>,
    pub(in crate::hosted::cloud::home) cursor: Option<String>,
    pub(in crate::hosted::cloud::home) turn: Option<String>,
    pub(in crate::hosted::cloud::home) terminal: Option<String>,
    pub(in crate::hosted::cloud::home) seq: u64,
    pub(in crate::hosted::cloud::home) history: Option<HistoryRead>,
    pub(in crate::hosted::cloud::home) seed: Option<LineDelta>,
    /// Whether `seed` starts a live row the client does not show, which
    /// needs a baseline even of an unmoved transcript.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(in crate::hosted::cloud::home) reseed: bool,
    /// Whether usage that changed is due without a baseline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(in crate::hosted::cloud) usage: bool,
}

impl AttachmentRead {
    /// Whether the client asked to be shown the root's account.
    pub(in crate::hosted::cloud) const fn root_account(&self) -> bool {
        self.root_account
    }

    /// Whether the client asked where rows came from.
    pub(in crate::hosted::cloud) const fn row_origins(&self) -> bool {
        self.row_origins
    }

    /// Scoped history continuation requested by this attachment read, if any.
    #[must_use]
    pub(in crate::hosted::cloud) const fn history(&self) -> Option<&HistoryRead> {
        self.history.as_ref()
    }

    /// Whether this read requires a full baseline viewport of a transcript
    /// that stands at `position`.
    #[must_use]
    pub(in crate::hosted::cloud) fn needs_baseline(&self, position: &str) -> bool {
        self.history.is_none() && (self.reseed || self.moved(position))
    }

    fn moved(&self, position: &str) -> bool {
        self.id.is_some() || self.held().is_none_or(|held| held.position != position)
    }

    /// An unreadable cursor is answered with a baseline.
    fn held(&self) -> Option<Delivered> {
        self.cursor
            .as_deref()
            .and_then(|cursor| serde_json::from_str(cursor).ok())
    }
}

/// What an attachment was last sent, opaque to the socket that keeps it.
#[derive(Deserialize, Serialize)]
struct Delivered {
    /// Where the transcript it holds stands.
    position: String,
    /// The digest of the usage it holds.
    usage: Option<String>,
    /// The digest of the root's account it holds.
    account: Option<String>,
}

/// The Line's unkeyed live projection.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LineDelta {
    /// One UTF-8 assistant text segment, fenced to a turn.
    Text(LiveText),
}

/// Text before it is assigned to a v14 presentation row.
#[derive(Deserialize, Serialize)]
pub struct LiveText {
    #[serde(default)]
    pub(in crate::hosted::cloud::home) start: u64,
    pub(in crate::hosted::cloud::home) turn: String,
    /// The feed position its response started from: an assistant row saved
    /// past it is this text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::hosted::cloud::home) after: Option<u64>,
    /// The id of its response, from a line that names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::hosted::cloud::home) reply: Option<String>,
    pub(in crate::hosted::cloud::home) text: String,
}

impl LiveText {
    fn key(&self) -> Result<RowKey, WireError> {
        live_key(&self.turn, self.start)
    }
}

/// One model response a sub-agent's line streams, without its text.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LiveReply {
    /// The live revision that started it.
    pub(in crate::hosted::cloud::home) start: u64,
    pub(in crate::hosted::cloud::home) turn: String,
    /// The feed position it started from: an assistant row saved past it is
    /// its text.
    pub(in crate::hosted::cloud::home) after: u64,
}

// Native provisional rows also use the upper half of the key space, away
// from committed feed sequence numbers.
fn live_key(turn: &str, start: u64) -> Result<RowKey, WireError> {
    let digest = crate::hosted::sessions::digest_parts(&[turn, &start.to_string()]);
    let ordinal = u32::from_str_radix(&digest[..8], 16).map_err(|_| invalid())?;
    Ok(RowKey::new(1 << 63, Lane::Runtime, ordinal))
}

/// One read scoped to the active attachment.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::hosted::cloud) enum HistoryRead {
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
    /// The frame, by its place, that names a limit of the root's account.
    /// Home adds the accounts the root could move to.
    #[serde(skip_serializing_if = "Option::is_none")]
    limited: Option<usize>,
    frames: Vec<String>,
}

pub(in crate::hosted::cloud) struct Viewport<'a> {
    pub scope: TranscriptScope,
    pub revision: u64,
    /// Where the node's own transcript stands: it is sent again when this
    /// moves, whatever else moved in the tree.
    pub position: &'a str,
    pub line: Option<String>,
    pub node_key: &'a str,
    pub active: Option<&'a str>,
    pub latest: Option<&'a LastRootTurn>,
    pub rows: BTreeMap<RowKey, TranscriptRow>,
    /// Where those rows came from; empty when no client asked.
    pub origins: BTreeMap<RowKey, Origin>,
    /// The feed position those rows were read at.
    pub cursor: u64,
    /// The node's binding, once its line reported the composition it
    /// presents; sent with each baseline.
    pub binding: Option<SessionObservation>,
    /// The recorded usage of the node and its descendants; sent with each
    /// baseline, and when it changed.
    pub usage: Option<v14::SessionUsageView>,
    /// The root's account, for a client that takes it; sent with each
    /// baseline, and when it changed.
    pub account: Option<v14::RootAccountView>,
}

impl Viewport<'_> {
    /// Whether the rows already hold the response `seed` streamed. Home can
    /// hear of the commit before it hears that the response ended.
    fn saved(&self, seed: &LiveText) -> bool {
        seed.after.is_some_and(|after| {
            self.rows
                .range(RowKey::new(after.saturating_add(1), Lane::Runtime, 0)..)
                .any(|(_, row)| matches!(row, TranscriptRow::Assistant { .. }))
        })
    }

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
            .filter(|seed| Some(seed.turn.as_str()) == self.active)
            .filter(|seed| !self.saved(seed));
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
        let held = read.held();
        let usage = self
            .usage
            .as_ref()
            .map(|usage| text(usage).map(|usage| crate::hosted::sessions::digest_parts(&[&usage])))
            .transpose()?;
        let usage_moved = usage.is_some() && held.as_ref().map(|held| &held.usage) != Some(&usage);
        let account = self
            .account
            .as_ref()
            .map(|account| {
                text(account).map(|account| crate::hosted::sessions::digest_parts(&[&account]))
            })
            .transpose()?;
        let account_moved =
            account.is_some() && held.as_ref().map(|held| &held.account) != Some(&account);
        let cursor = text(&Delivered {
            position: self.position.to_owned(),
            usage: usage.or_else(|| held.as_ref().and_then(|held| held.usage.clone())),
            account: account.or_else(|| held.and_then(|held| held.account)),
        })?;
        let mut seq = read.seq;
        let mut frames = Vec::new();
        let mut baseline = false;
        let mut limited = None;
        let terminal = self.latest.filter(|latest| latest.outcome.is_some());
        if let Some(history) = &read.history {
            frames = self.history(
                read.attachment,
                id.ok_or_else(invalid)?,
                history,
                &revision.token,
            )?;
        } else if read.moved(self.position) || read.reseed && live.is_some() {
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
                let mut page = page(&self.rows, &self.origins, None, &token)?;
                let live_rows = if let Some(seed) = live {
                    let id = seed.reply.clone().filter(|_| read.row_origins);
                    page.items.push(v14::PageItem {
                        key: seed.key()?,
                        row: FramedTranscriptRow(TranscriptRow::assistant(seed.text.clone())),
                        truncated_bytes: None,
                        origin: id.map(v14::RowOrigin::Reply),
                        turn: None,
                    });
                    vec![v14::LiveRowLength {
                        row: seed.key()?,
                        len: seed.text.len() as u64,
                        caught_up: read.row_origins
                            && seed.after.is_some_and(|after| after <= self.cursor),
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
            if !replay || id.is_some() {
                // Only the newest prompt has an admission record here.
                // Never infer a steer identity from its position or text.
                if read.extensions
                    && !read.row_origins
                    && let Some(latest) = self
                        .latest
                        .filter(|last| last.history_seen && last.prompt.is_some())
                    && let Ok(client_id) = latest.command_id.parse::<ClientDraftId>()
                    && let Some((&row, TranscriptRow::User { text, .. })) =
                        self.rows.iter().rev().find(|(_, row)| {
                            matches!(
                                row,
                                TranscriptRow::User { .. } | TranscriptRow::AutoContinue(_)
                            )
                        })
                    && latest.prompt.as_ref() == Some(text)
                {
                    seq += 1;
                    frames.push(event_frame(
                        read.attachment,
                        seq,
                        ObservationClass::State,
                        v14::Observation::Draft(v14::ObservationV14::TranscriptAdmission {
                            row,
                            client_id,
                        }),
                    )?);
                }
                if let Some(binding) = self.binding {
                    seq += 1;
                    frames.push(event(read.attachment, seq, binding)?);
                }
                if let Some(usage) = self.usage {
                    seq += 1;
                    frames.push(usage_frame(read.attachment, seq, usage)?);
                }
                // Ahead of the turn's own frames: a client learns that a
                // limit is over no later than that a turn runs again.
                if let Some(account) = self.account {
                    seq += 1;
                    limited = account.limit.is_some().then_some(frames.len());
                    frames.push(account_frame(read.attachment, seq, account)?);
                }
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
        } else {
            if let Some(usage) = self.usage.filter(|_| usage_moved) {
                seq += 1;
                frames.push(usage_frame(read.attachment, seq, usage)?);
            }
            if let Some(account) = self.account.filter(|_| account_moved) {
                seq += 1;
                limited = account.limit.is_some().then_some(frames.len());
                frames.push(account_frame(read.attachment, seq, account)?);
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
            live_bytes: live.filter(|_| baseline).map(|seed| seed.text.len() as u64),
            limited,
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
                let page = page(&self.rows, &self.origins, Some(before), token)?;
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
                if row.anchor >= 1 << 63 {
                    return Ok(vec![super::draft_refusal(
                        id,
                        v14::RequestRefusalV14::CursorExpired,
                    )?]);
                }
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

fn account_frame(
    attachment: AttachmentId,
    seq: u64,
    account: v14::RootAccountView,
) -> Result<String, WireError> {
    event_frame(
        attachment,
        seq,
        ObservationClass::State,
        v14::Observation::Draft(v14::ObservationV14::RootAccount(Box::new(account))),
    )
}

fn usage_frame(
    attachment: AttachmentId,
    seq: u64,
    usage: v14::SessionUsageView,
) -> Result<String, WireError> {
    event_frame(
        attachment,
        seq,
        ObservationClass::State,
        v14::Observation::Draft(v14::ObservationV14::SessionUsage(Box::new(usage))),
    )
}

/// Rows at the end of an open agent view that a patch may still rewrite.
/// Rows before them are sealed by a digest; a change there re-baselines.
const AGENT_TAIL_ROWS: usize = 16;
/// Largest patch an open agent view sends; a larger change is a new baseline.
const MAX_AGENT_PATCH_BYTES: usize = 256 * 1024;

/// Where an agent's transcript stands in its own session: the conversation
/// the Tree projects it from and that conversation's projector cursor.
///
/// The Tree writes a conversation's transcript rows only in a commit that
/// advances its cursor (`ProductTransaction::save_line_views`), so an equal
/// position is an unchanged transcript, whatever else moved in the tree.
#[derive(Clone, Copy, Debug)]
pub(in crate::hosted::cloud) struct AgentCursor<'a> {
    /// The agent's conversation; empty before it has one.
    pub session: &'a str,
    /// Its projector cursor; zero before anything was applied.
    pub cursor: u64,
    /// Its views' nested revision, which moves when its Code Mode cells
    /// change rows under an unmoved cursor.
    pub nested: u64,
    /// The agent's line object, once it has one.
    pub line: Option<&'a str>,
    /// The turn it runs, if any.
    pub turn: Option<&'a str>,
}

/// What an open agent transcript last delivered, kept on the socket: the
/// revision the client holds, the session position it was read at, the
/// first and last key of the rows a patch may still rewrite, and digests of
/// the sealed rows before them, of the tail's keys, and of the tail's rows.
/// Small enough for a hibernating socket.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct AgentMark {
    revision: u64,
    session: String,
    cursor: u64,
    #[serde(default)]
    nested: u64,
    start: Option<RowKey>,
    end: Option<RowKey>,
    sealed: String,
    keys: String,
    tail: String,
    /// The anchor of the last assistant row; zero without one.
    #[serde(default)]
    reply: u64,
}

/// One refresh of an open agent transcript on the root attachment.
#[derive(Deserialize, Serialize)]
pub struct AgentRead {
    pub(in crate::hosted::cloud::home) attachment: AttachmentId,
    pub(in crate::hosted::cloud::home) generation: String,
    pub(in crate::hosted::cloud::home) seq: u64,
    /// The mark the last view returned, as it returned it; `None` asks for
    /// a baseline: a fresh open or a resync.
    pub(in crate::hosted::cloud::home) mark: Option<String>,
    /// The reply the client shows as a live row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::hosted::cloud::home) shown: Option<LiveReply>,
    /// The reply the agent's line streams now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(in crate::hosted::cloud::home) live: Option<LiveReply>,
}

impl AgentRead {
    /// An unreadable mark is answered with a baseline.
    fn held(&self) -> Option<AgentMark> {
        self.mark
            .as_deref()
            .and_then(|mark| serde_json::from_str(mark).ok())
    }

    /// Whether `live` may be shown, and whether the live row of `shown` is
    /// over, with `reply` the last assistant row saved: a reply's text is
    /// live while its turn runs and no saved row holds it, and only the
    /// newest reply has a live row.
    fn replies(&self, at: AgentCursor<'_>, reply: u64) -> (bool, bool) {
        let open = |live: &LiveReply| at.turn == Some(live.turn.as_str()) && reply <= live.after;
        let next = |shown: &LiveReply| self.live.as_ref().is_some_and(|live| live != shown);
        (
            self.live.as_ref().is_some_and(open),
            self.shown
                .as_ref()
                .is_some_and(|shown| !open(shown) || next(shown)),
        )
    }

    /// The empty view of an agent whose session stands where the held mark
    /// read it, unless a live row must go. It needs no transcript row, so
    /// the Tree asks before it loads any.
    pub(in crate::hosted::cloud) fn unmoved(&self, at: AgentCursor<'_>) -> Option<AgentView> {
        let held = self.held()?;
        let (live, over) = self.replies(at, held.reply);
        (held.session == at.session
            && held.cursor == at.cursor
            && held.nested == at.nested
            && !over)
            .then(|| AgentView {
                seq: self.seq,
                mark: self.mark.clone().unwrap_or_default(),
                frames: Vec::new(),
                line: at.line.map(str::to_owned),
                live,
                dropped: false,
            })
    }
}

/// Frames for an open agent transcript and what the socket keeps after them.
#[derive(Deserialize, Serialize)]
pub struct AgentView {
    pub(in crate::hosted::cloud::home) seq: u64,
    /// Opaque to the socket, so row keys above 2^53 survive JavaScript.
    pub(in crate::hosted::cloud::home) mark: String,
    pub(in crate::hosted::cloud::home) frames: Vec<String>,
    /// The agent's line object, whose live text Home holds.
    #[serde(default)]
    pub(in crate::hosted::cloud::home) line: Option<String>,
    /// Whether the read's `live` reply may be shown as a live row.
    #[serde(default)]
    pub(in crate::hosted::cloud::home) live: bool,
    /// Whether these frames remove the live row the client showed.
    #[serde(default)]
    pub(in crate::hosted::cloud::home) dropped: bool,
}

impl Viewport<'_> {
    /// An agent-scoped baseline, or the patch from the revision the client
    /// holds when only the view's tail changed. Nothing when this agent's
    /// session did not move, or moved without touching its rows. The change
    /// that saves or ends a live row's text deletes that row. The root
    /// attachment's own state is not touched: no answer, lifecycle or busy
    /// frame is sent for the agent.
    pub fn render_agent(
        self,
        read: &AgentRead,
        at: AgentCursor<'_>,
    ) -> Result<AgentView, WireError> {
        if let Some(unmoved) = read.unmoved(at) {
            return Ok(unmoved);
        }
        let generation = read.generation.parse::<u64>().map_err(|_| invalid())?;
        let token = self.token(&read.generation, "committed")?;
        let page = page(&self.rows, &self.origins, None, &token)?;
        let start = page
            .items
            .get(page.items.len().saturating_sub(AGENT_TAIL_ROWS))
            .map(|item| item.key);
        let end = self.rows.keys().next_back().copied();
        let reply = self
            .rows
            .iter()
            .rev()
            .find(|(_, row)| matches!(row, TranscriptRow::Assistant { .. }))
            .map_or(0, |(key, _)| key.anchor);
        let (live, over) = read.replies(at, reply);
        let held = read.held().filter(|held| held.session == at.session);
        // One pass reads both the split the client holds and the new one.
        let [now, then] = split_digests(&self.rows, [start, held.as_ref().and_then(|h| h.start)])?;
        let fresh = AgentMark {
            revision: self.revision,
            session: at.session.to_owned(),
            cursor: at.cursor,
            nested: at.nested,
            start,
            end,
            sealed: now.sealed,
            keys: key_digest(&self.rows, start, end)?,
            tail: now.tail,
            reply,
        };
        if let Some(held) = held
            && then.sealed == held.sealed
            && key_digest(&self.rows, held.start, held.end)? == held.keys
        {
            let unchanged = then.tail == held.tail;
            if unchanged && !over {
                // The session moved without touching this transcript. The
                // client keeps its revision; the mark follows the cursor, so
                // the next refresh is answered without reading a row.
                return Ok(AgentView {
                    seq: read.seq,
                    mark: text(&AgentMark {
                        cursor: at.cursor,
                        nested: at.nested,
                        ..held
                    })?,
                    frames: Vec::new(),
                    line: at.line.map(str::to_owned),
                    live,
                    dropped: false,
                });
            }
            let patch = TranscriptPatch {
                scope: self.scope.clone(),
                from_revision: held.revision,
                to_revision: self.revision,
                upserts: tail(&self.rows, held.start)
                    .filter(|_| !unchanged)
                    .map(|(&key, row)| TranscriptItem {
                        key,
                        row: row.clone(),
                    })
                    .collect(),
                deletes: read
                    .shown
                    .iter()
                    .filter(|_| over)
                    .map(|shown| live_key(&shown.turn, shown.start))
                    .collect::<Result<_, _>>()?,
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
                        line: at.line.map(str::to_owned),
                        live,
                        dropped: over,
                    });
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
            line: at.line.map(str::to_owned),
            live,
            dropped: read.shown.is_some(),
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

/// A running digest: each item extends the digest of the items before it,
/// so the digest of every prefix is read in one pass.
#[derive(Clone, Eq, PartialEq)]
struct Chain(String);

impl Chain {
    fn empty() -> Self {
        Self("0".repeat(32))
    }

    fn push(&mut self, item: &str) {
        let mut digest = plakous::model::sha256_hex(&[
            self.0.as_bytes(),
            &(item.len() as u64).to_be_bytes(),
            item.as_bytes(),
        ]);
        digest.truncate(32);
        self.0 = digest;
    }
}

/// The digests of `rows` split at one key: of the sealed rows before it and
/// of the tail from it on.
struct SplitDigest {
    sealed: String,
    tail: String,
}

/// [`SplitDigest`] for each of `starts`, serializing every row once. A
/// `None` start seals nothing: every row is tail.
fn split_digests<const N: usize>(
    rows: &BTreeMap<RowKey, TranscriptRow>,
    starts: [Option<RowKey>; N],
) -> Result<[SplitDigest; N], WireError> {
    let mut prefix = Chain::empty();
    let mut splits = starts.map(|start| (start, None::<Chain>, Chain::empty()));
    for row in rows {
        let item = text(&row)?;
        for (start, sealed, tail) in &mut splits {
            if start.is_none_or(|start| *row.0 >= start) {
                sealed.get_or_insert_with(|| prefix.clone());
                tail.push(&item);
            }
        }
        prefix.push(&item);
    }
    Ok(splits.map(|(_, sealed, tail)| SplitDigest {
        // A start past the last row seals every row.
        sealed: sealed.unwrap_or_else(|| prefix.clone()).0,
        tail: tail.0,
    }))
}

/// The digest of the keys in `start..=end`: a row that entered or left the
/// tail the client holds changes it.
fn key_digest(
    rows: &BTreeMap<RowKey, TranscriptRow>,
    start: Option<RowKey>,
    end: Option<RowKey>,
) -> Result<String, WireError> {
    let mut keys = Chain::empty();
    if let (Some(start), Some(end)) = (start, end)
        && start <= end
    {
        for key in rows.range(start..=end).map(|(key, _)| key) {
            keys.push(&text(key)?);
        }
    }
    Ok(keys.0)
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
    observation: SessionObservation,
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

/// Only the two stream events can be forwarded without a baseline.
#[derive(Deserialize, Serialize)]
#[serde(
    tag = "kind",
    content = "body",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(in crate::hosted::cloud::home) enum Keyed {
    TranscriptStream(v14::TranscriptStream),
    TranscriptToolStream {
        scope: TranscriptScope,
        tool: Box<plakd_wire_types::wire::WireToolItem>,
    },
}

pub(in crate::hosted::cloud::home) fn live(
    attachment: AttachmentId,
    mut seq: u64,
    deltas: &[Keyed],
) -> Result<Vec<String>, WireError> {
    #[derive(Serialize)]
    #[serde(tag = "frame", rename = "event")]
    struct Event<'a> {
        attachment: AttachmentId,
        seq: u64,
        class: ObservationClass,
        observation: &'a Keyed,
        blobs: [String; 0],
    }
    deltas
        .iter()
        .map(|observation| {
            if let Keyed::TranscriptStream(delta) = observation
                && delta.offset.checked_add(delta.text.len() as u64) != Some(delta.end)
            {
                return Err(invalid());
            }
            seq += 1;
            text(&Event {
                attachment,
                seq,
                class: ObservationClass::Event(Delivery::Droppable),
                observation,
                blobs: [],
            })
        })
        .collect()
}

/// Whether the attachment's turn waits for a slot in its account's request
/// budget: `model_request_queued` with the budget's label (empty when the
/// host names none), or `model_request_started` once the request goes on.
pub fn request_wait(
    attachment: AttachmentId,
    seq: u64,
    slots: Option<String>,
) -> Result<String, WireError> {
    event(
        attachment,
        seq,
        slots.map_or(SessionObservation::ModelRequestStarted, |slots| {
            SessionObservation::ModelRequestQueued { slots }
        }),
    )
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
                row: delta.key()?,
                offset,
                end,
                text: delta.text,
            },
        )),
    )
}

/// What agents do now, for each agent where it changed.
pub fn agent_activity(
    attachment: AttachmentId,
    seq: u64,
    changed: Vec<v14::AgentActivity>,
) -> Result<String, WireError> {
    event_frame(
        attachment,
        seq,
        ObservationClass::State,
        v14::Observation::Draft(v14::ObservationV14::AgentActivity(changed)),
    )
}

/// Frame a contiguous chunk of the open `agent`'s reply at the live row's
/// delivered offset.
pub fn agent_text(
    attachment: AttachmentId,
    seq: u64,
    agent: &str,
    reply: &LiveReply,
    offset: u64,
    text: &str,
) -> Result<String, WireError> {
    event_frame(
        attachment,
        seq,
        ObservationClass::Event(Delivery::Droppable),
        v14::Observation::Draft(v14::ObservationV14::AgentTranscriptStream(
            v14::AgentTranscriptStream {
                agent: agent.to_owned(),
                row: live_key(&reply.turn, reply.start)?,
                offset,
                end: offset.checked_add(text.len() as u64).ok_or_else(invalid)?,
                text: text.to_owned(),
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

const MAX_QUEUE_ITEM_PREVIEW_BYTES: usize = 32_768;

#[derive(Serialize, Deserialize)]
struct Preview {
    items: Vec<v14::QueueItem>,
    paused: bool,
}

pub(in crate::hosted::cloud::home) fn queue_preview(
    view: QueueView,
    counts: &BTreeMap<String, usize>,
) -> Result<String, WireError> {
    // Reserve the envelope, separators, IDs and both optional fields before
    // dividing the remaining encoded bytes among all preview strings.
    let mut budget = 1_048_576usize - 512;
    let mut items = Vec::with_capacity(view.items.len());
    for item in view.items {
        let mut preview = v14::QueueItem {
            image_count: counts.get(&item.id).copied().unwrap_or_default(),
            id: item.id,
            revision: item.revision,
            text: String::new(),
            truncated: true,
            images: Vec::new(),
            rejected: false,
        };
        budget = budget
            .checked_sub(text(&preview)?.len() + 4)
            .ok_or_else(invalid)?;
        preview.text = item.text;
        items.push(preview);
    }
    let share = budget / items.len().max(1);
    for item in &mut items {
        let mut end = item
            .text
            .floor_char_boundary(MAX_QUEUE_ITEM_PREVIEW_BYTES.min(item.text.len()));
        while text(&&item.text[..end])?.len() > share + 2 {
            end = item.text.floor_char_boundary(end / 2);
        }
        item.truncated = end < item.text.len();
        if item.truncated {
            item.text.truncate(end);
            item.text.push('…');
        }
    }
    text(&Preview {
        items,
        paused: view.paused,
    })
}

/// Replace the attachment's queue view with the Line's queued follow-ups.
/// A drain held after an interrupt, failure or recovery shows as paused
/// until the operator resumes it.
pub fn queue_snapshot(
    attachment: AttachmentId,
    seq: u64,
    view: &str,
    extended: bool,
) -> Result<String, WireError> {
    let Preview { mut items, paused } = serde_json::from_str(view).map_err(|_| invalid())?;
    if !extended {
        for item in &mut items {
            item.image_count = 0;
            item.truncated = false;
        }
    }
    event_frame(
        attachment,
        seq,
        ObservationClass::State,
        v14::Observation::Draft(v14::ObservationV14::QueueSnapshot {
            items,
            drain: if paused {
                QueueDrainState::RestoredPaused
            } else {
                QueueDrainState::LiveAutoDrain
            },
        }),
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

/// The prompts this composer sent are no longer pending: the root's
/// unstarted prompt was withdrawn, so no row will answer them.
pub fn prompt_correlation_reset(attachment: AttachmentId, seq: u64) -> Result<String, WireError> {
    event(attachment, seq, SessionObservation::PromptCorrelationReset)
}

/// The committed tree for the navigator, re-sent on an explicit refresh.
pub fn topology_snapshot(
    attachment: AttachmentId,
    seq: u64,
    tree: TreeView,
) -> Result<String, WireError> {
    event(
        attachment,
        seq,
        SessionObservation::TopologyNavigatorSnapshot(tree),
    )
}

/// Correlate the product's durable admission with the originating composer.
pub(crate) fn draft_accepted(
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
    origins: &BTreeMap<RowKey, Origin>,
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
    let mut complete = false;
    for (&key, row) in rows
        .range((Unbounded, before.map_or(Unbounded, Excluded)))
        .rev()
    {
        if complete {
            page.older_rows += 1;
            page.older_bytes += body(row).map_or(0, |body| body.len() as u64);
        } else {
            let starts_turn = matches!(
                row,
                TranscriptRow::User { .. } | TranscriptRow::AutoContinue(_)
            );
            let mut row = row.clone();
            let truncated_bytes = body_mut(&mut row).and_then(|body| {
                let end = body.floor_char_boundary((24 * 1024).min(body.len()));
                let removed = body.len() - end;
                body.truncate(end);
                (removed > 0).then_some(removed as u64)
            });
            let origin = origins.get(&key);
            let item = v14::PageItem {
                key,
                row: FramedTranscriptRow(row),
                truncated_bytes,
                origin: origin.map(|origin| origin.of.clone()),
                turn: origin.and_then(|origin| origin.turn.clone()),
            };
            size += text(&item)?.len();
            // Prefer whole turns. Keep a physical ceiling even when the
            // retained history has no boundary or one huge turn.
            complete = (starts_turn && size >= v14::PAGE_TARGET_BYTES) || size >= 512 * 1024;
            page.items.push(item);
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
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn history_starts_with_a_whole_turn_past_the_byte_target() {
        let mut rows = BTreeMap::from([
            (key(1), TranscriptRow::user("older")),
            (key(2), TranscriptRow::user("newer")),
        ]);
        for i in 3..16 {
            rows.insert(key(i), TranscriptRow::assistant("x".repeat(24 * 1024)));
        }
        let newer = page(&rows, &BTreeMap::new(), None, "test").unwrap();
        assert_eq!(newer.items[0].key, key(2));
        assert_eq!(newer.older_rows, 1);
        assert_eq!(
            page(&rows, &BTreeMap::new(), Some(key(2)), "test")
                .unwrap()
                .items[0]
                .key,
            key(1)
        );
    }

    /// The cursor of a client that holds the transcript at `position`.
    fn held(position: &str) -> String {
        json!({"position": position, "usage": null}).to_string()
    }

    #[test]
    fn replay_still_replaces_binding_usage_and_admission() {
        let last = LastRootTurn {
            turn_id: "turn".into(),
            command_id: "00000000-0000-4000-8000-000000000001".into(),
            outcome: None,
            prompt: Some("prompt".into()),
            history_seen: true,
            committed_after_prompt: false,
        };
        let view = Viewport {
            scope: TranscriptScope::Root,
            revision: 3,
            line: None,
            node_key: "tree:root",
            position: "here",
            active: None,
            latest: Some(&last),
            rows: BTreeMap::from([(key(1), TranscriptRow::user("prompt"))]),
            origins: BTreeMap::new(),
            cursor: 0,
            binding: Some(SessionObservation::Binding {
                session_id: None,
                account: None,
                model: Some("A".into()),
                effort: None,
                extra: None,
                composition: plakd_wire_types::CompositionSelection::Direct,
                protocol: plakd_wire_types::ProtocolSelection::Auto,
                effective_presentation: "A".into(),
            }),
            usage: Some(v14::SessionUsageView::default()),
            account: None,
        };
        let token = view.token("2", "committed").unwrap();
        let read=serde_json::from_value(json!({"extensions":true,"attachment":1,"generation":"2","seq":0,"id":"1","retained":{"host_generation":2,"revision":3,"token":token}})).unwrap();
        let result = view.render(&read).unwrap();
        assert!(!result.baseline);
        let frames: Vec<Value> = result
            .frames
            .iter()
            .map(|frame| serde_json::from_str(frame).unwrap())
            .collect();
        assert_eq!(
            frames[1]["observation"]["body"]["client_id"],
            last.command_id
        );
        assert_eq!(frames[2]["observation"]["body"]["model"], "A");
        assert_eq!(frames[3]["observation"]["kind"], "session_usage");
    }

    /// A client that asks is told where rows came from, also in older pages,
    /// and no admission of the newest prompt. Any other sees what it did before.
    #[test]
    fn only_a_client_that_asks_is_told_where_rows_came_from() {
        let message = "00000000-0000-4000-8000-000000000001";
        let last = LastRootTurn {
            turn_id: "turn".into(),
            command_id: message.into(),
            outcome: None,
            prompt: Some("prompt".into()),
            history_seen: true,
            committed_after_prompt: false,
        };
        let view = |asks: bool| Viewport {
            scope: TranscriptScope::Root,
            revision: 3,
            line: None,
            node_key: "tree:root",
            position: "here",
            active: Some("turn"),
            latest: Some(&last),
            rows: BTreeMap::from([
                (key(1), TranscriptRow::user("prompt")),
                (key(2), TranscriptRow::assistant("Well")),
            ]),
            origins: if asks {
                let of = v14::RowOrigin::message(message).unwrap();
                let turn = Some("turn".to_owned());
                BTreeMap::from([(key(1), Origin { of, turn })])
            } else {
                BTreeMap::new()
            },
            cursor: 5,
            binding: None,
            usage: None,
            account: None,
        };
        let frames = |ask: Value| -> Vec<Value> {
            let mut read = json!({"extensions": true, "attachment": 1, "generation": "2",
                "seq": 0, "id": "1"});
            read.as_object_mut()
                .unwrap()
                .extend(ask.as_object().unwrap().clone());
            let read: AttachmentRead = serde_json::from_value(read).unwrap();
            let rendered = view(read.row_origins()).render(&read).unwrap().frames;
            rendered
                .iter()
                .map(|frame| serde_json::from_str(frame).unwrap())
                .collect()
        };
        let seed = |after: u64| {
            json!({"kind": "text", "turn": "turn", "start": 1, "text": "Hi", "after": after,
                "reply": "r1"})
        };
        let admitted = |frames: &[Value]| {
            let kind = |frame: &Value| frame["observation"]["kind"].clone();
            frames
                .iter()
                .any(|frame| kind(frame) == "transcript_admission")
        };

        let told = frames(json!({"row_origins": true, "seed": seed(5)}));
        assert_eq!(told[1]["items"][0]["origin"], json!({"message": message}));
        assert_eq!(told[1]["items"][0]["turn"], "turn");
        assert_eq!(told[1]["items"][1].get("origin"), None);
        assert_eq!(told[1]["items"][2]["origin"], json!({"reply": "r1"}));
        assert_eq!(told[1]["items"][2].get("turn"), None);
        assert_eq!(told[1]["live_rows"][0]["caught_up"], true);
        assert!(!admitted(&told));
        // Rows from before the reply started are still to come.
        let behind = frames(json!({"row_origins": true, "seed": seed(6)}));
        assert_eq!(behind[1]["live_rows"][0].get("caught_up"), None);

        let token = view(true).token("2", "committed").unwrap();
        let end = serde_json::to_string(&key(2)).unwrap();
        let history = json!({"kind": "older", "cursor": format!("{token}:{end}")});
        let older = frames(json!({"row_origins": true, "history": history}));
        assert_eq!(older[1]["items"], json!([told[1]["items"][0]]));

        let plain = frames(json!({"seed": seed(5)}));
        assert!(admitted(&plain));
        assert_eq!(plain[1]["items"][0].get("turn"), None);
        let sent = serde_json::to_string(&plain).unwrap();
        for word in ["origin", "reply", "caught_up"] {
            assert!(!sent.contains(word), "{word} in {sent}");
        }
    }

    #[test]
    fn a_seed_is_only_applied_to_its_current_turn_and_is_not_replayable() {
        let viewport = || Viewport {
            scope: TranscriptScope::Root,
            revision: 7,
            line: Some("line:fixture".into()),
            node_key: "tree:root",
            position: "here",
            active: Some("turn"),
            latest: None,
            rows: BTreeMap::new(),
            origins: BTreeMap::new(),
            cursor: 0,
            binding: None,
            usage: None,
            account: None,
        };
        let mut input = json!({"attachment":1,"generation":"2","seq":1,"cursor":held("here"),
            "seed":{"kind":"text","turn":"wrong","text":"é"}});
        let render = |value: &Value| {
            viewport()
                .render(&serde_json::from_value(value.clone()).unwrap())
                .unwrap()
        };
        assert_eq!(render(&input).frames, Vec::<String>::new());
        input["seed"]["turn"] = json!("turn");
        // A commit that moved nothing here leaves the live row as it is.
        let kept = render(&input);
        assert_eq!((kept.live_bytes, kept.frames.len()), (None, 0));
        input["reseed"] = json!(true);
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

    /// Mid-turn commits re-baseline the root attachment: the baseline holds
    /// every committed row, round one's prose and tool call included, and
    /// only the segment still streaming as its live row. An unmoved cursor
    /// without a seed sends nothing.
    #[test]
    fn a_mid_turn_baseline_carries_committed_tool_rows_and_only_the_open_segment() {
        let tool: TranscriptRow = serde_json::from_value(json!({"kind": "tool",
            "call_id": "call-1", "name": "list_agents", "activity_kind": "tool",
            "state": "succeeded"}))
        .unwrap();
        let rows = BTreeMap::from([
            (key(1), TranscriptRow::user("look twice")),
            (key(2), TranscriptRow::assistant("Looking around.")),
            (key(3), tool),
        ]);
        let viewport = || Viewport {
            scope: TranscriptScope::Root,
            revision: 9,
            line: Some("line:fixture".into()),
            node_key: "tree:root",
            position: "here",
            active: Some("turn"),
            latest: None,
            rows: rows.clone(),
            origins: BTreeMap::new(),
            cursor: 0,
            binding: None,
            usage: None,
            account: None,
        };
        let render = |value: Value| {
            viewport()
                .render(&serde_json::from_value(value).unwrap())
                .unwrap()
        };
        let seeded = render(json!({"attachment": 1, "generation": "2", "seq": 4,
            "cursor": held("before"), "turn": "turn",
            "seed": {"kind": "text", "turn": "turn", "text": "Second"}}));
        assert!(seeded.baseline);
        assert_eq!(seeded.live_bytes, Some(6));
        let snapshot: Value = serde_json::from_str(&seeded.frames[0]).unwrap();
        let items = snapshot["items"].as_array().unwrap();
        let texts: Vec<_> = items.iter().map(|item| &item["row"]["text"]).collect();
        assert_eq!(
            texts,
            [
                &json!("look twice"),
                &json!("Looking around."),
                &Value::Null,
                &json!("Second")
            ]
        );
        assert_eq!(items[2]["row"]["name"], "list_agents");
        assert_eq!(snapshot["live_rows"][0]["row"], items[3]["key"]);
        // The same turn at the same cursor: no frame, no new busy event.
        let quiet = render(json!({"attachment": 1, "generation": "2", "seq": 4,
            "cursor": held("here"), "turn": "turn"}));
        assert!(quiet.frames.is_empty() && !quiet.baseline);
        assert_eq!(quiet.seq, 4);
    }

    fn key(anchor: u64) -> RowKey {
        RowKey::new(anchor, Lane::Runtime, 0)
    }

    const SESSION: &str = "tree:c1:session";

    fn rows(rows: &[(u64, &str)]) -> BTreeMap<RowKey, TranscriptRow> {
        rows.iter()
            .map(|&(anchor, text)| (key(anchor), TranscriptRow::assistant(text.to_owned())))
            .collect()
    }

    fn at(cursor: u64) -> AgentCursor<'static> {
        AgentCursor {
            session: SESSION,
            cursor,
            nested: 0,
            line: Some("line:child"),
            turn: Some("turn"),
        }
    }

    fn read(seq: u64, mark: Option<&str>) -> AgentRead {
        serde_json::from_value(json!({"attachment": 3, "generation": "2", "seq": seq,
            "mark": mark}))
        .unwrap()
    }

    /// One refresh at tree `revision` and session `cursor`.
    fn render(
        revision: u64,
        at: AgentCursor<'_>,
        rows: BTreeMap<RowKey, TranscriptRow>,
        seq: u64,
        mark: Option<&str>,
    ) -> AgentView {
        Viewport {
            scope: TranscriptScope::Agent("c1".into()),
            revision,
            line: Some("line:child".into()),
            node_key: "tree:c1",
            position: "",
            active: None,
            latest: None,
            rows,
            origins: BTreeMap::new(),
            cursor: 0,
            binding: None,
            usage: None,
            account: None,
        }
        .render_agent(&read(seq, mark), at)
        .unwrap()
    }

    fn agent_view(
        (revision, cursor): (u64, u64),
        transcript: &[(u64, &str)],
        seq: u64,
        mark: Option<&str>,
    ) -> AgentView {
        render(revision, at(cursor), rows(transcript), seq, mark)
    }

    fn frame(view: &AgentView) -> Value {
        assert_eq!(view.frames.len(), 1, "{:?}", view.frames);
        serde_json::from_str(&view.frames[0]).unwrap()
    }

    #[test]
    fn an_open_agent_view_patches_its_tail_and_rebaselines_a_sealed_change() {
        let open = agent_view((5, 1), &[(1, "a")], 9, None);
        let snapshot = frame(&open);
        assert_eq!(snapshot["frame"], "snapshot");
        assert_eq!(snapshot["scope"], json!({"agent": "c1"}));
        assert_eq!(snapshot["revision"]["revision"], 5);
        // A baseline takes no event sequence of the root attachment.
        assert_eq!(open.seq, 9);

        assert_eq!(
            agent_view((5, 1), &[(1, "a")], 9, Some(&open.mark))
                .frames
                .len(),
            0
        );
        // The tree moved, this agent's session did not: nothing is sent.
        let moved = agent_view((6, 1), &[(1, "a")], 9, Some(&open.mark));
        assert_eq!(moved.frames.len(), 0);
        assert_eq!(moved.mark, open.mark);

        let grown = agent_view((7, 2), &[(1, "a"), (2, "b")], 9, Some(&open.mark));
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
        let long = agent_view((8, 20), &rows, 10, None);
        let mut edited = rows.clone();
        edited[0].1 = "rewritten";
        let rebased = frame(&agent_view((9, 21), &edited, 10, Some(&long.mark)));
        assert_eq!(rebased["frame"], "snapshot");
        // A tail edit is a patch of only the tail rows.
        let mut tail = rows.clone();
        tail[19].1 = "last";
        let patched = frame(&agent_view((9, 21), &tail, 10, Some(&long.mark)));
        assert_eq!(
            patched["observation"]["body"]["upserts"]
                .as_array()
                .unwrap()
                .len(),
            AGENT_TAIL_ROWS
        );
        // An unreadable mark is answered with a baseline, and so is the mark
        // of a host that did not record the session position.
        let legacy = json!({"revision": 8, "start": null, "end": null,
            "sealed": "", "keys": "", "tail": ""})
        .to_string();
        for mark in ["{}", legacy.as_str()] {
            assert_eq!(
                frame(&agent_view((9, 21), &tail, 10, Some(mark)))["frame"],
                "snapshot"
            );
        }
    }

    #[test]
    fn an_unmoved_agent_is_answered_from_its_cursor_without_a_row() {
        let transcript: Vec<(u64, &str)> = (1..=20).map(|anchor| (anchor, "r")).collect();
        let open = agent_view((8, 20), &transcript, 4, None);
        // The Tree asks this before it loads a row; no row is passed here.
        let unmoved = read(4, Some(&open.mark)).unmoved(at(20)).unwrap();
        assert_eq!(
            (unmoved.seq, unmoved.mark.as_str(), unmoved.frames.len()),
            (4, open.mark.as_str(), 0)
        );
        // The same answer whatever the tree's revision is by then, and
        // without a transcript at all: the rows are not read.
        let later = render(99, at(20), BTreeMap::new(), 4, Some(&open.mark));
        assert_eq!(
            (later.mark.as_str(), later.frames.len()),
            (open.mark.as_str(), 0)
        );

        // A moved cursor, another session at the same cursor, and no mark
        // are all read in full.
        assert!(read(4, Some(&open.mark)).unmoved(at(21)).is_none());
        let other = AgentCursor {
            session: "tree:c1:rebound",
            ..at(20)
        };
        assert!(read(4, Some(&open.mark)).unmoved(other).is_none());
        // Rows a cell changed under the same cursor are read in full too.
        let nested = AgentCursor {
            nested: 1,
            ..at(20)
        };
        assert!(read(4, Some(&open.mark)).unmoved(nested).is_none());
        assert!(read(4, None).unmoved(at(20)).is_none());
        assert!(read(4, Some("{}")).unmoved(at(20)).is_none());
        assert_eq!(
            frame(&render(9, other, rows(&transcript), 4, Some(&open.mark)))["frame"],
            "snapshot"
        );

        // The session moved without touching the transcript (a record with
        // no row): nothing is sent, the client keeps revision 8, and the
        // mark follows the cursor so the next refresh reads no row again.
        let quiet = agent_view((9, 21), &transcript, 4, Some(&open.mark));
        assert_eq!(quiet.frames.len(), 0);
        assert_ne!(quiet.mark, open.mark);
        assert!(read(4, Some(&quiet.mark)).unmoved(at(21)).is_some());
        assert!(read(4, Some(&quiet.mark)).unmoved(at(20)).is_none());
        let mut appended = transcript.clone();
        appended.push((21, "new"));
        let patch = frame(&agent_view((10, 22), &appended, 4, Some(&quiet.mark)));
        assert_eq!(patch["observation"]["body"]["from_revision"], 8);
    }

    #[test]
    fn every_transcript_change_moves_the_mark_and_the_same_transcript_never_does() {
        let transcript: Vec<(u64, &str)> = (1..=20).map(|anchor| (anchor, "r")).collect();
        let base = rows(&transcript);
        let open = render(8, at(20), base.clone(), 4, None);
        // The mark is a function of the transcript and its position alone.
        assert_eq!(render(8, at(20), base.clone(), 7, None).mark, open.mark);

        let edit = |anchor: u64| {
            let mut rows = base.clone();
            rows.insert(key(anchor), TranscriptRow::assistant("edited".to_owned()));
            rows
        };
        let without = |anchor: u64| {
            let mut rows = base.clone();
            rows.remove(&key(anchor));
            rows
        };
        let mut inserted = base.clone();
        inserted.insert(
            RowKey::new(19, Lane::Runtime, 1),
            TranscriptRow::assistant("between".to_owned()),
        );
        let changes = [
            ("append", edit(21), "event"),
            ("tail edit", edit(20), "event"),
            ("first tail row edit", edit(5), "event"),
            ("sealed edit", edit(4), "snapshot"),
            ("oldest row edit", edit(1), "snapshot"),
            ("tail insert", inserted, "snapshot"),
            ("tail delete", without(19), "snapshot"),
            ("last row delete", without(20), "snapshot"),
            ("sealed delete", without(2), "snapshot"),
            ("cleared", BTreeMap::new(), "snapshot"),
        ];
        let mut marks = vec![open.mark.clone()];
        for (change, rows, expected) in changes {
            let view = render(9, at(21), rows, 4, Some(&open.mark));
            assert_eq!(frame(&view)["frame"], expected, "{change}");
            assert!(!marks.contains(&view.mark), "{change} repeats a mark");
            marks.push(view.mark);
        }
    }

    #[test]
    fn one_pass_reads_the_same_split_digests_as_a_pass_per_split() {
        let transcript: Vec<(u64, &str)> = (1..=9).map(|anchor| (anchor, "r")).collect();
        let all = rows(&transcript);
        let [whole, middle, past] =
            split_digests(&all, [None, Some(key(4)), Some(key(10))]).unwrap();
        for (start, expected) in [(None, &whole), (Some(key(4)), &middle)] {
            let [alone] = split_digests(&all, [start]).unwrap();
            assert_eq!(
                (&alone.sealed, &alone.tail),
                (&expected.sealed, &expected.tail)
            );
        }
        // The sealed digest of a split is the digest of exactly the rows
        // before it, and a split past the last row seals every row.
        let [prefix] = split_digests(&rows(&transcript[..3]), [None]).unwrap();
        assert_eq!(middle.sealed, prefix.tail);
        assert_eq!(past.sealed, whole.tail);
        assert_eq!(past.tail, whole.sealed);
        assert_ne!(middle.sealed, whole.sealed);
        assert_ne!(middle.tail, whole.tail);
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
