//! Keeping an attached client current: the committed view, live text, the
//! queue, topology, an open child transcript and the model request's wait,
//! each sent when it changes. Lines send Home their live text, waits and
//! queue views, and what their turns do; Home keeps the latest of each here,
//! in memory, so a refresh reads no other object for them.

use plakd_wire_types::topology::NodeStatus;
use plakd_wire_types::v14;
use plakd_wire_types::views::TreeView;
use plakd_wire_types::wire::{self, AttachmentId, NodeAddress, RequestRefusal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::rc::{Rc, Weak};

use super::intake::Change;
use super::{Attached, Connection, Exchange, HomeBinding, HomeHost, HomeSockets};
use super::{MAX_CALL_ID, OpenAgent};
use crate::hosted::cloud::home::wire::{
    self as frames, AgentRead, AgentView, AttachmentRead, LineDelta, LiveReply, LiveText,
};

use crate::hosted::cloud::line::{QueueEdit, QueueView};
use crate::hosted::cloud::{Error, Result};
use crate::hosted::sessions::digest_parts;
use crate::orchestration::tree::bounded_text;

/// The directory sessions that changed since a socket's last refresh.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Changed {
    /// Only the session of this tree.
    Tree(String),
    /// Several, so the whole directory is sent.
    Many,
}

/// The changes noted for a socket since its last refresh.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Noted {
    /// Its attached tree committed.
    pub committed: bool,
    /// Its attached line's live text or waits changed.
    pub live: bool,
    /// Its attached root line's queue changed.
    pub queue: bool,
    /// That queue may be an older one, so the line is read.
    pub queue_unsure: bool,
    /// What agents of its attached tree do changed.
    pub activity: bool,
    /// The directory sessions that changed.
    pub changed: Option<Changed>,
    /// Another socket released its attached tree.
    pub released: bool,
    /// The provider accounts somebody signed in to, and whether that is
    /// certain.
    pub sign_ins: Vec<(String, bool)>,
}

/// Lines whose live text, and whose waits, Home keeps.
const LIVE_STREAM_LIMIT: usize = 64;
/// The most bytes of one line's live batch or accumulated segment.
const LIVE_BATCH_BYTES: usize = 64 * 1024;
/// Root lines whose latest queue view Home keeps, besides those it reads.
const QUEUE_LIMIT: usize = 64;
/// Lines whose turn's activity Home keeps.
const ACTIVITY_LIMIT: usize = 256;
/// How long a tree's agents' activity gathers before it is sent, so that any
/// number of busy agents send a client one small frame per interval.
const ACTIVITY_MS: u32 = 500;
/// The most bytes of an agent tree. Each change sends it whole, and a slow
/// client may have several buffered before its socket closes.
const TREE_BYTES: usize = 512 * 1024;
/// The bytes of agent trees and usage a client is sent per millisecond. Each
/// is sent whole, so one of `n` bytes holds the next back for `n` over this
/// long: a small tree follows every change, and many busy agents cost a slow
/// client no more than this.
const TREE_BYTES_PER_MS: usize = 50;
/// The most bytes of an agent's description in a tree that had to shrink.
const DESCRIPTION_BYTES: usize = 256;
/// How long a refresh that failed waits before it is tried again.
const REFRESH_RETRY_MS: i64 = 500;

/// Entries kept oldest first, the oldest dropped past a limit.
struct Recent<K, V>(Vec<(K, V)>);

impl<K: PartialEq, V> Default for Recent<K, V> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<K: PartialEq, V> Recent<K, V> {
    fn get(&self, key: &K) -> Option<&V> {
        self.0
            .iter()
            .find(|(held, _)| held == key)
            .map(|(_, value)| value)
    }

    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.0
            .iter_mut()
            .find(|(held, _)| held == key)
            .map(|(_, value)| value)
    }

    fn remove(&mut self, key: &K) {
        self.0.retain(|(held, _)| held != key);
    }

    /// Keeps `value` as the newest entry, first dropping the oldest one at
    /// `limit`.
    fn insert(&mut self, key: K, value: V, limit: usize) {
        self.remove(&key);
        if self.0.len() >= limit {
            self.0.remove(0);
        }
        self.0.push((key, value));
    }
}

/// What Lines last sent Home about the lines it shows.
#[derive(Default)]
pub(super) struct Live {
    /// Each line's newest live batch, by tree and line.
    streams: Recent<(String, String), Stream>,
    /// Each line's live text that does not follow what `streams` holds, as
    /// the batch before it is late or lost, by revision.
    early: Recent<(String, String), BTreeMap<u64, String>>,
    /// Each line's newest model request wait, by tree and line.
    waits: Recent<(String, String), Wait>,
    /// Each root line's newest queue view, by line.
    queues: Recent<String, Queue>,
    /// The lines whose queue is being read, each while its read lives.
    reading: Vec<Weak<str>>,
    /// What each line's turn does, by tree and line.
    activity: Recent<(String, String), Doing>,
    /// Activity changes so far.
    changes: u64,
    /// Trees whose activity is gathering.
    gathering: HashSet<String>,
    /// The attachments behind on their agent tree until the next one is due,
    /// by connection.
    held_back: HashSet<(String, AttachmentId)>,
}

/// What the turn of one agent's line does.
struct Doing {
    revision: u64,
    /// The change that set it, in Home's own count.
    change: u64,
    activity: v14::AgentActivity,
}

impl Live {
    /// What the agents of `tree` do, for each that changed after `change`.
    fn doing(&self, tree: &str, change: u64) -> impl Iterator<Item = &v14::AgentActivity> {
        self.activity
            .0
            .iter()
            .filter(move |((held, _), doing)| {
                held.strip_prefix("tree:") == Some(tree) && doing.change > change
            })
            .map(|(_, doing)| &doing.activity)
    }
}

struct Stream {
    revision: u64,
    /// The batch; none for one too large to send.
    batch: Option<Rc<Batch>>,
    prefix: Option<Rc<Prefix>>,
}

/// A line's live batch: keyed observations a client applies, or chunks it
/// cannot, such as live text, which a client takes from a baseline.
#[derive(Serialize)]
#[serde(untagged)]
enum Batch {
    Keyed(Vec<frames::Keyed>),
    Other(Vec<Value>),
}

/// The live text segment a line is streaming, accumulated across batches.
#[derive(Clone)]
struct Prefix {
    /// The live revision that started it.
    start: u64,
    turn: String,
    segment: Option<i64>,
    settled: bool,
    /// The feed position its response started from.
    after: Option<u64>,
    reply: Option<String>,
    frozen: bool,
    text: String,
}

struct Wait {
    revision: u64,
    turn: String,
    /// The budget the request waits on; none once it started.
    slots: Option<String>,
}

struct Queue {
    tree: String,
    mark: Mark,
    key: String,
}

/// Orders a line's queue views: its generation, then its sequence.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Mark {
    generation: String,
    seq: u64,
}

impl Mark {
    fn read(mark: &str) -> Option<Self> {
        let mark: Self = serde_json::from_str(mark).ok()?;
        let digits = !mark.generation.is_empty()
            && mark.generation.len() <= 20
            && mark.generation.bytes().all(|byte| byte.is_ascii_digit());
        (digits && mark.seq > 0 && mark.seq <= MAX_SAFE).then_some(mark)
    }

    fn later_than(&self, held: Option<&Self>) -> bool {
        let Some(held) = held else {
            return true;
        };
        let generation = |mark: &Self| mark.generation.parse::<u128>().unwrap_or_default();
        (generation(self), self.seq) > (generation(held), held.seq)
    }
}

/// The largest integer JavaScript holds exactly.
const MAX_SAFE: u64 = (1 << 53) - 1;

