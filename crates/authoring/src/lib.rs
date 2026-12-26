#![warn(unused_crate_dependencies)]

use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const PROTOCOL_VERSION: u32 = 14;
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;
pub const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;
pub const SNAPSHOT_CHUNK_BYTES: usize = 128 * 1024;

/// The Editor and its Engine child agree on one private scratch directory.
/// Encoding the launch token keeps path separators out of the directory name.
pub fn preview_overlay_path(token: &str) -> PathBuf {
    use std::fmt::Write;

    let mut name = String::from("keine-authoring-");
    for byte in token.bytes() {
        write!(name, "{byte:02x}").expect("writing to a String cannot fail");
    }
    std::env::temp_dir().join(name)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ClientMessage {
    pub generation: u64,
    pub request_id: u64,
    pub command: ClientCommand,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub enum ClientCommand {
    Hello {
        protocol_version: u32,
        token: String,
        editor_version: String,
    },
    OpenProject {
        path: PathBuf,
    },
    CloseProject,
    Validate,
    BeginDocumentSnapshot {
        path: PathBuf,
        revision: u64,
        total_bytes: u32,
    },
    AppendDocumentSnapshot {
        revision: u64,
        offset: u32,
        bytes: Vec<u8>,
    },
    CommitDocumentSnapshot {
        revision: u64,
    },
    ApplyDocumentPatch {
        path: PathBuf,
        base_revision: u64,
        revision: u64,
        start: u32,
        end: u32,
        replacement: Vec<u8>,
    },
    StartPreview {
        document_revision: u64,
    },
    ShowPreview,
    /// Transient asset audition using a project-relative file path inside an
    /// asset mount. None stops playback; it never executes Program.
    AuditionAudio {
        path: Option<PathBuf>,
        gain_db: f32,
    },
    AuditionState,
    Stop,
    SetExecutionCursor {
        document_revision: u64,
        path: PathBuf,
        line: usize,
        column: usize,
    },
    Ping,
    Shutdown,
    PauseAudition {
        paused: bool,
    },
    PreviewRoute {
        document_revision: u64,
        action: RouteAction,
    },
    SetPreviewVariable {
        document_revision: u64,
        name: String,
        global: bool,
        expected: String,
        value: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerMessage {
    pub generation: u64,
    /// Zero is reserved for unsolicited latest-position notifications.
    /// Request/response exchanges use nonzero IDs.
    pub request_id: u64,
    pub response: ServerResponse,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum RouteAction {
    Record,
    Finish,
    Replay,
    Clear,
}

/// Recorded answers stay in the Preview process. Only progress and the first
/// divergence are published to the workbench.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum RouteStatus {
    #[default]
    Empty,
    Recording(usize),
    Ready(usize),
    Replayed(usize),
    Interrupted,
    Diverged(Box<RouteFailure>),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteFailure {
    pub step: usize,
    pub reason: String,
    pub location: Option<(PathBuf, usize, usize)>,
}

/// Read-only, latest-wins runtime inspection. Values are bounded display strings;
/// source positions always belong to the accompanying document revision.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeSnapshot {
    pub scene: String,
    /// Zero-based next action; the executed action is cursor.saturating_sub(1).
    pub cursor: usize,
    pub waiting: Vec<String>,
    pub route: RouteStatus,
    pub variables: Vec<(String, String)>,
    /// Indices with complete scalar values and names (arrays/truncated rows stay read-only).
    pub editable_variables: Vec<usize>,
    pub omitted_variables: usize,
    pub checkpoint: Option<(PathBuf, usize, usize)>,
    pub checkpoint_is_live: bool,
    pub diagnostic: Option<Diagnostic>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum ServerResponse {
    Hello {
        protocol_version: u32,
        engine_version: String,
        build_id: String,
        project_formats: Vec<String>,
        capabilities: Vec<Capability>,
    },
    ProjectOpened {
        root: PathBuf,
        title: String,
    },
    ProjectClosed,
    Validation(ValidationReport),
    Lifecycle {
        state: LifecycleState,
    },
    SnapshotApplied {
        document_revision: u64,
        /// Only commit/patch replies while Preview is running carry a result.
        reload: Option<PreviewReload>,
    },
    SourceLocation {
        document_revision: u64,
        path: PathBuf,
        line: usize,
        column: usize,
    },
    ExecutionLocation {
        document_revision: u64,
        location: Option<(PathBuf, usize, usize)>,
        snapshot: RuntimeSnapshot,
    },
    Pong,
    AudioAudition {
        path: Option<PathBuf>,
    },
    Bye,
    Error {
        code: ErrorCode,
        message: String,
    },
}

/// Result of one source update, carried by its existing acknowledgement.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum PreviewReload {
    Preserved,
    Restarted,
    Rejected {
        message: String,
        diagnostic: Option<Diagnostic>,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    NativeProject,
    LetsGalProject,
    WebGalProject,
    Validate,
    NativePreviewWindow,
    AudioAudition,
    SourceSnapshots,
    SourceCursor,
    RuntimeInspection,
    Lifecycle,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleState {
    Ready,
    Running,
    Stopped,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    Authentication,
    ProtocolMismatch,
    InvalidRequest,
    ProjectNotOpen,
    ProjectOpenFailed,
    ValidationFailed,
    StaleRevision,
    Internal,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ValidationReport {
    pub title: String,
    pub scenes: usize,
    pub actions: usize,
    pub sources: usize,
    pub warnings: usize,
    pub errors: usize,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Diagnostic {
    pub level: DiagnosticLevel,
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticLevel {
    Warning,
    Error,
}

pub fn write_message(writer: &mut impl Write, message: &impl Serialize) -> io::Result<()> {
    let bytes = postcard::to_stdvec(message).map_err(io::Error::other)?;
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "authoring message exceeds the 256 KiB limit",
        ));
    }
    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()
}

pub fn read_message<T: DeserializeOwned>(reader: &mut impl BufRead) -> io::Result<Option<T>> {
    if reader.fill_buf()?.is_empty() {
        return Ok(None);
    }
    let mut length = [0u8; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "authoring message length is outside the bounded envelope",
        ));
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    let (message, remaining) = postcard::take_from_bytes(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if !remaining.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "authoring message contains trailing bytes",
        ));
    }
    Ok(Some(message))
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::*;

    #[test]
    fn message_round_trip_is_length_delimited_and_versioned() {
        let message = ClientMessage {
            generation: 7,
            request_id: 9,
            command: ClientCommand::Hello {
                protocol_version: PROTOCOL_VERSION,
                token: "nonce".into(),
                editor_version: "0.9.1".into(),
            },
        };
        let mut bytes = Vec::new();
        write_message(&mut bytes, &message).unwrap();
        assert_eq!(
            u32::from_be_bytes(bytes[..4].try_into().unwrap()) as usize,
            bytes.len() - 4
        );
        let decoded = read_message(&mut BufReader::new(bytes.as_slice()))
            .unwrap()
            .unwrap();
        assert_eq!(message, decoded);
        for reload in [
            None,
            Some(PreviewReload::Preserved),
            Some(PreviewReload::Restarted),
            Some(PreviewReload::Rejected {
                message: "syntax error".into(),
                diagnostic: Some(Diagnostic {
                    level: DiagnosticLevel::Error,
                    path: "scripts/main.shou".into(),
                    line: 2,
                    column: 4,
                    message: "expected expression".into(),
                }),
            }),
        ] {
            let response = ServerResponse::SnapshotApplied {
                document_revision: 42,
                reload,
            };
            let mut bytes = Vec::new();
            write_message(&mut bytes, &response).unwrap();
            assert_eq!(
                read_message::<ServerResponse>(&mut BufReader::new(bytes.as_slice())).unwrap(),
                Some(response)
            );
        }
    }

    #[test]
    fn oversized_or_truncated_messages_fail_closed() {
        let oversized = ((MAX_MESSAGE_BYTES + 1) as u32).to_be_bytes();
        assert!(read_message::<ClientMessage>(&mut BufReader::new(oversized.as_slice())).is_err());
        assert!(
            read_message::<ClientMessage>(&mut BufReader::new([0, 0, 0, 8, 1].as_slice())).is_err()
        );
    }

    #[test]
    fn frames_reject_unused_payload_but_allow_successive_messages() {
        let mut bytes = Vec::new();
        write_message(&mut bytes, &7_u32).unwrap();
        write_message(&mut bytes, &9_u32).unwrap();
        let mut reader = BufReader::new(bytes.as_slice());
        assert_eq!(read_message::<u32>(&mut reader).unwrap(), Some(7));
        assert_eq!(read_message::<u32>(&mut reader).unwrap(), Some(9));
        assert_eq!(read_message::<u32>(&mut reader).unwrap(), None);

        let mut bytes = Vec::new();
        write_message(&mut bytes, &7_u32).unwrap();
        bytes.push(0);
        let length = (bytes.len() - 4) as u32;
        bytes[..4].copy_from_slice(&length.to_be_bytes());
        assert_eq!(
            read_message::<u32>(&mut BufReader::new(bytes.as_slice()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}
