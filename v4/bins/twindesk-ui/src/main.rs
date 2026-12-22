// TwinDesk v4 — GPL-3.0-only, see LICENSE.
#![recursion_limit = "512"]
//! Native desktop UI host (`twindesk-ui`) — Hybrid Stage 1:
//! - Launches a native GTK3 + WebKitGTK 4.1 desktop window (0 Electron, 0 Node.js, 0 Chromium)
//!   rendering the TwinDesk UI (`linux/app.html` + `shared/ui-*.js`) directly on top of the
//!   zero-GC Rust `twindeskd` daemon (`0600` binary Unix socket IPC).
//! - Embeds the token-authenticated, push-driven (`Subscribe` + `GetSnapshot`) UI adapter
//!   **in-process** (zero extra child process, zero localhost CSRF).
//! - Also provides `--tray` (`org.kde.StatusNotifierItem` via `zbus`), `--dev-http <addr>`
//!   for browser/CDP E2E debugging, and `--once` for CI/smoke verification.

mod bridge;
#[cfg(target_os = "linux")]
mod tray;
#[cfg(target_os = "linux")]
mod webview;

use std::env;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use twindesk_core::ipc::{
    DaemonStatus, IpcRequest, IpcResponse, MAX_IPC_FRAME, decode_frame, encode_frame,
};
use twindesk_core::xdg::AppPaths;

fn send_ipc(sock: &Path, req: &IpcRequest) -> Result<IpcResponse, String> {
    let mut stream = UnixStream::connect(sock)
        .map_err(|e| format!("IPC connect {}: {e}", sock.display()))?;
    let frame = encode_frame(req).map_err(|e| e.to_string())?;
    stream.write_all(&frame).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .map_err(|e| e.to_string())?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME {
        return Err("IPC response too large".into());
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).map_err(|e| e.to_string())?;
    decode_frame(&body).map_err(|e| e.to_string())
}

fn fetch_status(sock: &Path) -> Result<DaemonStatus, String> {
    match send_ipc(sock, &IpcRequest::GetStatus)? {
        IpcResponse::Status(s) => Ok(s),
        IpcResponse::Error(e) => Err(e),
        other => Err(format!("unexpected GetStatus reply: {other:?}")),
    }
}

fn resolve_v3_root(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        if p.join("linux/app.html").is_file() {
            return Ok(p);
        }
        return Err(format!(
            "--v3-root {} does not contain linux/app.html",
            p.display()
        ));
    }
    let mut candidates = vec![
        PathBuf::from(".."),
        PathBuf::from("."),
        PathBuf::from("/usr/share/twindesk/ui"),
    ];
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("../share/twindesk/ui"));
    }
    if let Some(manifest_root) = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
    {
        candidates.push(manifest_root.to_path_buf());
    }
    for c in candidates {
        if c.join("linux/app.html").is_file() {
            return Ok(std::fs::canonicalize(&c).unwrap_or(c));
        }
    }
    Err("could not locate TwinDesk UI assets (linux/app.html); pass --v3-root <dir>".into())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    twindesk_os::harden_process();

    // Ensure crisp dark GTK3/WebKitGTK theme matching TwinDesk UI when user hasn't overridden it.
    if env::var_os("GTK_THEME").is_none() {
        // SAFETY: Called on main thread before any GTK/Tokio threads exist.
        unsafe {
            env::set_var("GTK_THEME", "Adwaita:dark");
        }
    }
    // WebKitGTK 2.42+ DMA-BUF Wayland swap frequently flashes/tears on wlroots (Sway/SwayFX/Hyprland)
    // + Mesa when toggling composited DOM pages. Default to clean synchronous presentation unless overridden.
    if env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none()
        && env::var_os("WAYLAND_DISPLAY").is_some()
    {
        // SAFETY: Called on main thread before any GTK/WebKit threads exist.
        unsafe {
            env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        }
    }

    let mut args = env::args().skip(1);
    let mut root: Option<PathBuf> = None;
    let mut v3_root_arg: Option<PathBuf> = None;
    let mut explicit_url: Option<String> = None;
    let mut dev_http_bind: Option<SocketAddr> = None;
    let mut print_url = false;
    let mut once = false;
    let mut tray_mode = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--root" => root = args.next().map(PathBuf::from),
            "--v3-root" => v3_root_arg = args.next().map(PathBuf::from),
            "--url" => explicit_url = args.next(),
            "--dev-http" => {
                let bind = args
                    .next()
                    .unwrap_or_else(|| "127.0.0.1:47880".to_string());
                dev_http_bind = Some(bind.parse()?);
            }
            "--print-url" => print_url = true,
            "--once" => once = true,
            "--tray" => tray_mode = true,
            _ => {}
        }
    }

    let paths = match &root {
        Some(dir) => AppPaths::from_root(dir),
        None => AppPaths::resolve(),
    };
    let sock = paths.control_socket();
    let status = fetch_status(&sock)?;

    #[cfg(target_os = "linux")]
    if tray_mode {
        let title = format!("TwinDesk v{}", status.version);
        let tip = format!(
            "{} — {} peer(s), QUIC {}",
            status.device_name, status.peer_count, status.listen_addr
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(tray::run_tray(title, tip, root, v3_root_arg, once))?;
        return Ok(());
    }

    // Headless authenticated HTTP mode for browser/CDP testing (replaces separate twindesk-bridge binary).
    if let Some(bind) = dev_http_bind {
        let v3_root = resolve_v3_root(v3_root_arg)?;
        let br = bridge::spawn_in_process(sock.clone(), v3_root.clone(), bind, true)?;
        if once {
            println!(
                "twindesk-ui dev-http ok: v3_ui={}/linux/app.html backed_methods={} device={} stack={}",
                v3_root.display(),
                bridge::BACKED_METHODS.len(),
                status.device_name,
                status.stack_summary
            );
            return Ok(());
        }
        if print_url {
            println!("READY {} {}", br.url, br.token);
        } else {
            println!(
                "TwinDesk v4 authenticated UI adapter listening on {}",
                br.url
            );
            println!("  v3 UI root  : {}", v3_root.display());
            println!("  twindeskd   : {}", sock.display());
            println!(
                "  parity API  : {}/__td4__/parity?token={}",
                br.base_url, br.token
            );
            println!(
                "  backed RPCs : {} (anti-CSRF X-TD4-Token enforced)",
                bridge::BACKED_METHODS.len()
            );
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _ = rt.block_on(tokio::signal::ctrl_c());
        drop(br);
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        let mut _bridge_guard: Option<bridge::InProcessBridge> = None;
        let mut icon_path: Option<PathBuf> = None;
        let url = if let Some(u) = explicit_url {
            u
        } else {
            let v3_root = resolve_v3_root(v3_root_arg)?;
            let candidate_icon = v3_root.join("linux/assets/icon.png");
            if candidate_icon.is_file() {
                icon_path = Some(candidate_icon);
            }
            let bind: SocketAddr = "127.0.0.1:47885".parse()?;
            let br = bridge::spawn_in_process(sock.clone(), v3_root, bind, true)?;
            let u = br.url.clone();
            _bridge_guard = Some(br);
            u
        };

        let (loaded, title) = webview::open_native_webview(&url, icon_path.as_deref(), once)?;
        if once {
            println!(
                "twindesk-ui native WebKitGTK window loaded (1120x720, loaded={loaded}, title={title:?}, peer_count={})",
                status.peer_count
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (once, tray_mode, explicit_url, v3_root_arg, sock, print_url);
        println!("TwinDesk v{} ({})", status.version, status.device_name);
    }
    Ok(())
}
