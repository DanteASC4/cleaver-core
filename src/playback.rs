use crate::fragment::{FragStore, Fragment, TrackKind};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct VideoTrackProfile {
    pub representation_id: String,
    pub codec: String,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub framerate: Option<String>,
    pub bitrate: Option<u64>,
    pub bandwidth: Option<u64>,
    pub timescale: u64,
    // pub frame_rate: Option<String>,
}

impl VideoTrackProfile {
    pub fn new(
        representation_id: String,
        codec: String,
        mime_type: String,
        width: u32,
        height: u32,
        framerate: Option<String>,
        bitrate: Option<u64>,
        bandwidth: Option<u64>,
        timescale: u64,
        frame_rate: Option<String>,
    ) -> Self {
        Self {
            representation_id,
            codec,
            mime_type,
            width,
            height,
            framerate,
            bitrate,
            bandwidth,
            timescale,
            // frame_rate,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioTrackProfile {
    pub representation_id: String,
    pub codec: String,
    pub mime_type: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate: Option<u64>,
    pub bandwidth: Option<u64>,
    pub timescale: u64,
}

#[derive(Debug, Clone)]
pub struct PlaybackSegment {
    pub id: String,
    pub start_ticks: u64,
    pub duration_ticks: u64,
    pub public_url: String,
    pub byte_size: u64,
}

impl PlaybackSegment {
    pub fn new(
        id: &str,
        start_ticks: u64,
        duration_ticks: u64,
        public_url: String,
        byte_size: u64,
    ) -> Self {
        Self {
            id: id.to_string(),
            start_ticks,
            duration_ticks,
            public_url,
            byte_size,
        }
    }

    pub fn frag_to_playback_segment(frag: &Fragment) -> PlaybackSegment {
        let public_url = match frag.track {
            TrackKind::Video => format!("/v1/playback/segment/{}", frag.pos),
            TrackKind::Audio => format!("/v1/playback/audio/segment/{}", frag.pos),
        };

        PlaybackSegment::new(
            &frag.id,
            frag.start_ticks,
            frag.duration_ticks,
            public_url,
            frag.byte_size,
        )
    }
}

#[derive(Debug, Clone)]
pub struct PlaybackSnapshot {
    pub revision: u64,
    pub live: bool,
    pub track: VideoTrackProfile,
    pub audio_track: Option<AudioTrackProfile>,
    pub init_url: String,
    pub audio_init_url: Option<String>,
    pub time_shift_buffer_depth: Duration,
    pub window_start_ticks: u64,
    pub window_end_ticks: u64,
    pub segments: Vec<PlaybackSegment>,
    pub audio_segments: Vec<PlaybackSegment>,
}

impl PlaybackSnapshot {
    pub fn new(
        id: &str,
        revision: u64,
        live: bool,
        track: VideoTrackProfile,
        current_fragments: FragStore,
        audio_track: Option<AudioTrackProfile>,
        audio_fragments: Option<FragStore>,
    ) -> Self {
        let time_shift_buffer_depth = Duration::from_secs(current_fragments.max_duration());
        let segments = current_fragments
            .frags
            .iter()
            .map(PlaybackSegment::frag_to_playback_segment)
            .collect();
        let audio_segments = audio_fragments
            .map(|frags| {
                frags
                    .frags
                    .iter()
                    .map(PlaybackSegment::frag_to_playback_segment)
                    .collect()
            })
            .unwrap_or_default();

        // println!("Video track profile for snapshot:");
        // println!("{:#?}", track);

        // Start = first_frag.start_ticks
        let window_start = current_fragments
            .first()
            .map(|f| f.start_ticks)
            .unwrap_or(0);
        // End = last_frag.start_ticks + last_frag.duration_ticks
        let window_end = current_fragments
            .last()
            .map(|f| f.start_ticks + f.duration_ticks)
            .unwrap_or(0);

        Self {
            revision,
            live,
            track,
            audio_track,
            init_url: "/v1/playback/init.mp4".to_string(),
            audio_init_url: Some("/v1/playback/audio/init.mp4".to_string()),
            time_shift_buffer_depth,
            window_start_ticks: window_start,
            window_end_ticks: window_end,
            segments,
            audio_segments,
        }
    }
}
