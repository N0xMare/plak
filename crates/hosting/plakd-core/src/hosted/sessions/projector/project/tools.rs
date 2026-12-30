use super::{
    ActivityKind, ActivityState, CallRead, CallTarget, CallView, ProjectError, ResultRead, RowKey,
    ToolItem, TranscriptProjector, TranscriptRow, compose_counts_subject, projected_tool_subject,
    settle, tool_row,
};

impl TranscriptProjector<'_> {
    pub(super) fn hosted_result(&mut self, call_id: &str, result: &ResultRead) {
        let Some(call) = self.views.state.calls.get_mut(call_id) else {
            return;
        };
        if call.operated || call.settled {
            return;
        }
        call.settled = true;
        self.writes.calls.insert(call_id.to_owned());
        let key = call.key;
        let Some(TranscriptRow::Tool(mut tool)) = self.views.rows.get(&key).cloned() else {
            return;
        };
        settle(&mut tool, result);
        self.replace(key, TranscriptRow::Tool(tool));
    }

    pub(super) fn tool_result(
        &mut self,
        call: plakous::model::CallId,
        turn_id: Option<String>,
    ) -> Result<(), ProjectError> {
        let read = self.call_read(CallTarget::Call(call))?;
        let call_id = call.to_string();
        let CallRead::Tool {
            canonical,
            exposed,
            arguments,
            result,
        } = read
        else {
            return Ok(());
        };
        let key = self.call_key(&call_id, turn_id, true, || {
            tool_row(&call_id, canonical, exposed, arguments.as_deref())
        });
        self.count(&call_id);
        if result.is_some()
            && let Some(call) = self.views.state.calls.get_mut(&call_id)
        {
            if call.settled {
                self.resolved_calls.push(call_id.clone());
            }
            call.settled = true;
        }
        let Some(TranscriptRow::Tool(mut tool)) = self.views.rows.get(&key).cloned() else {
            return Ok(());
        };
        // The committed call block names the canonical tool and its
        // arguments; the effect's facts named only what the model called.
        if tool.name != *canonical {
            let fresh = tool_row(&call_id, canonical, exposed, arguments.as_deref());
            tool.name = fresh.name;
            tool.kind = fresh.kind;
            tool.exposed_name = fresh.exposed_name;
            tool.detail = tool.detail.or(fresh.detail);
            tool.wait = tool.wait.or(fresh.wait);
        }
        if tool.subject.is_none() {
            tool.subject = projected_tool_subject(canonical, arguments.as_deref());
        }
        if let Some(result) = result {
            settle(&mut tool, result);
        }
        if tool.kind == ActivityKind::Compose {
            tool.subject = Some(self.views.compose_subject(&call_id));
        }
        self.replace(key, TranscriptRow::Tool(tool));
        Ok(())
    }

    /// The key of the call's row, creating it at this record when no fact
    /// mentioned the call before. The model called it itself if it is `direct`.
    pub(super) fn call_key(
        &mut self,
        call_id: &str,
        turn_id: Option<String>,
        direct: bool,
        create: impl FnOnce() -> ToolItem,
    ) -> RowKey {
        if let Some(call) = self.views.state.calls.get(call_id) {
            return call.key;
        }
        // A later fact can mention a canonical call whose live bookkeeping
        // was already pruned. Its retained row still owns the key.
        let existing = self.views.rows.iter().find_map(|(key, row)| {
            row.as_tool()
                .filter(|tool| tool.call_id == call_id)
                .map(|tool| {
                    (
                        *key,
                        tool.started_at_ms.is_some()
                            || matches!(
                                tool.activity_state(),
                                ActivityState::Succeeded | ActivityState::Failed { .. }
                            ),
                    )
                })
        });
        let key = existing.map_or_else(|| self.next_key(), |(key, _)| key);
        let reply = self.reply(turn_id.as_deref()).filter(|_| direct);
        self.writes.calls.insert(call_id.to_owned());
        self.views.state.calls.insert(
            call_id.to_owned(),
            CallView {
                key,
                turn_id,
                counted: existing.is_some_and(|(_, counted)| counted),
                operated: false,
                settled: false,
            },
        );
        if existing.is_none() {
            self.replace(key, TranscriptRow::Tool(create()));
            self.name(key, reply);
        }
        key
    }

    pub(super) fn count(&mut self, call_id: &str) {
        self.writes.calls.insert(call_id.to_owned());
        if let Some(call) = self.views.state.calls.get_mut(call_id)
            && !call.counted
        {
            call.counted = true;
            self.views.state.counters.tool_calls += 1;
        }
    }
}

impl super::SessionViews {
    pub(super) fn compose_subject(&self, parent: &str) -> String {
        let mut count = 0;
        let mut failed = 0;
        for child in self.rows.values().filter_map(TranscriptRow::as_tool) {
            if child.parent_call_id.as_deref() == Some(parent) {
                count += 1;
                failed += usize::from(matches!(
                    child.activity_state(),
                    ActivityState::Failed { .. }
                ));
            }
        }
        compose_counts_subject(count, failed, self.state.truncated)
    }
}
