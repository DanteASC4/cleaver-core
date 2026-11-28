use serde::{Deserialize, Serialize};
#[cfg(not(windows))]
use std::path::Path;
#[cfg(not(windows))]
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AudioSampleType {
    Float,
    Int,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub sample_type: AudioSampleType,
}

impl AudioFormat {
    pub const SAMPLE_RATE: u32 = 48_000;
    pub const CHANNELS: u16 = 2;
    pub const BITS_PER_SAMPLE: u16 = 32;

    pub const fn desktop_default() -> Self {
        Self {
            sample_rate: Self::SAMPLE_RATE,
            channels: Self::CHANNELS,
            bits_per_sample: Self::BITS_PER_SAMPLE,
            sample_type: AudioSampleType::Float,
        }
    }

    pub const fn bytes_per_frame(self) -> usize {
        self.channels as usize * (self.bits_per_sample as usize / 8)
    }

    pub const fn byte_rate(self) -> u32 {
        self.sample_rate * self.bytes_per_frame() as u32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCaptureTarget {
    Desktop,
    Process { pid: u32, include_children: bool },
}

impl AudioCaptureTarget {
    #[cfg(windows)]
    pub fn process_by_name(name: &str, include_children: bool) -> Result<Self, String> {
        let pid = windows_impl::find_process_id_by_name(name)?;
        Ok(Self::Process {
            pid,
            include_children,
        })
    }

    #[cfg(not(windows))]
    pub fn process_by_name(_name: &str, _include_children: bool) -> Result<Self, String> {
        Err("WASAPI process loopback is only available on Windows".to_string())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioApplication {
    pub pid: u32,
    pub process_name: String,
    pub display_name: String,
    pub executable_path: Option<String>,
    /// Best-effort stream peak; it is not adjusted for app volume/mute and can be zero while active.
    pub peak_level: Option<f32>,
}

/// Lists processes with an active audio session on an active render endpoint.
/// Sessions belonging to the same PID are combined into one application entry.
#[cfg(windows)]
pub fn list_active_audio_applications() -> Result<Vec<AudioApplication>, String> {
    windows_impl::list_active_audio_applications()
}

#[cfg(not(windows))]
pub fn list_active_audio_applications() -> Result<Vec<AudioApplication>, String> {
    Err("WASAPI audio-session enumeration is only available on Windows".to_string())
}

// ? TEMP DIAGNOSTIC: first-frame timing vs raw audio chunks. Remove once the
// ? clip audio offset mystery is resolved. Originally added 2026-11-15.
pub mod first_frame_diag {
    use std::sync::Mutex;
    use std::time::Instant;

    // Reset per recording: these live in process-wide statics, but a single
    // daemon can run many recordings (changing settings restarts them).
    pub static VIDEO_START: Mutex<Option<Instant>> = Mutex::new(None);
    pub static AUDIO_START: Mutex<Option<Instant>> = Mutex::new(None);
    static DIAG_SINK: std::sync::OnceLock<fn(String)> = std::sync::OnceLock::new();

    fn lock(static_slot: &'static Mutex<Option<Instant>>) -> Option<Instant> {
        *static_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Writes through the sink installed by `capture.rs`; silently drops output
    /// when diagnostics are not wired up (or `DEBUG_MODE` is unset).
    pub fn install_diag_sink(writer: fn(String)) {
        let _ = DIAG_SINK.set(writer);
    }

    pub fn diag(line: impl std::fmt::Display) {
        // Only written when DEBUG_MODE is set; the info log mirrors the error log format.
        if let Some(writer) = DIAG_SINK.get() {
            writer(line.to_string());
        }
    }

    pub fn note_video_start(instant: Instant) {
        {
            let mut slot = VIDEO_START
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = Some(instant);
        }
        {
            let mut slot = AUDIO_START
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *slot = None;
        }
        diag(format!("video_instant={instant:?}"));
    }

    pub fn note_audio_start(instant: Instant) {
        let mut slot = AUDIO_START
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(instant);
    }

    pub fn finish_audio() {
        if let (Some(video), Some(audio)) = (lock(&VIDEO_START), lock(&AUDIO_START)) {
            diag(format!(
                "video_instant={video:?} audio_instant={audio:?} delta_ms={:.3}",
                if audio >= video {
                    audio.duration_since(video).as_secs_f64() * 1000.0
                } else {
                    -(video.duration_since(audio).as_secs_f64() * 1000.0)
                }
            ));
        } else {
            diag(format!(
                "incomplete: video={:?} audio={:?}",
                lock(&VIDEO_START),
                lock(&AUDIO_START)
            ));
        }
    }
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct AudioChunk {
    pub data: Vec<u8>,
    pub frame_count: u32,
    pub timestamp_100ns: u64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AudioCaptureSummary {
    pub frames: u64,
    pub bytes: u64,
    pub packets: u64,
    /// Silence inserted to keep the stream on the QPC timeline (gaps and idle time).
    pub silence_frames: u64,
    /// Already-delivered frames removed because a packet overlapped the timeline.
    pub dropped_frames: u64,
    pub discontinuities: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct AudioCaptureConfig {
    pub chunk_frames: usize,
    pub channel_capacity: usize,
    pub target: AudioCaptureTarget,
}

impl Default for AudioCaptureConfig {
    fn default() -> Self {
        Self {
            chunk_frames: 4096,
            channel_capacity: 8,
            target: AudioCaptureTarget::Desktop,
        }
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::{
        AudioApplication, AudioCaptureConfig, AudioCaptureSummary, AudioCaptureTarget, AudioChunk,
        AudioFormat, AudioSampleType,
    };
    use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
    use std::fs::File;
    use std::io::{self, Seek, SeekFrom, Write};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};
    use wasapi::{
        AudioCaptureClient, AudioClient, DeviceEnumerator, Direction, Handle, SampleType,
        StreamMode, WasapiError, WaveFormat, initialize_mta,
    };
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;

    const HNS_PER_SECOND: u64 = 10_000_000;
    const PROCESS_LOOPBACK_BUFFER_DURATION_HNS: i64 = 200_000;
    /// Device timing that disagrees by less than this is tolerated without correcting the stream.
    const CONTINUITY_TOLERANCE_MS: i128 = 2;
    /// Silence is pumped only this far behind the wall clock. WASAPI's buffer holds about 100 ms,
    /// so anything newer may still be on its way and must not be overwritten by silence.
    const SILENCE_PUMP_LAG_HNS: u64 = 1_500_000;
    /// Longest gap filled with silence. Longer gaps (system sleep) are cut out of the timeline,
    /// like the video recorder does, so both tracks skip the same stretch.
    const MAX_TIMELINE_CATCHUP_SECONDS: i128 = 30;

    #[derive(Debug)]
    struct ProcessInfo {
        pid: u32,
        parent_pid: u32,
        name: String,
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    pub(super) fn find_process_id_by_name(name: &str) -> Result<u32, String> {
        let processes = enumerate_processes()?;
        select_process_tree_root(name, &processes)
    }

    fn enumerate_processes() -> Result<Vec<ProcessInfo>, String> {
        let snapshot = OwnedHandle(
            unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
                .map_err(|e| format!("failed to enumerate Windows processes: {e}"))?,
        );
        let mut entry = PROCESSENTRY32W::default();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        unsafe { Process32FirstW(snapshot.0, &mut entry) }
            .map_err(|e| format!("failed to read the Windows process list: {e}"))?;

        let mut processes = Vec::new();
        loop {
            let name_len = entry
                .szExeFile
                .iter()
                .position(|character| *character == 0)
                .unwrap_or(entry.szExeFile.len());
            processes.push(ProcessInfo {
                pid: entry.th32ProcessID,
                parent_pid: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(&entry.szExeFile[..name_len]),
            });

            if unsafe { Process32NextW(snapshot.0, &mut entry) }.is_err() {
                break;
            }
        }

        Ok(processes)
    }

    fn normalize_process_name(name: &str) -> String {
        let file_name = name
            .trim()
            .rsplit(|character| character == '/' || character == '\\')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        file_name
            .strip_suffix(".exe")
            .unwrap_or(&file_name)
            .to_string()
    }

    fn select_process_tree_root(name: &str, processes: &[ProcessInfo]) -> Result<u32, String> {
        let normalized_name = normalize_process_name(name);
        if normalized_name.is_empty() {
            return Err("audio target process name must not be empty".to_string());
        }

        let matching: Vec<_> = processes
            .iter()
            .filter(|process| normalize_process_name(&process.name) == normalized_name)
            .collect();
        if matching.is_empty() {
            return Err(format!("no running process named `{name}` was found"));
        }

        let matching_pids: HashSet<_> = matching.iter().map(|process| process.pid).collect();
        let roots: Vec<_> = matching
            .into_iter()
            .filter(|process| !matching_pids.contains(&process.parent_pid))
            .collect();

        match roots.as_slice() {
            [root] => Ok(root.pid),
            [] => Err(format!(
                "could not identify a root process for `{name}` among its matching processes"
            )),
            _ => {
                let pids = roots
                    .iter()
                    .map(|process| process.pid.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(format!(
                    "multiple `{name}` process trees are running (root PIDs: {pids})"
                ))
            }
        }
    }

    pub(super) fn list_active_audio_applications() -> Result<Vec<AudioApplication>, String> {
        thread::Builder::new()
            .name("cleaver-wasapi-session-list".to_string())
            .spawn(|| {
                let _com = ComGuard::initialize()?;
                collect_active_audio_applications()
            })
            .map_err(|error| format!("failed to start WASAPI session enumeration: {error}"))?
            .join()
            .map_err(|_| "WASAPI session enumeration thread panicked".to_string())?
    }

    fn collect_active_audio_applications() -> Result<Vec<AudioApplication>, String> {
        let enumerator = DeviceEnumerator::new()
            .map_err(|error| format!("failed to create WASAPI device enumerator: {error}"))?;
        let devices = enumerator
            .get_device_collection(&Direction::Render)
            .map_err(|error| format!("failed to enumerate render devices: {error}"))?;
        let processes = enumerate_processes()?;
        let processes_by_pid: HashMap<_, _> = processes
            .iter()
            .map(|process| (process.pid, process))
            .collect();
        let mut executable_paths = HashMap::<u32, Option<String>>::new();
        let mut applications = BTreeMap::new();

        for device_index in 0..devices
            .get_nbr_devices()
            .map_err(|error| format!("failed to count render devices: {error}"))?
        {
            let Ok(device) = devices.get_device_at_index(device_index) else {
                continue;
            };
            let Ok(manager) = device.get_iaudiosessionmanager() else {
                continue;
            };
            let Ok(sessions) = manager.get_audiosessionenumerator() else {
                continue;
            };
            let Ok(session_count) = sessions.get_count() else {
                continue;
            };

            for session_index in 0..session_count.max(0) {
                let Ok(session) = sessions.get_session(session_index) else {
                    continue;
                };
                if !matches!(session.get_state(), Ok(wasapi::SessionState::Active)) {
                    continue;
                }

                let Ok(pid) = session.get_process_id() else {
                    continue;
                };
                if pid == 0 {
                    continue;
                }
                let Some(process) = processes_by_pid.get(&pid) else {
                    continue;
                };

                let display_name = session
                    .get_display_name()
                    .ok()
                    .map(|name| name.trim().to_string())
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| process.name.clone());
                let peak_level = session
                    .get_audiometerinformation()
                    .and_then(|meter| meter.get_peak_value())
                    .ok()
                    .filter(|level| level.is_finite());
                let executable_path = executable_paths
                    .entry(pid)
                    .or_insert_with(|| executable_path_for_process(pid).ok())
                    .clone();

                merge_audio_application(
                    &mut applications,
                    AudioApplication {
                        pid,
                        process_name: process.name.clone(),
                        display_name,
                        executable_path,
                        peak_level,
                    },
                );
            }
        }

        let mut applications: Vec<_> = applications.into_values().collect();
        applications.sort_by(|left, right| {
            left.display_name
                .to_lowercase()
                .cmp(&right.display_name.to_lowercase())
                .then_with(|| left.pid.cmp(&right.pid))
        });
        Ok(applications)
    }

    fn merge_audio_application(
        applications: &mut BTreeMap<u32, AudioApplication>,
        candidate: AudioApplication,
    ) {
        let pid = candidate.pid;
        let Some(existing) = applications.get_mut(&pid) else {
            applications.insert(pid, candidate);
            return;
        };

        if existing.display_name == existing.process_name
            && candidate.display_name != candidate.process_name
        {
            existing.display_name = candidate.display_name;
        }
        if existing.executable_path.is_none() {
            existing.executable_path = candidate.executable_path;
        }
        existing.peak_level = match (existing.peak_level, candidate.peak_level) {
            (Some(existing), Some(candidate)) => Some(existing.max(candidate)),
            (None, level) | (level, None) => level,
        };
    }

    fn executable_path_for_process(pid: u32) -> Result<String, String> {
        let process = OwnedHandle(
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                .map_err(|error| format!("failed to open process {pid}: {error}"))?,
        );
        let mut path = vec![0u16; 32_768];
        let mut path_len = path.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                process.0,
                PROCESS_NAME_WIN32,
                PWSTR(path.as_mut_ptr()),
                &mut path_len,
            )
        }
        .map_err(|error| format!("failed to read executable path for process {pid}: {error}"))?;
        path.truncate(path_len as usize);
        Ok(String::from_utf16_lossy(&path))
    }

    pub struct LoopbackCapture {
        pub format: AudioFormat,
        pub receiver: Receiver<AudioChunk>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<Result<AudioCaptureSummary, String>>>,
    }

    impl LoopbackCapture {
        pub fn start(config: AudioCaptureConfig) -> Result<Self, String> {
            if config.chunk_frames == 0 {
                return Err("audio chunk size must be greater than zero".to_string());
            }
            if config.channel_capacity == 0 {
                return Err("audio channel capacity must be greater than zero".to_string());
            }

            let (sender, receiver) = mpsc::sync_channel(config.channel_capacity);
            let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);

            let thread = thread::Builder::new()
                .name("cleaver-wasapi-loopback".to_string())
                .spawn(move || run_loopback(thread_stop, sender, ready_sender, config))
                .map_err(|e| format!("failed to start WASAPI thread: {e}"))?;

            let format = match ready_receiver.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(format)) => format,
                Ok(Err(error)) => {
                    stop.store(true, Ordering::Release);
                    let _ = thread.join();
                    return Err(error);
                }
                Err(error) => {
                    stop.store(true, Ordering::Release);
                    let _ = thread.join();
                    return Err(format!("WASAPI initialization timed out: {error}"));
                }
            };

            Ok(Self {
                format,
                receiver,
                stop,
                thread: Some(thread),
            })
        }

        pub fn stop(&mut self) -> Result<AudioCaptureSummary, String> {
            self.stop.store(true, Ordering::Release);
            let thread = self
                .thread
                .take()
                .ok_or_else(|| "WASAPI capture has already stopped".to_string())?;

            thread
                .join()
                .map_err(|_| "WASAPI capture thread panicked".to_string())?
        }

        pub fn request_stop(&self) {
            self.stop.store(true, Ordering::Release);
        }

        pub fn stop_handle(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.stop)
        }
    }

    impl Drop for LoopbackCapture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct ComGuard;

    impl ComGuard {
        fn initialize() -> Result<Self, String> {
            initialize_mta()
                .ok()
                .map_err(|e| format!("COM initialization failed: {e}"))?;
            Ok(Self)
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            wasapi::deinitialize();
        }
    }

    fn run_loopback(
        stop: Arc<AtomicBool>,
        sender: SyncSender<AudioChunk>,
        ready_sender: SyncSender<Result<AudioFormat, String>>,
        config: AudioCaptureConfig,
    ) -> Result<AudioCaptureSummary, String> {
        let _com = match ComGuard::initialize() {
            Ok(guard) => guard,
            Err(error) => {
                let _ = ready_sender.send(Err(error.clone()));
                return Err(error);
            }
        };

        let setup = setup_loopback(config.target);
        let (audio_client, capture_client, event, format) = match setup {
            Ok(value) => value,
            Err(error) => {
                let _ = ready_sender.send(Err(error.clone()));
                return Err(error);
            }
        };

        audio_client.start_stream().map_err(|e| {
            let error = format!("failed to start WASAPI stream: {e}");
            let _ = ready_sender.send(Err(error.clone()));
            error
        })?;
        let _ = ready_sender.send(Ok(format));

        let result = capture_loop(&stop, &sender, &capture_client, &event, format, config);
        let stop_result = audio_client
            .stop_stream()
            .map_err(|e| format!("failed to stop WASAPI stream: {e}"));

        match (result, stop_result) {
            (Ok(summary), Ok(())) => Ok(summary),
            (Err(error), _) => Err(error),
            (_, Err(error)) => Err(error),
        }
    }

    fn setup_loopback(
        target: AudioCaptureTarget,
    ) -> Result<(AudioClient, AudioCaptureClient, Handle, AudioFormat), String> {
        let (mut audio_client, source_name, buffer_duration_hns) = match target {
            AudioCaptureTarget::Desktop => {
                let enumerator = DeviceEnumerator::new()
                    .map_err(|e| format!("failed to enumerate audio devices: {e}"))?;
                let device = enumerator
                    .get_default_device(&Direction::Render)
                    .map_err(|e| format!("failed to find the default render device: {e}"))?;
                let device_name = device
                    .get_friendlyname()
                    .unwrap_or_else(|_| "unknown render device".to_string());
                let audio_client = device
                    .get_iaudioclient()
                    .map_err(|e| format!("failed to create audio client: {e}"))?;
                let (_, minimum_period) = audio_client
                    .get_device_period()
                    .map_err(|e| format!("failed to read audio device period: {e}"))?;
                (
                    audio_client,
                    format!("render device {device_name}"),
                    minimum_period.max(100_000),
                )
            }
            AudioCaptureTarget::Process {
                pid,
                include_children,
            } => {
                let audio_client = AudioClient::new_application_loopback_client(pid, include_children)
                    .map_err(|e| {
                        format!(
                            "failed to create WASAPI process loopback for PID {pid} (requires Windows build 20348 or later): {e}"
                        )
                    })?;
                (
                    audio_client,
                    format!("process PID {pid}"),
                    PROCESS_LOOPBACK_BUFFER_DURATION_HNS,
                )
            }
        };

        let format = AudioFormat::desktop_default();
        let wave_format = WaveFormat::new(
            format.bits_per_sample as usize,
            format.bits_per_sample as usize,
            &SampleType::Float,
            format.sample_rate as usize,
            format.channels as usize,
            None,
        );
        let mode = StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns,
        };

        audio_client
            .initialize_client(&wave_format, &Direction::Capture, &mode)
            .map_err(|e| format!("failed to initialize WASAPI loopback for {source_name}: {e}"))?;
        let event = audio_client
            .set_get_eventhandle()
            .map_err(|e| format!("failed to create WASAPI event: {e}"))?;
        let capture_client = audio_client
            .get_audiocaptureclient()
            .map_err(|e| format!("failed to create audio capture client: {e}"))?;

        Ok((audio_client, capture_client, event, format))
    }

    /// Places captured frames on the QPC timeline that WASAPI timestamps are expressed in.
    ///
    /// Frame `n` is due at `origin + n / sample_rate`. Each device packet is placed at its own
    /// timestamp: time the device skipped is filled with silence, and time the stream already
    /// covered is dropped. Chunk timestamps therefore follow the stream exactly, instead of
    /// being inferred from earlier chunks, and silent periods keep the audio timeline moving.
    struct SampleClock {
        sample_rate: u64,
        origin_hns: Option<u64>,
        /// Index of the next frame to be appended to the queue.
        next_frame: u64,
        /// Index of the first frame still in the queue, which is the next chunk's start.
        chunk_start: u64,
    }

    impl SampleClock {
        fn new(sample_rate: u32) -> Self {
            Self {
                sample_rate: u64::from(sample_rate),
                origin_hns: None,
                next_frame: 0,
                chunk_start: 0,
            }
        }

        fn hns_for_frames(&self, frames: u64) -> u64 {
            u64::try_from(
                u128::from(frames) * u128::from(HNS_PER_SECOND) / u128::from(self.sample_rate),
            )
            .unwrap_or(u64::MAX)
        }

        fn frame_at(&self, timestamp_hns: u64) -> Option<i128> {
            let origin = i128::from(self.origin_hns?);
            let offset = i128::from(timestamp_hns) - origin;
            Some(
                (offset * i128::from(self.sample_rate) + i128::from(HNS_PER_SECOND) / 2)
                    / i128::from(HNS_PER_SECOND),
            )
        }

        fn chunk_timestamp(&self) -> u64 {
            match self.origin_hns {
                Some(origin) => origin.saturating_add(self.hns_for_frames(self.chunk_start)),
                None => 0,
            }
        }

        fn tolerance_frames(&self) -> i128 {
            i128::from(self.sample_rate) * CONTINUITY_TOLERANCE_MS / 1_000
        }

        fn reanchor(&mut self, timestamp_hns: u64) {
            self.origin_hns =
                Some(timestamp_hns.saturating_sub(self.hns_for_frames(self.next_frame)));
        }

        fn push_silence(
            &mut self,
            queue: &mut VecDeque<u8>,
            frames: u64,
            block_align: usize,
            summary: &mut AudioCaptureSummary,
        ) {
            queue.extend(std::iter::repeat_n(0u8, frames as usize * block_align));
            self.next_frame += frames;
            summary.silence_frames += frames;
        }

        /// Fills silence up to `target`. A gap beyond the catch-up limit moves the origin forward
        /// instead, so the excess is cut from the timeline rather than written as silence.
        fn fill_to(
            &mut self,
            queue: &mut VecDeque<u8>,
            target: i128,
            block_align: usize,
            summary: &mut AudioCaptureSummary,
        ) {
            let expected = i128::from(self.next_frame);
            let max_gap = i128::from(self.sample_rate) * MAX_TIMELINE_CATCHUP_SECONDS;
            let mut gap = target - expected;
            if gap > max_gap {
                let excess = (gap - max_gap) as u64;
                let origin = self.origin_hns.unwrap_or(0);
                self.origin_hns = Some(origin.saturating_add(self.hns_for_frames(excess)));
                summary.discontinuities += 1;
                gap = max_gap;
            }
            if gap > 0 {
                self.push_silence(queue, gap as u64, block_align, summary);
            }
        }

        fn accept(
            &mut self,
            queue: &mut VecDeque<u8>,
            mut packet: Vec<u8>,
            timestamp_hns: u64,
            block_align: usize,
            summary: &mut AudioCaptureSummary,
        ) {
            let frames = (packet.len() / block_align) as u64;
            if frames == 0 {
                return;
            }
            if timestamp_hns == 0 {
                // Without a timestamp the data can only be kept in order.
                queue.extend(packet);
                self.next_frame += frames;
                return;
            }
            if self.origin_hns.is_none() {
                self.reanchor(timestamp_hns);
            }

            let index = self.frame_at(timestamp_hns).unwrap_or(0);
            let expected = i128::from(self.next_frame);
            let tolerance = self.tolerance_frames();
            if index > expected + tolerance {
                self.fill_to(queue, index, block_align, summary);
            } else if index < expected - tolerance {
                let overlap = (expected - index) as u64;
                if overlap > self.sample_rate {
                    // More than a second behind: the device restarted or its clock jumped.
                    // Re-anchor rather than discarding audio until the clock catches up.
                    self.reanchor(timestamp_hns);
                    summary.discontinuities += 1;
                } else {
                    let skip = overlap.min(frames);
                    packet.drain(..skip as usize * block_align);
                    summary.dropped_frames += skip;
                }
            }

            let appended = (packet.len() / block_align) as u64;
            queue.extend(packet);
            self.next_frame += appended;
        }

        /// Fills silence up to `now_hns - lag_hns`, so the timeline keeps moving when the device
        /// delivers nothing (WASAPI loopback is quiet while nothing plays).
        fn pump_to(
            &mut self,
            queue: &mut VecDeque<u8>,
            now_hns: u64,
            lag_hns: u64,
            block_align: usize,
            summary: &mut AudioCaptureSummary,
        ) {
            if self.origin_hns.is_none() {
                return;
            }
            let Some(target) = self.frame_at(now_hns.saturating_sub(lag_hns)) else {
                return;
            };
            let expected = i128::from(self.next_frame);
            if target > expected + self.tolerance_frames() {
                self.fill_to(queue, target, block_align, summary);
            }
        }
    }

    fn drain_packets(
        capture_client: &AudioCaptureClient,
        clock: &mut SampleClock,
        queue: &mut VecDeque<u8>,
        block_align: usize,
        summary: &mut AudioCaptureSummary,
    ) -> Result<(), String> {
        while let Some(packet_frames) = capture_client
            .get_next_packet_size()
            .map_err(|e| format!("failed to inspect WASAPI packet: {e}"))?
        {
            if packet_frames == 0 {
                break;
            }

            let mut packet = vec![0u8; packet_frames as usize * block_align];
            let (frames_read, info) = capture_client
                .read_from_device(&mut packet)
                .map_err(|e| format!("failed to read WASAPI packet: {e}"))?;
            packet.truncate(frames_read as usize * block_align);

            if info.flags.silent {
                packet.fill(0);
            }
            if info.flags.data_discontinuity {
                summary.discontinuities += 1;
            }
            summary.packets += 1;
            let timestamp = if info.flags.timestamp_error {
                0
            } else {
                info.timestamp
            };
            clock.accept(queue, packet, timestamp, block_align, summary);
        }
        Ok(())
    }

    fn qpc_now_hns() -> Option<u64> {
        let mut frequency = 0i64;
        let mut counter = 0i64;
        unsafe { QueryPerformanceFrequency(&mut frequency) }.ok()?;
        unsafe { QueryPerformanceCounter(&mut counter) }.ok()?;
        if frequency <= 0 || counter < 0 {
            return None;
        }
        u64::try_from(counter as u128 * u128::from(HNS_PER_SECOND) / frequency as u128).ok()
    }

    fn capture_loop(
        stop: &Arc<AtomicBool>,
        sender: &SyncSender<AudioChunk>,
        capture_client: &AudioCaptureClient,
        event: &Handle,
        format: AudioFormat,
        config: AudioCaptureConfig,
    ) -> Result<AudioCaptureSummary, String> {
        let block_align = format.bytes_per_frame();
        let chunk_bytes = block_align * config.chunk_frames;
        let mut queue = VecDeque::with_capacity(chunk_bytes * 2);
        let mut clock = SampleClock::new(format.sample_rate);
        let mut summary = AudioCaptureSummary::default();

        while !stop.load(Ordering::Acquire) {
            drain_packets(
                capture_client,
                &mut clock,
                &mut queue,
                block_align,
                &mut summary,
            )?;
            if let Some(now) = qpc_now_hns() {
                clock.pump_to(
                    &mut queue,
                    now,
                    SILENCE_PUMP_LAG_HNS,
                    block_align,
                    &mut summary,
                );
            }

            while queue.len() >= chunk_bytes {
                let data = take_bytes(&mut queue, chunk_bytes);
                let frame_count = config.chunk_frames as u32;
                send_chunk(
                    sender,
                    stop,
                    AudioChunk {
                        data,
                        frame_count,
                        timestamp_100ns: clock.chunk_timestamp(),
                    },
                )?;
                clock.chunk_start += u64::from(frame_count);
                summary.frames += u64::from(frame_count);
                summary.bytes += chunk_bytes as u64;
            }

            match event.wait_for_event(100) {
                Ok(()) | Err(WasapiError::EventTimeout) => {}
                Err(_error) if stop.load(Ordering::Acquire) => break,
                Err(error) => return Err(format!("WASAPI event wait failed: {error}")),
            }
        }

        // Keep what the device delivered before stopping, then run the timeline up to the stop
        // time so audio and video end together.
        drain_packets(
            capture_client,
            &mut clock,
            &mut queue,
            block_align,
            &mut summary,
        )?;
        if let Some(now) = qpc_now_hns() {
            clock.pump_to(&mut queue, now, 0, block_align, &mut summary);
        }

        if !queue.is_empty() {
            let frames = queue.len() / block_align;
            let data = take_bytes(&mut queue, frames * block_align);
            send_chunk(
                sender,
                stop,
                AudioChunk {
                    data,
                    frame_count: frames as u32,
                    timestamp_100ns: clock.chunk_timestamp(),
                },
            )?;
            summary.frames += frames as u64;
            summary.bytes += (frames * block_align) as u64;
        }

        Ok(summary)
    }

    fn send_chunk(
        sender: &SyncSender<AudioChunk>,
        stop: &Arc<AtomicBool>,
        mut chunk: AudioChunk,
    ) -> Result<(), String> {
        loop {
            match sender.try_send(chunk) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(returned)) => {
                    if stop.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    chunk = returned;
                    thread::yield_now();
                }
                Err(TrySendError::Disconnected(_)) => {
                    return Err("audio consumer disconnected".to_string());
                }
            }
        }
    }