/// What a line's live state holds past the revision a client was shown.
enum Observed {
    Unchanged,
    /// The client needs a baseline; a prefix lets it reseed its live row.
    Snapshot {
        revision: Option<u64>,
        prefix: Option<Rc<Prefix>>,
    },
    Deltas {
        revision: u64,
        batch: Rc<Batch>,
        prefix: Option<Rc<Prefix>>,
    },
}

impl Observed {
    fn prefix(&self) -> Option<&Rc<Prefix>> {
        match self {
            Self::Snapshot { prefix, .. } | Self::Deltas { prefix, .. } => prefix.as_ref(),
            Self::Unchanged => None,
        }
    }

    fn revision(&self) -> u64 {
        match self {
            Self::Snapshot { revision, .. } => revision.unwrap_or_default(),
            Self::Deltas { revision, .. } => *revision,
            Self::Unchanged => 0,
        }
    }
}

/// A Tree's transcript view; a view missing a part keeps it unset.
#[derive(Deserialize)]
pub(super) struct View {
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default)]
    line: Option<String>,
    #[serde(default)]
    turn: Option<String>,
    #[serde(default)]
    terminal: Option<String>,
    #[serde(default)]
    baseline: bool,
    #[serde(default)]
    live_bytes: Option<u64>,
    #[serde(default)]
    limited: Option<usize>,
    #[serde(default)]
    pub(super) frames: Vec<String>,
}

/// What a turn does, as its Line sends it; `progress` is null once it ended.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ActivityChunk {
    Activity(v14::AgentActivity),
}

/// One live text chunk as a Line sends it.
#[derive(Deserialize)]
struct Chunk {
    kind: Option<String>,
    turn: Option<Value>,
    text: Option<Value>,
    segment: Option<Value>,
    /// Whether it starts its segment; none from a Line that does not say.
    first: Option<bool>,
    settled: Option<Value>,
    after: Option<u64>,
    /// The id of its response; none from a Line that does not say.
    reply: Option<String>,
    slots: Option<Value>,
}

