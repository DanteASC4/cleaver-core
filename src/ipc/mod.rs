pub(crate) mod connection;
pub mod dispatch;
pub mod frame;
pub mod protocol;

#[cfg(windows)]
pub mod windows;

#[cfg(windows)]
pub use windows::serve;

#[cfg(unix)]
pub mod unix;

#[cfg(unix)]
pub use unix::serve;

#[cfg(not(any(windows, unix)))]
pub async fn serve(
    _core_tx: tokio::sync::mpsc::Sender<crate::session::CoreCommand>,
    _shutdown_tx: tokio::sync::watch::Sender<bool>,
) -> Result<(), String> {
    todo!("IPC transport is not implemented for this operating system")
}

pub use dispatch::dispatch;
pub use frame::{FrameError, read_json_frame, read_response, write_json_frame, write_response};
pub use protocol::{BodyKind, IpcOperation, IpcRequest, IpcResponse, ResponseHeader};
