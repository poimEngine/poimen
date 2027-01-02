//! Control channel between the daemon and one holder. Same framing as the local protocol; one holder serves one session.

use crate::message::{ErrorCode, ExitInfo};
use poimen_domain::session::SessionId;
use serde::{Deserialize, Serialize};

/// Terminal bytes inside JSON: standard base64, so any byte value survives.
mod bytes {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(b: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(b))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(d)?)
            .map_err(|e| D::Error::custom(format!("invalid base64: {e}")))
    }
}

mod session_id {
    use super::SessionId;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(id: &SessionId, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(id)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SessionId, D::Error> {
        let s = String::deserialize(d)?;
        s.parse()
            .map_err(|_| D::Error::custom(format!("invalid session id {s:?}")))
    }
}

/// Bound the visible VT grid before allocating it or changing the PTY.
pub const MAX_ROWS: u16 = 256;
pub const MAX_COLS: u16 = 512;
pub const MAX_CELLS: u32 = 32 * 1024;

/// Local frontends fit a large physical terminal into the supported grid.
/// Wire requests must already fit, so peers can rely on the requested size.
pub fn fit_geometry(rows: u16, cols: u16) -> (u16, u16) {
    let cols = cols.clamp(1, MAX_COLS);
    let max_rows = MAX_ROWS.min((MAX_CELLS / u32::from(cols)) as u16);
    (rows.clamp(1, max_rows), cols)
}

/// Largest chunk of terminal bytes in one message, so a frame always fits `MAX_FRAME_LEN` after base64.
pub const MAX_CHUNK_BYTES: usize = 32 * 1024;

/// Bytes of recent output a holder keeps for snapshots and late subscribers.
pub const RING_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HolderRequest {
    pub id: u64,
    #[serde(flatten)]
    pub body: HolderRequestBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HolderRole {
    Observer,
    Writer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HolderRequestBody {
    /// First message. `session` is the session the daemon believes this holder serves; a mismatch means a stale record.
    Hello {
        versions: Vec<u32>,
        #[serde(with = "session_id")]
        session: SessionId,
    },
    Status,
    /// Compare and sleep atomically. None reads the current revision immediately.
    WaitRevision {
        after: Option<u64>,
        timeout_ms: u32,
    },
    /// Compare both the holder incarnation and interaction revision before acting.
    ReclaimHistory {
        generation: u64,
        revision: u64,
        action: HistoryAction,
    },
    /// Bring back the retained grid on focus. Repeated calls are safe.
    RestoreHistory,
    /// Input for the child. `input_seq` increases by one per write for the whole session, so a repeated write is not applied twice.
    /// When `grant_id` is present, the holder enforces live writer authorization at the input boundary.
    Write {
        input_seq: u64,
        #[serde(with = "bytes")]
        data: Vec<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant_id: Option<String>,
    },
    /// Internal terminal-generated reply (e.g. DSR/DA response), kept separate from user/agent writer grants
    /// so revoking a writer never suppresses a valid terminal reply.
    TerminalReply {
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// Register or update an observer/writer access grant enforced by this holder.
    GrantAccess {
        grant_id: String,
        role: HolderRole,
    },
    /// Revoke an access grant and immediately cancel any pending uncommitted input queued under it.
    RevokeAccess {
        grant_id: String,
    },
    Resize {
        rows: u16,
        cols: u16,
    },
    /// End the session: kill every process in the child's session, then exit.
    Terminate,
    /// The recent output, without subscribing.
    Snapshot,
    /// Current rendered VT screen snapshot (cells/runs, colors, cursor, alt-screen, seq).
    Screen,
    /// The screen `scroll` lines up into the history. Answered with `history`.
    ScreenAt {
        scroll: u32,
    },
    /// History and screen lines matching a regex (no capitals: case ignored), oldest
    /// first, at most `max`. Answered with `history_matches`.
    FindHistory {
        pattern: String,
        max: u16,
    },
    /// Replay output from byte offset `from` (when still held), then push new output on this connection.
    Subscribe {
        from: Option<u64>,
    },
    /// The next requests need the `frames` capability: a session without a terminal.
    /// Up to `MAX_CHUNK_BYTES` of frame `seq` from `offset`. Waits for it to
    /// arrive. Answers `frames` when it did not.
    ReadFrame {
        seq: u64,
        offset: u64,
        wait_ms: u32,
    },
    /// Every frame up to `seq` is stored elsewhere. Release their space.
    ConfirmFrames {
        seq: u64,
    },
    /// One line for the agent, without its newline, in consecutive parts on one
    /// connection. Nothing is queued until `last`. `input_seq` works as in `write`.
    WriteFrame {
        input_seq: u64,
        offset: u64,
        #[serde(with = "bytes")]
        data: Vec<u8>,
        last: bool,
    },
    FrameStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HolderResponse {
    /// Echoes the request id. Pushed `output` and `exited` messages use id 0.
    pub id: u64,
    #[serde(flatten)]
    pub body: HolderResponseBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HolderResponseBody {
    HelloOk {
        version: u32,
        child_pid: u32,
    },
    Revision {
        revision: u64,
        exited: bool,
    },
    Status {
        status: HolderStatus,
    },
    /// The request was applied.
    Done,
    /// A repeated `write`: already applied, nothing was sent to the child again.
    Duplicate,
    /// Output starting at byte offset `offset`. When `offset` is larger than the requested `from`, the older bytes were dropped.
    Snapshot {
        offset: u64,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// Current rendered VT screen owned by the holder.
    Screen {
        screen: ScreenSnapshot,
    },
    /// The screen at `scroll` (already clamped) of `history_lines` lines of history.
    History {
        screen: ScreenSnapshot,
        scroll: u32,
        history_lines: u32,
    },
    /// Matching lines: 0 is the top screen row, negative lines are history.
    HistoryMatches {
        lines: Vec<i32>,
        history_lines: u32,
    },
    Output {
        offset: u64,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    Frame {
        seq: u64,
        kind: FrameKind,
        /// Bytes that the agent sent in this frame.
        size: u64,
        offset: u64,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    },
    /// Frames from `first_seq` to before `next_seq` are held.
    Frames {
        first_seq: u64,
        next_seq: u64,
        pending_bytes: u64,
        /// Why the holder stopped reading from the agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stall: Option<FrameStall>,
        /// The agent will send no more frames.
        closed: bool,
    },
    /// The child ended. Sent after all of its output.
    Exited {
        exit: ExitInfo,
        /// How reading the terminal ended after the exit. Absent from older holders.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        drain: Option<DrainInfo>,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

/// How the holder finished reading the terminal once the child had exited (#30).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainInfo {
    pub outcome: DrainOutcome,
    /// Bytes read after the exit was seen.
    pub bytes_after_exit: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrainOutcome {
    /// The terminal closed: every byte the session wrote was read.
    Complete,
    /// The terminal did not close by the deadline, usually because a descendant survived the
    /// exit and still holds it: later output may be missing.
    HeldOpen,
    /// Reading failed: output may be missing.
    Error,
    /// An outcome this build does not know, from a newer holder.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameKind {
    Complete,
    /// The agent's output ended before the newline.
    Partial,
    /// Over the limit. Only its size was kept.
    TooLarge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FrameStall {
    /// Waiting for `confirm_frames`.
    Full,
    StorageFull,
    StorageFailed,
}

/// Honest capability level of process-tree cleanup on the holder's host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum HolderCleanupCapability {
    /// Linux delegated per-user cgroup v2 leaf scope.
    CgroupV2Delegated,
    /// Fallback `/proc` session and parent-child process tree cleanup when cgroup v2 delegation is unavailable.
    ProcessGroupLimited { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryAction {
    Compact { target_bytes: u64 },
    Spill,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryInfo {
    pub generation: u64,
    pub revision: u64,
    pub idle_secs: u64,
    pub primary: bool,
    pub lines: usize,
    pub grid_bytes: u64,
    pub saved_lines: usize,
    pub disk_bytes: u64,
    pub trimmed_lines: u64,
    pub installed: bool,
    pub rss_reclaimed_bytes: Option<u64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HolderStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Box<HistoryInfo>>,
    pub child_pid: u32,
    pub rows: u16,
    pub cols: u16,
    /// Bytes of output produced so far; the offset the next byte will have.
    pub output_offset: u64,
    /// Highest `input_seq` accepted into the PTY queue so far (0 when none).
    pub last_input_seq: u64,
    pub exit: Option<ExitInfo>,
    /// How reading ended after the exit; with `exit`, from holders that report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain: Option<DrainInfo>,
    /// Resident set size summed across live attributable processes in this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_bytes: Option<u64>,
    /// Authoritative cgroup v2 `memory.current` bytes when the delegated leaf exposes memory accounting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup_memory_bytes: Option<u64>,
    /// In-memory VT scrollback + ring buffer bytes currently retained by the holder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scrollback_bytes: Option<u64>,
    /// Number of live attributable descendant processes (excluding the direct shell root).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descendant_count: Option<u32>,
    /// Reported process-tree cleanup capability for this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_capability: Option<HolderCleanupCapability>,
    /// Canonical background session activity evaluated by the holder (`00 §3`, #642).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<crate::SessionActivity>,
}

fn is_default_color(c: &ScreenColor) -> bool {
    *c == ScreenColor::Default
}

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScreenColor {
    #[default]
    Default,
    Indexed {
        index: u8,
    },
    Rgb {
        r: u8,
        g: u8,
        b: u8,
    },
}

/// Style attribute bitflags for `ScreenRun::flags`.
pub const SCREEN_FLAG_BOLD: u8 = 1 << 0;
pub const SCREEN_FLAG_DIM: u8 = 1 << 1;
pub const SCREEN_FLAG_ITALIC: u8 = 1 << 2;
pub const SCREEN_FLAG_UNDERLINE: u8 = 1 << 3;
pub const SCREEN_FLAG_INVERSE: u8 = 1 << 4;
pub const SCREEN_FLAG_STRIKEOUT: u8 = 1 << 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRun {
    pub text: String,
    #[serde(default, skip_serializing_if = "is_default_color")]
    pub fg: ScreenColor,
    #[serde(default, skip_serializing_if = "is_default_color")]
    pub bg: ScreenColor,
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub flags: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScreenRow {
    pub runs: Vec<ScreenRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSnapshot {
    pub seq: u64,
    pub output_offset: u64,
    pub rows: u16,
    pub cols: u16,
    pub cursor_row: u16,
    pub cursor_col: u16,
    pub cursor_visible: bool,
    pub alt_screen: bool,
    /// True when the child terminal application explicitly enabled mouse reporting (e.g. vim/htop).
    #[serde(default, skip_serializing_if = "is_false")]
    pub mouse_reporting: bool,
    /// True when the child terminal application requested SGR (1006) mouse encoding.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mouse_sgr: bool,
    pub lines: Vec<ScreenRow>,
}

pub const WAIT_REVISION: &str = "wait_revision";
/// The session has no terminal. Its agent exchanges lines.
pub const FRAMES: &str = "frames";
/// Largest message to an agent, without its newline.
pub const MAX_INPUT_FRAME_BYTES: usize = 1024 * 1024 - 1;
pub const MAX_REVISION_WAIT_MS: u32 = 30_000;