impl<H: HomeHost> HomeSockets<H>
where
    Self: HomeBinding,
{
    /// Keeps a line's live batch (`deltas`, JSON) of `revision`, unless a
    /// later one is held, and refreshes the sockets on `tree`. Answers the
    /// Line: `applied`, `unchanged`, `refused`, or `snapshot_required` for
    /// a batch too large to send.
    ///
    /// # Errors
    /// Fails when `deltas` is not a JSON array or the sockets cannot be
    /// listed.
    pub fn deltas_changed(
        &self,
        tree: &str,
        line: &str,
        revision: u64,
        deltas: &str,
    ) -> Result<&'static str> {
        if let Ok([ActivityChunk::Activity(activity)]) =
            serde_json::from_str::<[ActivityChunk; 1]>(deltas)
        {
            return Ok(self.keep_activity(tree, line, revision, activity));
        }
        let kind = self.keep_deltas(tree, line, revision, deltas)?;
        if matches!(kind, "applied" | "snapshot_required") {
            self.notice(tree.get("tree:".len()..).unwrap_or_default(), Change::Live)?;
        }
        Ok(kind)
    }

    /// Keeps what `line`'s turn does unless a later one is held, and
    /// refreshes the sockets on `tree` once what its agents do has gathered.
    /// It moves no committed view: only the change itself is sent.
    fn keep_activity(
        &self,
        tree: &str,
        line: &str,
        revision: u64,
        activity: v14::AgentActivity,
    ) -> &'static str {
        let mut kept = self.wire.live.borrow_mut();
        let key = (tree.to_owned(), line.to_owned());
        if kept
            .activity
            .get(&key)
            .is_some_and(|held| revision <= held.revision)
        {
            return "unchanged";
        }
        kept.changes += 1;
        let doing = Doing {
            revision,
            change: kept.changes,
            activity,
        };
        kept.activity.insert(key, doing, ACTIVITY_LIMIT);
        if let Some(sockets) = self.this.upgrade()
            && kept.gathering.insert(tree.to_owned())
        {
            let tree = tree.to_owned();
            self.host.spawn(Box::pin(async move {
                sockets.host.sleep(ACTIVITY_MS).await;
                sockets.wire.live.borrow_mut().gathering.remove(&tree);
                let id = tree.get("tree:".len()..).unwrap_or_default();
                // The next change or commit sends what a failed one did not.
                let _ = sockets.notice(id, Change::Activity);
            }));
        }
        "applied"
    }

    /// Refreshes connection `conn` again in `ms`, when `node`, which was not
    /// sent its newest agent tree, may be.
    fn hold_back(&self, conn: &str, node: &Attached, ms: u32) {
        let behind = (conn.to_owned(), node.attachment);
        if let Some(sockets) = self.this.upgrade()
            && self.wire.live.borrow_mut().held_back.insert(behind.clone())
        {
            let tree = node.tree_id.clone();
            self.host.spawn(Box::pin(async move {
                sockets.host.sleep(ms).await;
                sockets.wire.live.borrow_mut().held_back.remove(&behind);
                // The next commit sends what a failed one did not.
                let _ = sockets.notice_to(Some(&behind.0), &tree, Change::Committed);
            }));
        }
    }

    /// Keeps a root line's queue `view` (JSON) at `mark` (JSON) unless a
    /// later one is held, and refreshes the sockets on `tree`. Answers the
    /// Line: `applied` when it was kept, `unchanged` when not, or `refused`
    /// for a mark or view it cannot read.
    ///
    /// # Errors
    /// Fails when the sockets cannot be listed.
    pub fn queue_changed(
        &self,
        tree: &str,
        line: &str,
        mark: &str,
        view: &str,
    ) -> Result<&'static str> {
        let compared = self
            .wire
            .live
            .borrow()
            .queues
            .get(&line.to_owned())
            .is_some();
        let kind = self.keep_queue(tree, line, mark, view);
        if kind == "applied" {
            // Home drops the queues of the lines it heard of least recently.
            // Without one it cannot tell whether this one comes late.
            let change = if compared {
                Change::Queue
            } else {
                Change::QueueUnsure
            };
            self.notice(tree.get("tree:".len()..).unwrap_or_default(), change)?;
        }
        Ok(kind)
    }

    /// Keeps a line's live batch (`deltas`, JSON) of `revision` unless a
    /// later one is held, and then the waiting ones that follow it; answers
    /// as [`Self::deltas_changed`].
    pub(super) fn keep_deltas(
        &self,
        tree: &str,
        line: &str,
        revision: u64,
        deltas: &str,
    ) -> Result<&'static str> {
        let kind = self.keep_batch(tree, line, revision, deltas)?;
        let key = (tree.to_owned(), line.to_owned());
        let next = || {
            let mut kept = self.wire.live.borrow_mut();
            let held = kept.streams.get(&key)?.revision;
            let early = kept.early.get_mut(&key)?;
            early.retain(|revision, _| *revision > held);
            let next = held.checked_add(1)?;
            Some((next, early.remove(&next)?))
        };
        while let Some((revision, deltas)) = next() {
            self.keep_batch(tree, line, revision, &deltas)?;
        }
        Ok(kind)
    }

    fn keep_batch(
        &self,
        tree: &str,
        line: &str,
        revision: u64,
        deltas: &str,
    ) -> Result<&'static str> {
        let chunks: Vec<Value> = serde_json::from_str(deltas)?;
        let key = (tree.to_owned(), line.to_owned());
        let mut kept = self.wire.live.borrow_mut();
        let first = chunks
            .first()
            .and_then(|chunk| Chunk::deserialize(chunk).ok());
        if chunks.len() == 1
            && let Some(chunk) = &first
            && matches!(chunk.kind.as_deref(), Some("queued" | "started"))
        {
            let turn = chunk.turn.as_ref().and_then(Value::as_str);
            let slots = chunk.slots.as_ref().and_then(Value::as_str);
            let queued = chunk.kind.as_deref() == Some("queued");
            let (Some(turn), true) = (
                turn.filter(|turn| utf16_len(turn) <= 128),
                !queued || slots.is_some_and(|slots| utf16_len(slots) <= 128),
            ) else {
                return Ok("refused");
            };
            if kept
                .waits
                .get(&key)
                .is_some_and(|held| revision <= held.revision)
            {
                return Ok("unchanged");
            }
            let wait = Wait {
                revision,
                turn: turn.to_owned(),
                slots: slots.filter(|_| queued).map(str::to_owned),
            };
            kept.waits.insert(key, wait, LIVE_STREAM_LIMIT);
            return Ok("applied");
        }
        let held = kept.streams.get(&key);
        if held.is_some_and(|held| revision <= held.revision) {
            return Ok("unchanged");
        }
        let oversized = deltas.len() > LIVE_BATCH_BYTES;
        let text = first
            .as_ref()
            .filter(|chunk| chunks.len() == 1 && chunk.kind.as_deref() == Some("text"));
        // Batches can be lost or overtake each other. Text without all that
        // comes before it in its segment is never shown: it waits for the
        // rest, and the saved reply stands in for what never comes.
        if text.is_some_and(|chunk| chunk.first == Some(false))
            && held.is_none_or(|held| held.revision.checked_add(1) != Some(revision))
        {
            if kept.early.get(&key).is_none() {
                kept.early
                    .insert(key.clone(), BTreeMap::new(), LIVE_STREAM_LIMIT);
            }
            if let Some(early) = kept.early.get_mut(&key)
                && early.values().map(String::len).sum::<usize>() < LIVE_BATCH_BYTES
            {
                early.insert(revision, deltas.to_owned());
            }
            return Ok("unchanged");
        }
        let previous = kept.streams.get_mut(&key);
        let prefix = text.and_then(|chunk| {
            let text = chunk.text.as_ref()?.as_str()?;
            let turn = chunk.turn.as_ref()?.as_str()?;
            if utf16_len(turn) > 128 {
                return None;
            }
            // A Line numbers each model response's text as its own
            // segment, so a later round's text starts a new live row
            // instead of extending committed prose; a settled segment is
            // committed or about to be. An unnumbered chunk is a Line that
            // predates segments: a commit absorbs the text it sent before.
            let segment = chunk.segment.as_ref().and_then(safe_integer);
            let settled = chunk.settled.as_ref() == Some(&Value::Bool(true));
            let mut prefix = previous
                .filter(|held| held.revision.checked_add(1) == Some(revision))
                .and_then(|held| held.prefix.take())
                .filter(|prior| prior.turn == turn && prior.segment == segment)
                .unwrap_or_else(|| {
                    Rc::new(Prefix {
                        start: revision,
                        turn: turn.to_owned(),
                        segment,
                        settled,
                        after: chunk.after,
                        reply: chunk.reply.clone(),
                        frozen: false,
                        text: String::new(),
                    })
                });
            let current = Rc::make_mut(&mut prefix);
            current.settled = settled;
            if !current.frozen {
                let end =
                    text.floor_char_boundary(text.len().min(LIVE_BATCH_BYTES - current.text.len()));
                current.text.push_str(&text[..end]);
                current.frozen = end < text.len() || current.text.len() == LIVE_BATCH_BYTES;
            }
            Some(prefix)
        });
        let stream = Stream {
            revision,
            batch: (!oversized).then(|| {
                Rc::new(if prefix.is_some() {
                    Batch::Other(chunks)
                } else {
                    serde_json::from_str(deltas).map_or(Batch::Other(chunks), Batch::Keyed)
                })
            }),
            prefix,
        };
        kept.streams.insert(key, stream, LIVE_STREAM_LIMIT);
        Ok(if oversized {
            "snapshot_required"
        } else {
            "applied"
        })
    }

    /// What `line` of `tree` streamed past revision `after` (JSON):
    /// `unchanged`, its `deltas` with their revision, or
    /// `snapshot_required` with the revision and the segment to reseed
    /// from, when known.
    #[must_use]
    pub fn live_deltas(&self, tree: &str, line: &str, after: Option<u64>) -> String {
        // A client without a cursor needs a snapshot.
        let after = after.filter(|after| *after <= MAX_SAFE);
        let observed = self.observed(tree, after.and(Some(line)), after.unwrap_or_default());
        let mut read = match &observed {
            Observed::Unchanged => return json!({"kind": "unchanged"}).to_string(),
            Observed::Snapshot { .. } => json!({"kind": "snapshot_required"}),
            Observed::Deltas { batch, .. } => json!({"kind": "deltas", "deltas": batch.as_ref()}),
        };
        if let Observed::Snapshot {
            revision: Some(revision),
            ..
        }
        | Observed::Deltas { revision, .. } = &observed
        {
            read["revision"] = json!(revision);
        }
        if let Some(prefix) = observed.prefix() {
            read["prefix"] = json!({"start": prefix.start, "turn": prefix.turn,
                "segment": prefix.segment, "settled": prefix.settled, "text": prefix.text,
                "bytes": prefix.text.len()});
        }
        read.to_string()
    }

    /// The turn and budget `line` of `tree` waits on for a model request
    /// (JSON), or `null`.
    #[must_use]
    pub fn live_wait(&self, tree: &str, line: &str) -> String {
        let kept = self.wire.live.borrow();
        let wait = kept.waits.get(&(tree.to_owned(), line.to_owned()));
        match wait.and_then(|wait| Some((&wait.turn, wait.slots.as_ref()?))) {
            Some((turn, slots)) => json!({"turn": turn, "slots": slots}).to_string(),
            None => "null".to_owned(),
        }
    }

    /// Keeps a root line's queue `view` (JSON) at `mark` (JSON) unless a
    /// later one is held; answers as [`Self::queue_changed`].
    fn keep_queue(&self, tree: &str, line: &str, mark: &str, view: &str) -> &'static str {
        let (Some(mark), Ok(view)) = (Mark::read(mark), serde_json::from_str::<QueueView>(view))
        else {
            return "refused";
        };
        let Ok(key) = self.preview(view) else {
            return "refused";
        };
        if self.remember_queue(tree, line, mark, key) {
            "applied"
        } else {
            "unchanged"
        }
    }

    fn preview(&self, view: QueueView) -> Result<String> {
        use crate::hosted::cloud::sql::{Sql, sql_i64};
        let counts = self.run(|home| {
            let mut counts = BTreeMap::new();
            home.protocol().sql().visit(
                concat!(
                    "SELECT command_id,",
                    sql_i64!("count(*)"),
                    " FROM home_blob WHERE chunk_idx=0 GROUP BY command_id"
                ),
                &[],
                |row| {
                    counts.insert(row.text(0)?.to_owned(), row.i64(1)?.unsigned_abs() as usize);
                    Ok(())
                },
            )?;
            Ok(counts)
        })?;
        Ok(frames::queue_preview(view, &counts)?)
    }

    fn remember_queue(&self, tree: &str, line: &str, mark: Mark, key: String) -> bool {
        let mut kept = self.wire.live.borrow_mut();
        let Live {
            queues, reading, ..
        } = &mut *kept;
        let line = line.to_owned();
        if !mark.later_than(queues.get(&line).map(|held| &held.mark)) {
            return false;
        }
        let queue = Queue {
            tree: tree.to_owned(),
            mark,
            key,
        };
        // A read under way is compared with the queue held when it answers,
        // so that one stays until then.
        queues.remove(&line);
        let read = |line: &str| {
            let mut reading = reading.iter().filter_map(Weak::upgrade);
            reading.any(|read| *read == *line)
        };
        while queues.0.len() >= QUEUE_LIMIT
            && let Some(oldest) = queues.0.iter().position(|(held, _)| !read(held))
        {
            queues.0.remove(oldest);
        }
        queues.0.push((line, queue));
        true
    }

    /// Whether the newest queue of `line` holds `id` at `revision`.
    fn queued(&self, line: &str, id: &str, revision: u64) -> bool {
        let kept = self.wire.live.borrow();
        let queue = kept.queues.get(&line.to_owned());
        let queue = queue.and_then(|queue| serde_json::from_str::<Value>(&queue.key).ok());
        let items = queue.as_ref().and_then(|queue| queue["items"].as_array());
        items.is_some_and(|items| {
            let mut items = items.iter();
            items.any(|item| item["id"] == id && item["revision"] == revision)
        })
    }

    /// Forgets what a closed `line` of `tree`, or the whole closed tree,
    /// sent.
    pub fn forget_live(&self, tree: &str, line: Option<&str>) {
        let mut kept = self.wire.live.borrow_mut();
        let ours = |held_tree: &str, held_line: &str| {
            held_tree == tree && line.is_none_or(|line| line == held_line)
        };
        kept.streams
            .0
            .retain(|((held_tree, held_line), _)| !ours(held_tree, held_line));
        kept.early
            .0
            .retain(|((held_tree, held_line), _)| !ours(held_tree, held_line));
        kept.waits
            .0
            .retain(|((held_tree, held_line), _)| !ours(held_tree, held_line));
        kept.activity
            .0
            .retain(|((held_tree, held_line), _)| !ours(held_tree, held_line));
        // A line's queue goes with the line whatever tree held it.
        kept.queues.0.retain(|(held_line, held)| match line {
            Some(line) => held_line != line,
            None => held.tree != tree,
        });
    }

    /// Refreshes `socket`, whose `connection` is as saved, for the
    /// changes `noted` since its last refresh. Answers false when there was
    /// nothing to do or the refresh failed, and its retry is armed.
    ///
    /// # Errors
    /// Fails when the connection cannot be saved or retried.
    pub(super) async fn refresh(
        &self,
        socket: &H::Socket,
        connection: &mut Connection,
        mut noted: Noted,
    ) -> Result<bool> {
        let generation = self.home.generation().to_string();
        let now = self.host.now_ms();
        let woke = connection.checked.as_deref() != Some(generation.as_str());
        let retry = connection.retry.is_some_and(|retry| retry <= now);
        if noted == Noted::default() && !woke && !retry {
            return Ok(false);
        }
        // A retry sends what the failed refresh did not.
        noted.committed |= retry;
        noted.live |= retry;
        noted.activity |= retry;
        let mut exchange = Exchange {
            sockets: self,
            socket,
            connection,
            id: None,
            answered: false,
        };
        let refreshed = exchange.refresh(noted, woke, retry).await;
        let worked = if let Ok(unread) = refreshed {
            connection.checked = Some(generation);
            // Home's alarm starts a new chain of calls, so the queue the
            // client needs is read from its line there.
            connection.retry = if unread {
                Some(now)
            } else {
                connection.retry.filter(|at| *at > now)
            };
            true
        } else {
            connection.retry = Some(self.host.now_ms() + REFRESH_RETRY_MS);
            false
        };
        self.save(socket, connection)?;
        if let Some(retry) = connection.retry {
            self.arm(retry).await?;
        }
        Ok(worked)
    }

    /// What `line` of `tree` streamed past revision `after`.
    fn observed(&self, tree: &str, line: Option<&str>, after: u64) -> Observed {
        let kept = self.wire.live.borrow();
        let latest = line.and_then(|line| kept.streams.get(&(tree.to_owned(), line.to_owned())));
        let Some(latest) = latest else {
            return Observed::Snapshot {
                revision: None,
                prefix: None,
            };
        };
        if latest.revision <= after {
            return Observed::Unchanged;
        }
        let prefix = latest.prefix.clone();
        match &latest.batch {
            Some(batch) if latest.revision == after + 1 => Observed::Deltas {
                revision: latest.revision,
                batch: batch.clone(),
                prefix,
            },
            // A gap may still have a bounded raw-text segment to reseed
            // against the committed baseline.
            _ => Observed::Snapshot {
                revision: Some(latest.revision),
                prefix,
            },
        }
    }

    /// The budget `node`'s line waits on for its current turn, if any.
    fn wait(&self, node: &Attached) -> Option<String> {
        let line = node.line()?;
        let kept = self.wire.live.borrow();
        let wait = kept
            .waits
            .get(&(format!("tree:{}", node.tree_id), line.to_owned()))?;
        (node.turn.as_deref() == Some(wait.turn.as_str()))
            .then(|| wait.slots.clone())
            .flatten()
    }
}

