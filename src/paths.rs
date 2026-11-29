use dirs::{cache_dir, config_dir, data_dir, video_dir};
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct RecordingPaths {
    pub init_seg_path: std::path::PathBuf,
    pub seg_path: std::path::PathBuf,
    pub manifest_path: std::path::PathBuf,
    pub audio_init_seg_path: std::path::PathBuf,
    pub audio_seg_path: std::path::PathBuf,
    pub frag_root: PathBuf,
    pub clips_root: PathBuf,
}

impl RecordingPaths {
    pub fn segment_dir(&self, pos: u32) -> PathBuf {
        let preferred = self.frag_root.join(PathMan::chunk_file_name_fmt(pos));
        let legacy = self
            .frag_root
            .join(PathMan::legacy_chunk_file_name_fmt(pos));

        if preferred.exists() || !legacy.exists() {
            preferred
        } else {
            legacy
        }
    }

    pub fn audio_segment_dir(&self, pos: u32) -> PathBuf {
        self.frag_root.join(PathMan::audio_chunk_file_name_fmt(pos))
    }

    pub fn thumbnail_path(&self, pos: u32) -> PathBuf {
        self.frag_root.join(PathMan::thumbnail_file_name_fmt(pos))
    }

    pub fn retained_manifest_path(&self) -> PathBuf {
        self.frag_root.join("retained.mpd")
    }

    pub fn init_seg_template_path(&self) -> PathBuf {
        self.frag_root.join("init-$RepresentationID$.mp4")
    }

    pub fn media_seg_template_path(&self) -> PathBuf {
        self.frag_root
            .join("chunk-$RepresentationID$-$Number%04d$.m4s")
    }

    pub fn del_temp_clip_file(loc: &PathBuf) {
        std::fs::remove_file(loc).ok();
    }
}

pub struct PathMan {
    pub cfg_root: PathBuf,
    pub frag_root: PathBuf,
    pub app_root: PathBuf,
    pub clips_root: PathBuf,
    pub settings_path: PathBuf,
    pub db_path: PathBuf,
}

// TODO pathman could probably be implemented better / more ergonomically
impl PathMan {
    fn ensure_dir(path: &Path) {
        if let Err(error) = std::fs::create_dir_all(path) {
            crate::error_log::log_error(&format!("directory creation ({})", path.display()), error);
        }
    }

    fn ensure_dirs(&self, session_id: &str) {
        Self::ensure_dir(&self.cfg_root);
        Self::ensure_dir(&self.app_root);
        Self::ensure_dir(&self.frag_root);
        Self::ensure_dir(&self.frag_root.join(session_id));
        Self::ensure_dir(&self.clips_root);
    }

    pub fn new(session_id: &str) -> Self {
        let mut cfg_base = config_dir().unwrap();
        let mut app_base = data_dir().unwrap();
        let mut frag_base = cache_dir().unwrap();
        let mut clips_base = video_dir().unwrap();
        let mut manifest_base = frag_base.clone();

        cfg_base.push("cleaver");
        app_base.push("cleaver");
        frag_base.push("cleaver");
        clips_base.push("cleaver");
        manifest_base.push("cleaver");

        // let init_seg_path_buf = frag_base.join(session_id).join("init.mp4");
        // let seg_path_buf = frag_base.join(session_id).join("chunk_$Number%04d$.m4s");
        // let manifest_path_buf = frag_base.join(session_id).join("manifest.mpd");

        // let current_recording_paths = RecordingPaths {
        //     frag_root: frag_base.clone().join(session_id),
        //     init_seg_path: init_seg_path_buf,
        //     seg_path: seg_path_buf,
        //     manifest_path: manifest_path_buf,
        //     clips_root: clips_base.clone(),
        // };

        let settings_path = cfg_base.clone().join("settings.json");
        let db_path = app_base.clone().join("cleaver.db");

        Self::ensure_dirs(
            &Self {
                cfg_root: cfg_base.clone(),
                app_root: app_base.clone(),
                frag_root: frag_base.clone(),
                clips_root: clips_base.clone(),
                settings_path: settings_path.clone(),
                db_path: db_path.clone(),
            },
            session_id,
        );

        Self {
            cfg_root: cfg_base,
            app_root: app_base,
            frag_root: frag_base,
            clips_root: clips_base,
            settings_path: settings_path,
            db_path,
        }
    }

    pub fn make_recording_paths(&self, recording_id: &str) -> RecordingPaths {
        let frag_root = self.frag_root.clone().join(recording_id);

        RecordingPaths {
            init_seg_path: frag_root.join("init-0.mp4"),
            seg_path: frag_root.join("chunk-0-$Number%04d$.m4s"),
            manifest_path: frag_root.join("manifest.mpd"),
            audio_init_seg_path: frag_root.join("init-1.mp4"),
            audio_seg_path: frag_root.join("chunk-1-$Number%04d$.m4s"),
            frag_root,
            clips_root: self.clips_root.clone(),
        }
    }

    pub fn clip_thumbnail_dir(&self, clip_id: Uuid) -> PathBuf {
        self.frag_root
            .join("clip-thumbnails")
            .join(clip_id.to_string())
    }

    pub fn chunk_file_name_fmt(frag_num: u32) -> String {
        format!("chunk-0-{:04}.m4s", frag_num)
    }

    pub fn audio_chunk_file_name_fmt(frag_num: u32) -> String {
        format!("chunk-1-{:04}.m4s", frag_num)
    }

    pub fn thumbnail_file_name_fmt(frag_num: u32) -> String {
        format!("thumbnail-{:04}.webp", frag_num)
    }

    pub fn legacy_chunk_file_name_fmt(frag_num: u32) -> String {
        format!("chunk_{:04}.m4s", frag_num)
    }

    pub fn reset_dirs(&self) {
        std::fs::remove_dir_all(&self.cfg_root).ok();
        std::fs::remove_dir_all(&self.app_root).ok();
        std::fs::remove_dir_all(&self.frag_root).ok();
        std::fs::remove_dir_all(&self.clips_root).ok();
        // Self::ensure_dirs(self);
    }

    // pub fn get_segment_public_url(&self, session_id: &str) {

    // }
}

#[cfg(test)]
mod tests {
    use super::PathMan;
    use std::path::PathBuf;

    #[test]
    fn recording_paths_share_the_recording_directory() {
        let root = PathBuf::from("target/test-fragments");
        let pathman = PathMan {
            cfg_root: PathBuf::new(),
            frag_root: root.clone(),
            app_root: PathBuf::new(),
            clips_root: PathBuf::new(),
            settings_path: PathBuf::new(),
            db_path: PathBuf::new(),
        };

        let paths = pathman.make_recording_paths("recording-1");
        let recording_root = root.join("recording-1");

        assert_eq!(paths.frag_root, recording_root);
        assert_eq!(paths.init_seg_path, recording_root.join("init-0.mp4"));
        assert_eq!(
            paths.seg_path,
            recording_root.join("chunk-0-$Number%04d$.m4s")
        );
        assert_eq!(paths.manifest_path, recording_root.join("manifest.mpd"));
        assert_eq!(
            paths.retained_manifest_path(),
            recording_root.join("retained.mpd")
        );
        assert_eq!(paths.audio_init_seg_path, recording_root.join("init-1.mp4"));
        assert_eq!(
            paths.audio_seg_path,
            recording_root.join("chunk-1-$Number%04d$.m4s")
        );
        assert_eq!(
            paths.thumbnail_path(7),
            recording_root.join("thumbnail-0007.webp")
        );
    }
}