    fn take_bytes(queue: &mut VecDeque<u8>, count: usize) -> Vec<u8> {
        (0..count)
            .map(|_| queue.pop_front().expect("audio queue has enough bytes"))
            .collect()
    }

    pub fn capture_to_wav(
        path: &Path,
        duration: Duration,
        target: AudioCaptureTarget,
    ) -> Result<AudioCaptureSummary, String> {
        let mut capture = LoopbackCapture::start(AudioCaptureConfig {
            target,
            ..AudioCaptureConfig::default()
        })?;
        let format = capture.format;
        let mut file = File::create(path).map_err(|e| format!("creating WAV file: {e}"))?;
        write_wav_header(&mut file, format, 0).map_err(|e| format!("writing WAV header: {e}"))?;

        let deadline = Instant::now() + duration;
        let mut written = AudioCaptureSummary::default();
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match capture
                .receiver
                .recv_timeout(remaining.min(Duration::from_millis(100)))
            {
                Ok(chunk) => {
                    file.write_all(&chunk.data)
                        .map_err(|e| format!("writing WAV samples: {e}"))?;
                    written.frames += u64::from(chunk.frame_count);
                    written.bytes += chunk.data.len() as u64;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        capture
            .stop()
            .map_err(|e| format!("stopping WASAPI capture: {e}"))?;
        while let Ok(chunk) = capture.receiver.try_recv() {
            file.write_all(&chunk.data)
                .map_err(|e| format!("writing final WAV samples: {e}"))?;
            written.frames += u64::from(chunk.frame_count);
            written.bytes += chunk.data.len() as u64;
        }

        let data_len = u32::try_from(written.bytes)
            .map_err(|_| "WAV output is too large for the diagnostic writer".to_string())?;
        write_wav_header(&mut file, format, data_len)
            .map_err(|e| format!("finalizing WAV header: {e}"))?;
        file.flush()
            .map_err(|e| format!("flushing WAV file: {e}"))?;

        Ok(written)
    }

    pub fn capture_loopback_to_wav(
        path: &Path,
        duration: Duration,
    ) -> Result<AudioCaptureSummary, String> {
        capture_to_wav(path, duration, AudioCaptureTarget::Desktop)
    }

    fn write_wav_header(file: &mut File, format: AudioFormat, data_len: u32) -> io::Result<()> {
        let format_code = match format.sample_type {
            AudioSampleType::Float => 3u16,
            AudioSampleType::Int => 1u16,
        };
        let block_align = format.bytes_per_frame() as u16;

        file.seek(SeekFrom::Start(0))?;
        file.write_all(b"RIFF")?;
        file.write_all(&(36u32.saturating_add(data_len)).to_le_bytes())?;
        file.write_all(b"WAVE")?;
        file.write_all(b"fmt ")?;
        file.write_all(&16u32.to_le_bytes())?;
        file.write_all(&format_code.to_le_bytes())?;
        file.write_all(&format.channels.to_le_bytes())?;
        file.write_all(&format.sample_rate.to_le_bytes())?;
        file.write_all(&format.byte_rate().to_le_bytes())?;
        file.write_all(&block_align.to_le_bytes())?;
        file.write_all(&format.bits_per_sample.to_le_bytes())?;
        file.write_all(b"data")?;
        file.write_all(&data_len.to_le_bytes())?;
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use std::collections::BTreeMap;

        use super::{
            AudioApplication, ProcessInfo, merge_audio_application, normalize_process_name,
            select_process_tree_root,
        };

        fn process(pid: u32, parent_pid: u32, name: &str) -> ProcessInfo {
            ProcessInfo {
                pid,
                parent_pid,
                name: name.to_string(),
            }
        }

        #[test]
        fn process_name_matches_without_exe_and_selects_process_tree_root() {
            let processes = [
                process(100, 1, "zen.exe"),
                process(101, 100, "zen.exe"),
                process(102, 100, "zen.exe"),
                process(200, 1, "other.exe"),
            ];

            assert_eq!(select_process_tree_root("Zen", &processes), Ok(100));
            assert_eq!(normalize_process_name("C:\\Apps\\ZEN.EXE"), "zen");
        }

        #[test]
        fn process_name_lookup_rejects_multiple_roots() {
            let processes = [process(100, 1, "zen.exe"), process(200, 1, "zen.exe")];

            let error = select_process_tree_root("Zen", &processes).unwrap_err();
            assert!(error.contains("multiple `Zen` process trees"));
        }

        #[test]
        fn process_name_lookup_reports_missing_process() {
            let error = select_process_tree_root("Zen", &[]).unwrap_err();
            assert!(error.contains("no running process named `Zen`"));
        }

        #[test]
        fn duplicate_sessions_merge_by_pid_and_keep_the_highest_peak() {
            let mut applications = BTreeMap::new();
            merge_audio_application(
                &mut applications,
                AudioApplication {
                    pid: 100,
                    process_name: "zen.exe".to_string(),
                    display_name: "Zen Browser".to_string(),
                    executable_path: Some("C:\\Apps\\zen.exe".to_string()),
                    peak_level: Some(0.25),
                },
            );
            merge_audio_application(
                &mut applications,
                AudioApplication {
                    pid: 100,
                    process_name: "zen.exe".to_string(),
                    display_name: "zen.exe".to_string(),
                    executable_path: None,
                    peak_level: Some(0.75),
                },
            );

            assert_eq!(applications.len(), 1);
            let application = applications.get(&100).unwrap();
            assert_eq!(application.display_name, "Zen Browser");
            assert_eq!(
                application.executable_path.as_deref(),
                Some("C:\\Apps\\zen.exe")
            );
            assert_eq!(application.peak_level, Some(0.75));
        }
    }
}

#[cfg(windows)]
#[allow(unused_imports)]
pub use windows_impl::{LoopbackCapture, capture_loopback_to_wav, capture_to_wav};

#[cfg(not(windows))]
pub fn capture_loopback_to_wav(
    _path: &Path,
    _duration: Duration,
) -> Result<AudioCaptureSummary, String> {
    Err("WASAPI loopback capture is only available on Windows".to_string())
}

#[cfg(not(windows))]
pub fn capture_to_wav(
    _path: &Path,
    _duration: Duration,
    _target: AudioCaptureTarget,
) -> Result<AudioCaptureSummary, String> {
    Err("WASAPI loopback capture is only available on Windows".to_string())
}
