use chrono::Utc;
use colored::Colorize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::time;
use uuid::Uuid;

use crate::REVISION;
use crate::audio::AudioCaptureTarget;
use crate::capture::{ClipPayload, ClipTrimRange, ExportMan, FFmpegWriter, Metrics};
use crate::error_log;
use crate::fragment::{FragStore, Fragment, TrackKind};
use crate::manifest::{ManifestRenderer, ManifestTracker};
use crate::paths::{PathMan, RecordingPaths};
use crate::platform::{CaptureError, ScreenCapture};
use crate::playback::{AudioTrackProfile, PlaybackSnapshot, VideoTrackProfile};
use crate::settings::VideoProfile;

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const PACING_LOG_INTERVAL: Duration = Duration::from_secs(10);
const CAPTURE_RESTART_INTERVAL: Duration = Duration::from_secs(2);
const CAPTURE_PROBLEM_LOG_INTERVAL: Duration = Duration::from_secs(30);
/// Longest stall that is caught up frame by frame, so a slow encoder or disk never costs video
/// time. Longer gaps, such as system sleep, are cut out of both tracks instead of being encoded.
const MAX_TIMELINE_CATCHUP: Duration = Duration::from_secs(30);
/// Longest wait for an in-flight clip export when the recording stops.
const CLIP_DRAIN_TIMEOUT: Duration = Duration::from_secs(60);

/// Video slot `n` is due at `origin + n / fps`, so the video timeline always follows wall-clock
/// time. Capture only delivers frames when the desktop changes, so a slot without a new frame
/// repeats the newest one.
struct FrameClock {
    origin: Instant,
    fps: u64,
    slots_written: u64,
    latest: Option<Arc<Vec<u8>>>,
    fresh_slots: u64,
    repeated_slots: u64,
    capture_errors: u64,
    capture_restarts: u64,
    writer_blocked: Duration,
    max_lateness: Duration,
    last_logged: Instant,
}

impl FrameClock {
    fn new(origin: Instant, fps: u64) -> Self {
        Self {
            origin,
            fps,
            slots_written: 0,
            latest: None,
            fresh_slots: 0,
            repeated_slots: 0,
            capture_errors: 0,
            capture_restarts: 0,
            writer_blocked: Duration::ZERO,
            max_lateness: Duration::ZERO,
            last_logged: origin,
        }
    }

    fn slots_due(&self, now: Instant) -> u64 {
        let elapsed = now.saturating_duration_since(self.origin).as_nanos();
        let slots = elapsed * u128::from(self.fps) / 1_000_000_000;
        u64::try_from(slots).unwrap_or(u64::MAX).saturating_add(1)
    }

    fn slot_time(&self, slot: u64) -> Instant {
        let nanos = u128::from(slot) * 1_000_000_000 / u128::from(self.fps);
        self.origin + Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
    }

    fn collapse_long_stall(&mut self, now: Instant) {
        let max_slots = self.fps * MAX_TIMELINE_CATCHUP.as_secs();
        let deficit = self.slots_due(now).saturating_sub(self.slots_written);
        if deficit > max_slots {
            let excess = deficit - max_slots;
            let shift = self.slot_time(excess).duration_since(self.origin);
            self.origin += shift;
            error_log::log_info(
                "video-pacing",
                format!(
                    "collapsed {:.3}s of video after a stall longer than {}s",
                    excess as f64 / self.fps as f64,
                    MAX_TIMELINE_CATCHUP.as_secs(),
                ),
            );
        }
    }

    fn describe(&self, now: Instant) -> String {
        let elapsed = now.saturating_duration_since(self.origin).as_secs_f64();
        let effective_fps = if elapsed > 0.0 {
            self.slots_written as f64 / elapsed
        } else {
            0.0
        };
        format!(
            "slots={} elapsed_s={elapsed:.1} effective_fps={effective_fps:.2} fresh={} repeated={} max_lateness_ms={:.1} writer_blocked_ms={:.1} capture_errors={} capture_restarts={}",
            self.slots_written,
            self.fresh_slots,
            self.repeated_slots,
            self.max_lateness.as_secs_f64() * 1000.0,
            self.writer_blocked.as_secs_f64() * 1000.0,
            self.capture_errors,
            self.capture_restarts,
        )
    }

    fn maybe_log(&mut self, now: Instant) {
        if now.duration_since(self.last_logged) >= PACING_LOG_INTERVAL {
            self.last_logged = now;
            error_log::log_info("video-pacing", self.describe(now));
        }
    }
}

/// Where a clip starts on the recording timeline: the earlier of the two tracks' first fragments.
fn clip_origin_seconds(video: &[Fragment], audio: &[Fragment]) -> Option<f64> {
    let video_start = video.first()?.time_range_seconds()?.0;
    let audio_start = audio.first()?.time_range_seconds()?.0;
    Some(video_start.min(audio_start))
}

#[derive(Debug, Clone)]
pub struct Marker {
    id: Uuid,
    pub label: Option<String>,
    pub position: Duration,
    pub created_at: i64,
}

impl Marker {
    pub fn id(&self) -> Uuid {
        self.id
    }

