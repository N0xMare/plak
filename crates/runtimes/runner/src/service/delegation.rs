//! Native authority remains local; retained job handles stay with their exact
//! original worker. Every remote CAS follows a synced, build-local intent.

use super::{RunnerService, answer_frame, lock, refused, retention};
use crate::protocol::retention::{self as wire, Answer};
use crate::protocol::{
    Bind, LineOwner, LineStatus, Refusal, Request, RequestClass, RunnerFrame, TransferOwner,
};
use plakous_tools::internal::runner::{RunnerVerb, operation_outcome_unknown};
use plakous_tools::{JobStatus, OperationContext};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::mpsc;

#[cfg(test)]
mod tests;

pub(super) fn scope(host: &str, instance: &str) -> Result<wire::Bind, String> {
    Ok(wire::Bind {
        version: wire::VERSION,
        host_id: retention::id(host).map_err(|_| "invalid host identity")?,
        host_instance: retention::id(instance).map_err(|_| "invalid host instance")?,
    })
}

fn call(origin: &wire::Origin, id: &str, request: wire::Request) -> Result<wire::Call, String> {
    Ok(wire::Call {
        id: retention::id(id).map_err(|_| "invalid control identity")?,
        instance: origin.instance.clone(),
        mutation: None,
        request,
    })
}

fn compatible(origin: &wire::Origin, protocol: u32) -> bool {
    crate::retention::NativeBuild::parse(origin.build.as_str())
        .is_some_and(|build| build.protocol == protocol)
}

impl RunnerService {
    pub(super) async fn delegate_line(
        &self,
        host: &str,
        instance: &str,
        transfer: &TransferOwner,
    ) -> Result<(), Box<RunnerFrame>> {
        let Some(context) = self.retention_context() else {
            return Ok(());
        };
        let refuse = |detail: String| {
            Box::new(RunnerFrame::TransferRefused {
                control_id: transfer.control_id.clone(),
                detail,
            })
        };
        let scope = scope(host, instance).map_err(refuse)?;
        let to = retention::owner(&transfer.to).map_err(|_| refuse("invalid owner".into()))?;
        let observed = context
            .registry
            .transfer_inventory(&scope, &context.origin, &transfer.to.line)
            .await
            .map_err(|error| refuse(format!("retained job inventory unavailable: {error}")))?;
        let existing = context.registry.entries(host, Some(&transfer.to.line));
        let protocol = self.hello().version.protocol;
        if observed
            .iter()
            .any(|line| !compatible(&line.origin, protocol) && !line.jobs.is_empty())
        {
            return Err(refuse(
                "settle jobs on the obsolete runner protocol with the source build".into(),
            ));
        }
        let mut intents = Vec::new();
        for inventory in observed
            .into_iter()
            .filter(|line| line.owner.line == to.line && compatible(&line.origin, protocol))
        {
            if inventory.origin == context.origin {
                continue;
            }
            if inventory.jobs.is_empty() && inventory.native_disabled {
                let from = existing
                    .iter()
                    .find(|entry| entry.inventory.origin == inventory.origin)
                    .map_or_else(|| inventory.owner.clone(), |entry| entry.to.clone());
                let intent = context
                    .registry
                    .intent(&scope, from, to.clone(), inventory)
                    .map_err(|error| refuse(error.to_string()))?;
                context
                    .registry
                    .update(
                        &scope,
                        &intent.inventory.origin,
                        &to,
                        Vec::new(),
                        intent.inventory.next_number,
                    )
                    .map_err(|error| refuse(error.to_string()))?;
                continue;
            }
            // A fully consumed original has no remaining authority or capacity
            // obligation. Its number floor stays in our own receipt.
            if existing.iter().any(|entry| {
                entry.confirmed
                    && entry.inventory.jobs.is_empty()
                    && entry.inventory.origin == inventory.origin
            }) {
                continue;
            }
            let saved = existing.iter().find(|entry| {
                entry.to == to
                    && entry.holder == instance
                    && entry.inventory.origin == inventory.origin
            });
            let from = saved.map_or_else(|| inventory.owner.clone(), |entry| entry.from.clone());
            let retry = existing.iter().find(|entry| {
                entry.inventory.origin == inventory.origin
                    && transfer
                        .from
                        .as_ref()
                        .is_some_and(|from| entry.permits_native_from(from))
                    && entry.permits_observed(&from)
                    && transfer
                        .to
                        .is_newer_than(&retention::native_owner(&entry.to))
            });
            if saved.is_none()
                && retry.is_none()
                && transfer.from.as_ref() != Some(&retention::native_owner(&from))
            {
                return Err(Box::new(RunnerFrame::StaleOwner {
                    request_id: None,
                    control_id: Some(transfer.control_id.clone()),
                    current: retention::native_owner(&from),
                }));
            }
            let intent = if let Some(previous) = retry {
                context
                    .registry
                    .retry_intent(&scope, &previous.to, from, to.clone(), inventory)
            } else {
                context.registry.intent(&scope, from, to.clone(), inventory)
            }
            .map_err(|error| refuse(format!("retention intent was not recorded: {error}")))?;
            intents.push(intent);
        }
        // All occupancy is durable before the first original worker changes
        // owner. A partial transfer can only recover its saved own tuple.
        self.account_retained();
        self.transfer_delegated(&context, &scope, &transfer.control_id, intents)
            .await
    }

