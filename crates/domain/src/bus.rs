//! Pure domain types and invariants for the durable inter-agent communication buffer and waits.

use crate::topology::{PaneId, WorkspaceId};
use std::fmt;
use std::str::FromStr;

/// Even six-byte JSON escapes (\u0000) leave room for routing and envelope fields.
pub const MAX_MESSAGE_PAYLOAD_BYTES: usize = 8 * 1024;

/// Maximum retained messages per workspace before oldest records are pruned.
pub const MAX_MAILBOX_RETENTION: usize = 2_000;

/// Maximum length for an idempotency `request_id` or wait reason.
pub const MAX_REQUEST_ID_LEN: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MessageId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WaitId(u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseBusIdError(pub String);

impl fmt::Display for ParseBusIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid bus identifier {:?}", self.0)
    }
}

impl std::error::Error for ParseBusIdError {}

fn parse_pos(prefix: &str, s: &str) -> Result<u64, ParseBusIdError> {
    let digits = s
        .strip_prefix(prefix)
        .ok_or_else(|| ParseBusIdError(s.to_owned()))?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.starts_with('0') {
        return Err(ParseBusIdError(s.to_owned()));
    }
    digits
        .parse::<u64>()
        .ok()
        .filter(|&n| n >= 1)
        .ok_or_else(|| ParseBusIdError(s.to_owned()))
}

impl MessageId {
    pub const fn new(n: u64) -> Self {
        Self(n)
    }

    pub const fn number(self) -> u64 {
        self.0
    }
}

impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "m{}", self.0)
    }
}

impl FromStr for MessageId {
    type Err = ParseBusIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_pos("m", s).map(Self)
    }
}

impl WaitId {
    pub const fn new(n: u64) -> Self {
        Self(n)
    }

    pub const fn number(self) -> u64 {
        self.0
    }
}

impl fmt::Display for WaitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "wait{}", self.0)
    }
}

impl FromStr for WaitId {
    type Err = ParseBusIdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_pos("wait", s).map(Self)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    Brief,
    Update,
    Deliverable,
    Question,
    System,
}

impl MessageKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Brief => "brief",
            Self::Update => "update",
            Self::Deliverable => "deliverable",
            Self::Question => "question",
            Self::System => "system",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "brief" => Some(Self::Brief),
            "update" => Some(Self::Update),
            "deliverable" => Some(Self::Deliverable),
            "question" => Some(Self::Question),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BusError {
    EmptyPayload,
    PayloadTooLarge {
        len: usize,
        max: usize,
    },
    CrossWorkspaceScope {
        expected: WorkspaceId,
        got: WorkspaceId,
    },
    EmptyAwaitedList,
    InvalidRequestId(String),
}

impl fmt::Display for BusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPayload => f.write_str("message payload must not be empty"),
            Self::PayloadTooLarge { len, max } => {
                write!(
                    f,
                    "message payload ({len} bytes) exceeds limit ({max} bytes)"
                )
            }
            Self::CrossWorkspaceScope { expected, got } => write!(
                f,
                "pane in workspace {got} cannot address workspace {expected}"
            ),
            Self::EmptyAwaitedList => f.write_str("wait must name at least one awaited pane"),
            Self::InvalidRequestId(id) => write!(f, "invalid request_id {id:?}"),
        }
    }
}

impl std::error::Error for BusError {}

pub fn validate_payload(payload: &str) -> Result<(), BusError> {
    if payload.is_empty() {
        return Err(BusError::EmptyPayload);
    }
    if payload.len() > MAX_MESSAGE_PAYLOAD_BYTES {
        return Err(BusError::PayloadTooLarge {
            len: payload.len(),
            max: MAX_MESSAGE_PAYLOAD_BYTES,
        });
    }
    Ok(())
}

/// Enforce that sender and optional direct target belong strictly to `workspace`.
pub fn validate_message_scope(
    workspace: WorkspaceId,
    from: PaneId,
    to: Option<PaneId>,
) -> Result<(), BusError> {
    if from.workspace() != workspace {
        return Err(BusError::CrossWorkspaceScope {
            expected: workspace,
            got: from.workspace(),
        });
    }
    if let Some(target) = to
        && target.workspace() != workspace
    {
        return Err(BusError::CrossWorkspaceScope {
            expected: workspace,
            got: target.workspace(),
        });
    }
    Ok(())
}

