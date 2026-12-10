//! Where instruction and skill discovery reads files.
//!
//! A reader answers raw, bounded questions about single paths and nothing
//! else; discovery keeps every bound, budget, scope, label and validation and
//! checks each answer against the request it made, so a reader that answers
//! outside its contract is refused rather than trusted.
//!
//! The port is synchronous; a caller must not hold a lock across a call.
//! Where only an asynchronous link reaches the files, [`discover_through`]
//! answers it from an [`AsyncInstructionSourceReader`], one question at a
//! time.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};

#[cfg(not(target_arch = "wasm32"))]
mod local;
#[cfg(not(target_arch = "wasm32"))]
pub use local::LocalInstructionSourceReader;

/// Why a reader produced no answer at all.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum SourceReadError {
    /// The reader could not answer: the host the files live on is
    /// unreachable. Distinct from every "absent" answer, so discovery fails
    /// closed instead of freezing an empty result.
    Unavailable,
    /// As [`Self::Unavailable`], with the reason the files' host gave: a
    /// runner that refused the read or a link that lost it. The reason is
    /// display text, never an answer.
    UnavailableBecause(String),
    /// The reader answered outside its contract: more bytes than the read
    /// admits, a chain of the wrong length, an entry that is not one name.
    /// Discovery raises this; a reader never needs to.
    InvalidAnswer,
}

impl fmt::Display for SourceReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => {
                formatter.write_str("the instruction source reader is unavailable")
            }
            Self::UnavailableBecause(reason) => {
                write!(
                    formatter,
                    "the instruction source reader is unavailable: {reason}"
                )
            }
            Self::InvalidAnswer => {
                formatter.write_str("the instruction source reader answered outside its contract")
            }
        }
    }
}

impl std::error::Error for SourceReadError {}

/// How one path resolved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SourceResolution {
    /// The physical absolute path.
    Resolved(PathBuf),
    /// Nothing exists at the path.
    NotFound,
    /// The path exists but could not be resolved.
    Unresolvable,
}

/// What one path names, without following a final link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceEntryKind {
    /// A symbolic link.
    Link,
    /// A directory.
    Directory,
    /// A regular file, socket, device or FIFO.
    Other,
}

/// One file read: the raw answer for a single path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SourceFile {
    /// Nothing exists at the path.
    Missing,
    /// The path names a directory, device, socket or FIFO.
    NotRegular,
    /// The path is a link, or its open was refused.
    Unsafe,
    /// The file opened but could not be inspected or read.
    Unreadable,
    /// The file is longer than the read admits.
    TooLarge,
    /// At most `limit + 1` bytes of the file, so the caller can tell a file
    /// longer than `limit`.
    Bytes(Vec<u8>),
}

/// Why a directory could not be opened from `/` without following a link.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirectoryRefusal {
    /// A component is a link, or its open was refused; `path` names it.
    Unsafe {
        /// The component that could not be opened.
        path: PathBuf,
    },
    /// The walk could not start, or the opened directory could not be
    /// inspected.
    Unreadable,
}

/// What a physical absolute path names when opened from `/` without
/// following any link.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirectoryAnswer {
    /// A directory.
    Directory,
    /// Something that is not a directory.
    NotDirectory,
    /// The open was refused.
    Refused(DirectoryRefusal),
}

/// One directory of an instruction chain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstructionChainEntry {
    /// The directory opened; the answer for its instruction file.
    File(SourceFile),
    /// The directory could not be opened; the walk stopped here, so this is
    /// the chain's last entry.
    Unopened(DirectoryRefusal),
}

/// Reads instruction and skill files where they live.
///
/// [`discover_instruction_sources`](super::discover_instruction_sources) and
/// the Agent Skills discovery and load in [`crate::prompt_impl::skills`] reach files only
/// through this port. Every answer is fallible with
/// [`SourceReadError::Unavailable`], which is never an "absent" answer.
/// On native targets `LocalInstructionSourceReader` reads this process's
/// filesystem.
pub trait InstructionSourceReader: Send + Sync {
    /// How `path` resolves, as [`std::fs::canonicalize`] would.
    ///
    /// # Errors
    /// Returns [`SourceReadError::Unavailable`] when the reader cannot answer.
    fn canonicalize(&self, path: &Path) -> Result<SourceResolution, SourceReadError>;

    /// What the physical absolute `directory` names, opened from `/` without
    /// following any link.
    ///
    /// # Errors
    /// Returns [`SourceReadError::Unavailable`] when the reader cannot answer.
    fn anchored_directory(&self, directory: &Path) -> Result<DirectoryAnswer, SourceReadError>;

