use std::path::Path;

use tokio::process::Command;

pub const PREVIEW_THUMBNAIL_COUNT: u32 = 15;

pub async fn write_clip_previews(clip_path: &Path, out_dir: &Path) -> Result<(), String> {
    let duration = clip_duration_seconds(clip_path).await?;
    let temp_dir = out_dir.with_extension("tmp");
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    tokio::fs::create_dir_all(&temp_dir)
        .await
        .map_err(|error| format!("Creating clip preview directory failed: {error}"))?;

    match extract_frames(clip_path, &temp_dir, duration).await {
        Ok(()) => {
            let _ = tokio::fs::remove_dir_all(out_dir).await;
            tokio::fs::rename(&temp_dir, out_dir)
                .await
                .map_err(|error| format!("Publishing clip previews failed: {error}"))
        }
        Err(error) => {
            let _ = tokio::fs::remove_dir_all(&temp_dir).await;
            Err(error)
        }
    }
}

pub async fn count_clip_previews(dir: &Path) -> u32 {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return 0;
    };
    let mut count = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.path().extension().is_some_and(|ext| ext == "webp") {
            count += 1;
        }
    }
    count
}

async fn extract_frames(clip_path: &Path, out_dir: &Path, duration: f64) -> Result<(), String> {
    for index in 0..PREVIEW_THUMBNAIL_COUNT {
        let at = duration * f64::from(index) / f64::from(PREVIEW_THUMBNAIL_COUNT);
        let output = Command::new("ffmpeg")
            .kill_on_drop(true)
            .args(["-hide_banner", "-loglevel", "error", "-y", "-ss"])
            .arg(format!("{at:.3}"))
            .arg("-i")
            .arg(clip_path)
            .args([
                "-frames:v",
                "1",
                "-vf",
                "scale=320:-2",
                "-c:v",
                "libwebp",
                "-quality",
                "75",
            ])
            .arg(out_dir.join(format!("{}.webp", index + 1)))
            .output()
            .await
            .map_err(|error| format!("Failed to start FFmpeg: {error}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!(
                "FFmpeg failed to extract preview {}: {stderr}",
                index + 1
            ));
        }
    }

    Ok(())
}

async fn clip_duration_seconds(clip_path: &Path) -> Result<f64, String> {
    let output = Command::new("ffprobe")
        .kill_on_drop(true)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(clip_path)
        .output()
        .await
        .map_err(|error| format!("Failed to start ffprobe: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("ffprobe failed: {stderr}"));
    }

    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    stdout
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .ok_or_else(|| format!("Could not read clip duration: {stdout}"))
}
