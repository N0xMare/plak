use std::cell::RefCell;
use std::collections::VecDeque;

use futures_util::future::{FutureExt, Shared};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::{DirectoryProjection, ProjectionResult};
use super::{HomeActor, HomePlatform, LocalFuture, Result};

struct Catalog {
    kind: String,
    key: String,
    snapshot: String,
    until: i64,
}

/// Login-scoped catalog documents. A miss, expiry or eviction only costs a
/// live read. Never persist these snapshots in the Home store.
#[derive(Default)]
pub struct SharedCatalogs(VecDeque<Catalog>);

impl SharedCatalogs {
    /// Read an unexpired snapshot and mark it recently used.
    pub fn get(&mut self, kind: &str, key: &str, now: i64) -> Option<String> {
        let index = self.0.iter().position(|e| e.kind == kind && e.key == key)?;
        let entry = self.0.remove(index)?;
        if entry.until <= now {
            return None;
        }
        let snapshot = entry.snapshot.clone();
        self.0.push_back(entry);
        Some(snapshot)
    }

    /// Admit a bounded snapshot until its catalog window ends.
    pub fn put(&mut self, kind: &str, key: &str, snapshot: &str, now: i64) {
        #[derive(Deserialize)]
        struct Window {
            expires_at: i64,
        }
        if !matches!(kind, "codex" | "grok") || key.len() > 1024 || snapshot.len() > 1024 * 1024 {
            return;
        }
        let Ok(window) = serde_json::from_str::<Window>(snapshot) else {
            return;
        };
        let Some(until) = window.expires_at.checked_mul(1000).filter(|at| *at > now) else {
            return;
        };
        self.0
            .retain(|e| e.until > now && (e.kind != kind || e.key != key));
        if self.0.len() == 32 {
            self.0.pop_front();
        }
        self.0.push_back(Catalog {
            kind: kind.into(),
            key: key.into(),
            snapshot: snapshot.into(),
            until,
        });
    }

    /// Drop every shared document, as on eviction.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

struct Owner {
    tree: String,
    line: String,
    check: Shared<LocalFuture<'static, bool>>,
}

/// Positive answers and in-flight lookups share the same eviction fence.
#[derive(Default)]
pub struct LineOwnerCache(RefCell<VecDeque<Owner>>);

impl LineOwnerCache {
    /// Share a pending ownership check until closure or eviction.
    pub async fn owns(
        &self,
        tree: &str,
        line: &str,
        lookup: impl FnOnce() -> LocalFuture<'static, bool>,
    ) -> bool {
        let pending = {
            let mut held = self.0.borrow_mut();
            if let Some(owner) = held.iter().find(|o| o.tree == tree && o.line == line) {
                owner.check.clone()
            } else {
                if held.len() == 1024 {
                    held.pop_front();
                }
                let check = lookup().shared();
                held.push_back(Owner {
                    tree: tree.into(),
                    line: line.into(),
                    check: check.clone(),
                });
                check
            }
        };
        let found = pending.clone().await;
        let mut held = self.0.borrow_mut();
        // A closure during the read invalidates even a positive answer.
        let Some(i) = held.iter().position(|o| o.check.ptr_eq(&pending)) else {
            return false;
        };
        if !found {
            held.remove(i);
        }
        found
    }

