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

fn usage() -> &'static str {
    "Usage: twindesk [--root <dir>] <ping|status|peers|discover|displays|evdev|qr|pending|allow|deny|paired|forget <id>|notifs|media-start [fps]|media-stop|clip-read|clip-clear|adb-devices|adb-reverse <serial> [port]|wol <mac>|autostart [on|off]|dial <addr> <fp>|send-file <peer_id|phone> <path>|clip-send <peer_id|*> <text>|kvm-move <peer_id> <dx> <dy>|kvm-key <peer_id> <code>|kvm-capture <on|off> [edge] [resistance_px]|notify <summary> <body>|shutdown>"
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args().skip(1);
    let mut root = None;
    let mut rest = Vec::new();
    while let Some(a) = args.next() {
        if a == "--root" && rest.is_empty() {
            root = args.next().map(PathBuf::from);
        } else {
            rest.push(a);
        }
    }
    let paths = match root {
        Some(dir) => AppPaths::from_root(&dir),
        None => AppPaths::resolve(),
    };
    let sock = paths.control_socket();

    let req = match rest.first().map(String::as_str) {
        Some("ping") => IpcRequest::Ping,
        Some("status") | None => IpcRequest::GetStatus,
        Some("peers") => IpcRequest::ListPeers,
        Some("discover") => IpcRequest::ListDiscovered,
        Some("displays") => IpcRequest::ListDisplays,
        Some("evdev") => IpcRequest::ListEvdev,
        Some("qr") => IpcRequest::GetQrPair,
        Some("pending") => IpcRequest::GetPendingPair,
        Some("allow") => IpcRequest::RespondPair { allow: true },
        Some("deny") => IpcRequest::RespondPair { allow: false },
        Some("paired") => IpcRequest::ListPaired,
        Some("forget") if rest.len() >= 2 => IpcRequest::ForgetPaired {
            id: rest[1].clone(),
        },
        Some("notifs") => IpcRequest::ListNotifs,
        Some("media-start") => IpcRequest::StartMedia {
            target_fps: rest
                .get(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(60),
        },
        Some("media-stop") => IpcRequest::StopMedia,
        Some("clip-read") => IpcRequest::ReadClipboard,
        Some("clip-clear") => IpcRequest::ClearClipHistory,
        Some("adb-devices") => IpcRequest::ListAdbDevices,
        Some("adb-reverse") if rest.len() >= 2 => IpcRequest::AdbReverse {
            serial: rest[1].clone(),
            port: rest.get(2).and_then(|s| s.parse().ok()).unwrap_or(0),
        },
        Some("wol") if rest.len() >= 2 => IpcRequest::WakeLan {
            mac: rest[1].clone(),
        },
        Some("autostart") => match rest.get(1).map(String::as_str) {
            Some("on" | "true" | "1") => IpcRequest::SetAutostart { enabled: true },
            Some("off" | "false" | "0") => IpcRequest::SetAutostart { enabled: false },
            _ => IpcRequest::GetAutostart,
        },
        Some("dial") if rest.len() >= 3 => IpcRequest::DialPeer {
            addr: rest[1].clone(),
            fingerprint: rest[2].clone(),
        },
        Some("send-file") if rest.len() >= 3 => IpcRequest::SendFile {
            peer_id: rest[1].clone(),
            path: rest[2].clone(),
        },
        Some("clip-send") if rest.len() >= 3 => IpcRequest::SendClipboard {
            peer_id: rest[1].clone(),
            text: rest[2..].join(" "),
        },
        Some("kvm-move") if rest.len() >= 4 => IpcRequest::KvmMove {
            peer_id: rest[1].clone(),
            dx: rest[2].parse()?,
            dy: rest[3].parse()?,
        },
        Some("kvm-key") if rest.len() >= 3 => IpcRequest::KvmKey {
            peer_id: rest[1].clone(),
            code: rest[2].clone(),
            down: rest.get(3).map(String::as_str) != Some("up"),
        },
        Some("kvm-capture") if rest.len() >= 2 => IpcRequest::SetKvmConfig {
            enabled: matches!(rest[1].as_str(), "on" | "true" | "1"),
            edge: rest.get(2).cloned().unwrap_or_else(|| "right".into()),
            resistance_px: rest.get(3).and_then(|s| s.parse().ok()).unwrap_or(16),
            cursor_locked: false,
        },
        Some("notify") if rest.len() >= 3 => IpcRequest::Notify {
            summary: rest[1].clone(),
            body: rest[2..].join(" "),
        },
        Some("shutdown") => IpcRequest::Shutdown,
        _ => {
            eprintln!("{}", usage());
            return Err("invalid arguments".into());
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
            println!("  v1_wss    : {}", s.v1_wss_addr);
            if !s.lan_addrs.is_empty() {
                println!("  lan       : {}", s.lan_addrs.join(", "));
            }
            println!("  mode      : {:?}", s.mode);
            println!("  kvm       : {:?} (capture={})", s.kvm_phase, if s.kvm_capture_enabled { "on" } else { "off" });
            println!("  peers     : {}", s.peer_count);
            if let Some(p) = s.phone {
                let bat = p.battery.map_or_else(|| "?".into(), |b| format!("{b}%"));
                println!(
                    "  phone     : {} ({}, {} bat={}{})",
                    p.name,
                    p.os,
                    if p.connected { "connected" } else { "offline" },
                    bat,
                    if p.charging { "+" } else { "" }
                );
            }
            println!("  rx_files  : {}", s.received_files);
            println!("  rx_kvm    : {} moves, {} keys", s.rx_kvm_moves, s.rx_kvm_keys);
            if s.media_running {
                println!(
                    "  media     : running (pid {})",
                    s.media_pid.map_or_else(|| "?".into(), |p| p.to_string())
                );
            } else {
                println!("  media     : stopped");
            }
            if let Some(c) = s.last_clip_preview {
                println!("  clipboard : {c}");
            }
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
        IpcResponse::Discovered(list) => {
            if list.is_empty() {
                println!("No LAN peers discovered yet.");
            } else {
                for d in list {
                    let fp_short = &d.fp[..d.fp.len().min(16)];
                    println!(
                        "{} ({}) @ {} fp={}.. [{}s ago]",
                        d.name, d.os, d.addr, fp_short, d.age_secs
                    );
                }
            }
        }
        IpcResponse::Displays(list) => {
            for d in list {
                println!(
                    "{}: {}x{}+{}+{}{}",
                    d.name,
                    d.width,
                    d.height,
                    d.x,
                    d.y,
                    if d.primary { " (primary)" } else { "" }
                );
            }
        }
        IpcResponse::EvdevDevices { devices, denied } => {
            if devices.is_empty() {
                println!("No readable evdev devices (permission denied: {denied}).");
            } else {
                for d in devices {
                    let mut kinds = Vec::new();
                    if d.has_keyboard {
                        kinds.push("kbd");
                    }
                    if d.has_pointer {
                        kinds.push("ptr");
                    }
                    println!("{} [{}]: {}", d.path, kinds.join("+"), d.name);
                }
                if denied > 0 {
                    println!("(skipped {denied} unreadable /dev/input/event* nodes)");
                }
            }
        }
        IpcResponse::QrPair {
            url,
            addresses,
            port,
            ..
        } => {
            println!("QR pair URL (LAN {} port {port}):", addresses.join(", "));
            println!("  {url}");
        }
        IpcResponse::PendingPair(p) => match p {
            Some(req) => println!(
                "PENDING PAIR: {} ({}, id={}) code={} qr={} client_confirmed={}",
                req.name, req.os, req.id, req.code, req.is_qr, req.client_confirmed
            ),
            None => println!("No pending pairing requests."),
        },
        IpcResponse::PairedList(list) => {
            if list.is_empty() {
                println!("No paired devices saved.");
            } else {
                for d in list {
                    println!("{} ({}) [{}] last_addr={}", d.name, d.os, d.id, d.last_addr);
                }
            }
        }
        IpcResponse::Notifs(list) => {
            if list.is_empty() {
                println!("No notifications received.");
            } else {
                for n in list {
                    println!("[{}] {}: {}", n.app_name, n.title, n.body);
                }
            }
        }
        IpcResponse::HubEvents(list) => {
            println!("hub events: {}", list.len());
        }
        IpcResponse::MediaState {
            running,
            pid,
            hw_accel,
        } => {
            if running {
                println!(
                    "media: running pid={} hw_accel={hw_accel}",
                    pid.map_or_else(|| "?".into(), |p| p.to_string())
                );
            } else {
                println!("media: stopped");
            }
        }
        IpcResponse::PeerConnected { device_id, name } => {
            println!("connected: {name} ({device_id})");
        }
        IpcResponse::FileSent {
            bytes,
            sha256_hex,
            elapsed_ms,
        } => {
            let mbps = if elapsed_ms > 0 {
                (bytes as f64 / (1024.0 * 1024.0)) / (elapsed_ms as f64 / 1000.0)
            } else {
                0.0
            };
            println!("sent {bytes} bytes in {elapsed_ms} ms ({mbps:.1} MiB/s) sha256={sha256_hex}");
        }
        IpcResponse::ClipboardText(txt) => match txt {
            Some(t) => println!("{t}"),
            None => println!("(clipboard empty or non-text)"),
        },
        IpcResponse::AdbDevices(devs) => {
            if devs.is_empty() {
                println!("No ADB devices attached.");
            } else {
                for d in devs {
                    println!("{} [{}] {}", d.serial, d.state, d.model);
                }
            }
        }
        IpcResponse::Autostart(on) => println!("autostart: {}", if on { "on" } else { "off" }),
        IpcResponse::Notified { id } => println!("notified id={id}"),
        IpcResponse::Ok => println!("ok"),
        IpcResponse::Error(e) => return Err(e.into()),
    }
    Ok(())
}
