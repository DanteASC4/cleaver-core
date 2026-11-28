use colored::Colorize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
#[cfg(windows)]
use std::time::{Duration, Instant};
#[cfg(windows)]
use tokio::io::AsyncWriteExt;
#[cfg(windows)]
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::process::Command;
#[cfg(windows)]
use tokio::sync::mpsc;
#[cfg(windows)]
use tokio::task::JoinHandle;
use uuid::Uuid;
#[cfg(windows)]
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

// ? Is this the correct way to use local modules?
#[cfg(windows)]
use crate::audio::{
    AudioCaptureConfig, AudioCaptureTarget, AudioChunk, AudioFormat, LoopbackCapture,
};
use crate::paths::RecordingPaths;
use crate::settings::VideoProfile;

pub(crate) const THUMBNAIL_WIDTH: u32 = 320;
pub(crate) const THUMBNAIL_HEIGHT: u32 = 180;

pub(crate) fn write_thumbnail_webp(
    pixels: Vec<u8>,
    source_width: usize,
    source_height: usize,
    path: &Path,
) -> Result<(), String> {
    let width = u32::try_from(source_width)
        .map_err(|error| format!("Invalid thumbnail source width: {error}"))?;
    let height = u32::try_from(source_height)
        .map_err(|error| format!("Invalid thumbnail source height: {error}"))?;
    let mut source = image::RgbaImage::from_raw(width, height, pixels)
        .ok_or_else(|| "Thumbnail source pixel buffer has an invalid size".to_string())?;

    // DXGI capture pixels are BGRA; image's RgbaImage expects RGBA.
    for pixel in source.pixels_mut() {
        pixel.0.swap(0, 2);
    }

    let thumbnail = image::DynamicImage::ImageRgba8(source).resize_exact(
        THUMBNAIL_WIDTH,
        THUMBNAIL_HEIGHT,
        image::imageops::FilterType::Triangle,
    );
    let temporary_path = path.with_extension("tmp.webp");
    if let Err(error) = thumbnail.save_with_format(&temporary_path, image::ImageFormat::WebP) {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(format!(
            "Failed to encode thumbnail {}: {error}",
            path.display()
        ));
    }

    if let Err(error) = std::fs::rename(&temporary_path, path) {
        let _ = std::fs::remove_file(&temporary_path);
        return Err(format!(
            "Failed to publish thumbnail {}: {error}",
            path.display()
        ));
    }

    Ok(())
}

#[derive(Debug, Default)]
pub struct Metrics {
    pub frames_written: u64,
    pub interval_total: std::time::Duration,
    pub previous_submit: Option<std::time::Instant>,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            frames_written: 0,
            interval_total: std::time::Duration::ZERO,
            previous_submit: None,
        }
    }

    pub fn increment(&mut self) {
        let now = std::time::Instant::now();

        if let Some(previous) = self.previous_submit {
            self.interval_total += now.duration_since(previous);
        }

        self.previous_submit = Some(now);
        self.frames_written += 1;
    }

    pub fn get_interval_total(&self) -> std::time::Duration {
        self.interval_total
    }

    pub fn get_submitted(&self) -> u64 {
        self.frames_written
    }
}

struct TemporaryClipOutput {
    path: PathBuf,
}