/// Enforce that waiter and every awaited pane belong strictly to `workspace`.
pub fn validate_wait_scope(
    workspace: WorkspaceId,
    waiter: PaneId,
    awaited: &[PaneId],
) -> Result<(), BusError> {
    if awaited.is_empty() {
        return Err(BusError::EmptyAwaitedList);
    }
    if waiter.workspace() != workspace {
        return Err(BusError::CrossWorkspaceScope {
            expected: workspace,
            got: waiter.workspace(),
        });
    }
    for &p in awaited {
        if p.workspace() != workspace {
            return Err(BusError::CrossWorkspaceScope {
                expected: workspace,
                got: p.workspace(),
            });
        }
    }
    Ok(())
}

pub fn validate_request_id(id: &str) -> Result<(), BusError> {
    if id.is_empty()
        || id.len() > MAX_REQUEST_ID_LEN
        || id
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(BusError::InvalidRequestId(id.to_owned()));
    }
    Ok(())
}

/// Format and input revision agreed by both endpoints, independent of the result key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Requirement<'a> {
    pub format: &'a str,
    pub input_revision: &'a str,
}

impl Requirement<'_> {
    pub fn valid(self) -> bool {
        matches!(self.format, "text" | "json" | "table/v1")
            && validate_request_id(self.input_revision).is_ok()
    }

    /// Check the exact UTF-8 bytes that will be hashed and retained. The timing
    /// table has one unit for all rows, with an explicit reference to the sample.
    pub fn accepts(self, payload: &str) -> bool {
        if !self.valid() || validate_payload(payload).is_err() {
            return false;
        }
        match self.format {
            "text" => !payload.trim().is_empty() && !payload.contains('\0'),
            "json" => {
                serde_json::from_str::<serde_json::Value>(payload).is_ok_and(|v| v.is_object())
            }
            "table/v1" => serde_json::from_str::<TimingTable>(payload).is_ok_and(|table| {
                !table.reference.trim().is_empty()
                    && table.unit == "ms"
                    && !table.rows.is_empty()
                    && table.rows.iter().all(|row| {
                        !row.name.trim().is_empty() && row.value >= 0.0 && row.value.is_finite()
                    })
            }),
            _ => false,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TimingTable {
    reference: String,
    unit: String,
    rows: Vec<TimingRow>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TimingRow {
    name: String,
    value: f64,
}

#[cfg(test)]
mod evidence_tests {
    use super::*;

    #[test]
    fn timing_tables_need_a_reference_and_millisecond_measurements() {
        let table = Requirement {
            format: "table/v1",
            input_revision: "v9",
        };
        let good = r#"{"reference":"before","unit":"ms","rows":[{"name":"build","value":2.5}]}"#;
        assert!(table.accepts(good));
        for (old, new) in [
            ("before", " "),
            ("ms", "s"),
            ("2.5", "-1"),
            ("build", ""),
            ("reference", "source"),
        ] {
            assert!(!table.accepts(&good.replace(old, new)));
        }
        assert!(!table.accepts(r#"{"reference":"a","unit":"ms","rows":[]}"#));
    }

    #[test]
    fn invalid_formats_revisions_and_payloads_are_rejected() {
        let spec = Requirement {
            format: "text",
            input_revision: "v1",
        };
        assert!(
            !Requirement {
                input_revision: " ",
                ..spec
            }
            .valid()
        );
        assert!(
            !Requirement {
                format: "opaque",
                ..spec
            }
            .valid()
        );
        for body in ["\0", " \t", &"a".repeat(MAX_MESSAGE_PAYLOAD_BYTES + 1)] {
            assert!(!spec.accepts(body));
        }
        let json = Requirement {
            format: "json",
            ..spec
        };
        assert!(json.accepts(r#"{"pass":true}"#));
        assert!(!json.accepts("true"));
        assert!(!json.accepts("{"));
    }
}