    pub fn position_ms(&self) -> i64 {
        i64::try_from(self.position.as_millis()).unwrap_or(i64::MAX)
    }
}

pub struct RecordingSummary {
    pub markers: Vec<Marker>,
    pub frags: FragStore,
    pub audio_frags: FragStore,
    pub metrics: Metrics,
}

pub struct RecorderHandle {
    command_tx: tokio::sync::mpsc::Sender<RecorderCommand>,
    task: tokio::task::JoinHandle<Result<RecordingSummary, String>>,
}

enum ClipEvent {
    SourcesStaged {
        video_pins: Vec<String>,
        audio_pins: Vec<String>,
    },
    Finished {
        result: Result<Option<String>, String>,
        respond: oneshot::Sender<Result<Option<String>, String>>,
        video_pins: Vec<String>,
        audio_pins: Vec<String>,
    },
}

pub enum RecorderCommand {
    Status {
        respond: oneshot::Sender<()>,
    },
    Mark {
        label: Option<String>,
        respond: oneshot::Sender<Result<Marker, String>>, // TODO - replace String with "RecorderError"
    },
    Snapshot {
        respond: oneshot::Sender<Option<PlaybackSnapshot>>,
    },
    Manifest {
        started_ts: chrono::DateTime<chrono::Utc>,
        respond: oneshot::Sender<Option<String>>,
    },
    InitSegment {
        respond: oneshot::Sender<Option<Vec<u8>>>,
    },
    AudioInitSegment {
        respond: oneshot::Sender<Option<Vec<u8>>>,
    },
    SingleSegment {
        id: String,
        respond: oneshot::Sender<Option<Vec<u8>>>,
    },
    ThumbnailSegment {
        id: String,
        respond: oneshot::Sender<Option<Vec<u8>>>,
    },
    SingleAudioSegment {
        id: String,
        respond: oneshot::Sender<Option<Vec<u8>>>,
    },
    Clip {
        duration_seconds: Option<f64>,
        start_seconds: Option<f64>,
        end_seconds: Option<f64>,
        respond: oneshot::Sender<Result<Option<String>, String>>,
    },
    Export {
        respond: oneshot::Sender<Result<(), String>>,
        length: Duration,
    },
    Stop,
}

pub struct Recorder {
    recording_paths: RecordingPaths,
    recording_started: std::time::Instant,
    screen_capture: ScreenCapture,
    fragment_store: FragStore,
    audio_fragment_store: FragStore,
    width: usize,
    height: usize,
    marks: Vec<Marker>,
    profile: VideoProfile,
    audio_target: AudioCaptureTarget,
    session_id: String,
    snapshot: Option<PlaybackSnapshot>,
    generate_thumbnails: bool,
    clipping: bool,
    capture_problem_logged_at: Option<Instant>,
    capture_restart_attempt: Option<Instant>,
}

impl Recorder {
    pub fn new(
        recording_paths: RecordingPaths,
        recording_started: std::time::Instant,
        screen_capture: ScreenCapture,
        frag_store: FragStore,
        audio_frag_store: FragStore,
        profile: VideoProfile,
        audio_target: AudioCaptureTarget,
        session_id: String,
        generate_thumbnails: bool,
    ) -> Self {
        let (width, height) = screen_capture.geometry();
        Self {
            recording_paths,
            recording_started,
            screen_capture,
            fragment_store: frag_store,
            audio_fragment_store: audio_frag_store,
            width,
            height,
            marks: Vec::new(),
            profile,
            audio_target,
            session_id,
            snapshot: None,
            generate_thumbnails,
            clipping: false,
            capture_problem_logged_at: None,
            capture_restart_attempt: None,
        }
    }

    fn snapshot(
        &mut self,
        vtp: VideoTrackProfile,
        atp: Option<AudioTrackProfile>,
    ) -> PlaybackSnapshot {
        let live = true;

        let snap = PlaybackSnapshot::new(
            &self.session_id.clone(),
            REVISION.load(std::sync::atomic::Ordering::Relaxed),
            live,
            vtp,
            self.fragment_store.clone(),
            atp,
            Some(self.audio_fragment_store.clone()),
        );
        // let snap = PlaybackSnapshot::new(
        //     REVISION.load(std::sync::atomic::Ordering::Relaxed),
        //     live,
        //     &self.session_id.clone().to_string(),
        //     self.fragment_store.clone(),
        //     rep_id,
        //     vtp.codec,
        //     vtp.mime_type,
        //     self.width as u32,
        //     self.height as u32,
        //     self.fps,
        //     None, // TODO where should this come from?
        //     1,    // TODO where should this come from?
        // );

        self.snapshot = Some(snap.clone());
        snap
    }

    fn write_retained_manifest(&self, snapshot: &PlaybackSnapshot) -> Result<(), String> {
        let video_fragments = self.fragment_store.snapshot();
        if video_fragments.is_empty() {
            return Ok(());
        }

        let manifest = ManifestRenderer::new_retained_file(
            snapshot,
            video_fragments,
            self.audio_fragment_store.snapshot(),
        );
        let path = self.recording_paths.retained_manifest_path();
        let temporary_path = path.with_extension("tmp.mpd");
        if let Err(error) = std::fs::write(&temporary_path, manifest) {
            let _ = std::fs::remove_file(&temporary_path);
            return Err(format!(
                "Failed to write retained manifest {}: {error}",
                path.display()
            ));
        }

        if let Err(error) = std::fs::rename(&temporary_path, &path) {
            let _ = std::fs::remove_file(&temporary_path);
            return Err(format!(
                "Failed to publish retained manifest {}: {error}",
                path.display()
            ));
        }

        Ok(())
    }