    async fn transfer_delegated(
        &self,
        context: &retention::Context,
        scope: &wire::Bind,
        control_id: &str,
        intents: Vec<crate::retention::registry::Delegation>,
    ) -> Result<(), Box<RunnerFrame>> {
        let refuse = |detail: String| {
            Box::new(RunnerFrame::TransferRefused {
                control_id: control_id.into(),
                detail,
            })
        };
        for intent in intents {
            if intent.inventory.lost {
                context
                    .registry
                    .update(
                        scope,
                        &intent.inventory.origin,
                        &intent.to,
                        intent.inventory.jobs.clone(),
                        intent.inventory.next_number,
                    )
                    .map_err(|error| refuse(error.to_string()))?;
                continue;
            }
            let request = wire::Request::Transfer {
                from: intent.from,
                to: intent.to.clone(),
            };
            let request = call(&intent.inventory.origin, control_id, request).map_err(refuse)?;
            let (next_number, has_jobs) = match context
                .registry
                .call(scope, &intent.inventory.origin, &request)
                .await
            {
                Ok(Answer::Transferred {
                    next_number,
                    has_jobs,
                }) => (next_number, has_jobs),
                Err(error) if crate::retention::confirmed_loss(&error) => {
                    context
                        .registry
                        .lose(scope, &intent.inventory.origin, &intent.to)
                        .map_err(|error| refuse(error.to_string()))?;
                    continue;
                }
                answer => return Err(refuse(format!("retention transfer unresolved: {answer:?}"))),
            };
            // The accepted CAS itself proves the native ban. Persist that
            // witness before a separate inventory read can lose its reply.
            context
                .registry
                .update(
                    scope,
                    &intent.inventory.origin,
                    &intent.to,
                    if has_jobs {
                        intent.inventory.jobs.clone()
                    } else {
                        Vec::new()
                    },
                    next_number,
                )
                .map_err(|error| refuse(error.to_string()))?;
            if !has_jobs {
                continue;
            }
            self.refresh_retained(scope, &intent.inventory.origin, &intent.to)
                .await
                .map_err(|error| refuse(error.to_string()))?;
        }
        Ok(())
    }

    pub(super) fn account_retained(&self) {
        if let Some(context) = self.retention_context() {
            let mut previous = lock(&self.inner.retained_accounted);
            let tables = lock(&self.inner.tables);
            let current = context
                .registry
                .occupancy(|host, line| !tables.retention_only(host, line));
            for origin in previous
                .iter()
                .filter(|origin| !current.contains_key(*origin))
            {
                plakous_tools::internal::account_external_jobs(
                    &self.inner.capacity,
                    origin.clone(),
                    0,
                );
            }
            *previous = current
                .iter()
                .filter(|(_, count)| **count > 0)
                .map(|(origin, _)| origin.clone())
                .collect();
            for (origin, count) in current {
                plakous_tools::internal::account_external_jobs(&self.inner.capacity, origin, count);
            }
        }
    }

    pub(super) fn retention_maintenance(&self) -> tokio::task::JoinHandle<()> {
        let weak = std::sync::Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            let mut cursor = 0usize;
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Some(inner) = weak.upgrade() else { return };
                let service = RunnerService { inner };
                if service
                    .inner
                    .closing
                    .load(std::sync::atomic::Ordering::Acquire)
                {
                    return;
                }
                service.refresh_one_delegation(cursor).await;
                cursor = cursor.wrapping_add(1);
            }
        })
    }

    async fn refresh_one_delegation(&self, cursor: usize) {
        let Some(context) = self.retention_context() else {
            return;
        };
        let entries = context
            .registry
            .all_entries()
            .into_iter()
            .filter(|entry| {
                !entry.inventory.jobs.is_empty()
                    && !entry.inventory.lost
                    && !lock(&self.inner.tables).retention_only(&entry.host, entry.to.line.as_str())
            })
            .collect::<Vec<_>>();
        if entries.is_empty() {
            return;
        }
        let entry = &entries[cursor % entries.len()];
        let Ok(scope) = scope(&entry.host, &entry.holder) else {
            return;
        };
        if let Err(error) = self
            .refresh_retained(&scope, &entry.inventory.origin, &entry.to)
            .await
            && crate::retention::confirmed_loss(&error)
        {
            let _ = context
                .registry
                .lose(&scope, &entry.inventory.origin, &entry.to);
        }
        self.account_retained();
    }

    pub(super) async fn refresh_retained(
        &self,
        scope: &wire::Bind,
        origin: &wire::Origin,
        owner: &wire::Owner,
    ) -> std::io::Result<Vec<wire::Job>> {
        let context = self
            .retention_context()
            .ok_or_else(|| std::io::Error::other("retention registry is unavailable"))?;
        let mut jobs = Vec::new();
        let mut after = 0;
        let mut floor = 1;
        loop {
            let request = call(
                origin,
                "snapshot",
                wire::Request::JobsSnapshot {
                    owner: owner.clone(),
                    after,
                },
            )
            .map_err(std::io::Error::other)?;
            let Answer::Jobs {
                jobs: page,
                next,
                next_number,
                ..
            } = context.registry.call(scope, origin, &request).await?
            else {
                return Err(std::io::Error::other(
                    "original worker refused retained inventory",
                ));
            };
            jobs.extend(page);
            floor = floor.max(next_number);
            match next {
                Some(next) if next > after => after = next,
                Some(_) => return Err(std::io::Error::other("retained inventory did not advance")),
                None => break,
            }
        }
        context
            .registry
            .update(scope, origin, owner, jobs.clone(), floor)?;
        self.account_retained();
        Ok(context
            .registry
            .entries(scope.host_id.as_str(), Some(owner.line.as_str()))
            .into_iter()
            .find(|entry| entry.to == *owner && entry.inventory.origin == *origin)
            .map_or_else(Vec::new, |entry| entry.inventory.jobs))
    }

    pub(super) fn retained_number_floor(&self, host: &str, line: &str) -> u32 {
        self.retention_context().map_or(1, |context| {
            context
                .registry
                .entries(host, Some(line))
                .iter()
                .map(|entry| entry.inventory.next_number)
                .max()
                .unwrap_or(1)
        })
    }

    fn delegated_owner(&self, host: &str, instance: &str, owner: &LineOwner) -> bool {
        self.instance_authority(host, instance)
            && lock(&self.inner.tables).held_by(host, instance, owner)
    }
}

