//! The line's prompt sources: the workspace's `AGENTS.md` files and its
//! Agent Skills listing, read on the line's runner when the line is first
//! configured and frozen with it, so every later configure compiles the
//! same instructions (spec 02 §6.1).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use plakous::agent::RegisteredContextSource;
use plakous::prompts::instructions::{
    AsyncInstructionSourceReader, DirectoryAnswer, DirectoryRefusal, InstructionChainEntry,
    SourceAnswer, SourceAnswerFuture, SourceEntryKind, SourceFile, SourceQuestion, SourceReadError,
    SourceResolution, discover_instruction_sources, discover_through,
};
use plakous::prompts::skills::{SkillRoot, SkillsPresentation, discover_skills};
use plakous::tools::CodingPresentation;
use plakous::tools::runner::{RunnerCall, RunnerFailure, RunnerLink, RunnerVerb};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::link::LineRunnerLink;

/// One frozen source, as the profile enrolls it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct FrozenSource {
    id: String,
    content: String,
    version: String,
    provenance: String,
}

/// The discovered `AGENTS.md` files, root to cwd, then the skills listing.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PromptSources {
    sources: Vec<FrozenSource>,
}

impl PromptSources {
    /// The sources, as the profile enrolls them.
    ///
    /// # Errors
    /// Refuses a frozen source the profile cannot register.
    pub fn registered(&self) -> Result<Vec<RegisteredContextSource>, plakous::agent::ProfileError> {
        self.sources
            .iter()
            .map(|source| {
                RegisteredContextSource::new(
                    source.id.clone(),
                    source.content.clone(),
                    source.version.clone(),
                    source.provenance.clone(),
                )
            })
            .collect()
    }

    /// Whether nothing was discovered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    fn push(&mut self, source: &RegisteredContextSource) {
        self.sources.push(FrozenSource {
            id: source.source_id().to_owned(),
            content: source.content().to_owned(),
            version: source.version().to_owned(),
            provenance: source.provenance().to_owned(),
        });
    }
}

/// The skills listing a coding vocabulary presents. Claude Code's listing
/// names a `Skill` tool a hosted line does not register, so a Claude line
/// lists its skills as pi does, by the files the read tool opens.
#[must_use]
pub const fn skills_presentation(presentation: CodingPresentation) -> SkillsPresentation {
    match presentation {
        CodingPresentation::Codex => SkillsPresentation::Codex,
        CodingPresentation::Grok => SkillsPresentation::Grok,
        CodingPresentation::Claude | CodingPresentation::Pi => SkillsPresentation::Pi,
    }
}

/// Discovers the workspace's instructions and project skills on the runner.
///
/// # Errors
/// Fails when the runner cannot answer, so an unreachable workspace is never
/// frozen as one without instructions.
pub async fn discover(
    link: Arc<LineRunnerLink>,
    root: &Path,
    cwd: &Path,
    presentation: SkillsPresentation,
) -> Result<PromptSources, String> {
    let reader = RunnerSourceReader { link };
    let instructions = discover_through(&reader, |reader| {
        discover_instruction_sources(reader, None, root, cwd)
    })
    .await
    .map_err(|error| format!("workspace instructions could not be discovered: {error}"))?;
    let mut found = PromptSources::default();
    for source in instructions.sources() {
        found.push(
            &source
                .registered_source()
                .map_err(|error| format!("instruction source is invalid: {error}"))?,
        );
    }
    let roots = [SkillRoot::project(root)];
    let skills = discover_through(&reader, |reader| discover_skills(reader, root, &roots))
        .await
        .map_err(|error| format!("skills could not be discovered: {error}"))?;
    if let Some(listing) = skills
        .registered_source(presentation)
        .map_err(|error| format!("skills listing is invalid: {error}"))?
    {
        found.push(&listing);
    }
    Ok(found)
}

/// Answers each discovery read with one unkeyed `instructions.read` on the
/// line's runner. Any link failure is unavailable, never an absent answer.
struct RunnerSourceReader {
    link: Arc<LineRunnerLink>,
}

impl AsyncInstructionSourceReader for RunnerSourceReader {
    fn answer(&self, question: SourceQuestion) -> SourceAnswerFuture<'_> {
        let payload = encode_question(&question);
        Box::pin(async move {
            let payload = payload.ok_or(SourceReadError::Unavailable)?;
            let answer = self
                .link
                .call(RunnerCall::unkeyed(RunnerVerb::ReadInstructions, payload))
                .await
                .map_err(|failure| SourceReadError::UnavailableBecause(reason(&failure)))?;
            decode_answer(&question, &answer).ok_or(SourceReadError::InvalidAnswer)
        })
    }
}

fn reason(failure: &RunnerFailure) -> String {
    match failure {
        RunnerFailure::Backend(error) => error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the runner refused the read")
            .to_owned(),
        RunnerFailure::Unsupported => "the runner does not serve instruction reads".to_owned(),
        other => format!("the runner link failed: {other:?}"),
    }
}

fn hex(bytes: &[u8]) -> String {
    super::super::runner::hex(bytes)
}