    fn select_clip_fragments(
        &self,
        duration_seconds: Option<f64>,
        start_seconds: Option<f64>,
        end_seconds: Option<f64>,
    ) -> Result<(Vec<Fragment>, Vec<Fragment>, Option<ClipTrimRange>), String> {
        Self::select_clip_fragments_from_stores(
            &self.fragment_store,
            &self.audio_fragment_store,
            duration_seconds,
            start_seconds,
            end_seconds,
        )
    }

    fn ensure_contiguous_clip_range(
        track_name: &str,
        fragments: &[Fragment],
        start_seconds: f64,
        end_seconds: f64,
    ) -> Result<(), String> {
        let Some(first) = fragments.first() else {
            return Err(format!("No {track_name} fragments overlap the clip range"));
        };
        let (first_start, mut previous_end) = first
            .time_range_seconds()
            .ok_or_else(|| format!("Invalid {track_name} fragment timing"))?;
        if first_start > start_seconds + 0.001 {
            return Err(format!(
                "Clip start falls in a gap in retained {track_name}"
            ));
        }

        for fragment in &fragments[1..] {
            let (next_start, next_end) = fragment
                .time_range_seconds()
                .ok_or_else(|| format!("Invalid {track_name} fragment timing"))?;
            if next_start > previous_end + 0.001 {
                return Err(format!(
                    "Clip range contains a gap in retained {track_name} ({previous_end:.3}..{next_start:.3} seconds)"
                ));
            }
            previous_end = previous_end.max(next_end);
        }

        if previous_end < end_seconds - 0.001 {
            return Err(format!("Clip end falls in a gap in retained {track_name}"));
        }

        Ok(())
    }

    fn select_clip_fragments_from_stores(
        video_store: &FragStore,
        audio_store: &FragStore,
        duration_seconds: Option<f64>,
        start_seconds: Option<f64>,
        end_seconds: Option<f64>,
    ) -> Result<(Vec<Fragment>, Vec<Fragment>, Option<ClipTrimRange>), String> {
        let (video_start, video_end) = video_store
            .time_range_seconds()
            .ok_or_else(|| "No video fragments are available for clip export".to_string())?;
        let (audio_start, audio_end) = audio_store
            .time_range_seconds()
            .ok_or_else(|| "No audio fragments are available for clip export".to_string())?;
        let available_start = video_start.max(audio_start);
        let available_end = video_end.min(audio_end);
        if available_start >= available_end {
            return Err("No overlapping video and audio are available for clip export".into());
        }

        let (start_seconds, end_seconds) = match (duration_seconds, start_seconds, end_seconds) {
            (Some(duration), None, None) => {
                if !duration.is_finite() || duration <= 0.0 {
                    return Err("Clip duration must be a positive number of seconds".into());
                }
                (
                    (available_end - duration).max(available_start),
                    available_end,
                )
            }
            (None, Some(start), Some(end)) => {
                if !start.is_finite() || !end.is_finite() || start < 0.0 || end <= start {
                    return Err("Clip range must have a non-negative start before its end".into());
                }
                if start < available_start || end > available_end {
                    return Err(format!(
                        "Clip range is no longer available; retained range is {available_start:.3}..{available_end:.3} seconds"
                    ));
                }
                (start, end)
            }
            _ => return Err("Invalid clip export arguments".into()),
        };

        let video_fragments = video_store
            .get_overlapping_range_seconds(start_seconds, end_seconds)
            .into_iter()
            .collect::<Vec<_>>();
        let audio_fragments = audio_store
            .get_overlapping_range_seconds(start_seconds, end_seconds)
            .into_iter()
            .collect::<Vec<_>>();
        let Some(video_first) = video_fragments.first() else {
            return Err("No video fragments overlap the requested clip range".into());
        };
        let Some(audio_first) = audio_fragments.first() else {
            return Err("No audio fragments overlap the requested clip range".into());
        };
        Self::ensure_contiguous_clip_range("video", &video_fragments, start_seconds, end_seconds)?;
        Self::ensure_contiguous_clip_range("audio", &audio_fragments, start_seconds, end_seconds)?;
        let video_source_start = video_first
            .time_range_seconds()
            .ok_or_else(|| "Invalid video fragment timing".to_string())?
            .0;
        let audio_source_start = audio_first
            .time_range_seconds()
            .ok_or_else(|| "Invalid audio fragment timing".to_string())?
            .0;
        let source_start = video_source_start.min(audio_source_start);
        let trim_from = start_seconds - source_start;
        if trim_from < -0.001 {
            return Err("Clip start falls in a gap in the retained media".into());
        }

        let video_last = video_fragments
            .last()
            .expect("video fragments were checked");
        let audio_last = audio_fragments
            .last()
            .expect("audio fragments were checked");
        let video_source_end = video_last
            .time_range_seconds()
            .ok_or_else(|| "Invalid video fragment timing".to_string())?
            .1;
        let audio_source_end = audio_last
            .time_range_seconds()
            .ok_or_else(|| "Invalid audio fragment timing".to_string())?
            .1;
        let source_end = video_source_end.min(audio_source_end);
        if end_seconds > source_end + 0.001 {
            return Err("Clip end falls in a gap in the retained media".into());
        }

        let trim =
            (trim_from > 0.001 || end_seconds < source_end - 0.001).then_some(ClipTrimRange {
                from_seconds: trim_from.max(0.0),
                duration_seconds: end_seconds - start_seconds,
            });

        Ok((video_fragments, audio_fragments, trim))
    }

