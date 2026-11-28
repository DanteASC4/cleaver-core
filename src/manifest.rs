use colored::Colorize;
use dash_mpd::{
    AdaptationSet, AudioChannelConfiguration, EssentialProperty, MPD, Period, ProgramInformation,
    Representation, S, SegmentTemplate, SegmentTimeline, Title, parse,
};
use std::path::PathBuf;
use std::time::Duration;
use std::{collections::HashSet, fs::read_to_string};

use crate::REVISION;
use crate::capture::{THUMBNAIL_HEIGHT, THUMBNAIL_WIDTH};
use crate::fragment::FragStore;
use crate::playback::{AudioTrackProfile, PlaybackSnapshot, VideoTrackProfile};
use crate::settings::VideoProfile;
use crate::{
    fragment::{Fragment, TrackKind},
    paths::RecordingPaths,
};

use uuid::Uuid;

pub struct ManifestTracker {
    recording_paths: RecordingPaths,
    seen_video_ids: HashSet<String>,
    seen_audio_ids: HashSet<String>,
}

#[derive(Debug)]
pub struct ManifestUpdate {
    pub video_fragments: Vec<Fragment>,
    pub video_track: VideoTrackProfile,
    pub audio_fragments: Vec<Fragment>,
    pub audio_track: Option<AudioTrackProfile>,
}

// * Read & parse ffmpeg generated manifest
impl ManifestTracker {
    pub fn new(recording_paths: RecordingPaths) -> Self {
        Self {
            recording_paths,
            seen_video_ids: HashSet::new(),
            seen_audio_ids: HashSet::new(),
        }
    }

    pub fn read_manifest(&self) -> Result<String, String> {
        if crate::error_log::debug_enabled() {
            println!("{}", "Reading manifest...".cyan(),);
        }
        // println!(
        //     "{} {:?}",
        //     "Reading manifest @".cyan(),
        //     &self.recording_paths.manifest_path
        // );
        read_to_string(&self.recording_paths.manifest_path)
            .map_err(|e| format!("Failed to read manifest: {e}"))
    }

    pub fn refresh(
        &mut self,
        retained_video_ids: &HashSet<String>,
        retained_audio_ids: &HashSet<String>,
    ) -> Result<ManifestUpdate, String> {
        let contents = self.read_manifest()?;
        let (video_frags, video_track) = expand_mpd(&contents)?;
        let (audio_frags, audio_track) = expand_audio_mpd(&contents)?;

        let video_fragments = video_frags
            .into_iter()
            .filter(|frag| {
                !self.seen_video_ids.contains(&frag.id) && !retained_video_ids.contains(&frag.id)
            })
            .collect();
        let audio_fragments = audio_frags
            .into_iter()
            .filter(|frag| {
                !self.seen_audio_ids.contains(&frag.id) && !retained_audio_ids.contains(&frag.id)
            })
            .collect();

        Ok(ManifestUpdate {
            video_fragments,
            video_track,
            audio_fragments,
            audio_track,
        })
    }

    pub(crate) fn mark_seen(&mut self, fragment: &Fragment) {
        match fragment.track {
            TrackKind::Video => {
                self.seen_video_ids.insert(fragment.id.clone());
            }
            TrackKind::Audio => {
                self.seen_audio_ids.insert(fragment.id.clone());
            }
        }
    }
}

/*
 * Verbose but essentially looking for 'timescale' in:
 * MPD (Manifest)
 * └── Period[]
 *      └── AdaptationSet[]
 *           └── Representation[]
 * Checking each level's SegmentTemplate, SegmentBase, and SegmentList for timescale.
 * Inner value precedence: SegmentTemplate > SegmentBase > SegmentList & Representation > AdaptationSet > Period > 1
*/
pub fn get_timescale(
    period: &Period,
    adaptation: &AdaptationSet,
    representation: &Representation,
) -> u64 {
    let rep_ts = representation
        .SegmentTemplate
        .as_ref()
        .and_then(|st| st.timescale)
        .or_else(|| {
            representation
                .SegmentBase
                .as_ref()
                .and_then(|sb| sb.timescale)
        })
        .or_else(|| {
            representation
                .SegmentList
                .as_ref()
                .and_then(|sl| sl.timescale)
        });

    let adapt_ts = adaptation
        .SegmentTemplate
        .as_ref()
        .and_then(|st| st.timescale)
        .or_else(|| adaptation.SegmentBase.as_ref().and_then(|sb| sb.timescale))
        .or_else(|| adaptation.SegmentList.as_ref().and_then(|sl| sl.timescale));

    let period_ts = period
        .SegmentTemplate
        .as_ref()
        .and_then(|st| st.timescale)
        .or_else(|| period.SegmentBase.as_ref().and_then(|sb| sb.timescale))
        .or_else(|| period.SegmentList.as_ref().and_then(|sl| sl.timescale));

    rep_ts.or(adapt_ts).or(period_ts).unwrap_or(1)
}