impl<H: HomeHost> Exchange<'_, '_, H>
where
    HomeSockets<H>: HomeBinding,
{
    async fn refresh(&mut self, noted: Noted, woke: bool, retry: bool) -> Result<bool> {
        // First, as a retry does not send them again.
        for (account, known) in &noted.sign_ins {
            self.send(&[frames::signed_in(account, *known)?])?;
        }
        if noted.released
            && let Some(node) = self.connection.node.take()
        {
            self.send(&[frames::detached(node.attachment)?])?;
        }
        let mut unread = false;
        if (woke || noted.committed || noted.live)
            && let Some(mut node) = self.connection.node.take()
        {
            let refreshed = self.refresh_node(&mut node, &noted, woke, retry).await;
            let refreshed = match refreshed {
                Ok(unread) => self.publish_agent_text(&mut node).await.map(|()| unread),
                failed => failed,
            };
            self.connection.node = Some(node);
            unread = refreshed?;
        }
        if noted.queue
            && let Some(mut node) = self.connection.node.take()
        {
            let published = self.publish_queue(&mut node, false, false).await;
            self.connection.node = Some(node);
            unread |= published? || noted.queue_unsure && !retry;
        }
        if (woke || noted.activity)
            && let Some(mut node) = self.connection.node.take()
        {
            // Home counts changes from its start.
            if woke {
                node.activity = 0;
            }
            let published = self.publish_activity(&mut node);
            self.connection.node = Some(node);
            published?;
        }
        if self.connection.watch.is_some() && (woke || noted.changed.is_some() || retry) {
            self.publish_watch(if woke || retry {
                None
            } else {
                noted.changed.and_then(|changed| match changed {
                    Changed::Tree(tree) => Some(tree),
                    Changed::Many => None,
                })
            })?;
        }
        Ok(unread)
    }

    /// Brings `node` up to date. Answers whether the client needs a queue
    /// Home does not hold and may not read here: only `read`, Home's own
    /// alarm, reads a line.
    async fn refresh_node(
        &mut self,
        node: &mut Attached,
        noted: &Noted,
        woke: bool,
        read: bool,
    ) -> Result<bool> {
        let mut baseline = false;
        let mut unread = false;
        let line = node.line.clone();
        if noted.committed || woke {
            // A baseline replaces the live row too. Mid-turn commits land
            // while a later response streams, so the baseline carries the
            // segment still streaming; a settled one is committed or about
            // to be, and is left to its committed row.
            let open = if noted.committed && !woke {
                // Facts delivered in the same turn collapse into one read:
                // yield once so the Tree's later facts land before it.
                self.sockets.host.sleep(0).await;
                self.streaming(node)
            } else {
                None
            };
            let wait = node.tree_at - self.sockets.host.now_ms();
            let due = woke || wait <= 0;
            let mut request = self.read(node);
            request.seed = open.as_ref().map(|(prefix, _)| seed(prefix, &prefix.text));
            request.usage = due;
            let view = self.view(node, &request).await?;
            let Some(view) = view else {
                return Ok(false);
            };
            let (view_baseline, live_bytes) = (view.baseline, view.live_bytes);
            if !view_baseline {
                node.pace(
                    self.sockets.host.now_ms(),
                    view.frames.iter().map(String::len).sum(),
                );
            }
            if !self.apply_view(node, view)? {
                return Ok(false);
            }
            baseline = view_baseline;
            node.seeded(open, live_bytes);
            let force = woke || view_baseline;
            unread = self.publish_queue(node, force, read).await? && force;
            if !due {
                let ms = u32::try_from(wait).unwrap_or(u32::MAX);
                self.sockets.hold_back(&self.connection.conn, node, ms);
            } else if node.topology_rev.is_some() {
                self.publish_topology(node, false).await?;
            }
            self.publish_agent(node, false).await?;
        }
        self.publish_wait(node)?;
        // The line a session moved to may have streamed before the move showed.
        if !(noted.live || woke && node.live > 0 || node.line != line) {
            return Ok(unread);
        }
        let after = if woke { 0 } else { node.live };
        let observed = self
            .sockets
            .observed(&format!("tree:{}", node.tree_id), node.line(), after);
        // Another line's change says nothing about a line that streamed
        // nothing and whose client was shown nothing.
        let silent = matches!(observed, Observed::Snapshot { revision: None, .. });
        if matches!(observed, Observed::Unchanged) || silent && node.live == 0 {
            return Ok(unread);
        }
        if let Some(prefix) = observed.prefix() {
            self.live_text(node, prefix, woke).await?;
        } else if !baseline && !self.keyed_frames(node, &observed, woke)? {
            let mut request = self.read(node);
            request.cursor = None;
            let view = self.view(node, &request).await?;
            if let Some(view) = view {
                self.apply_view(node, view)?;
            }
        }
        node.live = observed.revision();
        Ok(unread)
    }

    /// The attached line's numbered live segment while it still streams,
    /// with the live revision it was read at.
    fn streaming(&self, node: &Attached) -> Option<(Rc<Prefix>, u64)> {
        node.turn.as_ref()?;
        let observed = self
            .sockets
            .observed(&format!("tree:{}", node.tree_id), node.line(), 0);
        let revision = observed.revision();
        observed.prefix().and_then(|prefix| {
            (prefix.segment.is_some()
                && !prefix.settled
                && node.turn.as_deref() == Some(prefix.turn.as_str()))
            .then(|| (prefix.clone(), revision))
        })
    }

    async fn live_text(&mut self, node: &mut Attached, prefix: &Prefix, woke: bool) -> Result<()> {
        if node.turn.as_deref() != Some(prefix.turn.as_str()) {
            // Acceptance and its directory notification may be crossing
            // the first chunk. Read the committed turn before seeding a row.
            let request = self.read(node);
            let view = self.view(node, &request).await?;
            let applied = match view {
                Some(view) => self.apply_view(node, view)?,
                None => false,
            };
            if !applied || node.turn.as_deref() != Some(prefix.turn.as_str()) {
                return Ok(());
            }
        }
        let same_segment = node.live_start == Some(prefix.start);
        let reseed = woke || !same_segment || node.live_bytes.is_none();
        // A settled segment is committed or about to be, and its committed
        // row shows it: no live row is seeded for it.
        if prefix.settled && reseed {
            return Ok(());
        }
        // A new row shows its whole segment. A commit absorbs what a line
        // without segments sent before, so its row goes on from there.
        let offset = if !reseed || same_segment && !woke && prefix.segment.is_none() {
            node.live_offset
        } else {
            0
        };
        // A segment only grows by appending, so the unsent suffix starts
        // at the bytes already sent.
        let text = usize::try_from(offset)
            .ok()
            .and_then(|offset| prefix.text.get(offset..))
            .ok_or(Error::Protocol("a live offset splits a character"))?;
        let bytes = prefix.text.len() as u64;
        if reseed {
            let mut request = self.read(node);
            request.reseed = true;
            request.seed = Some(seed(prefix, text));
            let Some(view) = self.view(node, &request).await? else {
                return Ok(());
            };
            let live_bytes = view.live_bytes;
            if !self.apply_view(node, view)? || live_bytes.is_none_or(|bytes| bytes > MAX_SAFE) {
                return Ok(());
            }
        } else if !text.is_empty() {
            let seq = node.seq + 1;
            let delta = seed(prefix, text);
            let offset_sent = node.live_bytes.unwrap_or_default();
            let frame = frames::live_text(node.attachment, seq, offset_sent, delta)?;
            if !self.send(&[frame])? {
                return Ok(());
            }
            node.seq = seq;
            node.live_bytes = Some(offset_sent + bytes - offset);
        }
        node.live_start = Some(prefix.start);
        node.live_offset = bytes;
        Ok(())
    }

    /// Sends the line's keyed deltas; false when they need a baseline.
    fn keyed_frames(
        &mut self,
        node: &mut Attached,
        observed: &Observed,
        woke: bool,
    ) -> Result<bool> {
        let Observed::Deltas { batch, .. } = observed else {
            return Ok(false);
        };
        let Batch::Keyed(deltas) = batch.as_ref() else {
            return Ok(false);
        };
        if woke {
            return Ok(false);
        }
        let Ok(frames) = frames::live(node.attachment, node.seq, deltas) else {
            return Ok(false);
        };
        if self.send(&frames)? {
            node.seq += frames.len() as u64;
        }
        Ok(true)
    }

    /// Whether the attached turn's model request waits for an account
    /// slot, sent when that changes.
    fn publish_wait(&mut self, node: &mut Attached) -> Result<()> {
        if node.line().is_none() {
            return Ok(());
        }
        let slots = self.sockets.wait(node);
        if node.waiting == slots {
            return Ok(());
        }
        let seq = node.seq + 1;
        let frame = frames::request_wait(node.attachment, seq, slots.clone())?;
        if self.send(&[frame])? {
            node.seq = seq;
            node.waiting = slots;
        }
        Ok(())
    }

    /// The root line's queued follow-ups, sent when they changed or with a
    /// new baseline. The Line holds the queue and sends Home each change.
    /// Only `read`, a client's request or Home's alarm, reads it from the
    /// Line: a call into a line on a path its own work started would make
    /// that line's next calls deeper each time. Answers whether the client's
    /// view is unknown here and must be read.
    async fn publish_queue(
        &mut self,
        node: &mut Attached,
        force: bool,
        read: bool,
    ) -> Result<bool> {
        let Some(line) = node.line().filter(|_| node.root()).map(str::to_owned) else {
            return Ok(false);
        };
        // Home keeps the views of some lines only. One older than the client's
        // came late, after the newer one was dropped.
        let shown = node.queue_mark.clone();
        let held = |sockets: &HomeSockets<H>| {
            let kept = sockets.wire.live.borrow();
            let held = kept.queues.get(&line);
            held.filter(|held| {
                !shown
                    .as_ref()
                    .is_some_and(|mark| mark.later_than(Some(&held.mark)))
            })
            .map(|held| (Some(held.mark.clone()), held.key.clone()))
        };
        let mut latest = held(self.sockets);
        if latest.is_none() && !read {
            return Ok(true);
        }
        if read {
            let reading: Rc<str> = line.as_str().into();
            {
                let mut kept = self.sockets.wire.live.borrow_mut();
                kept.reading.retain(|read| read.strong_count() > 0);
                kept.reading.push(Rc::downgrade(&reading));
            }
            let Some(view) = self.sockets.host.queue(&line).await? else {
                return Ok(false);
            };
            let view = serde_json::from_str::<QueueRead>(&view)?;
            let read = self.sockets.preview(view.view)?;
            // A view the line sent after this read is the later one.
            let tree = format!("tree:{}", node.tree_id);
            // Another view can have come, and gone out, during the read.
            let before = held(self.sockets).map(|(_, key)| key);
            let kept = view.mark.clone().is_some_and(|mark| {
                self.sockets
                    .remember_queue(&tree, &line, mark, read.clone())
            });
            // The line's own push of this view can come later. It is stale
            // then and tells no one, so this read tells the other sockets.
            if kept && before.as_ref() != Some(&read) {
                self.sockets.notice(&node.tree_id, Change::Queue)?;
            }
            let read = (view.mark, read);
            latest = Some(if kept {
                read
            } else {
                held(self.sockets).unwrap_or(read)
            });
        }
        let Some((mark, key)) = latest else {
            return Ok(false);
        };
        let digest = digest_parts(&[&key]);
        if !force && node.queue.as_ref() == Some(&digest) {
            node.queue_mark = mark.or(shown);
            return Ok(false);
        }
        let seq = node.seq + 1;
        let frame = frames::queue_snapshot(node.attachment, seq, &key, self.connection.extended())?;
        if self.send(&[frame])? {
            node.seq = seq;
            node.queue = Some(digest);
            node.queue_mark = mark.or(shown);
        }
        Ok(false)
    }

    /// Re-sends the committed tree when its revision moved, or when
    /// `force`d, so a root's subagent view and Stop-all state stay current
    /// without polling.
    async fn publish_topology(&mut self, node: &mut Attached, force: bool) -> Result<()> {
        if !node.root() {
            return Ok(());
        }
        let Some(tree) = self.sockets.host.topology(&node.tree_id).await? else {
            return Ok(());
        };
        self.send_topology(node, &tree, force)
    }

    /// Sends the committed `tree` (JSON) unless the client holds its
    /// revision and it is not `force`d.
    pub(super) fn send_topology(
        &mut self,
        node: &mut Attached,
        tree: &str,
        force: bool,
    ) -> Result<()> {
        let mut bytes = tree.len();
        let mut tree: TreeView = serde_json::from_str(tree)?;
        if !force && node.topology_rev == Some(tree.revision) {
            return Ok(());
        }
        if !self.connection.takes_agent_results() {
            tree.nodes.iter_mut().for_each(|node| node.result = None);
        }
        let shown = {
            let kept = self.sockets.wire.live.borrow();
            for doing in kept.doing(&node.tree_id, 0) {
                // A turn that ended without word does nothing.
                let agent = tree
                    .nodes
                    .iter_mut()
                    .find(|agent| agent.agent_id == doing.agent && agent.active_turn);
                if let Some(agent) = agent {
                    agent.live_progress.clone_from(&doing.progress);
                    bytes += serde_json::to_string(&doing.progress)?.len();
                }
            }
            kept.changes
        };
        if bytes > TREE_BYTES {
            shrink(&mut tree)?;
        }
        let (seq, revision) = (node.seq + 1, tree.revision);
        let frame = frames::topology_snapshot(node.attachment, seq, tree)?;
        let bytes = frame.len();
        if !self.send(&[frame])? {
            return Ok(());
        }
        let now = self.sockets.host.now_ms();
        if force {
            // The client asked for this one: asking again adds no wait.
            node.tree_at = node.tree_at.max(now + pause(bytes));
        } else {
            node.pace(now, bytes);
        }
        node.seq = seq;
        node.topology_rev = Some(revision);
        node.activity = shown;
        Ok(())
    }

    /// What agents of the tree do, for each that changed since the client was
    /// told, once it holds the tree.
    fn publish_activity(&mut self, node: &mut Attached) -> Result<()> {
        if !self.connection.agent_updates() || node.topology_rev.is_none() {
            return Ok(());
        }
        let (changed, shown) = {
            let kept = self.sockets.wire.live.borrow();
            let changed: Vec<_> = kept.doing(&node.tree_id, node.activity).cloned().collect();
            (changed, kept.changes)
        };
        if changed.is_empty() {
            return Ok(());
        }
        let seq = node.seq + 1;
        let frame = frames::agent_activity(node.attachment, seq, changed)?;
        if self.send(&[frame])? {
            node.seq = seq;
            node.activity = shown;
        }
        Ok(())
    }

    /// The child transcript a root attachment has open: a baseline, or a
    /// patch from the revision the client holds, scoped to that agent. The
    /// root's own cursor, turn and queue are not touched. A child that is
    /// no longer in the tree closes the view.
    async fn publish_agent(&mut self, node: &mut Attached, reset: bool) -> Result<()> {
        let Some(open) = node.agent.clone() else {
            return Ok(());
        };
        let (prefix, live) = self.agent_reply(node, &open);
        let mut read = self.agent_read(node);
        if !reset {
            read.mark.clone_from(&open.mark);
        }
        read.shown.clone_from(&open.shown);
        read.live = prefix.as_ref().map(|(reply, _)| reply.clone());
        let Some(view) = self.agent_view(node, &open.id, &read).await? else {
            node.agent = None;
            return Ok(());
        };
        if !view.frames.is_empty() && !self.send(&view.frames)? {
            return Ok(());
        }
        node.seq = view.seq;
        // Another line numbers its live text on its own.
        let live = if view.line == open.line { live } else { 0 };
        node.agent = Some(OpenAgent {
            id: open.id,
            mark: Some(view.mark),
            line: view.line,
            live,
            shown: open.shown.filter(|_| !view.dropped),
            sent: if view.dropped { 0 } else { open.sent },
        });
        match prefix {
            Some((reply, prefix)) if view.live => self.agent_text(node, reply, &prefix.text),
            _ => Ok(()),
        }
    }

    /// Sends the open child's live text past what the client was sent. Only
    /// a reply it does not show yet reads the Tree, which says whether it is
    /// still live.
    async fn publish_agent_text(&mut self, node: &mut Attached) -> Result<()> {
        let Some(open) = &node.agent else {
            return Ok(());
        };
        let (prefix, live) = self.agent_reply(node, open);
        if live <= open.live {
            return Ok(());
        }
        let Some((reply, prefix)) = prefix else {
            return Ok(());
        };
        if open.shown.as_ref() != Some(&reply) {
            return self.publish_agent(node, false).await;
        }
        self.agent_text(node, reply, &prefix.text)?;
        if let Some(open) = &mut node.agent {
            open.live = live;
        }
        Ok(())
    }

    /// The reply the `open` child's line streams, when this client may be
    /// shown it, with the live revision it was read at. A settled reply is
    /// saved or about to be, so no live row starts for it.
    fn agent_reply(
        &self,
        node: &Attached,
        open: &OpenAgent,
    ) -> (Option<(LiveReply, Rc<Prefix>)>, u64) {
        if !self.connection.agent_updates() {
            return (None, 0);
        }
        let observed =
            self.sockets
                .observed(&format!("tree:{}", node.tree_id), open.line.as_deref(), 0);
        let reply = observed.prefix().and_then(|prefix| {
            let reply = LiveReply {
                start: prefix.start,
                turn: prefix.turn.clone(),
                after: prefix.after?,
            };
            (!prefix.settled || open.shown.as_ref() == Some(&reply))
                .then(|| (reply, prefix.clone()))
        });
        (reply, observed.revision())
    }

    /// Sends what the client misses of `reply`'s `text`, which only grows. A
    /// reply it does not show yet starts there without text too: it takes the
    /// place of one given up.
    fn agent_text(&mut self, node: &mut Attached, reply: LiveReply, text: &str) -> Result<()> {
        let Some(open) = &mut node.agent else {
            return Ok(());
        };
        let shown = open.shown.as_ref() == Some(&reply);
        let offset = if shown { open.sent } else { 0 };
        let rest = usize::try_from(offset)
            .ok()
            .and_then(|offset| text.get(offset..))
            .ok_or(Error::Protocol("a live offset splits a character"))?;
        if shown && rest.is_empty() {
            return Ok(());
        }
        let seq = node.seq + 1;
        let frame = frames::agent_text(node.attachment, seq, &open.id, &reply, offset, rest)?;
        if self.send(&[frame])? {
            node.seq = seq;
            open.shown = Some(reply);
            open.sent = text.len() as u64;
        }
        Ok(())
    }

    /// A read of the open child's transcript as a baseline.
    fn agent_read(&self, node: &Attached) -> AgentRead {
        AgentRead {
            attachment: node.attachment,
            generation: self.connection.generation.clone().unwrap_or_default(),
            seq: node.seq,
            mark: None,
            shown: None,
            live: None,
        }
    }

    async fn agent_view(
        &self,
        node: &Attached,
        agent: &str,
        read: &AgentRead,
    ) -> Result<Option<AgentView>> {
        let read = serde_json::to_string(read)?;
        let view = self
            .sockets
            .host
            .wire_agent(&node.tree_id, agent, &read)
            .await?;
        Ok(view.map(|view| serde_json::from_str(&view)).transpose()?)
    }

    /// A read of `node`'s transcript from what the client was last sent.
    pub(super) fn read(&self, node: &Attached) -> AttachmentRead {
        AttachmentRead {
            extensions: self.connection.extended(),
            root_account: self.connection.takes_root_account(),
            row_origins: self.connection.takes_row_origins(),
            attachment: node.attachment,
            generation: self.connection.generation.clone().unwrap_or_default(),
            id: None,
            retained: None,
            cursor: node.cursor.clone(),
            turn: node.turn.clone(),
            terminal: node.terminal.clone(),
            seq: node.seq,
            history: None,
            seed: None,
            reseed: false,
            usage: false,
        }
    }

    /// The Tree's view for `read` of `node`, or none when the node is gone.
    pub(super) async fn view(
        &self,
        node: &Attached,
        read: &AttachmentRead,
    ) -> Result<Option<View>> {
        let read = serde_json::to_string(read)?;
        let view = self
            .sockets
            .host
            .wire_attach(&node.tree_id, &node.agent_id, &read)
            .await?;
        let mut view: Option<View> = view.map(|view| serde_json::from_str(&view)).transpose()?;
        if let Some(view) = &mut view
            && let Some(frame) = view.limited.and_then(|at| view.frames.get_mut(at))
            && let Some(accounts) = self.sockets.option_accounts().await?
        {
            *frame = frames::offer_accounts(frame, &accounts)?;
        }
        Ok(view)
    }

    /// Sends `view` and keeps what it moved; false when it was not sent.
    fn apply_view(&mut self, node: &mut Attached, view: View) -> Result<bool> {
        if !self.send(&view.frames)? {
            return Ok(false);
        }
        // A client forgets a wait when its turn ends.
        if node.turn != view.turn {
            node.live_bytes = None;
            node.live_start = None;
            node.live_offset = 0;
            node.waiting = None;
        } else if view.baseline {
            node.live_bytes = None;
        }
        if let Some(bytes) = view.live_bytes.filter(|bytes| *bytes <= MAX_SAFE) {
            node.live_bytes = Some(bytes);
        }
        node.cursor = view.cursor;
        if let Some(seq) = view.seq {
            node.seq = seq;
        }
        node.turn = view.turn.filter(|turn| valid_turn(turn));
        node.terminal = view.terminal.filter(|turn| valid_turn(turn));
        // Each line numbers its live batches on its own.
        if node.line != view.line {
            node.live = 0;
        }
        node.line = view.line;
        node.baselines += u64::from(view.baseline);
        Ok(true)
    }

    /// Attaches `address`, replacing any attachment without a `detached`
    /// frame: that frame tells the client its session left the host.
    pub(super) async fn attach(
        &mut self,
        address: NodeAddress,
        retained: Option<v14::RetainedRevision>,
    ) -> Result<()> {
        let tree = address.tree_id.clone();
        if !self.sockets.run(|home| home.owns_tree(&tree))? {
            self.refuse(RequestRefusal::UnknownNode)?;
            return Ok(());
        }
        let attachment = self.connection.next;
        self.connection.next += 1;
        let mut node = Attached::new(address, attachment);
        let mut request = self.read(&node);
        request.id = Some(self.request_id()?.to_string());
        request.retained = retained;
        let Ok(view) = self.view(&node, &request).await else {
            self.refused()?;
            return Ok(());
        };
        let Some(mut view) = view else {
            self.refuse(RequestRefusal::UnknownNode)?;
            return Ok(());
        };
        // Only that read names the running turn. While its reply streams, a
        // second one carries the reply so far, always as a page: what the
        // client retained of it may be shorter.
        node.line.clone_from(&view.line);
        node.turn.clone_from(&view.turn);
        let open = self.streaming(&node);
        if let Some((prefix, _)) = &open {
            request.seed = Some(seed(prefix, &prefix.text));
            request.retained = None;
            if let Ok(Some(seeded)) = self.view(&node, &request).await {
                view = seeded;
            }
        }
        let live_bytes = view.live_bytes;
        if !self.apply_view(&mut node, view)? {
            self.connection.node = None;
            return Ok(());
        }
        node.seeded(open, live_bytes);
        self.publish_wait(&mut node)?;
        // The client asked for this session, so its queue is read from the
        // line: one Home holds can have come late. The attachment is saved
        // first, as without the read.
        self.connection.node = Some(node.clone());
        self.sockets.save(self.socket, self.connection)?;
        let published = self.publish_queue(&mut node, true, true).await;
        self.connection.node = Some(node);
        if published.is_err() {
            let retry = self.sockets.host.now_ms() + REFRESH_RETRY_MS;
            self.connection.retry = Some(retry);
            self.sockets.arm(retry).await?;
        }
        Ok(())
    }

    pub(super) async fn queue_item(
        &mut self,
        attachment: AttachmentId,
        id: String,
        revision: u64,
        offset: u64,
    ) -> Result<()> {
        let Some(node) = self.root(attachment)? else {
            return Ok(());
        };
        let Some(line) = node.line() else {
            self.refused()?;
            return Ok(());
        };
        let Some(raw) = self.sockets.host.queue(line).await? else {
            self.refused()?;
            return Ok(());
        };
        let view: QueueRead = serde_json::from_str(&raw)?;
        let Some(item) = view
            .view
            .items
            .into_iter()
            .find(|item| item.id == id && item.revision == revision)
        else {
            self.answer(frames::draft_refusal(
                self.request_id()?,
                v14::RequestRefusalV14::QueueItemChanged,
            )?)?;
            return Ok(());
        };
        let Some(start) = usize::try_from(offset)
            .ok()
            .filter(|start| item.text.is_char_boundary(*start))
        else {
            self.malformed_input()?;
            return Ok(());
        };
        let end = item
            .text
            .floor_char_boundary((start + 32768).min(item.text.len()));
        self.answer(frames::answer(
            self.request_id()?,
            v14::AnswerV14::QueueItem {
                id,
                revision,
                offset,
                end: end as u64,
                last: end == item.text.len(),
                text: item.text[start..end].to_owned(),
            },
        )?)?;
        Ok(())
    }

    /// Applies `edit` to the attached root's queue, then sends the queue. For
    /// a client that takes queue answers the answer follows it and says what
    /// became of the edit. For another the answer goes first, and a verdict
    /// that names the item last.
    pub(super) async fn edit_queue(
        &mut self,
        attachment: AttachmentId,
        edit: QueueEdit,
    ) -> Result<()> {
        let Some(mut node) = self.root(attachment)? else {
            return Ok(());
        };
        let Some(line) = node.line().map(str::to_owned) else {
            self.refuse(super::root_only())?;
            return Ok(());
        };
        let item = edited_item(&edit);
        let applied = match self.sockets.host.edit_queue(&line, &edit).await {
            Ok(applied) => applied,
            // The line can have done it.
            Err(error) => {
                self.unknown_outcome()?;
                return Err(error);
            }
        };
        let Some(applied) = applied.filter(|applied| *applied || item.is_some()) else {
            self.refused()?;
            return Ok(());
        };
        let answers = self.connection.takes_queue_answers();
        if !answers && !self.ok(wire::Answer::Accepted { duplicate: false })? {
            return Ok(());
        }
        let published = self.publish_queue(&mut node, true, true).await;
        self.connection.node = Some(node.clone());
        if answers {
            if applied {
                self.ok(wire::Answer::Accepted { duplicate: false })?;
            } else if published.is_err()
                || item.is_some_and(|(id, revision)| self.sockets.queued(&line, id, revision))
            {
                self.refused()?;
            } else {
                let changed = v14::RequestRefusalV14::QueueItemChanged;
                self.answer(frames::draft_refusal(self.request_id()?, changed)?)?;
            }
            return published.map(drop);
        }
        published?;
        // Resume and recover name no item, so no item verdict follows.
        let Some((id, _)) = item else {
            return Ok(());
        };
        let seq = node.seq + 1;
        let frame = frames::queue_edit(node.attachment, seq, id.to_owned(), applied)?;
        if self.send(&[frame])? {
            node.seq = seq;
        }
        self.connection.node = Some(node);
        Ok(())
    }

    /// Sends a replacement baseline of the root, with the reply still
    /// streaming, or of the open child transcript `agent`.
    pub(super) async fn resync(
        &mut self,
        attachment: AttachmentId,
        agent: Option<String>,
    ) -> Result<()> {
        let Some(mut node) = self.attached(attachment, &[])?.cloned() else {
            return Ok(());
        };
        if let Some(agent) = agent {
            if node.agent.as_ref().map(|open| &open.id) != Some(&agent) {
                self.refuse(RequestRefusal::UnknownNode)?;
                return Ok(());
            }
            if self.ok(wire::Answer::Accepted { duplicate: false })? {
                let mut published = self.publish_agent(&mut node, true).await;
                if published.is_ok() {
                    published = self.publish_agent_text(&mut node).await;
                }
                self.connection.node = Some(node);
                published?;
            }
            return Ok(());
        }
        let mut request = self.read(&node);
        request.cursor = None;
        let open = self.streaming(&node);
        request.seed = open.as_ref().map(|(prefix, _)| seed(prefix, &prefix.text));
        let view = self.view(&node, &request).await?;
        self.ok(wire::Answer::Accepted { duplicate: false })?;
        if let Some(view) = view {
            let live_bytes = view.live_bytes;
            if self.apply_view(&mut node, view)? {
                node.seeded(open, live_bytes);
            }
            self.connection.node = Some(node);
        }
        Ok(())
    }

    /// Opens the child transcript `agent` on the attached root. Every
    /// connection may have it open, each at its own place in it.
    pub(super) async fn open_agent(
        &mut self,
        attachment: AttachmentId,
        agent: String,
    ) -> Result<()> {
        let Some(mut node) = self.root(attachment)? else {
            return Ok(());
        };
        // The id is bounded as call detail bounds one.
        if agent.encode_utf16().count() > MAX_CALL_ID {
            self.malformed_input()?;
            return Ok(());
        }
        let read = self.agent_read(&node);
        let view = match self.agent_view(&node, &agent, &read).await {
            Ok(Some(view)) => view,
            Ok(None) => {
                self.refuse(RequestRefusal::UnknownNode)?;
                return Ok(());
            }
            Err(_) => return self.refused(),
        };
        if !self.ok(wire::Answer::Accepted { duplicate: false })? {
            return Ok(());
        }
        if self.send(&view.frames)? {
            node.seq = view.seq;
            node.agent = Some(OpenAgent {
                id: agent,
                mark: Some(view.mark),
                line: view.line,
                live: 0,
                shown: None,
                sent: 0,
            });
            let streamed = self.publish_agent_text(&mut node).await;
            self.connection.node = Some(node);
            streamed?;
        }
        Ok(())
    }
}

