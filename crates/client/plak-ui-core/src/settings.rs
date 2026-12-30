//! The host's settings: its profiles, its agent templates and its limits.
//!
//! They are one document, saved whole over the revision that was read. Each
//! part is edited on its own, and an edit is always held against the newest
//! document: reading one that another device changed moves the edit onto it.
//! The document stays JSON, so what this client does not know is kept.

use std::collections::{BTreeMap, BTreeSet};

use plak_client::{Body, Call};
use plakd_wire_types::hosted_settings::{DISPLAY_NAME_CHARS, SUMMARY_CHARS, TAG_CHARS, TAG_LIMIT};
use plakd_wire_types::topology::{
    MAX_DIRECT_CHILDREN, MAX_TREE_DEPTH, MAX_TREE_NODES, MAX_WORKING_SET, TemplateName,
};
use serde_json::{Map, Value, json};

use crate::fetched::{UNREADABLE, reason};
use crate::{Fetched, NoAnswer, Out, Ticket};

const ROUTE: &str = "/api/settings";
/// Where [`SettingsAction::Set`] and [`Draft::problem`] find the name.
pub const NAME: &str = "/name";
const COMPAT: &str = "openai-compat";
/// What a local model server may write when its settings do not say.
const COMPAT_OUTPUT: u64 = 4096;
/// The one limit on web searches that every provider takes.
const WEB_SEARCHES: u64 = 5;

/// A part of the settings that is edited and saved on its own. A profile or
/// template without a name is a new one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Part {
    /// Everything but the profiles and templates.
    Host,
    Profile(Option<String>),
    Template(Option<String>),
}

impl Part {
    pub const fn fields(&self) -> &'static [Field] {
        match self {
            Self::Host => HOST,
            Self::Profile(_) => PROFILE,
            Self::Template(_) => TEMPLATE,
        }
    }

    /// `None` for a new one.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Host => None,
            Self::Profile(name) | Self::Template(name) => name.as_deref(),
        }
    }

    /// The table that holds it.
    const fn table(&self) -> &'static str {
        match self {
            Self::Host => "",
            Self::Profile(_) => "/profiles",
            Self::Template(_) => "/templates",
        }
    }

    /// The part as `document` has it, under `name`.
    fn of<'a>(&self, document: &'a Value, name: &str) -> Option<&'a Value> {
        match self {
            Self::Host => Some(document),
            _ => document.pointer(self.table())?.get(name),
        }
    }
}

/// A value that can be edited, and what it may be.
#[derive(Debug)]
pub struct Field {
    /// Where it is in its part, as a JSON pointer.
    pub path: &'static str,
    pub kind: Kind,
    /// Whether it can be left out, for the host to choose.
    pub optional: bool,
}

#[derive(Debug)]
pub enum Kind {
    Text,
    /// One line of at most this many characters.
    Line(usize),
    /// A whole number between these two.
    Number(u64, u64),
    Flag,
    Choice(&'static [&'static str]),
    /// At most this many texts of at most so many characters.
    List(usize, usize),
}

const fn need(path: &'static str, kind: Kind) -> Field {
    let optional = false;
    Field {
        path,
        kind,
        optional,
    }
}

const fn may(path: &'static str, kind: Kind) -> Field {
    let optional = true;
    Field {
        path,
        kind,
        optional,
    }
}

const COMPOSITIONS: Kind =
    Kind::Choice(&["plakous-default", "direct", "code-mode-js", "code-mode-py"]);
const EFFORTS: &[&str] = &["none", "low", "medium", "high", "xhigh", "max", "ultra"];
const ANY_LIST: Kind = Kind::List(usize::MAX, usize::MAX);
const PERCENT: Kind = Kind::Number(1, 100);
const U16: u64 = u16::MAX as u64;
const U32: u64 = u32::MAX as u64;

const HOST: &[Field] = &[
    need("/subagents", Kind::Flag),
    need("/max_model_rounds", Kind::Number(1, 1024)),
    need("/prompts/variant", Kind::Choice(&["parity", "legacy"])),
    may(
        "/orchestration/max_depth",
        Kind::Number(1, MAX_TREE_DEPTH as u64),
    ),
    may(
        "/orchestration/max_children",
        Kind::Number(1, MAX_DIRECT_CHILDREN as u64),
    ),
    may(
        "/orchestration/max_nodes",
        Kind::Number(1, MAX_TREE_NODES as u64),
    ),
    may(
        "/orchestration/workspace_idle_seconds",
        Kind::Number(1, U16),
    ),
    may("/orchestration/workspace_budget_mib", Kind::Number(1, U16)),
    need("/compaction_enabled", Kind::Flag),
    may("/compaction_trigger_percent", PERCENT),
    need("/tools/web_search_max_uses", Kind::Number(1, 20)),
    need("/tools/web_search_allowed_domains", ANY_LIST),
    need("/tools/web_search_blocked_domains", ANY_LIST),
    need("/tools/x_search_allowed_handles", ANY_LIST),
    may("/api/full_window", Kind::Flag),
    may("/openai_compat/base_url", Kind::Text),
    may("/openai_compat/context_window", Kind::Number(1, U32)),
    may("/openai_compat/max_output_tokens", Kind::Number(1, U32)),
    may("/openai_compat/reasoning_field", Kind::Flag),
    may("/openai_compat/strict_tool_schemas", Kind::Flag),
];

const PROFILE: &[Field] = &[
    may("/display_name", Kind::Line(DISPLAY_NAME_CHARS)),
    may("/summary", Kind::Line(SUMMARY_CHARS)),
    may("/tags", Kind::List(TAG_LIMIT, TAG_CHARS)),
    need("/root", Kind::Text),
    need("/working_set", Kind::List(MAX_WORKING_SET, usize::MAX)),
    may("/root_composition", COMPOSITIONS),
];

