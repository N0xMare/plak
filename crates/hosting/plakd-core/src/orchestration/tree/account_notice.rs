//! What the root is told with its first turn on another account.

const MARKER: &str = "\n\n[harness]\n<account_notice ";

/// The notice a moved root's first turn ends with, after its text and mail.
#[must_use]
pub fn account_notice(from: &str, to: &str) -> String {
    format!(
        "{MARKER}from=\"{from}\" to=\"{to}\">\n\
         The user moved this session from account {from} to {to}. You now run on {to}, and so do \
         the sub-agents of this provider you spawn from now on. A sub-agent spawned earlier keeps \
         the account it started with. One that is blocked on a usage limit of {from} stays \
         blocked: spawn a replacement if you still need its work.\n\
         </account_notice>"
    )
}

/// `text` without a trailing [`account_notice`]. Only a block that is exactly
/// what that writes, through to the end, counts.
#[must_use]
pub fn without_account_notice(mut text: String) -> String {
    if let Some(start) = notice_start(&text) {
        text.truncate(start);
    }
    text
}

fn notice_start(text: &str) -> Option<usize> {
    let start = text.rfind(MARKER)?;
    let (from, rest) = text[start + MARKER.len()..]
        .strip_prefix("from=\"")?
        .split_once("\" to=\"")?;
    let (to, _) = rest.split_once("\">")?;
    (text[start..] == account_notice(from, to)).then_some(start)
}
