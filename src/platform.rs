#[derive(Debug)]
pub enum CaptureError {
    Timeout,
    /// The capture session ended and has to be recreated before frames resume.
    Stopped(String),
    Other(String),
}

/// One captured frame in the capture pixel format, sized to the capture output.
pub(crate) struct CapturedFrame {
    pub pixels: Vec<u8>,
    pub size: (usize, usize),
    pub timestamp: std::time::Instant,
}

#[cfg(windows)]
mod windows {
    use super::{CaptureError, CapturedFrame};
    use dxgi_capture_rs::{CaptureError as DxgiCaptureError, DXGIManager};
    use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TryRecvError, TrySendError};
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use std::time::{Duration, Instant};
    use wgc::{FrameSize, PixelFormat, Wgc};
    use windows::Win32::Foundation::{LPARAM, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_QUIT,
    };

    pub struct ScreenCapture {
        inner: ScreenCaptureInner,
    }

    enum ScreenCaptureInner {
        Dxgi {
            manager: DXGIManager,
        },
        Wgc {
            frames: Arc<Mutex<mpsc::Receiver<WgcMessage>>>,
            thread_id: u32,
            handle: Option<std::thread::JoinHandle<()>>,
            stop: Arc<AtomicBool>,
            geometry: (usize, usize),
        },
    }

    enum WgcMessage {
        Frame(Vec<u8>, (usize, usize), Instant),
        Error(String),
    }

    impl ScreenCapture {
        /// Starts Windows Graphics Capture on the primary monitor. Frames are scaled on the
        /// GPU to `width` x `height`, and WGC is asked for at most `fps` frames per second.
        pub fn new_sized(width: u32, height: u32, fps: u32) -> Result<Self, String> {
            Self::start(
                Some((width, height)),
                Some(Duration::from_secs_f64(1.0 / f64::from(fps.max(1)))),
            )
        }

        fn start(
            output: Option<(u32, u32)>,
            min_update_interval: Option<Duration>,
        ) -> Result<Self, String> {
            let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
            // HMONITOR is a raw pointer and therefore not Send; pass the handle by value.
            let monitor = monitor.0 as usize;
            let (init_tx, init_rx) = mpsc::channel::<Result<((usize, usize), u32), String>>();
            let (frame_tx, frame_rx) = mpsc::sync_channel::<WgcMessage>(1);
            let frame_rx = Arc::new(Mutex::new(frame_rx));
            let worker_frame_rx = Arc::clone(&frame_rx);
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = Arc::clone(&stop);

            let handle = std::thread::Builder::new()
                .name("cleaver-wgc".to_string())
                .spawn(move || {
                    run_wgc_session(
                        monitor,
                        init_tx,
                        frame_tx,
                        worker_frame_rx,
                        worker_stop,
                        output,
                        min_update_interval,
                    )
                })
                .map_err(|error| format!("WGC capture thread spawn failed: {error}"))?;

            let ((width, height), thread_id) = match init_rx.recv() {
                Ok(Ok(initialized)) => initialized,
                Ok(Err(error)) => {
                    let _ = handle.join();
                    return Err(error);
                }
                Err(error) => {
                    let _ = handle.join();
                    return Err(format!(
                        "WGC capture thread stopped before initialization: {error}"
                    ));
                }
            };

            Ok(Self {
                inner: ScreenCaptureInner::Wgc {
                    frames: frame_rx,
                    thread_id,
                    handle: Some(handle),
                    stop,
                    geometry: (width, height),
                },
            })
        }

        /// Keeps the legacy DXGI backend available for a future capture-method setting.
        pub(crate) fn new_dxgi(timeout_ms: u32) -> Result<Self, String> {
            let manager = DXGIManager::new(timeout_ms)
                .map_err(|error| format!("DXGI initialization failed: {error}"))?;
            Ok(Self {
                inner: ScreenCaptureInner::Dxgi { manager },
            })
        }

        pub(crate) fn stop(&mut self) {
            if let ScreenCaptureInner::Wgc {
                thread_id,
                handle,
                stop,
                ..
            } = &mut self.inner
                && let Some(handle) = handle.take()
            {
                stop.store(true, Ordering::Release);
                // The worker creates its message queue before reporting initialization complete.
                if let Err(error) =
                    unsafe { PostThreadMessageW(*thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
                {
                    crate::error_log::log_error("WGC shutdown message", error);
                }
                let _ = handle.join();
            }
        }

        pub fn geometry(&self) -> (usize, usize) {
            match &self.inner {
                ScreenCaptureInner::Dxgi { manager } => manager.geometry(),
                ScreenCaptureInner::Wgc { geometry, .. } => *geometry,
            }
        }

        /// Blocks until a frame arrives or `timeout` passes. Used once, when a recording starts.
        pub(crate) fn wait_for_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<CapturedFrame, CaptureError> {
            match &mut self.inner {
                ScreenCaptureInner::Dxgi { manager } => manager
                    .capture_frame_components()
                    .map(|(pixels, size)| CapturedFrame {
                        pixels,
                        size,
                        timestamp: Instant::now(),
                    })
                    .map_err(map_dxgi_error),
                ScreenCaptureInner::Wgc { frames, .. } => {
                    let frames = frames.lock().map_err(|_| {
                        CaptureError::Other("WGC frame receiver lock was poisoned".to_string())
                    })?;
                    let deadline = Instant::now() + timeout;
                    loop {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        match frames.recv_timeout(remaining) {
                            Ok(WgcMessage::Frame(pixels, size, timestamp)) => {
                                return Ok(CapturedFrame {
                                    pixels,
                                    size,
                                    timestamp,
                                });
                            }
                            Ok(WgcMessage::Error(_)) => {}
                            Err(RecvTimeoutError::Timeout) => return Err(CaptureError::Timeout),
                            Err(RecvTimeoutError::Disconnected) => {
                                return Err(CaptureError::Stopped(
                                    "WGC capture thread stopped unexpectedly".to_string(),
                                ));
                            }
                        }
                    }
                }
            }
        }

        /// Returns the newest frame captured since the last call, without waiting.
        /// `Ok(None)` means nothing new arrived, which is normal when the desktop is static.
        pub(crate) fn latest_frame(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
            match &mut self.inner {
                ScreenCaptureInner::Dxgi { manager } => match manager.capture_frame_components() {
                    Ok((pixels, size)) => Ok(Some(CapturedFrame {
                        pixels,
                        size,
                        timestamp: Instant::now(),
                    })),
                    Err(DxgiCaptureError::Timeout) => Ok(None),
                    Err(other) => Err(CaptureError::Other(format!("{other:?}"))),
                },
                ScreenCaptureInner::Wgc { frames, .. } => {
                    let frames = frames.lock().map_err(|_| {
                        CaptureError::Other("WGC frame receiver lock was poisoned".to_string())
                    })?;
                    let mut latest = None;
                    let mut last_error = None;
                    loop {
                        match frames.try_recv() {
                            Ok(WgcMessage::Frame(pixels, size, timestamp)) => {
                                latest = Some(CapturedFrame {
                                    pixels,
                                    size,
                                    timestamp,
                                });
                            }
                            Ok(WgcMessage::Error(message)) => last_error = Some(message),
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => {
                                if latest.is_some() {
                                    break;
                                }
                                return Err(CaptureError::Stopped(
                                    "WGC capture thread stopped unexpectedly".to_string(),
                                ));
                            }
                        }
                    }

                    match (latest, last_error) {
                        (Some(frame), _) => Ok(Some(frame)),
                        (None, Some(message)) => Err(CaptureError::Other(message)),
                        (None, None) => Ok(None),
                    }
                }
            }
        }
    }

    fn map_dxgi_error(error: DxgiCaptureError) -> CaptureError {
        match error {
            DxgiCaptureError::Timeout => CaptureError::Timeout,
            other => CaptureError::Other(format!("{other:?}")),
        }
    }

    impl Drop for ScreenCapture {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn run_wgc_session(
        monitor: usize,
        init_tx: mpsc::Sender<Result<((usize, usize), u32), String>>,
        frame_tx: SyncSender<WgcMessage>,
        frame_rx: Arc<Mutex<mpsc::Receiver<WgcMessage>>>,
        stop: Arc<AtomicBool>,
        output: Option<(u32, u32)>,
        min_update_interval: Option<Duration>,
    ) {
        let thread_id = unsafe { GetCurrentThreadId() };
        // Create the Win32 message queue before the owning thread can request shutdown.
        let mut message = MSG::default();
        unsafe {
            let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
        }
        let monitor = HMONITOR(monitor as *mut core::ffi::c_void);

        let (mut wgc, width, height) = match wgc_session(monitor, min_update_interval) {
            Ok(session) => session,
            Err(error) => {
                let _ = init_tx.send(Err(error));
                return;
            }
        };

        // Frames are read back at the output size, so the GPU does the scaling and the CPU
        // copies fewer bytes per frame.
        let (out_width, out_height) = output.unwrap_or((width as u32, height as u32));
        let out_size = (out_width as usize, out_height as usize);
        let _ = init_tx.send(Ok((out_size, thread_id)));

        for frame in &mut wgc {
            if stop.load(Ordering::Acquire) {
                break;
            }

            match frame {
                Ok(frame) => {
                    let timestamp = frame.render_time().unwrap_or_else(|_| Instant::now());
                    match frame.pixels_fitted(FrameSize {
                        width: out_width,
                        height: out_height,
                    }) {
                        Ok(pixels) => {
                            if !send_latest_frame(
                                &frame_tx,
                                &frame_rx,
                                WgcMessage::Frame(pixels, out_size, timestamp),
                            ) {
                                break;
                            }
                        }
                        Err(error) => {
                            if !send_latest_frame(
                                &frame_tx,
                                &frame_rx,
                                WgcMessage::Error(format!("WGC frame read failed: {error}")),
                            ) {
                                break;
                            }
                        }
                    }
                }
                Err(error) => {
                    if !send_latest_frame(
                        &frame_tx,
                        &frame_rx,
                        WgcMessage::Error(format!("WGC capture failed: {error}")),
                    ) {
                        break;
                    }
                }
            }
        }
    }

    fn send_latest_frame(
        frame_tx: &SyncSender<WgcMessage>,
        frame_rx: &Mutex<mpsc::Receiver<WgcMessage>>,
        message: WgcMessage,
    ) -> bool {
        let message = match frame_tx.try_send(message) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(message)) => message,
        };

        let receiver = match frame_rx.lock() {
            Ok(receiver) => receiver,
            Err(_) => return false,
        };
        match receiver.try_recv() {
            Ok(_) | Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return false,
        }

        match frame_tx.try_send(message) {
            Ok(()) | Err(TrySendError::Full(_)) => true,
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    fn wgc_session(
        monitor: HMONITOR,
        min_update_interval: Option<Duration>,
    ) -> Result<(Wgc, usize, usize), String> {
        let mut builder = Wgc::new_from_monitor(monitor)
            .map_err(|error| format!("WGC capture item creation failed: {error}"))?
            .pixel_format(PixelFormat::BGRA8)
            .frame_queue_length(2);

        if wgc::is_cursor_configurable().unwrap_or(false) {
            builder = builder.capture_cursor(false);
        }
        if wgc::is_border_configurable().unwrap_or(false) {
            builder = builder.display_border(false);
        }
        if let Some(interval) = min_update_interval
            && wgc::is_min_update_interval_configurable().unwrap_or(false)
        {
            builder = builder.min_update_interval(interval);
        }

        let wgc = builder
            .build()
            .map_err(|error| format!("WGC capture session initialization failed: {error}"))?;

        let size = wgc
            .item()
            .Size()
            .map_err(|error| format!("WGC capture item size query failed: {error}"))?;
        let width = size.Width.max(0) as usize;
        let height = size.Height.max(0) as usize;
        if width == 0 || height == 0 {
            return Err("WGC capture item has invalid dimensions".to_string());
        }
        Ok((wgc, width, height))
    }
}

#[cfg(windows)]
pub use windows::ScreenCapture;

#[cfg(not(windows))]
pub struct ScreenCapture;

#[cfg(not(windows))]
impl ScreenCapture {
    pub fn new_sized(_width: u32, _height: u32, _fps: u32) -> Result<Self, String> {
        todo!("Linux screen capture is not implemented yet")
    }

    pub(crate) fn new_dxgi(_timeout_ms: u32) -> Result<Self, String> {
        todo!("Linux screen capture is not implemented yet")
    }

    pub(crate) fn stop(&mut self) {}

    pub fn geometry(&self) -> (usize, usize) {
        todo!("Linux screen capture is not implemented yet")
    }

    pub(crate) fn wait_for_frame(
        &mut self,
        _timeout: std::time::Duration,
    ) -> Result<CapturedFrame, CaptureError> {
        todo!("Linux screen capture is not implemented yet")
    }

    pub(crate) fn latest_frame(&mut self) -> Result<Option<CapturedFrame>, CaptureError> {
        todo!("Linux screen capture is not implemented yet")
    }
}
