//! Continuation of a gateway-custodied Codex or SuperGrok route past its
//! admitted catalog window (spec 01 §7.4).
//!
//! The runtime asks between model operations once the window closed. The
//! route resolves its exact selection again through the gateway, compiled as
//! construction compiled it and charged to the same request gate, and offers
//! the result only while the login, account and route it was admitted on are
//! unchanged; the runtime rechecks the configuration identities and the
//! authority before it swaps the model in. The route's retrieval and image
//! ports revalidate their own resolution's admission before each side
//! request, so the line holds them through a slot that the hook moves to
//! the fresh resolution's ports only once the runtime accepted its model.
//! A hosted line is one object running one agent, so no resolution is
//! shared between callers.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use plakous_agent::{
    ModelReresolutionError, ModelReresolutionOperation, ModelReresolutionRefusal, ModelReresolver,
    ReresolvedModel,
};
use plakous_model::{ConfiguredLanguageModel, Digest, Timestamp};
use plakous_tools::{
    OperationContext, RetrievalFuture, RetrievalKind, RetrievalPort, RetrievalRequest,
};

use super::{NativeProvider, NativeToolMode};
use crate::packs::web::{ImageGenFuture, ImageGenPort, ImageGenRequest};

/// One gateway resolution of a windowed route.
pub(super) struct WindowedRoute {
    pub(super) configured: ConfiguredLanguageModel,
    /// The end of the catalog evidence window it was admitted on.
    pub(super) admitted_until: Timestamp,
    pub(super) binding: RouteBinding,
    pub(super) ports: RoutePorts,
}

/// A resolution's side-request ports, bound to its model.
pub(super) struct RoutePorts {
    pub(super) retrieval: Arc<dyn RetrievalPort>,
    pub(super) image_gen: Option<Arc<dyn ImageGenPort>>,
}

/// A windowed route ready for a line: its configured model, the ports the
/// line holds, and the hook with its window's end.
pub(super) struct Reresolving {
    pub(super) configured: ConfiguredLanguageModel,
    pub(super) retrieval: Arc<dyn RetrievalPort>,
    pub(super) image_gen: Option<Arc<dyn ImageGenPort>>,
    pub(super) hook: (Arc<dyn ModelReresolver>, Timestamp),
}

/// What a fresh resolution keeps that the runtime does not check: the login
/// selection, the exact route (for Codex the whole admitted catalog row),
/// the native tool mode and the content-filter guidance.
#[derive(Debug, Eq, PartialEq)]
pub(super) struct RouteBinding {
    pub(super) selection: String,
    pub(super) route: String,
    pub(super) tool_mode: Option<NativeToolMode>,
    pub(super) guidance: Option<String>,
}

/// Why the gateway did not resolve the route again.
#[derive(Debug)]
pub(super) enum RouteFailure {
    /// The gateway login is unusable until it is logged in again.
    Login(String),
    /// The gateway login now selects another login or account.
    Changed,
    /// Any other failure; a later prompt may succeed.
    Resolution(String),
}

/// A future fresh resolution of the same selection.
pub(super) type FreshRoute =
    Pin<Box<dyn Future<Output = Result<WindowedRoute, RouteFailure>> + Send>>;

/// Resolves the route's exact selection again through the gateway.
pub(super) type Resolve = Box<dyn Fn() -> FreshRoute + Send + Sync>;

struct GatewayReresolver {
    provider: NativeProvider,
    account: String,
    account_binding: Digest,
    credential_authority: Digest,
    binding: RouteBinding,
    resolve: Resolve,
    /// The ports of the model the runtime runs.
    current: Arc<CurrentPorts>,
    /// The ports of the last resolution offered, with its window's end,
    /// until the runtime accepts it.
    offered: Mutex<Option<(Timestamp, RoutePorts)>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The side-request ports of the model the line's agent currently runs.
struct CurrentPorts {
    /// The route's retrieval kinds, unchanged by a fresh resolution.
    kinds: Vec<RetrievalKind>,
    ports: Mutex<RoutePorts>,
}

impl CurrentPorts {
    fn retrieval(&self) -> Arc<dyn RetrievalPort> {
        Arc::clone(&locked(&self.ports).retrieval)
    }

    fn image_gen(&self) -> Option<Arc<dyn ImageGenPort>> {
        locked(&self.ports).image_gen.clone()
    }
}

impl RetrievalPort for CurrentPorts {
    fn kinds(&self) -> &[RetrievalKind] {
        &self.kinds
    }

