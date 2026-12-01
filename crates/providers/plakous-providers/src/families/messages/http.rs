//! Dialect hooks for the shared family HTTP/SSE host.
use super::attempt::MessagesWire;
/// PreparedMessagesHttpOperation over the shared family host.
pub type PreparedMessagesHttpOperation =
    crate::exchange::family::PreparedFamilyHttpOperation<MessagesWire>;
/// MessagesHttpAttemptService over the shared family host.
pub type MessagesHttpAttemptService<H> =
    crate::exchange::family::FamilyHttpAttemptService<MessagesWire, H>;
pub use crate::exchange::family::FamilyHttpHooks as MessagesHttpHooks;
pub use crate::exchange::family::{
    FamilyHttpErrorHead as MessagesHttpErrorHead,
    FamilyHttpResponseHead as MessagesHttpResponseHead, FamilyHttpSafety as MessagesHttpSafety,
};
/// MessagesCredentialRejectedFn over the shared family host.
pub type MessagesCredentialRejectedFn<H> =
    crate::exchange::family::FamilyCredentialRejectedFn<MessagesWire, H>;
/// MessagesRedispatchFn over the shared family host.
pub type MessagesRedispatchFn<H> = crate::exchange::family::FamilyRedispatchFn<MessagesWire, H>;
