//! Narrow access for repository integration tests that share the product driver.

#[doc(hidden)]
pub mod hosted_examples;

pub mod hosted {
    pub mod agent_tree {
        pub use crate::orchestration::tree::{CandidateKind, ProductAgentTree, block_on_for_test};
    }
    pub mod orchestration {
        pub use crate::orchestration::epoch::{BindHints, OrchestrationSnapshot, RosterBinding};
    }
    pub mod product_observation {
        pub use crate::hosted::product_observation::{ProductObservation, RunBound};
    }
    pub mod runtime {
        pub use crate::hosted::runtime::{
            RECOVERED_COMPLETED_STEERING_NOTICE, ResumeAfterLoss, RootStanding, RootTranscript,
            epoch_rebind_refusal, project_session, root_standing,
        };
        pub mod operator_attention {
            pub use crate::hosted::runtime::operator_attention::PendingTreeWork;
        }
    }
    pub mod test_support_runner {
        pub use crate::hosted::test_support_runner::HostCut;
    }
}

pub mod orchestration {
    pub use plakous_host_protocol::topology as protocol;

    pub mod epoch {
        pub use crate::orchestration::epoch::OrchestrationSnapshot;
    }
    pub mod store {
        pub use crate::orchestration::store::database::{SCHEMA_VERSION, TreeInspection};
        pub use crate::orchestration::store::store::SqliteTreeStore;
        pub mod database {
            pub use crate::orchestration::store::database::SubagentsDatabase;
        }
        pub mod rows {
            pub use crate::orchestration::store::rows::{
                delete_agent_tree_rows, insert_agent_tree_rows, load_agent_tree,
            };
        }
    }
    pub mod tools {
        pub use crate::orchestration::tools::TreeDriver;
    }
    pub mod tree {
        pub use crate::orchestration::tree::{
            AbandonedChildTurn, AgentCommand, AgentCommandKind, AttemptFailure, AttemptRecord,
            AwaitAgents, CandidateKind, CandidateRecord, ChildFinalizationDecision, CommandFact,
            ContinuationAnchor, ContinuationCause, ContinuationDecision, ContinuationIntent,
            CustodyClaim, CustodyError, CustodyHost, Effects, EpochPending, FailureRead, FakeOp,
            FakeVcs, FoldAnchor, ForkedFrom, HostInstance, LossContinuationState, MailDisposition,
            MailDurableState, MailRecord, MemoryTreeStore, NodeLineId, NodePlacement, NodeRecord,
            NodeWorkspace, OperationRecord, PersistedTree, ProductAgentTree, RecoveryResolution,
            Revision, SpawnAgentOutput, TerminalRead, TerminalRefusalIntent, TreeAdmissionState,
            TreeCustody, TreeEpochs, TreeFeed, TreeFeedReads, TreeStore, TreeStoreError,
            TreeStoreErrorKind, VcsExpectedOutcome, VcsStageClass, VcsStageIntent, VcsStageKind,
            WorkspaceRecord, acquire_custody, block_on_for_test, custody_host, fence_revision,
            holder_elsewhere, release_custody_hold,
        };
        pub mod turn_outcome {
            pub use crate::orchestration::tree::turn_outcome::FailedTurnDisposition;
        }
        pub mod vcs_fixtures {
            pub use plakd_core::workspace::vcs_fixtures::git_repo;
        }
        pub mod view {
            pub use crate::orchestration::tree::view::project_tree_view;
        }
    }
}

pub mod workspace {
    pub mod git_redirect_fence {
        pub use plakd_core::workspace::git_redirect_fence::install_for_copy;
    }
    pub mod occupancy_vcs {
        pub use plakd_core::workspace::occupancy_vcs::{
            AdoptFailure, SystemVcs, VcsError, copy_base_ref, digest_text,
        };
        pub mod fake {
            pub use plakd_core::workspace::occupancy_vcs::fake::FakeOp;
        }
    }
    pub mod vcs_fixtures {
        pub use plakd_core::workspace::vcs_fixtures::{git_repo, jj_available, jj_repo};
    }
}