fn get_codecs(adaptation: &AdaptationSet, representation: &Representation) -> String {
    let rep_codecs = representation
        .codecs
        .as_deref()
        .unwrap_or_default()
        .to_string();

    let adapt_codecs = adaptation.codecs.as_deref().unwrap_or_default().to_string();

    if !rep_codecs.is_empty() {
        rep_codecs
    } else if !adapt_codecs.is_empty() {
        adapt_codecs
    } else {
        "".to_string()
    }
}

fn get_mimetype(adaptation: &AdaptationSet, representation: &Representation) -> String {
    let rep_mime = representation
        .mimeType
        .as_deref()
        .unwrap_or_default()
        .to_string();
    let adapt_mime = adaptation
        .mimeType
        .as_deref()
        .unwrap_or_default()
        .to_string();

    if !rep_mime.is_empty() {
        rep_mime
    } else if !adapt_mime.is_empty() {
        adapt_mime
    } else {
        "".to_string()
    }
}

fn get_widthheight(adaptation: &AdaptationSet, representation: &Representation) -> (u64, u64) {
    let rep_width = representation.width.unwrap_or(0);
    let rep_height = representation.height.unwrap_or(0);

    if rep_width != 0 && rep_height != 0 {
        return (rep_width, rep_height);
    };

    let adapt_width = adaptation.width.unwrap_or(0);
    let adapt_height = adaptation.height.unwrap_or(0);

    (adapt_width, adapt_height)
}

fn get_bandwidth(representation: &Representation) -> Option<u64> {
    representation.bandwidth
}

fn get_frame_rate(representation: &Representation, adaptation: &AdaptationSet) -> Option<String> {
    if let Some(framerate) = representation.frameRate.clone() {
        return Some(framerate);
    }
    adaptation.frameRate.clone()
}

fn is_video_adaptation(adaptation: &AdaptationSet) -> bool {
    if adaptation.contentType.as_deref() == Some("video") {
        return true;
    }
    if adaptation
        .mimeType
        .as_deref()
        .is_some_and(|mime| mime.starts_with("video/"))
    {
        return true;
    }

    adaptation.representations.iter().any(|representation| {
        representation
            .mimeType
            .as_deref()
            .is_some_and(|mime| mime.starts_with("video/"))
    })
}

fn is_audio_adaptation(adaptation: &AdaptationSet) -> bool {
    if adaptation.contentType.as_deref() == Some("audio") {
        return true;
    }
    if adaptation
        .mimeType
        .as_deref()
        .is_some_and(|mime| mime.starts_with("audio/"))
    {
        return true;
    }

    adaptation.representations.iter().any(|representation| {
        representation
            .mimeType
            .as_deref()
            .is_some_and(|mime| mime.starts_with("audio/"))
    })
}

fn get_audio_sample_rate(adaptation: &AdaptationSet, representation: &Representation) -> u32 {
    representation
        .audioSamplingRate
        .as_deref()
        .or(adaptation.audioSamplingRate.as_deref())
        .and_then(|value| value.parse().ok())
        .unwrap_or(48_000)
}

fn get_audio_channels(adaptation: &AdaptationSet, representation: &Representation) -> u16 {
    representation
        .numChannels
        .map(|channels| channels as u16)
        .or_else(|| {
            representation
                .AudioChannelConfiguration
                .first()
                .and_then(|config| config.value.as_deref())
                .and_then(|value| value.parse().ok())
        })
        .or_else(|| {
            adaptation
                .AudioChannelConfiguration
                .first()
                .and_then(|config| config.value.as_deref())
                .and_then(|value| value.parse().ok())
        })
        .unwrap_or(2)
}

/*
 * Goal: Given MPD as a string, traverse periods, adaptations, and representations to get fragments.
 *
 * Fragments are derived from segments & their SegmentTemplate, and get the following information at this stage:
 * - a unique id to help identify the fragment & potentially skip expanding it
 * - segment number
 * - timescale
 * - start time (ticks)
 * - duration (ticks)
 * - media template
 *
 * Fragments will be enriched with further data later.
 *
 * The MPD structure is essentially:
 * MPD (Manifest)
 * └── Period[]
 *      └── AdaptationSet[]
 *           └── Representation[]
 *                └── SegmentTemplate
 *                     └── SegmentTimeline
 *                          └── S
 *
 *
 */
