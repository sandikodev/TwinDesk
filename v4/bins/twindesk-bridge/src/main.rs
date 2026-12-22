// TwinDesk v4 — GPL-3.0-only, see LICENSE.
#![recursion_limit = "512"]
//! Strangler-Fig compatibility bridge (`twindesk-bridge`):
//! - Serves the existing TwinDesk v3 vanilla HTML/CSS/JS frontend (`linux/` + `shared/`) read-only
//!   over strict loopback (`127.0.0.1`) while preserving `linux/app.html`'s `default-src 'self'` CSP.
//! - Injects `/__td4__/shim.js` implementing `window.macshare` via a JS Proxy that routes backed
//!   calls to `twindeskd` over its `0600` Unix socket (`postcard`) and logs unimplemented calls as
//!   live `[GAP]` parity events for side-by-side debugging.

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::{Mutex, broadcast};
use twindesk_core::ipc::{
    DaemonStatus, DiscoveredPeer, DisplayRect, IpcRequest, IpcResponse, MAX_IPC_FRAME, NotifItem,
    PairedPeerInfo, PendingPairInfo, decode_frame, encode_frame,
};
use twindesk_core::peer_manager::ConnectedPeer;
use twindesk_core::xdg::AppPaths;

/// Methods currently wired to real `twindeskd` IPC or bridge UI preferences.
pub const BACKED_METHODS: &[&str] = &[
    "getState",
    "refreshFound",
    "connectAddress",
    "pair",
    "pairWith",
    "connectPhone",
    "connectGuest",
    "phoneRetry",
    "respondPair",
    "confirmCode",
    "cancelPair",
    "forget",
    "forgetGuest",
    "disconnect",
    "hub",
    "setChats",
    "qrPair",
    "qrShare",
    "wallpaper",
    "phoneAssets",
    "soundSpeakers",
    "soundVolume",
    "copyText",
    "copyLiteral",
    "copyHistory",
    "clearHistory",
    "sendFiles",
    "openReceivedFolder",
    "notifReply",
    "deviceDo",
    "wakePeer",
    "setWake",
    "checkWake",
    "setStartup",
    "openLink",
    "adbDevices",
    "adbReverse",
    "setLook",
    "setLanguage",
    "setTab",
    "setApp",
    "setKvm",
    "setClipboard",
    "setFiles",
    "setNotifs",
    "setOverview",
    "setModules",
    "skipSetup",
    "checkFirewall",
    "fixFirewall",
    "quit",
    "v4StartMedia",
    "v4StopMedia",
    "v4Notify",
];

#[derive(Clone, Debug)]
struct UiPrefs {
    language: String,
    style: String,
    theme: String,
    accent: String,
    tab: String,
    kvm_shared: bool,
    kvm_keyboard: bool,
    clip_on: bool,
    files_on: bool,
    notifs_on: bool,
    hub_calls: bool,
    hub_messages: bool,
    hub_media: bool,
    hub_files: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            language: "en".into(),
            style: "glass".into(),
            theme: "system".into(),
            accent: String::new(),
            tab: "home".into(),
            kvm_shared: true,
            kvm_keyboard: true,
            clip_on: true,
            files_on: true,
            notifs_on: true,
            hub_calls: true,
            hub_messages: true,
            hub_media: true,
            hub_files: true,
        }
    }
}

#[derive(Default)]
struct ParityTracker {
    backed_calls: BTreeMap<String, u64>,
    gap_calls: BTreeMap<String, u64>,
}

impl ParityTracker {
    fn record_backed(&mut self, method: &str) {
        *self.backed_calls.entry(method.to_string()).or_insert(0) += 1;
    }

    fn record_gap(&mut self, method: &str) {
        *self.gap_calls.entry(method.to_string()).or_insert(0) += 1;
    }

    fn report_json(&self) -> Value {
        let backed_set: BTreeSet<&str> = BACKED_METHODS.iter().copied().collect();
        json!({
            "backed_count": backed_set.len(),
            "backed_methods": BACKED_METHODS,
            "called_backed": self.backed_calls,
            "called_gaps": self.gap_calls,
        })
    }
}

struct BridgeState {
    sock: PathBuf,
    v3_root: PathBuf,
    prefs: Mutex<UiPrefs>,
    parity: Mutex<ParityTracker>,
    events_tx: broadcast::Sender<String>,
}

