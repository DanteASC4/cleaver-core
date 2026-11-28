#[path = "../audio.rs"]
#[allow(dead_code)]
mod audio;

use clap::Parser;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Parser)]
struct Cli {
    #[arg(short, long, default_value_t = 10)]
    seconds: u64,

    #[arg(short, long, default_value = "cleaver-audio-test.wav")]
    output: PathBuf,

    #[arg(long)]
    process_name: Option<String>,

    #[arg(long)]
    list_applications: bool,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Cli::parse();
    if args.list_applications {
        let applications = audio::list_active_audio_applications()?;
        println!("{}", serde_json::to_string_pretty(&applications)?);
        return Ok(());
    }

    let target = match args.process_name.as_deref() {
        Some(name) => audio::AudioCaptureTarget::process_by_name(name, true)?,
        None => audio::AudioCaptureTarget::Desktop,
    };
    let summary = audio::capture_to_wav(&args.output, Duration::from_secs(args.seconds), target)?;

    println!(
        "Captured {} frames ({} bytes) to {}",
        summary.frames,
        summary.bytes,
        args.output.display()
    );
    Ok(())
}