    /// One entry per directory, starting at `directory` and descending along
    /// `components`: the answer for
    /// [`INSTRUCTION_FILE_NAME`](super::INSTRUCTION_FILE_NAME) in each, read
    /// without following a link or blocking, at most `limit + 1` bytes each.
    /// Every directory is opened from `/` without following a link; a
    /// directory that cannot be opened ends the chain with
    /// [`InstructionChainEntry::Unopened`]. A complete chain has
    /// `components.len() + 1` entries.
    ///
    /// # Errors
    /// Returns [`SourceReadError::Unavailable`] when the reader cannot answer.
    fn read_instruction_chain(
        &self,
        directory: &Path,
        components: &[OsString],
        limit: usize,
    ) -> Result<Vec<InstructionChainEntry>, SourceReadError>;

    /// Whether `path` names a directory, following links.
    ///
    /// # Errors
    /// Returns [`SourceReadError::Unavailable`] when the reader cannot answer.
    fn is_directory(&self, path: &Path) -> Result<bool, SourceReadError>;

    /// What `path` names, without following a final link; `None` when it
    /// cannot be inspected.
    ///
    /// # Errors
    /// Returns [`SourceReadError::Unavailable`] when the reader cannot answer.
    fn entry_kind(&self, path: &Path) -> Result<Option<SourceEntryKind>, SourceReadError>;

    /// The names of every entry of `directory`; `None` when it cannot be
    /// listed.
    ///
    /// # Errors
    /// Returns [`SourceReadError::Unavailable`] when the reader cannot answer.
    fn directory_entries(&self, directory: &Path)
    -> Result<Option<Vec<OsString>>, SourceReadError>;

    /// The regular file `path`, opened without following a link or blocking:
    /// [`SourceFile::TooLarge`] when it is longer than `max_len` bytes,
    /// otherwise at most `limit + 1` of its bytes.
    ///
    /// # Errors
    /// Returns [`SourceReadError::Unavailable`] when the reader cannot answer.
    fn read_file(
        &self,
        path: &Path,
        max_len: u64,
        limit: usize,
    ) -> Result<SourceFile, SourceReadError>;
}

/// One question an [`InstructionSourceReader`] answers: the arguments of
/// one of its methods.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum SourceQuestion {
    /// [`InstructionSourceReader::canonicalize`].
    Canonicalize {
        /// The path to resolve.
        path: PathBuf,
    },
    /// [`InstructionSourceReader::anchored_directory`].
    AnchoredDirectory {
        /// The physical absolute directory.
        directory: PathBuf,
    },
    /// [`InstructionSourceReader::read_instruction_chain`].
    InstructionChain {
        /// The physical absolute directory the chain starts at.
        directory: PathBuf,
        /// The components the chain descends along.
        components: Vec<OsString>,
        /// Bytes each read admits.
        limit: usize,
    },
    /// [`InstructionSourceReader::is_directory`].
    IsDirectory {
        /// The path to inspect.
        path: PathBuf,
    },
    /// [`InstructionSourceReader::entry_kind`].
    EntryKind {
        /// The path to inspect.
        path: PathBuf,
    },
    /// [`InstructionSourceReader::directory_entries`].
    DirectoryEntries {
        /// The directory to list.
        directory: PathBuf,
    },
    /// [`InstructionSourceReader::read_file`].
    ReadFile {
        /// The file to read.
        path: PathBuf,
        /// The longest file the read admits.
        max_len: u64,
        /// Bytes the read returns, plus one.
        limit: usize,
    },
}

/// The answer to one [`SourceQuestion`], of the question's own kind; an
/// answer of another kind is refused as [`SourceReadError::InvalidAnswer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SourceAnswer {
    /// Answers [`SourceQuestion::Canonicalize`].
    Resolution(SourceResolution),
    /// Answers [`SourceQuestion::AnchoredDirectory`].
    Directory(DirectoryAnswer),
    /// Answers [`SourceQuestion::InstructionChain`].
    InstructionChain(Vec<InstructionChainEntry>),
    /// Answers [`SourceQuestion::IsDirectory`].
    IsDirectory(bool),
    /// Answers [`SourceQuestion::EntryKind`].
    EntryKind(Option<SourceEntryKind>),
    /// Answers [`SourceQuestion::DirectoryEntries`].
    DirectoryEntries(Option<Vec<OsString>>),
    /// Answers [`SourceQuestion::ReadFile`].
    File(SourceFile),
}

/// One pending [`AsyncInstructionSourceReader`] answer.
pub type SourceAnswerFuture<'a> =
    Pin<Box<dyn Future<Output = Result<SourceAnswer, SourceReadError>> + Send + 'a>>;

/// Answers instruction and skill reads where only an asynchronous link
/// reaches the files, such as a runner link from a `wasm32` host.
pub trait AsyncInstructionSourceReader: Send + Sync {
    /// The answer to `question`, with the same contract as the matching
    /// [`InstructionSourceReader`] method.
    fn answer(&self, question: SourceQuestion) -> SourceAnswerFuture<'_>;
}

