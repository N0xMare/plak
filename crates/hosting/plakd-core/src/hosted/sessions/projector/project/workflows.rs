use super::{
    FeedWorkflowKind, FeedWorkflowOutcome, NoticeScope, RowKey, TranscriptProjector, TranscriptRow,
    WorkflowCompletion, WorkflowSettlement, compact_pass_label, compact_terminal_subject, tool_row,
    workflow_hex,
};

impl TranscriptProjector<'_> {
    fn compact_row(&mut self, workflow_id: &[u8]) -> RowKey {
        let hex = workflow_hex(workflow_id);
        if let Some(key) = self.views.state.compactions.get(&hex) {
            return *key;
        }
        let key = self.next_key();
        self.views.state.compactions.insert(hex, key);
        let mut tool = tool_row(
            &super::compaction_call_id(workflow_id),
            "compact",
            "compact",
            None,
        );
        tool.started_at_ms = Some(self.committed_at());
        self.replace(key, TranscriptRow::Tool(tool));
        key
    }

    pub(super) fn workflow_admitted(
        &mut self,
        workflow_id: &[u8],
        operation_id: Option<&String>,
        kind: FeedWorkflowKind,
    ) {
        let hex = workflow_hex(workflow_id);
        let key = operation_id.cloned().unwrap_or_else(|| hex.clone());
        self.views
            .state
            .workflows
            .entry(key)
            .or_insert(WorkflowCompletion {
                admitted_at: None,
                settled: None,
            })
            .admitted_at = Some(self.seq());
        if matches!(kind, FeedWorkflowKind::Compact { .. }) {
            self.compact_row(workflow_id);
        }
    }

    pub(super) fn workflow_settled(
        &mut self,
        workflow_id: &[u8],
        operation_id: Option<&str>,
        kind: FeedWorkflowKind,
        outcome: FeedWorkflowOutcome,
    ) {
        let hex = workflow_hex(workflow_id);
        let settlement = match outcome {
            FeedWorkflowOutcome::Compacted {
                tokens_before,
                tokens_after,
                ..
            } => WorkflowSettlement::Compacted {
                tokens_before,
                tokens_after,
            },
            FeedWorkflowOutcome::NoEligibleRange => WorkflowSettlement::NoEligibleRange,
            FeedWorkflowOutcome::Abandoned { .. } => WorkflowSettlement::Abandoned,
            _ => WorkflowSettlement::Failed,
        };
        let key = operation_id.map_or_else(|| hex.clone(), str::to_owned);
        self.views
            .state
            .workflows
            .entry(key)
            .or_insert(WorkflowCompletion {
                admitted_at: None,
                settled: None,
            })
            .settled = Some(settlement.clone());
        if !matches!(kind, FeedWorkflowKind::Compact { .. }) {
            return;
        }
        let row_key = self.compact_row(workflow_id);
        let committed_at = self.committed_at();
        if let Some(TranscriptRow::Tool(mut tool)) = self.views.rows.get(&row_key).cloned() {
            tool.finished_at_ms = Some(committed_at);
            match outcome {
                FeedWorkflowOutcome::Compacted {
                    pass,
                    selected_segments,
                    tokens_before,
                    tokens_after,
                    ..
                } => {
                    "succeeded".clone_into(&mut tool.state);
                    tool.subject = Some(compact_terminal_subject(tokens_before, tokens_after));
                    tool.detail = Some(format!(
                        "{} pass · {selected_segments} segments",
                        compact_pass_label(pass)
                    ));
                }
                FeedWorkflowOutcome::NoEligibleRange => "succeeded".clone_into(&mut tool.state),
                FeedWorkflowOutcome::Abandoned { .. } => "interrupted".clone_into(&mut tool.state),
                _ => "failed".clone_into(&mut tool.state),
            }
            self.replace(row_key, TranscriptRow::Tool(tool));
        }
        match outcome {
            FeedWorkflowOutcome::Compacted { .. } => self.views.state.counters.compactions += 1,
            FeedWorkflowOutcome::NoEligibleRange => self.push(TranscriptRow::info(
                NoticeScope::Compaction,
                crate::hosted::projection_text::COMPACT_NO_ELIGIBLE_RANGE_DETAIL,
            )),
            FeedWorkflowOutcome::Abandoned { summary_unsent } => {
                self.push(TranscriptRow::warning(
                    NoticeScope::Recovery,
                    if summary_unsent {
                        crate::hosted::projection_text::COMPACT_ABANDONED_UNSENT_NOTE
                    } else {
                        crate::hosted::projection_text::COMPACT_ABANDONED_BILLED_NOTE
                    },
                ));
            }
            _ => self.push(TranscriptRow::warning(
                NoticeScope::Compaction,
                crate::hosted::projection_text::COMPACT_FAILED_DETAIL,
            )),
        }
    }
}