const TEMPLATE: &[Field] = &[
    may("/display_name", Kind::Line(DISPLAY_NAME_CHARS)),
    may("/summary", Kind::Line(SUMMARY_CHARS)),
    may("/tags", Kind::List(TAG_LIMIT, TAG_CHARS)),
    // Its emptiness matters only where a menu offers the template.
    need("/description", Kind::Text),
    need("/account", Kind::Choice(PROVIDERS)),
    need("/model", Kind::Text),
    may("/effort", Kind::Choice(EFFORTS)),
    need("/max_tier", Kind::Choice(&["mutate", "read_only"])),
    need("/tools", ANY_LIST),
    need("/spawns", ANY_LIST),
    need("/delegation", Kind::Choice(&["explicit", "proactive"])),
    may("/processing_tier", Kind::Choice(&["priority", "ultrafast"])),
    need("/composition", COMPOSITIONS),
    need(
        "/protocol",
        Kind::Choice(&["auto", "chat", "responses", "messages"]),
    ),
    may("/runner", Kind::Text),
    may("/max_turns", Kind::Number(1, U32)),
    may("/compaction_trigger_percent", PERCENT),
    may("/cost_tier", Kind::Number(0, 255)),
    need("/show_model", Kind::Flag),
    need("/may_adopt", Kind::Flag),
    need("/requires_native_mint", Kind::Flag),
];

/// The kinds of account a template can run on.
pub const PROVIDERS: &[&str] = &[
    "claude",
    "codex",
    "grok",
    "anthropic",
    "openai",
    "xai-api",
    "openrouter",
    COMPAT,
];

/// The optional tools that templates on `account` can use; `None` when this
/// client does not know that kind.
pub fn tools(account: &str) -> Option<&'static [&'static str]> {
    Some(match account {
        "claude" | "anthropic" => &["web_search", "web_fetch", "fetch_url"],
        "codex" | "openai" => &["web_search", "fetch_url", "image_gen"],
        "grok" | "xai-api" => &["web_search", "x_search", "fetch_url", "image_gen"],
        "openrouter" => &["web_search", "fetch_url"],
        COMPAT => &["fetch_url"],
        _ => return None,
    })
}

/// What the user put into a field.
#[derive(Clone, Debug)]
pub enum Input {
    /// Also for a number. Nothing leaves an optional field out.
    Text(String),
    Flag(bool),
    List(Vec<String>),
}

impl Field {
    /// What the document holds for `input`. A number that is none stays text,
    /// for [`Field::problem`] to find.
    fn json(&self, input: Input) -> Option<Value> {
        match input {
            Input::Flag(on) => (on || !self.optional).then(|| on.into()),
            Input::List(list) => (!list.is_empty() || !self.optional).then(|| list.into()),
            Input::Text(text) => {
                let text = text.trim();
                if text.is_empty() && self.optional {
                    return None;
                }
                let number = matches!(self.kind, Kind::Number(..)).then(|| text.parse::<u64>());
                Some(match number {
                    Some(Ok(number)) => number.into(),
                    _ => text.into(),
                })
            }
        }
    }

    /// What is wrong with `value`.
    fn problem(&self, value: Option<&Value>) -> Option<String> {
        let long = |text: &str, most| text.chars().count() > most;
        let control = |text: &str| text.chars().any(char::is_control);
        match (&self.kind, value) {
            (Kind::Number(least, most), Some(value)) => match value.as_u64() {
                Some(number) if (*least..=*most).contains(&number) => None,
                _ if *most == U32 => Some("Use a whole number above 0.".into()),
                _ => Some(format!("Use a whole number from {least} to {most}.")),
            },
            (Kind::Line(most), Some(Value::String(text))) if long(text, *most) => {
                Some(format!("Use at most {most} characters."))
            }
            (Kind::Line(_), Some(Value::String(text))) if control(text) => {
                Some("Leave out tabs and line breaks.".into())
            }
            (Kind::List(most, each), Some(value)) => {
                let all: Vec<_> = texts(Some(value)).collect();
                let twice = (1..all.len()).find(|at| all[..*at].contains(&all[*at]));
                if let Some(at) = twice {
                    Some(format!("“{}” is listed twice.", all[at]))
                } else if all.len() > *most {
                    Some(format!("Choose at most {most}."))
                } else if all.iter().any(|text| long(text, *each)) {
                    Some(format!("Use at most {each} characters for each."))
                } else {
                    let odd = *each < usize::MAX && all.iter().any(|text| control(text));
                    odd.then(|| "Leave out tabs and line breaks.".into())
                }
            }
            _ => None,
        }
    }
}

/// The value at `path`; `None` also for one that is null.
fn at<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    value.pointer(path).filter(|value| !value.is_null())
}

fn text<'a>(value: &'a Value, path: &str) -> &'a str {
    at(value, path).and_then(Value::as_str).unwrap_or_default()
}

fn texts(value: Option<&Value>) -> impl Iterator<Item = &str> {
    let all = value.and_then(Value::as_array).into_iter().flatten();
    all.filter_map(Value::as_str)
}

fn entries<'a>(document: &'a Value, table: &str) -> impl Iterator<Item = (&'a String, &'a Value)> {
    let table = document.pointer(table).and_then(Value::as_object);
    table.into_iter().flatten()
}

/// Puts `to` at `path`, or leaves the field out. A table that gets empty is
/// left out too: the host then uses its defaults.
fn put(value: &mut Value, path: &str, to: Option<Value>) {
    let Value::Object(fields) = value else {
        return;
    };
    let path = path.trim_start_matches('/');
    match (path.split_once('/'), to) {
        (Some((table, rest)), to) => {
            let inner = fields.entry(table).or_insert(Value::Null);
            if inner.is_null() {
                *inner = Value::Object(Map::new());
            }
            put(inner, rest, to);
            if inner.as_object().is_some_and(Map::is_empty) {
                fields.remove(table);
            }
        }
        (None, Some(to)) => {
            fields.insert(path.into(), to);
        }
        (None, None) => {
            fields.remove(path);
        }
    }
}

