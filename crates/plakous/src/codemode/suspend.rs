//! A cell waiting on its requests, as bytes a host can persist.
//!
//! The envelope is `PLKCELL\0`, a format byte, the engine byte, a
//! little-endian `u32` header length, the JSON header and then the engine's
//! own snapshot: a djs logical snapshot (`DJSNAP`) or a micro-monty session
//! image. The header carries what the engine snapshot does not: the open
//! requests with their inputs, output not yet taken, and the host's
//! bindings.

use serde::{Deserialize, Serialize};

use super::{Error, Language, OutputItem, Request};

const MAGIC: &[u8; 8] = b"PLKCELL\0";
const FORMAT: u8 = 1;

/// A suspended cell: its engine snapshot and the requests it waits on.
#[derive(Clone, Debug, PartialEq)]
pub struct SuspendedCell {
    pub(super) language: Language,
    pub(super) header: Header,
    pub(super) snapshot: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub(super) struct Header {
    pub(super) requests: Vec<OpenRequest>,
    pub(super) output: Vec<OutputItem>,
    pub(super) next_call: u64,
    pub(super) fuel_used: u64,
    /// The text output bytes the cell produced, taken or not, which its
    /// output bound counts.
    #[serde(default)]
    pub(super) output_bytes: u64,
    /// The images the cell showed and what they cost, which their own bound
    /// counts. A snapshot from before images had their own bound counted
    /// them as text and reads none here.
    #[serde(default)]
    pub(super) images: u64,
    #[serde(default)]
    pub(super) image_bytes: u64,
    /// Python: the bound host functions by name.
    #[serde(default)]
    pub(super) bindings: Vec<(String, String, bool)>,
    /// Python: whether the session's bootstrap ran.
    #[serde(default)]
    pub(super) prepared: bool,
}

/// One open request and the engine's own id for it.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub(super) struct OpenRequest {
    pub(super) call: u64,
    pub(super) engine_id: u64,
    /// `None` for a timer.
    pub(super) tool: Option<String>,
    pub(super) input: serde_json::Value,
    pub(super) delay_ms: u64,
}

impl OpenRequest {
    pub(super) fn request(&self) -> Request {
        match &self.tool {
            Some(tool) => Request::Tool {
                call: self.call,
                tool: tool.clone(),
                input: self.input.clone(),
            },
            None => Request::Timer {
                call: self.call,
                delay_ms: self.delay_ms,
            },
        }
    }
}

impl SuspendedCell {
    /// The cell's engine.
    #[must_use]
    pub const fn language(&self) -> Language {
        self.language
    }

    /// The requests the cell waits on, oldest first.
    #[must_use]
    pub fn pending_requests(&self) -> Vec<Request> {
        self.header
            .requests
            .iter()
            .map(OpenRequest::request)
            .collect()
    }

    /// The engine snapshot alone, without the envelope.
    #[must_use]
    pub fn snapshot_bytes(&self) -> &[u8] {
        &self.snapshot
    }

    /// The envelope as bytes.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let header = serde_json::to_vec(&self.header).unwrap_or_default();
        let mut bytes = Vec::with_capacity(16 + header.len() + self.snapshot.len());
        bytes.extend_from_slice(MAGIC);
        bytes.push(FORMAT);
        bytes.push(match self.language {
            Language::JavaScript => 1,
            Language::Python => 2,
        });
        bytes.extend_from_slice(
            &u32::try_from(header.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(&self.snapshot);
        bytes
    }

    /// Reads [`Self::to_bytes`]'s envelope. The engine checks its own
    /// snapshot when the cell is restored.
    ///
    /// # Errors
    /// [`Error::Snapshot`] for bytes that are not this format's envelope.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let refused = |what: &str| Error::Snapshot(what.to_owned());
        let rest = bytes
            .strip_prefix(MAGIC.as_slice())
            .ok_or_else(|| refused("not a suspended Code Mode cell"))?;
        let [format, engine, rest @ ..] = rest else {
            return Err(refused("truncated envelope"));
        };
        if *format != FORMAT {
            return Err(refused("unknown envelope format"));
        }
        let language = match engine {
            1 => Language::JavaScript,
            2 => Language::Python,
            _ => return Err(refused("unknown engine")),
        };
        let (length, rest) = rest
            .split_first_chunk::<4>()
            .ok_or_else(|| refused("truncated envelope"))?;
        let length = usize::try_from(u32::from_le_bytes(*length))
            .map_err(|_| refused("oversized header"))?;
        if rest.len() < length {
            return Err(refused("truncated header"));
        }
        let (header, snapshot) = rest.split_at(length);
        let header =
            serde_json::from_slice(header).map_err(|_| refused("malformed envelope header"))?;
        Ok(Self {
            language,
            header,
            snapshot: snapshot.to_vec(),
        })
    }
}
