//! The hosted half of what used to live in `runtime/settings.rs`: the resume
//! picker's projection and the idle-only refusal.
//!
//! Neither reads the product's configuration. `emit_resume_choices` turns
//! `SessionRecord`s the store already handed over into the protocol's own
//! `ResumeSessionEntry` rows, and `note_idle_only` is the loop's own refusal
//! vocabulary. Settings policy belongs to the product binary.

use crate::hosted::sessions::SessionRecord;
use crate::hosted::surface_protocol::ContentEvent;

use super::clear::exact_resume_target_matches;
use super::{HostConfig, MAX_RESUME_CHOICES, Sender};
use crate::hosted::sessions::{NoticeScope, TranscriptRow};

pub(super) fn emit_resume_choices<P: plakous_host_protocol::ProtocolExtension>(
    events: &Sender<P>,
    sessions: Vec<SessionRecord>,
    in_place: impl Fn(&SessionRecord) -> bool,
) {
    let sessions: Vec<_> = sessions
        .into_iter()
        .filter(|session| !session.archived)
        .collect();
    let total = sessions.len();
    let choices = sessions
        .into_iter()
        .take(MAX_RESUME_CHOICES)
        .map(|session| {
            let in_place = in_place(&session);
            plakous_host_protocol::views::ResumeSessionEntry {
                id: session.id,
                account: session.account,
                model: session.model,
                effort: session.effort,
                extra: session
                    .target_selection
                    .native_service_tier_label()
                    .map(str::to_owned),
                title: session
                    .title_override
                    .or(session.title)
                    .filter(|title| !title.trim().is_empty()),
                // The store bounds the projection; the picker clips it again to
                // the row it actually has.
                first_prompt: session.first_prompt,
                created_at_unix: session.created_at_unix,
                updated_at_unix: session.updated_at_unix,
                in_place,
            }
        })
        .collect();
    let _ = events.send(ContentEvent::ResumeSessions(choices));
    if total > MAX_RESUME_CHOICES {
        let _ = events.notice(TranscriptRow::info(NoticeScope::Session, format!(
            "the session list contains the {MAX_RESUME_CHOICES} most recent sessions in this workspace; any exact session ID can be opened"
        )).with_remedy(plakous_host_protocol::notice_remedy::NoticeRemedy::ResumeExactSession {}));
    }
}

pub(super) fn handle_resume_picker<P: plakous_host_protocol::ProtocolExtension>(
    config: &HostConfig<P>,
    events: &Sender<P>,
) {
    match config.store.list_for_workspace(&config.cwd) {
        Ok(sessions) => {
            emit_resume_choices(events, sessions, |candidate| {
                exact_resume_target_matches(&config.session, candidate, &config.model_id)
            });
        }
        Err(err) => {
            let _ = events.notice(TranscriptRow::info(
                NoticeScope::Session,
                format!("resume: {err}"),
            ));
        }
    }
}

/// Author an operator notice that an action requires idle state. This queues a
/// product notice intent; it neither interrupts a turn nor applies the action.
pub fn note_idle_only<P: plakous_host_protocol::ProtocolExtension>(
    events: &Sender<P>,
    action: &str,
) {
    let _ = events.notice(TranscriptRow::info(
        NoticeScope::Session,
        format!("{action}: available when idle (finish or interrupt the turn)"),
    ));
}
