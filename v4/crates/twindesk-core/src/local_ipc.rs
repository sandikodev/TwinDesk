// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Cross-platform local IPC transport:
//! - Unix (Linux / macOS / BSD): `0600` Unix domain socket (`UnixListener` / `UnixStream`).
//! - Windows                   : Named Pipe (`\\.\pipe\twindesk-<hash>`).
//!
//! Keeps `twindeskd`, `twindesk-cli`, and `twindesk-ui` free of raw Unix-only socket imports.

use std::io;
use std::path::Path;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::ipc::{decode_frame, encode_frame, parse_frame_header};
use crate::xdg::AppPaths;

#[cfg(unix)]
pub type LocalStream = tokio::net::UnixStream;
#[cfg(windows)]
pub type LocalStream = tokio::net::windows::named_pipe::NamedPipeClient;

pub trait PeerVerify: Send + Sync + 'static {
    fn is_allowed(&self, stream: &LocalStream) -> bool;
}

#[cfg(unix)]
pub struct LocalListener {
    inner: tokio::net::UnixListener,
    sock_path: std::path::PathBuf,
}

#[cfg(unix)]
impl LocalListener {
    pub fn bind(paths: &AppPaths) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        let sock_path = paths.control_socket();
        if sock_path.exists() {
            let _ = std::fs::remove_file(&sock_path);
        }
        let inner = tokio::net::UnixListener::bind(&sock_path)?;
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self { inner, sock_path })
    }

    pub fn display_endpoint(&self) -> String {
        self.sock_path.display().to_string()
    }

    pub async fn accept(&self) -> io::Result<LocalStream> {
        let (stream, _) = self.inner.accept().await?;
        Ok(stream)
    }

    pub fn cleanup(&self) {
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

#[cfg(windows)]
pub struct LocalListener {
    pipe_name: String,
    current: tokio::sync::Mutex<tokio::net::windows::named_pipe::NamedPipeServer>,
}

#[cfg(windows)]
impl LocalListener {
    pub fn bind(paths: &AppPaths) -> io::Result<Self> {
        use tokio::net::windows::named_pipe::ServerOptions;
        let pipe_name = paths.pipe_name();
        let first = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create(&pipe_name)?;
        Ok(Self {
            pipe_name,
            current: tokio::sync::Mutex::new(first),
        })
    }

    pub fn display_endpoint(&self) -> String {
        self.pipe_name.clone()
    }

    pub async fn accept(&self) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
        use tokio::net::windows::named_pipe::ServerOptions;
        let server = self.current.lock().await;
        server.connect().await?;
        let next = ServerOptions::new()
            .reject_remote_clients(true)
            .create(&self.pipe_name)?;
        drop(server);
        let mut guard = self.current.lock().await;
        Ok(std::mem::replace(&mut *guard, next))
    }

    pub fn cleanup(&self) {}
}

pub async fn connect_async(sock_path: &Path) -> io::Result<LocalStream> {
    #[cfg(unix)]
    {
        tokio::net::UnixStream::connect(sock_path).await
    }
    #[cfg(windows)]
    {
        let root = sock_path
            .parent()
            .and_then(|p| p.parent())
            .unwrap_or_else(|| Path::new("."));
        let pipe = AppPaths::from_root(root).pipe_name();
        tokio::net::windows::named_pipe::ClientOptions::new().open(&pipe)
    }
}

pub fn connect_paths_blocking<T, Req>(paths: &AppPaths, req: &Req) -> Result<T, String>
where
    Req: serde::Serialize,
    T: for<'de> serde::Deserialize<'de>,
{
    let sock = paths.control_socket();
    #[cfg(unix)]
    {
        use std::io::{Read, Write};
        let mut stream = std::os::unix::net::UnixStream::connect(&sock)
            .map_err(|e| format!("IPC connect {}: {e}", sock.display()))?;
        let frame = encode_frame(req).map_err(|e| e.to_string())?;
        stream.write_all(&frame).map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        let mut hdr = [0u8; 8];
        stream.read_exact(&mut hdr).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                "IPC connection closed (daemon may be an older build; restart twindeskd)".into()
            } else {
                e.to_string()
            }
        })?;
        let len = parse_frame_header(hdr).map_err(|e| e.to_string())?;
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).map_err(|e| e.to_string())?;
        decode_frame(&body).map_err(|e| e.to_string())
    }
    #[cfg(windows)]
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        rt.block_on(rpc_async(&sock, req))
    }
}

pub async fn rpc_async<T, Req>(sock_path: &Path, req: &Req) -> Result<T, String>
where
    Req: serde::Serialize,
    T: for<'de> serde::Deserialize<'de>,
{
    let mut stream = connect_async(sock_path)
        .await
        .map_err(|e| format!("IPC connect {}: {e}", sock_path.display()))?;
    write_framed(&mut stream, req)
        .await
        .map_err(|e| e.to_string())?;
    read_framed(&mut stream).await
}

pub async fn write_framed<S: AsyncWrite + Unpin, T: serde::Serialize>(
    stream: &mut S,
    msg: &T,
) -> io::Result<()> {
    let frame = encode_frame(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    stream.write_all(&frame).await?;
    stream.flush().await
}

pub async fn read_framed<S: AsyncRead + Unpin, T: for<'de> serde::Deserialize<'de>>(
    stream: &mut S,
) -> Result<T, String> {
    let mut hdr = [0u8; 8];
    stream.read_exact(&mut hdr).await.map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            "IPC connection closed (daemon may be an older build; restart twindeskd)".into()
        } else {
            e.to_string()
        }
    })?;
    let len = parse_frame_header(hdr).map_err(|e| e.to_string())?;
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await.map_err(|e| e.to_string())?;
    decode_frame(&body).map_err(|e| e.to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ipc::{IpcRequest, IpcResponse};

    #[test]
    fn local_ipc_unix_roundtrip_works() {
        let tmp = std::env::temp_dir().join("td4-local-ipc-test");
        let _ = std::fs::remove_dir_all(&tmp);
        let paths = AppPaths::from_root(&tmp);
        paths.ensure_dirs().unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = LocalListener::bind(&paths).unwrap();
            let srv = tokio::spawn(async move {
                let mut conn = listener.accept().await.unwrap();
                let req: IpcRequest = read_framed(&mut conn).await.unwrap();
                assert!(matches!(req, IpcRequest::Ping));
                write_framed(&mut conn, &IpcResponse::Pong).await.unwrap();
                listener.cleanup();
            });
            let resp: IpcResponse = rpc_async(&paths.control_socket(), &IpcRequest::Ping)
                .await
                .unwrap();
            assert!(matches!(resp, IpcResponse::Pong));
            srv.await.unwrap();
        });
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