/// Something the user did to the settings.
#[derive(Clone, Debug)]
pub enum SettingsAction {
    /// Read them again.
    Load,
    /// Start an edit, unless there is one.
    Edit(Part),
    /// Start a new profile or template that is like this one.
    Duplicate(Part),
    /// Change a field of the edit, or its [`NAME`].
    Set {
        part: Part,
        path: &'static str,
        to: Input,
    },
    Discard(Part),
    /// Save the edit, unless [`Draft::problem`] then has something to say.
    Save(Part),
    /// Let new sessions use this profile.
    SetDefault(String),
    /// Delete a profile, or a template without [`Settings::uses`].
    Delete(Part),
}

/// Why the last save did not work.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotSaved {
    /// Another device saved first. The edit is kept and can be saved again.
    Outdated,
    /// The host's own reason.
    Refused(String),
    /// No answer came, so it may be saved. Reading the settings tells.
    Unsure(String),
    /// No session could start with it, so the host was not asked.
    Unfit(String),
}

/// An edit of one part that is not saved.
#[derive(Clone, Debug)]
pub struct Draft {
    part: Part,
    name: String,
    /// The part as the host has it: `None` for a new one, and for one that
    /// another device deleted.
    base: Option<Value>,
    /// `base` with the changes.
    value: Value,
    /// What another device changed too.
    both: Vec<&'static str>,
    problems: Vec<(&'static str, String)>,
    failed: Option<NotSaved>,
    /// The names and values that were sent, until the host tells which of them
    /// it has.
    sent: Vec<(String, Value)>,
}

impl Draft {
    fn new(part: Part, name: String, base: Option<Value>, value: Value) -> Self {
        Self {
            part,
            name,
            base,
            value,
            both: Vec::new(),
            problems: Vec::new(),
            failed: None,
            sent: Vec::new(),
        }
    }

    pub const fn part(&self) -> &Part {
        &self.part
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// What the edit has at a field's path.
    pub fn value(&self, path: &str) -> Option<&Value> {
        at(&self.value, path)
    }

    /// Whether something would be lost without it. That is so too while the host
    /// may have an older version of it.
    pub fn changed(&self) -> bool {
        if !self.sent.is_empty() {
            return true;
        }
        if self.base.is_some() {
            return self.renamed() || self.changes().next().is_some();
        }
        self.gone() || !self.name.is_empty() || self.value != blank(&self.part)
    }

    /// Whether another device deleted what is edited. Saving makes it again.
    pub fn gone(&self) -> bool {
        self.base.is_none() && self.part.name().is_some()
    }

    /// The fields that another device changed too, and what it chose.
    pub fn both(&self) -> impl Iterator<Item = (&'static str, Option<&Value>)> {
        let theirs = |path| self.base.as_ref().and_then(|base| at(base, path));
        let all = self.both.iter().map(move |path| (*path, theirs(path)));
        all.filter(|(path, theirs)| self.value(path) != *theirs)
    }

    /// What is wrong with a field, since the last save.
    pub fn problem(&self, path: &str) -> Option<&str> {
        let mut problems = self.problems.iter();
        let (_, said) = problems.find(|(at, _)| *at == path)?;
        Some(said)
    }

    pub const fn failed(&self) -> Option<&NotSaved> {
        self.failed.as_ref()
    }

    fn renamed(&self) -> bool {
        self.part.name().is_some_and(|name| name != self.name)
    }

    fn changes(&self) -> impl Iterator<Item = &'static Field> {
        let was = |path| self.base.as_ref().and_then(|base| at(base, path));
        let fields = self.part.fields().iter();
        fields.filter(move |field| was(field.path) != self.value(field.path))
    }

    fn set(&mut self, path: &'static str, to: Input) {
        self.problems.retain(|(at, _)| *at != path);
        if path == NAME {
            if let Input::Text(name) = to {
                name.trim().clone_into(&mut self.name);
            }
        } else if let Some(field) = self.part.fields().iter().find(|field| field.path == path) {
            put(&mut self.value, path, field.json(to));
        }
    }

    /// Moves the changes onto the part as `document` has it, which was read
    /// after all that was sent.
    fn rebase(&mut self, document: &Value) {
        let sent = std::mem::take(&mut self.sent);
        if let Some((name, _)) = sent.iter().find(|sent| self.landed(sent, document)) {
            if let Part::Profile(own) | Part::Template(own) = &mut self.part {
                *own = Some(name.clone());
            }
            self.both.clear();
            self.failed = None;
        }
        let Some(name) = self.part.name().or((self.part == Part::Host).then_some("")) else {
            return;
        };
        let Some(theirs) = self.part.of(document, name) else {
            self.base = None;
            return;
        };
        let mut value = theirs.clone();
        for Field { path, .. } in self.part.fields() {
            // What the field had here before: a change is what differs from any.
            let sent = sent.iter().map(|(_, value)| at(value, path));
            let base = self.base.as_ref().and_then(|base| at(base, path));
            let mut had = sent.chain([base]);
            let mine = at(&self.value, path);
            if had.clone().all(|had| had == mine) {
                continue;
            }
            if had.all(|had| had != at(theirs, path)) && !self.both.contains(path) {
                self.both.push(path);
            }
            put(&mut value, path, mine.cloned());
        }
        self.value = value;
        self.base = Some(theirs.clone());
    }

    /// Whether `document` has what was sent.
    fn landed(&self, (name, value): &(String, Value), document: &Value) -> bool {
        let Some(saved) = self.part.of(document, name) else {
            return false;
        };
        if self.part != Part::Host && self.part.name() != Some(name) {
            // The name was free, and an old one goes in the same save.
            let old = self.part.name();
            return old.is_none_or(|old| self.part.of(document, old).is_none());
        }
        self.part.fields().iter().all(|Field { path, .. }| {
            let was = self.base.as_ref().and_then(|base| at(base, path));
            at(value, path) == was || at(value, path) == at(saved, path)
        })
    }

