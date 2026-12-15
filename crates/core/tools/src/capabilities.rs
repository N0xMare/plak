//! Canonical capability identity: the names, revisions and bounds every pack,
//! composition and descriptor agrees on.
//!
//! These are durable format. A registered tool id, a canonical operation name
//! and a projection revision are persisted in session descriptors and compared
//! on reopen, so they stay in the core with the registry that enrolls them
//! even though the executors that carry them live in the pack crates.

/// Canonical bounded read: text pages and images.
pub const READ_CAPABILITY_NAME: &str = "read";
/// Canonical exact-text replacement in one file.
pub const EDIT_CAPABILITY_NAME: &str = "edit";
/// Canonical whole-file create or overwrite.
pub const WRITE_CAPABILITY_NAME: &str = "write";
/// The model-visible shell tool over the process-session start operation.
pub const BASH_TOOL_NAME: &str = "bash";
/// The model-visible await over the process-session poll operation.
pub const PROCESS_WAIT_TOOL_NAME: &str = "process_wait";
/// The model-visible stop over the process-session terminate operation.
pub const PROCESS_STOP_TOOL_NAME: &str = "process_stop";

/// Turn-level observation budget for one process result.
pub const PROCESS_OBSERVATION_BYTES: usize = 40_000;

/// Canonical standard-tool pack semantic revision.
pub const STANDARD_CODING_TOOL_VERSION: &str = "4.0.0";
/// Exact process-tool projection catalog revision.
pub const PROCESS_TOOL_PROJECTION_REVISION: u32 = 16;
/// Canonical provider-neutral process-session start operation name.
pub const PROCESS_SESSION_CAPABILITY_NAME: &str = "process_session_start";
/// Canonical process-session write operation name.
pub const PROCESS_SESSION_WRITE_NAME: &str = "process_session_write";
/// Canonical process-session cursor-bound poll operation name.
pub const PROCESS_SESSION_POLL_NAME: &str = "process_session_poll";
/// Canonical process-session terminate operation name.
pub const PROCESS_SESSION_TERMINATE_NAME: &str = "process_session_terminate";
/// Canonical process-session capability revision.
pub const PROCESS_SESSION_CAPABILITY_REVISION: &str = "10";
/// Exact durable canonical registration identity.
pub const PROCESS_SESSION_REGISTERED_TOOL_ID: &str = "plakous.process-session-start.v3";
/// Exact durable write registration identity.
pub const PROCESS_SESSION_WRITE_REGISTERED_TOOL_ID: &str = "plakous.process-session-write.v3";
/// Exact durable poll registration identity.
pub const PROCESS_SESSION_POLL_REGISTERED_TOOL_ID: &str = "plakous.process-session-poll.v3";
/// Exact durable terminate registration identity.
pub const PROCESS_SESSION_TERMINATE_REGISTERED_TOOL_ID: &str =
    "plakous.process-session-terminate.v3";
/// Exact process-local shared executor binding identity.
pub const PROCESS_SESSION_EXECUTOR_ID: &str = "plakous.process-session-executor.v3";
/// Maximum bytes one standard read or search operation may retain from a file.
pub const MAX_STANDARD_TEXT_BYTES: u64 = 786_432;
/// Maximum inline image bytes returned through a standard tool outcome.
pub const MAX_STANDARD_IMAGE_BYTES: u64 = 196_608;
