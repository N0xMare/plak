//! The skill listing: each skill's name, description and `SKILL.md` path,
//! and one line naming the compiled reader that loads it.

use std::fmt::Write as _;

use super::{MAX_SKILL_LISTING_BYTES, Skill};

const PREAMBLE: &str = "The following skills provide specialized instructions for specific tasks.";
const RELATIVE: &str =
    "When a skill file references a relative path, resolve it against the skill's directory.";

/// How the node calls `read`: the reader the listing names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkillsPresentation {
    /// `read` is a direct tool.
    Direct,
    /// `read` is `tools.read` inside a JavaScript `exec` cell.
    CodeModeJs,
    /// `read` is an async function inside a Python `exec` cell.
    CodeModePy,
}

impl SkillsPresentation {
    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::CodeModeJs => "code-mode-js",
            Self::CodeModePy => "code-mode-py",
        }
    }

    /// The line naming the reader.
    pub(super) const fn read_line(self) -> &'static str {
        match self {
            Self::Direct => {
                "Before following a skill, load its SKILL.md with read at the listed location."
            }
            Self::CodeModeJs => {
                "Before following a skill, load its SKILL.md with await tools.read({path}) at the listed location."
            }
            Self::CodeModePy => {
                "Before following a skill, load its SKILL.md with await read(path=...) at the listed location."
            }
        }
    }
}

/// Renders the listing for `skills`, or `None` when there are none. Entries
/// keep discovery order; once their bytes would pass
/// [`MAX_SKILL_LISTING_BYTES`], the rest are counted in one closing line.
#[must_use]
pub(super) fn render_skills_listing(
    presentation: SkillsPresentation,
    skills: &[Skill],
) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let entries = fitting_entries(skills);
    let omitted = skills.len() - entries.len();
    let mut text = format!(
        "<skills>\n{PREAMBLE}\n{}\n{RELATIVE}\n\n<available_skills>\n",
        presentation.read_line()
    );
    for entry in &entries {
        text.push_str(entry);
    }
    text.push_str("</available_skills>\n");
    if omitted > 0 {
        let noun = if omitted == 1 { "skill" } else { "skills" };
        let _ = writeln!(
            text,
            "{omitted} additional {noun} omitted from this bounded skills list."
        );
    }
    text.push_str("</skills>");
    Some(text)
}

/// How many of `skills`, from the first, the listing names within its bound.
pub(super) fn listed_count(skills: &[Skill]) -> usize {
    fitting_entries(skills).len()
}

/// The rendered entries that fit in [`MAX_SKILL_LISTING_BYTES`], in order.
fn fitting_entries(skills: &[Skill]) -> Vec<String> {
    let mut entries = Vec::new();
    let mut used = 0_usize;
    for skill in skills {
        let entry = entry(skill);
        if used + entry.len() > MAX_SKILL_LISTING_BYTES {
            break;
        }
        used += entry.len();
        entries.push(entry);
    }
    entries
}

/// One listing entry, with its terminator.
pub(super) fn entry(skill: &Skill) -> String {
    format!(
        "  <skill>\n    <name>{}</name>\n    <description>{}</description>\n    <location>{}</location>\n  </skill>\n",
        escape_xml(skill.name()),
        escape_xml(skill.description()),
        escape_xml(&skill.file().display().to_string())
    )
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
