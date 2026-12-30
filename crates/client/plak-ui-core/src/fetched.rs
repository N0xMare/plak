//! What a UI reads of the host when it needs it.

use plak_client::Call;

use crate::{NoAnswer, Out, Ticket};

/// What the host told last. It stays while a new read runs or after one failed.
#[derive(Clone, Debug)]
pub struct Fetched<T> {
    value: Option<T>,
    error: Option<NoAnswer>,
    asked: Option<Ticket>,
}

impl<T> Default for Fetched<T> {
    fn default() -> Self {
        Self {
            value: None,
            error: None,
            asked: None,
        }
    }
}

impl<T> Fetched<T> {
    /// What the last read that worked told.
    pub fn value(&self) -> Option<&T> {
        self.value.as_ref()
    }

    pub(crate) fn value_mut(&mut self) -> Option<&mut T> {
        self.value.as_mut()
    }

    /// Why the last read failed, until one works.
    pub fn error(&self) -> Option<&str> {
        self.error.as_ref().map(NoAnswer::reason)
    }

    /// Whether the last read failed because the host has no such route.
    pub(crate) const fn missing(&self) -> bool {
        matches!(self.error, Some(NoAnswer::Missing(_)))
    }

    pub const fn loading(&self) -> bool {
        self.asked.is_some()
    }

    /// One that cannot be read, for this reason.
    pub(crate) fn failed(reason: &str) -> Self {
        Self {
            error: Some(NoAnswer::Refused(reason.into())),
            ..Self::default()
        }
    }

    pub(crate) fn change(&mut self, change: impl FnOnce(&mut T)) {
        self.value.as_mut().map(change);
    }

    /// Reads it with `call`, in place of a read that still runs.
    pub(crate) fn read(&mut self, call: Call, out: &mut Out) -> Ticket {
        let ticket = out.call(call);
        self.asked(ticket);
        ticket
    }

    /// `ticket` reads it, in place of a read that still runs.
    pub(crate) fn asked(&mut self, ticket: Ticket) {
        self.asked = Some(ticket);
    }

    /// Takes no answer of a read that still runs.
    pub(crate) const fn forget(&mut self) {
        self.asked = None;
    }

    /// Takes what a save answered, which is newer than a read that still runs.
    pub(crate) fn set(&mut self, value: T) {
        *self = Self {
            value: Some(value),
            ..Self::default()
        };
    }

    /// Takes the answer when `ticket` is for the last read, and tells whether
    /// it was. `parse` reads what the host tells.
    pub(crate) fn answered<A>(
        &mut self,
        ticket: Ticket,
        answer: &Result<A, NoAnswer>,
        parse: impl FnOnce(&A) -> Option<T>,
    ) -> bool {
        if self.asked.take_if(|asked| *asked == ticket).is_none() {
            return false;
        }
        let read = answer.as_ref().map_err(Clone::clone);
        let unreadable = || NoAnswer::Unknown(UNREADABLE.into());
        match read.and_then(|answer| parse(answer).ok_or_else(unreadable)) {
            Ok(value) => {
                self.value = Some(value);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
        true
    }
}

pub(crate) const UNREADABLE: &str = "the host sent what this client cannot read";

/// The host's own words in what a call of `path` says of its refusal.
pub(crate) fn reason<'a>(said: &'a str, path: &str) -> &'a str {
    let parts = said.split_once(path);
    let own = parts.and_then(|(_, own)| own.strip_prefix(": "));
    own.unwrap_or(said)
}
