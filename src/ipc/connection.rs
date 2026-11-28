use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch};

use crate::{error_log, session::CoreCommand};

use super::{
    FrameError, IpcOperation, IpcRequest, IpcResponse, dispatch, read_json_frame, write_response,
};

pub(crate) async fn handle_connection<S>(
    mut stream: S,
    core_tx: mpsc::Sender<CoreCommand>,
    shutdown_tx: watch::Sender<bool>,
) -> Result<(), FrameError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut shutdown_after_response = false;
    let response: IpcResponse = match read_json_frame::<_, IpcRequest>(&mut stream).await {
        Ok(request) => {
            shutdown_after_response = matches!(request.operation, IpcOperation::Shutdown);
            dispatch(request, &core_tx).await
        }
        Err(error) => {
            error_log::log_error("IPC frame read", &error);
            IpcResponse::error("bad_frame", error.to_string())
        }
    };

    let should_shutdown = shutdown_after_response && response.header.ok;
    write_response(&mut stream, &response).await?;
    if should_shutdown {
        shutdown_tx.send_replace(true);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::handle_connection;
    use crate::ipc::{BodyKind, IpcOperation, IpcRequest, read_response, write_json_frame};
    use serde_json::Value;
    use tokio::io::duplex;
    use tokio::sync::{mpsc, watch};

    #[tokio::test]
    async fn shutdown_is_signalled_only_after_response_is_written() {
        let (mut client, server) = duplex(1024);
        let (core_tx, _core_rx) = mpsc::channel(1);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let server_task = tokio::spawn(async move {
            handle_connection(server, core_tx, shutdown_tx)
                .await
                .expect("connection handles");
        });

        write_json_frame(
            &mut client,
            &IpcRequest {
                operation: IpcOperation::Shutdown,
                payload: Value::Null,
            },
        )
        .await
        .expect("request writes");
        let response = read_response(&mut client).await.expect("response reads");
        server_task.await.expect("server task joins");

        assert!(response.header.ok);
        assert_eq!(response.header.body_kind, BodyKind::Empty);
        assert!(*shutdown_rx.borrow());
    }
}
