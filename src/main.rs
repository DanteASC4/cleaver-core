#[allow(dead_code)]
mod audio;
mod capture;
mod clip_preview;
mod db;
mod error_log;
mod fragment;
mod ipc;
mod manifest;
mod models;
mod paths;
mod platform;
mod playback;
mod recorder;
mod session;
mod settings;

use clap::Parser;
use colored::Colorize;
use std::sync::atomic::AtomicU64;
use tokio::sync::{mpsc, oneshot, watch};

use crate::session::{CoreCommand, SessionMan};

pub static REVISION: AtomicU64 = AtomicU64::new(0);

#[derive(Parser)]
struct Cli {
    #[arg(long, conflicts_with = "record")]
    daemon: bool,

    #[arg(required_unless_present = "daemon")]
    record: Option<String>,

    #[arg(short = 'd', long = "duration", default_value_t = 1800)]
    duration: u32,

    #[arg(short = 'f', long = "fps", default_value_t = 30)]
    fps: u32,

    #[arg(short = 'm', long = "monitor", default_value_t = 0)]
    monitor: u32,

    #[arg(short = 'e', long = "encoder", default_value = "libx264")]
    encoder: String,

    #[arg(
        short = 'o',
        long = "output",
        default_value_os_t = std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
    )]
    output: std::path::PathBuf,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    error_log::install_panic_hook();
    if crate::error_log::debug_enabled() {
        println!("{}", "RUNNING IN DEBUG MODE".cyan().bold());
    }
    crate::error_log::log_info(
        "startup",
        format!(
            "debug_mode={} error_log={} info_log={}",
            crate::error_log::debug_enabled(),
            crate::error_log::error_log_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "<unavailable>".into()),
            crate::error_log::info_log_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "<unavailable>".into()),
        ),
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .inspect_err(|error| error_log::log_error("Tokio runtime startup", error))?;

    runtime
        .block_on(run())
        .inspect_err(|error| error_log::log_error("application", error))
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = Cli::parse();
    if let Some(record) = &args.record {
        println!("record: {record}");
    }

    let session_man = SessionMan::new().await.map_err(std::io::Error::other)?;
    let (core_tx, core_rx) = mpsc::channel::<CoreCommand>(5);

    let (ipc_shutdown_tx, mut ipc_shutdown_rx) = watch::channel(false);
    let mut ipc_task = tokio::spawn(ipc::serve(core_tx.clone(), ipc_shutdown_tx));
    let mut session_task = tokio::spawn(session_man.run(core_rx));

    if !args.daemon {
        let (reply_tx, reply_rx) = oneshot::channel();
        core_tx
            .send(CoreCommand::Start { respond: reply_tx })
            .await?;
        reply_rx.await??;
    }

    tokio::select! {
        session_res = &mut session_task => {
            ipc_task.abort();
            session_res.map_err(|error| format!("Session manager failed: {error}"))??;
        }

        ipc_res = &mut ipc_task => {
            match ipc_res {
                Ok(Ok(())) => eprintln!("IPC server stopped"),
                Ok(Err(error)) => {
                    eprintln!("IPC server failed: {error}");
                    error_log::log_error("IPC server", &error);
                }
                Err(error) => {
                    eprintln!("IPC server task failed: {error}");
                    error_log::log_error("IPC server task", &error);
                }
            }
            let _ = core_tx.send(CoreCommand::Quit).await;
            session_task.await??;
        }

        shutdown_signal = ipc_shutdown_rx.changed() => {
            if shutdown_signal.is_ok() && *ipc_shutdown_rx.borrow() {
                eprintln!("Core shutdown requested over IPC");
                ipc_task.abort();
            } else {
                match ipc_task.await {
                    Ok(Ok(())) => eprintln!("IPC server stopped"),
                    Ok(Err(error)) => {
                        eprintln!("IPC server failed: {error}");
                        error_log::log_error("IPC server", &error);
                    }
                    Err(error) => {
                        eprintln!("IPC server task failed: {error}");
                        error_log::log_error("IPC server task", &error);
                    }
                }
            }
            let _ = core_tx.send(CoreCommand::Quit).await;
            session_task.await??;
        }

        _ = tokio::signal::ctrl_c() => {
            ipc_task.abort();
            let _ = core_tx.send(CoreCommand::Quit).await;
            session_task.await??;
        }
    }

    println!("Capture done!");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::Parser;

    #[test]
    fn daemon_mode_does_not_require_a_record_argument() {
        let args = Cli::try_parse_from(["cleaver-core", "--daemon"])
            .expect("daemon mode parses without a record argument");

        assert!(args.daemon);
        assert!(args.record.is_none());
    }

    #[test]
    fn record_mode_still_requires_the_positional_argument() {
        assert!(Cli::try_parse_from(["cleaver-core"]).is_err());

        let args = Cli::try_parse_from(["cleaver-core", "record"])
            .expect("the existing positional mode still parses");
        assert!(!args.daemon);
        assert_eq!(args.record.as_deref(), Some("record"));
    }
}
