use plakous_hosted::sessions::TranscriptRow;
use plakous_offline_crash_harness::commit_trace;

pub(crate) fn notice_trace_label(row: &TranscriptRow) -> Option<&'static str> {
    let TranscriptRow::Notice(notice) = row else {
        return None;
    };
    match notice.text.as_str() {
        "stopped: the session's work ended, and nothing continues it until it is prompted again" => {
            Some("stop_notice")
        }
        "auto-continue paused until the next prompt" => Some("wake_pause_notice"),
        _ => None,
    }
}

pub(crate) fn commit_session(
    transaction: rusqlite::Transaction<'_>,
    notice_label: Option<&'static str>,
) -> rusqlite::Result<()> {
    // Name the write, not the notice content or session. A transaction that
    // matched a previously committed notice never reaches this with the label.
    let traced_notice =
        notice_label.filter(|_| super::hook_environment(commit_trace::TRACE_ENV).is_some());
    let _label = traced_notice.map(commit_trace::label);
    transaction.commit()?;
    if let Some(label) = traced_notice {
        // The WAL callback synced the indexed row before commit returned.
        eprintln!("commit-trace: {label}");
    }
    Ok(())
}
