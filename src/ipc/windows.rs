use std::{io, time::Duration};

use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions};
use tokio::sync::{mpsc, watch};

use crate::{error_log, session::CoreCommand};

use super::{FrameError, connection::handle_connection};

pub const PIPE_NAME: &str = r"\\.\pipe\cleaver-core";
const MAX_PIPE_INSTANCES: usize = 64;
const ERROR_PIPE_BUSY: i32 = 231;
const PIPE_RETRY_DELAY: Duration = Duration::from_millis(50);

pub async fn serve(
    core_tx: mpsc::Sender<CoreCommand>,
    shutdown_tx: watch::Sender<bool>,
) -> Result<(), String> {
    let mut server = create_server(true)
        .map_err(|error| format!("failed to create Windows IPC pipe `{PIPE_NAME}`: {error}"))?;
    println!("Windows IPC listening on {PIPE_NAME}");

    loop {
        server
            .connect()
            .await
            .map_err(|error| format!("named-pipe connection failed: {error}"))?;
        let connected = server;

        let client_tx = core_tx.clone();
        let client_shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_connection(connected, client_tx, client_shutdown_tx).await {
                eprintln!("Windows IPC connection failed: {error}");
                error_log::log_error("Windows IPC connection", &error);
            }
        });

        // A full pipe pool is temporary: connected clients release their pipe
        // instances when their request handlers finish. Don't take down IPC.
        server = create_next_server()
            .await
            .map_err(|error| format!("failed to create next IPC pipe instance: {error}"))?;
    }
}

async fn create_next_server() -> io::Result<NamedPipeServer> {
    let mut reported_full = false;
    loop {
        match create_server(false) {
            Ok(server) => return Ok(server),
            Err(error) if is_pipe_busy(&error) => {
                if !reported_full {
                    eprintln!(
                        "All {MAX_PIPE_INSTANCES} Cleaver IPC pipe instances are busy; waiting for one to free"
                    );
                    reported_full = true;
                }
                tokio::time::sleep(PIPE_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
}

fn is_pipe_busy(error: &io::Error) -> bool {
    error.raw_os_error() == Some(ERROR_PIPE_BUSY)
}

fn create_server(first_instance: bool) -> io::Result<NamedPipeServer> {
    let mut options = ServerOptions::new();
    options
        .pipe_mode(PipeMode::Byte)
        .max_instances(MAX_PIPE_INSTANCES);
    if first_instance {
        options.first_pipe_instance(true);
    }
    options.create(PIPE_NAME)
}

#[cfg(test)]
mod tests {
    use super::{ERROR_PIPE_BUSY, PipeMode, handle_connection, is_pipe_busy};
    use crate::ipc::{BodyKind, IpcOperation, IpcRequest, read_response, write_json_frame};
    use tokio::net::windows::named_pipe::{ClientOptions, ServerOptions};
    use tokio::sync::{mpsc, watch};
    use uuid::Uuid;

    #[test]
    fn identifies_named_pipe_capacity_errors_for_retry() {
        assert!(is_pipe_busy(&std::io::Error::from_raw_os_error(
            ERROR_PIPE_BUSY
        )));
        assert!(!is_pipe_busy(&std::io::Error::from_raw_os_error(5)));
    }

    #[tokio::test]
    async fn health_request_round_trips_over_named_pipe() {
        let pipe_name = format!(r"\\.\pipe\cleaver-test-{}", Uuid::new_v4());
        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .pipe_mode(PipeMode::Byte)
            .create(&pipe_name)
            .expect("test pipe creates");
        let (core_tx, _core_rx) = mpsc::channel(1);
        let (shutdown_tx, _) = watch::channel(false);

        let server_task = tokio::spawn(async move {
            server.connect().await.expect("client connects");
            handle_connection(server, core_tx, shutdown_tx)
                .await
                .expect("connection handles");
        });

        let mut client = ClientOptions::new()
            .open(&pipe_name)
            .expect("test client opens");
        write_json_frame(
            &mut client,
            &IpcRequest {
                operation: IpcOperation::Health,
                payload: serde_json::Value::Null,
            },
        )
        .await
        .expect("request writes");
        let response = read_response(&mut client).await.expect("response reads");
        server_task.await.expect("server task joins");

        assert!(response.header.ok);
        assert_eq!(response.header.body_kind, BodyKind::Text);
        assert_eq!(response.body, b"ok");
    }
}
