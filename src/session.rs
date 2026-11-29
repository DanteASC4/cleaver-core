use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::{Instant, SystemTime};
use tokio::sync::{mpsc, oneshot};
use uuid::{NoContext, Timestamp, Uuid};

use crate::{
    audio::AudioCaptureTarget,
    clip_preview,
    db::Database,
    fragment::FragStore,
    models::{ClipHistory, ClipSummary, MarkerDto, RecordingHistory},
    paths::PathMan,
    platform::ScreenCapture,
    playback::PlaybackSnapshot,
    recorder::{Marker, Recorder, RecorderCommand, RecordingSummary},
    settings::{RecordingSettings, VideoProfile},
};

impl MarkerDto {
    fn from_marker(recording_id: Uuid, marker: &Marker) -> Self {
        Self {
            id: marker.id(),
            recording_id,
            label: marker.label.clone(),
            position_ms: marker.position_ms(),
            created_at_ms: marker.created_at,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInfo {
    pub id: Uuid,
    pub started_at: DateTime<Utc>,
    pub profile: VideoProfile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreStatus {
    pub app_session_id: Uuid,
    pub active_run: Option<RunInfo>,
}

pub enum ExportType {
    Clip {
        duration_seconds: Option<f64>,
    },
    Range {
        start_seconds: f64,
        end_seconds: f64,
    },
}

pub enum CoreCommand {
    Start {
        respond: oneshot::Sender<Result<RunInfo, String>>,
    },
    Stop {
        respond: oneshot::Sender<Result<RecordingSummary, String>>,
    },
    Mark {
        label: Option<String>,
        respond: oneshot::Sender<Result<MarkerDto, String>>,
    },
    Snapshot {
        respond: oneshot::Sender<Option<PlaybackSnapshot>>,
    },
    Manifest {
        respond: oneshot::Sender<Option<String>>,
    },
    InitSegment {
        respond: oneshot::Sender<Option<Vec<u8>>>,
    },
    AudioInitSegment {
        respond: oneshot::Sender<Option<Vec<u8>>>,
    },
    Segment {
        id: String,
        respond: oneshot::Sender<Option<Vec<u8>>>,
    },
    Thumbnail {
        id: String,
        respond: oneshot::Sender<Option<Vec<u8>>>,
    },
    AudioSegment {
        id: String,
        respond: oneshot::Sender<Option<Vec<u8>>>,
    },
    Export {
        etype: ExportType,
        respond: oneshot::Sender<Result<Option<ClipSummary>, String>>,
    },
    GetSettings {
        respond: oneshot::Sender<RecordingSettings>,
    },
    UpdateSettings {
        settings: RecordingSettings,
        respond: oneshot::Sender<Result<RecordingSettings, String>>,
    },
    Status {
        respond: oneshot::Sender<Option<CoreStatus>>,
    },
    ListRecordings {
        respond: oneshot::Sender<Result<Vec<RecordingHistory>, String>>,
    },
    ListMarkers {
        recording_id: Uuid,
        respond: oneshot::Sender<Result<Vec<MarkerDto>, String>>,
    },
    ListRecentClips {
        limit: u32,
        respond: oneshot::Sender<Result<Vec<ClipSummary>, String>>,
    },
    RenameClip {
        clip_id: Uuid,
        title: String,
        respond: oneshot::Sender<Result<Option<ClipSummary>, String>>,
    },
    DeleteClip {
        clip_id: Uuid,
        respond: oneshot::Sender<Result<bool, String>>,
    },
    Quit,
}

pub struct AppSession {
    pub id: Uuid,
    pub settings: RecordingSettings,
}

pub struct ActiveRecording {
    pub recording_id: Uuid,
    pub recording_started_instant: Instant,
    pub recording_started_utc: DateTime<Utc>,
    pub profile: VideoProfile,
    pub command_tx: mpsc::Sender<RecorderCommand>,
    pub task: tokio::task::JoinHandle<Result<RecordingSummary, String>>,
}

pub struct SessionMan {
    pub session_started_instant: Instant,
    pub session_started_utc: DateTime<Utc>,
    pub app_session: AppSession,
    pub shared_pathman: PathMan,
    database: Database,
    pub active: Option<ActiveRecording>,
}

impl SessionMan {
    pub async fn new() -> Result<Self, String> {
        let ts = Timestamp::from_unix(
            NoContext,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("Impossible?")
                .as_secs(),
            1234,
        );
        let sess_id = Uuid::new_v7(ts);

        let pathman = PathMan::new(&sess_id.to_string());
        let rec_settings = RecordingSettings::new(&pathman.settings_path.to_string_lossy());
        let database = Database::open(&pathman.db_path)
            .await
            .map_err(|e| format!("Database initialization failed: {e}"))?;
        let session_started_instant = Instant::now();
        let session_started_utc: DateTime<Utc> = SystemTime::now().into();
        database
            .create_app_session(sess_id, session_started_utc)
            .await
            .map_err(|e| format!("App-session persistence failed: {e}"))?;

        Ok(Self {
            // active_recorder: None,
            // session_id: sess_id,
            session_started_instant,
            session_started_utc,
            app_session: AppSession {
                id: sess_id,
                settings: rec_settings,
            },
            shared_pathman: pathman,
            database,
            active: None,
        })
    }

    // TODO: Can I just pass &profile instead of cloning it?
    async fn start(&mut self) -> Result<RunInfo, String> {
        if self.active.is_some() {
            return Err("Already recording".into());
        }

        let audio_target = AudioCaptureTarget::Desktop;

        let profile = VideoProfile::from_settings(
            self.app_session.settings.quality,
            self.app_session.settings.framerate,
            self.app_session.settings.encoder,
        );
        let screen_capture =
            ScreenCapture::new_sized(profile.width, profile.height, profile.framerate)?;

        let fragments = FragStore::new(self.app_session.settings.record_duration);
        let audio_fragments = FragStore::new(self.app_session.settings.record_duration);

        let ts = Timestamp::from_unix(
            NoContext,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("Impossible?")
                .as_secs(),
            1234,
        );
        let rec_id = Uuid::new_v7(ts);
        let active_recording_paths = self
            .shared_pathman
            .make_recording_paths(&rec_id.to_string());
        let fragment_root = active_recording_paths.frag_root.clone();
        std::fs::create_dir_all(&fragment_root)
            .map_err(|e| format!("Recording directory creation failed: {e}"))?;

        let (command_tx, command_rx) = mpsc::channel(32);
        let recording_started_instant = Instant::now();
        let recording_started_utc = std::time::SystemTime::now().into();
        let recorder = Recorder::new(
            active_recording_paths,
            recording_started_instant,
            screen_capture,
            fragments,
            audio_fragments,
            profile.clone(),
            audio_target,
            self.app_session.id.clone().to_string(),
            self.app_session.settings.generate_thumbnails,
        );

        let settings_json = serde_json::to_string(&self.app_session.settings)
            .map_err(|e| format!("Recording settings serialization failed: {e}"))?;
        self.database
            .create_recording(
                rec_id,
                self.app_session.id,
                recording_started_utc,
                &settings_json,
                &fragment_root,
            )
            .await
            .map_err(|e| format!("Recording persistence failed: {e}"))?;

        let task = tokio::spawn(recorder.run(command_rx));

        self.active = Some(ActiveRecording {
            recording_id: rec_id,
            recording_started_instant,
            recording_started_utc,
            profile: profile.clone(),
            command_tx,
            task,
        });

        Ok(RunInfo {
            id: rec_id,
            started_at: recording_started_utc,
            profile,
        })
    }

    async fn stop(&mut self) -> Result<RecordingSummary, String> {
        let session = self
            .active
            .take()
            .ok_or_else(|| "Not recording".to_string())?;
        let recording_id = session.recording_id;

        if session
            .command_tx
            .send(RecorderCommand::Stop)
            .await
            .is_err()
        {
            if let Err(error) = self
                .database
                .finish_recording(recording_id, SystemTime::now().into(), "failed")
                .await
            {
                crate::error_log::log_error("failed recording status persistence", error);
            }
            return Err("Recorder command channel closed".to_string());
        }

        let summary = match session.task.await {
            Ok(Ok(summary)) => summary,
            Ok(Err(error)) => {
                if let Err(persistence_error) = self
                    .database
                    .finish_recording(recording_id, SystemTime::now().into(), "failed")
                    .await
                {
                    crate::error_log::log_error(
                        "failed recording status persistence",
                        persistence_error,
                    );
                }
                return Err(error);
            }
            Err(error) => {
                if let Err(persistence_error) = self
                    .database
                    .finish_recording(recording_id, SystemTime::now().into(), "failed")
                    .await
                {
                    crate::error_log::log_error(
                        "failed recording status persistence",
                        persistence_error,
                    );
                }
                return Err(format!("Recorder task failed: {error}"));
            }
        };

        self.database
            .finish_recording(recording_id, SystemTime::now().into(), "finished")
            .await
            .map_err(|e| format!("Recording finalization persistence failed: {e}"))?;

        Ok(summary)
    }

    async fn update_settings(
        &mut self,
        settings: RecordingSettings,
    ) -> Result<RecordingSettings, String> {
        settings.validate()?;
        serde_json::to_string(&settings)
            .map_err(|e| format!("Settings serialization failed: {e}"))?;

        let restart_recording = self.active.is_some()
            && !self.app_session.settings.matches_ignoring_clip_duration(&settings);
        if restart_recording {
            self.stop().await?;
        }

        settings
            .save_to(&self.shared_pathman.settings_path.to_string_lossy())
            .map_err(|e| format!("Settings persistence failed: {e}"))?;
        self.app_session.settings = settings.clone();

        if restart_recording {
            self.start().await?;
        }

        Ok(settings)
    }

    async fn clip_summary(&self, clip: ClipHistory) -> ClipSummary {
        let preview_thumbnail_count = clip_preview::count_clip_previews(
            &self.shared_pathman.clip_thumbnail_dir(clip.id),
        )
        .await;
        ClipSummary {
            clip,
            preview_thumbnail_count,
        }
    }

    async fn rename_clip(
        &self,
        clip_id: Uuid,
        title: String,
    ) -> Result<Option<ClipSummary>, String> {
        let Some(mut clip) = self
            .database
            .get_clip(clip_id)
            .await
            .map_err(|error| format!("Clip lookup failed: {error}"))?
        else {
            return Ok(None);
        };

        let old_path = std::path::PathBuf::from(&clip.path);
        let requested_name = std::path::Path::new(&title).file_name();
        if requested_name != Some(std::ffi::OsStr::new(&title)) {
            return Err("Clip title must be a filename without path separators".into());
        }

        let parent = old_path
            .parent()
            .ok_or_else(|| "Clip path has no parent directory".to_string())?;
        let mut new_file_name = std::ffi::OsString::from(&title);
        if let Some(extension) = old_path.extension() {
            new_file_name.push(".");
            new_file_name.push(extension);
        }
        let new_path = parent.join(new_file_name);

        if old_path != new_path
            && tokio::fs::try_exists(&new_path)
                .await
                .map_err(|error| format!("Checking clip destination failed: {error}"))?
        {
            return Err("A clip with that name already exists".into());
        }

        let moved = old_path != new_path;
        if moved {
            tokio::fs::rename(&old_path, &new_path)
                .await
                .map_err(|error| format!("Renaming clip file failed: {error}"))?;
        }

        clip.title = title;
        clip.path = new_path.to_string_lossy().into_owned();
        if let Err(error) = self.database.update_clip(&clip).await {
            if moved {
                if let Err(rollback_error) = tokio::fs::rename(&new_path, &old_path).await {
                    crate::error_log::log_error(
                        "clip rename rollback",
                        format!("{rollback_error}; original DB error: {error}"),
                    );
                }
            }
            return Err(format!("Clip rename persistence failed: {error}"));
        }

        Ok(Some(self.clip_summary(clip).await))
    }

    async fn delete_clip(&self, clip_id: Uuid) -> Result<bool, String> {
        let Some(clip) = self
            .database
            .get_clip(clip_id)
            .await
            .map_err(|error| format!("Clip lookup failed: {error}"))?
        else {
            return Ok(false);
        };

        let old_path = std::path::PathBuf::from(&clip.path);
        let tombstone_path =
            old_path.with_file_name(format!(".clip-delete-{}.tmp", Uuid::new_v4()));
        let moved = match tokio::fs::rename(&old_path, &tombstone_path).await {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(format!("Staging clip deletion failed: {error}")),
        };

        if let Err(error) = self.database.delete_clip(clip_id).await {
            if moved {
                if let Err(rollback_error) = tokio::fs::rename(&tombstone_path, &old_path).await {
                    crate::error_log::log_error(
                        "clip deletion rollback",
                        format!("{rollback_error}; original DB error: {error}"),
                    );
                }
            }
            return Err(format!("Clip deletion persistence failed: {error}"));
        }

        if moved {
            if let Err(error) = tokio::fs::remove_file(&tombstone_path).await {
                crate::error_log::log_error("clip deletion cleanup", error);
            }
        }

        if let Err(error) =
            tokio::fs::remove_dir_all(self.shared_pathman.clip_thumbnail_dir(clip_id)).await
        {
            if error.kind() != std::io::ErrorKind::NotFound {
                crate::error_log::log_error("clip preview cleanup", error);
            }
        }

        Ok(true)
    }

    pub async fn run(mut self, mut command_rx: mpsc::Receiver<CoreCommand>) -> Result<(), String> {
        while let Some(command) = command_rx.recv().await {
            match command {
                CoreCommand::Start { respond } => {
                    let result = self.start().await;
                    let _ = respond.send(result);
                }
                CoreCommand::Stop { respond } => {
                    let result = self.stop().await;
                    let _ = respond.send(result);
                }
                CoreCommand::Mark { label, respond } => {
                    let Some(active) = self.active.as_ref() else {
                        let _ = respond.send(Err("Not recording".to_string()));
                        continue;
                    };
                    let recording_id = active.recording_id;
                    let command_tx = active.command_tx.clone();
                    let (resp_tx, resp_rx) = oneshot::channel();

                    if command_tx
                        .send(RecorderCommand::Mark {
                            respond: resp_tx,
                            label,
                        })
                        .await
                        .is_err()
                    {
                        let _ = respond.send(Err("Recorder command channel closed".to_string()));
                        continue;
                    }

                    match resp_rx.await {
                        Ok(Ok(marker)) => {
                            let persistence_result = self
                                .database
                                .create_marker(
                                    marker.id(),
                                    recording_id,
                                    marker.label.clone(),
                                    marker.position_ms(),
                                    marker.created_at,
                                )
                                .await;

                            match persistence_result {
                                Ok(()) => {
                                    let _ = respond
                                        .send(Ok(MarkerDto::from_marker(recording_id, &marker)));
                                }
                                Err(error) => {
                                    let _ = respond
                                        .send(Err(format!("Marker persistence failed: {error}")));
                                }
                            }
                        }
                        Ok(Err(error)) => {
                            let _ = respond.send(Err(error));
                        }
                        Err(error) => {
                            let _ = respond
                                .send(Err(format!("Recorder marker response failed: {error}")));
                        }
                    }
                }
                CoreCommand::Snapshot { respond } => {
                    todo!("Consider if this command is needed")
                }
                CoreCommand::Manifest { respond } => {
                    if let Some(rec_task) = &self.active {
                        let (resp_tx, resp_rx) = oneshot::channel();
                        if rec_task
                            .command_tx
                            .send(RecorderCommand::Manifest {
                                respond: resp_tx,
                                started_ts: rec_task.recording_started_utc,
                            })
                            .await
                            .is_err()
                        {
                            let _ = respond.send(None);
                            continue;
                        }
                        let result = resp_rx.await.unwrap_or(None);
                        let _ = respond.send(result);
                    } else {
                        let _ = respond.send(None);
                    }
                }
                CoreCommand::InitSegment { respond } => {
                    if let Some(rec_task) = &self.active {
                        let (resp_tx, resp_rx) = oneshot::channel();
                        if rec_task
                            .command_tx
                            .send(RecorderCommand::InitSegment { respond: resp_tx })
                            .await
                            .is_err()
                        {
                            let _ = respond.send(None);
                            continue;
                        }
                        let result = resp_rx.await.unwrap_or(None);
                        let _ = respond.send(result);
                    } else {
                        let _ = respond.send(None);
                    }
                }
                CoreCommand::AudioInitSegment { respond } => {
                    if let Some(rec_task) = &self.active {
                        let (resp_tx, resp_rx) = oneshot::channel();
                        if rec_task
                            .command_tx
                            .send(RecorderCommand::AudioInitSegment { respond: resp_tx })
                            .await
                            .is_err()
                        {
                            let _ = respond.send(None);
                            continue;
                        }
                        let result = resp_rx.await.unwrap_or(None);
                        let _ = respond.send(result);
                    } else {
                        let _ = respond.send(None);
                    }
                }
                CoreCommand::Segment { id, respond } => {
                    if let Some(rec_task) = &self.active {
                        let (resp_tx, resp_rx) = oneshot::channel();
                        if rec_task
                            .command_tx
                            .send(RecorderCommand::SingleSegment {
                                id,
                                respond: resp_tx,
                            })
                            .await
                            .is_err()
                        {
                            let _ = respond.send(None);
                            continue;
                        }
                        let result = resp_rx.await.unwrap_or(None);
                        let _ = respond.send(result);
                    } else {
                        let _ = respond.send(None);
                    }
                }
                CoreCommand::Thumbnail { id, respond } => {
                    if let Some(rec_task) = &self.active {
                        let (resp_tx, resp_rx) = oneshot::channel();
                        if rec_task
                            .command_tx
                            .send(RecorderCommand::ThumbnailSegment {
                                id,
                                respond: resp_tx,
                            })
                            .await
                            .is_err()
                        {
                            let _ = respond.send(None);
                            continue;
                        }
                        let result = resp_rx.await.unwrap_or(None);
                        let _ = respond.send(result);
                    } else {
                        let _ = respond.send(None);
                    }
                }
                CoreCommand::AudioSegment { id, respond } => {
                    if let Some(rec_task) = &self.active {
                        let (resp_tx, resp_rx) = oneshot::channel();
                        if rec_task
                            .command_tx
                            .send(RecorderCommand::SingleAudioSegment {
                                id,
                                respond: resp_tx,
                            })
                            .await
                            .is_err()
                        {
                            let _ = respond.send(None);
                            continue;
                        }
                        let result = resp_rx.await.unwrap_or(None);
                        let _ = respond.send(result);
                    } else {
                        let _ = respond.send(None);
                    }
                }
                CoreCommand::Export { etype, respond } => {
                    let Some(active) = self.active.as_ref() else {
                        let _ = respond.send(Err("Not recording".to_string()));
                        continue;
                    };
                    let recording_id = active.recording_id;
                    let command_tx = active.command_tx.clone();
                    let (resp_tx, resp_rx) = oneshot::channel();
                    let (duration_seconds, start_seconds, end_seconds) = match etype {
                        ExportType::Clip { duration_seconds } => (
                            Some(duration_seconds.unwrap_or_else(|| {
                                self.app_session.settings.clip_duration.as_secs_f64()
                            })),
                            None,
                            None,
                        ),
                        ExportType::Range {
                            start_seconds,
                            end_seconds,
                        } => (None, Some(start_seconds), Some(end_seconds)),
                    };

                    if command_tx
                        .send(RecorderCommand::Clip {
                            duration_seconds,
                            start_seconds,
                            end_seconds,
                            respond: resp_tx,
                        })
                        .await
                        .is_err()
                    {
                        let _ = respond.send(Err("Recorder command channel closed".to_string()));
                        continue;
                    }

                    let database = self.database.clone();
                    let clip_id = Uuid::new_v4();
                    let preview_dir = self.shared_pathman.clip_thumbnail_dir(clip_id);
                    tokio::spawn(async move {
                        let result: Result<Option<ClipSummary>, String> = match resp_rx.await {
                            Ok(Ok(Some(path))) => {
                                let path_buf = std::path::PathBuf::from(&path);
                                let title = path_buf
                                    .file_stem()
                                    .and_then(|value| value.to_str())
                                    .unwrap_or("clip")
                                    .to_string();
                                let created_at: DateTime<Utc> = SystemTime::now().into();
                                let clip = ClipHistory {
                                    id: clip_id,
                                    recording_id,
                                    title,
                                    path,
                                    created_at_ms: created_at.timestamp_millis(),
                                    status: "finished".to_string(),
                                };

                                match database.create_clip(&clip).await {
                                    Ok(()) => {
                                        let clip_path = std::path::PathBuf::from(&clip.path);
                                        tokio::spawn(async move {
                                            if let Err(error) = clip_preview::write_clip_previews(
                                                &clip_path,
                                                &preview_dir,
                                            )
                                            .await
                                            {
                                                crate::error_log::log_error(
                                                    "clip preview generation",
                                                    error,
                                                );
                                            }
                                        });
                                        Ok(Some(ClipSummary {
                                            clip,
                                            preview_thumbnail_count: 0,
                                        }))
                                    }
                                    Err(error) => Err(format!("Clip persistence failed: {error}")),
                                }
                            }
                            Ok(Ok(None)) => Ok(None),
                            Ok(Err(error)) => Err(error),
                            Err(error) => Err(format!("Clip export response failed: {error}")),
                        };

                        let _ = respond.send(result);
                    });
                }
                CoreCommand::GetSettings { respond } => {
                    let _ = respond.send(self.app_session.settings.clone());
                }
                CoreCommand::UpdateSettings { settings, respond } => {
                    let result = self.update_settings(settings).await;
                    let _ = respond.send(result);
                }
                CoreCommand::Status { respond } => {
                    if let Some(active) = &self.active {
                        let info = RunInfo {
                            id: active.recording_id,
                            started_at: active.recording_started_utc,
                            profile: active.profile.clone(),
                        };
                        let core_status = CoreStatus {
                            app_session_id: self.app_session.id,
                            active_run: Some(info),
                        };
                        let _ = respond.send(Some(core_status));
                    } else {
                        let _ = respond.send(None);
                    }
                }
                CoreCommand::ListRecordings { respond } => {
                    let result = self
                        .database
                        .list_recordings()
                        .await
                        .map_err(|e| format!("Recording history query failed: {e}"));
                    let _ = respond.send(result);
                }
                CoreCommand::ListMarkers {
                    recording_id,
                    respond,
                } => {
                    let result = self
                        .database
                        .list_markers(recording_id)
                        .await
                        .map_err(|e| format!("Marker history query failed: {e}"));
                    let _ = respond.send(result);
                }
                CoreCommand::ListRecentClips { limit, respond } => {
                    let result = match self.database.list_recent_clips(limit).await {
                        Ok(clips) => {
                            let mut summaries = Vec::with_capacity(clips.len());
                            for clip in clips {
                                summaries.push(self.clip_summary(clip).await);
                            }
                            Ok(summaries)
                        }
                        Err(error) => Err(format!("Recent clip query failed: {error}")),
                    };
                    let _ = respond.send(result);
                }
                CoreCommand::RenameClip {
                    clip_id,
                    title,
                    respond,
                } => {
                    let result = self.rename_clip(clip_id, title).await;
                    let _ = respond.send(result);
                }
                CoreCommand::DeleteClip { clip_id, respond } => {
                    let result = self.delete_clip(clip_id).await;
                    let _ = respond.send(result);
                }
                CoreCommand::Quit => {
                    if self.active.is_some() {
                        self.stop().await?;
                    }
                    break;
                }
            }
        }

        self.database
            .finish_app_session(self.app_session.id, SystemTime::now().into(), "finished")
            .await
            .map_err(|e| format!("App-session finalization persistence failed: {e}"))?;

        Ok(())
    }
}