impl RunnerService {
    pub(super) fn receive_carry_lines(
        &self,
        bind: &Bind,
        request_id: String,
        sender: &mpsc::UnboundedSender<RunnerFrame>,
    ) {
        if bind.version.protocol != self.hello().version.protocol
            || self.retention_context().is_none()
        {
            let _ = sender.send(refused(
                Some(request_id),
                Refusal::Unsupported {
                    what: "carry inventory requires a bind to a retention-enabled daemon".into(),
                },
            ));
            return;
        }
        let service = self.clone();
        let host = bind.host_id.clone();
        let instance = bind.host_instance.clone();
        let sender = sender.clone();
        tokio::spawn(async move {
            let mut lines = service.lines(Some(&host)).await;
            let answer = match service
                .discover_retained_lines(&host, &instance, &mut lines)
                .await
            {
                Ok(()) => RunnerFrame::Lines { request_id, lines },
                Err(refusal) => refused(Some(request_id), refusal),
            };
            let _ = sender.send(answer);
        });
    }

    async fn discover_retained_lines(
        &self,
        host: &str,
        instance: &str,
        lines: &mut Vec<LineStatus>,
    ) -> Result<(), Refusal> {
        let Some(context) = self.retention_context() else {
            return Ok(());
        };
        let unavailable = || Refusal::Unsupported {
            what: "retained job inventory is unavailable; restore the original runner endpoint"
                .into(),
        };
        let scope = scope(host, instance).map_err(|_| unavailable())?;
        let retained = context
            .registry
            .discover(&scope, &context.origin)
            .await
            .map_err(|_| unavailable())?;
        // This is only a startup/recovery candidate, not native adoption or
        // proof of a terminal. The sweep must still acquire the head lease and
        // transfer before using its jobs.
        for row in retained.into_iter().filter(|row| {
            !row.jobs.is_empty() && compatible(&row.origin, self.hello().version.protocol)
        }) {
            let line = row.owner.line.as_str();
            if !lines.iter().any(|status| status.line == line) {
                lines.push(LineStatus {
                    host_id: host.into(),
                    line: line.into(),
                    owner: None,
                    adopted: false,
                    jobs: json!({"instance":self.hello().instance,"jobs":[]}),
                    foreground: false,
                });
            }
        }
        lines.sort_by(|left, right| left.line.cmp(&right.line));
        Ok(())
    }

    pub(super) fn delegated_line_inventory(&self, host: Option<&str>, lines: &mut Vec<LineStatus>) {
        let Some(context) = self.retention_context() else {
            return;
        };
        for entry in context
            .registry
            .all_entries()
            .into_iter()
            .filter(|entry| host.is_none_or(|host| entry.host == host))
        {
            let jobs: Vec<_> = entry
                .inventory
                .jobs
                .into_iter()
                .filter_map(|job| job_view(&job).ok())
                .collect();
            if jobs.is_empty() {
                continue;
            }
            let line = entry.to.line.as_str();
            if let Some(existing) = lines
                .iter_mut()
                .find(|row| row.host_id == entry.host && row.line == line)
            {
                if let Some(current) = existing.jobs.get_mut("jobs").and_then(Value::as_array_mut) {
                    for job in jobs {
                        if !current
                            .iter()
                            .any(|row| row["session_id"] == job["session_id"])
                        {
                            current.push(job);
                        }
                    }
                }
            } else {
                let owned = lock(&self.inner.tables).owner(&entry.host, line);
                lines.push(LineStatus {
                    host_id: entry.host,
                    line: line.into(),
                    adopted: owned.as_ref().is_some_and(|(_, adopted)| *adopted),
                    owner: owned.map(|(owner, _)| owner),
                    jobs: json!({"instance":self.hello().instance,"jobs":jobs}),
                    foreground: false,
                });
            }
        }
        lines
            .sort_by(|left, right| (&left.host_id, &left.line).cmp(&(&right.host_id, &right.line)));
    }
}