fn unhex(value: Option<&Value>) -> Option<Vec<u8>> {
    let text = value?.as_str()?;
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

/// A path's bytes; a host path is UTF-8 here.
fn path_hex(path: &Path) -> Option<String> {
    path.to_str().map(|text| hex(text.as_bytes()))
}

fn path_of(value: Option<&Value>) -> Option<PathBuf> {
    String::from_utf8(unhex(value)?).ok().map(PathBuf::from)
}

fn name_of(value: &Value) -> Option<OsString> {
    String::from_utf8(unhex(Some(value))?)
        .ok()
        .map(OsString::from)
}

fn encode_question(question: &SourceQuestion) -> Option<Value> {
    Some(match question {
        SourceQuestion::Canonicalize { path } => {
            json!({ "op": "canonicalize", "path": path_hex(path)? })
        }
        SourceQuestion::AnchoredDirectory { directory } => {
            json!({ "op": "anchored_directory", "path": path_hex(directory)? })
        }
        SourceQuestion::InstructionChain {
            directory,
            components,
            limit,
        } => json!({
            "op": "read_instruction_chain",
            "path": path_hex(directory)?,
            "components": components
                .iter()
                .map(|component| component.to_str().map(|text| hex(text.as_bytes())))
                .collect::<Option<Vec<_>>>()?,
            "limit": limit,
        }),
        SourceQuestion::IsDirectory { path } => {
            json!({ "op": "is_directory", "path": path_hex(path)? })
        }
        SourceQuestion::EntryKind { path } => {
            json!({ "op": "entry_kind", "path": path_hex(path)? })
        }
        SourceQuestion::DirectoryEntries { directory } => {
            json!({ "op": "directory_entries", "path": path_hex(directory)? })
        }
        SourceQuestion::ReadFile {
            path,
            max_len,
            limit,
        } => json!({
            "op": "read_file",
            "path": path_hex(path)?,
            "max_len": max_len,
            "limit": limit,
        }),
    })
}

fn tag(value: &Value) -> Option<&str> {
    value.get("answer").and_then(Value::as_str)
}

fn decode_refusal(value: &Value) -> Option<DirectoryRefusal> {
    Some(match tag(value)? {
        "unsafe" => DirectoryRefusal::Unsafe {
            path: path_of(value.get("path"))?,
        },
        "unreadable" => DirectoryRefusal::Unreadable,
        _ => return None,
    })
}

fn decode_file(value: &Value) -> Option<SourceFile> {
    Some(match tag(value)? {
        "missing" => SourceFile::Missing,
        "not_regular" => SourceFile::NotRegular,
        "unsafe" => SourceFile::Unsafe,
        "unreadable" => SourceFile::Unreadable,
        "too_large" => SourceFile::TooLarge,
        "bytes" => SourceFile::Bytes(unhex(value.get("bytes"))?),
        _ => return None,
    })
}

fn decode_answer(question: &SourceQuestion, answer: &Value) -> Option<SourceAnswer> {
    Some(match question {
        SourceQuestion::Canonicalize { .. } => SourceAnswer::Resolution(match tag(answer)? {
            "resolved" => SourceResolution::Resolved(path_of(answer.get("path"))?),
            "not_found" => SourceResolution::NotFound,
            "unresolvable" => SourceResolution::Unresolvable,
            _ => return None,
        }),
        SourceQuestion::AnchoredDirectory { .. } => SourceAnswer::Directory(match tag(answer)? {
            "directory" => DirectoryAnswer::Directory,
            "not_directory" => DirectoryAnswer::NotDirectory,
            "refused" => DirectoryAnswer::Refused(decode_refusal(answer.get("refusal")?)?),
            _ => return None,
        }),
        SourceQuestion::InstructionChain { .. } => SourceAnswer::InstructionChain(
            answer
                .get("entries")?
                .as_array()?
                .iter()
                .map(|entry| match tag(entry)? {
                    "file" => decode_file(entry.get("file")?).map(InstructionChainEntry::File),
                    "unopened" => {
                        decode_refusal(entry.get("refusal")?).map(InstructionChainEntry::Unopened)
                    }
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?,
        ),
        SourceQuestion::IsDirectory { .. } => {
            SourceAnswer::IsDirectory(answer.get("directory")?.as_bool()?)
        }
        SourceQuestion::EntryKind { .. } => SourceAnswer::EntryKind(match answer.get("kind")? {
            Value::Null => None,
            Value::String(kind) => Some(match kind.as_str() {
                "link" => SourceEntryKind::Link,
                "directory" => SourceEntryKind::Directory,
                "other" => SourceEntryKind::Other,
                _ => return None,
            }),
            _ => return None,
        }),
        SourceQuestion::DirectoryEntries { .. } => {
            SourceAnswer::DirectoryEntries(match answer.get("entries")? {
                Value::Null => None,
                Value::Array(entries) => {
                    Some(entries.iter().map(name_of).collect::<Option<Vec<_>>>()?)
                }
                _ => return None,
            })
        }
        SourceQuestion::ReadFile { .. } => SourceAnswer::File(decode_file(answer)?),
    })
}
