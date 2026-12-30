//! One file, read in parts.

use std::ops::Range;
use std::sync::Arc;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use plak_client::Body;
use plakd_wire_types::workspace_view::{
    FileRevision, FilesReadRequest, FilesReadResponse, PAGE_BYTES, WorkspaceReadError,
};

use super::parse;
use crate::NoAnswer;
use crate::fetched::UNREADABLE;

/// What a file holds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Content {
    Text(Arc<Text>),
    /// A picture, in a format its first bytes tell. It is whole once
    /// [`File::whole`] says so.
    Image(Vec<u8>),
    /// Anything else, which is not read on.
    Binary,
}

/// The lines of a text.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Text {
    text: String,
    /// Where each line after the first starts.
    starts: Vec<usize>,
}

impl Text {
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// How many lines there are.
    pub fn lines(&self) -> usize {
        let last = self.starts.last().copied().unwrap_or(0);
        self.starts.len() + usize::from(last < self.text.len())
    }

    /// The line at this place, without its end.
    pub fn line(&self, at: usize) -> Option<&str> {
        Some(&self.text[self.span(at)?])
    }

    /// Where the line at this place is in the text, without its end.
    pub fn span(&self, at: usize) -> Option<Range<usize>> {
        let start = match at.checked_sub(1) {
            None => 0,
            Some(before) => *self.starts.get(before)?,
        };
        let end = self.starts.get(at).copied().unwrap_or(self.text.len());
        let line = &self.text[start..end];
        let line = line.strip_suffix('\n').unwrap_or(line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        Some(start..start + line.len())
    }

    /// The place of the line that holds the byte at `offset`.
    pub fn line_of(&self, offset: usize) -> usize {
        self.starts.partition_point(|start| *start <= offset)
    }

    fn push(&mut self, more: &str) {
        let ends = more.match_indices('\n');
        self.starts
            .extend(ends.map(|(at, _)| self.text.len() + at + 1));
        self.text.push_str(more);
    }
}

/// What was read of one revision of the file, from its start.
#[derive(Clone, Debug)]
struct Part {
    revision: FileRevision,
    content: Content,
    /// Where the next page starts, unless this is all.
    next: Option<u64>,
    /// The start of a character that the next page ends.
    rest: Vec<u8>,
}

impl Part {
    fn new(page: &FilesReadResponse, bytes: Vec<u8>) -> Self {
        let mut part = Self {
            revision: page.revision.clone(),
            content: if is_image(&bytes) {
                Content::Image(Vec::new())
            } else if bytes.contains(&0) {
                Content::Binary
            } else {
                Content::Text(Arc::default())
            },
            next: None,
            rest: Vec::new(),
        };
        part.push(page, bytes);
        part
    }

    fn push(&mut self, page: &FilesReadResponse, bytes: Vec<u8>) {
        self.next = page.next;
        match &mut self.content {
            Content::Text(text) => {
                self.rest.extend(bytes);
                let end = self.rest.len()
                    - match self.next {
                        Some(_) => unfinished(&self.rest),
                        None => 0,
                    };
                Arc::make_mut(text).push(&String::from_utf8_lossy(&self.rest[..end]));
                self.rest.drain(..end);
            }
            Content::Image(image) => image.extend(bytes),
            Content::Binary => {}
        }
    }

    /// Whether there is more to read of it to show `lines` lines.
    fn wants(&self, lines: usize) -> bool {
        self.next.is_some()
            && match &self.content {
                Content::Text(text) => text.lines() < lines,
                Content::Image(_) => true,
                Content::Binary => false,
            }
    }
}

#[derive(Clone, Debug)]
enum Stage {
    /// Reads on in what is shown, as far as it is wanted.
    On,
    /// Asks whether the file is still what is shown.
    Check,
    /// Reads the file from its start, to show in place of what is shown.
    Anew(Option<Part>),
    /// The last read failed. The next one is for the next refresh.
    Failed,
}

/// The chosen file, as far as it was read.
#[derive(Clone, Debug)]
pub struct File {
    path: String,
    shown: Option<Part>,
    error: Option<String>,
    /// The lines to read.
    wanted: usize,
    stage: Stage,
    version: usize,
}

impl File {
    pub(super) fn new(path: String, wanted: usize) -> Self {
        Self {
            path,
            shown: None,
            error: None,
            wanted,
            stage: Stage::Anew(None),
            version: 0,
        }
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    /// What was read of it. It stays while the file is read again.
    pub fn content(&self) -> Option<&Content> {
        self.shown.as_ref().map(|part| &part.content)
    }

    /// Its size in bytes, once it was read.
    pub fn size(&self) -> Option<u64> {
        self.shown.as_ref().map(|part| part.revision.byte_len)
    }

    /// Whether [`File::content`] is all of it.
    pub fn whole(&self) -> bool {
        self.shown.as_ref().is_some_and(|part| part.next.is_none())
    }

    /// Another number once the file on the machine is known to be no more what
    /// is shown, and again once that is replaced.
    pub fn version(&self) -> usize {
        self.version
    }

    /// Why the last read failed, until one works.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(super) fn read_to(&mut self, lines: usize) {
        self.wanted = self.wanted.max(lines);
    }

