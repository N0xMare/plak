use super::{
    Agent, Arc, ChildStartup, HOST_SHUTDOWN_DETACH_TIMEOUT, HOST_SHUTDOWN_RELEASE_TIMEOUT,
    ProductTopologyRuntime, RetirementFaultSource, TopologyShutdownError, lookup, process_hub,
    record_retirement_fault,
};

/// Gives back a root session attachment as its host's shutdown of that
/// session (every release but a rebind's hand-off): the last one drains live
/// children and removes the hub.
pub async fn release_root_lease(tree_id: &str) -> Result<(), TopologyShutdownError> {
    release_root(tree_id, super::RootRelease::Shutdown).await
}

/// Gives back a root session attachment as a rebind's hand-off to its
/// successor. The last one drains live children and removes the hub only
/// when the whole tree is dormant or its host's shutdown is latched;
/// otherwise the tree stays in custody with its children (spec 03 §14).
pub async fn release_root_lease_for_handoff(tree_id: &str) -> Result<(), TopologyShutdownError> {
    release_root(tree_id, super::RootRelease::Detach).await
}

/// The host's quit: ends every tree a rebind's hand-off left in custody
/// that no root session holds again with its joined shutdown, and joins the
/// dormant trees' shutdowns already under way (spec 03 §14).
pub async fn shut_down_handed_off_trees() -> Result<(), TopologyShutdownError> {
    process_hub().shut_down_handed_off().await
}

async fn release_root(
    tree_id: &str,
    release: super::RootRelease,
) -> Result<(), TopologyShutdownError> {
    let runtime = process_hub()
        .release_root_lease(tree_id, release)
        .await
        .map_err(|error| TopologyShutdownError {
            tree_failure: Some(error.to_string()),
            ..TopologyShutdownError::default()
        })?;
    if let Some(runtime) = runtime {
        shutdown_runtime(runtime).await?;
    }
    Ok(())
}

/// Closes admission and aborts recovery before collecting runtime capabilities.
/// Unlike hub retirement, this neither settles providers nor saves tree rows.
pub async fn abandon_live_agents(tree_id: &str) -> Vec<Agent> {
    let Some(runtime) = lookup(tree_id) else {
        return Vec::new();
    };
    runtime.close_for_shutdown();
    for task in runtime.take_recoveries() {
        task.abort();
        let _ = task.await;
    }
    let live = runtime.live.lock().await;
    for (_, startup) in live.openings() {
        startup.request_cancel();
    }
    for (_, retirement) in live.releasings() {
        retirement.abort.abort();
    }
    live.residents()
        .filter_map(|(_, child)| child.agent())
        .chain(
            live.releasings()
                .filter_map(|(_, retirement)| retirement.agent.clone()),
        )
        .collect()
}

pub(super) async fn shutdown_runtime(
    runtime: Arc<ProductTopologyRuntime>,
) -> Result<(), TopologyShutdownError> {
    let mut failure = close_runtime_admission(&runtime).await;
    let tasks = runtime.driver.tasks();
    let waiters = Arc::clone(&runtime);
    let released_children = {
        let live = runtime.live.lock().await;
        live.residents().next().is_some() || live.releasings().next().is_some()
    };
    join_runtime_children(runtime, &mut failure).await;
    // Only a child this shutdown released has a turn waiter left to fold.
    if released_children {
        join_turn_waiters(&waiters).await;
    }
    // The tree's tasks end with the tree, never with one root's release: what
    // the bounded joins above left running is aborted and joined here.
    if !tasks.close(HOST_SHUTDOWN_DETACH_TIMEOUT).await {
        tracing::warn!(target: "plak.topology", remaining = tasks.len(),
            "tree tasks did not stop within their join bound");
    }
    if failure.tree_failure.is_none()
        && failure.child_failures.is_empty()
        && failure.cut_short.is_empty()
    {
        Ok(())
    } else {
        Err(failure)
    }
}

