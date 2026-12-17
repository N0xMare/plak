//! The owned, single-dispatch prepared model call.

use std::fmt;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_core::Stream;
use serde::Serialize;
use thiserror::Error;

use super::authority::RuntimeModelAuthorityError;
use super::recovery::{ModelCallRecoveryError, PreparedCallRecord};
use super::{
    ModelCallContext, ModelControlStream, ModelError, ModelErrorKind, ModelStream, ModelStreamItem,
    StartModelCall, StartModelCallWithControl,
};
use futures_util::StreamExt;

type StartPreparedModelCall =
    Box<dyn FnOnce(ModelCallContext) -> StartModelCallWithControl + Send + 'static>;

/// One non-cloneable, non-serializable, one-shot prepared model call.
///
/// Dropping this value drops the only start capability and performs no provider
/// work. Starting consumes the exact captured lowering; attempt controls may
/// cancel or bound it but cannot replace target, body, cache, or token facts.
pub struct PreparedModelCall {
    record: PreparedCallRecord,
    start: Option<StartPreparedModelCall>,
    deferred_dispatch: bool,
}

impl PreparedModelCall {
    /// Couples one inert record to its sole private start capability.
    #[must_use]
    pub fn new<F>(record: PreparedCallRecord, start: F) -> Self
    where
        F: FnOnce(ModelCallContext) -> StartModelCall + Send + 'static,
    {
        Self::new_with_control(record, move |context| {
            semantic_start_from_events(start(context))
        })
    }

    /// Couples an inert record to a locator-aware one-shot start capability.
    #[must_use]
    pub fn new_with_control<F>(record: PreparedCallRecord, start: F) -> Self
    where
        F: FnOnce(ModelCallContext) -> StartModelCallWithControl + Send + 'static,
    {
        Self {
            record,
            start: Some(Box::new(start)),
            deferred_dispatch: false,
        }
    }

    /// Returns the bounded serializable preparation record.
    #[must_use]
    pub const fn record(&self) -> &PreparedCallRecord {
        &self.record
    }

    /// Marks a call whose transport requests the durable fence before send.
    #[doc(hidden)]
    #[must_use]
    pub const fn with_deferred_dispatch(mut self, deferred_dispatch: bool) -> Self {
        self.deferred_dispatch = deferred_dispatch;
        self
    }

    /// Whether the transport owns the pre-send acknowledgement handshake.
    #[doc(hidden)]
    #[must_use]
    pub const fn deferred_dispatch(&self) -> bool {
        self.deferred_dispatch
    }

    /// Wraps the opaque start future without exposing or rebuilding the call.
    #[must_use]
    pub fn map_start<F>(self, map: F) -> Self
    where
        F: FnOnce(StartModelCall) -> StartModelCall + Send + 'static,
    {
        let Self {
            record,
            mut start,
            deferred_dispatch,
        } = self;
        match start.take() {
            Some(start) => Self::new(record, move |context| {
                map(events_start_from_semantic(start(context)))
            }),
            None => Self::new(record, move |_| missing_prepared_start()),
        }
        .with_deferred_dispatch(deferred_dispatch)
    }

    /// Wraps the locator-aware start future without projecting control items.
    #[must_use]
    pub fn map_start_with_control<F>(self, map: F) -> Self
    where
        F: FnOnce(StartModelCallWithControl) -> StartModelCallWithControl + Send + 'static,
    {
        let Self {
            record,
            mut start,
            deferred_dispatch,
        } = self;
        match start.take() {
            Some(start) => Self::new_with_control(record, move |context| map(start(context))),
            None => Self::new_with_control(record, move |_| missing_prepared_control_start()),
        }
        .with_deferred_dispatch(deferred_dispatch)
    }

    /// Runs prepared-call construction, start, and stream polls inside one
    /// immutable caller-supplied scope.
    ///
    /// The guard is never retained across a yield; it is recreated for each
    /// poll. Responses dialects that await credential refresh inside preflight
    /// can complete `start` on the first poll and acquire inference on a later
    /// stream poll — those stream polls must re-enter the same scope.
    #[must_use]
    pub fn scope_start<F, G>(self, enter: F) -> Self
    where
        F: Fn() -> G + Send + Sync + 'static,
        G: 'static,
    {
        let Self {
            record,
            mut start,
            deferred_dispatch,
        } = self;
        match start.take() {
            Some(start) => {
                let enter = Arc::new(enter);
                Self::new_with_control(record, move |context| {
                    let enter = Arc::clone(&enter);
                    let mut call = {
                        let _guard = enter();
                        start(context)
                    };
                    Box::pin(async move {
                        let stream = std::future::poll_fn(|cx| {
                            let _guard = enter();
                            call.as_mut().poll(cx)
                        })
                        .await?;
                        Ok(Box::pin(ScopedControlStream {
                            inner: stream,
                            enter,
                            _guard: PhantomData,
                        }) as ModelControlStream)
                    })
                })
            }
            None => Self::new_with_control(record, move |_| missing_prepared_control_start()),
        }
        .with_deferred_dispatch(deferred_dispatch)
    }

