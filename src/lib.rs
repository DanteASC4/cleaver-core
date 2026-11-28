// The capture-only façade deliberately omits some CLI-only commands and helpers.
#![allow(dead_code, unused_imports, unused_mut, unused_variables)]

mod audio;
mod capture;
mod error_log;
mod fragment;
mod manifest;
mod paths;
mod platform;
mod playback;
mod recorder;
mod settings;

use std::sync::atomic::AtomicU64;

pub use audio::AudioCaptureTarget;
pub use capture::Metrics;
pub use fragment::{FragStore, Fragment, TrackKind};
pub use paths::{PathMan, RecordingPaths};
pub use platform::{CaptureError, ScreenCapture};
pub use playback::{AudioTrackProfile, PlaybackSegment, PlaybackSnapshot, VideoTrackProfile};
pub use recorder::{Marker, Recorder, RecorderCommand, RecordingSummary};
pub use settings::{EncoderKind, QualityPreset, RecordingSettings, VideoProfile};

pub static REVISION: AtomicU64 = AtomicU64::new(0);
