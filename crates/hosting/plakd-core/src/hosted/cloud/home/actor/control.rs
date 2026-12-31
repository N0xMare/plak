use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::poll_fn;
use std::task::{Poll, Waker};

use futures_util::future::{Either, join, select};
use serde_json::json;

use super::super::socket::{ForkRequest, HomeBinding, NodeRequest, ProcessStop, Submitted};
use super::super::{
    CloseNode, DocumentRefusal, ForkSession, MessageNode, NewSession, SessionCreation,
    SessionExport, SessionStop, StagedImageInput, StopSession, SubmitSession, stage_key, wire,
};
use super::{
    HomeActor, HomePlatform, HomeResponse, IngressIdentity, LocalFuture, RETRY_MS, Result,
};
use crate::hosted::cloud::tree::{ForkSource, RootAccountRequest};

trait Reservation: Sized {
    const REFUSAL: Self;
    fn destination<'a>(&'a self, tree: &'a str) -> Option<&'a str>;
    fn reconcile(self, receipt: Self) -> Self {
        receipt
    }
}

impl Reservation for SessionCreation {
    const REFUSAL: Self = Self::REFUSED;
    fn destination<'a>(&'a self, _: &'a str) -> Option<&'a str> {
        match self {
            Self::Pending { tree_id } => Some(tree_id),
            _ => None,
        }
    }
}

impl Reservation for SessionStop {
    const REFUSAL: Self = Self::Refused;
    fn destination<'a>(&'a self, tree: &'a str) -> Option<&'a str> {
        matches!(self, Self::Pending | Self::Reserved).then_some(tree)
    }
    fn reconcile(self, receipt: Self) -> Self {
        if self == Self::Reserved && receipt == Self::Pending {
            self
        } else {
            receipt
        }
    }
}

/// How long a creation's answer waits for the session's directory row. A
/// Tree whose first publication failed has tried again by then.
const LISTED_WAIT_MS: u32 = 5_000;

/// One creation's place in [`HomeActor::unlisted`], left when its wait ends
/// or is dropped.
struct Unlisted<'a> {
    waits: &'a RefCell<BTreeMap<(String, String), Waker>>,
    key: (String, String),
}

impl Drop for Unlisted<'_> {
    fn drop(&mut self) {
        self.waits.borrow_mut().remove(&self.key);
    }
}

impl<P: HomePlatform> HomeActor<P> {
    /// Arm before commit. No guard or transaction spans a peer call. The
    /// second reservation is the idempotent lookup of the durable result.
    async fn send_tree_request<T: Reservation>(
        &self,
        tree: &str,
        admits: impl Fn() -> bool,
        reserve: impl Fn() -> Result<T>,
    ) -> (T, bool) {
        if !admits() {
            return (T::REFUSAL, false);
        }
        let first = {
            let _guard = self.alarm_writer.lock().await;
            if self.host().arm(self.now() + RETRY_MS).await.is_err() || !admits() {
                return (T::REFUSAL, false);
            }
            reserve().unwrap_or(T::REFUSAL)
        };
        let Some(dst) = first.destination(tree) else {
            let _ = self.publish_alarm().await;
            return (first, true);
        };
        // A lost reply leaves a durable outbox entry, not a refusal.
        let _ = self.deliver(&format!("tree:{dst}")).await;
        let _ = self.publish_alarm().await;
        let answer = match reserve() {
            Ok(receipt) => first.reconcile(receipt),
            Err(_) => first,
        };
        (answer, false)
    }

    /// [`Self::send_tree_request`] for a creation. The Tree's receipt can
    /// overtake its directory row, and a client may name the session as soon
    /// as it is told of it, so `Created` waits for that row. A row that does
    /// not come leaves the creation pending, and the same request asks again.
    ///
    /// A connection answers its requests in order, so one that waited in vain
    /// does not wait for another row until that one has come. A session that is
    /// listed says nothing about it: a replay asks for an old one.
    async fn create_tree(
        &self,
        conn: Option<&str>,
        admits: impl Fn() -> bool,
        reserve: impl Fn() -> Result<SessionCreation>,
    ) -> SessionCreation {
        let (result, _) = self.send_tree_request("", admits, reserve).await;
        let SessionCreation::Created { tree_id, .. } = &result else {
            return result;
        };
        if self.is_listed(tree_id) {
            return result;
        }
        let overdue = conn.and_then(|conn| self.wire.overdue.borrow().get(conn).cloned());
        let stalled = overdue.is_some_and(|tree| !self.is_listed(&tree));
        if !stalled {
            if self.wait_listed(tree_id).await {
                return result;
            }
            if let Some(conn) = conn {
                let mut overdue = self.wire.overdue.borrow_mut();
                overdue.insert(conn.to_owned(), tree_id.clone());
            }
        }
        SessionCreation::Pending {
            tree_id: tree_id.clone(),
        }
    }

