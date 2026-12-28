//! One open transcript as a list to draw: rows, and runs of tool work folded
//! into groups.

use std::iter::Peekable;

use plakd_wire_types::views::presentation::ActivityState;
use plakd_wire_types::views::transcript::{NoticePlacement, NoticeTone, RowKey, TranscriptRow};

mod identity;
use identity::Identities;

/// One row as the view of the host's transcript holds it.
#[derive(Clone, Copy, Debug)]
pub struct Row<'a> {
    pub key: RowKey,
    pub row: &'a TranscriptRow,
    /// Body bytes the page omitted.
    pub truncated: Option<u64>,
    /// Whether it differs from what the view held under this key before.
    pub changed: bool,
}

/// What a UI keys a row by. It outlives the row's key: a reply keeps it from
/// its first live text to its stored row.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RowId {
    /// The first key the row was seen under.
    key: RowKey,
    /// Tells apart rows the host streamed under one key in turn.
    reuse: u32,
}

/// What a UI keys a tool group by, such as to keep it unfolded: the step that
/// named it, while the group holds that step.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct GroupId(RowKey);

/// One item of the list.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Entry {
    /// A row on its own. Its key is where its content is read.
    Row {
        id: RowId,
        key: RowKey,
    },
    Group(ToolGroup),
}

/// A run of tool work that no other row interrupts.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolGroup {
    pub id: GroupId,
    /// In transcript order; never empty.
    pub steps: Vec<RowKey>,
    /// The step to show while the group runs; `None` once it is over.
    pub latest: Option<RowKey>,
}

/// The one run of entries an update replaced. Entries outside it are the same
/// and so is their content.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Splice {
    /// The first entry replaced.
    pub start: usize,
    /// How many entries were there.
    pub removed: usize,
    /// How many are there now.
    pub inserted: usize,
}

/// The list of one session, fed by the view that holds its rows.
#[derive(Debug, Default)]
pub struct Transcript {
    entries: Option<Vec<Entry>>,
    identities: Identities,
}

impl Transcript {
    /// The list in order; `None` until the first [`Transcript::update`].
    pub fn entries(&self) -> Option<&[Entry]> {
        self.entries.as_deref()
    }

    /// A reply the host has stopped streaming and not stored yet. The view no
    /// longer has it, and its entry still names `key`.
    pub fn held(&self, key: RowKey) -> Option<&TranscriptRow> {
        self.identities
            .held()
            .find(|live| live.key == key)
            .map(|live| &live.row)
    }

    /// Takes every row the view holds, in order, and the turn that runs.
    /// Call it after the view applied anything but live text, once an attach
    /// has reported the running turn, and when a turn starts or ends. The
    /// first call always returns a splice, an empty one for no rows.
    pub fn update<'a>(
        &mut self,
        rows: impl IntoIterator<Item = Row<'a>>,
        turn: Option<&str>,
    ) -> Option<Splice> {
        let rows: Vec<Row<'a>> = rows.into_iter().collect();
        self.identities.update(&rows, turn);
        let old = self.entries.take();
        let first = old.is_none();
        let old = old.unwrap_or_default();

        let names = old.iter().filter_map(|entry| match entry {
            Entry::Group(group) => Some(group.id),
            Entry::Row { .. } => None,
        });
        let mut list = List::new(names, turn.is_some());
        let mut held = self.identities.held().peekable();
        for row in &rows {
            while let Some(live) = held.next_if(|live| live.after.is_none_or(|key| key < row.key)) {
                list.push(live.key, &live.row, live.id, false);
            }
            list.push(row.key, row.row, self.identities.id(row.key), row.changed);
        }
        for live in held {
            list.push(live.key, &live.row, live.id, false);
        }
        let (entries, changed) = list.finish();
        let splice = splice(&old, &entries, &changed);
        self.entries = Some(entries);
        splice.or(first.then_some(Splice {
            start: 0,
            removed: 0,
            inserted: 0,
        }))
    }

    /// Takes the whole text of live row `key` after the view appended to it.
    /// Costs what was appended, not the transcript.
    pub fn grow(&mut self, key: RowKey, text: &str) -> Option<Splice> {
        self.identities.grow(key, text);
        let start = self
            .entries
            .as_ref()?
            .iter()
            .rposition(|entry| matches!(entry, Entry::Row { key: held, .. } if *held == key))?;
        Some(Splice {
            start,
            removed: 1,
            inserted: 1,
        })
    }
}