async fn rpc(sock: &Path, req: &IpcRequest) -> Result<IpcResponse, String> {
    let mut stream = UnixStream::connect(sock)
        .await
        .map_err(|e| format!("twindeskd IPC {}: {e}", sock.display()))?;
    let frame = encode_frame(req).map_err(|e| e.to_string())?;
    stream.write_all(&frame).await.map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;

    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| e.to_string())?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME {
        return Err("IPC response exceeds frame limit".into());
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await.map_err(|e| e.to_string())?;
    decode_frame(&body).map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn build_v3_state(
    status: &DaemonStatus,
    peers: &[ConnectedPeer],
    discovered: &[DiscoveredPeer],
    displays: &[DisplayRect],
    paired_list: &[PairedPeerInfo],
    pending_pair: Option<&PendingPairInfo>,
    notifs: &[NotifItem],
    prefs: &UiPrefs,
) -> Value {
    let is_wayland = status.stack_summary.contains("Wayland");
    let session_type = if is_wayland { "wayland" } else { "x11" };
    let active_peer = peers.first();
    let phone_live = status.phone.as_ref().filter(|p| p.connected);
    let link_state = if pending_pair.is_some() {
        "pairing"
    } else if active_peer.is_some() || phone_live.is_some() {
        "connected"
    } else {
        "idle"
    };

    let found_json: Vec<Value> = discovered
        .iter()
        .map(|d| {
            let (addr, port) = d
                .addr
                .rsplit_once(':')
                .and_then(|(a, p)| p.parse::<u16>().ok().map(|pn| (a, pn)))
                .unwrap_or((d.addr.as_str(), 47800));
            json!({
                "id": d.device_id,
                "name": d.name,
                "address": addr,
                "port": port,
                "os": d.os,
                "fp": d.fp,
                "quicV2": d.quic_v2,
            })
        })
        .collect();

    let peer_json = if let Some(p) = active_peer {
        Some(json!({
            "id": p.device_id,
            "name": p.name,
            "os": format!("{:?}", p.os).to_lowercase(),
            "connected": true,
            "rtt": 1,
        }))
    } else {
        phone_live.map(|ph| {
            json!({
                "id": ph.id,
                "name": ph.name,
                "os": ph.os,
                "connected": true,
                "battery": ph.battery,
                "charging": ph.charging,
                "rtt": 2,
            })
        })
    };

    let guests_json: Vec<Value> = paired_list
        .iter()
        .map(|g| {
            json!({
                "id": g.id,
                "name": g.name,
                "os": g.os,
                "lastSeen": g.last_seen_ms,
                "address": g.last_addr,
            })
        })
        .collect();

    let pair_banner = pending_pair.map(|p| {
        json!({
            "phase": "request",
            "role": "host",
            "incoming": true,
            "id": p.id,
            "macName": p.name,
            "name": p.name,
            "os": p.os,
            "code": p.code,
            "allowed": p.host_allowed,
            "wired": p.is_qr,
            "qr": p.is_qr,
            "confirmed": p.client_confirmed,
            "address": "",
        })
    });

    let notifs_recent: Vec<Value> = notifs
        .iter()
        .map(|n| {
            json!({
                "id": n.id,
                "app": n.app,
                "appName": n.app_name,
                "title": n.title,
                "body": n.body,
                "at": n.at_ms,
            })
        })
        .collect();

    let clip_hist: Vec<Value> = status
        .clip_history
        .iter()
        .map(|t| json!({ "text": t }))
        .collect();

    let addrs: Vec<String> = {
        let mut list: Vec<String> = status
            .lan_addrs
            .iter()
            .filter(|a| {
                a.parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| !ip.is_loopback() && !ip.is_unspecified())
            })
            .cloned()
            .collect();
        if list.is_empty() {
            list = twindesk_os::lan_ipv4_strings();
        }
        list
    };

    let displays_json: Vec<Value> = displays
        .iter()
        .map(|d| {
            json!({
                "name": d.name,
                "x": d.x,
                "y": d.y,
                "width": d.width,
                "height": d.height,
                "primary": d.primary,
            })
        })
        .collect();

    json!({
        "device": {
            "id": status.device_id,
            "name": status.device_name,
            "os": std::env::consts::OS,
            "fingerprint": status.fingerprint,
        },
        "version": format!("{} (Rust Core)", status.version),
        "about": {
            "app": {
                "name": "TwinDesk",
                "version": format!("{} (Rust v4)", status.version),
                "arch": std::env::consts::ARCH,
                "electron": "none (Zero-GC Rust)",
                "chrome": "none",
                "node": "none",
                "thanks": "TwinDesk v4 experimental Rust core",
            },
            "pc": {
                "host": status.device_name,
                "os": status.stack_summary,
                "kernel": std::env::consts::OS,
                "cpu": "",
                "cores": std::thread::available_parallelism().map(usize::from).unwrap_or(1),
                "memory": "",
                "arch": std::env::consts::ARCH,
            },
        },
        "modules": { "off": [], "restart": false },
        "link": {
            "state": link_state,
            "paired": !paired_list.is_empty() || active_peer.is_some(),
            "macName": active_peer.map(|p| p.name.as_str()).or_else(|| phone_live.map(|p| p.name.as_str())).unwrap_or(""),
            "rtt": if active_peer.is_some() { json!(1) } else if phone_live.is_some() { json!(2) } else { Value::Null },
            "address": addrs.first().cloned().unwrap_or_else(|| status.v1_wss_addr.clone()),
            "transport": if phone_live.is_some() { "v1-wss" } else { "quic-v2" },
            "pair": pair_banner,
        },
        "pairing": pair_banner,
        "pair": pair_banner,
        "paired": active_peer.map(|p| json!({
            "macId": p.device_id,
            "macName": p.name,
            "os": format!("{:?}", p.os).to_lowercase(),
            "address": status.listen_addr,
        })),
        "guests": guests_json,
        "peer": peer_json,
        "peerSession": phone_live.map(|ph| json!({
            "id": ph.id,
            "name": ph.name,
            "os": ph.os,
            "kind": "phone",
        })),
        "found": found_json,
        "discovery": {
            "on": status.discovery_ok,
            "error": status.discovery_error,
            "active": status.discovery_ok,
            "mode": "udp-47801",
        },
        "addresses": addrs,
        "stream": { "active": false, "watching": false, "remote": null },
        "wake": { "on": false, "supported": false, "peers": {}, "waking": null },
        "macInput": false,
        "input": "home",
        "kvmState": {
            "active": active_peer.is_some(),
            "phase": format!("{:?}", status.kvm_phase),
            "message": "",
            "rxMoves": status.rx_kvm_moves,
            "rxKeys": status.rx_kvm_keys,
        },
        "kvm": {
            "shared": prefs.kvm_shared,
            "keyboard": prefs.kvm_keyboard,
            "pcSide": "right",
            "displays": displays_json,
        },
        "keys": {},
        "monitor": {},
        "clipboard": {
            "on": prefs.clip_on,
            "needsWlClipboard": false,
            "history": clip_hist,
        },
        "camera": { "on": false },
        "web": { "cfg": { "on": false }, "devices": [] },
        "vcam": { "checked": true, "supported": true, "on": false },
        "remote": null,
        "phoneMedia": null,
        "btAudio": null,
        "rezume": { "on": false, "connected": false },
        "ui": {
            "language": prefs.language,
            "style": prefs.style,
            "theme": prefs.theme,
            "accent": prefs.accent,
            "tab": prefs.tab,
            "overview": {},
        },
        "look": {
            "style": prefs.style,
            "theme": prefs.theme,
            "accent": prefs.accent,
            "systemAccent": null,
        },
        "app": { "multi": format!("{:?}", status.mode) == "Mesh" },
        "proximityLockSupported": false,
        "engines": { "input": "twindesk-proto-v4-ring", "transport": "quic-v2+v1-wss" },
        "updates": null,
        "localApi": null,
        "firewall": { "ok": true, "checking": false, "tool": "none", "message": "No firewall is on" },
        "session": {
            "type": session_type,
            "input": "rust-native",
            "access": { "ok": true, "scoped": true },
            "inputNote": status.stack_summary,
            "helperError": "",
        },
        "audio": { "on": false, "mic": null, "own": null },
        "pcScreen": { "sharing": status.media_running, "mode": "mirror" },
        "files": {
            "on": prefs.files_on,
            "recent": [],
            "received": "",
            "receivedCount": status.received_files,
            "smb": { "on": false, "shares": [] },
            "incoming": [],
            "drag": { "active": false },
            "macDrags": false,
            "clip": { "on": false },
            "session": session_type,
        },
        "terminal": { "status": "off", "message": "", "command": "ssh twindesk", "server": { "on": false } },
        "apps": { "list": [] },
        "pcApps": { "on": false },
        "macApps": {},
        "notifs": {
            "on": prefs.notifs_on,
            "send": prefs.notifs_on,
            "receive": prefs.notifs_on,
            "readable": true,
            "hideText": false,
            "batteryAlerts": false,
            "disconnectAlerts": false,
            "shown": notifs_recent.len(),
            "sent": 0,
            "apps": [],
            "muted": [],
            "recent": notifs_recent,
        },
        "history": null,
        "chats": null,
        "startup": false,
        "setup": { "missing": [], "show": false },
        "phone": status.phone.as_ref().map(|ph| json!({
            "nearby": [{
                "id": ph.id,
                "name": ph.name,
                "os": ph.os,
                "connected": ph.connected,
            }],
            "connected": if ph.connected {
                json!({
                    "id": ph.id,
                    "name": ph.name,
                    "os": ph.os,
                    "rttMs": 2,
                })
            } else {
                Value::Null
            },
            "connecting": Value::Null,
            "held": false,
            "assets": usize::from(ph.wallpaper.is_some()),
            "info": {
                "model": ph.model,
                "maker": ph.maker,
                "battery": ph.battery,
                "charging": ph.charging,
                "colors": if ph.colors.is_empty() { vec!["#0a84ff".to_string()] } else { ph.colors.clone() },
            },
            "settings": {},
        })),
        "adbQr": null,
        "peerCtl": null,
        "iosSign": null,
        "mount": { "on": false },
        "drive": { "on": false, "folder": "", "custom": false },
        "folders": null,
        "pads": null,
        "drop": null,
        "hub": {
            "calls": prefs.hub_calls,
            "messages": prefs.hub_messages,
            "media": prefs.hub_media,
            "files": prefs.hub_files,
            "callAudio": false,
            "callPause": false,
            "btDevice": "",
            "connected": phone_live.is_some(),
            "name": phone_live.map(|p| p.name.as_str()).unwrap_or(""),
            "supported": status.hub_state_json.is_some(),
            "perm": status
                .hub_state_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok()),
            "call": null,
            "ended": null,
            "unread": 0,
            "muted": false,
            "audio": null,
            "canAudio": false,
            "btSettings": false,
            "pairWatch": false,
            "share": null,
            "tether": null,
            "phoneNet": null,
            "shareSheet": false,
            "backup": null,
        },
        "net": {
            "transport": if phone_live.is_some() { "v1-wss" } else { "quic-v2" },
            "tailscale": false,
            "ble": false,
            "radio": "off",
            "ifaces": [],
        },
        "_v4": {
            "v1WssAddr": status.v1_wss_addr,
            "lanAddrs": status.lan_addrs,
            "mediaRunning": status.media_running,
            "mediaPid": status.media_pid,
            "rxFiles": status.received_files,
            "rxKvmMoves": status.rx_kvm_moves,
            "rxKvmKeys": status.rx_kvm_keys,
            "stack": status.stack_summary,
        }
    })
}