    fn refresh_fragment_stores(&mut self, tracker: &mut ManifestTracker) {
        let result = tracker.refresh(
            &self.fragment_store.frag_ids,
            &self.audio_fragment_store.frag_ids,
        );

        let mut any_enriched = false;
        let frag_amt_before = self.fragment_store.frags.len();

        match result {
            Ok(update) => {
                for mut frag in update.video_fragments {
                    if frag.enrich(&self.recording_paths) {
                        if self.generate_thumbnails {
                            frag.thumbnail_path =
                                Some(self.recording_paths.thumbnail_path(frag.pos as u32));
                        }
                        tracker.mark_seen(&frag);
                        self.fragment_store.add(frag);
                        any_enriched = true;
                    }
                }

                for mut frag in update.audio_fragments {
                    if frag.enrich(&self.recording_paths) {
                        tracker.mark_seen(&frag);
                        self.audio_fragment_store.add(frag);
                        any_enriched = true;
                    }
                }

                if any_enriched || self.fragment_store.frags.len() != frag_amt_before {
                    self.snapshot(update.video_track, update.audio_track);
                }
            }
            Err(error) => {
                error_log::log_error("manifest refresh", &error);
            }
        }
    }

    /// Returns the newest frame captured since the last poll, or `None` when nothing new arrived.
    /// A closed capture session is restarted. Until it is back, the last frame keeps repeating.
    fn poll_capture(&mut self, clock: &mut FrameClock) -> Option<Arc<Vec<u8>>> {
        match self.screen_capture.latest_frame() {
            Ok(Some(frame)) => {
                if frame.size != (self.width, self.height) {
                    let message = format!(
                        "captured {}x{} but the encoder expects {}x{}",
                        frame.size.0, frame.size.1, self.width, self.height
                    );
                    self.note_capture_problem(clock, message);
                    return None;
                }
                Some(Arc::new(frame.pixels))
            }
            Ok(None) | Err(CaptureError::Timeout) => None,
            Err(CaptureError::Other(message)) => {
                self.note_capture_problem(clock, message);
                None
            }
            Err(CaptureError::Stopped(message)) => {
                self.note_capture_problem(clock, message);
                self.restart_capture(clock);
                None
            }
        }
    }

    fn note_capture_problem(&mut self, clock: &mut FrameClock, message: String) {
        clock.capture_errors += 1;
        let now = Instant::now();
        let due = self
            .capture_problem_logged_at
            .is_none_or(|last| now.duration_since(last) >= CAPTURE_PROBLEM_LOG_INTERVAL);
        if due {
            self.capture_problem_logged_at = Some(now);
            error_log::log_error("screen capture", message);
        }
    }

    fn restart_capture(&mut self, clock: &mut FrameClock) {
        let now = Instant::now();
        if self
            .capture_restart_attempt
            .is_some_and(|last| now.duration_since(last) < CAPTURE_RESTART_INTERVAL)
        {
            return;
        }
        self.capture_restart_attempt = Some(now);
        match ScreenCapture::new_sized(
            self.profile.width,
            self.profile.height,
            self.profile.framerate,
        ) {
            Ok(capture) => {
                self.screen_capture = capture;
                clock.capture_restarts += 1;
                error_log::log_info("screen capture", "restarted Windows Graphics Capture");
            }
            Err(error) => {
                self.note_capture_problem(clock, format!("capture restart failed: {error}"));
            }
        }
    }

    /// Writes one wall-clock slot, plus its thumbnail on GOP boundaries.
    async fn emit_frame(
        &mut self,
        writer: &mut FFmpegWriter,
        clock: &mut FrameClock,
        pixels: Arc<Vec<u8>>,
    ) -> Result<(), String> {
        let slot = clock.slots_written;
        let gop = u64::from(self.profile.gop_frames.max(1));
        let thumbnail = (self.generate_thumbnails && slot % gop == 0).then(|| {
            let number = u32::try_from(slot / gop + 1).unwrap_or(u32::MAX);
            (
                self.recording_paths.thumbnail_path(number),
                pixels.as_ref().clone(),
            )
        });

        let lateness = Instant::now().saturating_duration_since(clock.slot_time(slot));
        clock.max_lateness = clock.max_lateness.max(lateness);
        clock.latest = Some(Arc::clone(&pixels));
        let submitted = Instant::now();
        writer
            .add_frame(pixels, if slot == 0 { clock.origin } else { submitted })
            .await?;
        clock.writer_blocked += submitted.elapsed();
        clock.slots_written += 1;

        if let Some((thumbnail_path, thumbnail_pixels)) = thumbnail {
            let (width, height) = (self.width, self.height);
            // Keep image encoding off the frame loop.
            let _thumbnail_task = tokio::spawn(async move {
                match tokio::task::spawn_blocking(move || {
                    crate::capture::write_thumbnail_webp(
                        thumbnail_pixels,
                        width,
                        height,
                        &thumbnail_path,
                    )
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        crate::error_log::log_error("thumbnail generation", error);
                    }
                    Err(error) => {
                        crate::error_log::log_error("thumbnail generation task", error.to_string());
                    }
                }
            });
        }
        Ok(())
    }

