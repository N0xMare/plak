//! Canonical row order and tool assembly shared by root and child views.

use super::{tool_facts, tools};
use crate::hosted::projection_rows::{CanonicalPart, CanonicalRow, canonical_rows};

mod history;
#[cfg(test)]
mod loss_notice_tests;
#[cfg(test)]
use crate::hosted::projection_rows::{Derived, item_rows};
use crate::hosted::projection_tool_rows as tool_rows;
pub(super) use history::canonical_items;