async fn query_v3_state(st: &BridgeState) -> Result<Value, String> {
    let status = match rpc(&st.sock, &IpcRequest::GetStatus).await? {
        IpcResponse::Status(s) => s,
        other => return Err(format!("unexpected GetStatus reply: {other:?}")),
    };
    let peers = match rpc(&st.sock, &IpcRequest::ListPeers).await {
        Ok(IpcResponse::Peers(p)) => p,
        _ => Vec::new(),
    };
    let discovered = match rpc(&st.sock, &IpcRequest::ListDiscovered).await {
        Ok(IpcResponse::Discovered(d)) => d,
        _ => Vec::new(),
    };
    let displays = match rpc(&st.sock, &IpcRequest::ListDisplays).await {
        Ok(IpcResponse::Displays(d)) => d,
        _ => Vec::new(),
    };
    let paired_list = match rpc(&st.sock, &IpcRequest::ListPaired).await {
        Ok(IpcResponse::PairedList(l)) => l,
        _ => Vec::new(),
    };
    let pending_pair = match rpc(&st.sock, &IpcRequest::GetPendingPair).await {
        Ok(IpcResponse::PendingPair(p)) => p,
        _ => None,
    };
    let notifs = match rpc(&st.sock, &IpcRequest::ListNotifs).await {
        Ok(IpcResponse::Notifs(n)) => n,
        _ => Vec::new(),
    };
    let prefs = st.prefs.lock().await.clone();
    Ok(build_v3_state(
        &status,
        &peers,
        &discovered,
        &displays,
        &paired_list,
        pending_pair.as_ref(),
        &notifs,
        &prefs,
    ))
}