    fn is_listed(&self, tree: &str) -> bool {
        self.run(|tx| tx.listed(tree)).unwrap_or(false)
    }

    /// Whether `tree`'s directory row came within [`LISTED_WAIT_MS`].
    async fn wait_listed(&self, tree: &str) -> bool {
        let wait = Unlisted {
            waits: &self.unlisted,
            key: (tree.to_owned(), self.host().random_id()),
        };
        let listed = poll_fn(|cx| {
            if self.is_listed(tree) {
                return Poll::Ready(());
            }
            let mut waits = self.unlisted.borrow_mut();
            waits.insert(wait.key.clone(), cx.waker().clone());
            Poll::Pending
        });
        let sleep = self.host().sleep(LISTED_WAIT_MS);
        matches!(select(listed, sleep).await, Either::Left(_))
    }

    /// Has the creations that wait for `tree`'s directory row look again.
    pub(super) fn wake_creations(&self, tree: &str) {
        let waits = self.unlisted.borrow();
        let from = (tree.to_owned(), String::new());
        for (_, waiting) in waits.range(from..).take_while(|((of, _), _)| of == tree) {
            waiting.wake_by_ref();
        }
    }

    /// Reserve a fork from a verified Tree source and Line commitment.
    pub async fn reserve_fork(
        &self,
        conn: Option<&str>,
        identity: &IngressIdentity,
        request: &ForkSession,
    ) -> SessionCreation {
        let tree = self.host().random_id();
        let session = self.host().random_id();
        self.create_tree(
            conn,
            || request.valid() && self.allowed(identity).unwrap_or(false),
            || self.run(|tx| tx.fork(identity, request, &tree, &session, self.now())),
        )
        .await
    }

    /// Return the staged history only for the exact imported seed.
    pub fn staged_export(&self, line: &str, head: &str, digest: &str) -> Result<Option<String>> {
        self.run(|tx| tx.read_import_stage(&stage_key(line, head, digest)))
    }

    pub(super) async fn export_session(&self, session: &str) -> Result<HomeResponse> {
        let Some((_, tree, _)) = self.run(|tx| tx.find_session(session))? else {
            return Ok(refuse(404, "unknown_session", "no such session"));
        };
        let title = self
            .run(|tx| tx.session_override(&tree))?
            .and_then(|given| given.title);
        let Some(source) = self.host().fork_source(&tree).await? else {
            return Ok(refuse(
                409,
                "session_busy",
                "the session is running; export it once it is idle",
            ));
        };
        let source: ForkSource = serde_json::from_str(&source)?;
        let Ok(reply) = self
            .host()
            .export_history(&format!("line:{}", source.source_line), &source.source_head)
            .await
        else {
            return Ok(refuse(503, "export_failed", "the root line did not export"));
        };
        Ok(
            match SessionExport::assemble(self.home.id(), session, title, source, &reply)? {
                Ok(document) => HomeResponse::document(document),
                Err(DocumentRefusal::Unexportable {
                    reason,
                    processes: true,
                }) => refuse(409, "session_processes", &reason),
                Err(
                    DocumentRefusal::Unexportable { reason, .. } | DocumentRefusal::Invalid(reason),
                ) => refuse(409, "session_busy", &reason),
            },
        )
    }