fn unknown(id: String, detail: impl Into<String>) -> Box<RunnerFrame> {
    Box::new(answer_frame(
        id,
        Err(operation_outcome_unknown(&detail.into())),
    ))
}

impl RunnerService {
    pub(super) fn relay_jobs(
        &self,
        host: &str,
        instance: &str,
        connection: u64,
        request: &Request,
        sender: &mpsc::UnboundedSender<RunnerFrame>,
    ) -> bool {
        let Some(owner) = &request.owner else {
            return false;
        };
        let Some(context) = self.retention_context() else {
            return false;
        };
        let entries = context.registry.entries(host, Some(&owner.line));
        if entries.is_empty() {
            return false;
        }
        let Some(verb) = RunnerVerb::parse(&request.operation.verb) else {
            return false;
        };
        let session = request
            .operation
            .payload
            .get("session")
            .and_then(Value::as_str);
        let remote_session = session.is_some_and(|session| {
            entries
                .iter()
                .any(|entry| entry.allocations.iter().any(|id| id.as_str() == session))
        });
        let aggregate = matches!(
            verb,
            RunnerVerb::JobsSnapshot
                | RunnerVerb::JobsWatch
                | RunnerVerb::JobsStop
                | RunnerVerb::JobsDisown
                | RunnerVerb::JobsAck
        );
        if !aggregate && !remote_session {
            return false;
        }
        let (host, instance, request, service, sender) = (
            host.to_owned(),
            instance.to_owned(),
            request.clone(),
            self.clone(),
            sender.clone(),
        );
        tokio::spawn(async move {
            let line = request
                .owner
                .as_ref()
                .map_or_default(|owner| owner.line.clone());
            let gate = service.inner.foreground.gate(&host, &line);
            let _guard = gate.lock().await;
            let Some(owner) = request.owner.as_ref() else {
                return;
            };
            if !service.delegated_owner(&host, &instance, owner) {
                let _ = sender.send(RunnerFrame::Refused {
                    request_id: Some(request.request_id),
                    refusal: Refusal::OwnerNotTransferred,
                });
                return;
            }
            let result = if verb == RunnerVerb::JobsWatch {
                Ok(service.relay_watch(&host, &instance, connection, owner.clone()))
            } else {
                service
                    .relay_job_call(&host, &instance, &request, verb)
                    .await
            };
            let frame = match result {
                Ok(payload) => answer_frame(request.request_id, Ok(payload)),
                Err(frame) => *frame,
            };
            let _ = sender.send(frame);
        });
        true
    }

    async fn retained_jobs(
        &self,
        host: &str,
        instance: &str,
        line: &str,
    ) -> Result<Vec<wire::Job>, String> {
        let context = self
            .retention_context()
            .ok_or("missing retention registry")?;
        let scope = scope(host, instance)?;
        let mut jobs = BTreeMap::new();
        for entry in context.registry.entries(host, Some(line)) {
            if entry.confirmed && entry.inventory.jobs.is_empty() {
                continue;
            }
            if entry.inventory.lost {
                for job in entry.inventory.jobs {
                    jobs.insert(job.session.clone(), job);
                }
                continue;
            }
            let current = match self
                .refresh_retained(&scope, &entry.inventory.origin, &entry.to)
                .await
            {
                Ok(jobs) => jobs,
                Err(error) if crate::retention::confirmed_loss(&error) => {
                    context
                        .registry
                        .lose(&scope, &entry.inventory.origin, &entry.to)
                        .map_err(|error| error.to_string())?;
                    context
                        .registry
                        .entries(host, Some(line))
                        .into_iter()
                        .find(|changed| changed.inventory.origin == entry.inventory.origin)
                        .map_or_else(Vec::new, |changed| changed.inventory.jobs)
                }
                // A temporary disconnected response is not a terminal fact.
                // Keep the last snapshot charged until the original responds
                // or its endpoint/instance is known lost.
                Err(_) => entry.inventory.jobs,
            };
            for job in current {
                jobs.insert(job.session.clone(), job);
            }
        }
        Ok(jobs.into_values().collect())
    }