async fn handle_rpc(st: &BridgeState, method: &str, args: &[Value]) -> Value {
    let is_backed = BACKED_METHODS.contains(&method);
    if is_backed {
        st.parity.lock().await.record_backed(method);
        if method != "getState" {
            eprintln!("\x1b[32m[RUST]\x1b[0m window.macshare.{method}({args:?})");
        }
    } else {
        st.parity.lock().await.record_gap(method);
        eprintln!("\x1b[33m[GAP ]\x1b[0m window.macshare.{method}({args:?}) -> stub");
        return json!({ "ok": false, "stub": true, "method": method });
    }

    let mut push_state = false;
    let reply = match method {
        "getState" => match query_v3_state(st).await {
            Ok(v) => v,
            Err(e) => json!({ "error": e }),
        },
        "qrPair" => match rpc(&st.sock, &IpcRequest::GetQrPair).await {
            Ok(IpcResponse::QrPair { url, until_ms, .. }) if !url.is_empty() => {
                json!({ "url": url, "until": until_ms })
            }
            _ => json!({ "url": "", "why": "No network" }),
        },
        "checkFirewall" | "fixFirewall" => {
            push_state = true;
            json!({ "ok": true })
        }
        "respondPair" => {
            let allow = args.first().and_then(Value::as_bool).unwrap_or(false);
            push_state = true;
            match rpc(&st.sock, &IpcRequest::RespondPair { allow }).await {
                Ok(IpcResponse::Ok) => json!({ "ok": true }),
                Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
                _ => json!({ "ok": true }),
            }
        }
        "confirmCode" => {
            push_state = true;
            let _ = rpc(&st.sock, &IpcRequest::RespondPair { allow: true }).await;
            json!({ "ok": true })
        }
        "cancelPair" => {
            push_state = true;
            let _ = rpc(&st.sock, &IpcRequest::RespondPair { allow: false }).await;
            json!({ "ok": true })
        }
        "forget" | "forgetGuest" => {
            push_state = true;
            if let Some(id) = args.first().and_then(Value::as_str) {
                let _ = rpc(&st.sock, &IpcRequest::ForgetPaired { id: id.into() }).await;
            }
            json!({ "ok": true })
        }
        "qrShare" => json!({ "on": false, "until": 0 }),
        "wallpaper" => Value::Null,
        "phoneAssets" => {
            let wall = match rpc(&st.sock, &IpcRequest::GetStatus).await {
                Ok(IpcResponse::Status(s)) => s.phone.and_then(|p| p.wallpaper),
                _ => None,
            };
            json!({ "apk": false, "adb": false, "wallpaper": wall.unwrap_or_default() })
        }
        "soundSpeakers" => json!({ "ok": true }),
        "soundVolume" => json!({ "ok": true, "volume": 100, "muted": false }),
        "pairWith" | "connectPhone" | "connectGuest" => {
            let id = args.first().and_then(Value::as_str).unwrap_or("").to_string();
            push_state = true;
            if id.is_empty() {
                json!({ "ok": false })
            } else {
                match rpc(&st.sock, &IpcRequest::InvitePeer { device_id: id }).await {
                    Ok(IpcResponse::Ok) => json!({ "ok": true }),
                    Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
                    _ => json!({ "ok": true }),
                }
            }
        }
        "phoneRetry" | "setChats" => {
            push_state = true;
            json!({ "ok": true })
        }
        "hub" => {
            let req = args.first().and_then(Value::as_object);
            let op = req.and_then(|o| o.get("do")).and_then(Value::as_str).unwrap_or("");
            match op {
                "set" => {
                    let what = req.and_then(|o| o.get("what")).and_then(Value::as_str).unwrap_or("");
                    let on = req.and_then(|o| o.get("on")).and_then(Value::as_bool).unwrap_or(false);
                    let policy = {
                        let mut p = st.prefs.lock().await;
                        match what {
                            "calls" => p.hub_calls = on,
                            "messages" => p.hub_messages = on,
                            "media" => p.hub_media = on,
                            "files" => p.hub_files = on,
                            _ => {}
                        }
                        json!({
                            "t": "hub.policy",
                            "calls": p.hub_calls,
                            "messages": p.hub_messages,
                            "media": p.hub_media,
                            "files": p.hub_files,
                            "bt": false,
                        })
                        .to_string()
                    };
                    let _ = rpc(&st.sock, &IpcRequest::PhoneSendJson { json: policy }).await;
                    push_state = true;
                }
                "ask" => {
                    if let Some(what) = req.and_then(|o| o.get("what")).and_then(Value::as_str) {
                        let msg = json!({ "t": "hub.ask", "what": what }).to_string();
                        let _ = rpc(&st.sock, &IpcRequest::PhoneSendJson { json: msg }).await;
                    }
                }
                "send" => {
                    if let Some(msg) = req.and_then(|o| o.get("msg")) {
                        let _ = rpc(
                            &st.sock,
                            &IpcRequest::PhoneSendJson {
                                json: msg.to_string(),
                            },
                        )
                        .await;
                    }
                }
                "seen" => {
                    push_state = true;
                }
                _ => {}
            }
            json!({ "ok": true })
        }
        "refreshFound" => match rpc(&st.sock, &IpcRequest::ListDiscovered).await {
            Ok(IpcResponse::Discovered(list)) => {
                json!({ "ok": true, "count": list.len() })
            }
            Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
            _ => json!({ "ok": true }),
        },
        "connectAddress" | "pair" => {
            let target = args.first().and_then(Value::as_str).unwrap_or("").trim();
            let fp_arg = args.get(1).and_then(Value::as_str).unwrap_or("").trim();
            if let Ok(IpcResponse::Discovered(list)) =
                rpc(&st.sock, &IpcRequest::ListDiscovered).await
                && let Some(found) = list
                    .iter()
                    .find(|d| d.device_id == target || d.addr == target || d.name == target)
            {
                let res = rpc(
                    &st.sock,
                    &IpcRequest::DialPeer {
                        addr: found.addr.clone(),
                        fingerprint: found.fp.clone(),
                    },
                )
                .await;
                push_state = true;
                match res {
                    Ok(IpcResponse::PeerConnected { device_id, name }) => {
                        json!({ "ok": true, "device_id": device_id, "name": name })
                    }
                    Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
                    _ => json!({ "ok": true }),
                }
            } else if !target.is_empty() && !fp_arg.is_empty() {
                let res = rpc(
                    &st.sock,
                    &IpcRequest::DialPeer {
                        addr: target.into(),
                        fingerprint: fp_arg.into(),
                    },
                )
                .await;
                push_state = true;
                match res {
                    Ok(IpcResponse::PeerConnected { device_id, name }) => {
                        json!({ "ok": true, "device_id": device_id, "name": name })
                    }
                    Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
                    _ => json!({ "ok": true }),
                }
            } else {
                json!({
                    "ok": false,
                    "needs_sas_pairing": true,
                    "hint": "Provide discovered peer or (addr, sha256_fp); interactive SAS pairing is next in Tier 1"
                })
            }
        }
        "copyText" | "copyLiteral" => {
            let text = args.first().and_then(Value::as_str).unwrap_or("").to_string();
            let _ = rpc(
                &st.sock,
                &IpcRequest::SendClipboard {
                    peer_id: "*".into(),
                    text,
                },
            )
            .await;
            push_state = true;
            json!({ "ok": true })
        }
        "copyHistory" => {
            let item = args.first();
            let text = if let Some(s) = item.and_then(Value::as_str) {
                Some(s.to_string())
            } else if let Some(idx) = item.and_then(Value::as_u64) {
                if let Ok(IpcResponse::Status(s)) = rpc(&st.sock, &IpcRequest::GetStatus).await {
                    s.clip_history.get(idx as usize).cloned()
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(t) = text {
                let _ = rpc(
                    &st.sock,
                    &IpcRequest::SendClipboard {
                        peer_id: "*".into(),
                        text: t,
                    },
                )
                .await;
                push_state = true;
                json!({ "ok": true })
            } else {
                json!({ "ok": false, "error": "history item not found" })
            }
        }
        "clearHistory" => {
            let _ = rpc(&st.sock, &IpcRequest::ClearClipHistory).await;
            push_state = true;
            json!({ "ok": true })
        }
        "notifReply" => {
            if let Some(obj) = args.first().and_then(Value::as_object) {
                let mut msg = obj.clone();
                if !msg.contains_key("t") {
                    let kind = msg
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or("reply");
                    let t = match kind {
                        "dismiss" => "notif.dismiss",
                        "act" => "notif.act",
                        _ => "notif.reply",
                    };
                    msg.insert("t".into(), json!(t));
                }
                let _ = rpc(
                    &st.sock,
                    &IpcRequest::PhoneSendJson {
                        json: Value::Object(msg).to_string(),
                    },
                )
                .await;
                json!({ "ok": true })
            } else {
                json!({ "ok": false, "error": "invalid notifReply payload" })
            }
        }
        "deviceDo" => {
            let msg = if let Some(obj) = args.first().and_then(Value::as_object) {
                let mut m = obj.clone();
                m.entry("t".to_string()).or_insert_with(|| json!("dev.do"));
                Value::Object(m)
            } else if let Some(act) = args.first().and_then(Value::as_str) {
                json!({ "t": "dev.do", "do": act, "val": args.get(1).cloned().unwrap_or(Value::Null) })
            } else {
                json!({ "t": "dev.do" })
            };
            let _ = rpc(
                &st.sock,
                &IpcRequest::PhoneSendJson {
                    json: msg.to_string(),
                },
            )
            .await;
            json!({ "ok": true })
        }
        "wakePeer" => {
            let mac = args
                .first()
                .and_then(|v| {
                    v.as_str()
                        .or_else(|| v.get("mac").and_then(Value::as_str))
                })
                .unwrap_or("");
            if mac.is_empty() {
                json!({ "ok": false, "error": "missing MAC address" })
            } else {
                match rpc(&st.sock, &IpcRequest::WakeLan { mac: mac.into() }).await {
                    Ok(IpcResponse::Ok) => json!({ "ok": true }),
                    Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
                    _ => json!({ "ok": true }),
                }
            }
        }
        "setWake" | "checkWake" => {
            push_state = true;
            json!({ "ok": true, "supported": true })
        }
        "setStartup" => {
            let enabled = args.first().and_then(Value::as_bool).unwrap_or(false);
            push_state = true;
            match rpc(&st.sock, &IpcRequest::SetAutostart { enabled }).await {
                Ok(IpcResponse::Autostart(on)) => json!({ "ok": true, "startup": on }),
                Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
                _ => json!({ "ok": true }),
            }
        }
        "openReceivedFolder" => {
            #[cfg(target_os = "linux")]
            {
                let dir = st
                    .sock
                    .parent()
                    .and_then(|p| p.parent())
                    .map(|r| r.join("cache").join("received"))
                    .unwrap_or_else(|| AppPaths::resolve().cache_dir.join("received"));
                let _ = fs::create_dir_all(&dir);
                match twindesk_os::linux::open_target_xdg(&dir.display().to_string()) {
                    Ok(()) => json!({ "ok": true }),
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            }
            #[cfg(not(target_os = "linux"))]
            json!({ "ok": false })
        }
        "openLink" => {
            let key = args.first().and_then(Value::as_str).unwrap_or("");
            let url = match key {
                "site" => "https://twindesk.app",
                "siteAndroid" => "https://twindesk.app/android",
                "siteIos" => "https://twindesk.app/ios",
                "github" => "https://github.com/InukaAsith/TwinDesk",
                s if s.starts_with("https://") || s.starts_with("http://") => s,
                _ => "",
            };
            #[cfg(target_os = "linux")]
            if !url.is_empty() {
                match twindesk_os::linux::open_target_xdg(url) {
                    Ok(()) => json!({ "ok": true }),
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            } else {
                json!({ "ok": false, "error": "unknown link key" })
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = url;
                json!({ "ok": false })
            }
        }
        "adbDevices" => match rpc(&st.sock, &IpcRequest::ListAdbDevices).await {
            Ok(IpcResponse::AdbDevices(devs)) => json!({
                "ok": true,
                "devices": devs.into_iter().map(|d| json!({
                    "serial": d.serial, "state": d.state, "model": d.model
                })).collect::<Vec<_>>()
            }),
            Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "devices": [], "error": e }),
            _ => json!({ "ok": false, "devices": [] }),
        },
        "adbReverse" => {
            let serial = args.first().and_then(Value::as_str).unwrap_or("").to_string();
            let port = args.get(1).and_then(Value::as_u64).unwrap_or(0) as u16;
            if serial.is_empty() {
                json!({ "ok": false, "error": "missing ADB serial" })
            } else {
                match rpc(&st.sock, &IpcRequest::AdbReverse { serial, port }).await {
                    Ok(IpcResponse::Ok) => json!({ "ok": true }),
                    Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
                    _ => json!({ "ok": true }),
                }
            }
        }
        "sendFiles" => {
            let paths: Vec<String> = args
                .first()
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            let target_peer = if let Ok(IpcResponse::Peers(peers)) =
                rpc(&st.sock, &IpcRequest::ListPeers).await
                && let Some(p) = peers.first()
            {
                Some(p.device_id.clone())
            } else if let Ok(IpcResponse::Status(s)) = rpc(&st.sock, &IpcRequest::GetStatus).await
                && s.phone.as_ref().is_some_and(|p| p.connected)
            {
                Some("phone".into())
            } else {
                None
            };
            if let Some(peer_id) = target_peer {
                let mut sent = 0usize;
                for path in paths {
                    if matches!(
                        rpc(
                            &st.sock,
                            &IpcRequest::SendFile {
                                peer_id: peer_id.clone(),
                                path
                            }
                        )
                        .await,
                        Ok(IpcResponse::FileSent { .. })
                    ) {
                        sent += 1;
                    }
                }
                push_state = true;
                json!({ "ok": true, "sent": sent })
            } else {
                json!({ "ok": false, "error": "no peer connected" })
            }
        }
        "setLook" => {
            if let Some(obj) = args.first().and_then(Value::as_object) {
                let mut p = st.prefs.lock().await;
                if let Some(s) = obj.get("style").and_then(Value::as_str) {
                    p.style = s.into();
                }
                if let Some(t) = obj.get("theme").and_then(Value::as_str) {
                    p.theme = t.into();
                }
                if let Some(a) = obj.get("accent").and_then(Value::as_str) {
                    p.accent = a.into();
                }
                push_state = true;
            }
            json!({ "ok": true })
        }
        "setLanguage" => {
            if let Some(lang) = args.first().and_then(Value::as_str) {
                st.prefs.lock().await.language = lang.into();
                push_state = true;
            }
            json!({ "ok": true })
        }
        "setTab" => {
            if let Some(tab) = args.first().and_then(Value::as_str) {
                st.prefs.lock().await.tab = tab.into();
            }
            // Do NOT bounce a full SSE state broadcast back to the renderer on tab switch:
            // the UI already transitioned locally, and an immediate SSE push causes double-render flicker.
            json!({ "ok": true })
        }
        "setKvm" => {
            if let Some(obj) = args.first().and_then(Value::as_object) {
                let (shared, edge, resistance, locked) = {
                    let mut p = st.prefs.lock().await;
                    if let Some(v) = obj.get("shared").and_then(Value::as_bool) {
                        p.kvm_shared = v;
                    }
                    if let Some(v) = obj.get("keyboard").and_then(Value::as_bool) {
                        p.kvm_keyboard = v;
                    }
                    let edge = obj
                        .get("pcSide")
                        .and_then(Value::as_str)
                        .unwrap_or("right")
                        .to_string();
                    let resistance = obj
                        .get("resistance")
                        .and_then(Value::as_i64)
                        .unwrap_or(16) as i32;
                    let locked = obj
                        .get("cursorLock")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    (p.kvm_shared, edge, resistance, locked)
                };
                if obj.contains_key("capture") || obj.contains_key("pcSide") || obj.contains_key("resistance") || obj.contains_key("cursorLock") {
                    let enabled = obj.get("capture").and_then(Value::as_bool).unwrap_or(shared);
                    let _ = rpc(
                        &st.sock,
                        &IpcRequest::SetKvmConfig {
                            enabled,
                            edge,
                            resistance_px: resistance,
                            cursor_locked: locked,
                        },
                    )
                    .await;
                }
                push_state = true;
            }
            json!({ "ok": true })
        }
        "setClipboard" => {
            if let Some(v) = args
                .first()
                .and_then(|o| o.get("on"))
                .and_then(Value::as_bool)
            {
                st.prefs.lock().await.clip_on = v;
                push_state = true;
            }
            json!({ "ok": true })
        }
        "setFiles" => {
            if let Some(v) = args
                .first()
                .and_then(|o| o.get("on"))
                .and_then(Value::as_bool)
            {
                st.prefs.lock().await.files_on = v;
                push_state = true;
            }
            json!({ "ok": true })
        }
        "setNotifs" => {
            if let Some(v) = args
                .first()
                .and_then(|o| o.get("on"))
                .and_then(Value::as_bool)
            {
                st.prefs.lock().await.notifs_on = v;
                push_state = true;
            }
            json!({ "ok": true })
        }
        "v4StartMedia" => {
            let fps = args.first().and_then(Value::as_u64).unwrap_or(60) as u32;
            push_state = true;
            match rpc(&st.sock, &IpcRequest::StartMedia { target_fps: fps }).await {
                Ok(IpcResponse::MediaState {
                    running,
                    pid,
                    hw_accel,
                }) => json!({ "ok": true, "running": running, "pid": pid, "hw_accel": hw_accel }),
                Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
                _ => json!({ "ok": true }),
            }
        }
        "v4StopMedia" => {
            push_state = true;
            let _ = rpc(&st.sock, &IpcRequest::StopMedia).await;
            json!({ "ok": true })
        }
        "v4Notify" => {
            let summary = args
                .first()
                .and_then(Value::as_str)
                .unwrap_or("TwinDesk v4")
                .into();
            let body = args.get(1).and_then(Value::as_str).unwrap_or("").into();
            match rpc(&st.sock, &IpcRequest::Notify { summary, body }).await {
                Ok(IpcResponse::Notified { id }) => json!({ "ok": true, "id": id }),
                Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
                _ => json!({ "ok": true }),
            }
        }
        "quit" => {
            let _ = rpc(&st.sock, &IpcRequest::Shutdown).await;
            json!({ "ok": true })
        }
        _ => {
            push_state = true;
            json!({ "ok": true })
        }
    };

    if push_state && let Ok(v) = query_v3_state(st).await {
        let _ = st.events_tx.send(v.to_string());
    }
    reply
}

/// Resolves a URL path strictly inside `<v3_root>/linux` or `<v3_root>/shared` (zero traversal).
fn safe_static_path(v3_root: &Path, url_path: &str) -> Option<PathBuf> {
    let clean = url_path.split('?').next().unwrap_or(url_path);
    let trimmed = clean.trim_start_matches('/');
    if !(trimmed.starts_with("linux/") || trimmed.starts_with("shared/")) {
        return None;
    }
    let rel = Path::new(trimmed);
    if rel
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return None;
    }
    let full = v3_root.join(rel);
    if full.is_file() { Some(full) } else { None }
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|s| s.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "woff2" => "font/woff2",
        "json" => "application/json; charset=utf-8",
        _ => "application/octet-stream",
    }
}

