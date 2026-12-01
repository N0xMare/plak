//! Compile examples for the private coordinator. Run with `plakd/test-support`.
//!
//! ```
//! use plakd::test_hooks::contracts::hosted_examples::Sender;
//! use plakous_host_protocol::{ContentObservation, Core, observation_channel};
//! let (channel, _received) = observation_channel::<Core>();
//! let sender = Sender::over(channel);
//! assert!(sender.send(ContentObservation::AssistantDone));
//! ```
//!
//! ```compile_fail,E0308
//! use plakd::test_hooks::contracts::hosted_examples::Sender;
//! use plakous_host_protocol::{Core, SessionObservation, observation_channel};
//! use plakous_host_protocol::views::PresentationSnapshot;
//! let (channel, _received) = observation_channel::<Core>();
//! let sender = Sender::over(channel);
//! sender.send(SessionObservation::PresentationSnapshot(PresentationSnapshot::default()));
//! ```
//!
//! ```compile_fail,E0308
//! use plakd::test_hooks::contracts::hosted_examples::Sender;
//! use plakous_host_protocol::{Core, SessionObservation, observation_channel};
//! use plakous_host_protocol::views::transcript::{TranscriptPatch, TranscriptScope};
//! let (channel, _received) = observation_channel::<Core>();
//! let sender = Sender::over(channel);
//! sender.send(SessionObservation::TranscriptPatch(TranscriptPatch {
//!     scope: TranscriptScope::Root, from_revision: 1, to_revision: 2,
//!     upserts: Vec::new(), deletes: Vec::new(),
//! }));
//! ```
//!
//! ```compile_fail,E0423
//! use plakd::test_hooks::contracts::hosted_examples::RegisteredRuntimeAuthority;
//! let _ = RegisteredRuntimeAuthority(());
//! ```
//!
//! ```compile_fail,E0308
//! use plakd::test_hooks::contracts::hosted_examples::HostLaunchPreparation;
//! use plakous_host_protocol::{Core, SessionObservation};
//! use plakous_host_protocol::views::PresentationSnapshot;
//! fn misroute(prepared: &mut HostLaunchPreparation<Core>) {
//!     prepared.catalog_refresh = Some(Box::new(|events| {
//!         let _ = events.send(SessionObservation::PresentationSnapshot(PresentationSnapshot::default()));
//!     }));
//! }
//! ```
//!
//! ```
//! use plakous_host_protocol::Core;
//! use plakd::test_hooks::contracts::hosted_examples::{Face, HostPrincipal, SessionHost};
//! use std::sync::Arc;
//! fn verified(host: Arc<SessionHost<Core>>, verified_uid: u32) {
//!     let principal = HostPrincipal::Socket(verified_uid);
//!     let _welcome = host.welcome_for(&principal);
//!     let _connection = host.connect(std::io::sink(), Face::Remote, principal, || false);
//! }
//! ```
//!
//! ```compile_fail
//! use plakous_host_protocol::Core;
//! use plakd::test_hooks::contracts::hosted_examples::{Face, SessionHost};
//! use std::sync::Arc;
//! fn missing_identity(host: Arc<SessionHost<Core>>) {
//!     host.connect(std::io::sink(), Face::Remote, || false);
//! }
//! ```
//!
//! ```
//! use plakd::test_hooks::contracts::hosted_examples::{ProductionRuntimeFactory, RuntimeFactory};
//! let _: &dyn RuntimeFactory<plakous_host_protocol::Core> = &ProductionRuntimeFactory;
//! ```
//!
//! ```compile_fail,E0277
//! # #![allow(dead_code, unused_variables, unused_imports)]
//! # use std::sync::Arc;
//! # use plakd::test_hooks::contracts::hosted_examples::{AttachedCodingSession, CliResult, CodingSessionOpenFailure, HostConfig, ProductAgentSpec, RuntimeFactory, RuntimeFuture, RuntimeRole, SeededHistory, Sender, SessionRecord};
//! # use plakous::sessions::{SessionInputWindow, SessionLocator, SessionRuntimeBinding};
//! struct ExternalFactory;
//! impl RuntimeFactory<plakous_host_protocol::Core> for ExternalFactory {
//! # fn runtime<'a>( &'a self, config: &'a HostConfig<plakous_host_protocol::Core>, role: RuntimeRole, stderr: &'a mut Vec<u8>, ) -> RuntimeFuture<'a, CliResult<SessionRuntimeBinding>> { unreachable!() }
//! # fn open_head<'a>( &'a self, config: &'a mut HostConfig<plakous_host_protocol::Core>, head: SessionLocator, stderr: &'a mut Vec<u8>, ) -> RuntimeFuture<'a, Result<AttachedCodingSession, CodingSessionOpenFailure>> { unreachable!() }
//! # fn verify_head<'a>( &'a self, config: &'a mut HostConfig<plakous_host_protocol::Core>, head: SessionLocator, stderr: &'a mut Vec<u8>, ) -> RuntimeFuture<'a, Result<(), CodingSessionOpenFailure>> { unreachable!() }
//! # fn create<'a>( &'a self, config: &'a mut HostConfig<plakous_host_protocol::Core>, seed: Option<SeededHistory>, stderr: &'a mut Vec<u8>, ) -> RuntimeFuture<'a, CliResult<AttachedCodingSession>> { unreachable!() }
//! # fn open<'a>( &'a self, config: &'a HostConfig<plakous_host_protocol::Core>, record: &'a SessionRecord, head: SessionLocator, role: RuntimeRole, stderr: &'a mut Vec<u8>, ) -> RuntimeFuture<'a, Result<AttachedCodingSession, CodingSessionOpenFailure>> { unreachable!() }
//! # fn open_rebind_target<'a>( &'a self, config: &'a HostConfig<plakous_host_protocol::Core>, record: &'a SessionRecord, spec: Option<&'a ProductAgentSpec>, locator: SessionLocator, stderr: &'a mut Vec<u8>, ) -> RuntimeFuture<'a, Result<AttachedCodingSession, CodingSessionOpenFailure>> { unreachable!() }
//! # fn fork_runtime<'a>( &'a self, config: &'a HostConfig<plakous_host_protocol::Core>, tree_id: &'a str, stderr: &'a mut Vec<u8>, ) -> RuntimeFuture<'a, CliResult<SessionRuntimeBinding>> { unreachable!() }
//! # fn rebind_runtime<'a>( &'a self, config: &'a HostConfig<plakous_host_protocol::Core>, spec: Option<&'a ProductAgentSpec>, attach: plakd::test_hooks::contracts::hosted_examples::TopologyHubAttach, native_target: bool, stderr: &'a mut Vec<u8>, ) -> RuntimeFuture<'a, (CliResult<SessionRuntimeBinding>, Option<String>)> { unreachable!() }
//! # fn input_window(&self, config: &HostConfig<plakous_host_protocol::Core>) -> CliResult<SessionInputWindow> { unreachable!() }
//! # fn clear<'a>( &'a self, config: &'a mut HostConfig<plakous_host_protocol::Core>, opened: &'a AttachedCodingSession, target_product_session_id: &'a str, create_operation_id: &'a str, stderr_buf: &'a mut Vec<u8>, events: &'a Sender<plakous_host_protocol::Core>, started: std::time::Instant, ) -> RuntimeFuture<'a, CliResult<( AttachedCodingSession, Option<Arc<plakous::subscriptions::ResolvedProvider>>, )>> { unreachable!() }
//! # fn api_runtime<'a>( &'a self, config: &'a HostConfig<plakous_host_protocol::Core>, record: &'a SessionRecord, opening_durable_session: bool, topology_attach: plakd::test_hooks::contracts::hosted_examples::TopologyHubAttach, tree_id: Option<&'a str>, attached_tree: &'a mut Option<String>, ) -> RuntimeFuture<'a, CliResult<SessionRuntimeBinding>> { unreachable!() }
//! }
//! ```

//!
//! A caller cannot supply its own proof that a custody holder is gone.
//!
//! ```compile_fail,E0277
//! use plakd::test_hooks::contracts::hosted_examples::{CustodyHost, CustodyLiveness};
//! struct FabricatedLiveness;
//! impl CustodyLiveness for FabricatedLiveness {
//!     fn holder_gone(&self, _: &CustodyHost) -> bool { true }
//! }
//! ```

pub use crate::hosted::agent::{
    AttachedCodingSession, CodingSessionOpenFailure, ProductAgentSpec, SeededHistory,
};
pub use crate::hosted::error::CliResult;
pub use crate::hosted::host_service::wire::{Face, HostPrincipal, SessionHost};
pub use crate::hosted::runtime::{
    HostConfig, HostLaunchPreparation, ProductionRuntimeFactory, RegisteredRuntimeAuthority,
    RuntimeFactory, RuntimeFuture, RuntimeRole, Sender,
};
pub use crate::hosted::sessions::SessionRecord;
pub use crate::orchestration::hub::TopologyHubAttach;
pub use crate::orchestration::tree::{CustodyHost, CustodyLiveness};
