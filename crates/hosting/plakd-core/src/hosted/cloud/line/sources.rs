//! The line's prompt sources: the workspace's `AGENTS.md` files and its
//! Agent Skills listing, read on the line's runner when the line is first
//! configured and frozen with it, so every later configure compiles the
//! same instructions (spec 02 §6.1).

use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use plakous::agent::RegisteredContextSource;
use plakous::prompts::instructions::{
    AsyncInstructionSourceReader, DirectoryAnswer, DirectoryRefusal, InstructionChainEntry,
    SourceAnswer, SourceAnswerFuture, SourceEntryKind, SourceFile, SourceQuestion, SourceReadError,
    SourceResolution, discover_instruction_sources, discover_through,
};
use plakous::prompts::skills::{SkillRoot, SkillsPresentation, discover_skills};
use plakous::tools::runner::{RunnerCall, RunnerFailure, RunnerLink, RunnerVerb, hex, unhex};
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

/// Discovers the workspace's instructions and project skills on the runner,
/// with why each skill the listing leaves out was left out.
///
/// # Errors
/// Fails when the runner cannot answer, so an unreachable workspace is never
/// frozen as one without instructions.
pub async fn discover(
    link: Arc<LineRunnerLink>,
    root: &Path,
    cwd: &Path,
) -> Result<(PromptSources, Vec<String>), String> {
    let instructions = discover_through(link.as_ref(), |reader| {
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
    let skills = discover_through(link.as_ref(), |reader| {
        discover_skills(reader, root, &roots)
    })
    .await
    .map_err(|error| format!("skills could not be discovered: {error}"))?;
    if let Some(listing) = skills
        .registered_source(SkillsPresentation::Direct)
        .map_err(|error| format!("skills listing is invalid: {error}"))?
    {
        found.push(&listing);
    }
    let unlisted = skills
        .diagnostics()
        .iter()
        .map(|diagnostic| format!("skill not listed: {diagnostic}"))
        .collect();
    Ok((found, unlisted))
}

/// Answers each discovery read with one unkeyed `instructions.read` on the
/// line's runner. Any link failure is unavailable, never an absent answer.
impl AsyncInstructionSourceReader for LineRunnerLink {
    fn answer(&self, question: SourceQuestion) -> SourceAnswerFuture<'_> {
        Box::pin(async move {
            let payload = encode_question(&question).ok_or(SourceReadError::Unavailable)?;
            let answer = self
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

/// A host path, including each directory component, must be UTF-8.
fn path_hex(path: &impl AsRef<Path>) -> Option<String> {
    path.as_ref().to_str().map(|text| hex(text.as_bytes()))
}

fn name_of(value: &Value) -> Option<OsString> {
    String::from_utf8(unhex(value.as_str()?).ok()?)
        .ok()
        .map(OsString::from)
}

fn encode_question(question: &SourceQuestion) -> Option<Value> {
    let (op, path) = match question {
        SourceQuestion::Canonicalize { path } => ("canonicalize", path),
        SourceQuestion::AnchoredDirectory { directory } => ("anchored_directory", directory),
        SourceQuestion::IsDirectory { path } => ("is_directory", path),
        SourceQuestion::EntryKind { path } => ("entry_kind", path),
        SourceQuestion::DirectoryEntries { directory } => ("directory_entries", directory),
        SourceQuestion::InstructionChain {
            directory,
            components,
            limit,
        } => {
            return Some(json!({
                "op": "read_instruction_chain",
                "path": path_hex(directory)?,
                "components": components.iter().map(path_hex).collect::<Option<Vec<_>>>()?,
                "limit": limit,
            }));
        }
        SourceQuestion::ReadFile {
            path,
            max_len,
            limit,
        } => {
            return Some(json!({
                "op": "read_file",
                "path": path_hex(path)?,
                "max_len": max_len,
                "limit": limit,
            }));
        }
    };
    Some(json!({ "op": op, "path": path_hex(path)? }))
}

fn tag(value: &Value) -> Option<&str> {
    value.get("answer").and_then(Value::as_str)
}

fn decode_refusal(value: &Value) -> Option<DirectoryRefusal> {
    Some(match tag(value)? {
        "unsafe" => DirectoryRefusal::Unsafe {
            path: name_of(value.get("path")?)?.into(),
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
        "bytes" => SourceFile::Bytes(unhex(value.get("bytes")?.as_str()?).ok()?),
        _ => return None,
    })
}

fn decode_answer(question: &SourceQuestion, answer: &Value) -> Option<SourceAnswer> {
    Some(match question {
        SourceQuestion::Canonicalize { .. } => SourceAnswer::Resolution(match tag(answer)? {
            "resolved" => SourceResolution::Resolved(name_of(answer.get("path")?)?.into()),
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
