//! The heap-only host grants no filesystem, environment or process authority.

use super::{
    EnvironmentDelegation, EnvironmentVariableValue, ExecutionBackend, ExecutionBackendErrorKind,
    ExecutionBackendFuture, ExecutionBackendIdentity, ExecutionEnvironmentLimits,
    ExecutionWorkspace, LiteralProcessResult, OperationContext, PreparedLiteralProcess,
    PreparedServiceProcess, RepositoryQuery, RepositoryQueryResult, ServiceProcess,
    WorkspaceMutationTransaction, WorkspaceMutationTransactionResult, WorkspaceReadSlice,
    WorkspaceReadSliceRequest, backend_error, ready_error, sealed,
};

pub(in crate::environment) struct DeniedBackend(
    pub(in crate::environment) ExecutionBackendIdentity,
);

fn denied<T: Send + 'static>() -> ExecutionBackendFuture<T> {
    ready_error(
        backend_error(
            ExecutionBackendErrorKind::Unsupported,
            "host has no tool authority",
        )
        .with_proven_no_effect(true),
    )
}

impl sealed::Sealed for DeniedBackend {}

impl ExecutionBackend for DeniedBackend {
    fn identity(&self) -> &ExecutionBackendIdentity {
        &self.0
    }

    fn resolve_environment(&self, _: &EnvironmentDelegation) -> Option<EnvironmentVariableValue> {
        None
    }

    fn read_workspace(
        &self,
        _: ExecutionWorkspace,
        _: WorkspaceReadSliceRequest,
        _: OperationContext,
    ) -> ExecutionBackendFuture<WorkspaceReadSlice> {
        denied()
    }

    fn query_repository(
        &self,
        _: ExecutionWorkspace,
        _: RepositoryQuery,
        _: OperationContext,
    ) -> ExecutionBackendFuture<RepositoryQueryResult> {
        denied()
    }

    fn mutate_workspace(
        &self,
        _: ExecutionWorkspace,
        _: WorkspaceMutationTransaction,
        _: OperationContext,
    ) -> ExecutionBackendFuture<WorkspaceMutationTransactionResult> {
        denied()
    }

    fn execute_literal_process(
        &self,
        _: ExecutionWorkspace,
        _: PreparedLiteralProcess,
        _: ExecutionEnvironmentLimits,
        _: OperationContext,
    ) -> ExecutionBackendFuture<LiteralProcessResult> {
        denied()
    }

    fn spawn_service(
        &self,
        _: ExecutionWorkspace,
        _: PreparedServiceProcess,
        _: OperationContext,
    ) -> ExecutionBackendFuture<ServiceProcess> {
        denied()
    }
}