    fn apply_clip_event(&mut self, event: ClipEvent) {
        match event {
            ClipEvent::SourcesStaged {
                video_pins,
                audio_pins,
            } => {
                self.fragment_store.unpin_fragments(&video_pins);
                self.audio_fragment_store.unpin_fragments(&audio_pins);
            }
            ClipEvent::Finished {
                result,
                respond,
                video_pins,
                audio_pins,
            } => {
                self.fragment_store.unpin_fragments(&video_pins);
                self.audio_fragment_store.unpin_fragments(&audio_pins);
                self.clipping = false;
                if let Err(error) = &result {
                    eprintln!("Clipping error: {error}");
                    error_log::log_error("clip export", error);
                }
                let _ = respond.send(result);
            }
        }
    }

    // -> Result<(Metrics, FragStore), String> {
    pub async fn run(
        mut self,
        mut rx: tokio::sync::mpsc::Receiver<RecorderCommand>,
    ) -> Result<RecordingSummary, String> {
        let mut writer = FFmpegWriter::new(
            self.width,
            self.height,
            self.profile.clone(),
            self.recording_paths.clone(),
            self.audio_target,
        )
        .await?;
        let mut tracker = ManifestTracker::new(self.recording_paths.clone());
        let fps = u64::from(self.profile.framerate.max(1));

        let first = match self.screen_capture.wait_for_frame(FIRST_FRAME_TIMEOUT) {
            Ok(frame) => frame,
            Err(error) => {
                let _ = writer.finish().await;
                return Err(format!("No frames arrived from screen capture: {error:?}"));
            }
        };
        let mut clock = FrameClock::new(first.timestamp, fps);
        if let Err(error) = self
            .emit_frame(&mut writer, &mut clock, Arc::new(first.pixels))
            .await
        {
            let _ = writer.finish().await;
            return Err(error);
        }

        let mut frame_tick = time::interval(Duration::from_secs_f64(1.0 / fps as f64));
        frame_tick.set_missed_tick_behavior(time::MissedTickBehavior::Burst);
        let mut manifest_interval = time::interval(Duration::from_secs(1));

        let (clip_done_tx, mut clip_done_rx) = tokio::sync::mpsc::channel::<ClipEvent>(4);

        'run: loop {
            tokio::select! {
                          _ = frame_tick.tick() => {
                            clock.collapse_long_stall(Instant::now());
                            let due = clock.slots_due(Instant::now());
                            while clock.slots_written < due {
                                let fresh = self.poll_capture(&mut clock);
                                let is_fresh = fresh.is_some();
                                if let Some(pixels) = fresh {
                                    clock.latest = Some(pixels);
                                }
                                let Some(pixels) = clock.latest.clone() else {
                                    break;
                                };
                                if is_fresh {
                                    clock.fresh_slots += 1;
                                } else {
                                    clock.repeated_slots += 1;
                                }
                                if let Err(error) = self.emit_frame(&mut writer, &mut clock, pixels).await {
                                    eprintln!("Frame submission failed: {error}");
                                    error_log::log_error("frame submission", &error);
                                    break 'run;
                                }
                            }
                            clock.maybe_log(Instant::now());
                          },
                          _ = manifest_interval.tick() => {
                            // * Refresh manifest
                             println!("Frags-{}: {:#?}", "pre".truecolor(255,98,0).underline(), self.fragment_store.frags.len());
                             let result = tracker.refresh(
                                 &self.fragment_store.frag_ids,
                                 &self.audio_fragment_store.frag_ids,
                             );

                             let mut any_enriched = false;
                             let frag_amt_before = self.fragment_store.frags.len();

                             if let Ok(update) = result {
                                 for mut frag in update.video_fragments {
                                    if frag.enrich(&self.recording_paths) {
                                        if self.generate_thumbnails {
                                            frag.thumbnail_path = Some(
                                                self.recording_paths.thumbnail_path(frag.pos as u32),
                                            );
                                        }
                                        tracker.mark_seen(&frag);
                                       println!("  {}", "enriched".green());
                                       self.fragment_store.add(frag);
                                       any_enriched = true;
                                   } else {
                                      println!("Unable to enrich frag, will retry: {:?}", frag);
                                    }
                                 }

                                 for mut frag in update.audio_fragments {
                                    if frag.enrich(&self.recording_paths) {
                                        tracker.mark_seen(&frag);
                                        println!("  {} audio", "enriched".green());
                                        self.audio_fragment_store.add(frag);
                                        any_enriched = true;
                                    } else {
                                        println!("Unable to enrich audio frag, will retry: {:?}", frag);
                                    }
                                 }

                                 if any_enriched || self.fragment_store.frags.len() != frag_amt_before {
                                   println!("Fragments changed! Creating new snapshot...");
                                   self.snapshot(update.video_track, update.audio_track);
                                }
                             } else {
                               let error = result.unwrap_err();
                               println!("{} to parse manifest this tick: {:?}","Failed".red(), error);
                               error_log::log_error("manifest refresh", &error);
                             }

                            // println!("{:#?}", self.fragment_store);
                            println!("Frags-{}: {:#?}", "post".truecolor(255,98,0).underline(), self.fragment_store.frags.len());
                          },
                          msg = rx.recv() => {
                            if let Some(msg) = msg {
                              match msg {
                                RecorderCommand::Stop => {
                                  println!("\n[Stop signal] Intercepted! Gracefully shutting down async tasks...");
                                  println!("{:#?}", &self.recording_paths);
                                  break;
                                },
                                RecorderCommand::Export { respond, length } => {
                                  // let _ = respond.send(self.export(length).await);
                                },
                                RecorderCommand::Status { respond } => {
                                  let _ = respond.send(());
                                },
                                RecorderCommand::Mark { respond, label } => {
                                  let position_ms = self
                                    .recording_started
                                    .elapsed()
                                    .as_millis()
                                    .try_into()
                                    .unwrap_or(u64::MAX);
                                  let marker = Marker {
                                      id: Uuid::new_v4(),
                                      label,
                                      position: Duration::from_millis(position_ms),
                                      created_at: i64::try_from(
                                        std::time::SystemTime::now()
                                          .duration_since(std::time::SystemTime::UNIX_EPOCH)
                                          .unwrap()
                                          .as_millis(),
                                      )
                                      .unwrap_or(i64::MAX),
                                  };
                                  self.marks.push(marker.clone());
                                  let _ = respond.send(Ok(marker));
                                },
                                RecorderCommand::Snapshot { respond } => {
                                  let snapshot = self.snapshot.clone();
                                  let _ = respond.send(snapshot);
                                },
                                RecorderCommand::Clip {
                                    duration_seconds,
                                    start_seconds,
                                    end_seconds,
                                    respond,
                                } => {
                                  if self.clipping {
                                        let _ = respond.send(Err("A clip export is already in progress".into()));
                                    continue;
                                  }

                                   self.refresh_fragment_stores(&mut tracker);
                                    self.clipping = true;
                                    let (clip_frags, audio_clip_frags, trim) = match self
                                        .select_clip_fragments(duration_seconds, start_seconds, end_seconds)
                                    {
                                        Ok(selection) => selection,
                                        Err(error) => {
                                     self.clipping = false;
                                            let _ = respond.send(Err(error));
                                    continue;
                                  }
                                    };

                                    let origin_seconds = clip_origin_seconds(&clip_frags, &audio_clip_frags).unwrap_or(0.0);

                                    error_log::log_info(
            "clip-selection",
                                        format!(
                                            "video_store={:?} audio_store={:?} video_frags={} audio_frags={} origin={origin_seconds:.3} trim={trim:?}",
                                            self.fragment_store.time_range_seconds(),
                                            self.audio_fragment_store.time_range_seconds(),
                                            clip_frags.len(),
                                            audio_clip_frags.len(),
                                        ),
                                    );
                                    let video_pins = self.fragment_store.pin_fragments(&clip_frags);
                                    let audio_pins = self
                                        .audio_fragment_store
                                        .pin_fragments(&audio_clip_frags);
                                   let export_id = Uuid::new_v4().to_string();
                                   let base_title = Utc::now()
                                     .format("%Y-%m-%d_%H-%M-%S%.3f")
                                     .to_string();
                                   let mut clip_title = base_title.clone();
                                   let mut collision = 1;
                                   let mut out_path = self
                                     .recording_paths
                                     .clips_root
                                     .join(format!("{clip_title}.mp4"));
                                   while out_path.exists() {
                                     clip_title = format!("{base_title}-{collision}");
                                     out_path = self
                                       .recording_paths
                                       .clips_root
                                       .join(format!("{clip_title}.mp4"));
                                     collision += 1;
                                   }
                                   let video_temp_file_loc = self
                                     .recording_paths
                                     .clips_root
                                     .join(format!(".clip-{export_id}.video.mp4.part"));
                                   let audio_temp_file_loc = self
                                     .recording_paths
                                     .clips_root
                                     .join(format!(".clip-{export_id}.audio.mp4.part"));
                                   let frag_paths = clip_frags
                                    .iter()
                                    .map(|frag| frag.loc.clone())
                                     .collect::<Vec<PathBuf>>();
                                   let audio_frag_paths = audio_clip_frags
                                     .iter()
                                     .map(|frag| frag.loc.clone())
                                     .collect::<Vec<PathBuf>>();
                                   let init_seg_path = self.recording_paths.init_seg_path.clone();
                                    let audio_init_seg_path = self.recording_paths.audio_init_seg_path.clone();

                                   let payload = ClipPayload::new(
                                     init_seg_path,
                                     frag_paths,
                                     audio_init_seg_path,
                                     audio_frag_paths,
                                     video_temp_file_loc,
                                     audio_temp_file_loc,
                                     out_path.clone(),
                                        trim,
                                      origin_seconds,
                                  );

                                  let completion_tx = clip_done_tx.clone();
                                  tokio::spawn(async move {
                                        let staged_tx = completion_tx.clone();
                                        let staged_video_pins = video_pins.clone();
                                        let staged_audio_pins = audio_pins.clone();
                                        let result = ExportMan::clip(payload, move || {
                                            let _ = staged_tx.try_send(ClipEvent::SourcesStaged {
                                                video_pins: staged_video_pins,
                                                audio_pins: staged_audio_pins,
                                            });
                                        })
                                      .await
                                            .map(|_| Some(out_path.to_string_lossy().into_owned()));

                                        let _ = completion_tx
                                            .send(ClipEvent::Finished {
                                                result,
                                                respond,
                                                video_pins,
                                                audio_pins,
                                            })
                                            .await;
                                  });
                                }
                                RecorderCommand::Manifest { respond, started_ts } => {
                                  if let Some(snapshot) = &self.snapshot {
                                     let snap_frags = self.fragment_store.snapshot();
                                     let audio_frags = self.audio_fragment_store.snapshot();
                                     let manifest = ManifestRenderer::new(
                                         snapshot,
                                         snap_frags,
                                         audio_frags,
                                         started_ts,
                                     );
                                    let _ = respond.send(Some(manifest));
                                  } else {
                                    let _ = respond.send(None);
                                  }
                                },
                                 RecorderCommand::InitSegment { respond } => {
                                  if self.fragment_store.frags.is_empty() {
                                    let _ = respond.send(None);
                                    continue;
                                  }
                                  let init_path = &self.recording_paths.init_seg_path;
                                  println!("-->Init segment located at: {}", init_path.to_string_lossy());

                                   let file_contents = std::fs::read(init_path).ok();

                                   let _ = respond.send(file_contents);
                                   // let _ = respond.send(Some(init_path.to_string_lossy().into_owned()));
                                 },
                                 RecorderCommand::AudioInitSegment { respond } => {
                                   if self.audio_fragment_store.frags.is_empty() {
                                     let _ = respond.send(None);
                                     continue;
                                   }
                                   let init_path = &self.recording_paths.audio_init_seg_path;
                                   let file_contents = std::fs::read(init_path).ok();
                                   let _ = respond.send(file_contents);
                                 },
                                 RecorderCommand::SingleSegment { respond, id } => {
                                  // ? This needs to resolve the chunk_$Number%04d$.m4s format for segments based on the route's :id param
                                   let id_num = id.parse::<u32>().unwrap_or(0);
                                   if id_num == 0 {
                                     let _ = respond.send(None);
                                     continue;
                                   }

                                   let seg_path = self.recording_paths.segment_dir(id_num);
                                   let seg_contents = std::fs::read(&seg_path).ok();

                                   println!("-->Segment ID {} located at: {}", id_num, seg_path.to_string_lossy());
                                   let _ = respond.send(seg_contents);
                                 },
                                  RecorderCommand::ThumbnailSegment { respond, id } => {
                                    let id_num = id.parse::<u32>().unwrap_or(0);
                                    let thumbnail_path = self
                                      .fragment_store
                                      .frags
                                      .iter()
                                      .find(|fragment| fragment.pos == u64::from(id_num))
                                      .and_then(|fragment| fragment.thumbnail_path.clone());
                                    let thumbnail = match thumbnail_path {
                                      Some(path) => tokio::fs::read(path).await.ok(),
                                      None => None,
                                    };
                                    let _ = respond.send(thumbnail);
                                  },
                                 RecorderCommand::SingleAudioSegment { respond, id } => {
                                   let id_num = id.parse::<u32>().unwrap_or(0);
                                   if id_num == 0 {
                                     let _ = respond.send(None);
                                     continue;
                                   }

                                   let seg_path = self.recording_paths.audio_segment_dir(id_num);
                                   let seg_contents = std::fs::read(&seg_path).ok();
                                   let _ = respond.send(seg_contents);
                                 },
                              }
                            } else {
                              // The session dropped its sender without a Stop; finish instead of spinning.
                              break 'run;
                            }
                          }
                          done = clip_done_rx.recv() => {
                             if let Some(event) = done {
            self.apply_clip_event(event);
            }
                          }
                        }
        }

