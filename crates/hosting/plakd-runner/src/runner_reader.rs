//! Instruction-source reads on the selected runner: the host's reader that
//! asks the runner, and the runner extension that answers from its own
//! filesystem (spec 01 §8.5). Global sources under the product home stay
//! host-side.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use plakous::prompts::instructions::{
    DirectoryAnswer, DirectoryRefusal, InstructionChainEntry, InstructionSourceReader,
    LocalInstructionSourceReader, SourceEntryKind, SourceFile, SourceResolution,
};
use plakous::tools::runner::{RunnerExtension, RunnerVerb, ServeFailure, ServeFuture};
use serde_json::{Value, json};

#[cfg(any(test, feature = "test-support"))]
#[allow(clippy::unwrap_used, reason = "workspace-only test fixture")]
pub mod test_kit;

#[cfg(test)]
mod tests;

fn bytes(path: &Path) -> String {
    hex(path.as_os_str().as_bytes())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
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

fn path_of(value: Option<&Value>) -> Option<PathBuf> {
    unhex(value).map(|bytes| PathBuf::from(OsString::from_vec(bytes)))
}

fn encode_refusal(refusal: &DirectoryRefusal) -> Value {
    match refusal {
        DirectoryRefusal::Unsafe { path } => json!({ "answer": "unsafe", "path": bytes(path) }),
        DirectoryRefusal::Unreadable => json!({ "answer": "unreadable" }),
    }
}

fn encode_file(file: &SourceFile) -> Value {
    match file {
        SourceFile::Missing => json!({ "answer": "missing" }),
        SourceFile::NotRegular => json!({ "answer": "not_regular" }),
        SourceFile::Unsafe => json!({ "answer": "unsafe" }),
        SourceFile::Unreadable => json!({ "answer": "unreadable" }),
        SourceFile::TooLarge => json!({ "answer": "too_large" }),
        SourceFile::Bytes(content) => json!({ "answer": "bytes", "bytes": hex(content) }),
    }
}

const fn encode_kind(kind: SourceEntryKind) -> &'static str {
    match kind {
        SourceEntryKind::Link => "link",
        SourceEntryKind::Directory => "directory",
        SourceEntryKind::Other => "other",
    }
}

/// Combines runner-owned instruction reads with the admitted VCS extension.
/// Workspace consent and the runner's own read-only user skill root protect
/// instruction reads before filesystem I/O.
#[doc(hidden)]
#[must_use]
pub fn runner_extension(
    vcs: Arc<dyn RunnerExtension>,
    admits: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    login_home: Option<PathBuf>,
) -> Arc<dyn RunnerExtension> {
    Arc::new(NodeRunnerExtension {
        vcs,
        admits,
        login_home,
    })
}

struct NodeRunnerExtension {
    vcs: Arc<dyn RunnerExtension>,
    admits: Arc<dyn Fn(&Path) -> bool + Send + Sync>,
    login_home: Option<PathBuf>,
}

impl RunnerExtension for NodeRunnerExtension {
    fn reclamation_path(&self, verb: RunnerVerb, payload: &Value) -> Option<PathBuf> {
        self.vcs.reclamation_path(verb, payload)
    }
    fn quiet_workspace(&self, verb: RunnerVerb, payload: &Value) -> Option<(PathBuf, Value)> {
        self.vcs.quiet_workspace(verb, payload)
    }
    fn serve(&self, verb: RunnerVerb, payload: Value) -> ServeFuture {
        if verb == RunnerVerb::ReadInstructions {
            let home = self.login_home.clone();
            let admits = self.admits.clone();
            return Box::pin(async move {
                tokio::task::spawn_blocking(move || {
                    answer_node(&payload, home.as_deref(), admits.as_ref())
                })
                .await
                .map_err(|_| ServeFailure::Unsupported)?
            });
        }
        match verb {
            RunnerVerb::VcsRead | RunnerVerb::VcsEffect => self.vcs.serve(verb, payload),
            _ => Box::pin(std::future::ready(Err(
                plakous::tools::runner::environment_failure(
                    &plakous::tools::runner::workspace_refusal(),
                ),
            ))),
        }
    }
}

fn refused_skill(message: &str) -> ServeFailure {
    ServeFailure::Backend {
        error: json!({"message": message}),
        proven_no_effect: true,
    }
}

