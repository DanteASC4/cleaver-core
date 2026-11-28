use std::{
    collections::{HashSet, VecDeque},
    fmt,
    path::PathBuf,
};

use colored::Colorize;

use crate::paths::{PathMan, RecordingPaths};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
}

#[derive(Debug, Clone)]
pub struct Fragment {
    pub loc: PathBuf,
    pub id: String,
    pub track: TrackKind,
    pub pos: u64,
    pub timescale: u64,
    pub start_ticks: u64,
    pub duration_ticks: u64,
    pub byte_size: u64,
    pub thumbnail_path: Option<PathBuf>,
}

impl Fragment {
    pub fn new(
        loc: PathBuf,
        id: String,
        pos: u64,
        timescale: u64,
        start_ticks: u64,
        duration_ticks: u64,
        byte_size: u64,
    ) -> Self {
        Self {
            loc,
            id,
            track: TrackKind::Video,
            pos,
            timescale,
            start_ticks,
            duration_ticks,
            byte_size,
            thumbnail_path: None,
        }
    }

    pub fn new_for_track(
        loc: PathBuf,
        id: String,
        track: TrackKind,
        pos: u64,
        timescale: u64,
        start_ticks: u64,
        duration_ticks: u64,
        byte_size: u64,
    ) -> Self {
        Self {
            loc,
            id,
            track,
            pos,
            timescale,
            start_ticks,
            duration_ticks,
            byte_size,
            thumbnail_path: None,
        }
    }

    pub(crate) fn time_range_seconds(&self) -> Option<(f64, f64)> {
        if self.timescale == 0 {
            return None;
        }

        let start = self.start_ticks as f64 / self.timescale as f64;
        let end_ticks = self.start_ticks.checked_add(self.duration_ticks)?;
        let end = end_ticks as f64 / self.timescale as f64;
        Some((start, end))
    }

    pub fn enrich(&mut self, rec_paths: &RecordingPaths) -> bool {
        if self.byte_size != 0 {
            return true;
        }

        self.loc = match self.track {
            TrackKind::Video => rec_paths.segment_dir(self.pos as u32),
            TrackKind::Audio => rec_paths.audio_segment_dir(self.pos as u32),
        };
        // self.loc = seg_path_root.join(&self.chunk_file_name_fmt(self.pos as u32));

        let seg_size = match std::fs::metadata(&self.loc) {
            Ok(metadata) => metadata.len(),
            Err(error) => {
                eprintln!("Could not read {} for size", &self.loc.display());
                crate::error_log::log_error(
                    "fragment size metadata",
                    format!("Could not read {} for size: {error}", self.loc.display()),
                );
                self.byte_size = 0;
                return false;
            }
        };

        self.byte_size = seg_size;

        true
    }
}

#[derive(Clone)]
pub struct FragStore {
    pub frags: VecDeque<Fragment>,
    pub frag_ids: HashSet<String>,
    pinned_ids: HashSet<String>,
    maybe_orphans: Vec<PathBuf>,
    max_duration: u64,
    current_duration: u64,
    max_frags: u32,
    max_size: usize,
    current_size: usize,
}

impl FragStore {
    pub const SEGMENT_DURATION: u64 = 2;

    pub fn max_duration(&self) -> u64 {
        self.max_duration
    }

    pub fn new(rec_duration: u64) -> Self {
        let max_frags = rec_duration.div_ceil(FragStore::SEGMENT_DURATION) as u32;
        Self {
            frags: VecDeque::new(),
            maybe_orphans: Vec::new(),
            frag_ids: HashSet::new(),
            pinned_ids: HashSet::new(),
            max_duration: rec_duration,
            current_duration: 0,
            max_frags,
            max_size: 0,     // TODO
            current_size: 0, // TODO
        }
    }

    pub fn add(&mut self, frag: Fragment) -> bool {
        // * Reject if id already exists
        if !self.frag_ids.insert(frag.id.clone()) {
            return false;
        }
        let frag_duration = frag.duration_ticks / frag.timescale;

        if self.max_size > 0 {
            self.current_size += frag.byte_size as usize;
        }
        self.current_duration += frag_duration;
        self.frags.push_back(frag);
        self.prune_to_limits();
        true
    }

    fn exceeds_limits(&self) -> bool {
        self.frags.len() > self.max_frags as usize
            || self.current_duration > self.max_duration
            || (self.max_size > 0 && self.current_size > self.max_size)
    }