/// Runs the synchronous `discover` with every read answered by `reader`.
///
/// `discover` runs against the answers fetched so far; the first question
/// without one reads as [`SourceReadError::Unavailable`], is fetched from
/// `reader` and `discover` runs again, until a run asks nothing new. A run
/// that finishes having asked nothing new saw the same answers a synchronous
/// reader would have given, so the result, bounds and failures are those of
/// [`discover_instruction_sources`](super::discover_instruction_sources),
/// [`discover_skills`](crate::prompt_impl::skills::discover_skills) or
/// [`Skill::load`](crate::prompt_impl::skills::Skill::load) over a
/// synchronous reader. `discover` must read deterministically from its
/// answers; each run after the first fetches one more answer.
pub async fn discover_through<T>(
    reader: &dyn AsyncInstructionSourceReader,
    mut discover: impl FnMut(&dyn InstructionSourceReader) -> T,
) -> T {
    let replay = Replay::default();
    loop {
        let found = discover(&replay);
        let Some(question) = replay.unanswered() else {
            return found;
        };
        let answer = reader.answer(question.clone()).await;
        replay.record(question, answer);
    }
}

type Answers = HashMap<SourceQuestion, Result<SourceAnswer, SourceReadError>>;

/// The answers fetched so far, and the first question one run lacked.
#[derive(Default)]
struct Replay {
    answers: Mutex<Answers>,
    unanswered: Mutex<Option<SourceQuestion>>,
}

impl Replay {
    fn unanswered(&self) -> Option<SourceQuestion> {
        self.unanswered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn record(&self, question: SourceQuestion, answer: Result<SourceAnswer, SourceReadError>) {
        self.answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(question, answer);
    }

    fn ask(&self, question: SourceQuestion) -> Result<SourceAnswer, SourceReadError> {
        if let Some(answer) = self
            .answers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&question)
        {
            return answer.clone();
        }
        self.unanswered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(question);
        Err(SourceReadError::Unavailable)
    }
}

impl InstructionSourceReader for Replay {
    fn canonicalize(&self, path: &Path) -> Result<SourceResolution, SourceReadError> {
        match self.ask(SourceQuestion::Canonicalize { path: path.into() })? {
            SourceAnswer::Resolution(resolution) => Ok(resolution),
            _ => Err(SourceReadError::InvalidAnswer),
        }
    }

    fn anchored_directory(&self, directory: &Path) -> Result<DirectoryAnswer, SourceReadError> {
        match self.ask(SourceQuestion::AnchoredDirectory {
            directory: directory.into(),
        })? {
            SourceAnswer::Directory(answer) => Ok(answer),
            _ => Err(SourceReadError::InvalidAnswer),
        }
    }

    fn read_instruction_chain(
        &self,
        directory: &Path,
        components: &[OsString],
        limit: usize,
    ) -> Result<Vec<InstructionChainEntry>, SourceReadError> {
        match self.ask(SourceQuestion::InstructionChain {
            directory: directory.into(),
            components: components.to_vec(),
            limit,
        })? {
            SourceAnswer::InstructionChain(entries) => Ok(entries),
            _ => Err(SourceReadError::InvalidAnswer),
        }
    }

    fn is_directory(&self, path: &Path) -> Result<bool, SourceReadError> {
        match self.ask(SourceQuestion::IsDirectory { path: path.into() })? {
            SourceAnswer::IsDirectory(directory) => Ok(directory),
            _ => Err(SourceReadError::InvalidAnswer),
        }
    }

    fn entry_kind(&self, path: &Path) -> Result<Option<SourceEntryKind>, SourceReadError> {
        match self.ask(SourceQuestion::EntryKind { path: path.into() })? {
            SourceAnswer::EntryKind(kind) => Ok(kind),
            _ => Err(SourceReadError::InvalidAnswer),
        }
    }

    fn directory_entries(
        &self,
        directory: &Path,
    ) -> Result<Option<Vec<OsString>>, SourceReadError> {
        match self.ask(SourceQuestion::DirectoryEntries {
            directory: directory.into(),
        })? {
            SourceAnswer::DirectoryEntries(entries) => Ok(entries),
            _ => Err(SourceReadError::InvalidAnswer),
        }
    }

    fn read_file(
        &self,
        path: &Path,
        max_len: u64,
        limit: usize,
    ) -> Result<SourceFile, SourceReadError> {
        match self.ask(SourceQuestion::ReadFile {
            path: path.into(),
            max_len,
            limit,
        })? {
            SourceAnswer::File(file) => Ok(file),
            _ => Err(SourceReadError::InvalidAnswer),
        }
    }
}
