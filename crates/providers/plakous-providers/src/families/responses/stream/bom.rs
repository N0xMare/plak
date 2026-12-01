//! Leading UTF-8 BOM stripping for dialects with [`BomPolicy::Strip`].

use std::borrow::Cow;

use crate::families::responses::dialect::{BomPolicy, UTF8_BOM};

/// Mutable lead buffer used only while a dialect may still strip a BOM.
///
/// `None` means BOM handling is finished or disabled. `Some(bytes)` holds the
/// incomplete prefix of the stream while deciding whether a BOM is present.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(in crate::families::responses) struct BomLead {
    inner: Option<Vec<u8>>,
}

impl BomLead {
    /// Creates a lead buffer for the dialect BOM policy.
    #[must_use]
    pub(in crate::families::responses) const fn for_policy(policy: BomPolicy) -> Self {
        match policy {
            BomPolicy::Strip => Self {
                inner: Some(Vec::new()),
            },
            BomPolicy::Ignore => Self { inner: None },
        }
    }

    /// Returns whether unfinished BOM-prefix bytes remain at EOF.
    #[must_use]
    pub(in crate::families::responses) fn has_pending_bytes(&self) -> bool {
        self.inner.as_ref().is_some_and(|lead| !lead.is_empty())
    }

    /// Strips an optional UTF-8 BOM from the first stream bytes.
    ///
    /// Returns `None` while the lead is still an incomplete BOM prefix and the
    /// decoder must wait for more input before framing begins.
    /// Once the lead is resolved the chunk is borrowed, not copied.
    pub(in crate::families::responses) fn take_bytes_after_bom<'a>(
        &mut self,
        chunk: &'a [u8],
    ) -> Option<Cow<'a, [u8]>> {
        let Some(lead) = self.inner.as_mut() else {
            return Some(Cow::Borrowed(chunk));
        };
        lead.extend_from_slice(chunk);
        if lead.is_empty() {
            return None;
        }
        let compared = lead.len().min(UTF8_BOM.len());
        if lead[..compared] == UTF8_BOM[..compared] {
            if lead.len() < UTF8_BOM.len() {
                return None;
            }
            lead.drain(..UTF8_BOM.len());
        }
        let rest = std::mem::take(lead);
        self.inner = None;
        Some(Cow::Owned(rest))
    }
}
