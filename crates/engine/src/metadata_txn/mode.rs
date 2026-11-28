//! Daemon/engine configuration for metadata transaction cutover.

/// How strictly the production engine uses [`crate::concurrent::MetadataTxn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum MetadataTxnMode {
    /// Legacy `Engine::step` only (default).
    #[default]
    Off = 0,
    /// Plan and validate before every supported client op.
    EnforcePlan = 1,
    /// EnforcePlan plus distinct-create overlap checks (G5-S admission).
    ExecuteCreates = 2,
    /// All mutations through the txn scheduler (future).
    Full = 3,
}

impl MetadataTxnMode {
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "no" => Some(Self::Off),
            "plan" | "enforce" | "enforce_plan" | "1" => Some(Self::EnforcePlan),
            "creates" | "execute_creates" | "2" => Some(Self::ExecuteCreates),
            "full" | "3" => Some(Self::Full),
            _ => None,
        }
    }
}