    fn prune_to_limits(&mut self) {
        while self.exceeds_limits() {
            let Some(oldest) = self.frags.front() else {
                break;
            };
            if self.pinned_ids.contains(&oldest.id) {
                // Keep the time range contiguous until the export releases its lease.
                break;
            }

            let Some(removed) = self.remove_frag() else {
                break;
            };
            if let Some(thumbnail_path) = &removed.thumbnail_path {
                let _ = std::fs::remove_file(thumbnail_path);
            }
            if std::fs::remove_file(&removed.loc).is_ok() {
                self.current_size = self.current_size.saturating_sub(removed.byte_size as usize);
            } else {
                self.maybe_orphans.push(removed.loc);
                break;
            }
        }
    }

    // pub fn

    pub fn remove_frag(&mut self) -> Option<Fragment> {
        if self
            .frags
            .front()
            .is_some_and(|fragment| self.pinned_ids.contains(&fragment.id))
        {
            return None;
        }
        let target_frag = self.frags.pop_front();
        if target_frag.is_none() {
            return None;
        }
        let target_frag = target_frag.unwrap();
        let evicted = self.frag_ids.remove(&target_frag.id);
        if !evicted {
            self.frags.push_front(target_frag);
            return None;
        }
        self.current_duration -= target_frag.duration_ticks / target_frag.timescale;

        Some(target_frag)
    }

    pub fn first(&self) -> Option<&Fragment> {
        self.frags.front()
    }

    pub fn last(&self) -> Option<&Fragment> {
        self.frags.back()
    }

    pub fn snapshot(&self) -> Vec<Fragment> {
        self.frags.iter().cloned().collect()
    }

    pub fn time_range_seconds(&self) -> Option<(f64, f64)> {
        let start = self.first()?.time_range_seconds()?.0;
        let end = self.last()?.time_range_seconds()?.1;
        Some((start, end))
    }

    pub fn get_overlapping_range_seconds(
        &self,
        start_seconds: f64,
        end_seconds: f64,
    ) -> VecDeque<Fragment> {
        self.frags
            .iter()
            .filter(|fragment| {
                fragment
                    .time_range_seconds()
                    .is_some_and(|(start, end)| start < end_seconds && end > start_seconds)
            })
            .cloned()
            .collect()
    }

    pub fn pin_fragments(&mut self, fragments: &[Fragment]) -> Vec<String> {
        fragments
            .iter()
            .filter(|fragment| self.frag_ids.contains(&fragment.id))
            .map(|fragment| {
                self.pinned_ids.insert(fragment.id.clone());
                fragment.id.clone()
            })
            .collect()
    }

    pub fn unpin_fragments(&mut self, ids: &[String]) {
        for id in ids {
            self.pinned_ids.remove(id);
        }
        self.prune_to_limits();
    }

    pub fn get_latest_from_dur(&self, seconds: u64) -> VecDeque<Fragment> {
        let grabbing = seconds / 2; // ! Will need to change this if the segment duration ever changes
        let from = self.frags.len().saturating_sub(grabbing as usize);
        let frags = self
            .frags
            .range(from..)
            .cloned()
            .collect::<VecDeque<Fragment>>();
        frags
    }
}