pub fn expand_mpd(contents: &str) -> Result<(Vec<Fragment>, VideoTrackProfile), String> {
    let mpd: MPD = parse(&contents).map_err(|e| format!("Failed to parse MPD: {e}"))?;

    let mut frags: Vec<Fragment> = Vec::new();
    let mut p: u32 = 0;
    let mut r: u32 = 0;

    // * Addtl Info for re-building the mpd

    // let mut mpd_info = MPDInfo::new();
    // mpd_info.maxSegmentDuration = mpd.maxSegmentDuration.clone();
    // mpd_info.minBufferTime = mpd.minBufferTime.clone();

    let mut vtp = VideoTrackProfile {
        representation_id: String::new(),
        codec: String::new(),
        mime_type: String::new(),
        width: 0,
        height: 0,
        // framerate: 0,  // ? Framerate is there but it's a string like 30/1????
        bitrate: None, // ? Not present in manifests?
        bandwidth: None,
        timescale: 0,
        framerate: None,
    };

    for period in &mpd.periods {
        for adaptation in &period.adaptations {
            // Audio is encoded into the DASH output in phase 2, but playback
            // still has a video-only model until the audio playback phase.
            if !is_video_adaptation(adaptation) {
                continue;
            }

            for representation in &adaptation.representations {
                let rep_id = representation
                    .id
                    .as_ref()
                    .unwrap_or(&format!(
                        "r{}",
                        REVISION.load(std::sync::atomic::Ordering::Relaxed)
                    ))
                    .to_string();
                let mpd_codec = get_codecs(adaptation, representation);
                let mpd_mime = get_mimetype(adaptation, representation);
                let (width, height) = get_widthheight(adaptation, representation);
                let bandwidth = get_bandwidth(representation);
                let frame_rate = get_frame_rate(representation, adaptation);

                vtp.representation_id = rep_id;
                vtp.codec = mpd_codec;
                vtp.mime_type = mpd_mime;
                vtp.width = width as u32;
                vtp.height = height as u32;
                vtp.bandwidth = bandwidth;
                vtp.framerate = frame_rate;

                let template = representation
                    .SegmentTemplate
                    .as_ref()
                    .or(adaptation.SegmentTemplate.as_ref());

                if let Some(template) = template {
                    let timescale = get_timescale(period, adaptation, representation);
                    vtp.timescale = timescale;

                    if let Some(timeline) = &template.SegmentTimeline {
                        let seg_i = template.startNumber.unwrap_or(1);
                        let period_identifier = period.id.clone().unwrap_or(p.to_string());
                        let representation_identifier =
                            representation.id.clone().unwrap_or(r.to_string());

                        expand_timeline(
                            timeline,
                            timescale,
                            &mut frags,
                            &period_identifier,
                            &representation_identifier,
                            seg_i,
                        );
                    }
                }
                r += 1;
            }
        }

        p += 1;
    }

    Ok((frags, vtp))
}

pub fn expand_audio_mpd(
    contents: &str,
) -> Result<(Vec<Fragment>, Option<AudioTrackProfile>), String> {
    let mpd: MPD = parse(contents).map_err(|e| format!("Failed to parse MPD: {e}"))?;
    let mut frags = Vec::new();
    let mut profile = None;

    for (period_index, period) in mpd.periods.iter().enumerate() {
        for (representation_index, adaptation) in period.adaptations.iter().enumerate() {
            if !is_audio_adaptation(adaptation) {
                continue;
            }

            let Some(representation) = adaptation.representations.first() else {
                continue;
            };
            let representation_id = representation
                .id
                .clone()
                .unwrap_or_else(|| representation_index.to_string());
            let template = representation
                .SegmentTemplate
                .as_ref()
                .or(adaptation.SegmentTemplate.as_ref());
            let Some(template) = template else {
                continue;
            };
            let timescale = get_timescale(period, adaptation, representation);
            let period_identifier = period
                .id
                .clone()
                .unwrap_or_else(|| period_index.to_string());

            if let Some(timeline) = &template.SegmentTimeline {
                expand_timeline_for_track(
                    timeline,
                    timescale,
                    &mut frags,
                    &period_identifier,
                    &representation_id,
                    template.startNumber.unwrap_or(1),
                    TrackKind::Audio,
                );
            }

            profile = Some(AudioTrackProfile {
                representation_id,
                codec: get_codecs(adaptation, representation),
                mime_type: get_mimetype(adaptation, representation),
                sample_rate: get_audio_sample_rate(adaptation, representation),
                channels: get_audio_channels(adaptation, representation),
                bitrate: representation.bandwidth,
                bandwidth: representation.bandwidth,
                timescale,
            });
        }
    }

    Ok((frags, profile))
}

// fn normalize_id<T: ToString>(id: T) -> String {
//     id.to_string()
// }

fn make_frag_id(period_id: &String, representation_id: &String, seg_start: u64) -> String {
    format!("{period_id}:{representation_id}:{seg_start}")
}

pub fn expand_timeline(
    tl: &SegmentTimeline,
    timescale: u64,
    frags: &mut Vec<Fragment>,
    p_idx: &String,
    r_idx: &String,
    seg_i: u64,
) {
    expand_timeline_for_track(tl, timescale, frags, p_idx, r_idx, seg_i, TrackKind::Video);
}

pub fn expand_timeline_for_track(
    tl: &SegmentTimeline,
    timescale: u64,
    frags: &mut Vec<Fragment>,
    p_idx: &String,
    r_idx: &String,
    seg_i: u64,
    track: TrackKind,
) {
    let mut prev_end = 0;
    let mut seg_idx = seg_i;

    for segment in &tl.segments {
        let (new_end, done_seg_idx) = expand_s_for_track(
            segment, prev_end, timescale, frags, seg_idx, p_idx, r_idx, track,
        );
        prev_end = new_end;
        seg_idx = done_seg_idx;
    }
}

/*
 * Expands a segment timeline into fragments.
 *
 * Will return new end after expansion.
 */
