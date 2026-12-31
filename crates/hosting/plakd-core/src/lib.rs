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
    clippy::uninlined_format_args,
    reason = "shared product lint conventions"
)]
#![allow(
    clippy::assigning_clones,
    clippy::cast_possible_truncation,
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
pub use hosted::cloud::{
    Acknowledgement, Delivery, DueTimer, Envelope, Error, Result, Stream, gateway, ingress,
};
pub use hosted::sessions::digest_parts;
pub use orchestration::tree::TreeStoreErrorKind;

pub mod call_detail {
    pub use crate::hosted::cloud::call_detail::{CanonicalRead, read};
}

pub mod sql {
    pub use crate::hosted::cloud::sql::{
        Bind, Cell, Database, Error, QueryOutcome, Row, STATEMENT_LIMIT, Sql, check_cell, prepare,
    };
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::hosted::cloud::sql::{NativeDatabase, NativeTransaction};
}

pub mod home {
    pub use crate::hosted::cloud::home::ProjectionResult;
    pub use crate::hosted::cloud::home::actor::*;
    pub use crate::hosted::cloud::home::{
        CloseNode, DirectoryProjection, DocumentRefusal, ForkSession, HistoryBatch,
        HistoryToolCall, HistoryToolReply, Home, HomeTransaction, IngressIdentity, McpListingEntry,
        McpListingReport, NewSession, PairingChange, PairingProof, RunnerPin, RunnerRoots,
        SessionCreation, SessionExport, SessionStop, SettingsUpdate, StagedImageInput, StopSession,
        StoredImage, SubmitMode, SubmitSession, UsageEvent, decode_internal_settings, stage_key,
    };

    pub mod wire {
        pub use crate::hosted::cloud::home::wire::{GatewayAccount, RunnerPresence};
    }

    pub mod socket {
        pub use crate::hosted::cloud::home::socket::{
            ForkRequest, HomeBinding, HomeHost, HomeSockets, NodeRequest, Opened, ProcessStop,
            Submitted, Upgrade, principal_tag,
        };
    }
}

pub mod line {
    pub use crate::hosted::cloud::line::{
        AlarmWork, CompactAdmission, DeliveryRetry, ExportReply, HISTORY_RPC_BYTES,
        LINE_STORE_REVISION, LineBinding, LineExport, LineHistory, Phase, QueueEdit, QueueView,
        admit, host_instance, line_for_operation, refusal, refused_delivery, seed_fixture,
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
            serve_history,
        };
    }

    pub mod jobs {
        pub use crate::hosted::cloud::line::jobs::{Watched, stopped_reply};
    }

    pub mod link {
        pub use crate::hosted::cloud::line::link::RunnerTools;
    }

    pub mod ops {
        pub use crate::hosted::cloud::line::ops::{
            AdmittedSeed, CLOUDFLARE_WARM_CEILING_MS, DEFAULT_WARM_WINDOW_MS, QueueMark, QueuePush,
            QueueTracker, SeededLineStore, admit_export_reply, definitive_export_refusal,
            export_history, is_ended, is_idle, read_call_detail, run_alarm_work, seed_line,
            validate_delivery, validate_delivery_envelope, validate_delivery_stream,
            warm_window_ms,
        };
    }

    pub mod runner {
        pub use crate::hosted::cloud::line::runner::{calls, host};
    }

    pub mod setup {
        pub use crate::hosted::cloud::line::setup::{
            SetupHost, admit_templates, configure, host_error, refused, transient,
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

    pub mod carrier {
        pub use crate::hosted::cloud::runner::carrier::{
            Carrier, CarrierError, generate_key, printed_public_key, private_key, public_key,
        };
    }

    pub mod channel {
        pub use crate::hosted::cloud::runner::channel::{
            RelayGuard, RelayHost, RelayLegOpener, RelayMessage, RelaySocket, RunnerConfig,
        };
    }

    pub mod directories {
        pub use crate::hosted::cloud::runner::directories::{DirectoryQuery, list_directories};
    }

    pub mod leg {
        pub use crate::hosted::cloud::runner::leg::{Leg, LegError, Message, QUEUE_BYTES};
    }

    pub mod pairing {
        pub use crate::hosted::cloud::runner::pairing::{PairingPin, ProvenPairing, prove_pairing};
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
        AttachOutcome, DeliverOutcome, DirectoryUpdate, ForgetReply, ForkSource, HistorySeed,
        LineDeltas, OwedPublication, ProcessTarget, TreeActor, TreeAdmission, TreeCoordinator,
        TreePlatform, VcsHost, refused_delivery, refused_forgetting,
    };
    pub use crate::orchestration::tree::TreeStoreError;
}