    /// Finds out whether it changed, before it is read again.
    pub(super) fn again(&mut self) {
        self.stage = match self.shown {
            Some(_) => Stage::Check,
            None => Stage::Anew(None),
        };
    }

    /// What to read next, if anything.
    pub(super) fn request(&self, node: Option<String>) -> Option<FilesReadRequest> {
        let (part, max_bytes) = match &self.stage {
            Stage::On => {
                let part = self.shown.as_ref();
                (
                    Some(part.filter(|part| part.wants(self.wanted))?),
                    PAGE_BYTES,
                )
            }
            // Any page tells the revision.
            Stage::Check => (None, 1),
            Stage::Anew(part) => (part.as_ref(), PAGE_BYTES),
            Stage::Failed => return None,
        };
        Some(FilesReadRequest {
            node,
            path: self.path.clone(),
            expected: part.map(|part| part.revision.clone()),
            offset: part.and_then(|part| part.next).unwrap_or(0),
            max_bytes,
        })
    }

    /// Takes the answer to [`File::request`], and tells whether it changed
    /// what is shown, or its version.
    pub(super) fn answered(&mut self, answer: &Result<Body, NoAnswer>) -> bool {
        let stage = std::mem::replace(&mut self.stage, Stage::Failed);
        let read = match answer {
            Ok(body) => page(body).ok_or_else(|| UNREADABLE.into()),
            // The pages before are of a file that is no more.
            Err(NoAnswer::Unread(WorkspaceReadError::ContentChanged))
                if matches!(stage, Stage::On) =>
            {
                self.stage = Stage::Anew(None);
                self.version += 1;
                return true;
            }
            Err(error) => Err(error.to_string()),
        };
        // Each says that the file is no more what was read of it.
        let gone = matches!(
            answer,
            Err(NoAnswer::Unread(
                WorkspaceReadError::NotFound
                    | WorkspaceReadError::NotRegularFile
                    | WorkspaceReadError::FileTooLarge
                    | WorkspaceReadError::ContentChanged
            ))
        );
        let (page, bytes) = match read {
            Ok(read) => read,
            Err(error) => {
                self.version += usize::from(gone);
                if let Stage::Anew(Some(part)) = stage
                    && self.shown.is_none()
                {
                    self.shown = Some(part);
                }
                self.error = Some(error);
                return true;
            }
        };
        let failed = self.error.take().is_some();
        match stage {
            Stage::Check => {
                let same = self.shown.as_ref();
                let same = same.is_some_and(|part| part.revision == page.revision);
                self.stage = if same { Stage::On } else { Stage::Anew(None) };
                self.version += usize::from(!same);
                failed || !same
            }
            Stage::Anew(part) => {
                let part = match part {
                    Some(mut part) => {
                        part.push(&page, bytes);
                        part
                    }
                    None => Part::new(&page, bytes),
                };
                // What is shown stays until there is as much of the new.
                if self.shown.is_some() && part.wants(self.wanted) {
                    self.stage = Stage::Anew(Some(part));
                    return failed;
                }
                self.version += usize::from(self.shown.is_some());
                self.shown = Some(part);
                self.stage = Stage::On;
                true
            }
            Stage::On | Stage::Failed => {
                if let Some(part) = &mut self.shown {
                    part.push(&page, bytes);
                }
                self.stage = Stage::On;
                true
            }
        }
    }
}

/// A page and its bytes. One whose next page is not after it would never end.
pub(super) fn page(body: &Body) -> Option<(FilesReadResponse, Vec<u8>)> {
    let page: FilesReadResponse = parse(body)?;
    let bytes = BASE64_STANDARD.decode(&page.bytes_b64).ok()?;
    let ends = page.next.is_none_or(|next| next > page.offset);
    ends.then_some((page, bytes))
}

fn is_image(bytes: &[u8]) -> bool {
    let starts = |magic: &[u8]| bytes.starts_with(magic);
    starts(b"\x89PNG\r\n\x1a\n")
        || starts(b"\xff\xd8\xff")
        || starts(b"GIF8")
        || (starts(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

/// How many bytes at the end start a character without ending it.
fn unfinished(bytes: &[u8]) -> usize {
    let last = bytes.utf8_chunks().last();
    let last = last.map_or(&[][..], |chunk| chunk.invalid());
    match std::str::from_utf8(last) {
        Err(error) if error.error_len().is_none() => last.len(),
        _ => 0,
    }
}
