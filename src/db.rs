use std::path::Path;

use chrono::{DateTime, Utc};
use turso::{Builder, Connection};
use uuid::Uuid;

use crate::models::{ClipHistory, MarkerDto, RecordingHistory};

const INITIAL_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS schema_migrations (
    version INTEGER PRIMARY KEY NOT NULL
);

CREATE TABLE IF NOT EXISTS app_sessions (
    id TEXT PRIMARY KEY NOT NULL,
    started_at_ms INTEGER NOT NULL,
    ended_at_ms INTEGER,
    status TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS recordings (
    id TEXT PRIMARY KEY NOT NULL,
    app_session_id TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    ended_at_ms INTEGER,
    status TEXT NOT NULL,
    settings_json TEXT NOT NULL,
    fragment_root TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS recordings_app_session_id_idx
    ON recordings(app_session_id);

CREATE TABLE IF NOT EXISTS markers (
    id TEXT PRIMARY KEY NOT NULL,
    recording_id TEXT NOT NULL,
    label TEXT,
    position_ms INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS markers_recording_position_idx
    ON markers(recording_id, position_ms);

INSERT OR IGNORE INTO schema_migrations(version) VALUES (1);
"#;

const CLIP_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS clips (
    id TEXT PRIMARY KEY NOT NULL,
    recording_id TEXT NOT NULL,
    title TEXT NOT NULL,
    path TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    status TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS clips_recording_id_idx
    ON clips(recording_id);

INSERT OR IGNORE INTO schema_migrations(version) VALUES (2);
"#;

#[derive(Clone)]
pub struct Database {
    connection: Connection,
}

impl Database {
    pub async fn open(path: &Path) -> turso::Result<Self> {
        let path = path.to_string_lossy();
        let database = Builder::new_local(path.as_ref()).build().await?;
        let connection = database.connect()?;
        let database = Self { connection };

        database.migrate().await?;

        Ok(database)
    }

    async fn migrate(&self) -> turso::Result<()> {
        self.connection.execute_batch(INITIAL_SCHEMA).await?;
        self.connection.execute_batch(CLIP_SCHEMA).await
    }

    pub async fn create_app_session(
        &self,
        session_id: Uuid,
        started_at: DateTime<Utc>,
    ) -> turso::Result<()> {
        self.connection
            .execute(
                "INSERT INTO app_sessions (id, started_at_ms, status) VALUES (?1, ?2, ?3)",
                (
                    session_id.to_string(),
                    started_at.timestamp_millis(),
                    "active",
                ),
            )
            .await
            .map(|_| ())
    }

    pub async fn create_recording(
        &self,
        recording_id: Uuid,
        app_session_id: Uuid,
        started_at: DateTime<Utc>,
        settings_json: &str,
        fragment_root: &Path,
    ) -> turso::Result<()> {
        self.connection
            .execute(
                "INSERT INTO recordings \
                 (id, app_session_id, started_at_ms, status, settings_json, fragment_root) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (
                    recording_id.to_string(),
                    app_session_id.to_string(),
                    started_at.timestamp_millis(),
                    "active",
                    settings_json.to_owned(),
                    fragment_root.to_string_lossy().into_owned(),
                ),
            )
            .await
            .map(|_| ())
    }

    pub async fn finish_recording(
        &self,
        recording_id: Uuid,
        ended_at: DateTime<Utc>,
        status: &str,
    ) -> turso::Result<()> {
        self.connection
            .execute(
                "UPDATE recordings SET ended_at_ms = ?1, status = ?2 WHERE id = ?3",
                (
                    ended_at.timestamp_millis(),
                    status.to_owned(),
                    recording_id.to_string(),
                ),
            )
            .await
            .map(|_| ())
    }

    pub async fn finish_app_session(
        &self,
        session_id: Uuid,
        ended_at: DateTime<Utc>,
        status: &str,
    ) -> turso::Result<()> {
        self.connection
            .execute(
                "UPDATE app_sessions SET ended_at_ms = ?1, status = ?2 WHERE id = ?3",
                (
                    ended_at.timestamp_millis(),
                    status.to_owned(),
                    session_id.to_string(),
                ),
            )
            .await
            .map(|_| ())
    }

    pub async fn create_marker(
        &self,
        marker_id: Uuid,
        recording_id: Uuid,
        label: Option<String>,
        position_ms: i64,
        created_at_ms: i64,
    ) -> turso::Result<()> {
        self.connection
            .execute(
                "INSERT INTO markers \
                 (id, recording_id, label, position_ms, created_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                (
                    marker_id.to_string(),
                    recording_id.to_string(),
                    label,
                    position_ms,
                    created_at_ms,
                ),
            )
            .await
            .map(|_| ())
    }

    pub async fn create_clip(&self, clip: &ClipHistory) -> turso::Result<()> {
        self.connection
            .execute(
                "INSERT INTO clips \
                 (id, recording_id, title, path, created_at_ms, status) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (
                    clip.id.to_string(),
                    clip.recording_id.to_string(),
                    clip.title.clone(),
                    clip.path.clone(),
                    clip.created_at_ms,
                    clip.status.clone(),
                ),
            )
            .await
            .map(|_| ())
    }

    pub async fn get_clip(&self, clip_id: Uuid) -> turso::Result<Option<ClipHistory>> {
        let mut rows = self
            .connection
            .query(
                "SELECT id, recording_id, title, path, created_at_ms, status \
                 FROM clips WHERE id = ?1",
                (clip_id.to_string(),),
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(None);
        };

        Ok(Some(ClipHistory {
            id: parse_uuid(row.get(0)?, "clip")?,
            recording_id: parse_uuid(row.get(1)?, "recording")?,
            title: row.get(2)?,
            path: row.get(3)?,
            created_at_ms: row.get(4)?,
            status: row.get(5)?,
        }))
    }

    pub async fn update_clip(&self, clip: &ClipHistory) -> turso::Result<()> {
        self.connection
            .execute(
                "UPDATE clips SET title = ?1, path = ?2 WHERE id = ?3",
                (clip.title.clone(), clip.path.clone(), clip.id.to_string()),
            )
            .await
            .map(|_| ())
    }

    pub async fn delete_clip(&self, clip_id: Uuid) -> turso::Result<()> {
        self.connection
            .execute("DELETE FROM clips WHERE id = ?1", (clip_id.to_string(),))
            .await
            .map(|_| ())
    }

    pub async fn list_recent_clips(&self, limit: u32) -> turso::Result<Vec<ClipHistory>> {
        let mut rows = self
            .connection
            .query(
                "SELECT id, recording_id, title, path, created_at_ms, status \
                 FROM clips ORDER BY created_at_ms DESC LIMIT ?1",
                (i64::from(limit),),
            )
            .await?;
        let mut clips = Vec::new();

        while let Some(row) = rows.next().await? {
            clips.push(ClipHistory {
                id: parse_uuid(row.get(0)?, "clip")?,
                recording_id: parse_uuid(row.get(1)?, "recording")?,
                title: row.get(2)?,
                path: row.get(3)?,
                created_at_ms: row.get(4)?,
                status: row.get(5)?,
            });
        }

        Ok(clips)
    }

    pub async fn list_recordings(&self) -> turso::Result<Vec<RecordingHistory>> {
        let mut rows = self
            .connection
            .query(
                "SELECT id, app_session_id, started_at_ms, ended_at_ms, status \
                 FROM recordings ORDER BY started_at_ms DESC",
                (),
            )
            .await?;
        let mut recordings = Vec::new();

        while let Some(row) = rows.next().await? {
            recordings.push(RecordingHistory {
                id: parse_uuid(row.get(0)?, "recording")?,
                app_session_id: parse_uuid(row.get(1)?, "app session")?,
                started_at_ms: row.get(2)?,
                ended_at_ms: row.get(3)?,
                status: row.get(4)?,
            });
        }

        Ok(recordings)
    }

    pub async fn list_markers(&self, recording_id: Uuid) -> turso::Result<Vec<MarkerDto>> {
        let mut rows = self
            .connection
            .query(
                "SELECT id, recording_id, label, position_ms, created_at_ms \
                 FROM markers WHERE recording_id = ?1 \
                 ORDER BY position_ms ASC, created_at_ms ASC",
                (recording_id.to_string(),),
            )
            .await?;
        let mut markers = Vec::new();

        while let Some(row) = rows.next().await? {
            markers.push(MarkerDto {
                id: parse_uuid(row.get(0)?, "marker")?,
                recording_id: parse_uuid(row.get(1)?, "recording")?,
                label: row.get(2)?,
                position_ms: row.get(3)?,
                created_at_ms: row.get(4)?,
            });
        }

        Ok(markers)
    }
}

fn parse_uuid(value: String, kind: &str) -> turso::Result<Uuid> {
    Uuid::parse_str(&value).map_err(|error| {
        turso::Error::ConversionFailure(format!("Invalid {kind} UUID `{value}`: {error}"))
    })
}

#[cfg(test)]
mod tests {
    use super::Database;
    use std::{fs, path::PathBuf};
    use uuid::Uuid;

    fn test_database_path() -> PathBuf {
        std::env::temp_dir().join(format!("cleaver-db-{}.db", Uuid::new_v4()))
    }

    fn remove_database_files(path: &PathBuf) {
        let _ = fs::remove_file(path);
        let _ = fs::remove_file(path.with_extension("db-wal"));
        let _ = fs::remove_file(path.with_extension("db-shm"));
    }

    #[tokio::test]
    async fn opening_database_applies_schema() {
        let path = test_database_path();

        let database = Database::open(&path).await.expect("database opens");
        database.migrate().await.expect("migration is idempotent");

        let mut rows = database
            .connection
            .query("SELECT version FROM schema_migrations ORDER BY version", ())
            .await
            .expect("migration row is queryable");
        let row = rows
            .next()
            .await
            .expect("migration query succeeds")
            .expect("migration row exists");

        assert_eq!(row.get::<i64>(0).expect("version is an integer"), 1);
        let row = rows
            .next()
            .await
            .expect("migration query succeeds")
            .expect("second migration row exists");
        assert_eq!(row.get::<i64>(0).expect("version is an integer"), 2);
        assert!(rows.next().await.expect("query succeeds").is_none());

        drop(database);
        remove_database_files(&path);
    }

    #[tokio::test]
    async fn lifecycle_rows_can_be_created_and_finished() {
        let path = test_database_path();
        let database = Database::open(&path).await.expect("database opens");
        let app_session_id = Uuid::new_v4();
        let recording_id = Uuid::new_v4();
        let started_at = chrono::Utc::now();

        database
            .create_app_session(app_session_id, started_at)
            .await
            .expect("app session is inserted");
        database
            .create_recording(
                recording_id,
                app_session_id,
                started_at,
                "{}",
                PathBuf::from("recordings/test").as_path(),
            )
            .await
            .expect("recording is inserted");
        database
            .finish_recording(recording_id, chrono::Utc::now(), "finished")
            .await
            .expect("recording is finished");
        database
            .finish_app_session(app_session_id, chrono::Utc::now(), "finished")
            .await
            .expect("app session is finished");
        database
            .create_marker(
                Uuid::new_v4(),
                recording_id,
                Some("test marker".to_string()),
                1234,
                started_at.timestamp_millis(),
            )
            .await
            .expect("marker is inserted");

        let recordings = database
            .list_recordings()
            .await
            .expect("recording history query succeeds");
        assert_eq!(recordings.len(), 1);
        assert_eq!(recordings[0].id, recording_id);
        assert_eq!(recordings[0].app_session_id, app_session_id);
        assert_eq!(recordings[0].status, "finished");

        let markers = database
            .list_markers(recording_id)
            .await
            .expect("marker history query succeeds");
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].recording_id, recording_id);
        assert_eq!(markers[0].label.as_deref(), Some("test marker"));
        assert_eq!(markers[0].position_ms, 1234);

        let clip = crate::models::ClipHistory {
            id: Uuid::new_v4(),
            recording_id,
            title: "2026-10-02_12-00-00.000".to_string(),
            path: "C:/Videos/2026-10-02_12-00-00.000.mp4".to_string(),
            created_at_ms: started_at.timestamp_millis(),
            status: "finished".to_string(),
        };
        database.create_clip(&clip).await.expect("clip is inserted");

        let recent_clips = database
            .list_recent_clips(10)
            .await
            .expect("recent clip query succeeds");
        assert_eq!(recent_clips.len(), 1);
        assert_eq!(recent_clips[0].id, clip.id);

        let mut rows = database
            .connection
            .query(
                "SELECT title, path, status FROM clips WHERE id = ?1",
                (clip.id.to_string(),),
            )
            .await
            .expect("clip query succeeds");
        let row = rows
            .next()
            .await
            .expect("clip query succeeds")
            .expect("clip exists");
        assert_eq!(row.get::<String>(0).expect("title is text"), clip.title);
        assert_eq!(row.get::<String>(1).expect("path is text"), clip.path);
        assert_eq!(row.get::<String>(2).expect("status is text"), "finished");

        let mut rows = database
            .connection
            .query(
                "SELECT status FROM app_sessions WHERE id = ?1",
                (app_session_id.to_string(),),
            )
            .await
            .expect("app session query succeeds");
        let row = rows
            .next()
            .await
            .expect("app session query succeeds")
            .expect("app session exists");
        assert_eq!(row.get::<String>(0).expect("status is text"), "finished");

        let mut rows = database
            .connection
            .query(
                "SELECT status FROM recordings WHERE id = ?1",
                (recording_id.to_string(),),
            )
            .await
            .expect("recording query succeeds");
        let row = rows
            .next()
            .await
            .expect("recording query succeeds")
            .expect("recording exists");
        assert_eq!(row.get::<String>(0).expect("status is text"), "finished");

        let mut rows = database
            .connection
            .query(
                "SELECT label, position_ms, created_at_ms FROM markers WHERE recording_id = ?1",
                (recording_id.to_string(),),
            )
            .await
            .expect("marker query succeeds");
        let row = rows
            .next()
            .await
            .expect("marker query succeeds")
            .expect("marker exists");
        assert_eq!(row.get::<String>(0).expect("label is text"), "test marker");
        assert_eq!(row.get::<i64>(1).expect("position is an integer"), 1234);
        assert_eq!(
            row.get::<i64>(2).expect("creation time is an integer"),
            started_at.timestamp_millis()
        );

        drop(database);
        remove_database_files(&path);
    }

    #[tokio::test]
    async fn clips_can_be_looked_up_renamed_and_deleted() {
        let path = test_database_path();
        let database = Database::open(&path).await.expect("database opens");
        let clip = crate::models::ClipHistory {
            id: Uuid::new_v4(),
            recording_id: Uuid::new_v4(),
            title: "original".into(),
            path: "C:/Videos/original.mp4".into(),
            created_at_ms: 1,
            status: "finished".into(),
        };

        database.create_clip(&clip).await.expect("clip is inserted");
        let loaded = database
            .get_clip(clip.id)
            .await
            .expect("clip query succeeds")
            .expect("clip exists");
        assert_eq!(loaded.title, "original");

        let renamed = crate::models::ClipHistory {
            title: "renamed".into(),
            path: "C:/Videos/renamed.mp4".into(),
            ..loaded
        };
        database
            .update_clip(&renamed)
            .await
            .expect("clip is renamed");
        let loaded = database
            .get_clip(clip.id)
            .await
            .expect("renamed clip query succeeds")
            .expect("renamed clip exists");
        assert_eq!(loaded.title, "renamed");
        assert_eq!(loaded.path, "C:/Videos/renamed.mp4");

        database
            .delete_clip(clip.id)
            .await
            .expect("clip row is deleted");
        assert!(
            database
                .get_clip(clip.id)
                .await
                .expect("deleted clip query succeeds")
                .is_none()
        );

        drop(database);
        remove_database_files(&path);
    }
}
