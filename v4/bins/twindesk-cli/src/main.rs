// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Thin binary IPC CLI client (`twindesk`) for `twindeskd`.

use std::env;
use std::path::PathBuf;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use twindesk_core::ipc::{
    IpcRequest, IpcResponse, MAX_IPC_FRAME, decode_frame, encode_frame,
};
use twindesk_core::xdg::AppPaths;

async fn rpc(sock: &PathBuf, req: &IpcRequest) -> Result<IpcResponse, Box<dyn std::error::Error>> {
    let mut stream = UnixStream::connect(sock).await?;
    let bytes = encode_frame(req)?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;

    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME {
        return Err("IPC response too large".into());
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    Ok(decode_frame(&body)?)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let mut root = None;
    let mut cmd = None;
    while let Some(a) = args.next() {
        if a == "--root" {
            root = args.next().map(PathBuf::from);
        } else {
            cmd = Some(a);
            break;
        }
    }
    let paths = match root {
        Some(dir) => AppPaths::from_root(&dir),
        None => AppPaths::resolve(),
    };
    let sock = paths.control_socket();

    let req = match cmd.as_deref() {
        Some("ping") => IpcRequest::Ping,
        Some("status") | None => IpcRequest::GetStatus,
        Some("peers") => IpcRequest::ListPeers,
        Some("shutdown") => IpcRequest::Shutdown,
        Some(other) => {
            eprintln!("Usage: twindesk [--root <dir>] <ping|status|peers|shutdown>");
            return Err(format!("unknown command: {other}").into());
        }
    };

    let resp = rpc(&sock, &req).await?;
    match resp {
        IpcResponse::Pong => println!("pong"),
        IpcResponse::Status(s) => {
            println!("TwinDesk v{} ({})", s.version, s.device_name);
            println!("  device_id : {}", s.device_id);
            println!("  fp        : {}", s.fingerprint);
            println!("  quic      : {}", s.listen_addr);
            println!("  mode      : {:?}", s.mode);
            println!("  kvm       : {:?}", s.kvm_phase);
            println!("  peers     : {}", s.peer_count);
            println!("  stack     : {}", s.stack_summary);
        }
        IpcResponse::Peers(list) => {
            if list.is_empty() {
                println!("No peers connected.");
            } else {
                for p in list {
                    println!("{} ({:?}, v{}) — {}", p.name, p.os, p.protocol, p.device_id);
                }
            }
        }
        IpcResponse::Ok => println!("ok"),
        IpcResponse::Error(e) => return Err(e.into()),
    }
    Ok(())
}