impl Attached {
    /// A new attachment to `address`, before its first view.
    fn new(address: NodeAddress, attachment: AttachmentId) -> Self {
        Self {
            tree_id: address.tree_id,
            agent_id: address.agent_id,
            attachment,
            seq: 0,
            turn: None,
            baselines: 0,
            cursor: None,
            terminal: None,
            line: None,
            live: 0,
            live_bytes: None,
            live_start: None,
            live_offset: 0,
            waiting: None,
            queue: None,
            queue_mark: None,
            topology_rev: None,
            tree_at: 0,
            activity: 0,
            agent: None,
            rest: serde_json::Map::new(),
        }
    }

    /// Holds back the next agent tree and usage for the `bytes` sent `now`.
    fn pace(&mut self, now: i64, bytes: usize) {
        self.tree_at = self.tree_at.max(now) + pause(bytes);
    }

    /// Records that a sent baseline carried `open`, the segment streaming at
    /// that live revision, as a live row of `live_bytes`; none when it did not.
    fn seeded(&mut self, open: Option<(Rc<Prefix>, u64)>, live_bytes: Option<u64>) {
        if let Some((prefix, revision)) = open
            && live_bytes.is_some_and(|bytes| bytes <= MAX_SAFE)
        {
            self.live_start = Some(prefix.start);
            self.live_offset = prefix.text.len() as u64;
            self.live = revision;
        }
    }
}

