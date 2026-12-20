use super::{
    AgentSessionsError, AgentSessionsErrorKind, FromStr, MAX_OPERATION_ID_BYTES,
    SessionOperationId, fmt,
};

impl SessionOperationId {
    /// Creates a bounded portable workflow identity.
    ///
    /// # Errors
    ///
    /// Returns invalid input unless the identity contains 1–128 portable ASCII
    /// identifier characters.
    pub fn new(value: impl Into<String>) -> Result<Self, AgentSessionsError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > MAX_OPERATION_ID_BYTES
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
        {
            return Err(AgentSessionsError::new(
                AgentSessionsErrorKind::InvalidInput,
                "session operation identity is not a bounded portable identifier",
            ));
        }
        Ok(Self(value))
    }

    /// Returns the stable portable value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SessionOperationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("SessionOperationId")
            .field(&self.0)
            .finish()
    }
}

impl fmt::Display for SessionOperationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for SessionOperationId {
    type Err = AgentSessionsError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::new(value)
    }
}
