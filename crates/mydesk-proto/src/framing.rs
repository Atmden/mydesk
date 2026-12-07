//! Plaintext length-prefixed frames: `u32` big-endian length followed by a postcard body.
//!
//! Reads are exact (no read-ahead), so a stream can be handed over to another protocol
//! layer (relay pipe, Noise) right after a frame.

use anyhow::{bail, Context, Result};
use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Limit for plaintext control frames.
pub const MAX_CONTROL_FRAME: usize = 64 * 1024;

pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, body: &[u8]) -> Result<()> {
    let len = u32::try_from(body.len()).context("frame too large")?;
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(body);
    w.write_all(&buf).await?;
    Ok(())
}

pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R, max: usize) -> Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_be_bytes(len) as usize;
    if len > max {
        bail!("frame of {len} bytes exceeds limit {max}");
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(body)
}

pub async fn write_msg<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let body = postcard::to_stdvec(msg)?;
    write_frame(w, &body).await?;
    w.flush().await?;
    Ok(())
}

pub async fn read_msg<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> Result<T> {
    let body = read_frame(r, MAX_CONTROL_FRAME).await?;
    Ok(postcard::from_bytes(&body)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::PairHello;

    #[tokio::test]
    async fn frame_roundtrip_and_limit() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        write_msg(&mut a, &PairHello { token: [5; 16] })
            .await
            .unwrap();
        a.write_all(b"tail").await.unwrap();
        let got: PairHello = read_msg(&mut b).await.unwrap();
        assert_eq!(got.token, [5; 16]);
        // Nothing beyond the frame was consumed.
        let mut tail = [0u8; 4];
        b.read_exact(&mut tail).await.unwrap();
        assert_eq!(&tail, b"tail");

        write_frame(&mut a, &[0u8; 100]).await.unwrap();
        assert!(read_frame(&mut b, 10).await.is_err());
    }
}