/// A released child's turn waiter folds its turn's terminal into the tree.
/// It gets one release allowance, so a shutdown's last tree saves do not
/// depend on whether it beat the end of custody.
async fn join_turn_waiters(runtime: &ProductTopologyRuntime) {
    let deadline = tokio::time::Instant::now() + HOST_SHUTDOWN_RELEASE_TIMEOUT;
    while runtime
        .driver
        .read(crate::orchestration::tree::ProductAgentTree::has_turn_waiters)
        .unwrap_or(false)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

async fn close_runtime_admission(runtime: &ProductTopologyRuntime) -> TopologyShutdownError {
    runtime.close_for_shutdown();
    // A `recover_node` run reopens child sessions; it ends (or is aborted)
    // before the drain, so no reopen outlives the leases this shutdown
    // releases.
    finish_recoveries(runtime).await;
    let mut failure = TopologyShutdownError::default();
    let driver = runtime.driver.clone();
    let observer = runtime.observer();
    let saved = runtime
        .driver()
        .write(move |tree| {
            tree.emit_shutdown_detaches(observer.as_ref());
            // Detaches are observations, not rows: nothing to publish unless the
            // tree moved since the store last acknowledged it.
            if tree.revision != tree.stored_revision
                && let Err(error) = driver.save_guarded(tree)
            {
                tracing::warn!(
                    target: "plak.topology",
                    tree_id = %tree.tree_id,
                    error = %error.message,
                    "tree was not persisted at hub shutdown"
                );
                return Err(error.message);
            }
            Ok(())
        })
        .await;
    match saved {
        Ok(Ok(())) => {}
        Ok(Err(message)) => failure.tree_failure = Some(message),
        Err(_) => failure.tree_failure = Some("topology tree lock is poisoned".into()),
    }
    failure
}

async fn finish_recoveries(runtime: &ProductTopologyRuntime) {
    let tasks = runtime.take_recoveries();
    if tasks.is_empty() {
        return;
    }
    let deadline = tokio::time::Instant::now() + HOST_SHUTDOWN_RELEASE_TIMEOUT;
    let mut aborted = Vec::new();
    for mut task in tasks {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if tokio::time::timeout(left, &mut task).await.is_err() {
            task.abort();
            aborted.push(task);
        }
    }
    for task in aborted {
        let _ = tokio::time::timeout(HOST_SHUTDOWN_DETACH_TIMEOUT, task).await;
    }
}

async fn join_runtime_children(
    runtime: Arc<ProductTopologyRuntime>,
    failure: &mut TopologyShutdownError,
) {
    // Every opening is cancelled first, so none becomes resident now; each
    // settles on its own task and is joined with its node's depth level.
    let mut settling = {
        let live = runtime.live.lock().await;
        live.openings()
            .map(|(id, startup)| {
                startup.request_cancel();
                let settled = startup.clone();
                Settling {
                    id: id.clone(),
                    task: runtime.driver.tasks().spawn(async move {
                        settled
                            .join_cancel()
                            .await
                            .map(|_| ())
                            .map_err(|error| error.to_string())
                    }),
                    startup: startup.clone(),
                    result: None,
                }
            })
            .collect::<Vec<_>>()
    };
    let (retirements, results) = retire_leaf_first(&runtime, &mut settling, failure).await;
    record_retirement_results(&runtime, failure, retirements, results).await;
    // A startup the bound left unsettled gets the detach allowance, as before
    // the join was leveled.
    let _ = tokio::time::timeout(
        HOST_SHUTDOWN_DETACH_TIMEOUT,
        futures_util::future::join_all(settling.iter_mut().map(Settling::join)),
    )
    .await;
    for settled in settling {
        let result = settled.result.unwrap_or_else(|| {
            settled.task.abort_handle().abort();
            Err("child startup settlement exceeded the shutdown bound".into())
        });
        if let Err(error) = result {
            record_retirement_fault(
                &runtime.driver,
                &settled.id,
                settled.startup.expected_attempt.as_ref(),
                RetirementFaultSource::Joiner,
                &error,
            )
            .await;
            failure.child_failures.push((settled.id, error));
        }
    }
}

/// One opening child's cancelled startup, settling on its own task.
struct Settling {
    id: String,
    startup: ChildStartup,
    task: crate::orchestration::task_set::TaskHandle<Result<(), String>>,
    result: Option<Result<(), String>>,
}

impl Settling {
    /// Waits for the settlement, once; a later call returns at once.
    async fn join(&mut self) {
        if self.result.is_none() {
            self.result = Some(
                (&mut self.task)
                    .await
                    .unwrap_or_else(|_| Err("child startup settlement task failed".into())),
            );
        }
    }
}

/// Retires the live descendants by depth, deepest first, under the one
/// shutdown bound (spec 03 section 14): a level starts once every node of the
/// level below has released and its turn waiter has folded, and every
/// cancelled startup of that level has settled, so no node retires while a
/// descendant of it still releases or opens. Siblings within a level retire
/// concurrently. Once the bound is spent, the remaining levels start at once
/// and are read without waiting, so they are reported cut short; their
/// startups are left to the caller's detach allowance.
async fn retire_leaf_first(
    runtime: &Arc<ProductTopologyRuntime>,
    settling: &mut [Settling],
    failure: &mut TopologyShutdownError,
) -> (
    Vec<(String, super::Retirement)>,
    Vec<Option<Result<(), String>>>,
) {
    let deadline = tokio::time::Instant::now() + HOST_SHUTDOWN_RELEASE_TIMEOUT;
    let ids = {
        let live = runtime.live.lock().await;
        live.residents()
            .map(|(id, _)| id.clone())
            .chain(live.releasings().map(|(id, _)| id.clone()))
            .collect::<Vec<_>>()
    };
    // A node the tree no longer names has no descendant to wait for.
    let depth = |id: &str| {
        runtime
            .driver
            .read(|tree| tree.node(id).map(|node| node.depth).ok())
            .ok()
            .flatten()
            .unwrap_or(u8::MAX)
    };
    let mut levels = std::collections::BTreeMap::<std::cmp::Reverse<u8>, Vec<String>>::new();
    for id in ids {
        levels
            .entry(std::cmp::Reverse(depth(&id)))
            .or_default()
            .push(id);
    }
    let opening_depths = settling
        .iter()
        .map(|settled| depth(&settled.id))
        .collect::<Vec<_>>();
    for depth in &opening_depths {
        levels.entry(std::cmp::Reverse(*depth)).or_default();
    }
    let mut retirements = Vec::new();
    let mut results = Vec::new();
    let mut in_time = true;
    for (std::cmp::Reverse(depth), ids) in levels {
        let opening = settling
            .iter_mut()
            .zip(&opening_depths)
            .filter(|(_, at)| **at == depth)
            .map(|(settled, _)| settled)
            .collect::<Vec<_>>();
        let level = {
            let mut live = runtime.live.lock().await;
            ids.iter()
                .filter_map(|id| {
                    live.start_retire(runtime.live.clone(), runtime.driver.clone(), id, None, true)
                        .map(|retirement| (id.clone(), retirement))
                })
                .collect::<Vec<_>>()
        };
        let joined = if in_time {
            tokio::time::timeout_at(deadline, async {
                let (joined, _) = futures_util::future::join(
                    futures_util::future::join_all(
                        level
                            .iter()
                            .map(|(_, retirement)| retirement.completion.clone()),
                    ),
                    futures_util::future::join_all(opening.into_iter().map(Settling::join)),
                )
                .await;
                level_waiters_folded(runtime, &level).await;
                joined
            })
            .await
            .ok()
        } else {
            None
        };
        if let Some(joined) = joined {
            results.extend(joined.into_iter().map(Some));
        } else {
            in_time = false;
            results.extend(level.iter().map(|(_, retirement)| {
                futures_util::FutureExt::now_or_never(retirement.completion.clone())
            }));
        }
        retirements.extend(level);
    }
    // Shutdown bounds the join, not owned release. Only explicit process-exit
    // abandonment may abort a retirement while it still owns runtime authority.
    if in_time
        && let Ok(Err(error)) =
            tokio::time::timeout_at(deadline, runtime.driver.join_retirement_tasks()).await
    {
        failure.tree_failure.get_or_insert(error);
    }
    (retirements, results)
}

/// Waits until no node of `level` has a turn waiter left to fold.
async fn level_waiters_folded(
    runtime: &ProductTopologyRuntime,
    level: &[(String, super::Retirement)],
) {
    while runtime
        .driver
        .read(|tree| level.iter().any(|(id, _)| tree.has_turn_waiter(id)))
        .unwrap_or(false)
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

/// A retirement that returned an error records its fault. One the shutdown's
/// bound cut short records nothing and is reported as cut short: the child's
/// turn is still its own, and its next owner reads it as that owner's loss,
/// or continues it once when a handoff was recorded (spec 03 section 14.1).
/// A retirement fault would end the node as recovery-required, which no loss
/// or handoff law reaches.
async fn record_retirement_results(
    runtime: &ProductTopologyRuntime,
    failure: &mut TopologyShutdownError,
    retirements: Vec<(String, super::Retirement)>,
    results: Vec<Option<Result<(), String>>>,
) {
    for ((agent_id, retirement), result) in retirements.into_iter().zip(results) {
        match result {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                record_retirement_fault(
                    &runtime.driver,
                    &agent_id,
                    retirement.expected_attempt.as_ref(),
                    RetirementFaultSource::Joiner,
                    &error,
                )
                .await;
                failure.child_failures.push((agent_id, error));
            }
            None => failure.cut_short.push(agent_id),
        }
    }
}