/// Builds the entries, reusing the names of the groups in the old ones.
struct List<N: Iterator<Item = GroupId>> {
    entries: Vec<Entry>,
    changed: Vec<bool>,
    /// The steps since the last row that ends a group.
    steps: Vec<RowKey>,
    steps_changed: bool,
    /// Whether a tool among the steps runs.
    tool_runs: bool,
    /// The names of the old groups not passed yet, in order.
    names: Peekable<N>,
    turn_runs: bool,
}

impl<N: Iterator<Item = GroupId>> List<N> {
    fn new(names: N, turn_runs: bool) -> Self {
        Self {
            entries: Vec::new(),
            changed: Vec::new(),
            steps: Vec::new(),
            steps_changed: false,
            tool_runs: false,
            names: names.peekable(),
            turn_runs,
        }
    }

    fn push(&mut self, key: RowKey, row: &TranscriptRow, id: RowId, changed: bool) {
        match row {
            // The host never shows these.
            TranscriptRow::AutoContinue(_) => return,
            TranscriptRow::Notice(notice)
                if notice.placement() == NoticePlacement::SessionLog
                    && notice.tone != NoticeTone::Error =>
            {
                return;
            }
            // It ends no group, but it is not a step either: it stands first.
            TranscriptRow::Truncated => {}
            row if !row.ends_group() => {
                self.steps.push(key);
                self.steps_changed |= changed;
                self.tool_runs |= row
                    .as_tool()
                    .is_some_and(|tool| tool.activity_state() == ActivityState::Running);
                return;
            }
            _ => {}
        }
        self.end_group(false);
        self.entries.push(Entry::Row { id, key });
        self.changed.push(changed);
    }

    /// Closes the open group, if any. At the tail of a running turn more work
    /// may follow, so the group still runs between two tools.
    fn end_group(&mut self, tail: bool) {
        let steps = std::mem::take(&mut self.steps);
        let runs = self.turn_runs && (tail || self.tool_runs);
        let changed = std::mem::take(&mut self.steps_changed);
        self.tool_runs = false;
        let (Some(&first), Some(&last)) = (steps.first(), steps.last()) else {
            return;
        };
        while self.names.next_if(|name| name.0 < first).is_some() {}
        let id = self
            .names
            .next_if(|name| steps.binary_search(&name.0).is_ok())
            .unwrap_or(GroupId(first));
        self.entries.push(Entry::Group(ToolGroup {
            id,
            steps,
            latest: runs.then_some(last),
        }));
        self.changed.push(changed);
    }

    fn finish(mut self) -> (Vec<Entry>, Vec<bool>) {
        self.end_group(true);
        (self.entries, self.changed)
    }
}

/// What turned `old` into `new`, given which new entries have new content.
fn splice(old: &[Entry], new: &[Entry], changed: &[bool]) -> Option<Splice> {
    let same = |((old, new), changed): &((&Entry, &Entry), &bool)| old == new && !**changed;
    let start = old.iter().zip(new).zip(changed).take_while(same).count();
    let end = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .zip(changed[start..].iter().rev())
        .take_while(same)
        .count();
    let splice = Splice {
        start,
        removed: old.len() - start - end,
        inserted: new.len() - start - end,
    };
    (splice.removed > 0 || splice.inserted > 0).then_some(splice)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
