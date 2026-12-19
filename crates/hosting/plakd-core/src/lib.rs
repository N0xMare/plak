//! The hosted actor host shared by the Cloudflare and self-hosted `workerd`
//! deployments: object protocol, Home, Tree and Line actors, and the tree store.
//!
//! This published-internal crate has no supported Rust API.

#![allow(
    clippy::doc_markdown,
    clippy::needless_pass_by_value,
    clippy::match_same_arms,
    clippy::if_same_then_else,
    clippy::map_unwrap_or,
    clippy::format_push_string,
    clippy::uninlined_format_args,
    reason = "shared product lint conventions"
)]
#![allow(
    clippy::assigning_clones,
    clippy::unnested_or_patterns,
    clippy::cast_possible_truncation,
    clippy::collapsible_if,
    clippy::struct_excessive_bools,
    clippy::format_collect,
    reason = "existing product lint allowances"
)]
#![cfg_attr(
    test,
    allow(
        clippy::expect_used,
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        reason = "unit tests"
    )
)]

mod hosted;
mod orchestration;

// The host shell's API: the paths `deploy/cloudflare/host` imports, without
// the internal `hosted::cloud` prefix. Everything else stays crate-private so
// the dead-code lint covers it.
pub use hosted::cloud::{Acknowledgement, Delivery, DueTimer, Envelope, Error, Result};
pub use hosted::sessions::digest_parts;
pub use orchestration::tree::TreeStoreErrorKind;

pub mod call_detail {
    pub use crate::hosted::cloud::call_detail::{CanonicalRead, read};
}

pub mod sql {
    pub use crate::hosted::cloud::sql::{
        Bind, Cell, Database, Error, QueryOutcome, Row, STATEMENT_LIMIT, Sql, check_cell, prepare,
    };
}

pub mod home {
    pub use crate::hosted::cloud::home::{
        CloseNode, DirectoryProjection, DocumentRefusal, ForkSession, HistoryBatch,
        HistoryToolCall, HistoryToolReply, Home, HomeTransaction, IngressIdentity, McpListingEntry,
        McpListingReport, NewSession, PairingChange, PairingProof, RunnerPin, SessionCreation,
        SessionExport, SessionStop, SettingsUpdate, StagedImageInput, StopSession, StoredImage,
        SubmitMode, SubmitSession, UsageEvent, stage_key,
    };

    pub mod wire {
        pub use crate::hosted::cloud::home::wire::{
            GatewayAccount, WorkspaceProbe, call_detail, detached, dispatch, list, live, live_text,
            moved, options, queue_edit, queue_snapshot, reply, request_wait, topology_snapshot,
            watch,
        };
    }

    pub mod socket {
        pub use crate::hosted::cloud::home::socket::{
            Attached, Connection, HomeBinding, HomeHost, HomeSockets, NodeRequest, ProcessStop,
            Submitted, Watch,
        };
    }
}

pub mod line {
    pub use crate::hosted::cloud::line::{
        CompactAdmission, DeliveryRetry, EPOCH_41_REFUSAL, ExportReply, LINE_STORE_REVISION,
        LineBinding, LineExport, LineHistory, Phase, QueueEdit, admit, epoch_41_delivery,
        host_instance, seed_fixture,
    };

    pub mod actor {
        pub use crate::hosted::cloud::line::actor::{
            ConfigureFailure, HostError, LineActor, LineCut, LineHost, LocalFuture, SeedFailure,
            SetupTimes,
        };
    }

    pub mod cell_heap {
        pub use crate::hosted::cloud::line::cell_heap::{CellHeap, VARIABLE};
    }

    pub mod codemode {
        pub use crate::hosted::cloud::line::codemode::{CellJournal, sweep};
    }

    pub mod history {
        pub use crate::hosted::cloud::line::history::{
            CallOutputRead, HistoryPort, HistoryRequest, history_port, read_call_output,
        };
    }

    pub mod jobs {
        pub use crate::hosted::cloud::line::jobs::{Watched, stopped_reply};
    }

    pub mod link {
        pub use crate::hosted::cloud::line::link::RunnerTools;
    }

    pub mod runner {
        pub use crate::hosted::cloud::line::runner::{calls, host};
    }

    pub mod setup {
        pub use crate::hosted::cloud::line::setup::{
            SetupHost, configure, host_error, refused, transient,
        };
    }

    pub mod tools {
        pub use crate::hosted::cloud::line::tools::{LineTools, ListingHome, Transport};
    }

    pub mod topology {
        pub use crate::hosted::cloud::line::topology::{TopologyPort, topology_port};
    }
}

pub mod runner {
    pub use crate::hosted::cloud::runner::{
        CONTROL_WINDOW_MS, Expected, Link, LinkError, RunnerBusy, RunnerChannel, RunnerHost,
        RunnerPin, RunnerRoute,
    };

    pub mod directories {
        pub use crate::hosted::cloud::runner::directories::{DirectoryQuery, list_directories};
    }

    pub mod workspace {
        pub use crate::hosted::cloud::runner::workspace::{WorkspaceVerdict, validate};
    }

    pub mod workspace_view {
        pub use crate::hosted::cloud::runner::workspace_view::{Placement, SessionRead, read};
    }
}

pub mod tree {
    pub use crate::hosted::cloud::tree::{
        ForkSource, HistorySeed, LineDeltas, TreeCoordinator, VcsHost,
    };
}