    /// `document` with the edit.
    fn applied(&self, document: &Value) -> Value {
        if self.part == Part::Host {
            return self.value.clone();
        }
        let mut next = document.clone();
        let table = next.pointer_mut(self.part.table());
        if let Some(items) = table.and_then(Value::as_object_mut) {
            if let Some(name) = self.part.name() {
                items.remove(name);
            }
            items.insert(self.name.clone(), self.value.clone());
        }
        match &self.part {
            Part::Profile(Some(name)) if default_profile(document) == Some(name) => {
                set_default(&mut next, &self.value);
            }
            Part::Template(Some(name)) if self.renamed() => rename(&mut next, name, &self.name),
            _ => {}
        }
        next
    }

    /// What the host would refuse in `next`, which is `document` with the
    /// edit, and what would keep an agent from starting that was not wrong
    /// before. The first problem of a field is enough.
    fn check(&self, document: &Value, next: &Value) -> Vec<(&'static str, String)> {
        // With the new name only, so that what follows it is no change.
        let before = self.base.clone().map(|value| {
            let same = Self {
                value,
                ..self.clone()
            };
            same.applied(document)
        });
        let before = before.as_ref().unwrap_or(document);
        let was = self.base.as_ref().and(self.part.of(before, &self.name));
        let now = self.part.of(next, &self.name).unwrap_or(&self.value);
        // A helper that stays is not chosen here, whatever is wrong with it.
        let newly = |path| {
            let had: Vec<_> = texts(was.and_then(|was| at(was, path))).collect();
            let chosen = texts(at(now, path)).filter(|name| !had.contains(name));
            unable(next, chosen).map(|said| (path, said))
        };
        let mut all: Vec<_> = self.name_problem(document).into_iter().collect();
        for field in self.part.fields() {
            let problem = field.problem(self.value(field.path));
            all.extend(problem.map(|said| (field.path, said)));
        }
        match self.part {
            Part::Host => {
                self.check_host(&mut all);
                all.extend(newly_against(document, next));
            }
            Part::Template(_) => {
                // Another provider is chosen here, with all that is wrong with it.
                let was = was.filter(|was| at(was, "/account") == at(now, "/account"));
                let known = was.map_or_default(|was| wrong(before, &self.name, was));
                let new = wrong(next, &self.name, now).into_iter();
                all.extend(new.filter(|problem| !known.contains(problem)));
                if all.is_empty() {
                    all.extend(newly("/spawns"));
                }
                // One that could not start before does not keep this from it.
                let was = |name| {
                    profiles(document).any(|(was, item)| was == name && no_cells(document, item))
                };
                let mut now = profiles(next).filter(|(_, item)| no_cells(next, item));
                if let Some((name, _)) = now.find(|(name, _)| !was(*name)) {
                    let whose = name.map_or("The default profile".into(), |name| {
                        format!("Profile {name}")
                    });
                    let said = format!(
                        "{whose} starts this with Code Mode. {NO_CELLS} Change the profile first."
                    );
                    all.push(("/account", said));
                }
            }
            Part::Profile(_) => {
                // Another lead agent is chosen here, with all that is wrong with it.
                let was = was.filter(|was| at(was, "/root") == at(now, "/root"));
                let known = was.map_or_default(|was| not_led(before, was));
                let new = not_led(next, now).into_iter();
                all.extend(new.filter(|problem| !known.contains(problem)));
                all.extend(newly("/working_set"));
            }
        }
        if let Some(name) = undescribed(next) {
            all.push(match self.part {
                Part::Template(_) if name == self.name => (
                    "/description",
                    "Say what it is good at: another agent chooses it by this.".into(),
                ),
                Part::Template(_) => ("/spawns", no_description(name)),
                _ => ("/working_set", no_description(name)),
            });
        }
        all
    }

    fn name_problem(&self, document: &Value) -> Option<(&'static str, String)> {
        let name = &*self.name;
        let known = |byte: u8| byte.is_ascii_alphanumeric() || b"._-".contains(&byte);
        let said = match self.part {
            Part::Host => return None,
            _ if name.is_empty() => "Give it a name.",
            Part::Template(_) if TemplateName::parse(name).is_err() => {
                "Use a lowercase letter, then up to 31 lowercase letters, digits or hyphens. \
                 A few names, such as “root”, are taken."
            }
            Part::Profile(_)
                if name.len() > 64
                    || !name.bytes().all(known)
                    || !name.as_bytes()[0].is_ascii_alphanumeric() =>
            {
                "Use up to 64 letters, digits, dots, hyphens or underscores, \
                 and start with a letter or digit."
            }
            _ if self.part.name() != Some(name) && self.part.of(document, name).is_some() => {
                "This name is in use."
            }
            Part::Template(Some(ref was)) if self.renamed() && has_line_tools(document, was) => {
                "The host’s owner gave this template tools by its name, so the name must stay."
            }
            _ => return None,
        };
        Some((NAME, said.into()))
    }