    /// Consumes the sole start capability under attempt-only controls.
    pub fn start(self, context: ModelCallContext) -> StartModelCall {
        events_start_from_semantic(self.start_with_control(context))
    }

    /// Consumes the sole start capability while preserving locator controls.
    pub fn start_with_control(mut self, context: ModelCallContext) -> StartModelCallWithControl {
        if context.attempt_id() != self.record.projection.attempt_id {
            return Box::pin(async {
                Err(ModelError::new(
                    ModelErrorKind::InvalidRequest,
                    "model call context belongs to another prepared attempt",
                ))
            });
        }
        let Some(start) = self.start.take() else {
            return missing_prepared_control_start();
        };
        let prepared_call = self.record.identity();
        let attempt_id = context.attempt_id();
        let call = start(context);
        Box::pin(async move {
            let stream = call.await.map_err(|mut error| {
                error.bind_dispatch_rejection(prepared_call, attempt_id);
                error
            })?;
            Ok(Box::pin(stream.map(move |item| {
                item.map_err(|mut error| {
                    error.bind_dispatch_rejection(prepared_call, attempt_id);
                    error
                })
            })) as ModelControlStream)
        })
    }
}

fn semantic_start_from_events(start: StartModelCall) -> StartModelCallWithControl {
    Box::pin(async move {
        let stream = start.await?;
        Ok(Box::pin(stream.map(|item| item.map(ModelStreamItem::Event))) as ModelControlStream)
    })
}

fn events_start_from_semantic(start: StartModelCallWithControl) -> StartModelCall {
    Box::pin(async move {
        let stream = start.await?;
        Ok(Box::pin(stream.map(|item| match item {
            Ok(ModelStreamItem::Event(event)) => Ok(event),
            Ok(ModelStreamItem::RecoveryLocatorBound(_)) => Err(ModelError::new(
                ModelErrorKind::InvalidEvent,
                "locator-aware stream requires PreparedModelCall::start_with_control",
            )),
            Err(error) => Err(error),
        })) as ModelStream)
    })
}

fn missing_prepared_start() -> StartModelCall {
    Box::pin(async {
        Err(ModelError::new(
            ModelErrorKind::Protocol,
            "prepared call lost its sole start capability",
        ))
    })
}

fn missing_prepared_control_start() -> StartModelCallWithControl {
    Box::pin(async {
        Err(ModelError::new(
            ModelErrorKind::Protocol,
            "prepared call lost its sole start capability",
        ))
    })
}

struct ScopedControlStream<F, G> {
    inner: ModelControlStream,
    enter: Arc<F>,
    _guard: PhantomData<fn() -> G>,
}

impl<F, G> Stream for ScopedControlStream<F, G>
where
    F: Fn() -> G + Send + Sync + 'static,
    G: 'static,
{
    type Item = Result<ModelStreamItem, ModelError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let _guard = (this.enter)();
        this.inner.as_mut().poll_next(cx)
    }
}

impl fmt::Debug for PreparedModelCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedModelCall")
            .field("record", &self.record)
            .field("start", &"<one-shot opaque capability>")
            .field("deferred_dispatch", &self.deferred_dispatch)
            .finish()
    }
}

validated_struct! {
    /// The prepared-call facts that reattaching a relay journal reads.
    ///
    /// `LanguageModel::recover_round` implementations read `route`, `dialect`,
    /// `plan` and `descriptor_binding`; the runtime caller checks
    /// `operation_root` and `attempt_id` against its attempt and `plan`
    /// against the recovered response, and fills a recovered failure's
    /// missing wire limit from `output_limit`. Nothing else of
    /// [`PreparedCallRecord`] is read after dispatch, so this is the record a
    /// durable attempt row needs to keep.
    #[derive(Clone, Debug, Eq, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    pub struct PreparedRoundRecord {
        operation_root: crate::ModelOperationRoot,
        attempt_id: crate::AttemptId,
        plan: crate::Digest,
        descriptor_binding: crate::Digest,
        dialect: crate::ProtocolId,
        route: crate::RouteId,
        output_limit: Option<std::num::NonZeroU32>,
    }
    |value| {
        value.validate().map_err(serde::de::Error::custom)?;
        Ok(value)
    }
}

