use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct MarkerDto {
    pub id: Uuid,
    pub recording_id: Uuid,
    pub label: Option<String>,
    pub position_ms: i64,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RecordingHistory {
    pub id: Uuid,
    pub app_session_id: Uuid,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClipHistory {
    pub id: Uuid,
    pub recording_id: Uuid,
    pub title: String,
    pub path: String,
    pub created_at_ms: i64,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClipSummary {
    #[serde(flatten)]
    pub clip: ClipHistory,
    pub preview_thumbnail_count: u32,
}