    pub(super) async fn import_session(
        &self,
        identity: &IngressIdentity,
        adopt: bool,
        body: Option<String>,
    ) -> Result<HomeResponse> {
        let Some(text) = body else {
            return Ok(refuse(
                413,
                "invalid_document",
                "the document is empty or larger than 33554432 bytes",
            ));
        };
        let document = match SessionExport::read(&text) {
            Ok(doc) => doc,
            Err(
                DocumentRefusal::Invalid(reason) | DocumentRefusal::Unexportable { reason, .. },
            ) => return Ok(refuse(422, "invalid_document", &reason)),
        };
        drop(text);
        if document.staged_reply_len()? > crate::hosted::cloud::line::HISTORY_RPC_BYTES {
            return Ok(refuse(
                413,
                "invalid_document",
                "history exceeds the object RPC limit",
            ));
        }
        let runner = &document.source.runner;
        let target_machine = if adopt {
            let (pin, has_settings) =
                self.run(|tx| Ok((tx.runner_pin(&runner.name)?, tx.stored_settings()?.0 != 0)))?;
            let Some(pin) = pin else {
                return Ok(refuse(
                    409,
                    "import_refused",
                    &format!("runner `{}` is not paired with this home", runner.name),
                ));
            };
            if !has_settings {
                return Ok(refuse(
                    409,
                    "import_refused",
                    "this home has no settings revision; push settings first",
                ));
            }
            pin.machine
        } else {
            runner.runner_id.clone()
        };
        let path = runner.workspace_root.to_string_lossy();
        let (workspace, main) = join(
            self.placement(&runner.name, &target_machine, &path),
            self.main_folder(&runner.name, &target_machine, &path),
        )
        .await;
        let tree = self.host().random_id();
        let session = self.host().random_id();
        let request = self.host().random_id();
        let result = self
            .create_tree(
                None,
                || self.owner(identity),
                || {
                    self.run(|tx| {
                        let created = if adopt {
                            tx.adopt_session(
                                identity,
                                &request,
                                &document,
                                Some(&target_machine),
                                &workspace,
                                &tree,
                                &session,
                                self.now(),
                            )?
                        } else {
                            tx.import_session(
                                identity,
                                &request,
                                &document,
                                &workspace,
                                &tree,
                                &session,
                                self.now(),
                            )?
                        };
                        if let (SessionCreation::Pending { .. }, Some(main)) = (&created, &main) {
                            tx.keep_folder(&tree, main, None)?;
                        }
                        Ok(created)
                    })
                },
            )
            .await;
        Ok(match result {
            SessionCreation::Created {
                tree_id,
                session_id,
            } => HomeResponse::json(
                200,
                json!({"kind":"created","session":session_id,"tree_id":tree_id}),
            ),
            SessionCreation::Pending { tree_id } => {
                HomeResponse::json(202, json!({"kind":"pending","tree_id":tree_id}))
            }
            SessionCreation::Refused { message, .. } => {
                self.release_import(&tree).await?;
                refuse(
                    409,
                    "import_refused",
                    message.as_deref().unwrap_or("this home refused the import"),
                )
            }
        })
    }
}

fn refuse(status: u16, error: &str, message: &str) -> HomeResponse {
    HomeResponse::json(status, json!({"error":error,"message":message}))
}

