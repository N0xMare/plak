//! Submitted outputs are restored from operation rows, not the attempt view.

use serde::{Deserialize, Serialize};

use super::{AttemptId, OperationRecord, ProductAgentTree, TopologyError, TopologyErrorCode};

const SUBMITTED_KIND: &str = "submitted";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmittedIntent {
    attempt_id: AttemptId,
    decision: Decision,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Decision {
    Submitted { output_json: String },
}

impl ProductAgentTree {
    pub(super) fn record_submitted(
        &mut self,
        agent_id: &str,
        attempt_id: &AttemptId,
        output: &str,
    ) {
        let intent = SubmittedIntent {
            attempt_id: attempt_id.clone(),
            decision: Decision::Submitted {
                output_json: output.to_owned(),
            },
        };
        let Ok(request) = serde_json::to_string(&intent) else {
            return;
        };
        self.put_hosted_operation(OperationRecord::intent(
            format!("{SUBMITTED_KIND}:{attempt_id}"),
            agent_id,
            SUBMITTED_KIND,
            request,
        ));
    }
}

/// The attempt and exact output carried by a submitted intent, without folding views.
///
/// # Errors
/// Refuses a malformed submitted intent or one without an attempt identity.
pub fn submitted_output(
    operation: &OperationRecord,
) -> Result<Option<(AttemptId, String)>, TopologyError> {
    if operation.tool_name != SUBMITTED_KIND {
        return Ok(None);
    }
    let intent: SubmittedIntent =
        serde_json::from_str(&operation.canonical_request).map_err(|_| {
            TopologyError::new(
                TopologyErrorCode::OperationRecoveryRequired,
                "submitted intent is invalid",
            )
        })?;
    let Decision::Submitted { output_json } = intent.decision;
    Ok(Some((intent.attempt_id, output_json)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submitted_intent_keeps_its_stored_envelope_and_requires_an_attempt() {
        let stored =
            r#"{"attempt_id":"c1-a2","decision":{"Submitted":{"output_json":"{\"ok\":true}"}}}"#;
        let intent: SubmittedIntent = serde_json::from_str(stored).unwrap();
        assert_eq!(serde_json::to_string(&intent).unwrap(), stored);
        let mut row = OperationRecord::intent(
            "submitted:c1-a2".to_owned(),
            "c1",
            SUBMITTED_KIND,
            stored.to_owned(),
        );
        assert_eq!(
            submitted_output(&row).unwrap(),
            Some((AttemptId::new("c1", 2), r#"{"ok":true}"#.to_owned()))
        );
        row.canonical_request = stored.replace(r#""c1-a2""#, "null");
        assert_eq!(
            submitted_output(&row).unwrap_err().code,
            TopologyErrorCode::OperationRecoveryRequired
        );
    }
}