pub fn expand_s(
    segment: &S,
    prev_end: u64, // last timeline end
    timescale: u64,
    frags: &mut Vec<Fragment>,
    mut seg_idx: u64,
    p_idx: &String,
    r_idx: &String,
) -> (u64, u64) {
    expand_s_for_track(
        segment,
        prev_end,
        timescale,
        frags,
        seg_idx,
        p_idx,
        r_idx,
        TrackKind::Video,
    )
}

pub fn expand_s_for_track(
    segment: &S,
    prev_end: u64,
    timescale: u64,
    frags: &mut Vec<Fragment>,
    mut seg_idx: u64,
    p_idx: &String,
    r_idx: &String,
    track: TrackKind,
) -> (u64, u64) {
    if crate::error_log::debug_enabled() {
        println!(
            "start={:?}, duration={}, repeat={:?}",
            segment.t, segment.d, segment.r
        );
    }

    let num_segs = segment.r.map(|v| v + 1).unwrap_or(1);
    let dur = segment.d;
    let run_start = segment.t.unwrap_or(prev_end);

    // * Expanding <S>
    for i in 0..num_segs {
        let seg_start = run_start + (i as u64) * dur;
        let seg_id = make_frag_id(p_idx, r_idx, seg_start);
        let loc = PathBuf::new(); // Empty for now.

        let frag = Fragment::new_for_track(
            loc, seg_id, track, seg_idx, timescale, seg_start, dur, 0, // TODO
        );
        frags.push(frag);
        seg_idx += 1;
    }
    let new_end_ticks = run_start + (num_segs as u64) * dur;
    (new_end_ticks, seg_idx)
}

fn push_run(
    timeline: &mut SegmentTimeline,
    start: u64,
    duration: u64,
    count: u64,
) -> Result<(), String> {
    let repeat = if count > 1 {
        Some(i64::try_from(count - 1).map_err(|_| "Repeat count overflow")?)
    } else {
        None
    };

    timeline.segments.push(S {
        t: Some(start),
        d: duration,
        r: repeat,
        ..Default::default()
    });

    Ok(())
}

pub fn compress_s(frags: &[Fragment]) -> Result<Option<SegmentTimeline>, String> {
    let Some(first) = frags.first() else {
        return Ok(None);
    };

    let timescale = first.timescale;

    if frags.iter().any(|f| f.timescale != timescale) {
        return Err("Cannot compress fragments with different timescale".into());
    }

    let mut timeline = SegmentTimeline::default();

    let mut run_start = first.start_ticks;
    let mut run_duration = first.duration_ticks;
    let mut run_count = 1u64;
    let mut expected_start = run_start
        .checked_add(run_duration)
        .ok_or("Segment timeline overflow")?;

    for frag in frags.iter().skip(1) {
        let is_repeat = frag.start_ticks == expected_start && frag.duration_ticks == run_duration;

        if is_repeat {
            run_count += 1;
            expected_start = expected_start
                .checked_add(run_duration)
                .ok_or("Segment timeline overflow")?;
        } else {
            push_run(&mut timeline, run_start, run_duration, run_count)?;

            run_start = frag.start_ticks;
            run_duration = frag.duration_ticks;
            run_count = 1;
            expected_start = run_start
                .checked_add(run_duration)
                .ok_or("Segment timeline overflow")?;
        }
    }

    push_run(&mut timeline, run_start, run_duration, run_count)?;

    Ok(Some(timeline))
}

pub struct ManifestRenderer {}

impl ManifestRenderer {
    pub fn new(
        snapshot: &PlaybackSnapshot,
        video_frags: Vec<Fragment>,
        audio_frags: Vec<Fragment>,
        started_ts: chrono::DateTime<chrono::Utc>,
    ) -> String {
        Self::render(snapshot, video_frags, audio_frags, started_ts, false)
    }

    pub fn new_retained_file(
        snapshot: &PlaybackSnapshot,
        video_frags: Vec<Fragment>,
        audio_frags: Vec<Fragment>,
    ) -> String {
        Self::render(snapshot, video_frags, audio_frags, chrono::Utc::now(), true)
    }

