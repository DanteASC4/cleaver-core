use serde::Deserialize;
use serde_json::Value;
use std::path::PathBuf;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::protocol::{IpcOperation, IpcRequest, IpcResponse};
use crate::{
    session::{CoreCommand, ExportType},
    settings::RecordingSettings,
};

#[derive(Debug, Deserialize, Default)]
struct MarkPayload {
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
struct IdPayload {
    id: Uuid,
}

#[derive(Debug, Deserialize)]
struct SegmentPayload {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClipRenamePayload {
    id: Uuid,
    title: String,
}

#[derive(Debug, Deserialize, Default)]
struct ClipsPayload {
    limit: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ClipExportPayload {
    /// Export the trailing duration, in seconds. Omitted means the configured clip duration.
    duration_seconds: Option<f64>,
    /// Recording-relative presentation timestamps, in seconds.
    start_seconds: Option<f64>,
    end_seconds: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ClipTrimPayload {
    path: PathBuf,
    /// Input seek position in seconds.
    from: f64,
    /// Output duration in seconds (`ffmpeg -t`).
    to: f64,
}

pub async fn dispatch(request: IpcRequest, core_tx: &mpsc::Sender<CoreCommand>) -> IpcResponse {
    let operation = request.operation;
    let response = dispatch_inner(request, core_tx).await;

    if let Some(error) = response.header.error.as_ref()
        && !matches!(error.code.as_str(), "bad_request" | "not_found")
    {
        crate::error_log::log_error(
            &format!("IPC {operation:?} ({})", error.code),
            &error.message,
        );
    }

    response
}

async fn dispatch_inner(request: IpcRequest, core_tx: &mpsc::Sender<CoreCommand>) -> IpcResponse {
    match request.operation {
        IpcOperation::Health => IpcResponse::text("ok"),
        IpcOperation::Shutdown => IpcResponse::empty(),
        IpcOperation::Status | IpcOperation::PlaybackStatus => {
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx.send(CoreCommand::Status { respond }).await {
                return closed_response(error.to_string());
            }
            match response.await {
                Ok(status) => json_response(&status),
                Err(error) => closed_response(error.to_string()),
            }
        }
        IpcOperation::RecordStart => {
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx.send(CoreCommand::Start { respond }).await {
                return closed_response(error.to_string());
            }
            match response.await {
                Ok(Ok(info)) => json_response(&info),
                Ok(Err(error)) => core_error(error),
                Err(error) => closed_response(error.to_string()),
            }
        }
        IpcOperation::RecordStop => {
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx.send(CoreCommand::Stop { respond }).await {
                return closed_response(error.to_string());
            }
            match response.await {
                Ok(Ok(_summary)) => IpcResponse::empty(),
                Ok(Err(error)) => core_error(error),
                Err(error) => closed_response(error.to_string()),
            }
        }
        IpcOperation::RecordMark => {
            let payload: MarkPayload = match parse_payload(request.payload) {
                Ok(payload) => payload,
                Err(response) => return response,
            };
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx
                .send(CoreCommand::Mark {
                    label: payload.label,
                    respond,
                })
                .await
            {
                return closed_response(error.to_string());
            }
            match response.await {
                Ok(Ok(marker)) => json_response(&marker),
                Ok(Err(error)) => core_error(error),
                Err(error) => closed_response(error.to_string()),
            }
        }
        IpcOperation::SettingsGet => {
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx.send(CoreCommand::GetSettings { respond }).await {
                return closed_response(error.to_string());
            }
            match response.await {
                Ok(settings) => json_response(&settings),
                Err(error) => closed_response(error.to_string()),
            }
        }
        IpcOperation::SettingsUpdate => {
            let settings: RecordingSettings = match parse_payload(request.payload) {
                Ok(settings) => settings,
                Err(response) => return response,
            };
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx
                .send(CoreCommand::UpdateSettings { settings, respond })
                .await
            {
                return closed_response(error.to_string());
            }
            match response.await {
                Ok(Ok(settings)) => json_response(&settings),
                Ok(Err(error)) => core_error(error),
                Err(error) => closed_response(error.to_string()),
            }
        }
        IpcOperation::PlaybackManifest => {
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx.send(CoreCommand::Manifest { respond }).await {
                return closed_response(error.to_string());
            }
            match response.await {
                Ok(Some(manifest)) => IpcResponse::text(manifest),
                Ok(None) => not_found("playback manifest is not available"),
                Err(error) => closed_response(error.to_string()),
            }
        }
        IpcOperation::PlaybackVideoInit => {
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx.send(CoreCommand::InitSegment { respond }).await {
                return closed_response(error.to_string());
            }
            bytes_response(response.await, "video/mp4")
        }
        IpcOperation::PlaybackVideoSegment => {
            let payload: SegmentPayload = match parse_payload(request.payload) {
                Ok(payload) => payload,
                Err(response) => return response,
            };
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx
                .send(CoreCommand::Segment {
                    id: payload.id,
                    respond,
                })
                .await
            {
                return closed_response(error.to_string());
            }
            bytes_response(response.await, "video/mp4")
        }
        IpcOperation::PlaybackThumbnail => {
            let payload: SegmentPayload = match parse_payload(request.payload) {
                Ok(payload) => payload,
                Err(response) => return response,
            };
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx
                .send(CoreCommand::Thumbnail {
                    id: payload.id,
                    respond,
                })
                .await
            {
                return closed_response(error.to_string());
            }
            bytes_response(response.await, "image/webp")
        }
        IpcOperation::PlaybackAudioInit => {
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx
                .send(CoreCommand::AudioInitSegment { respond })
                .await
            {
                return closed_response(error.to_string());
            }
            bytes_response(response.await, "audio/mp4")
        }
        IpcOperation::PlaybackAudioSegment => {
            let payload: SegmentPayload = match parse_payload(request.payload) {
                Ok(payload) => payload,
                Err(response) => return response,
            };
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx
                .send(CoreCommand::AudioSegment {
                    id: payload.id,
                    respond,
                })
                .await
            {
                return closed_response(error.to_string());
            }
            bytes_response(response.await, "audio/mp4")
        }
        IpcOperation::ClipExport => {
            let etype = match parse_clip_export_type(request.payload) {
                Ok(etype) => etype,
                Err(response) => return response,
            };
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx.send(CoreCommand::Export { etype, respond }).await {
                return closed_response(error.to_string());
            }
            match response.await {
                Ok(Ok(Some(clip))) => json_response(&clip),
                Ok(Ok(None)) => not_found("clip export produced no clip"),
                Ok(Err(error)) => core_error(error),
                Err(error) => closed_response(error.to_string()),
            }
        }
        IpcOperation::ClipRename => {
            let payload: ClipRenamePayload = match parse_payload(request.payload) {
                Ok(payload) => payload,
                Err(response) => return response,
            };
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx
                .send(CoreCommand::RenameClip {
                    clip_id: payload.id,
                    title: payload.title,
                    respond,
                })
                .await
            {
                return closed_response(error.to_string());
            }
            match response.await {
                Ok(Ok(Some(clip))) => json_response(&clip),
                Ok(Ok(None)) => not_found("clip was not found"),
                Ok(Err(error)) => core_error(error),
                Err(error) => closed_response(error.to_string()),
            }
        }
        IpcOperation::ClipDelete => {
            let payload: IdPayload = match parse_payload(request.payload) {
                Ok(payload) => payload,
                Err(response) => return response,
            };
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx
                .send(CoreCommand::DeleteClip {
                    clip_id: payload.id,
                    respond,
                })
                .await
            {
                return closed_response(error.to_string());
            }
            match response.await {
                Ok(Ok(true)) => IpcResponse::empty(),
                Ok(Ok(false)) => not_found("clip was not found"),
                Ok(Err(error)) => core_error(error),
                Err(error) => closed_response(error.to_string()),
            }
        }
        IpcOperation::ClipTrim => {
            let payload: ClipTrimPayload = match parse_payload(request.payload) {
                Ok(payload) => payload,
                Err(response) => return response,
            };
            match trim_clip(payload).await {
                Ok(()) => IpcResponse::empty(),
                Err(response) => response,
            }
        }
        IpcOperation::RecordingsList => {
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx.send(CoreCommand::ListRecordings { respond }).await {
                return closed_response(error.to_string());
            }
            result_json(response.await)
        }
        IpcOperation::RecordingMarkersList => {
            let payload: IdPayload = match parse_payload(request.payload) {
                Ok(payload) => payload,
                Err(response) => return response,
            };
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx
                .send(CoreCommand::ListMarkers {
                    recording_id: payload.id,
                    respond,
                })
                .await
            {
                return closed_response(error.to_string());
            }
            result_json(response.await)
        }
        IpcOperation::ClipsList => {
            let payload: ClipsPayload = match parse_payload_or_default(request.payload) {
                Ok(payload) => payload,
                Err(response) => return response,
            };
            let limit = payload.limit.unwrap_or(20).clamp(1, 100);
            let (respond, response) = oneshot::channel();
            if let Err(error) = core_tx
                .send(CoreCommand::ListRecentClips { limit, respond })
                .await
            {
                return closed_response(error.to_string());
            }
            result_json(response.await)
        }
    }
}

fn parse_clip_export_type(payload: Value) -> Result<ExportType, IpcResponse> {
    let payload: ClipExportPayload = parse_payload_or_default(payload)?;
    match (
        payload.duration_seconds,
        payload.start_seconds,
        payload.end_seconds,
    ) {
        (None, None, None) => Ok(ExportType::Clip {
            duration_seconds: None,
        }),
        (Some(duration_seconds), None, None)
            if duration_seconds.is_finite() && duration_seconds > 0.0 =>
        {
            Ok(ExportType::Clip {
                duration_seconds: Some(duration_seconds),
            })
        }
        (None, Some(start_seconds), Some(end_seconds))
            if start_seconds.is_finite()
                && end_seconds.is_finite()
                && start_seconds >= 0.0
                && end_seconds > start_seconds =>
        {
            Ok(ExportType::Range {
                start_seconds,
                end_seconds,
            })
        }
        _ => Err(IpcResponse::error(
            "bad_request",
            "clip export expects either a positive duration_seconds or start_seconds and end_seconds",
        )),
    }
}

async fn trim_clip(payload: ClipTrimPayload) -> Result<(), IpcResponse> {
    if payload.path.as_os_str().is_empty() {
        return Err(IpcResponse::error(
            "bad_request",
            "clip path cannot be empty",
        ));
    }
    if !payload.from.is_finite() || payload.from < 0.0 {
        return Err(IpcResponse::error(
            "bad_request",
            "from must be a non-negative number of seconds",
        ));
    }
    if !payload.to.is_finite() || payload.to <= 0.0 {
        return Err(IpcResponse::error(
            "bad_request",
            "to must be a positive duration in seconds",
        ));
    }

    match tokio::fs::metadata(&payload.path).await {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            return Err(IpcResponse::error(
                "bad_request",
                "clip path must refer to a file",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(not_found("clip was not found"));
        }
        Err(error) => {
            return Err(core_error(format!("failed to access clip: {error}")));
        }
    }

    crate::capture::trim_clip_file(&payload.path, payload.from, payload.to)
        .await
        .map_err(core_error)
}

fn parse_payload<T: serde::de::DeserializeOwned>(payload: Value) -> Result<T, IpcResponse> {
    serde_json::from_value(payload)
        .map_err(|error| IpcResponse::error("bad_request", format!("invalid payload: {error}")))
}

fn parse_payload_or_default<T>(payload: Value) -> Result<T, IpcResponse>
where
    T: serde::de::DeserializeOwned + Default,
{
    if payload.is_null() {
        Ok(T::default())
    } else {
        parse_payload(payload)
    }
}

fn json_response<T: serde::Serialize>(value: &T) -> IpcResponse {
    IpcResponse::json(value)
        .unwrap_or_else(|error| IpcResponse::error("serialization", error.to_string()))
}

fn result_json<T: serde::Serialize>(
    result: Result<Result<T, String>, oneshot::error::RecvError>,
) -> IpcResponse {
    match result {
        Ok(Ok(value)) => json_response(&value),
        Ok(Err(error)) => core_error(error),
        Err(error) => closed_response(error.to_string()),
    }
}

fn bytes_response(
    result: Result<Option<Vec<u8>>, oneshot::error::RecvError>,
    content_type: &'static str,
) -> IpcResponse {
    match result {
        Ok(Some(bytes)) => IpcResponse::bytes(content_type, bytes),
        Ok(None) => not_found("media resource is not available"),
        Err(error) => closed_response(error.to_string()),
    }
}

fn core_error(message: String) -> IpcResponse {
    IpcResponse::error("core_error", message)
}

fn closed_response(message: String) -> IpcResponse {
    IpcResponse::error("core_unavailable", message)
}

fn not_found(message: &str) -> IpcResponse {
    IpcResponse::error("not_found", message)
}

#[cfg(test)]
mod tests {
    use super::{dispatch, parse_clip_export_type};
    use crate::capture::ffmpeg_trim_command;
    use crate::ipc::protocol::{BodyKind, IpcOperation, IpcRequest};
    use crate::session::ExportType;
    use serde_json::json;
    use std::path::Path;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn health_does_not_require_the_core_manager() {
        let (tx, _rx) = mpsc::channel(1);
        let response = dispatch(
            IpcRequest {
                operation: IpcOperation::Health,
                payload: json!(null),
            },
            &tx,
        )
        .await;

        assert!(response.header.ok);
        assert_eq!(response.header.body_kind, BodyKind::Text);
        assert_eq!(response.body, b"ok");
    }

    #[tokio::test]
    async fn malformed_payload_is_rejected_without_panicking() {
        let (tx, _rx) = mpsc::channel(1);
        let response = dispatch(
            IpcRequest {
                operation: IpcOperation::RecordingMarkersList,
                payload: json!({"id": "not-a-uuid"}),
            },
            &tx,
        )
        .await;

        assert!(!response.header.ok);
        assert_eq!(response.header.error.unwrap().code, "bad_request");
    }

    #[tokio::test]
    async fn clip_trim_rejects_a_non_positive_duration() {
        let (tx, _rx) = mpsc::channel(1);
        let response = dispatch(
            IpcRequest {
                operation: IpcOperation::ClipTrim,
                payload: json!({"path": "clip.mp4", "from": 1.0, "to": 0.0}),
            },
            &tx,
        )
        .await;

        assert!(!response.header.ok);
        assert_eq!(response.header.error.unwrap().code, "bad_request");
    }

    #[test]
    fn clip_export_payload_supports_latest_duration_and_timeline_ranges() {
        assert!(matches!(
            parse_clip_export_type(json!(null)).expect("empty payload defaults to settings"),
            ExportType::Clip {
                duration_seconds: None
            }
        ));
        assert!(matches!(
            parse_clip_export_type(json!({ "duration_seconds": 12.5 }))
                .expect("duration payload is valid"),
            ExportType::Clip {
                duration_seconds: Some(12.5)
            }
        ));
        assert!(matches!(
            parse_clip_export_type(json!({ "start_seconds": 12.5, "end_seconds": 30.0 }))
                .expect("range payload is valid"),
            ExportType::Range {
                start_seconds: 12.5,
                end_seconds: 30.0
            }
        ));
    }

    #[tokio::test]
    async fn clip_export_rejects_a_partial_range() {
        let (tx, _rx) = mpsc::channel(1);
        let response = dispatch(
            IpcRequest {
                operation: IpcOperation::ClipExport,
                payload: json!({ "start_seconds": 12.5 }),
            },
            &tx,
        )
        .await;

        assert!(!response.header.ok);
        assert_eq!(response.header.error.unwrap().code, "bad_request");
    }

    #[test]
    fn clip_trim_uses_fast_input_seeking_and_reencodes_video() {
        let command =
            ffmpeg_trim_command(Path::new("clip.mp4"), Path::new("trimmed.mp4"), 1.25, 4.5);
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            args,
            [
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-ss",
                "1.25",
                "-accurate_seek",
                "-i",
                "clip.mp4",
                "-t",
                "4.5",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "18",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "160k",
                "trimmed.mp4",
            ]
        );
    }
}
