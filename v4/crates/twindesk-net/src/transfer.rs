// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-GC streaming file transfer engine over QUIC v2 bulk streams.
//! Replaces Electron's separate `fx2` V8 utilityProcess (~50 MB RSS), 1 MiB `Buffer.concat`
//! slab allocations, and `maxCachedSessions: 0` repeated TLS handshakes.

use std::path::{Path, PathBuf};

use quinn::{Connection, RecvStream, SendStream};
use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use twindesk_proto::sas::ct_eq;

const CHUNK_BYTES: usize = 64 * 1024;
const MAX_META_BYTES: usize = 64 * 1024;

#[derive(Debug, Error)]
pub enum TransferError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("QUIC connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),
    #[error("QUIC write error: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("QUIC read error: {0}")]
    ReadExact(#[from] quinn::ReadExactError),
    #[error("QUIC stream read error: {0}")]
    Read(#[from] quinn::ReadError),
    #[error("codec error: {0}")]
    Codec(#[from] postcard::Error),
    #[error("invalid transfer header: {0}")]
    InvalidHeader(String),
    #[error("SHA-256 mismatch (file corrupted or tampered)")]
    DigestMismatch,
    #[error("size mismatch: expected {expected} bytes, got {actual}")]
    SizeMismatch { expected: u64, actual: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStreamHeader {
    pub transfer_id: u64,
    pub file_name: String,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStreamTrailer {
    pub sha256: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferReceipt {
    pub transfer_id: u64,
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: [u8; 32],
}

/// Sanitize peer-supplied filename to a single safe basename (blocks path traversal).
pub fn safe_basename(raw: &str) -> Result<String, TransferError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(TransferError::InvalidHeader(format!(
            "unsafe filename: {raw:?}"
        )));
    }
    Ok(trimmed.to_string())
}

/// Stream a local file over a dedicated QUIC v2 unidirectional stream using a single
/// reused 64 KiB buffer while hashing SHA-256 on the fly.
pub async fn send_file_stream(
    conn: &Connection,
    transfer_id: u64,
    src_path: &Path,
) -> Result<TransferReceipt, TransferError> {
    let meta = fs::metadata(src_path).await?;
    let total_bytes = meta.len();
    let file_name = src_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| TransferError::InvalidHeader("missing filename".into()))?;
    let file_name = safe_basename(file_name)?;

    let mut stream: SendStream = conn.open_uni().await?;
    let header = FileStreamHeader {
        transfer_id,
        file_name,
        total_bytes,
    };
    let hdr_bytes = postcard::to_allocvec(&header)?;
    stream
        .write_all(&(hdr_bytes.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(&hdr_bytes).await?;

    let mut file = File::open(src_path).await?;
    let mut buf = vec![0u8; CHUNK_BYTES];
    let mut hasher = Context::new(&SHA256);
    let mut sent = 0u64;

    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        stream.write_all(&buf[..n]).await?;
        sent += n as u64;
    }

    let digest = hasher.finish();
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(digest.as_ref());

    let trailer = FileStreamTrailer { sha256 };
    let tr_bytes = postcard::to_allocvec(&trailer)?;
    stream
        .write_all(&(tr_bytes.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(&tr_bytes).await?;
    stream.finish().map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::BrokenPipe, "QUIC stream already closed")
    })?;

    Ok(TransferReceipt {
        transfer_id,
        path: src_path.to_path_buf(),
        bytes: sent,
        sha256,
    })
}

/// Receive a streamed file from a QUIC v2 unidirectional stream into `dest_dir`,
/// hashing on the fly and atomically renaming `.part` -> final only after SHA-256 verification.
pub async fn recv_file_stream(
    mut stream: RecvStream,
    dest_dir: &Path,
) -> Result<TransferReceipt, TransferError> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let hdr_len = u32::from_be_bytes(len_buf) as usize;
    if hdr_len > MAX_META_BYTES {
        return Err(TransferError::InvalidHeader("header too large".into()));
    }
    let mut hdr_bytes = vec![0u8; hdr_len];
    stream.read_exact(&mut hdr_bytes).await?;
    let header: FileStreamHeader = postcard::from_bytes(&hdr_bytes)?;
    let safe_name = safe_basename(&header.file_name)?;

    fs::create_dir_all(dest_dir).await?;
    let final_path = dest_dir.join(&safe_name);
    let part_path = dest_dir.join(format!(
        "{safe_name}.{}.{}.part",
        std::process::id(),
        header.transfer_id
    ));

    let result = async {
        let mut out = File::create(&part_path).await?;
        let mut buf = vec![0u8; CHUNK_BYTES];
        let mut hasher = Context::new(&SHA256);
        let mut remaining = header.total_bytes;

        while remaining > 0 {
            let want = (remaining as usize).min(CHUNK_BYTES);
            stream.read_exact(&mut buf[..want]).await?;
            hasher.update(&buf[..want]);
            out.write_all(&buf[..want]).await?;
            remaining -= want as u64;
        }
        out.flush().await?;
        drop(out);

        stream.read_exact(&mut len_buf).await?;
        let tr_len = u32::from_be_bytes(len_buf) as usize;
        if tr_len > MAX_META_BYTES {
            return Err(TransferError::InvalidHeader("trailer too large".into()));
        }
        let mut tr_bytes = vec![0u8; tr_len];
        stream.read_exact(&mut tr_bytes).await?;
        let trailer: FileStreamTrailer = postcard::from_bytes(&tr_bytes)?;

        let actual = hasher.finish();
        if !ct_eq(actual.as_ref(), &trailer.sha256) {
            return Err(TransferError::DigestMismatch);
        }
        fs::rename(&part_path, &final_path).await?;
        Ok(TransferReceipt {
            transfer_id: header.transfer_id,
            path: final_path,
            bytes: header.total_bytes,
            sha256: trailer.sha256,
        })
    }
    .await;

    if result.is_err() {
        let _ = fs::remove_file(&part_path).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::NodeIdentity;
    use crate::quic::{bind_endpoint, dial_pinned};

    #[tokio::test]
    async fn quic_v2_streaming_file_transfer_4mb_verified() {
        let host_id = NodeIdentity::generate("host").unwrap();
        let guest_id = NodeIdentity::generate("guest").unwrap();
        let server = bind_endpoint("127.0.0.1:0".parse().unwrap(), &host_id).unwrap();
        let addr = server.local_addr().unwrap();
        let client = bind_endpoint("127.0.0.1:0".parse().unwrap(), &guest_id).unwrap();

        let tmp = std::env::temp_dir().join(format!("td4-fx-{}", std::process::id()));
        let src_dir = tmp.join("src");
        let dst_dir = tmp.join("dst");
        fs::create_dir_all(&src_dir).await.unwrap();
        let src_file = src_dir.join("payload.bin");
        let payload: Vec<u8> = (0..(4 * 1024 * 1024u32))
            .map(|i| (i.wrapping_mul(31) ^ (i >> 8)) as u8)
            .collect();
        fs::write(&src_file, &payload).await.unwrap();

        let dst_clone = dst_dir.clone();
        let recv_task = tokio::spawn(async move {
            let incoming = server.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            let uni = conn.accept_uni().await.unwrap();
            recv_file_stream(uni, &dst_clone).await.unwrap()
        });

        let conn = dial_pinned(&client, addr, &host_id.fingerprint)
            .await
            .unwrap();
        let sent = send_file_stream(&conn, 42, &src_file).await.unwrap();
        let got = recv_task.await.unwrap();

        assert_eq!(sent.bytes, payload.len() as u64);
        assert_eq!(got.bytes, payload.len() as u64);
        assert_eq!(sent.sha256, got.sha256);
        assert_eq!(fs::read(&got.path).await.unwrap(), payload);

        // Path traversal must be rejected.
        assert!(safe_basename("../etc/passwd").is_err());
        assert!(safe_basename("sub/file.txt").is_err());

        let _ = fs::remove_dir_all(&tmp).await;
    }
}