    async fn relay_snapshot(
        &self,
        host: &str,
        instance: &str,
        line: &str,
    ) -> Result<Value, String> {
        let mut jobs = BTreeMap::new();
        let local = lock(&self.inner.lines)
            .get(&(host.into(), line.into()))
            .map(|(sessions, _)| sessions.clone());
        if let Some(sessions) = local {
            for job in sessions.jobs() {
                let terminal = sessions
                    .session_for_number(job.number)
                    .is_some_and(|id| sessions.joined_terminal_status(id).is_some());
                let job = retention::job(job, terminal).map_err(|_| "invalid local job")?;
                jobs.insert(job.session.clone(), job);
            }
        }
        for job in self.retained_jobs(host, instance, line).await? {
            jobs.insert(job.session.clone(), job);
        }
        let jobs = jobs
            .values()
            .map(job_view)
            .collect::<Result<Vec<_>, String>>()?;
        Ok(json!({"instance":self.hello().instance,"jobs":jobs}))
    }

    fn relay_watch(&self, host: &str, instance: &str, connection: u64, owner: LineOwner) -> Value {
        use std::sync::atomic::Ordering;
        let (reader, writer) = tokio::io::duplex(64 * 1024);
        let service = self.clone();
        let (host_owned, instance_owned) = (host.to_owned(), instance.to_owned());
        tokio::spawn(async move {
            service
                .relay_watch_pump(&host_owned, &instance_owned, &owner, writer)
                .await;
        });
        let stream = self.inner.next_stream.fetch_add(1, Ordering::Relaxed);
        self.carry(
            host,
            connection,
            stream,
            Box::pin(tokio::io::sink()),
            Box::pin(reader),
            None,
        );
        plakous_tools::internal::runner::service_spawned(stream)
    }

