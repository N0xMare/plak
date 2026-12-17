//! Subscription compatibility review constants.
//!
//! Provider tables in `crate::oauth` and `crate::routes` own every concrete
//! OAuth pin; this module holds only the shared review window.

/// Seconds in one UTC day.
pub const DAY_SECONDS: u64 = 86_400;

/// Advisory re-review interval for subscription compatibility profiles.
pub const SUBSCRIPTION_REVIEW_WINDOW_SECONDS: u64 = 90 * DAY_SECONDS;

#[cfg(test)]
mod tests {
    #[test]
    fn subscription_window_is_ninety_days() {
        assert_eq!(super::SUBSCRIPTION_REVIEW_WINDOW_SECONDS, 90 * 86_400);
        assert_eq!(super::DAY_SECONDS, 86_400);
    }
}
