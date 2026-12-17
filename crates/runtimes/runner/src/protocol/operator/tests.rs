//! Retired protocol 10 payloads remain decodable by the original pin suite.
use super::{Deserialize, OperatorId, OperatorNamespace, Serialize};
#[path = "pinned_tests.rs"]
mod pinned_tests;

/// Identity within an operator namespace.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalKey {
    /// Session, not an agent line.
    pub session: OperatorId,
    /// Workspace node.
    pub node: OperatorId,
    /// Client-generated id; never changed to recover a lost open answer.
    pub terminal_id: OperatorId,
}

/// Validated character-cell dimensions.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "DimensionsWire", into = "DimensionsWire")]
pub struct TerminalDimensions {
    rows: u16,
    columns: u16,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DimensionsWire {
    rows: u16,
    columns: u16,
}

impl TerminalDimensions {
    /// Validates rows 1..=500 and columns 1..=1000.
    ///
    /// # Errors
    /// A dimension is outside the fixed policy.
    pub fn new(rows: u16, columns: u16) -> Result<Self, &'static str> {
        if !(1..=500).contains(&rows) || !(1..=1000).contains(&columns) {
            return Err("terminal dimensions outside policy");
        }
        Ok(Self { rows, columns })
    }
}

impl TryFrom<DimensionsWire> for TerminalDimensions {
    type Error = &'static str;
    fn try_from(value: DimensionsWire) -> Result<Self, Self::Error> {
        Self::new(value.rows, value.columns)
    }
}

impl From<TerminalDimensions> for DimensionsWire {
    fn from(value: TerminalDimensions) -> Self {
        Self {
            rows: value.rows,
            columns: value.columns,
        }
    }
}

/// Runner-instance-qualified position in a terminal's raw output.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalCursor {
    /// Instance from Hello; mismatch is loss, not an empty output ring.
    pub instance: OperatorId,
    /// Absolute raw byte position.
    pub offset: u64,
}

/// Fixed operator operations. The variant's verb must match Operation.verb.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperatorOperation {
    /// Paired-host recovery metadata for this host/state scope; never client output.
    Inventory,
    /// Fences prior host generations and returns inventory without a terminal namespace.
    ReconcileScope,
    /// Holds workspace exclusion until this connection's stream closes.
    Reclaim {
        /// Absolute workspace removal/trim target, validated on the runner.
        workspace: String,
    },
    /// Renews the 90-awake-second namespace and reconciles this connection.
    Renew,
    /// Closes every terminal of this principal's generation.
    NamespaceClose,
    /// Opens the runner user's interactive shell; no command or environment payload.
    Open {
        /// Idempotency identity.
        key: TerminalKey,
        /// Canonical admitted workspace cwd.
        workspace: String,
        /// Initial dimensions.
        dimensions: TerminalDimensions,
    },
    /// Bounded namespace table, also a reconciliation barrier.
    List,
    /// Acquires the single controller. Never creates a terminal.
    Attach {
        /// Existing terminal.
        key: TerminalKey,
        /// Output position, qualified by runner instance.
        cursor: TerminalCursor,
        /// Explicit paired-host confirmation permits revoking the prior controller.
        takeover: bool,
    },
    /// Coalesces the latest requested size of the current controller.
    Resize {
        /// Existing terminal.
        key: TerminalKey,
        /// New dimensions.
        dimensions: TerminalDimensions,
    },
    /// Idempotent whole-session cleanup.
    Close {
        /// Existing terminal.
        key: TerminalKey,
        /// Cleanup-only target in this paired host/principal namespace. None
        /// addresses the current generation; never used for attach or input.
        generation: Option<OperatorId>,
        /// Explicit informed release of unresolved pins, never a claim of death.
        acknowledge_loss: bool,
    },
}

/// Terminal state is independent of agent job and turn terminals.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalStatus {
    /// Quota and workspace pin reserved before spawn.
    Starting,
    /// Interactive shell alive.
    Running,
    /// Cleanup has begun but is not proven.
    Closing,
    /// Whole-session absence proven by two complete scans.
    Exited,
    /// Cleanup cannot be proven; quota and workspace pin remain held.
    TerminationUnknown,
    /// Operator acknowledged unresolved survivors; no remaining kill authority.
    Lost,
}

/// A last-observed escaped process identity; never permission to kill a bare PID.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalProcessIdentity {
    /// Process number on this runner.
    pub pid: u32,
    /// Platform start identity (one-second lstart resolution on macOS).
    pub started: String,
}

/// One row of the bounded principal-private terminal table.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalRow {
    /// Unresolved escaped identities, reported on unknown or acknowledged loss.
    pub survivors: Vec<TerminalProcessIdentity>,
    /// Client identity.
    pub key: TerminalKey,
    /// Lifecycle state.
    pub status: TerminalStatus,
    /// Oldest retained raw byte.
    pub oldest: TerminalCursor,
    /// Next raw byte.
    pub next: TerminalCursor,
    /// Accepted input byte count. It does not authorize lost-input replay.
    pub input_next: u64,
    /// Whether an input/resize controller is attached.
    pub attached: bool,
    /// Shell exit code, only separate from the raw output.
    pub exit_code: Option<u32>,
}