impl TemporaryClipOutput {
    fn new(target: &Path) -> Self {
        let extension = target
            .extension()
            .unwrap_or_else(|| std::ffi::OsStr::new("mp4"));
        let filename = format!(
            ".clip-trim-{}.{}",
            Uuid::new_v4(),
            extension.to_string_lossy()
        );
        let parent = target.parent().unwrap_or_else(|| Path::new("."));

        Self {
            path: parent.join(filename),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TemporaryClipOutput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub(crate) fn ffmpeg_trim_command(
    input_path: &Path,
    output_path: &Path,
    from_seconds: f64,
    duration_seconds: f64,
) -> Command {
    let mut command = Command::new("ffmpeg");
    command
        .kill_on_drop(true)
        .args(["-hide_banner", "-loglevel", "error", "-y", "-ss"])
        .arg(from_seconds.to_string())
        .arg("-accurate_seek")
        .arg("-i")
        .arg(input_path)
        .arg("-t")
        .arg(duration_seconds.to_string())
        .args([
            "-c:v", "libx264", "-preset", "veryfast", "-crf", "18", "-pix_fmt", "yuv420p", "-c:a",
            "aac", "-b:a", "160k",
        ])
        .arg(output_path);
    command
}

pub(crate) async fn trim_clip_file(
    path: &Path,
    from_seconds: f64,
    duration_seconds: f64,
) -> Result<(), String> {
    let temporary_output = TemporaryClipOutput::new(path);
    let output = ffmpeg_trim_command(
        path,
        temporary_output.path(),
        from_seconds,
        duration_seconds,
    )
    .output()
    .await
    .map_err(|error| format!("Failed to start FFmpeg: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("FFmpeg exited with status {}", output.status)
        } else {
            format!("FFmpeg failed to trim clip: {stderr}")
        });
    }

    replace_clip_output(temporary_output.path(), path).await
}

pub(crate) async fn replace_clip_output(
    temporary_path: &Path,
    clip_path: &Path,
) -> Result<(), String> {
    tokio::fs::rename(temporary_path, clip_path)
        .await
        .map_err(|error| format!("Failed to replace clip: {error}"))
}

#[cfg(windows)]
enum StreamMessage {
    Frame(Frame),
    Finish,
}

#[cfg(windows)]
/// Maps WASAPI's QPC timestamps to the `Instant` clock used by WGC frame timestamps.
struct QpcClock {
    timestamp_100ns: u64,
    instant: Instant,
}

#[cfg(windows)]
impl QpcClock {
    fn new() -> Result<Self, String> {
        let mut frequency = 0i64;
        unsafe { QueryPerformanceFrequency(&mut frequency) }
            .map_err(|error| format!("Failed to read QPC frequency: {error}"))?;
        if frequency <= 0 {
            return Err("QPC frequency is invalid".to_string());
        }

        let before = Instant::now();
        let mut counter = 0i64;
        unsafe { QueryPerformanceCounter(&mut counter) }
            .map_err(|error| format!("Failed to read QPC time: {error}"))?;
        let after = Instant::now();
        if counter < 0 {
            return Err("QPC time is invalid".to_string());
        }

        let timestamp_100ns = u64::try_from(counter as u128 * 10_000_000 / frequency as u128)
            .map_err(|error| format!("QPC time is out of range: {error}"))?;
        Ok(Self {
            timestamp_100ns,
            instant: before + after.duration_since(before) / 2,
        })
    }

    fn to_instant(&self, timestamp_100ns: u64) -> Option<Instant> {
        if timestamp_100ns == 0 {
            return None;
        }

        let nanos =
            u64::try_from(u128::from(timestamp_100ns.abs_diff(self.timestamp_100ns)) * 100).ok()?;
        let difference = Duration::from_nanos(nanos);
        if timestamp_100ns >= self.timestamp_100ns {
            self.instant.checked_add(difference)
        } else {
            self.instant.checked_sub(difference)
        }
    }
}

#[cfg(windows)]
fn gap_audio_bytes(gap: Duration, format: AudioFormat) -> Option<usize> {
    let gap_frames =
        (gap.as_nanos() * u128::from(format.sample_rate) + 500_000_000) / 1_000_000_000;
    usize::try_from(gap_frames)
        .ok()?
        .checked_mul(format.bytes_per_frame())
}

#[cfg(windows)]
fn align_first_audio_chunk(
    chunk: AudioChunk,
    video_start: Instant,
    clock: &QpcClock,
    format: AudioFormat,
) -> Option<Vec<u8>> {
    let Some(audio_start) = clock.to_instant(chunk.timestamp_100ns) else {
        // WASAPI marks unavailable timestamps as zero; preserve the data rather than dropping it.
        return Some(chunk.data);
    };
    let bytes_per_frame = format.bytes_per_frame();
    if bytes_per_frame == 0 {
        return None;
    }

    if audio_start < video_start {
        let elapsed_nanos = video_start.duration_since(audio_start).as_nanos();
        let skipped_frames =
            (elapsed_nanos * u128::from(format.sample_rate) + 999_999_999) / 1_000_000_000;
        let skipped_frames = usize::try_from(skipped_frames).ok()?;
        let byte_offset = skipped_frames.checked_mul(bytes_per_frame)?;
        if byte_offset >= chunk.data.len() {
            return None;
        }
        Some(chunk.data[byte_offset..].to_vec())
    } else {
        let gap = audio_start.duration_since(video_start);
        let gap_bytes = gap_audio_bytes(gap, format)?;
        let mut aligned = vec![0; gap_bytes];
        aligned.extend_from_slice(&chunk.data);
        Some(aligned)
    }
}

pub struct Frame {
    pixels: Arc<Vec<u8>>,
    timestamp: std::time::Instant,
}

#[cfg(windows)]
pub struct FFmpegWriter {
    // frames: Vec<Frame>,
    ffmpeg_process: mpsc::Sender<StreamMessage>,
    ffmpeg_handle: Option<JoinHandle<Result<Metrics, String>>>,
    ffmpeg_running: bool,
}

#[cfg(windows)]
impl FFmpegWriter {
    pub async fn new(
        width: usize,
        height: usize,
        profile: VideoProfile,
        rec_paths: RecordingPaths,
        audio_target: AudioCaptureTarget,
    ) -> Result<Self, String> {
        let audio_capture = tokio::task::spawn_blocking(move || {
            LoopbackCapture::start(AudioCaptureConfig {
                target: audio_target,
                // 4096-frame chunks at 48 kHz: about 44 seconds of absorbency
                // when FFmpeg backpressures the downstream pipe.
                channel_capacity: 512,
                ..AudioCaptureConfig::default()
            })
        })
        .await
        .map_err(|e| format!("WASAPI initialization task failed: {e}"))??;
        let audio_format = audio_capture.format;
        let audio_stop = audio_capture.stop_handle();
        let (audio_tx, mut audio_rx) = mpsc::channel::<AudioChunk>(512);
        let audio_bridge = tokio::task::spawn_blocking(move || {
            let mut capture = audio_capture;
            while let Ok(chunk) = capture.receiver.recv() {
                if audio_tx.blocking_send(chunk).is_err() {
                    capture.request_stop();
                    break;
                }
            }
            capture.stop()
        });

        let audio_pipe_name = format!(r"\\.\pipe\cleaver-audio-{}", Uuid::new_v4());
        let audio_pipe = match ServerOptions::new()
            .first_pipe_instance(true)
            .create(&audio_pipe_name)
        {
            Ok(pipe) => pipe,
            Err(error) => {
                audio_stop.store(true, std::sync::atomic::Ordering::Release);
                let _ = audio_bridge.await;
                return Err(format!("failed to create audio pipe: {error}"));
            }
        };

        // Small on purpose: each queued frame is a full raw frame, and the recorder paces
        // against the wall clock, so a deep queue would only hide a stalled encoder.
        let (tx, mut rx) = mpsc::channel::<StreamMessage>(4);
        let (video_start_tx, video_start_rx) = tokio::sync::oneshot::channel::<Instant>();

        let ffmpeg_task = tokio::spawn(async move {
            let mut metrics = Metrics::default();
            let size_arg = format!("{width}x{height}");
            let scale_arg = format!(
                "scale={}:{}:force_original_aspect_ratio=decrease",
                profile.width, profile.height
            );
            let audio_rate_arg = audio_format.sample_rate.to_string();
            let audio_channels_arg = audio_format.channels.to_string();

            println!("//////////////////////");
            println!(
                "{} {}",
                "Init seg path".cyan(),
                rec_paths.init_seg_path.display()
            );
            println!("{} {}", "Seg path".cyan(), rec_paths.seg_path.display());
            println!(
                "{} {}",
                "Manifest path".cyan(),
                rec_paths.manifest_path.display()
            );
            println!("//////////////////////");

            let mut command = Command::new("ffmpeg");
            command
                .kill_on_drop(true)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-thread_queue_size",
                    "16",
                    "-f",
                    "rawvideo",
                    "-framerate",
                    &profile.framerate.to_string(),
                    "-video_size",
                    &size_arg,
                    "-pix_fmt",
                    "bgra",
                    "-i",
                    "pipe:0",
                    "-thread_queue_size",
                    "512",
                    "-f",
                    "f32le",
                    "-ar",
                    &audio_rate_arg,
                    "-ac",
                    &audio_channels_arg,
                    "-i",
                ])
                .arg(&audio_pipe_name)
                .args([
                    "-map",
                    "0:v:0",
                    "-map",
                    "1:a:0",
                    "-vf",
                    &scale_arg,
                    "-c:v",
                    &profile.encoder.enc_str(),
                    "-b:v",
                    &(profile.bitrate).to_string(),
                    "-pix_fmt",
                    "yuv420p",
                    "-g",
                    &(profile.gop_frames).to_string(),
                    "-keyint_min",
                    &(profile.gop_frames).to_string(),
                    "-sc_threshold",
                    "0",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "160k",
                    "-af",
                    "aresample=async=1:first_pts=0",
                    "-ar",
                    &audio_rate_arg,
                    "-ac",
                    &audio_channels_arg,
                    "-f",
                    "dash",
                    "-seg_duration",
                    &(profile.segment_duration.as_secs()).to_string(),
                    "-dash_segment_type",
                    "mp4",
                    "-init_seg_name",
                ])
                .arg(rec_paths.init_seg_template_path())
                .arg("-media_seg_name")
                .arg(rec_paths.media_seg_template_path())
                .arg(&rec_paths.manifest_path)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit());

            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    audio_stop.store(true, std::sync::atomic::Ordering::Release);
                    let _ = audio_bridge.await;
                    return Err(format!("Failed to spawn ffmpeg: {error}"));
                }
            };

            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "Failed to open ffmpeg stdin".to_string())?;

            let mut video_start_tx = Some(video_start_tx);
            let mut audio_writer = tokio::spawn(async move {
                crate::audio::first_frame_diag::install_diag_sink(|line| {
                    crate::error_log::log_info("first-frame", line);
                });
                let mut audio_pipe = audio_pipe;
                audio_pipe
                    .connect()
                    .await
                    .map_err(|e| format!("failed to connect FFmpeg audio pipe: {e}"))?;

                let qpc_clock = QpcClock::new()?;
                let Ok(video_start) = video_start_rx.await else {
                    return Ok::<(), String>(());
                };
                // The raw audio input starts at PTS zero, so align its first sample to video.
                let mut audio_aligned = false;
                let mut audio_diag_done = false;
                // Chunks already sit on a gap-free timeline (see `audio::SampleClock`), so the
                // writer only aligns the first chunk to video and then forwards bytes as-is.
                while let Some(chunk) = audio_rx.recv().await {
                    if !audio_diag_done {
                        audio_diag_done = true;
                        let raw_ts = chunk.timestamp_100ns;
                        let audio_start = qpc_clock.to_instant(raw_ts);
                        let delta_ms = audio_start.map(|instant| {
                            if instant >= video_start {
                                instant.duration_since(video_start).as_secs_f64() * 1000.0
                            } else {
                                -(video_start.duration_since(instant).as_secs_f64() * 1000.0)
                            }
                        });
                        let diagnostics = format!(
                            "raw audio chunk: raw_ts={raw_ts} timestamp_zero={} audio_instant={audio_start:?} video_instant={video_start:?} delta_ms={delta_ms:?} frame_count={} bytes={}",
                            raw_ts == 0,
                            chunk.frame_count,
                            chunk.data.len(),
                        );
                        crate::error_log::log_info("first-frame", diagnostics);
                        if let Some(instant) = audio_start {
                            crate::audio::first_frame_diag::note_audio_start(instant);
                            crate::audio::first_frame_diag::finish_audio();
                        }
                    }
                    let data = if audio_aligned {
                        chunk.data
                    } else if let Some(data) =
                        align_first_audio_chunk(chunk, video_start, &qpc_clock, audio_format)
                    {
                        audio_aligned = true;
                        data
                    } else {
                        continue;
                    };
                    audio_pipe
                        .write_all(&data)
                        .await
                        .map_err(|e| format!("Failed writing audio: {e}"))?;
                }
                Ok::<(), String>(())
            });

            loop {
                tokio::select! {
                    msg = rx.recv() => {
                        match msg {
                            Some(StreamMessage::Frame(frame)) => {
                                if let Some(start_tx) = video_start_tx.take() {
                                    let _ = start_tx.send(frame.timestamp);
                                    crate::audio::first_frame_diag::note_video_start(
                                        frame.timestamp,
                                    );
                                }
                                // Raw video timestamps advance per supplied frame, so every
                                // wall-clock slot must be written, including repeats.
                                stdin
                                    .write_all(&frame.pixels)
                                    .await
                                    .map_err(|e| format!("Failed writing frame: {e}"))?;
                                metrics.increment();
                            }
                            Some(StreamMessage::Finish) | None => {
                                println!("FFmpeg worker received stop; stopping audio capture");
                                drop(video_start_tx.take());
                                audio_stop.store(true, std::sync::atomic::Ordering::Release);
                                break;
                            }
                        }
                    }
                    audio_result = &mut audio_writer => {
                        let result = audio_result
                            .map_err(|e| format!("audio writer task failed: {e}"))?;
                        audio_stop.store(true, std::sync::atomic::Ordering::Release);
                        drop(stdin);
                        if let Err(error) = result {
                            let _ = audio_bridge.await;
                            return Err(error);
                        }
                        return Err("audio writer ended unexpectedly".to_string());
                    }
                }
            }

            println!("Closing FFmpeg video input");
            drop(stdin);
            println!("Waiting for WASAPI capture bridge to stop");
            let audio_summary = audio_bridge
                .await
                .map_err(|e| format!("WASAPI bridge task failed: {e}"))?
                .map_err(|error| format!("WASAPI capture failed: {error}"))?;
            println!("WASAPI capture bridge stopped");
            crate::error_log::log_info(
                "audio-summary",
                format!(
                    "frames={} packets={} silence_ms={:.1} dropped_ms={:.1} discontinuities={}",
                    audio_summary.frames,
                    audio_summary.packets,
                    audio_summary.silence_frames as f64 * 1000.0
                        / f64::from(audio_format.sample_rate),
                    audio_summary.dropped_frames as f64 * 1000.0
                        / f64::from(audio_format.sample_rate),
                    audio_summary.discontinuities,
                ),
            );

            println!("Waiting for audio pipe writer to stop");
            let audio_writer_result = audio_writer
                .await
                .map_err(|e| format!("audio writer task failed: {e}"))?;
            if let Err(error) = audio_writer_result {
                return Err(error);
            }
            println!("Audio pipe writer stopped");

            println!("FFmpeg inputs closed; waiting for process exit");
            let status = child
                .wait()
                .await
                .map_err(|e| format!("Failed waiting for ffmpeg: {e}"))?;

            if !status.success() {
                return Err(format!("Ffmpeg exited unsuccessfully: {status}"));
            }
            println!("Exit status: {status}");
            // println!("Ffmpeg exited cleanly");
            Ok(metrics)
        });
        Ok(Self {
            ffmpeg_process: tx,
            ffmpeg_handle: Some(ffmpeg_task),
            ffmpeg_running: true,
        })
    }

    /// Queues one wall-clock slot. `timestamp` only matters for the first frame, which
    /// anchors audio alignment. Repeats share the same buffer.
    pub async fn add_frame(
        &mut self,
        pixels: Arc<Vec<u8>>,
        timestamp: std::time::Instant,
    ) -> Result<(), String> {
        let frame = Frame { pixels, timestamp };
        self.pass_to_ffmpeg(frame).await
    }

    pub async fn pass_to_ffmpeg(&mut self, frame: Frame) -> Result<(), String> {
        self.ffmpeg_process
            .send(StreamMessage::Frame(frame))
            .await
            .map_err(|_| "Failed to send frame to background task!".to_string())
    }

    pub async fn finish(&mut self) -> Result<Metrics, String> {
        let handle = self
            .ffmpeg_handle
            .take()
            .ok_or_else(|| "Ffmpeg already finished".to_string())?;

        println!("Sending FFmpeg finalization signal");
        if self
            .ffmpeg_process
            .send(StreamMessage::Finish)
            .await
            .is_err()
        {
            return handle
                .await
                .map_err(|e| format!("Ffmpeg task failed: {e}"))?;
        }

        println!("Waiting for FFmpeg finalization task");
        let result = handle
            .await
            .map_err(|e| format!("Ffmpeg task failed: {e}"))?;

        println!("FFmpeg finalization task returned");
        result
    }
}