const SHIM_JS: &str = r#"// TwinDesk v4 Strangler-Fig Dev Shim (window.macshare -> twindesk-bridge -> twindeskd 0600 IPC)
(() => {
  const listeners = { state: [], go: [], showUpdate: [], phoneLink: [], hub: [], camPreview: [] };
  const rpc = async (name, args) => {
    const res = await fetch('/__td4__/rpc/' + encodeURIComponent(name), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(args || []),
    });
    const data = await res.json();
    if (data && data.stub) {
      console.warn('[TwinDesk v4 GAP] window.macshare.' + name + '()', args);
    }
    return data;
  };

  const base = {
    onState: (fn) => listeners.state.push(fn),
    onGo: (fn) => listeners.go.push(fn),
    onShowUpdate: (fn) => listeners.showUpdate.push(fn),
    onPhoneLink: (fn) => listeners.phoneLink.push(fn),
    onHub: (fn) => listeners.hub.push(fn),
    onCamPreview: (fn) => listeners.camPreview.push(fn),
    onSendPick: () => {},
    pathsOf: (files) => Array.from(files || []).map((f) => f && (f.path || f.name) || ''),
    padState: () => {},
  };

  window.macshare = new Proxy(base, {
    get(target, prop) {
      if (typeof prop !== 'string') return undefined;
      if (prop in target) return target[prop];
      if (/^on[A-Z]/.test(prop)) return () => {};
      return (...args) => rpc(prop, args);
    },
  });

  let lastStateRaw = '';
  const es = new EventSource('/__td4__/events');
  es.onmessage = (ev) => {
    if (ev.data === lastStateRaw) return;
    lastStateRaw = ev.data;
    try {
      const st = JSON.parse(ev.data);
      for (const fn of listeners.state) {
        try { fn(st); } catch (e) { console.error('[TwinDesk v4 state listener]', e); }
      }
    } catch (_) {}
  };
  es.addEventListener('hub', (ev) => {
    try {
      const msg = JSON.parse(ev.data);
      for (const fn of listeners.hub) {
        try { fn(msg); } catch (e) { console.error('[TwinDesk v4 hub listener]', e); }
      }
    } catch (_) {}
  });

  // Fix upstream ui-home.js calling Qr.canvas(url, 132) where 2nd arg is per-module px (creates
  // a 6996x6996 / 195 MiB canvas that exceeds WebKitGTK's 4096px GPU backing limit and renders white).
  const wrapQr = (qObj) => {
    if (!qObj || qObj.__td4Patched || typeof qObj.canvas !== 'function') return qObj;
    const orig = qObj.canvas;
    qObj.canvas = (text, px = 4) => {
      let modPx = px;
      if (typeof px === 'number' && px > 24) {
        try {
          const q = qObj.encode(text);
          const n = q.size + 8;
          modPx = Math.max(2, Math.floor((px * (window.devicePixelRatio || 1)) / n));
        } catch (_) {
          modPx = 4;
        }
      }
      const c = orig(text, modPx);
      if (typeof px === 'number' && px > 24) {
        c.style.width = px + 'px';
        c.style.height = px + 'px';
      }
      return c;
    };
    qObj.__td4Patched = true;
    return qObj;
  };
  let _qrVal = undefined;
  try {
    Object.defineProperty(window, 'Qr', {
      configurable: true,
      get() { return _qrVal; },
      set(v) { _qrVal = wrapQr(v); },
    });
  } catch (_) {
    document.addEventListener('DOMContentLoaded', () => wrapQr(window.Qr));
  }
  // Pre-build lazy sidebar pages once after initial paint so first-click tab switches never flash an empty skeleton.
  window.addEventListener('load', () => {
    setTimeout(() => {
      try {
        if (window.UI && typeof window.UI.buildPages === 'function') {
          window.UI.buildPages();
        }
      } catch (_) {}
    }, 350);
  });
})();
"#;