impl PreparedRoundRecord {
    /// Captures the recovery facts of one prepared call.
    ///
    /// # Errors
    ///
    /// Rejects a plan digest outside the request-plan domain or a descriptor
    /// binding outside the model-binding domain.
    pub fn new(
        operation_root: crate::ModelOperationRoot,
        attempt_id: crate::AttemptId,
        plan: crate::Digest,
        descriptor_binding: crate::Digest,
        dialect: crate::ProtocolId,
        route: crate::RouteId,
        output_limit: Option<std::num::NonZeroU32>,
    ) -> Result<Self, PreparedCallError> {
        let value = Self {
            operation_root,
            attempt_id,
            plan,
            descriptor_binding,
            dialect,
            route,
            output_limit,
        };
        value.validate()?;
        Ok(value)
    }

    fn validate(&self) -> Result<(), PreparedCallError> {
        super::preparation::validate_prepared_digest(self.plan, crate::DigestDomain::RequestPlan)?;
        super::preparation::validate_prepared_digest(
            self.descriptor_binding,
            crate::DigestDomain::ModelBinding,
        )
    }

    /// Returns the operation root the call was prepared under.
    #[must_use]
    pub const fn operation_root(&self) -> crate::ModelOperationRoot {
        self.operation_root
    }

    /// Returns the logical attempt the call was prepared for.
    #[must_use]
    pub const fn attempt_id(&self) -> crate::AttemptId {
        self.attempt_id
    }

    /// Returns the validated request-plan digest a recovered response must name.
    #[must_use]
    pub const fn plan(&self) -> crate::Digest {
        self.plan
    }

    /// Returns the full descriptor binding the call was lowered against.
    #[must_use]
    pub const fn descriptor_binding(&self) -> crate::Digest {
        self.descriptor_binding
    }

    /// Returns the exact wire dialect.
    #[must_use]
    pub const fn dialect(&self) -> &crate::ProtocolId {
        &self.dialect
    }

    /// Returns the exact route.
    #[must_use]
    pub const fn route(&self) -> &crate::RouteId {
        &self.route
    }

    /// Returns the output token limit the request enforced, when it set one.
    #[must_use]
    pub const fn output_limit(&self) -> Option<std::num::NonZeroU32> {
        self.output_limit
    }
}

impl PreparedCallRecord {
    /// Projects the facts journal recovery reads; see [`PreparedRoundRecord`].
    #[must_use]
    pub fn round_record(&self) -> PreparedRoundRecord {
        let projection = &self.projection;
        PreparedRoundRecord {
            operation_root: projection.operation_root,
            attempt_id: projection.attempt_id,
            plan: projection.plan,
            descriptor_binding: projection.descriptor_binding,
            dialect: projection.dialect.clone(),
            route: projection.route.clone(),
            output_limit: projection
                .output_limit()
                .map(super::PreparedOutputLimit::tokens),
        }
    }
}

/// Typed construction failure for preparation evidence and inert records.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum PreparedCallError {
    /// One exact descriptor or plan/projection dimension drifted.
    #[error("prepared call scope drifted at {field}")]
    ScopeDrift {
        /// Stable non-secret name of the mismatched scope axis.
        field: &'static str,
    },
    /// A digest did not use the required domain, algorithm, or revision.
    #[error("prepared call contains an invalid digest")]
    InvalidDigest,
    /// A behavior-bearing label was empty, oversized, or non-portable.
    #[error("prepared call contains an invalid revision or field label")]
    InvalidLabel,
    /// The exact credential-free body was absent.
    #[error("prepared call wire size is invalid")]
    InvalidWireSize,
    /// The exact credential-free body exceeded the inference wire bound.
    #[error("prepared call wire body is {bytes} bytes, above the {limit}-byte limit")]
    WireTooLarge {
        /// Exact serialized body bytes.
        bytes: u64,
        /// Maximum admissible serialized body bytes.
        limit: u64,
    },
    /// The serializable recovery record exceeded its strict bound.
    #[error("prepared call record exceeds its retention bound")]
    RecordTooLarge,
    /// Serialization needed for an integrity identity failed.
    #[error("prepared call identity serialization failed")]
    Serialization,
    /// Serialized facts disagreed with their integrity identity.
    #[error("prepared call integrity mismatch")]
    IntegrityMismatch,
    /// A provider recovery locator was absent, malformed, or foreign.
    #[error(transparent)]
    CallRecovery(#[from] ModelCallRecoveryError),
    /// Digest construction failed.
    #[error(transparent)]
    Digest(#[from] crate::DigestError),
    /// Fresh model authority was invalid or stale.
    #[error(transparent)]
    RuntimeAuthority(#[from] RuntimeModelAuthorityError),
}