        // A clip export still running must reply before the recording goes away.
        let drain_exports = async {
            while self.clipping {
                match clip_done_rx.recv().await {
                    Some(event) => self.apply_clip_event(event),
                    None => break,
                }
            }
        };
        if time::timeout(CLIP_DRAIN_TIMEOUT, drain_exports)
            .await
            .is_err()
        {
            error_log::log_error(
                "clip export",
                "recording stopped before a clip export finished",
            );
        }
        self.screen_capture.stop();
        error_log::log_info("video-summary", clock.describe(Instant::now()));
        println!("Recorder loop ended; finalizing FFmpeg writer");
        let metrics = match writer.finish().await {
            Ok(metrics) => metrics,
            Err(error) => {
                eprintln!("FFmpeg writer failed during finalization: {error}");
                error_log::log_error("FFmpeg finalization", &error);
                return Err(error);
            }
        };
        println!("FFmpeg writer finalized; refreshing final retained segments");
        match tracker.refresh(
            &self.fragment_store.frag_ids,
            &self.audio_fragment_store.frag_ids,
        ) {
            Ok(update) => {
                for mut fragment in update.video_fragments {
                    if fragment.enrich(&self.recording_paths) {
                        if self.generate_thumbnails {
                            fragment.thumbnail_path =
                                Some(self.recording_paths.thumbnail_path(fragment.pos as u32));
                        }
                        tracker.mark_seen(&fragment);
                        self.fragment_store.add(fragment);
                    }
                }

                for mut fragment in update.audio_fragments {
                    if fragment.enrich(&self.recording_paths) {
                        tracker.mark_seen(&fragment);
                        self.audio_fragment_store.add(fragment);
                    }
                }

                let snapshot = self.snapshot(update.video_track, update.audio_track);
                if let Err(error) = self.write_retained_manifest(&snapshot) {
                    error_log::log_error("retained manifest write", error);
                }
            }
            Err(error) => error_log::log_error("final manifest refresh", error),
        }