    /// Invalidate one line, or every line of the closing tree.
    pub fn forget(&self, tree: &str, line: Option<&str>) {
        self.0
            .borrow_mut()
            .retain(|o| o.tree != tree || line.is_some_and(|l| l != o.line));
    }
}

/// A retry after SQL commit still owes notification but must not repeat
/// closure effects. Only acknowledge after successful notification.
pub fn publication<E>(
    result: ProjectionResult,
    applied: impl FnOnce() -> std::result::Result<(), E>,
    notify: impl FnOnce() -> std::result::Result<(), E>,
) -> std::result::Result<ProjectionResult, E> {
    if result == ProjectionResult::Applied {
        applied()?;
    }
    if matches!(
        result,
        ProjectionResult::Applied | ProjectionResult::Current
    ) {
        notify()?;
    }
    Ok(if result == ProjectionResult::Current {
        ProjectionResult::Unchanged
    } else {
        result
    })
}

fn valid_stream(tree: &str, line: &str) -> bool {
    [(tree, "tree:"), (line, "line:")]
        .iter()
        .all(|(name, prefix)| {
            name.len() <= 64 && name.strip_prefix(prefix).is_some_and(|id| !id.is_empty())
        })
}

impl<P: HomePlatform> HomeActor<P> {
    /// Read a shared Codex or SuperGrok catalog under the login-scoped key.
    pub fn catalog(&self, kind: &str, key: &str) -> Option<String> {
        self.catalogs.borrow_mut().get(kind, key, self.now())
    }

    /// Offer a live catalog to other Lines of this login.
    pub fn share_catalog(&self, kind: &str, key: &str, snapshot: &str) {
        self.catalogs
            .borrow_mut()
            .put(kind, key, snapshot, self.now());
    }

    /// Drop the ownership proof and any retained deltas, waits and queues.
    pub fn close_live_stream(&self, tree: &str, line: Option<&str>) {
        self.owners.forget(tree, line);
        self.forget_live(tree, line);
    }

    /// Apply a latest-wins directory frame and notify watchers before acknowledging.
    pub fn project_directory(
        &self,
        frame: &DirectoryProjection,
        closed: &[String],
    ) -> Result<ProjectionResult> {
        let (result, project) = self.run(|tx| {
            let result = tx.project_directory(frame)?;
            let current = matches!(
                result,
                ProjectionResult::Applied | ProjectionResult::Current
            );
            Ok((
                result,
                current && tx.settle_clone(frame, self.host().now_ms())?,
            ))
        })?;
        let tree = &frame.stream.src;
        let id = tree.strip_prefix("tree:").unwrap_or_default();
        self.wake_creations(id);
        if project {
            self.projects_changed()?;
        }
        publication(
            result,
            || {
                if frame
                    .body
                    .as_ref()
                    .is_none_or(|row| row["status"] == "closed")
                {
                    self.close_live_stream(tree, None);
                }
                for line in closed {
                    self.close_live_stream(tree, Some(line));
                }
                Ok(())
            },
            || self.tree_changed(id),
        )
    }

    /// Validate and project one live batch from a Line owned by its Tree.
    pub async fn project_deltas(&self, frame: &Value) -> Result<&'static str> {
        if frame["proto"].as_u64().is_some_and(|v| v > 1) {
            return Ok("retry_later");
        }
        let body = &frame["body"];
        let line = frame["stream"]["src"].as_str().unwrap_or_default();
        let tree = body["tree"].as_str().unwrap_or_default();
        let revision = frame["revision"].as_u64().unwrap_or_default();
        if frame["proto"] != 1
            || frame["stream"]["dst"] != "home"
            || !valid_stream(tree, line)
            || !(1..=9_007_199_254_740_991).contains(&revision)
            || body["deltas"].as_array().is_none_or(|v| v.len() > 32)
            || !self
                .owners
                .owns(tree, line, || self.host().tree_has_line(tree, line))
                .await
        {
            return Ok("refused");
        }
        self.deltas_changed(tree, line, revision, &body["deltas"].to_string())
    }

    /// Publish a root Line's queue unless a newer view is already held.
    pub fn project_queue(&self, frame: &Value) -> Result<&'static str> {
        let tree = frame["tree"].as_str().unwrap_or_default();
        let line = frame["line"].as_str().unwrap_or_default();
        let queue = &frame["queue"];
        if !valid_stream(tree, line) || !queue["items"].is_array() {
            return Ok("refused");
        }
        let view =
            json!({"items":queue["items"],"paused":queue["paused"].as_bool().unwrap_or(false)});
        self.queue_changed(tree, line, &frame["mark"].to_string(), &view.to_string())
    }
}
