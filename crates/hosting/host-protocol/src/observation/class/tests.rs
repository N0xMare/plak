use super::{Delivery, ObservationClass};
use crate::observation::SessionObservation;

/// The observation's wire v2 `kind` tag.
fn kind(observation: &SessionObservation) -> String {
    serde_json::to_value(observation).unwrap()["kind"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn class_name(class: ObservationClass) -> &'static str {
    match class {
        ObservationClass::State => "state",
        ObservationClass::Event(Delivery::Required) => "required",
        ObservationClass::Event(Delivery::Droppable) => "droppable",
        ObservationClass::Addressed => "addressed",
    }
}

/// The classes of the plain-valued variants, by their content-free kind.
#[test]
fn plain_observations_take_their_pinned_class() {
    let table: Vec<String> = crate::observation::class_samples()
        .iter()
        .map(|observation| format!("{} {}", kind(observation), class_name(observation.class())))
        .collect();
    assert_eq!(
        table,
        [
            "job_started required",
            "job_promoted required",
            "activity state",
            "agent_attached state",
            "set_busy state",
            "prompt_history_snapshot state",
            "prompt_correlation_reset addressed",
            "intent_started addressed",
            "draft_accepted addressed",
            "draft_rejected addressed",
            "draft_restored addressed",
            "user_message droppable",
            "assistant_delta droppable",
            "assistant_done droppable",
            "model_refusal required",
            "clear_view required",
            "reasoning_delta droppable",
            "reasoning_sealed droppable",
            "approval_required required",
            "approval_resolved required",
            "steer_ack addressed",
            "reattach_ready state",
            "session_opening state",
            "model_request_started droppable",
            "model_request_queued droppable",
            "credential_wait required",
            "session_opened state",
            "topology_navigator_unavailable addressed",
            "pending_continuation state",
            "last_user_prompt_at state",
            "processes state",
        ]
    );
}