#[cfg(not(windows))]
pub struct FFmpegWriter;

#[cfg(not(windows))]
impl FFmpegWriter {
    pub async fn new(
        _width: usize,
        _height: usize,
        _profile: VideoProfile,
        _rec_paths: RecordingPaths,
        _audio_target: crate::audio::AudioCaptureTarget,
    ) -> Result<Self, String> {
        todo!("Linux FFmpeg capture integration is not implemented")
    }

    pub async fn add_frame(
        &mut self,
        _pixels: Arc<Vec<u8>>,
        _timestamp: std::time::Instant,
    ) -> Result<(), String> {
        todo!("Linux FFmpeg capture integration is not implemented")
    }

    pub async fn finish(&mut self) -> Result<Metrics, String> {
        todo!("Linux FFmpeg capture integration is not implemented yet")
    }
}

pub struct ClipPayload {
    pub init_seg_path: PathBuf,
    pub frag_paths: Vec<PathBuf>,
    pub audio_init_seg_path: PathBuf,
    pub audio_frag_paths: Vec<PathBuf>,
    pub video_temp_path: PathBuf,
    pub audio_temp_path: PathBuf,
    pub out_path: PathBuf,
    pub trim: Option<ClipTrimRange>,
    /// Recording-timeline second that both tracks are measured from.
    pub origin_seconds: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipTrimRange {
    pub from_seconds: f64,
    pub duration_seconds: f64,
}

impl ClipPayload {
    pub fn new(
        init_seg_path: PathBuf,
        frag_paths: Vec<PathBuf>,
        audio_init_seg_path: PathBuf,
        audio_frag_paths: Vec<PathBuf>,
        video_temp_path: PathBuf,
        audio_temp_path: PathBuf,
        out_path: PathBuf,
        trim: Option<ClipTrimRange>,
        origin_seconds: f64,
    ) -> Self {
        Self {
            init_seg_path,
            frag_paths,
            audio_init_seg_path,
            audio_frag_paths,
            video_temp_path,
            audio_temp_path,
            out_path,
            trim,
            origin_seconds,
        }
    }
}

pub struct ExportMan {}

impl ExportMan {
    pub async fn clip<F>(payload: ClipPayload, on_sources_staged: F) -> Result<(), String>
    where
        F: FnOnce() + Send,
    {
        let ClipPayload {
            init_seg_path,
            frag_paths,
            audio_init_seg_path,
            audio_frag_paths,
            video_temp_path,
            audio_temp_path,
            out_path,
            trim,
            origin_seconds,
        } = payload;
        let mut on_sources_staged = Some(on_sources_staged);

        let result = async {
            copy_track(&init_seg_path, &frag_paths, &video_temp_path, "video").await?;
            copy_track(
                &audio_init_seg_path,
                &audio_frag_paths,
                &audio_temp_path,
                "audio",
            )
            .await?;
            on_sources_staged
                .take()
                .expect("clip source staging callback is only called once")();

            // Both inputs keep their recording timestamps (`-copyts`) and move by one shared
            // origin. Without that, ffmpeg zeroes each track on its own, which discards the
            // offset between the first video and audio fragments and misaligns the clip.
            let mut child = Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-copyts", "-i"])
                .arg(&video_temp_path)
                .args(["-copyts", "-i"])
                .arg(&audio_temp_path)
                .args([
                    "-map",
                    "0:v:0",
                    "-map",
                    "1:a:0",
                    "-c:v",
                    "copy",
                    "-c:a",
                    "copy",
                    "-shortest",
                    "-output_ts_offset",
                ])
                .arg(format!("{:.6}", -origin_seconds))
                // Only moves both tracks together, and only when a B-frame delay goes negative.
                .args([
                    "-avoid_negative_ts",
                    "make_non_negative",
                    "-movflags",
                    "+faststart",
                    "-y",
                ])
                .arg(&out_path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .map_err(|e| format!("Failed to start FFmpeg: {e}"))?;

            let status = child
                .wait()
                .await
                .map_err(|e| format!("Failed waiting for FFmpeg: {e}"))?;

            if !status.success() {
                return Err(format!("FFmpeg exited unsuccessfully: {status}"));
            }

            if let Some(trim) = trim {
                trim_clip_file(&out_path, trim.from_seconds, trim.duration_seconds).await?;
            }

            Ok(())
        }
        .await;

        let _ = tokio::fs::remove_file(&video_temp_path).await;
        let _ = tokio::fs::remove_file(&audio_temp_path).await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&out_path).await;
        }
        result
    }
}