    pub(super) async fn relay_watch_pump(
        &self,
        host: &str,
        instance: &str,
        owner: &LineOwner,
        mut writer: tokio::io::DuplexStream,
    ) {
        let mut last = Vec::new();
        let mut closed = [0u8];
        loop {
            if !self.delegated_owner(host, instance, owner) {
                return;
            }
            let snapshot = tokio::select! {
                _ = writer.read(&mut closed) => return,
                snapshot = self.relay_snapshot(host, instance, &owner.line) => snapshot,
            };
            let Ok(snapshot) = snapshot else { return };
            let Ok(mut bytes) = serde_json::to_vec(&snapshot) else {
                return;
            };
            bytes.push(b'\n');
            if bytes != last {
                if writer.write_all(&bytes).await.is_err() {
                    return;
                }
                last = bytes;
            }
            tokio::select! {
                _ = writer.read(&mut closed) => return,
                () = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
    }

    async fn relay_job_call(
        &self,
        host: &str,
        instance: &str,
        request: &Request,
        verb: RunnerVerb,
    ) -> Result<Value, Box<RunnerFrame>> {
        let id = request.request_id.clone();
        let owner = request
            .owner
            .as_ref()
            .ok_or_else(|| unknown(id.clone(), "missing owner"))?;
        if verb == RunnerVerb::JobsSnapshot {
            return self
                .relay_snapshot(host, instance, &owner.line)
                .await
                .map_err(|error| unknown(id, error));
        }
        self.relay_control(host, instance, request, verb).await
    }

    async fn local_job_call(
        &self,
        host: &str,
        instance: &str,
        request: &Request,
        verb: RunnerVerb,
        payload: Value,
    ) -> Result<Value, Box<RunnerFrame>> {
        let mut local = request.clone();
        local.operation.payload = payload.clone();
        let key =
            match lock(&self.inner.tables).admit(host, instance, &local, std::time::Instant::now())
            {
                crate::state::Admission::Answer(frame) => {
                    return match frame {
                        RunnerFrame::Result { payload, .. } => Ok(payload),
                        other => Err(Box::new(other)),
                    };
                }
                crate::state::Admission::Run(key) => key,
            };
        let owner = request
            .owner
            .as_ref()
            .ok_or_else(|| unknown(request.request_id.clone(), "missing owner"))?;
        let result = self
            .sessions(
                host,
                &owner.line,
                verb,
                payload,
                OperationContext::new(plakous_model::CancellationToken::new()),
            )
            .await;
        let frame = answer_frame(request.request_id.clone(), result);
        let frame = if let Some(key) = key {
            lock(&self.inner.tables)
                .answer(host, &key, frame, std::time::Instant::now())
                .0
        } else {
            frame
        };
        match frame {
            RunnerFrame::Result { payload, .. } => Ok(payload),
            other => Err(Box::new(other)),
        }
    }
}

fn job_view(job: &wire::Job) -> Result<Value, String> {
    let started = plakous_model::Timestamp::new(
        job.started_at_ms / 1000,
        u32::try_from(job.started_at_ms % 1000).unwrap_or(0) * 1_000_000,
    )
    .map_err(|_| "invalid job start")?;
    Ok(
        json!({"number":job.number,"command":job.command,"started_at":started,"owner":job.attribution,"elapsed_ms":job.elapsed_ms,"status":job.status,"output":job.output,"session_id":job.session,"owner_generation":job.owner_generation}),
    )
}

fn mutation(request: &Request) -> Result<wire::Mutation, Box<RunnerFrame>> {
    let key = match &request.class {
        RequestClass::OwnerControl { control_id } => wire::Key::Control {
            control_id: retention::id(control_id.clone())
                .map_err(|_| unknown(request.request_id.clone(), "invalid control id"))?,
        },
        RequestClass::EffectCall {
            call_id,
            attempt_id,
        } => wire::Key::Effect {
            call_id: retention::id(call_id.clone())
                .map_err(|_| unknown(request.request_id.clone(), "invalid call id"))?,
            attempt_id: retention::id(attempt_id.clone())
                .map_err(|_| unknown(request.request_id.clone(), "invalid attempt id"))?,
        },
        _ => {
            return Err(unknown(
                request.request_id.clone(),
                "job control requires a stable control key",
            ));
        }
    };
    Ok(wire::Mutation {
        key,
        digest: retention::id(request.digest.clone())
            .map_err(|_| unknown(request.request_id.clone(), "invalid operation digest"))?,
        replay: request.replay,
        age_ms: request.age_ms,
    })
}

impl RunnerService {
    async fn relay_control(
        &self,
        host: &str,
        instance: &str,
        request: &Request,
        verb: RunnerVerb,
    ) -> Result<Value, Box<RunnerFrame>> {
        let fail = |detail: &str| unknown(request.request_id.clone(), detail);
        let context = self
            .retention_context()
            .ok_or_else(|| fail("missing retention registry"))?;
        let owner = request
            .owner
            .as_ref()
            .ok_or_else(|| fail("missing owner"))?;
        let scope = scope(host, instance).map_err(|error| fail(&error))?;
        let selected = retention::owner(owner).map_err(|_| fail("invalid owner"))?;
        let payload = &request.operation.payload;
        let session = payload.get("session").and_then(Value::as_str);
        let (numbers, local_numbers) = self
            .relay_ack_numbers(host, instance, request, verb)
            .await?;
        let entries = context.registry.entries(host, Some(&owner.line));
        let mut response = Value::Null;
        let aggregate =
            session.is_none() && matches!(verb, RunnerVerb::JobsStop | RunnerVerb::JobsDisown);
        let mut uncertain = None;
        for entry in &entries {
            let selected_session = session
                .and_then(|session| entry.allocations.iter().find(|id| id.as_str() == session));
            if session.is_some() && selected_session.is_none() {
                continue;
            }
            if entry.confirmed
                && entry.inventory.jobs.is_empty()
                && session.is_none()
                && !request.replay
            {
                continue;
            }
            if entry.inventory.lost {
                if verb == RunnerVerb::JobsAck {
                    context
                        .registry
                        .consume_lost(&scope, &entry.inventory.origin, &selected, &numbers)
                        .map_err(|error| fail(&error.to_string()))?;
                    self.account_retained();
                    continue;
                }
                let error = fail(
                    "original worker was lost; no PID adoption or replacement control is permitted",
                );
                if aggregate {
                    uncertain = Some(error);
                    continue;
                }
                return Err(error);
            }
            let remote = remote_request(
                verb,
                &selected,
                request,
                selected_session,
                &entry.inventory.jobs,
                &numbers,
                &entry.inventory.origin,
            )?;
            let mut failed = false;
            for part in acknowledgement_parts(remote) {
                let result = self
                    .relay_part(&scope, &entry.inventory.origin, request, &part)
                    .await;
                match result {
                    Ok(value) => response = value,
                    Err(error) if aggregate => {
                        uncertain = Some(error);
                        failed = true;
                        break;
                    }
                    Err(error) => return Err(error),
                }
            }
            if !failed && verb != RunnerVerb::ProcessPoll {
                // A later observation failure cannot erase a proven control
                // result. Read-only maintenance refreshes the cached inventory.
                let _ = self
                    .refresh_retained(&scope, &entry.inventory.origin, &selected)
                    .await;
            }
        }
        if session.is_none() {
            match self
                .relay_local_part(host, instance, request, verb, local_numbers)
                .await
            {
                Err(error) if aggregate => uncertain = Some(error),
                Err(error) => return Err(error),
                Ok(()) => {}
            }
        }
        match uncertain {
            Some(error) => Err(error),
            None => Ok(response),
        }
    }

    async fn relay_local_part(
        &self,
        host: &str,
        instance: &str,
        request: &Request,
        verb: RunnerVerb,
        numbers: Vec<u32>,
    ) -> Result<(), Box<RunnerFrame>> {
        if verb == RunnerVerb::JobsAck && numbers.is_empty() {
            return Ok(());
        }
        let payload = if verb == RunnerVerb::JobsAck {
            json!({"numbers":numbers})
        } else {
            request.operation.payload.clone()
        };
        // Every worker retains the same key separately. Replay never dispatches
        // an unseen local control after a receiver crash.
        self.local_job_call(host, instance, request, verb, payload)
            .await?;
        Ok(())
    }

    async fn relay_part(
        &self,
        scope: &wire::Bind,
        origin: &wire::Origin,
        request: &Request,
        part: &wire::Call,
    ) -> Result<Value, Box<RunnerFrame>> {
        let fail = |detail| unknown(request.request_id.clone(), detail);
        let context = self
            .retention_context()
            .ok_or_else(|| fail("missing retention registry".to_owned()))?;
        if part.mutation.is_some() {
            let owner = request
                .owner
                .as_ref()
                .ok_or_else(|| fail("missing owner".into()))?;
            let owner = retention::owner(owner).map_err(|_| fail("invalid owner".into()))?;
            context
                .registry
                .control_receipt(
                    scope,
                    origin,
                    &owner,
                    &part.id,
                    crate::retention::registry::ControlReceipt::Sent,
                )
                .map_err(|error| fail(error.to_string()))?;
        }
        let answer = context
            .registry
            .call(scope, origin, part)
            .await
            .map_err(|error| {
                fail(format!(
                    "original worker unavailable; dispatched control may have taken effect: {error}"
                ))
            })?;
        let response = native_answer(request, answer)?;
        if let wire::Request::Ack {
            owner, sessions, ..
        } = &part.request
        {
            context
                .registry
                .acknowledged(scope, origin, owner, sessions)
                .map_err(|error| fail(error.to_string()))?;
            self.account_retained();
        }
        Ok(response)
    }

    pub(super) fn relay_acknowledgement(&self, host: &str, instance: &str, request_id: &str) {
        let Some(context) = self.retention_context() else {
            return;
        };
        let Ok(scope) = scope(host, instance) else {
            return;
        };
        let (host, instance, request_id) =
            (host.to_owned(), instance.to_owned(), request_id.to_owned());
        tokio::spawn(async move {
            for entry in context
                .registry
                .control_targets(&host, &instance, &request_id)
            {
                let request = wire::Request::Ack {
                    owner: entry.to.clone(),
                    sessions: Vec::new(),
                    controls: match retention::id(request_id.clone()) {
                        Ok(id) => vec![id],
                        Err(_) => return,
                    },
                };
                let Ok(call) = call(&entry.inventory.origin, &request_id, request) else {
                    continue;
                };
                // Acknowledgement has no effect to replay; failure leaves the
                // original receipt retained for explicit same-key recovery.
                if matches!(
                    context
                        .registry
                        .call(&scope, &entry.inventory.origin, &call)
                        .await,
                    Ok(Answer::Ok {})
                ) {
                    let _ = context.registry.control_receipt(
                        &scope,
                        &entry.inventory.origin,
                        &entry.to,
                        &call.id,
                        crate::retention::registry::ControlReceipt::Acknowledged,
                    );
                }
            }
        });
    }
}

fn acknowledgement_parts(call: wire::Call) -> Vec<wire::Call> {
    let wire::Request::Ack {
        owner,
        sessions,
        controls,
    } = &call.request
    else {
        return vec![call];
    };
    if sessions.len() <= wire::PAGE_SIZE {
        return vec![call];
    }
    sessions
        .chunks(wire::PAGE_SIZE)
        .map(|sessions| wire::Call {
            request: wire::Request::Ack {
                owner: owner.clone(),
                sessions: sessions.to_vec(),
                controls: controls.clone(),
            },
            ..call.clone()
        })
        .collect()
}

fn native_answer(request: &Request, answer: Answer) -> Result<Value, Box<RunnerFrame>> {
    let id = request.request_id.clone();
    match answer {
        Answer::Ok {} => Ok(Value::Null),
        Answer::Stopped { status } => {
            serde_json::to_value(status).map_err(|_| unknown(id, "invalid retained stop outcome"))
        }
        Answer::Output {
            mut records,
            mut next_cursor,
            mut more_output,
            skipped_bytes,
            status,
        } => {
            if let Some(limit) = request
                .operation
                .payload
                .get("max_records")
                .and_then(Value::as_u64)
                .and_then(|limit| usize::try_from(limit).ok())
                && records.len() > limit
                && limit > 0
            {
                next_cursor = records[limit].cursor;
                records.truncate(limit);
                more_output = true;
            }
            Ok(
                json!({"records":records,"next_cursor":next_cursor,"more_output":more_output,"skipped_bytes":skipped_bytes,"status":status}),
            )
        }
        Answer::Refused {
            reason: wire::Refusal::NotSeen,
        } => Err(Box::new(RunnerFrame::NotSeen { request_id: id })),
        Answer::Refused {
            reason: wire::Refusal::Spent,
        } => Err(Box::new(RunnerFrame::Spent { request_id: id })),
        Answer::Refused {
            reason: wire::Refusal::ConflictingControl,
        } => Err(Box::new(RunnerFrame::StaleRequest { request_id: id })),
        Answer::Refused {
            reason: wire::Refusal::StaleOwner,
        } => Err(Box::new(RunnerFrame::Refused {
            request_id: Some(id),
            refusal: Refusal::OwnerNotTransferred,
        })),
        other => Err(unknown(
            id,
            format!("original worker did not prove a job outcome: {other:?}"),
        )),
    }
}

impl RunnerService {
    async fn relay_ack_numbers(
        &self,
        host: &str,
        instance: &str,
        request: &Request,
        verb: RunnerVerb,
    ) -> Result<(Vec<u32>, Vec<u32>), Box<RunnerFrame>> {
        if verb != RunnerVerb::JobsAck {
            return Ok((Vec::new(), Vec::new()));
        }
        let fail = || unknown(request.request_id.clone(), "invalid job acknowledgement");
        let numbers: Vec<u32> = serde_json::from_value(
            request
                .operation
                .payload
                .get("numbers")
                .cloned()
                .ok_or_else(fail)?,
        )
        .map_err(|_| fail())?;
        let owner = request.owner.as_ref().ok_or_else(fail)?;
        let local = self
            .local_ack_numbers(host, instance, &owner.line, &numbers, &request.request_id)
            .await?;
        Ok((numbers, local))
    }

    async fn local_ack_numbers(
        &self,
        host: &str,
        instance: &str,
        line: &str,
        numbers: &[u32],
        id: &str,
    ) -> Result<Vec<u32>, Box<RunnerFrame>> {
        let invalid = || {
            Box::new(refused(
                Some(id.into()),
                Refusal::Malformed {
                    detail: "job acknowledgement needs distinct terminal numbers, at most 128"
                        .into(),
                },
            ))
        };
        if numbers.is_empty() || numbers.len() > 128 || numbers.contains(&0) {
            return Err(invalid());
        }
        let unique = numbers.iter().collect::<std::collections::BTreeSet<_>>();
        if unique.len() != numbers.len() {
            return Err(invalid());
        }
        let jobs = self
            .retained_jobs(host, instance, line)
            .await
            .map_err(|error| unknown(id.into(), error))?;
        if jobs
            .iter()
            .any(|job| numbers.contains(&job.number) && !job.terminal)
        {
            return Err(invalid());
        }
        let local = lock(&self.inner.lines)
            .get(&(host.into(), line.into()))
            .map(|(sessions, _)| sessions.clone());
        if local.is_some_and(|sessions| {
            sessions.jobs().iter().any(|job| {
                numbers.contains(&job.number)
                    && matches!(job.status, JobStatus::Running | JobStatus::OutcomeUnknown)
            })
        }) {
            return Err(invalid());
        }
        Ok(numbers
            .iter()
            .copied()
            .filter(|number| !jobs.iter().any(|job| job.number == *number))
            .collect())
    }
}

fn remote_request(
    verb: RunnerVerb,
    owner: &wire::Owner,
    request: &Request,
    session: Option<&wire::Id>,
    jobs: &[wire::Job],
    numbers: &[u32],
    origin: &wire::Origin,
) -> Result<wire::Call, Box<RunnerFrame>> {
    let payload = &request.operation.payload;
    let id = request.request_id.as_str();
    let fail = |detail: &str| unknown(id.into(), detail);
    let remote = match verb {
        RunnerVerb::ProcessPoll => wire::Request::Poll {
            owner: owner.clone(),
            session: session.ok_or_else(|| fail("unknown job"))?.clone(),
            cursor: payload
                .get("cursor")
                .and_then(Value::as_u64)
                .ok_or_else(|| fail("invalid cursor"))?,
            max_bytes: payload
                .get("max_bytes")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .ok_or_else(|| fail("invalid byte bound"))?
                .min(wire::MAX_BYTES),
            wait_ms: payload
                .get("wait_ms")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .min(1000),
        },
        RunnerVerb::ProcessWrite => wire::Request::Write {
            owner: owner.clone(),
            session: session.ok_or_else(|| fail("unknown job"))?.clone(),
            bytes: payload
                .get("bytes")
                .and_then(Value::as_str)
                .ok_or_else(|| fail("invalid bytes"))?
                .into(),
            close: payload
                .get("close")
                .and_then(Value::as_bool)
                .ok_or_else(|| fail("invalid close"))?,
        },
        RunnerVerb::ProcessStop | RunnerVerb::JobsStop => wire::Request::Stop {
            owner: owner.clone(),
            session: session.cloned(),
            reason: serde_json::from_value(
                payload
                    .get("reason")
                    .cloned()
                    .ok_or_else(|| fail("missing stop reason"))?,
            )
            .map_err(|_| fail("invalid stop reason"))?,
            grace_ms: payload
                .get("grace_ms")
                .and_then(Value::as_u64)
                .ok_or_else(|| fail("invalid grace"))?,
        },
        RunnerVerb::JobsDisown => wire::Request::Disown {
            owner: owner.clone(),
        },
        RunnerVerb::JobsAck => wire::Request::Ack {
            owner: owner.clone(),
            sessions: jobs
                .iter()
                .filter(|job| numbers.contains(&job.number))
                .map(|job| job.session.clone())
                .collect(),
            controls: Vec::new(),
        },
        _ => return Err(fail("retained job operation is unsupported")),
    };
    let mut call = call(origin, id, remote).map_err(|error| fail(&error))?;
    if matches!(
        verb,
        RunnerVerb::ProcessWrite
            | RunnerVerb::ProcessStop
            | RunnerVerb::JobsStop
            | RunnerVerb::JobsDisown
    ) {
        call.mutation = Some(mutation(request)?);
    }
    Ok(call)
}