impl fmt::Debug for FragStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let num_frags = self.frags.len();

        struct FragDebug<'a>(&'a Fragment);
        impl<'a> fmt::Debug for FragDebug<'a> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("Frag")
                    .field(&format!("{}", "id".cyan()), &self.0.id)
                    .field(&format!("{}", "start_ticks".cyan()), &self.0.start_ticks)
                    .field(
                        &format!("{}", "duration_ticks".cyan()),
                        &self.0.duration_ticks,
                    )
                    .field(&format!("{}", "timescale".cyan()), &self.0.timescale)
                    // .field(&format!("{}", "location".cyan()), &self.0.loc)
                    .finish()
            }
        }

        let frag_list: Vec<_> = self.frags.iter().map(FragDebug).collect();

        f.debug_struct("FragStore")
            .field(&format!("{}", "num_frags".cyan()), &num_frags)
            .field(
                &format!("{}", "current_duration".cyan()),
                &self.current_duration,
            )
            .field(&format!("{}", "max_duration".cyan()), &self.max_duration)
            .field(&format!("{}", "max_frags".cyan()), &self.max_frags)
            .field(&format!("{}", "frag info".cyan()), &frag_list)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frag_basic_creation() {
        let test_path = PathBuf::from("./test/frags/");
        let frag0 = Fragment::new(test_path, String::from("frag0"), 1, 1, 0, 2, 0);

        assert_eq!(frag0.id, String::from("frag0"));
        assert_eq!(frag0.pos, 1);
        assert_eq!(frag0.timescale, 1);
        assert_eq!(frag0.start_ticks, 0);
        assert_eq!(frag0.duration_ticks, 2);
        assert_eq!(frag0.byte_size, 0);
    }

    #[test]
    fn frag_enrich() {
        let test_path = PathBuf::from("./test/frags/");
        let mut frag0 = Fragment::new(test_path.clone(), String::from("frag0"), 1, 1, 0, 2, 0);

        assert_eq!(frag0.id, String::from("frag0"));
        assert_eq!(frag0.loc, PathBuf::from("./test/frags/"));

        // println!("{:#?}", frag0);

        frag0.enrich(&RecordingPaths {
            frag_root: test_path.clone(),
            init_seg_path: test_path.clone(),
            seg_path: test_path.clone(),
            manifest_path: test_path,
            audio_init_seg_path: PathBuf::new(),
            audio_seg_path: PathBuf::new(),
            clips_root: PathBuf::from("./test/clips/"),
        });

        // println!("{:#?}", frag0);
        assert_eq!(frag0.loc, PathBuf::from("./test/frags/chunk_0001.m4s"));
        assert_eq!(frag0.byte_size, 32);
    }

    #[test]
    fn frag_store_basic_adding() {
        let test_path = PathBuf::from("./test/frags/");
        let frag0 = Fragment::new(test_path.clone(), String::from("frag0"), 1, 1, 0, 2, 0);
        let frag1 = Fragment::new(test_path, String::from("frag1"), 2, 1, 2, 2, 0);

        assert_eq!(frag0.id, String::from("frag0"));
        assert_eq!(frag1.id, String::from("frag1"));

        let mut frag_store = FragStore::new(10);

        assert!(frag_store.add(frag0));
        assert!(frag_store.add(frag1));

        assert_eq!(frag_store.frags.len(), 2);
        assert_eq!(frag_store.current_duration, 4);
    }

    #[test]
    fn fragment_store_selects_segments_overlapping_a_timeline_range() {
        let mut store = FragStore::new(10);
        let fragments = [
            Fragment::new(PathBuf::new(), "a".into(), 1, 1000, 0, 2000, 0),
            Fragment::new(PathBuf::new(), "b".into(), 2, 1000, 2000, 2000, 0),
            Fragment::new(PathBuf::new(), "c".into(), 3, 1000, 4000, 2000, 0),
        ];
        for fragment in fragments {
            store.frag_ids.insert(fragment.id.clone());
            store.frags.push_back(fragment);
        }

        assert_eq!(store.time_range_seconds(), Some((0.0, 6.0)));
        let selected = store.get_overlapping_range_seconds(1.5, 4.0);
        let selected_ids: Vec<_> = selected
            .iter()
            .map(|fragment| fragment.id.as_str())
            .collect();

        assert_eq!(selected_ids, ["a", "b"]);
    }

    #[tokio::test]
    async fn pinned_fragments_are_evicted_after_the_export_releases_them() {
        let directory =
            std::env::temp_dir().join(format!("cleaver-frags-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&directory)
            .await
            .expect("temporary directory is created");
        let mut store = FragStore::new(4);
        let mut fragments = Vec::new();
        for index in 0..2 {
            let path = directory.join(format!("fragment-{index}.m4s"));
            let thumbnail_path = directory.join(format!("thumbnail-{index}.webp"));
            tokio::fs::write(&path, b"segment")
                .await
                .expect("fragment file is written");
            tokio::fs::write(&thumbnail_path, b"thumbnail")
                .await
                .expect("thumbnail file is written");
            let mut fragment = Fragment::new(
                path,
                format!("fragment-{index}"),
                index + 1,
                1,
                index * 2,
                2,
                7,
            );
            fragment.thumbnail_path = Some(thumbnail_path);
            store.add(fragment.clone());
            fragments.push(fragment);
        }

        let pinned = store.pin_fragments(&fragments[..1]);
        let newest_path = directory.join("fragment-2.m4s");
        let newest_thumbnail_path = directory.join("thumbnail-2.webp");
        tokio::fs::write(&newest_path, b"segment")
            .await
            .expect("fragment file is written");
        tokio::fs::write(&newest_thumbnail_path, b"thumbnail")
            .await
            .expect("thumbnail file is written");
        let mut newest_fragment =
            Fragment::new(newest_path.clone(), "fragment-2".into(), 3, 1, 4, 2, 7);
        newest_fragment.thumbnail_path = Some(newest_thumbnail_path);
        store.add(newest_fragment);
        assert_eq!(store.frags.len(), 3);
        assert!(fragments[0].loc.exists());

        store.unpin_fragments(&pinned);

        assert_eq!(store.frags.len(), 2);
        assert_eq!(
            store.first().map(|fragment| fragment.id.as_str()),
            Some("fragment-1")
        );
        assert!(!fragments[0].loc.exists());
        assert!(
            !fragments[0]
                .thumbnail_path
                .as_ref()
                .expect("video fragment has a thumbnail")
                .exists()
        );
        tokio::fs::remove_dir_all(&directory)
            .await
            .expect("temporary directory is removed");
    }

    #[test]
    fn frag_store_add_should_reject_dupe_id() {
        let test_path = PathBuf::from("./test/frags/");
        let frag0 = Fragment::new(test_path.clone(), String::from("frag0"), 1, 1, 0, 2, 0);
        let frag1 = Fragment::new(test_path.clone(), String::from("frag1"), 2, 1, 2, 2, 0);
        let frag2 = Fragment::new(test_path, String::from("frag1"), 2, 1, 2, 2, 0);

        assert_eq!(frag0.id, String::from("frag0"));
        assert_eq!(frag1.id, String::from("frag1"));
        assert_eq!(frag2.id, String::from("frag1"));

        let mut frag_store = FragStore::new(10);

        assert!(frag_store.add(frag0));
        assert!(frag_store.add(frag1));
        assert!(!frag_store.add(frag2));

        assert_eq!(frag_store.frags.len(), 2);
        assert_eq!(frag_store.current_duration, 4);

        assert!(frag_store.frags[0].id == String::from("frag0"));
        assert!(frag_store.frags[1].id == String::from("frag1"));
    }

    #[test]
    fn frag_store_add_replaces_when_max_duration_reached() {
        let test_path = PathBuf::from("./test/frags/");
        let frag0 = Fragment::new(test_path.clone(), String::from("frag0"), 1, 1, 0, 2, 0);
        let frag1 = Fragment::new(test_path.clone(), String::from("frag1"), 2, 1, 2, 2, 0);
        let frag2 = Fragment::new(test_path, String::from("frag2"), 3, 1, 4, 2, 0);

        assert_eq!(frag0.id, String::from("frag0"));
        assert_eq!(frag1.id, String::from("frag1"));
        assert_eq!(frag2.id, String::from("frag2"));

        let mut frag_store = FragStore::new(4);

        assert!(frag_store.add(frag0));
        assert!(frag_store.add(frag1));

        assert_eq!(frag_store.frags.len(), 2);
        assert_eq!(frag_store.current_duration, 4);

        assert!(frag_store.frags[0].id == String::from("frag0"));
        assert!(frag_store.frags[1].id == String::from("frag1"));

        assert!(frag_store.add(frag2));

        assert_eq!(frag_store.frags.len(), 2);
        assert_eq!(frag_store.current_duration, 4);

        assert!(frag_store.frags[0].id == String::from("frag1"));
        assert!(frag_store.frags[1].id == String::from("frag2"));
    }

    #[test]
    fn frag_store_add_replaces_when_max_frags_reached() {
        let mut frag_store = FragStore::new(10);
        for index in 0..6 {
            assert!(frag_store.add(Fragment::new(
                PathBuf::new(),
                format!("frag-{index}"),
                index + 1,
                1,
                index * 2,
                2,
                0,
            )));
        }

        assert_eq!(frag_store.frags.len(), 5);
        assert_eq!(frag_store.current_duration, 10);
        assert_eq!(
            frag_store
                .frags
                .front()
                .map(|fragment| fragment.id.as_str()),
            Some("frag-1")
        );
    }
}