    fn check_host(&self, all: &mut Vec<(&'static str, String)>) {
        let listed = |path| texts(self.value(path)).next().is_some();
        if listed("/tools/web_search_allowed_domains")
            && listed("/tools/web_search_blocked_domains")
        {
            all.push((
                "/tools/web_search_blocked_domains",
                "Set allowed or blocked domains, not both.".into(),
            ));
        }
        let Some(compat) = self.value("/openai_compat") else {
            return;
        };
        if text(compat, "/base_url").is_empty() {
            let said = "Give the server’s address, or clear the other fields.";
            all.push(("/openai_compat/base_url", said.into()));
        }
        let output = at(compat, "/max_output_tokens").map_or(Some(COMPAT_OUTPUT), Value::as_u64);
        match at(compat, "/context_window").map(Value::as_u64) {
            None => all.push((
                "/openai_compat/context_window",
                "Say how many tokens the model takes.".into(),
            )),
            Some(Some(window)) if output.is_some_and(|output| window <= output) => all.push((
                "/openai_compat/context_window",
                format!(
                    "Use more than the {} tokens of an answer.",
                    output.unwrap_or_default()
                ),
            )),
            Some(_) => {}
        }
    }
}

/// What keeps an agent of this template from starting, with the settings of
/// `document`.
fn unfit(document: &Value, template: &Value) -> Vec<(&'static str, String)> {
    let account = text(template, "/account");
    let mut all = Vec::new();
    for (path, said) in [
        ("/account", "Choose a provider."),
        ("/model", "Choose a model."),
    ] {
        if text(template, path).is_empty() {
            all.push((path, said.into()));
        }
    }
    if account == COMPAT {
        if at(template, "/effort").is_some() {
            all.push(("/effort", "A local model server takes no effort.".into()));
        }
        if text(template, "/composition").starts_with("code-mode") {
            all.push(("/composition", NO_CELLS.into()));
        }
    }
    let against = against(document, template);
    all.extend(against.map(|(_, path, said)| (path, said.into())));
    // What a provider that this client does not know allows, only the host can say.
    let Some(known) = tools(account) else {
        return all;
    };
    for tool in texts(at(template, "/tools")).filter(|tool| !known.contains(tool)) {
        let said = format!("This provider does not offer {tool}.");
        all.push(("/tools", said));
    }
    if account != "codex" && at(template, "/processing_tier").is_some() {
        all.push(("/processing_tier", "Only Codex has another speed.".into()));
    }
    if account != "openrouter" && !matches!(text(template, "/protocol"), "" | "auto") {
        let said = "Only OpenRouter has another protocol.";
        all.push(("/protocol", said.into()));
    }
    all
}

const NO_CELLS: &str = "A local model server cannot run Code Mode.";

/// The lead agent of `profile` as it starts: the profile can choose how it gets
/// its tools, in place of its template.
fn lead(document: &Value, profile: &Value) -> Option<Value> {
    let root = text(profile, "/root");
    let mut lead = Part::Template(None).of(document, root)?.clone();
    if let Some(chosen) = at(profile, "/root_composition") {
        put(&mut lead, "/composition", Some(chosen.clone()));
    }
    Some(lead)
}

/// What keeps the lead agent of `profile` from starting.
fn not_led(document: &Value, profile: &Value) -> Vec<(&'static str, String)> {
    let root = text(profile, "/root");
    if root.is_empty() {
        let said = "Choose one: no session can start without it.";
        return vec![("/root", said.into())];
    }
    let Some(lead) = lead(document, profile) else {
        return vec![("/root", missing(root))];
    };
    let own = unfit(document, &lead).into_iter().map(|problem| {
        // The profile has a field of its own for this.
        if problem.0 == "/composition" {
            return ("/root_composition", problem.1);
        }
        ("/root", format!("{root} cannot start. {}", problem.1))
    });
    // Its helpers are those of the profile. The host only looks for its own.
    let all = reached(document, [root], |_| true).into_iter();
    let gone = all.filter(|(_, template)| template.is_none());
    own.chain(gone.map(|(name, _)| ("/root", missing(name))))
        .collect()
}

/// What keeps agents of the template `name` from starting where `document`
/// starts them. Its own composition does not count when it is only ever a lead
/// agent whose profile chooses another.
fn wrong(document: &Value, name: &str, template: &Value) -> Vec<(&'static str, String)> {
    let leads = || profiles(document).filter(|(_, profile)| text(profile, "/root") == name);
    let chosen = |profile| at(profile, "/root_composition").is_some();
    let helpers = profiles(document).flat_map(|(_, profile)| texts(at(profile, "/working_set")));
    let replaced = leads().next().is_some()
        && leads().all(|(_, profile)| chosen(profile))
        && !reached(document, helpers, |_| true).contains_key(name);
    let mut all = unfit(document, template);
    all.retain(|(path, _)| *path != "/composition" || !replaced);
    all
}

/// Whether `profile` chooses Code Mode for a lead agent that cannot run it.
fn no_cells(document: &Value, profile: &Value) -> bool {
    at(profile, "/root_composition").is_some()
        && not_led(document, profile)
            .iter()
            .any(|(path, _)| *path == "/root_composition")
}

/// Which of the host's own settings keeps an agent of this template from
/// starting, the field of the template that asks for it, and why.
fn against(
    document: &Value,
    template: &Value,
) -> Option<(&'static str, &'static str, &'static str)> {
    let account = text(template, "/account");
    if account == COMPAT && at(document, "/openai_compat").is_none() {
        return Some((
            "/openai_compat/base_url",
            "/account",
            "The host settings have no address of a local model server.",
        ));
    }
    let blocked = "/tools/web_search_blocked_domains";
    let most = "/tools/web_search_max_uses";
    if !texts(at(template, "/tools")).any(|tool| tool == "web_search") {
        None
    } else if matches!(account, "codex" | "openai") && texts(at(document, blocked)).next().is_some()
    {
        let said = "This provider cannot search the web while the host settings block domains.";
        Some((blocked, "/tools", said))
    } else if matches!(account, "openai" | "grok" | "xai-api")
        && at(document, most).is_some_and(|most| *most != WEB_SEARCHES)
    {
        let said = "This provider searches the web only while the host settings allow 5 searches.";
        Some((most, "/tools", said))
    } else {
        None
    }
}

/// The host's setting in `next` that keeps an agent of a profile from starting
/// which could start with `document`.
fn newly_against(document: &Value, next: &Value) -> Option<(&'static str, String)> {
    let starts = |template: &Value| unfit(document, template).is_empty();
    profiles(next).find_map(|(_, profile)| {
        let lead = lead(next, profile).filter(starts)?;
        let root = text(profile, "/root");
        let helpers = || texts(at(profile, "/working_set"));
        // The host starts nothing for a profile that names an agent it lacks.
        let named = reached(next, helpers().chain([root]), |_| true);
        if named.values().any(Option::is_none) {
            return None;
        }
        let stopped = |name, template| {
            let (path, _, said) = against(next, template)?;
            Some((path, format!("{name} could no longer start. {said}")))
        };
        stopped(root, &lead).or_else(|| {
            let mut all = reached(next, helpers(), starts).into_iter();
            all.find_map(|(name, template)| stopped(name, template.filter(|it| starts(it))?))
        })
    })
}

fn no_description(name: &str) -> String {
    format!("{name} needs a description first: an agent chooses it by that.")
}

fn blank(part: &Part) -> Value {
    match part {
        Part::Template(_) => json!({
            "account": "", "model": "", "description": "", "composition": "plakous-default",
            "protocol": "auto", "max_tier": "mutate", "tools": [], "spawns": [],
            "may_adopt": false, "delegation": "explicit", "requires_native_mint": false,
            "show_model": false,
        }),
        _ => json!({"working_set": []}),
    }
}

/// What makes a profile the default one: the document has a copy of it.
const IDENTITY: [&str; 3] = ["/root", "/working_set", "/root_composition"];

/// The profiles by their names, and then the default one.
fn profiles(document: &Value) -> impl Iterator<Item = (Option<&String>, &Value)> {
    let named = entries(document, "/profiles").map(|(name, profile)| (Some(name), profile));
    let default = document.pointer("/default_profile");
    named.chain(default.map(|profile| (None, profile)))
}

/// The profile that new sessions use, unless that has no name.
fn default_profile(document: &Value) -> Option<&str> {
    let default = document.pointer("/default_profile")?;
    let same = |profile: &Value| {
        let mut identity = IDENTITY.iter();
        identity.all(|path| at(profile, path) == at(default, path))
    };
    let named = entries(document, "/profiles").filter(|(_, profile)| same(profile));
    named.map(|(name, _)| name.as_str()).min()
}

/// Copies what this client knows: the host may keep more there, and newer.
fn set_default(document: &mut Value, profile: &Value) {
    if let Some(default) = document.pointer_mut("/default_profile") {
        for Field { path, .. } in PROFILE {
            put(default, path, at(profile, path).cloned());
        }
    }
}

/// Lets everything that names the template `from` name it `to`.
fn rename(document: &mut Value, from: &str, to: &str) {
    fn follow(value: &mut Value, from: &str, to: &str) {
        match value {
            Value::String(name) if name == from => to.clone_into(name),
            Value::Array(names) => names.iter_mut().for_each(|name| follow(name, from, to)),
            _ => {}
        }
    }
    let mut each = |item: &mut Value| {
        for path in ["/root", "/working_set", "/spawns"] {
            if let Some(names) = item.pointer_mut(path) {
                follow(names, from, to);
            }
        }
    };
    if let Some(default) = document.pointer_mut("/default_profile") {
        each(default);
    }
    for table in ["/profiles", "/templates"] {
        let table = document.pointer_mut(table).and_then(Value::as_object_mut);
        table
            .into_iter()
            .flat_map(Map::values_mut)
            .for_each(&mut each);
    }
}

fn has_line_tools(document: &Value, template: &str) -> bool {
    let tools = document.pointer("/line_tools/templates");
    tools.is_some_and(|tools| tools.get(template).is_some())
}

/// The templates `names` and all that agents of theirs can start, with `None`
/// for one that is not there. `starts` tells which can have agents.
fn reached<'a>(
    document: &'a Value,
    names: impl IntoIterator<Item = &'a str>,
    starts: impl Fn(&Value) -> bool,
) -> BTreeMap<&'a str, Option<&'a Value>> {
    let mut pending: Vec<_> = names.into_iter().collect();
    let mut all = BTreeMap::new();
    while let Some(name) = pending.pop() {
        let template = Part::Template(None).of(document, name);
        if all.insert(name, template).is_none() {
            let template = template.filter(|template| starts(template));
            pending.extend(texts(template.and_then(|template| at(template, "/spawns"))));
        }
    }
    all
}

/// A template that an agent can start but could not choose, because it has no
/// description.
fn undescribed(document: &Value) -> Option<&str> {
    let helpers = profiles(document).flat_map(|(_, profile)| texts(at(profile, "/working_set")));
    let mut all = reached(document, helpers, |_| true).into_iter();
    let empty = |template| text(template, "/description").trim().is_empty();
    all.find_map(|(name, template)| template.is_some_and(empty).then_some(name))
}

fn missing(name: &str) -> String {
    format!("There is no agent template “{name}”.")
}

/// What keeps one of the templates `names`, or one that their agents can start,
/// from starting as a helper.
fn unable<'a>(document: &'a Value, names: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut all = reached(document, names, |_| true).into_iter();
    all.find_map(|(name, template)| {
        let Some(template) = template else {
            return Some(missing(name));
        };
        let (_, said) = unfit(document, template).into_iter().next()?;
        Some(format!("{name} cannot start. {said}"))
    })
}

