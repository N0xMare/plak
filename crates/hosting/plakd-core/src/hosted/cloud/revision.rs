/// Which revision a build writes during a two-phase rollout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WritePhase {
    /// Read both revisions but keep writing the previous one.
    Prepare,
    /// Start writing the new revision after all readers understand it.
    Flip,
}

/// Read and write revisions of the protocol frame. Frame headers are stable
/// across additive revisions; body codecs interpret payloads at the frame's
/// revision, not at the local write revision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RevisionCodec {
    pub(super) previous: u32,
    current: u32,
    write: u32,
}

impl RevisionCodec {
    /// A build with no revision transition in progress.
    #[must_use]
    pub const fn initial(revision: u32) -> Self {
        Self {
            previous: revision,
            current: revision,
            write: revision,
        }
    }

    /// Read the new revision and its predecessor. The flip is independent of
    /// when the new reader ships.
    ///
    /// # Errors
    /// Returns an error if the revision cannot be incremented.
    pub fn upgrade(previous: u32, phase: WritePhase) -> super::Result<Self> {
        let current = previous
            .checked_add(1)
            .ok_or(super::Error::CounterExhausted)?;
        let write = match phase {
            WritePhase::Prepare => previous,
            WritePhase::Flip => current,
        };
        Ok(Self {
            previous,
            current,
            write,
        })
    }

    /// Whether the build can read a frame at this revision.
    #[must_use]
    pub const fn reads(self, revision: u32) -> bool {
        revision == self.previous || revision == self.current
    }

    /// Local write ceiling, before considering the peer's last receipt.
    #[must_use]
    pub const fn writes(self) -> u32 {
        self.write
    }

    /// Highest frame revision this build can read.
    #[must_use]
    pub const fn newest(self) -> u32 {
        self.current
    }
}