/// Paired-host recovery metadata, not a principal's public terminal listing.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalPin {
    /// Original host process generation; cleanup-only, never adoption authority.
    pub generation: OperatorId,
    /// Original authenticated principal and state key.
    pub namespace: OperatorNamespace,
    /// Runner-admitted workspace.
    pub workspace: String,
    /// Open operation identity.
    pub digest: String,
    /// Current pinned terminal state, including escaped identities.
    pub terminal: TerminalRow,
}

/// A proved-no-effect operator refusal, never an agent backend failure.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorRefusal {
    /// Invalid payload, dimensions or digest.
    InvalidRequest,
    /// Workspace is no longer admitted or protected state overlaps it.
    WorkspaceUnavailable,
    /// Quota, including starting and unresolved closing terminals.
    Quota,
    /// Terminal already has a controller.
    TerminalBusy,
    /// Missing terminal or changed runner instance.
    TerminalLost,
    /// Namespace expired or was closed.
    NamespaceExpired,
    /// Reconcile this connection before an open, attach or input.
    ReconcileRequired,
    /// Reused identity with a different operation digest or input bytes.
    Conflict,
    /// Non-contiguous input or impossible output cursor.
    OffsetGap,
    /// Queue or decoded-byte rate/credit limit; nothing accepted.
    Backpressure,
}

/// Operator response. Unknown termination is a row state, not no-effect refusal.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperatorAnswer {
    /// Complete bounded paired-host scope inventory, with no raw output.
    Inventory {
        /// Runner process instance even when empty.
        instance: OperatorId,
        /// At most the runner's live-terminal quota of entries.
        pins: Vec<TerminalPin>,
    },
    /// Opaque lease stream: drop/disconnect releases the exclusion.
    Reclamation {
        /// Runner-owned stream identity; it accepts Close only.
        stream: Option<u64>,
    },
    /// Principal-private, bounded table.
    Table {
        /// Rows.
        terminals: Vec<TerminalRow>,
    },
    /// One terminal and optionally a freshly attached stream.
    Terminal {
        /// Current row.
        terminal: TerminalRow,
        /// Controller stream, for Attach only.
        stream: Option<u64>,
    },
    /// No effect.
    Refused {
        /// Why.
        refusal: OperatorRefusal,
    },
}

/// Terminal Data payload inside the shared `StreamEvent` envelope.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "terminal_event", rename_all = "snake_case", deny_unknown_fields)]
pub enum TerminalEvent {
    /// Runner-awake input idle is within one minute of policy closure.
    IdleWarning {
        /// Remaining awake milliseconds, never a wall-clock death claim.
        remaining_ms: u64,
    },
    /// Input or merged PTY output; strict base64, at most 16 KiB decoded.
    Data {
        /// Absolute raw byte offset.
        offset: u64,
        /// RFC 4648 bytes.
        bytes_b64: String,
    },
    /// Accepted into the bounded PTY input queue, not execution proof.
    InputAccepted {
        /// Next accepted input offset.
        next: u64,
    },
    /// Reader fell behind the ring; reset emulator before replay.
    OutputGap {
        /// New oldest cursor.
        oldest: TerminalCursor,
    },
    /// Shell status, after cleanup, separate from terminal bytes.
    Exit {
        /// Last-observed unresolved escaped identities; not kill authority.
        survivors: Vec<TerminalProcessIdentity>,
        /// Cleanup disposition.
        status: TerminalStatus,
        /// Shell code when known.
        code: Option<u32>,
    },
    /// Rejected input did not advance the input offset.
    Refused {
        /// Why.
        refusal: OperatorRefusal,
    },
}

#[test]
fn operator_wire_rejects_dimensions_and_unbounded_identity() {
    for (rows, columns) in [(0, 1), (501, 80), (1, 0), (20, 1001)] {
        let value = serde_json::json!({"rows":rows,"columns":columns});
        assert!(serde_json::from_value::<TerminalDimensions>(value).is_err());
    }
    assert!(TerminalDimensions::new(500, 1000).is_ok());
    assert!(OperatorId::try_from("a".repeat(129)).is_err());
    assert!(OperatorId::try_from("bad\n".to_owned()).is_err());
    for value in ["bad\u{0085}", "bad\u{200b}", "bad\u{202e}"] {
        assert!(OperatorId::try_from(value.to_owned()).is_err());
    }
    assert!(OperatorId::try_from("printable-é-终端".to_owned()).is_ok());
    assert!(OperatorId::try_from(String::new()).is_err());
}

#[test]
fn operator_open_has_no_bootstrap_command_or_environment() {
    let value = serde_json::json!({"operation":"open","key":{
            "session":"s","node":"n","terminal_id":"t"},"workspace":"/workspace",
            "dimensions":{"rows":24,"columns":80},"command":"untrusted"});
    assert!(serde_json::from_value::<OperatorOperation>(value).is_err());
}
