//! Model-visible topology error messages returned in tool failure JSON.

const MAX_FAILURE_MESSAGE_BYTES: usize = 512;

fn truncate_message(message: String) -> String {
    if message.len() <= MAX_FAILURE_MESSAGE_BYTES {
        return message;
    }
    message
        .chars()
        .take(MAX_FAILURE_MESSAGE_BYTES)
        .collect::<String>()
}

/// A `submit_result` that does not match the child's schema, as the
/// submitting model is told.
#[must_use]
pub fn topology_output_schema_mismatch_message(detail: &str) -> String {
    truncate_message(format!(
        "the result does not match your output schema: {detail}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_schema_mismatch_names_the_failing_rule_within_its_bound() {
        let output = topology_output_schema_mismatch_message("required property 'ok' is missing");
        assert!(output.contains("output schema") && output.contains("'ok'"));
        let long = topology_output_schema_mismatch_message(&"x".repeat(4096));
        assert!(long.len() <= MAX_FAILURE_MESSAGE_BYTES);
    }
}