const NATIVE_CSS: &str = r#"/* TwinDesk v4 native WebKitGTK Wayland smoothness (served from same origin for style-src 'self') */
#content {
  scrollbar-gutter: stable;
}
.glass body::before,
#sidebar {
  transform: translateZ(0);
  backface-visibility: hidden;
}
/* Eliminate opacity:0 + translateY staggered re-render flash & sticky+backdrop-filter flicker on tab switches */
.page:not([hidden]) .page-head,
.page:not([hidden]) .page-body > * {
  animation: none !important;
}
"#;

async fn write_http_with_cache(
    stream: &mut TcpStream,
    status: &str,
    ctype: &str,
    cache_control: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: {cache_control}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn write_http(
    stream: &mut TcpStream,
    status: &str,
    ctype: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write_http_with_cache(stream, status, ctype, "no-store", body).await
}

async fn handle_http_conn(mut stream: TcpStream, st: Arc<BridgeState>) {
    let mut buf = vec![0u8; 64 * 1024];
    let Ok(n) = stream.read(&mut buf).await else {
        return;
    };
    if n == 0 {
        return;
    }
    let req_raw = &buf[..n];
    let Some(hdr_end) = req_raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return;
    };
    let head = String::from_utf8_lossy(&req_raw[..hdr_end]);
    let mut lines = head.lines();
    let Some(first) = lines.next() else { return };
    let mut parts = first.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
        return;
    };

    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = req_raw[hdr_end + 4..].to_vec();
    while body.len() < content_len && body.len() < 1024 * 1024 {
        let mut tmp = [0u8; 4096];
        match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(k) => body.extend_from_slice(&tmp[..k]),
        }
    }

    if method == "GET" && (path == "/" || path == "/index.html") {
        let _ = stream
            .write_all(b"HTTP/1.1 302 Found\r\nLocation: /linux/app.html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    }

    if method == "GET" && path == "/favicon.ico" {
        if let Some(icon) = safe_static_path(&st.v3_root, "/linux/assets/icon.png")
            && let Ok(bytes) = fs::read(&icon)
        {
            let _ = write_http(&mut stream, "200 OK", "image/png", &bytes).await;
            return;
        }
        let _ = write_http(&mut stream, "204 No Content", "text/plain", b"").await;
        return;
    }

    if method == "GET" && path == "/__td4__/shim.js" {
        let _ = write_http(
            &mut stream,
            "200 OK",
            "application/javascript; charset=utf-8",
            SHIM_JS.as_bytes(),
        )
        .await;
        return;
    }

    if method == "GET" && path == "/__td4__/native.css" {
        let _ = write_http_with_cache(
            &mut stream,
            "200 OK",
            "text/css; charset=utf-8",
            "public, max-age=3600",
            NATIVE_CSS.as_bytes(),
        )
        .await;
        return;
    }

    if method == "GET" && path == "/__td4__/parity" {
        let report = st.parity.lock().await.report_json().to_string();
        let _ = write_http(
            &mut stream,
            "200 OK",
            "application/json; charset=utf-8",
            report.as_bytes(),
        )
        .await;
        return;
    }

    if method == "GET" && path == "/__td4__/events" {
        let sse_hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
        if stream.write_all(sse_hdr.as_bytes()).await.is_err() {
            return;
        }
        let state_diff_key = |v: &Value| -> String {
            let mut cloned = v.clone();
            if let Some(ui) = cloned.get_mut("ui").and_then(Value::as_object_mut) {
                ui.remove("tab");
            }
            cloned.to_string()
        };
        let mut last_sent = String::new();
        if let Ok(initial) = query_v3_state(&st).await {
            let s = initial.to_string();
            let msg = format!("data: {s}\n\n");
            if stream.write_all(msg.as_bytes()).await.is_err() {
                return;
            }
            last_sent = state_diff_key(&initial);
        }
        let mut rx = st.events_tx.subscribe();
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        let mut last_hub_seq = 0u64;
        loop {
            tokio::select! {
                ev = rx.recv() => {
                    let Ok(payload) = ev else { break };
                    let key = serde_json::from_str::<Value>(&payload)
                        .map(|v| state_diff_key(&v))
                        .unwrap_or_else(|_| payload.clone());
                    if key != last_sent {
                        let msg = format!("data: {payload}\n\n");
                        if stream.write_all(msg.as_bytes()).await.is_err() { break; }
                        last_sent = key;
                    }
                }
                _ = tick.tick() => {
                    if let Ok(IpcResponse::HubEvents(evs)) = rpc(&st.sock, &IpcRequest::PollHubEvents { after_seq: last_hub_seq }).await {
                        for hev in evs {
                            last_hub_seq = last_hub_seq.max(hev.seq);
                            let msg = format!("event: hub\ndata: {}\n\n", hev.json);
                            if stream.write_all(msg.as_bytes()).await.is_err() { return; }
                        }
                    }
                    if let Ok(v) = query_v3_state(&st).await {
                        let key = state_diff_key(&v);
                        if key != last_sent {
                            let s = v.to_string();
                            let msg = format!("data: {s}\n\n");
                            if stream.write_all(msg.as_bytes()).await.is_err() { break; }
                            last_sent = key;
                        }
                    }
                }
            }
        }
        return;
    }

    if method == "POST"
        && let Some(rpc_name) = path.strip_prefix("/__td4__/rpc/")
    {
        let args: Vec<Value> = serde_json::from_slice(&body).unwrap_or_default();
        let resp = handle_rpc(&st, rpc_name, &args).await.to_string();
        let _ = write_http(
            &mut stream,
            "200 OK",
            "application/json; charset=utf-8",
            resp.as_bytes(),
        )
        .await;
        return;
    }

    if method == "GET"
        && let Some(file_path) = safe_static_path(&st.v3_root, path)
        && let Ok(mut bytes) = fs::read(&file_path)
    {
        let mut cache_ctl = "public, max-age=3600";
        if path.split('?').next() == Some("/linux/app.html")
            && let Ok(html) = String::from_utf8(bytes.clone())
            && let Some(idx) = html.find("<head>")
        {
            let mut patched = String::with_capacity(html.len() + 140);
            patched.push_str(&html[..idx + 6]);
            patched.push_str("\n  <script src=\"/__td4__/shim.js\"></script>");
            let rest = &html[idx + 6..];
            if let Some(end_head) = rest.find("</head>") {
                patched.push_str(&rest[..end_head]);
                patched.push_str("  <link rel=\"stylesheet\" href=\"/__td4__/native.css\">\n");
                patched.push_str(&rest[end_head..]);
            } else {
                patched.push_str(rest);
            }
            bytes = patched.into_bytes();
            cache_ctl = "no-store";
        }
        let _ = write_http_with_cache(
            &mut stream,
            "200 OK",
            content_type(&file_path),
            cache_ctl,
            &bytes,
        )
        .await;
        return;
    }

    let _ = write_http(&mut stream, "404 Not Found", "text/plain", b"not found").await;
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    twindesk_os::harden_process();

    let mut args = env::args().skip(1);
    let mut root = None;
    let mut v3_root = PathBuf::from("..");
    let mut bind: SocketAddr = "127.0.0.1:47880".parse()?;
    let mut once = false;
    let mut print_url = false;
    let mut fallback_ephemeral = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--root" => root = args.next().map(PathBuf::from),
            "--v3-root" => {
                if let Some(p) = args.next() {
                    v3_root = PathBuf::from(p);
                }
            }
            "--bind" => {
                if let Some(s) = args.next() {
                    bind = s.parse()?;
                }
            }
            "--once" => once = true,
            "--print-url" => print_url = true,
            "--fallback-ephemeral" => fallback_ephemeral = true,
            _ => {}
        }
    }
    if !bind.ip().is_loopback() {
        return Err("twindesk-bridge refuses non-loopback bind addresses".into());
    }

    let paths = match root {
        Some(dir) => AppPaths::from_root(&dir),
        None => AppPaths::resolve(),
    };
    let (events_tx, _) = broadcast::channel(16);
    let state = Arc::new(BridgeState {
        sock: paths.control_socket(),
        v3_root: fs::canonicalize(&v3_root).unwrap_or(v3_root),
        prefs: Mutex::new(UiPrefs::default()),
        parity: Mutex::new(ParityTracker::default()),
        events_tx,
    });

    if once {
        let st = query_v3_state(&state).await?;
        let app_html = safe_static_path(&state.v3_root, "/linux/app.html")
            .ok_or("could not locate linux/app.html under --v3-root")?;
        println!(
            "twindesk-bridge ok: v3_ui={} backed_methods={} device={} stack={}",
            app_html.display(),
            BACKED_METHODS.len(),
            st["device"]["name"].as_str().unwrap_or("?"),
            st["_v4"]["stack"].as_str().unwrap_or("?")
        );
        return Ok(());
    }

    let listener = match TcpListener::bind(bind).await {
        Ok(l) => l,
        Err(_) if fallback_ephemeral && bind.port() != 0 => {
            TcpListener::bind(SocketAddr::new(bind.ip(), 0)).await?
        }
        Err(e) => return Err(e.into()),
    };
    let local = listener.local_addr()?;
    if print_url {
        println!("READY http://{local}/linux/app.html");
    }
    eprintln!("TwinDesk v4 Strangler-Fig Dev Bridge listening on http://{local}/linux/app.html");
    eprintln!("  v3 UI root  : {}", state.v3_root.display());
    eprintln!("  twindeskd   : {}", state.sock.display());
    eprintln!("  parity API  : http://{local}/__td4__/parity");
    eprintln!("  legend      : \x1b[32m[RUST]\x1b[0m backed by twindeskd | \x1b[33m[GAP ]\x1b[0m unimplemented v3 stub");

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            accepted = listener.accept() => {
                if let Ok((stream, _)) = accepted {
                    let st = Arc::clone(&state);
                    tokio::spawn(handle_http_conn(stream, st));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use twindesk_core::config::SessionMode;
    use twindesk_core::ipc::KvmPhase;

    #[test]
    fn static_path_rejects_traversal_and_outside_dirs() {
        let root = Path::new("/tmp");
        assert!(safe_static_path(root, "/linux/../etc/passwd").is_none());
        assert!(safe_static_path(root, "/etc/passwd").is_none());
        assert!(safe_static_path(root, "/v4/Cargo.toml").is_none());
    }

    #[test]
    fn v3_state_snapshot_contains_required_frontend_keys() {
        let status = DaemonStatus {
            version: "4.0.0-alpha.1".into(),
            device_id: "id1".into(),
            device_name: "enigma".into(),
            fingerprint: "aa".repeat(32),
            listen_addr: "127.0.0.1:47800".into(),
            v1_wss_addr: "0.0.0.0:47800".into(),
            lan_addrs: vec!["203.0.113.5".into()],
            discovery_ok: true,
            discovery_error: String::new(),
            mode: SessionMode::Exclusive,
            kvm_phase: KvmPhase::Home,
            kvm_capture_enabled: false,
            peer_count: 0,
            phone: None,
            hub_state_json: None,
            last_clip_preview: None,
            clip_history: vec![],
            received_files: 0,
            rx_kvm_moves: 0,
            rx_kvm_keys: 0,
            media_running: false,
            media_pid: None,
            stack_summary: "linux/Wayland desktop=swayfx".into(),
        };
        let v = build_v3_state(&status, &[], &[], &[], &[], None, &[], &UiPrefs::default());
        for key in [
            "device", "link", "found", "kvm", "kvmState", "clipboard", "files", "session", "ui",
            "look", "setup", "notifs", "net", "_v4",
        ] {
            assert!(v.get(key).is_some(), "missing v3 state key: {key}");
        }
        assert_eq!(v["session"]["type"], "wayland");
        assert_eq!(v["setup"]["show"], false);
        assert!(v["wake"]["peers"].is_object());
    }

    #[test]
    fn parity_tracker_counts_backed_and_gaps() {
        let mut p = ParityTracker::default();
        p.record_backed("getState");
        p.record_gap("iosSign");
        p.record_gap("iosSign");
        let rep = p.report_json();
        assert_eq!(rep["called_backed"]["getState"], 1);
        assert_eq!(rep["called_gaps"]["iosSign"], 2);
    }
}
