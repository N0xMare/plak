//! What a UI reads over the host's JSON routes.

use plak_client::{Body, Call};

use crate::{NoAnswer, Out, Ticket};

/// What a route told last. It stays while a new read runs or after one failed.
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

    /// Why the last read failed, until one works.
    pub fn error(&self) -> Option<&str> {
        self.error.as_ref().map(NoAnswer::reason)
    }

    /// Whether the last read failed because the host has no such route.
    pub(crate) const fn missing(&self) -> bool {
        matches!(self.error, Some(NoAnswer::Missing(_)))
    }

    pub fn loading(&self) -> bool {
        self.asked.is_some()
    }

    /// Reads it with `call`, in place of a read that still runs.
    pub(crate) fn read(&mut self, call: Call, out: &mut Out) {
        self.asked = Some(out.call(call));
    }

    /// Takes what a save answered, which is newer than a read that still runs.
    pub(crate) fn set(&mut self, value: T) {
        *self = Self {
            value: Some(value),
            ..Self::default()
        };
    }

    /// Takes the answer when `ticket` is for the last read, and tells whether
    /// it was. `parse` reads what the route tells.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        parse: impl FnOnce(&Body) -> Option<T>,
    ) -> bool {
        if self.asked.take_if(|asked| *asked == ticket).is_none() {
            return false;
        }
        let read = answer.as_ref().map_err(Clone::clone);
        let unreadable = || NoAnswer::Unknown(UNREADABLE.into());
        match read.and_then(|body| parse(body).ok_or_else(unreadable)) {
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