/// A line's queue as it answers a read, with the mark it was read at.
#[derive(Deserialize)]
struct QueueRead {
    #[serde(flatten)]
    view: QueueView,
    #[serde(default, deserialize_with = "read_mark")]
    mark: Option<Mark>,
}

fn read_mark<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Mark>, D::Error> {
    let mark = Value::deserialize(deserializer)?;
    Ok(Mark::read(&mark.to_string()))
}

/// How long `bytes` of agent trees or usage hold back the next, in ms.
fn pause(bytes: usize) -> i64 {
    i64::try_from(bytes / TREE_BYTES_PER_MS).unwrap_or_default()
}

/// Makes `tree` fit [`TREE_BYTES`]. Prompts and long descriptions go first,
/// then agents that settled: closed ones, then completed ones, then those that
/// did not succeed, each the earliest to end first. The root and every agent
/// at work stay: a tree holds few of them.
fn shrink(tree: &mut TreeView) -> Result<()> {
    for node in &mut tree.nodes {
        node.prompt.clear();
        node.description = bounded_text(&node.description, DESCRIPTION_BYTES);
    }
    let mut excess = serde_json::to_string(tree)?
        .len()
        .saturating_sub(TREE_BYTES);
    let mut settled = Vec::new();
    for node in &tree.nodes {
        if node.parent_agent_id.is_some() && node.status.settles_a_wait() {
            let worth = match node.status {
                NodeStatus::Closed => 0,
                NodeStatus::Completed => 1,
                _ => 2,
            };
            let bytes = serde_json::to_string(node)?.len() + 1;
            settled.push((worth, node.ended_at_unix, node.agent_id.clone(), bytes));
        }
    }
    settled.sort_unstable();
    let mut dropped = HashSet::new();
    for (_, _, agent, bytes) in settled {
        if excess == 0 {
            break;
        }
        excess = excess.saturating_sub(bytes);
        dropped.insert(agent);
    }
    tree.nodes.retain(|node| !dropped.contains(&node.agent_id));
    Ok(())
}

/// The queued item `edit` names, if it names one.
fn edited_item(edit: &QueueEdit) -> Option<(&str, u64)> {
    match edit {
        QueueEdit::Edit { id, revision, .. }
        | QueueEdit::Delete { id, revision }
        | QueueEdit::SendNow { id, revision }
        | QueueEdit::Move { id, revision, .. } => Some((id, *revision)),
        _ => None,
    }
}

fn seed(prefix: &Prefix, text: &str) -> LineDelta {
    LineDelta::Text(LiveText {
        start: prefix.start,
        turn: prefix.turn.clone(),
        text: text.to_owned(),
        after: prefix.after,
        reply: prefix.reply.clone(),
    })
}

/// A turn id as a client may be shown it.
fn valid_turn(turn: &str) -> bool {
    turn.len() == 36
        && turn
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase() || byte == b'-')
}

fn safe_integer(value: &Value) -> Option<i64> {
    let number = value.as_i64()?;
    (number.unsigned_abs() <= MAX_SAFE).then_some(number)
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}
