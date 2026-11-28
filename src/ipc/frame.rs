use std::fmt;

use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::protocol::{IpcResponse, ResponseHeader};

pub const MAX_JSON_FRAME_BYTES: usize = 1024 * 1024;
pub const MAX_RESPONSE_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug)]
pub enum FrameError {
    Io(std::io::Error),
    Json(serde_json::Error),
    TooLarge { length: usize, maximum: usize },
    LengthOverflow(u64),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Json(error) => write!(f, "JSON error: {error}"),
            Self::TooLarge { length, maximum } => {
                write!(
                    f,
                    "frame is too large: {length} bytes, maximum is {maximum}"
                )
            }
            Self::LengthOverflow(length) => {
                write!(f, "frame length does not fit in usize: {length}")
            }
        }
    }
}

impl std::error::Error for FrameError {}

impl From<std::io::Error> for FrameError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for FrameError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

pub async fn read_json_frame<R, T>(reader: &mut R) -> Result<T, FrameError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let bytes = read_length_prefixed(reader, MAX_JSON_FRAME_BYTES).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub async fn write_json_frame<W, T>(writer: &mut W, value: &T) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let bytes = serde_json::to_vec(value)?;
    write_length_prefixed(writer, &bytes, MAX_JSON_FRAME_BYTES).await
}

pub async fn read_response<R>(reader: &mut R) -> Result<IpcResponse, FrameError>
where
    R: AsyncRead + Unpin,
{
    let header: ResponseHeader = read_json_frame(reader).await?;
    let body_length = usize::try_from(header.body_length)
        .map_err(|_| FrameError::LengthOverflow(header.body_length))?;
    if body_length > MAX_RESPONSE_BODY_BYTES {
        return Err(FrameError::TooLarge {
            length: body_length,
            maximum: MAX_RESPONSE_BODY_BYTES,
        });
    }

    let body = if body_length == 0 {
        Vec::new()
    } else {
        let mut body = vec![0; body_length];
        reader.read_exact(&mut body).await?;
        body
    };

    Ok(IpcResponse { header, body })
}

pub async fn write_response<W>(writer: &mut W, response: &IpcResponse) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
{
    let body_length = response.body.len();
    if body_length > MAX_RESPONSE_BODY_BYTES {
        return Err(FrameError::TooLarge {
            length: body_length,
            maximum: MAX_RESPONSE_BODY_BYTES,
        });
    }

    if response.header.body_length != body_length as u64 {
        return Err(FrameError::LengthOverflow(response.header.body_length));
    }

    write_json_frame(writer, &response.header).await?;
    if !response.body.is_empty() {
        writer.write_all(&response.body).await?;
    }
    writer.flush().await?;
    Ok(())
}

async fn read_length_prefixed<R>(reader: &mut R, maximum: usize) -> Result<Vec<u8>, FrameError>
where
    R: AsyncRead + Unpin,
{
    let length = reader.read_u32_le().await? as usize;
    if length > maximum {
        return Err(FrameError::TooLarge { length, maximum });
    }

    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn write_length_prefixed<W>(
    writer: &mut W,
    bytes: &[u8],
    maximum: usize,
) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
{
    if bytes.len() > maximum {
        return Err(FrameError::TooLarge {
            length: bytes.len(),
            maximum,
        });
    }

    let length =
        u32::try_from(bytes.len()).map_err(|_| FrameError::LengthOverflow(bytes.len() as u64))?;
    writer.write_u32_le(length).await?;
    writer.write_all(bytes).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::protocol::{BodyKind, IpcRequest, ResponseHeader};
    use serde_json::json;
    use tokio::io::duplex;

    #[tokio::test]
    async fn json_frames_round_trip() {
        let (mut left, mut right) = duplex(64);
        let request = IpcRequest {
            operation: crate::ipc::protocol::IpcOperation::Health,
            payload: json!({"value": 1}),
        };

        let request_for_writer = request.clone();
        let writer = tokio::spawn(async move {
            write_json_frame(&mut left, &request_for_writer)
                .await
                .unwrap();
        });
        let received: IpcRequest = read_json_frame(&mut right).await.unwrap();
        writer.await.unwrap();

        assert_eq!(received, request);
    }

    #[tokio::test]
    async fn binary_response_round_trips_after_json_header() {
        let (mut left, mut right) = duplex(64);
        let response = IpcResponse::bytes("video/mp4", vec![1, 2, 3, 4]);

        let writer = tokio::spawn(async move {
            write_response(&mut left, &response).await.unwrap();
        });
        let received = read_response(&mut right).await.unwrap();
        writer.await.unwrap();

        assert_eq!(received.header.body_kind, BodyKind::Bytes);
        assert_eq!(received.header.body_length, 4);
        assert_eq!(received.body, vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn oversized_json_frame_is_rejected() {
        let (mut left, mut right) = duplex(64);
        let writer = tokio::spawn(async move {
            left.write_u32_le((MAX_JSON_FRAME_BYTES as u32) + 1)
                .await
                .unwrap();
        });

        let error = read_json_frame::<_, ResponseHeader>(&mut right)
            .await
            .unwrap_err();
        writer.await.unwrap();
        assert!(matches!(error, FrameError::TooLarge { .. }));
    }
}
