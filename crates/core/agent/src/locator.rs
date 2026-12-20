use std::{fmt, str::FromStr};

use plakous_model::{BranchId, CheckpointId, SessionId};
use serde::{Deserialize, Serialize};

/// The locator does not name exactly one session, branch and checkpoint.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("session locator is not three valid opaque identities")]
pub struct InvalidSessionLocator;

/// One exact checkpoint address inside a runtime session.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct SessionLocator {
    /// Runtime session.
    pub session_id: SessionId,
    /// Branch.
    pub branch_id: BranchId,
    /// Checkpoint on that branch.
    pub checkpoint_id: CheckpointId,
}

impl SessionLocator {
    /// Creates an exact semantic locator.
    #[must_use]
    pub const fn new(
        session_id: SessionId,
        branch_id: BranchId,
        checkpoint_id: CheckpointId,
    ) -> Self {
        Self {
            session_id,
            branch_id,
            checkpoint_id,
        }
    }
    /// Returns the session identity.
    #[must_use]
    pub const fn session_id(self) -> SessionId {
        self.session_id
    }
    /// Returns the independent branch identity.
    #[must_use]
    pub const fn branch_id(self) -> BranchId {
        self.branch_id
    }
    /// Returns the exact immutable checkpoint identity.
    #[must_use]
    pub const fn checkpoint_id(self) -> CheckpointId {
        self.checkpoint_id
    }
}

impl fmt::Display for SessionLocator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}/{}/{}",
            self.session_id, self.branch_id, self.checkpoint_id
        )
    }
}

impl FromStr for SessionLocator {
    type Err = InvalidSessionLocator;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut parts = value.split('/');
        let session_id = parse_locator_part(parts.next())?;
        let branch_id = parse_locator_part(parts.next())?;
        let checkpoint_id = parse_locator_part(parts.next())?;
        if parts.next().is_some() {
            return Err(InvalidSessionLocator);
        }
        Ok(Self::new(session_id, branch_id, checkpoint_id))
    }
}

fn parse_locator_part<T>(part: Option<&str>) -> Result<T, InvalidSessionLocator>
where
    T: FromStr,
{
    part.ok_or(InvalidSessionLocator)?
        .parse()
        .map_err(|_| InvalidSessionLocator)
}