/// What names a template.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Use<'a> {
    /// The default profile, when it has no name.
    DefaultProfile,
    Profile(&'a str),
    Template(&'a str),
    /// The tools that the host's owner gives to templates.
    OwnerTools,
}

#[derive(Debug)]
struct Saved {
    revision: String,
    /// `None` until the host's owner has saved the first settings.
    document: Option<Value>,
}

fn parse(body: &Body) -> Option<Saved> {
    let revision = body.value.get("revision")?.as_str()?.to_owned();
    let document = body.value.get("document")?;
    let known = document.is_null() || document.pointer("/templates").is_some();
    known.then(|| Saved {
        revision,
        document: (!document.is_null()).then(|| document.clone()),
    })
}

/// The host's settings and the edits that are not saved.
#[derive(Debug, Default)]
pub struct Settings {
    saved: Fetched<Saved>,
    /// Each is on top of what `saved` has: what is read moves them all, and
    /// nothing is read while a save runs. So a save sends the revision that its
    /// edit was made for.
    drafts: Vec<Draft>,
    /// The save that runs, and the edit that it is for.
    saving: Option<(Ticket, Option<Part>)>,
    /// Whether a read is put off until that save ends.
    late: bool,
    /// What was to be deleted, until the host tells whether it still has it, or
    /// the user goes on with its edit.
    deleted: Option<Part>,
    failed: Option<NotSaved>,
}

impl Settings {
    /// The settings as the host has them, as JSON.
    pub fn document(&self) -> Option<&Value> {
        self.saved.value()?.document.as_ref()
    }

    /// Whether the host answered that it has no settings yet.
    pub fn unset(&self) -> bool {
        (self.saved.value()).is_some_and(|saved| saved.document.is_none())
    }

    /// Why the last read failed, until one works.
    pub fn error(&self) -> Option<&str> {
        self.saved.error()
    }

    /// Whether the host is too old to tell its settings.
    pub fn unsupported(&self) -> bool {
        self.saved.missing()
    }

    pub fn loading(&self) -> bool {
        self.saved.loading()
    }

    /// Whether a save runs. Another one has to wait for it.
    pub const fn saving(&self) -> bool {
        self.saving.is_some()
    }

    /// Whether a read waits for the save that runs. Until then the settings can
    /// be older than what the host has.
    pub const fn late(&self) -> bool {
        self.late
    }

    /// Why [`SettingsAction::SetDefault`] or [`SettingsAction::Delete`] did
    /// not work.
    pub const fn failed(&self) -> Option<&NotSaved> {
        self.failed.as_ref()
    }

    pub fn draft(&self, part: &Part) -> Option<&Draft> {
        self.drafts.iter().find(|draft| draft.part == *part)
    }

    /// The edits, whether or not they changed something.
    pub fn drafts(&self) -> &[Draft] {
        &self.drafts
    }

    pub fn profiles(&self) -> impl Iterator<Item = (&String, &Value)> {
        let document = self.document().into_iter();
        document.flat_map(|document| entries(document, "/profiles"))
    }

    pub fn templates(&self) -> impl Iterator<Item = (&String, &Value)> {
        let document = self.document().into_iter();
        document.flat_map(|document| entries(document, "/templates"))
    }

    /// The profile that new sessions use, unless that has no name.
    pub fn default_profile(&self) -> Option<&str> {
        default_profile(self.document()?)
    }

    /// The models that this host's templates use on `account`. The host has no
    /// list of all there are.
    pub fn models(&self, account: &str) -> BTreeSet<&str> {
        let on = self.templates().map(|(_, template)| template);
        let on = on.filter(|template| text(template, "/account") == account);
        on.map(|template| text(template, "/model")).collect()
    }

    /// What names this template, and keeps it from being deleted.
    pub fn uses(&self, template: &str) -> Vec<Use<'_>> {
        let Some(document) = self.document() else {
            return Vec::new();
        };
        let names = |item: &Value| {
            let mut started = texts(at(item, "/working_set")).chain(texts(at(item, "/spawns")));
            text(item, "/root") == template || started.any(|name| name == template)
        };
        let default = document.pointer("/default_profile");
        let default = default.filter(|_| default_profile(document).is_none());
        let default = default.filter(|item| names(item));
        let mut all: Vec<_> = default.map(|_| Use::DefaultProfile).into_iter().collect();
        let profiles = self.profiles().filter(|(_, item)| names(item));
        all.extend(profiles.map(|(name, _)| Use::Profile(name)));
        let templates = self.templates();
        let templates = templates.filter(|(name, item)| *name != template && names(item));
        all.extend(templates.map(|(name, _)| Use::Template(name)));
        all.extend(has_line_tools(document, template).then_some(Use::OwnerTools));
        all
    }

    pub(crate) fn act(&mut self, action: SettingsAction, out: &mut Out) {
        match action {
            SettingsAction::Load if self.saving() => self.late = true,
            SettingsAction::Load => {
                self.saved.read(Call::get(ROUTE), out);
            }
            SettingsAction::Edit(part) => {
                let Some(document) = self.document().filter(|_| self.draft(&part).is_none()) else {
                    return;
                };
                let name = part.name().unwrap_or_default().to_owned();
                let base = part.of(document, &name).cloned();
                let value = match &base {
                    Some(base) => base.clone(),
                    None if part.name().is_none() => blank(&part),
                    None => return,
                };
                self.drafts.push(Draft::new(part, name, base, value));
            }
            SettingsAction::Duplicate(part) => self.duplicate(&part),
            SettingsAction::Set { part, path, to } => {
                self.deleted.take_if(|deleted| *deleted == part);
                if let Some(draft) = self.draft_mut(&part) {
                    draft.set(path, to);
                }
            }
            SettingsAction::Discard(part) => self.drafts.retain(|draft| draft.part != part),
            SettingsAction::Save(part) => self.save(&part, out),
            SettingsAction::SetDefault(name) => {
                let Some(mut next) = self.document().cloned() else {
                    return;
                };
                let part = Part::Profile(Some(name.clone()));
                let Some(profile) = part.of(&next, &name).cloned() else {
                    return;
                };
                set_default(&mut next, &profile);
                // Without a base: it is chosen now, whatever was wrong with it.
                let chosen = Draft::new(part, name, None, profile);
                match chosen.check(&next, &next).into_iter().next() {
                    Some((_, said)) => self.failed = Some(NotSaved::Unfit(said)),
                    None => drop(self.send(next, None, out)),
                }
            }
            SettingsAction::Delete(part) => {
                let used =
                    matches!(&part, Part::Template(Some(name)) if !self.uses(name).is_empty());
                let (Some(mut next), Some(name), false) =
                    (self.document().cloned(), part.name(), used)
                else {
                    return;
                };
                let table = next.pointer_mut(part.table());
                table
                    .and_then(Value::as_object_mut)
                    .and_then(|table| table.remove(name));
                if self.send(next, None, out) {
                    self.deleted = Some(part);
                }
            }
        }
    }

    fn draft_mut(&mut self, part: &Part) -> Option<&mut Draft> {
        self.drafts.iter_mut().find(|draft| draft.part == *part)
    }

    /// Starts a new part from this one, in place of another new one.
    fn duplicate(&mut self, part: &Part) {
        let (Some(document), Some(from)) = (self.document(), part.name()) else {
            return;
        };
        let Some(value) = part.of(document, from).cloned() else {
            return;
        };
        let new = match part {
            Part::Template(_) => Part::Template(None),
            _ => Part::Profile(None),
        };
        // A template's name has 32 characters at most.
        let from: String = from.chars().take(24).collect();
        let names = (2..).map(|count| format!("{from}-copy-{count}"));
        let mut names = std::iter::once(format!("{from}-copy")).chain(names);
        let free = names.find(|name| new.of(document, name).is_none());
        self.drafts.retain(|draft| draft.part != new);
        let draft = Draft::new(new, free.unwrap_or_default(), None, value);
        self.drafts.push(draft);
    }

    fn save(&mut self, part: &Part, out: &mut Out) {
        let document = self.saved.value().and_then(|saved| saved.document.as_ref());
        let draft = self.drafts.iter_mut().find(|draft| draft.part == *part);
        let (Some(document), Some(draft)) = (document, draft) else {
            return;
        };
        draft.failed = None;
        let next = draft.applied(document);
        draft.problems = draft.check(document, &next);
        if draft.problems.is_empty() && self.send(next, Some(part.clone()), out) {
            self.draft_mut(part).into_iter().for_each(|draft| {
                draft.sent.push((draft.name.clone(), draft.value.clone()));
            });
        }
    }

    /// Saves `next`, unless another save runs, and tells whether it does.
    fn send(&mut self, next: Value, part: Option<Part>, out: &mut Out) -> bool {
        let Some(saved) = self.saved.value().filter(|_| self.saving.is_none()) else {
            return false;
        };
        self.failed = None;
        let call = Call::put(ROUTE, saved.revision.clone(), next);
        self.saving = Some((out.call(call), part));
        // A read that still runs can tell what was before the save.
        self.late = self.saved.loading();
        self.saved.forget();
        true
    }

    /// Takes the answer when `ticket` is for the settings, and tells whether
    /// it was.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        out: &mut Out,
    ) -> bool {
        if self.saved.answered(ticket, answer, parse) {
            if self.saved.error().is_none() {
                self.received();
            }
            return true;
        }
        let Some((_, part)) = self.saving.take_if(|(asked, _)| *asked == ticket) else {
            return false;
        };
        let late = std::mem::take(&mut self.late);
        let failed = match answer {
            Ok(body) => match parse(body) {
                Some(saved) => {
                    self.saved.set(saved);
                    if let Some(part) = part {
                        self.finish(&part);
                    }
                    self.received();
                    if late {
                        self.saved.read(Call::get(ROUTE), out);
                    }
                    return true;
                }
                None => NotSaved::Unsure(UNREADABLE.into()),
            },
            Err(NoAnswer::Refused(said) | NoAnswer::Missing(said) | NoAnswer::Known(said)) => {
                NotSaved::Refused(reason(said, ROUTE).into())
            }
            Err(NoAnswer::Outdated(_)) => NotSaved::Outdated,
            Err(unsure) => NotSaved::Unsure(unsure.to_string()),
        };
        if !matches!(failed, NotSaved::Unsure(_)) {
            self.deleted = None;
        }
        self.saved.read(Call::get(ROUTE), out);
        match part.and_then(|part| self.draft_mut(&part)) {
            Some(draft) => {
                if !matches!(failed, NotSaved::Unsure(_)) {
                    draft.sent.pop();
                }
                if let NotSaved::Refused(reason) = &failed
                    && let Some(path) = refused_field(draft, reason)
                {
                    draft.problems.push((path, reason.clone()));
                } else {
                    draft.failed = Some(failed);
                }
            }
            None => self.failed = Some(failed),
        }
        true
    }

    /// Ends the edit that was saved, unless it went on meanwhile.
    fn finish(&mut self, part: &Part) {
        let Some(draft) = self.draft_mut(part) else {
            return;
        };
        let Some((name, value)) = draft.sent.pop() else {
            return;
        };
        if let Part::Profile(own) | Part::Template(own) = &mut draft.part {
            *own = Some(name);
        }
        draft.base = Some(value);
        draft.sent.clear();
        draft.both.clear();
        let saved = draft.part.clone();
        (self.drafts).retain(|draft| draft.part != saved || draft.changed());
    }

    /// Moves the edits onto the settings that were just read or saved.
    fn received(&mut self) {
        let saved = self.saved.value();
        let Some(document) = saved.and_then(|saved| saved.document.as_ref()) else {
            return;
        };
        if let Some(part) = self.deleted.take()
            && (part.name()).is_some_and(|name| part.of(document, name).is_none())
        {
            self.drafts.retain(|draft| draft.part != part);
        }
        self.drafts.retain_mut(|draft| {
            let sent = !draft.sent.is_empty();
            draft.rebase(document);
            !sent || draft.changed()
        });
        // What the host has now tells how those went.
        self.failed
            .take_if(|failed| matches!(failed, NotSaved::Unsure(_)));
    }
}

/// The field of `draft` that the host names in its reason.
fn refused_field(draft: &Draft, reason: &str) -> Option<&'static str> {
    let own = format!("template `{}`", draft.name);
    if reason.starts_with("line_tools")
        || (reason.starts_with("template `") && !reason.starts_with(&own))
    {
        return None;
    }
    let after = reason.strip_prefix(&own).unwrap_or(reason);
    // The host writes `web_search max_uses` for `web_search_max_uses`.
    let plain = |letter: char| {
        if letter.is_ascii_alphanumeric() {
            letter
        } else {
            '_'
        }
    };
    let said: String = after.chars().map(plain).collect();
    let named = draft.part.fields().iter().filter_map(|field| {
        let key = field.path.rsplit('/').next()?;
        Some((said.find(key)?, field.path))
    });
    let first = named.min_by_key(|(at, _)| *at).map(|(_, path)| path);
    first.or_else(|| {
        let compat = draft.part == Part::Host && reason.starts_with("openai_compat");
        compat.then_some("/openai_compat/base_url")
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod tests;