async fn copy_track(
    init_path: &PathBuf,
    frag_paths: &[PathBuf],
    temp_path: &PathBuf,
    track_name: &str,
) -> Result<(), String> {
    if frag_paths.is_empty() {
        return Err(format!(
            "No {track_name} fragments available for clip export"
        ));
    }

    let mut temp_file = tokio::fs::File::create(temp_path)
        .await
        .map_err(|e| format!("Creating {track_name} temp clip: {e}"))?;
    let mut init_file = tokio::fs::File::open(init_path)
        .await
        .map_err(|e| format!("Opening {track_name} init segment: {e}"))?;

    tokio::io::copy(&mut init_file, &mut temp_file)
        .await
        .map_err(|e| format!("Copying {track_name} init segment: {e}"))?;

    for frag in frag_paths {
        let mut fragment = tokio::fs::File::open(frag)
            .await
            .map_err(|e| format!("Opening {track_name} fragment {}: {e}", frag.display()))?;

        tokio::io::copy(&mut fragment, &mut temp_file)
            .await
            .map_err(|e| format!("Copying {track_name} fragment {}: {e}", frag.display()))?;
    }

    temp_file
        .sync_all()
        .await
        .map_err(|e| format!("Flushing {track_name} temp clip: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH, TemporaryClipOutput, ffmpeg_trim_command,
        replace_clip_output, write_thumbnail_webp,
    };
    use std::path::Path;
    use uuid::Uuid;

    #[test]
    fn trim_command_seeks_before_input_and_reencodes() {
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

    #[test]
    fn trim_output_is_a_sibling_with_the_same_extension() {
        let input_path = Path::new("videos/clip.mp4");
        let temporary_output = TemporaryClipOutput::new(input_path);

        assert_eq!(temporary_output.path().parent(), input_path.parent());
        assert_eq!(temporary_output.path().extension(), input_path.extension());
        assert_ne!(temporary_output.path(), input_path);
    }

    #[test]
    fn writes_a_resized_webp_thumbnail_from_bgra_pixels() {
        let path = std::env::temp_dir().join(format!("cleaver-thumb-{}.webp", Uuid::new_v4()));
        let pixels = [0, 0, 255, 255].repeat(4);

        write_thumbnail_webp(pixels, 2, 2, &path).expect("thumbnail encodes");

        let image = image::open(&path).expect("thumbnail decodes").to_rgba8();
        assert_eq!(image.dimensions(), (THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT));
        assert_eq!(image.get_pixel(160, 90).0, [255, 0, 0, 255]);
        std::fs::remove_file(path).expect("thumbnail is removed");
    }

    #[tokio::test]
    async fn trim_output_replaces_the_existing_file() {
        let directory = std::env::temp_dir().join(format!("cleaver-trim-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("temporary directory is created");
        let clip_path = directory.join("clip.mp4");
        let output_path = directory.join("trimmed.mp4");
        tokio::fs::write(&clip_path, b"original clip")
            .await
            .expect("original clip is written");
        tokio::fs::write(&output_path, b"trimmed clip")
            .await
            .expect("trimmed clip is written");

        replace_clip_output(&output_path, &clip_path)
            .await
            .expect("trimmed output replaces the original");

        assert_eq!(
            tokio::fs::read(&clip_path)
                .await
                .expect("replaced clip is readable"),
            b"trimmed clip"
        );
        assert!(!output_path.exists());
        tokio::fs::remove_dir_all(&directory)
            .await
            .expect("temporary directory is removed");
    }
}