impl<P: HomePlatform> HomeBinding for HomeActor<P> {
    fn runner_presence(&self) -> LocalFuture<'_, Result<BTreeMap<String, wire::RunnerPresence>>> {
        Box::pin(async {
            Ok(self
                .runner_rows()
                .await?
                .into_iter()
                .map(|row| {
                    (
                        row.name,
                        wire::RunnerPresence {
                            runner_id: row.runner_id,
                            online: row.online,
                            roots: row.roots,
                        },
                    )
                })
                .collect())
        })
    }

    fn option_accounts(&self) -> LocalFuture<'_, Result<Option<Vec<wire::GatewayAccount>>>> {
        Box::pin(self.accounts_with_timeout(2_000))
    }

    fn submit_session<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a SubmitSession,
        images: &'a [StagedImageInput],
    ) -> LocalFuture<'a, Result<Submitted>> {
        Box::pin(async move {
            let (receipt, duplicate) = self
                .send_tree_request(
                    &request.tree_id,
                    || request.valid() && self.allowed(identity).unwrap_or(false),
                    || {
                        self.run(|tx| {
                            tx.submit_session_with_images(identity, request, images, self.now())
                        })
                    },
                )
                .await;
            Ok(Submitted { duplicate, receipt })
        })
    }

    fn new_session<'a>(
        &'a self,
        conn: Option<&'a str>,
        identity: &'a IngressIdentity,
        request: &'a NewSession,
    ) -> LocalFuture<'a, Result<SessionCreation>> {
        Box::pin(async move {
            if !request.valid() || !self.allowed(identity)? {
                return Ok(SessionCreation::REFUSED);
            }
            let place = self.place(request).await?;
            let tree = self.host().random_id();
            let session = self.host().random_id();
            Ok(self
                .create_tree(
                    conn,
                    || self.allowed(identity).unwrap_or(false),
                    || {
                        self.run(|tx| {
                            tx.new_session(identity, request, &place, &tree, &session, self.now())
                        })
                    },
                )
                .await)
        })
    }

    fn stop_session<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a StopSession,
    ) -> LocalFuture<'a, Result<SessionStop>> {
        Box::pin(async move {
            Ok(self
                .send_tree_request(
                    &request.tree_id,
                    || request.valid() && self.allowed(identity).unwrap_or(false),
                    || self.run(|tx| tx.stop_session(identity, request, self.now())),
                )
                .await
                .0)
        })
    }

    fn node_request<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        kind: NodeRequest,
        request: &'a CloseNode,
    ) -> LocalFuture<'a, Result<SessionStop>> {
        Box::pin(async move {
            Ok(self
                .send_tree_request(
                    &request.tree_id,
                    || request.valid() && self.allowed(identity).unwrap_or(false),
                    || {
                        self.run(|tx| match kind {
                            NodeRequest::Close => tx.close_node(identity, request, self.now()),
                            NodeRequest::Interrupt => {
                                tx.interrupt_node(identity, request, self.now())
                            }
                            NodeRequest::StopAll => tx.stop_all(identity, request, self.now()),
                        })
                    },
                )
                .await
                .0)
        })
    }

    fn message_node<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        request: &'a MessageNode,
    ) -> LocalFuture<'a, Result<Submitted>> {
        Box::pin(async move {
            let (receipt, duplicate) = self
                .send_tree_request(
                    &request.tree_id,
                    || request.valid() && self.allowed(identity).unwrap_or(false),
                    || self.run(|tx| tx.message_node(identity, request, self.now())),
                )
                .await;
            Ok(Submitted { duplicate, receipt })
        })
    }

    fn root_account<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        id: &'a str,
        tree: &'a str,
        request: &'a RootAccountRequest,
    ) -> LocalFuture<'a, Result<SessionStop>> {
        Box::pin(async move {
            // A process belongs to the line that started it, which a move
            // leaves. The line refuses too, but only after the answer. The
            // command stays out of it, because it can hold secrets.
            if matches!(request, RootAccountRequest::Move { .. })
                && self.allowed(identity)?
                && self.root_process(tree).await == Some(true)
            {
                return Ok(SessionStop::AccountRefused {
                    reason: plakd_wire_types::AccountChoiceRefusal::Failed {
                        reason: "stop the session's background processes first".to_owned(),
                    },
                });
            }
            Ok(self
                .send_tree_request(
                    tree,
                    || self.allowed(identity).unwrap_or(false),
                    || self.run(|tx| tx.root_account(identity, id, tree, request, self.now())),
                )
                .await
                .0)
        })
    }

    fn stop_processes<'a>(
        &'a self,
        identity: &'a IngressIdentity,
        stop: &'a ProcessStop,
    ) -> LocalFuture<'a, Result<String>> {
        Box::pin(self.stop_lines(identity, stop))
    }

    fn fork<'a>(
        &'a self,
        conn: Option<&'a str>,
        identity: &'a IngressIdentity,
        request: &'a ForkRequest,
    ) -> LocalFuture<'a, Result<SessionCreation>> {
        Box::pin(async move {
            let Ok(request) = serde_json::from_value::<ForkSession>(serde_json::to_value(request)?)
            else {
                return Ok(SessionCreation::REFUSED);
            };
            Ok(self.reserve_fork(conn, identity, &request).await)
        })
    }

    fn release_import<'a>(&'a self, tree: &'a str) -> LocalFuture<'a, Result<()>> {
        Box::pin(async move { self.run(|tx| tx.release_import(tree)).map(drop) })
    }
}