fn answer_node(
    question: &Value,
    home: Option<&Path>,
    admits: &dyn Fn(&Path) -> bool,
) -> Result<Value, ServeFailure> {
    let op = question
        .get("op")
        .and_then(Value::as_str)
        .ok_or(ServeFailure::Unsupported)?;
    if op == "user_skill_home" {
        return Ok(json!({"home": home.map(bytes)}));
    }
    let user_root = home.map(|home| home.join(".agents/skills"));
    if op == "read_skill_slice" {
        let path = path_of(question.get("path")).ok_or(ServeFailure::Unsupported)?;
        let supplied = path_of(question.get("root")).ok_or(ServeFailure::Unsupported)?;
        let root = user_root
            .as_ref()
            .and_then(|root| std::fs::canonicalize(root).ok())
            .filter(|root| root == &supplied)
            .ok_or_else(|| refused_skill("the runner does not serve this user skill root"))?;
        let offset = question
            .get("offset")
            .and_then(Value::as_u64)
            .ok_or(ServeFailure::Unsupported)?;
        let (slice, complete, identity) =
            plakous::tools::FilesToolPack::read_skill_slice(&root, &path, offset)
                .map_err(|error| refused_skill(error.message().as_str()))?;
        return Ok(json!({"bytes": hex(&slice), "complete": complete, "identity": identity}));
    }
    let path = path_of(question.get("path")).ok_or(ServeFailure::Unsupported)?;
    if admits(&path) {
        return answer(question).ok_or(ServeFailure::Unsupported);
    }
    let root = user_root.ok_or_else(|| refused_skill("the runner has no user skills home"))?;
    let canonical_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    if !path.is_absolute()
        || path.components().any(|part| {
            matches!(
                part,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
        || (!path.starts_with(&root) && !path.starts_with(&canonical_root))
    {
        return Err(plakous::tools::runner::environment_failure(
            &plakous::tools::runner::workspace_refusal(),
        ));
    }
    // Canonicalization may report an escaping target so discovery can give
    // the same diagnostic as local discovery, but it never reads that target.
    if op == "canonicalize" || op == "entry_kind" {
        return answer(question).ok_or(ServeFailure::Unsupported);
    }
    if std::fs::canonicalize(&path).is_ok_and(|path| !path.starts_with(&canonical_root)) {
        return Err(refused_skill(
            "path resolves outside the skills directory on the runner",
        ));
    }
    if op == "read_instruction_chain" {
        return Err(ServeFailure::Unsupported);
    }
    answer(question).ok_or(ServeFailure::Unsupported)
}

/// One read's answer from this process's filesystem; `None` for a request
/// that is not one.
fn answer(question: &Value) -> Option<Value> {
    let reader = LocalInstructionSourceReader;
    let path = path_of(question.get("path"))?;
    Some(match question.get("op")?.as_str()? {
        "canonicalize" => match reader.canonicalize(&path).ok()? {
            SourceResolution::Resolved(resolved) => {
                json!({ "answer": "resolved", "path": bytes(&resolved) })
            }
            SourceResolution::NotFound => json!({ "answer": "not_found" }),
            SourceResolution::Unresolvable => json!({ "answer": "unresolvable" }),
        },
        "anchored_directory" => match reader.anchored_directory(&path).ok()? {
            DirectoryAnswer::Directory => json!({ "answer": "directory" }),
            DirectoryAnswer::NotDirectory => json!({ "answer": "not_directory" }),
            DirectoryAnswer::Refused(refusal) => {
                json!({ "answer": "refused", "refusal": encode_refusal(&refusal) })
            }
        },
        "read_instruction_chain" => {
            let components = question
                .get("components")?
                .as_array()?
                .iter()
                .map(|component| unhex(Some(component)).map(OsString::from_vec))
                .collect::<Option<Vec<_>>>()?;
            let limit = usize::try_from(question.get("limit")?.as_u64()?).ok()?;
            let entries = reader
                .read_instruction_chain(&path, &components, limit)
                .ok()?
                .iter()
                .map(|entry| match entry {
                    InstructionChainEntry::File(file) => {
                        json!({ "answer": "file", "file": encode_file(file) })
                    }
                    InstructionChainEntry::Unopened(refusal) => {
                        json!({ "answer": "unopened", "refusal": encode_refusal(refusal) })
                    }
                })
                .collect::<Vec<_>>();
            json!({ "entries": entries })
        }
        "is_directory" => json!({ "directory": reader.is_directory(&path).ok()? }),
        "entry_kind" => {
            json!({ "kind": reader.entry_kind(&path).ok()?.map(encode_kind) })
        }
        "directory_entries" => json!({
            "entries": reader.directory_entries(&path).ok()?.map(|entries| {
                entries
                    .iter()
                    .map(|entry| hex(entry.as_bytes()))
                    .collect::<Vec<_>>()
            })
        }),
        "read_file" => {
            let max_len = question.get("max_len")?.as_u64()?;
            let limit = usize::try_from(question.get("limit")?.as_u64()?).ok()?;
            encode_file(&reader.read_file(&path, max_len, limit).ok()?)
        }
        _ => return None,
    })
}