        error_log::log_info(
            "recording-summary",
            format!(
                "video_timeline={:?} audio_timeline={:?}",
                self.fragment_store.time_range_seconds(),
                self.audio_fragment_store.time_range_seconds(),
            ),
        );
        println!("Recorder task returning");
        Ok(RecordingSummary {
            metrics,
            frags: self.fragment_store,
            audio_frags: self.audio_fragment_store,
            markers: self.marks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Recorder;
    use crate::{
        capture::ClipTrimRange,
        fragment::{FragStore, Fragment, TrackKind},
    };
    use std::path::PathBuf;

    fn fragments_for_track(track: TrackKind) -> FragStore {
        let mut store = FragStore::new(10);
        for (index, start_ticks) in [(0, 0), (1, 2_000)] {
            store.add(Fragment::new_for_track(
                PathBuf::new(),
                format!("{track:?}-{index}"),
                track,
                index + 1,
                1_000,
                start_ticks,
                2_000,
                0,
            ));
        }
        store
    }

    #[test]
    fn timeline_range_selects_overlapping_fragments_and_trims_edges() {
        let video = fragments_for_track(TrackKind::Video);
        let audio = fragments_for_track(TrackKind::Audio);

        let (video_fragments, audio_fragments, trim) = Recorder::select_clip_fragments_from_stores(
            &video,
            &audio,
            None,
            Some(1.25),
            Some(3.25),
        )
        .expect("range overlaps retained video and audio");

        assert_eq!(video_fragments.len(), 2);
        assert_eq!(audio_fragments.len(), 2);
        assert_eq!(
            trim,
            Some(ClipTrimRange {
                from_seconds: 1.25,
                duration_seconds: 2.0,
            })
        );
    }

    #[test]
    fn segment_aligned_ranges_can_be_remuxed_without_reencoding() {
        let video = fragments_for_track(TrackKind::Video);
        let audio = fragments_for_track(TrackKind::Audio);

        let (video_fragments, audio_fragments, trim) = Recorder::select_clip_fragments_from_stores(
            &video,
            &audio,
            None,
            Some(2.0),
            Some(4.0),
        )
        .expect("range overlaps retained video and audio");

        assert_eq!(video_fragments.len(), 1);
        assert_eq!(audio_fragments.len(), 1);
        assert!(trim.is_none());
    }

    #[test]
    fn clip_selection_rejects_an_internal_fragment_gap() {
        let mut video = FragStore::new(10);
        for (position, start_ticks) in [(1, 0), (2, 4_000)] {
            video.add(Fragment::new_for_track(
                PathBuf::new(),
                format!("video-{position}"),
                TrackKind::Video,
                position,
                1_000,
                start_ticks,
                2_000,
                0,
            ));
        }

        let mut audio = FragStore::new(10);
        for (position, start_ticks) in [(1, 0), (2, 2_000), (3, 4_000)] {
            audio.add(Fragment::new_for_track(
                PathBuf::new(),
                format!("audio-{position}"),
                TrackKind::Audio,
                position,
                1_000,
                start_ticks,
                2_000,
                0,
            ));
        }

        let error = Recorder::select_clip_fragments_from_stores(
            &video,
            &audio,
            None,
            Some(0.0),
            Some(6.0),
        )
        .expect_err("a clip crossing a missing segment is rejected");

        assert!(error.contains("gap in retained video"));
    }

    #[test]
    fn clip_with_duration_uses_the_latest_range() {
        let video = fragments_for_track(TrackKind::Video);
        let audio = fragments_for_track(TrackKind::Audio);

        let (video_fragments, audio_fragments, trim) =
            Recorder::select_clip_fragments_from_stores(&video, &audio, Some(2.0), None, None)
                .expect("latest range is available");

        assert_eq!(video_fragments.len(), 1);
        assert_eq!(audio_fragments.len(), 1);
        assert!(trim.is_none());
    }
}
