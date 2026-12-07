use super::{CheckKind, DoctorCheck, Severity};

/// Code Mode evaluators are linked into this binary, so the row only names them.
pub(super) fn composition_check() -> DoctorCheck {
    DoctorCheck::new(
        CheckKind::CompositionHost,
        "composition",
        Severity::Ok,
        "included",
        "in-process djs (JavaScript) and micro-monty (Python) evaluators",
        None,
    )
}
