use std::{
    io::ErrorKind,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
};

use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};

use crate::{error_log, session::CoreCommand};

use super::{
    IpcOperation, IpcRequest, connection::handle_connection, read_response, write_json_frame,
};

pub fn socket_path() -> PathBuf {
    std::env::temp_dir().join("cleaver-core.sock")
}

pub async fn serve(
    core_tx: mpsc::Sender<CoreCommand>,
    shutdown_tx: watch::Sender<bool>,
) -> Result<(), String> {
    let path = socket_path();
    remove_stale_socket(&path).await?;

    let listener = UnixListener::bind(&path)
        .map_err(|error| format!("failed to bind Unix IPC socket {}: {error}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("failed to restrict Unix IPC socket permissions: {error}"))?;
    let _socket_guard = SocketPathGuard(path.clone());
    println!("Unix IPC listening on {}", path.display());

    loop {
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|error| format!("Unix IPC connection failed: {error}"))?;
        let client_tx = core_tx.clone();
        let client_shutdown_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_connection(stream, client_tx, client_shutdown_tx).await {
                eprintln!("Unix IPC connection failed: {error}");
                error_log::log_error("Unix IPC connection", &error);
            }
        });
    }
}

async fn remove_stale_socket(path: &Path) -> Result<(), String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("failed to inspect IPC socket: {error}")),
    };

    if !metadata.file_type().is_socket() {
        return Err(format!(
            "IPC path exists but is not a socket: {}",
            path.display()
        ));
    }

    match UnixStream::connect(path).await {
        Ok(mut stream) => {
            // A valid health request avoids making an active daemon log a malformed frame.
            let request = IpcRequest {
                operation: IpcOperation::Health,
                payload: serde_json::Value::Null,
            };
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), async {
                write_json_frame(&mut stream, &request).await?;
                read_response(&mut stream).await
            })
            .await;
            Err(format!("another core process is using {}", path.display()))
        }
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => std::fs::remove_file(path)
            .map_err(|error| format!("failed to remove stale IPC socket: {error}")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "failed to check whether IPC socket is active: {error}"
        )),
    }
}

struct SocketPathGuard(PathBuf);

impl Drop for SocketPathGuard {
    fn drop(&mut self) {
        let is_socket = std::fs::symlink_metadata(&self.0)
            .map(|metadata| metadata.file_type().is_socket())
            .unwrap_or(false);
        if is_socket {
            if let Err(error) = std::fs::remove_file(&self.0) {
                error_log::log_error("Unix IPC socket cleanup", &error);
            }
        }
    }
}