    fn retrieve(&self, request: RetrievalRequest, control: OperationContext) -> RetrievalFuture {
        self.retrieval().retrieve(request, control)
    }
}

/// The current image port; the line holds it only where the route has one.
struct CurrentImages {
    current: Arc<CurrentPorts>,
    port: Arc<dyn ImageGenPort>,
}

impl CurrentImages {
    fn port(&self) -> Arc<dyn ImageGenPort> {
        self.current
            .image_gen()
            .unwrap_or_else(|| Arc::clone(&self.port))
    }
}

impl ImageGenPort for CurrentImages {
    fn max_edit_images(&self) -> usize {
        self.port().max_edit_images()
    }

    fn takes_size(&self) -> bool {
        self.port().takes_size()
    }

    fn generate(&self, request: ImageGenRequest, control: OperationContext) -> ImageGenFuture {
        self.port().generate(request, control)
    }
}

/// `route` for a line: its model, its ports through the current slot, and
/// the hook and window end for [`plakous_agent::AgentBuilder::model_reresolver`].
pub(super) fn reresolution(
    provider: NativeProvider,
    account: &str,
    route: WindowedRoute,
    resolve: Resolve,
) -> Reresolving {
    let authority = route.configured.initial_authority();
    let first_images = route.ports.image_gen.clone();
    let current = Arc::new(CurrentPorts {
        kinds: route.ports.retrieval.kinds().to_vec(),
        ports: Mutex::new(route.ports),
    });
    let image_gen = first_images.map(|port| -> Arc<dyn ImageGenPort> {
        Arc::new(CurrentImages {
            current: Arc::clone(&current),
            port,
        })
    });
    let reresolver = GatewayReresolver {
        provider,
        account: account.to_owned(),
        account_binding: authority.account_binding(),
        credential_authority: authority.credential_authority_binding(),
        binding: route.binding,
        resolve,
        current: Arc::clone(&current),
        offered: Mutex::new(None),
    };
    Reresolving {
        configured: route.configured,
        retrieval: current,
        image_gen,
        hook: (Arc::new(reresolver), route.admitted_until),
    }
}

impl GatewayReresolver {
    fn refusal(&self, failure: RouteFailure) -> ModelReresolutionError {
        let label = match self.provider {
            NativeProvider::Codex => "Codex",
            NativeProvider::Xai => "SuperGrok",
            NativeProvider::Claude => "Claude",
        };
        let account = &self.account;
        let (message, refusal) = match failure {
            RouteFailure::Changed => (
                format!(
                    "the gateway's {label} login `{account}` now selects another login, account or model row than this session was bound to; fork the session to rebind it, or start a new session"
                ),
                ModelReresolutionRefusal::BindingChanged,
            ),
            RouteFailure::Login(cause) => (
                format!(
                    "the gateway's {label} login `{account}` is unusable ({cause}); run `plak-gateway login {account}` on the gateway host, then retry the prompt"
                ),
                ModelReresolutionRefusal::CredentialUnavailable {
                    account: account.clone(),
                },
            ),
            RouteFailure::Resolution(cause) => (
                format!(
                    "the {label} model of `{account}` did not resolve again through the credential gateway ({cause}); retry the prompt, and check `plak-gateway accounts` on the gateway host if it persists"
                ),
                ModelReresolutionRefusal::ResolutionFailed {
                    account: account.clone(),
                },
            ),
        };
        ModelReresolutionError::new(message).with_refusal(refusal)
    }
}

impl ModelReresolver for GatewayReresolver {
    fn reresolve(self: Arc<Self>, _expired_until: Timestamp) -> ModelReresolutionOperation {
        Box::pin(async move {
            let fresh = (self.resolve)()
                .await
                .map_err(|failure| self.refusal(failure))?;
            let authority = fresh.configured.initial_authority();
            if fresh.binding != self.binding
                || authority.account_binding() != self.account_binding
                || authority.credential_authority_binding() != self.credential_authority
            {
                return Err(self.refusal(RouteFailure::Changed));
            }
            *locked(&self.offered) = Some((fresh.admitted_until, fresh.ports));
            Ok(ReresolvedModel::new(fresh.configured, fresh.admitted_until))
        })
    }

    fn accepted(&self, admitted_until: Timestamp) {
        let offered = locked(&self.offered).take();
        if let Some((_, ports)) = offered.filter(|(until, _)| *until == admitted_until) {
            *locked(&self.current.ports) = ports;
        }
    }
}

#[cfg(test)]
mod tests;