    fn render(
        snapshot: &PlaybackSnapshot,
        video_frags: Vec<Fragment>,
        audio_frags: Vec<Fragment>,
        started_ts: chrono::DateTime<chrono::Utc>,
        file_urls: bool,
    ) -> String {
        let mut video_frags_sorted = video_frags;
        video_frags_sorted.sort_by_key(|f| f.start_ticks);
        let mut audio_frags_sorted = audio_frags;
        audio_frags_sorted.sort_by_key(|f| f.start_ticks);

        let video_timeline = compress_s(&video_frags_sorted).unwrap_or(None);
        let audio_timeline = compress_s(&audio_frags_sorted).unwrap_or(None);
        let video_start_number = video_frags_sorted.first().map(|frag| frag.pos).unwrap_or(1);
        let audio_start_number = audio_frags_sorted.first().map(|frag| frag.pos).unwrap_or(1);
        let media_presentation_duration = if file_urls {
            let mut first_start = f64::INFINITY;
            let mut last_end = f64::NEG_INFINITY;
            for fragment in video_frags_sorted.iter().chain(&audio_frags_sorted) {
                if let Some((start, end)) = fragment.time_range_seconds() {
                    first_start = first_start.min(start);
                    last_end = last_end.max(end);
                }
            }
            (first_start.is_finite() && last_end.is_finite() && last_end >= first_start)
                .then(|| Duration::from_secs_f64(last_end - first_start))
        } else {
            None
        };

        let video_adaptation = AdaptationSet {
            id: Some("video".into()),
            contentType: Some("video".into()),
            mimeType: Some(snapshot.track.mime_type.clone()),
            lang: Some("eng".into()),
            codecs: Some(snapshot.track.codec.clone()),
            maxHeight: Some(snapshot.track.height as u64),
            maxWidth: Some(snapshot.track.width as u64),
            frameRate: snapshot.track.framerate.clone(),
            bitstreamSwitching: Some(true),
            representations: vec![Representation {
                id: Some("video-0".into()),
                mimeType: Some(snapshot.track.mime_type.clone()),
                codecs: Some(snapshot.track.codec.clone()),
                width: Some(snapshot.track.width as u64),
                height: Some(snapshot.track.height as u64),
                bandwidth: Some(snapshot.track.bandwidth.unwrap_or_default()),
                r#SegmentTemplate: Some(SegmentTemplate {
                    startNumber: Some(video_start_number),
                    timescale: Some(snapshot.track.timescale),
                    initialization: Some(
                        if file_urls {
                            "init-0.mp4"
                        } else {
                            "/v1/playback/init.mp4"
                        }
                        .into(),
                    ),
                    media: Some(
                        if file_urls {
                            "chunk-0-$Number%04d$.m4s"
                        } else {
                            "/v1/playback/segment/$Number$"
                        }
                        .into(),
                    ),
                    r#SegmentTimeline: video_timeline,
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };

        let mut adaptations = vec![video_adaptation];
        if let Some(audio) = &snapshot.audio_track {
            adaptations.push(AdaptationSet {
                id: Some("audio".into()),
                contentType: Some("audio".into()),
                mimeType: Some(audio.mime_type.clone()),
                lang: Some("eng".into()),
                codecs: Some(audio.codec.clone()),
                bitstreamSwitching: Some(true),
                audioSamplingRate: Some(audio.sample_rate.to_string()),
                AudioChannelConfiguration: vec![AudioChannelConfiguration {
                    schemeIdUri: "urn:mpeg:dash:23003:3:audio_channel_configuration:2011"
                        .to_string(),
                    value: Some(audio.channels.to_string()),
                    ..Default::default()
                }],
                representations: vec![Representation {
                    id: Some("audio-0".into()),
                    mimeType: Some(audio.mime_type.clone()),
                    codecs: Some(audio.codec.clone()),
                    bandwidth: audio.bandwidth.or(audio.bitrate),
                    audioSamplingRate: Some(audio.sample_rate.to_string()),
                    AudioChannelConfiguration: vec![AudioChannelConfiguration {
                        schemeIdUri: "urn:mpeg:dash:23003:3:audio_channel_configuration:2011"
                            .to_string(),
                        value: Some(audio.channels.to_string()),
                        ..Default::default()
                    }],
                    r#SegmentTemplate: Some(SegmentTemplate {
                        startNumber: Some(audio_start_number),
                        timescale: Some(audio.timescale),
                        initialization: Some(
                            if file_urls {
                                "init-1.mp4"
                            } else {
                                "/v1/playback/audio/init.mp4"
                            }
                            .into(),
                        ),
                        media: Some(
                            if file_urls {
                                "chunk-1-$Number%04d$.m4s"
                            } else {
                                "/v1/playback/audio/segment/$Number$"
                            }
                            .into(),
                        ),
                        r#SegmentTimeline: audio_timeline,
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            });
        }

        let thumbnail_fragments = if file_urls {
            Vec::new()
        } else {
            video_frags_sorted
                .iter()
                .take_while(|fragment| {
                    fragment
                        .thumbnail_path
                        .as_ref()
                        .is_some_and(|path| path.is_file())
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        if !thumbnail_fragments.is_empty() {
            if let Some(thumbnail_timeline) = compress_s(&thumbnail_fragments).unwrap_or(None) {
                let thumbnail_start_number = thumbnail_fragments
                    .first()
                    .map(|fragment| fragment.pos)
                    .unwrap_or(1);
                adaptations.push(AdaptationSet {
                    id: Some("thumbnails".into()),
                    contentType: Some("image".into()),
                    mimeType: Some("image/webp".into()),
                    representations: vec![Representation {
                        id: Some("thumbnails".into()),
                        mimeType: Some("image/webp".into()),
                        width: Some(u64::from(THUMBNAIL_WIDTH)),
                        height: Some(u64::from(THUMBNAIL_HEIGHT)),
                        bandwidth: Some(10_000),
                        essential_property: vec![EssentialProperty {
                            schemeIdUri: "http://dashif.org/guidelines/thumbnail_tile".into(),
                            value: Some("1x1".into()),
                            ..Default::default()
                        }],
                        r#SegmentTemplate: Some(SegmentTemplate {
                            startNumber: Some(thumbnail_start_number),
                            timescale: Some(snapshot.track.timescale),
                            media: Some("/v1/playback/thumbnail/$Number$".into()),
                            r#SegmentTimeline: Some(thumbnail_timeline),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                });
            }
        }

        let mpd = MPD {
            mpdtype: if snapshot.live && !file_urls {
                Some("dynamic".into())
            } else {
                Some("static".into())
            },
            availabilityStartTime: (!file_urls).then_some(started_ts),
            publishTime: (!file_urls).then_some(chrono::Utc::now()),
            mediaPresentationDuration: media_presentation_duration,
            xmlns: Some("urn:mpeg:dash:schema:mpd:2011".to_string()),
            minimumUpdatePeriod: (!file_urls).then_some(Duration::from_secs(1)),
            timeShiftBufferDepth: (!file_urls).then_some(snapshot.time_shift_buffer_depth),
            suggestedPresentationDelay: (!file_urls).then_some(Duration::from_secs(6)),
            profiles: Some("urn:mpeg:dash:profile:isoff-live:2011".into()),
            minBufferTime: Some(Duration::from_secs(4)),
            ProgramInformation: vec![ProgramInformation {
                Title: Some(Title {
                    content: Some("Background recording".into()),
                }),
                lang: Some("eng".into()),
                ..Default::default()
            }],
            periods: vec![Period {
                id: Some("recording".into()),
                start: Some(Duration::ZERO),
                adaptations,
                ..Default::default()
            }],
            ..Default::default()
        };

        let xml = mpd.to_string();

        xml
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // #[test]
    // fn test_parse_manifest_1() {
    //     println!("{}", "Test 1".cyan());
    //     let mpd =
    //         parse(include_str!("../test/mpds/Manifest.mpd")).expect("Manifest.mpd should parse");

    //     assert_eq!(mpd.periods.len(), 1);
    //     assert_eq!(mpd.periods[0].adaptations.len(), 2);
    //     assert_eq!(
    //         mpd.periods[0].adaptations[0].contentType.as_deref(),
    //         Some("audio")
    //     );
    //     assert_eq!(
    //         mpd.periods[0].adaptations[1].contentType.as_deref(),
    //         Some("video")
    //     );

    //     let video = &mpd.periods[0].adaptations[1];
    //     assert_eq!(video.representations.len(), 3);
    //     assert!(
    //         video
    //             .SegmentTemplate
    //             .as_ref()
    //             .expect("video SegmentTemplate")
    //             .SegmentTimeline
    //             .is_none()
    //     );
    // }

    // #[test]
    // fn test_parse_manifest_2() {
    //     println!("{}", "Test 2".cyan());
    //     let mpd = parse(include_str!("../test/mpds/MultiRate1.mpd"))
    //         .expect("MultiRate1.mpd should parse");

    //     assert_eq!(mpd.periods.len(), 1);
    //     assert_eq!(mpd.periods[0].adaptations.len(), 2);
    //     assert_eq!(mpd.periods[0].adaptations[0].representations.len(), 3);
    //     assert_eq!(mpd.periods[0].adaptations[1].representations.len(), 1);

    //     let video_template = mpd.periods[0].adaptations[0].representations[0]
    //         .SegmentTemplate
    //         .as_ref()
    //         .expect("video SegmentTemplate");
    //     assert_eq!(video_template.timescale, Some(60000));
    //     assert_eq!(video_template.duration, Some(119952.0));
    //     assert!(video_template.SegmentTimeline.is_none());
    // }

    #[test]
    fn test_parse_manifest_3() {
        println!("{}", "Test 3".cyan());
        let mpd = parse(include_str!("../test/mpds/MultiRate2.mpd"))
            .expect("MultiRate2.mpd should parse");

        let timeline = mpd.periods[0].adaptations[0]
            .SegmentTemplate
            .as_ref()
            .expect("video SegmentTemplate")
            .SegmentTimeline
            .as_ref()
            .expect("video SegmentTimeline");

        assert_eq!(timeline.segments.len(), 1);
        assert_eq!(timeline.segments[0].d, 24576);
        assert_eq!(timeline.segments[0].r, Some(-1));
    }

    /*
     * Has the following (timescale: 15360):
     * <S t="0" d="30720" r="4" />
     * <S d="512" />
     *
     * Should roughly give 6 fragments (1 initial + 5 from SegmentTimeline).
     * Frag 1 start: 0 -> dur 30720
     * Frag 2 start: 30720 -> dur 30720
     * Frag 3 start: 61440 -> dur 30720
     * Frag 4 start: 92160 -> dur 30720
     * Frag 5 start: 122880 -> dur 30720
     * Frag 6 start: 153600 -> dur 512
     */
    #[test]
    fn test_parse_manifest_4() {
        println!("{}", "Test 4".cyan());
        let result = expand_mpd(include_str!("../test/mpds/manifest-t.mpd"))
            .expect("manifest-t.mpd should expand");

        let (fragments, vtp) = result;

        // * Display fragments:
        for fragment in &fragments {
            println!("{:#?}", fragment);
        }

        assert_eq!(fragments.len(), 6);
        assert!(fragments.iter().all(|fragment| fragment.timescale == 15360));
        assert_eq!(fragments[0].start_ticks, 0);
        assert_eq!(fragments[0].pos, 1);
        assert_eq!(fragments[1].start_ticks, 30720);
        assert_eq!(fragments[1].pos, 2);
        assert_eq!(fragments[2].start_ticks, 61440);
        assert_eq!(fragments[2].pos, 3);
        assert_eq!(fragments[3].start_ticks, 92160);
        assert_eq!(fragments[3].pos, 4);
        assert_eq!(fragments[4].start_ticks, 122880);
        assert_eq!(fragments[4].pos, 5);
        assert_eq!(fragments[5].start_ticks, 153600);
        assert_eq!(fragments[5].duration_ticks, 512);
        assert_eq!(fragments[5].pos, 6);
    }

    #[test]
    fn manifest_tracker_retries_fragments_until_they_are_marked_seen() {
        let root =
            std::env::temp_dir().join(format!("cleaver-manifest-tracker-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root).expect("manifest directory is created");
        let paths = RecordingPaths {
            init_seg_path: root.join("init-0.mp4"),
            seg_path: root.join("chunk-0-$Number%04d$.m4s"),
            manifest_path: root.join("manifest.mpd"),
            audio_init_seg_path: root.join("init-1.mp4"),
            audio_seg_path: root.join("chunk-1-$Number%04d$.m4s"),
            frag_root: root.clone(),
            clips_root: root.join("clips"),
        };
        std::fs::write(
            &paths.manifest_path,
            include_str!("../test/mpds/manifest-t.mpd"),
        )
        .expect("manifest fixture is written");
        let mut tracker = ManifestTracker::new(paths);

        let first_update = tracker
            .refresh(&HashSet::new(), &HashSet::new())
            .expect("first manifest refresh succeeds");
        assert_eq!(first_update.video_fragments.len(), 6);
        let failed_fragment = first_update.video_fragments[0].clone();
        let retained_video_ids = first_update.video_fragments[1..]
            .iter()
            .map(|fragment| fragment.id.clone())
            .collect::<HashSet<_>>();
        for fragment in &first_update.video_fragments[1..] {
            tracker.mark_seen(fragment);
        }

        let retry_update = tracker
            .refresh(&retained_video_ids, &HashSet::new())
            .expect("second manifest refresh succeeds");
        assert_eq!(retry_update.video_fragments.len(), 1);
        assert_eq!(retry_update.video_fragments[0].id, failed_fragment.id);

        tracker.mark_seen(&failed_fragment);
        let completed_update = tracker
            .refresh(&retained_video_ids, &HashSet::new())
            .expect("third manifest refresh succeeds");
        assert!(completed_update.video_fragments.is_empty());

        std::fs::remove_dir_all(root).expect("manifest directory is removed");
    }

    /*
     * Five segments with a timescale of 15360 should produce something like:
     * <S t="0" d="30720" r="4"/>
     */
    #[test]
    fn test_compress_segment_timeline() {
        let test_frag = Fragment::new(PathBuf::new(), "test".to_string(), 0, 15360, 0, 30720, 0);

        let frags = vec![
            test_frag.clone(),
            test_frag.clone(),
            test_frag.clone(),
            test_frag.clone(),
            test_frag.clone(),
        ];

        let compressed = compress_s(&frags);

        println!("{:#?}", compressed);

        assert_ne!(compressed.unwrap(), None);
    }

    #[test]
    fn test_audio_track_expansion_and_rendering() {
        let contents = r#"
            <MPD xmlns="urn:mpeg:dash:schema:mpd:2011">
                <Period id="0">
                    <AdaptationSet contentType="audio" mimeType="audio/mp4" codecs="mp4a.40.2">
                        <Representation id="1" audioSamplingRate="48000" mimeType="audio/mp4" codecs="mp4a.40.2" bandwidth="160000">
                            <AudioChannelConfiguration
                                schemeIdUri="urn:mpeg:dash:23003:3:audio_channel_configuration:2011"
                                value="2" />
                            <SegmentTemplate timescale="48000" startNumber="1">
                                <SegmentTimeline>
                                    <S t="0" d="96000" />
                                </SegmentTimeline>
                            </SegmentTemplate>
                        </Representation>
                    </AdaptationSet>
                </Period>
            </MPD>
        "#;

        let (audio_fragments, audio_profile) =
            expand_audio_mpd(contents).expect("audio MPD should expand");
        let audio_profile = audio_profile.expect("audio profile should exist");
        assert_eq!(audio_fragments.len(), 1);
        assert_eq!(audio_profile.sample_rate, 48_000);
        assert_eq!(audio_profile.channels, 2);
        assert_eq!(audio_fragments[0].track, TrackKind::Audio);

        let video_profile = VideoTrackProfile {
            representation_id: "0".to_string(),
            codec: "avc1.64002a".to_string(),
            mime_type: "video/mp4".to_string(),
            width: 1920,
            height: 1080,
            framerate: Some("60/1".to_string()),
            bitrate: Some(2_000_000),
            bandwidth: Some(2_000_000),
            timescale: 15_360,
        };
        let mut video_store = FragStore::new(10);
        video_store.add(Fragment::new(
            PathBuf::new(),
            "0:0:0".to_string(),
            1,
            15_360,
            0,
            30_720,
            1,
        ));
        let mut audio_store = FragStore::new(10);
        let mut audio_fragment = audio_fragments[0].clone();
        audio_fragment.byte_size = 1;
        audio_store.add(audio_fragment);

        let snapshot = PlaybackSnapshot::new(
            "session",
            1,
            true,
            video_profile,
            video_store.clone(),
            Some(audio_profile),
            Some(audio_store.clone()),
        );
        let rendered = ManifestRenderer::new(
            &snapshot,
            video_store.snapshot(),
            audio_store.snapshot(),
            chrono::Utc::now(),
        );
        let parsed = parse(&rendered).expect("rendered MPD should parse");

        assert_eq!(parsed.timeShiftBufferDepth, Some(Duration::from_secs(10)));
        assert_eq!(parsed.periods[0].adaptations.len(), 2);
        assert_eq!(
            parsed.periods[0].adaptations[1].contentType.as_deref(),
            Some("audio")
        );
        assert_eq!(
            parsed.periods[0].adaptations[1].representations[0]
                .SegmentTemplate
                .as_ref()
                .and_then(|template| template.initialization.as_deref()),
            Some("/v1/playback/audio/init.mp4")
        );
    }

    #[test]
    fn renderer_adds_dash_thumbnail_image_adaptation() {
        let thumbnail_path = std::env::temp_dir().join(format!(
            "cleaver-manifest-thumbnail-{}.webp",
            Uuid::new_v4()
        ));
        std::fs::write(&thumbnail_path, b"webp thumbnail").expect("thumbnail fixture is written");
        let track = VideoTrackProfile {
            representation_id: "video-0".into(),
            codec: "avc1.64002a".into(),
            mime_type: "video/mp4".into(),
            width: 1920,
            height: 1080,
            framerate: Some("60/1".into()),
            bitrate: Some(2_000_000),
            bandwidth: Some(2_000_000),
            timescale: 1_000,
        };
        let mut video_store = FragStore::new(10);
        let mut fragment = Fragment::new(PathBuf::new(), "0:0:0".into(), 1, 1_000, 0, 2_000, 1);
        fragment.thumbnail_path = Some(thumbnail_path.clone());
        video_store.add(fragment);

        let snapshot =
            PlaybackSnapshot::new("session", 1, true, track, video_store.clone(), None, None);
        let rendered = ManifestRenderer::new(
            &snapshot,
            video_store.snapshot(),
            Vec::new(),
            chrono::Utc::now(),
        );
        let parsed = parse(&rendered).expect("thumbnail MPD should parse");
        let thumbnail_set = &parsed.periods[0].adaptations[1];

        assert_eq!(parsed.periods[0].adaptations.len(), 2);
        assert_eq!(thumbnail_set.contentType.as_deref(), Some("image"));
        assert_eq!(thumbnail_set.mimeType.as_deref(), Some("image/webp"));
        assert_eq!(
            thumbnail_set.representations[0]
                .SegmentTemplate
                .as_ref()
                .and_then(|template| template.media.as_deref()),
            Some("/v1/playback/thumbnail/$Number$")
        );
        assert_eq!(
            thumbnail_set.representations[0].essential_property[0]
                .value
                .as_deref(),
            Some("1x1")
        );
        std::fs::remove_file(thumbnail_path).expect("thumbnail fixture is removed");
    }

    #[test]
    fn retained_file_manifest_uses_relative_paths_and_static_timeline() {
        let track = VideoTrackProfile {
            representation_id: "video-0".into(),
            codec: "avc1.64002a".into(),
            mime_type: "video/mp4".into(),
            width: 1920,
            height: 1080,
            framerate: Some("60/1".into()),
            bitrate: Some(6_000_000),
            bandwidth: Some(6_000_000),
            timescale: 1_000,
        };
        let mut video_store = FragStore::new(10);
        video_store.add(Fragment::new(
            PathBuf::from("chunk-0-0001.m4s"),
            "0:video-0:0".into(),
            1,
            1_000,
            0,
            2_000,
            1,
        ));
        let snapshot =
            PlaybackSnapshot::new("session", 1, true, track, video_store.clone(), None, None);

        let rendered =
            ManifestRenderer::new_retained_file(&snapshot, video_store.snapshot(), Vec::new());
        let parsed = parse(&rendered).expect("retained MPD should parse");
        let template = parsed.periods[0].adaptations[0].representations[0]
            .SegmentTemplate
            .as_ref()
            .expect("video representation has a segment template");

        assert_eq!(parsed.mpdtype.as_deref(), Some("static"));
        assert_eq!(
            parsed.mediaPresentationDuration,
            Some(Duration::from_secs(2))
        );
        assert_eq!(parsed.periods[0].adaptations.len(), 1);
        assert_eq!(template.initialization.as_deref(), Some("init-0.mp4"));
        assert_eq!(template.media.as_deref(), Some("chunk-0-$Number%04d$.m4s"));
        assert!(!rendered.contains("/v1/playback/"));
    }
}
