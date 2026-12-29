//! What a UI says about its connection to the host.

/// The connection as the user should see it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Link {
    /// The first attempt, or one after the user changed something.
    #[default]
    Connecting,
    Connected,
    /// The host cannot be reached. Later attempts do not leave this state
    /// until one succeeds, so a UI does not flicker while it retries.
    Offline {
        /// When it was lost, in Unix seconds.
        since: u64,
        /// Why the latest attempt failed.
        reason: String,
    },
    /// The host refused the credentials.
    SignInNeeded,
    /// Trying again would fail the same way.
    Failed {
        reason: String,
    },
}

/// What the owner of the socket saw.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinkEvent {
    /// An attempt started.
    Connecting,
    /// The host took the client, and its Welcome names these optional
    /// functions. The caller watches the session list on each
    /// new connection; the open session is asked for in changes. Nothing the
    /// connection before still brings may follow, because numbers start over.
    Connected(Vec<String>),
    /// The connection dropped or an attempt did not reach the host.
    Lost(String),
    /// The host refused the credentials.
    SignInNeeded,
    /// The host refused this client, or it cannot be understood.
    Failed(String),
}

impl Link {
    /// Takes `event`; answers whether the status changed.
    pub(crate) fn apply(&mut self, event: LinkEvent, now: u64) -> bool {
        let next = match (event, &*self) {
            (LinkEvent::Connecting, Self::Offline { .. }) => return false,
            (LinkEvent::Connecting, _) => Self::Connecting,
            (LinkEvent::Connected(_), _) => Self::Connected,
            (LinkEvent::Lost(reason), held) => Self::Offline {
                since: match held {
                    Self::Offline { since, .. } => *since,
                    _ => now,
                },
                reason,
            },
            (LinkEvent::SignInNeeded, _) => Self::SignInNeeded,
            (LinkEvent::Failed(reason), _) => Self::Failed { reason },
        };
        let changed = next != *self;
        *self = next;
        changed
    }
}
