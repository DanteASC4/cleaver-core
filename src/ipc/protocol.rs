use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IpcOperation {
    Health,
    Status,
    RecordStart,
    RecordStop,
    RecordMark,
    SettingsGet,
    SettingsUpdate,
    PlaybackStatus,
    PlaybackManifest,
    PlaybackVideoInit,
    PlaybackVideoSegment,
    PlaybackThumbnail,
    PlaybackAudioInit,
    PlaybackAudioSegment,
    ClipExport,
    ClipRename,
    ClipDelete,
    ClipTrim,
    RecordingsList,
    RecordingMarkersList,
    ClipsList,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct IpcRequest {
    pub operation: IpcOperation,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BodyKind {
    Empty,
    Json,
    Text,
    Bytes,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResponseHeader {
    pub ok: bool,
    pub body_kind: BodyKind,
    pub content_type: Option<String>,
    pub body_length: u64,
    pub error: Option<IpcError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcResponse {
    pub header: ResponseHeader,
    pub body: Vec<u8>,
}

impl IpcResponse {
    pub fn empty() -> Self {
        Self {
            header: ResponseHeader {
                ok: true,
                body_kind: BodyKind::Empty,
                content_type: None,
                body_length: 0,
                error: None,
            },
            body: Vec::new(),
        }
    }

    pub fn json<T: Serialize>(value: &T) -> Result<Self, serde_json::Error> {
        Ok(Self::payload(
            BodyKind::Json,
            Some("application/json".to_string()),
            serde_json::to_vec(value)?,
        ))
    }

    pub fn text(value: impl Into<Vec<u8>>) -> Self {
        Self::payload(
            BodyKind::Text,
            Some("text/plain; charset=utf-8".to_string()),
            value.into(),
        )
    }

    pub fn bytes(content_type: impl Into<String>, body: Vec<u8>) -> Self {
        Self::payload(BodyKind::Bytes, Some(content_type.into()), body)
    }

    pub fn error(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            header: ResponseHeader {
                ok: false,
                body_kind: BodyKind::Empty,
                content_type: None,
                body_length: 0,
                error: Some(IpcError {
                    code: code.into(),
                    message: message.into(),
                }),
            },
            body: Vec::new(),
        }
    }

    fn payload(body_kind: BodyKind, content_type: Option<String>, body: Vec<u8>) -> Self {
        Self {
            header: ResponseHeader {
                ok: true,
                body_kind,
                content_type,
                body_length: body.len() as u64,
                error: None,
            },
            body,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::IpcOperation;

    #[test]
    fn clip_trim_uses_the_snake_case_wire_name() {
        let operation = serde_json::from_str::<IpcOperation>("\"clip_trim\"")
            .expect("clip_trim is a valid IPC operation");

        assert_eq!(operation, IpcOperation::ClipTrim);
    }
}
