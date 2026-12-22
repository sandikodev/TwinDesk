// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! In-process, token-authenticated loopback UI adapter for `twindesk-ui`.
//! - Serves the TwinDesk vanilla HTML/CSS/JS frontend (`linux/` + `shared/`) read-only on `127.0.0.1`
//!   while preserving `linux/app.html`'s `default-src 'self'` CSP.
//! - Generates a per-session 256-bit CSPRNG bearer token (`X-TD4-Token` / `?token=`) and validates
//!   `Host` + `Origin` headers to block localhost CSRF and DNS rebinding (`403 Forbidden`).
//! - Uses a single persistent `IpcRequest::Subscribe` Unix-socket stream + `IpcRequest::GetSnapshot`
//!   for real-time push updates (zero 500ms 7-RPC polling).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, broadcast, watch};
use twindesk_core::ipc::{DaemonPushEvent, DaemonSnapshot, IpcRequest, IpcResponse};
use twindesk_core::local_ipc::{connect_async, read_framed, rpc_async, write_framed};
use twindesk_core::xdg::AppPaths;
use twindesk_proto::sas::hex_encode;

/// Honest list of `window.macshare.*` methods genuinely backed by `twindeskd` IPC or OS integration.
pub const BACKED_METHODS: &[&str] = &[
    "getState",
    "refreshFound",
    "connectAddress",
    "pair",
    "pairWith",
    "connectPhone",
    "connectGuest",
    "respondPair",
    "confirmCode",
    "cancelPair",
    "forget",
    "forgetGuest",
    "disconnect",
    "hub",
    "qrPair",
    "phoneAssets",
    "copyText",
    "copyLiteral",
    "copyHistory",
    "clearHistory",
    "sendFiles",
    "chooseSendFiles",
    "chooseReceivedFolder",
    "openReceivedFolder",
    "notifReply",
    "deviceDo",
    "wakePeer",
    "setStartup",
    "openLink",
    "adbDevices",
    "adbReverse",
    "setLook",
    "setLanguage",
    "setTab",
    "setKvm",
    "setClipboard",
    "setFiles",
    "setNotifs",
    "v4Notify",
    "quit",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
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

#[derive(Clone)]
enum SseEvent {
    State { payload: Arc<str>, diff_key: u64 },
    Hub(String),
    Daemon(String),
}

fn compute_state_diff_key(v: &Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut cloned = v.clone();
    if let Some(ui) = cloned.get_mut("ui").and_then(Value::as_object_mut) {
        ui.remove("tab");
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    cloned.to_string().hash(&mut h);
    h.finish()
}

fn pack_state_event(v: &Value) -> SseEvent {
    let payload: Arc<str> = Arc::from(v.to_string());
    let diff_key = compute_state_diff_key(v);
    SseEvent::State { payload, diff_key }
}

struct BridgeState {
    sock: PathBuf,
    v3_root: PathBuf,
    session_token: String,
    expected_host: String,
    expected_origin: String,
    prefs: Mutex<UiPrefs>,
    parity: Mutex<ParityTracker>,
    events_tx: broadcast::Sender<SseEvent>,
}

pub struct InProcessBridge {
    pub url: String,
    pub base_url: String,
    pub token: String,
    shutdown_tx: watch::Sender<bool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for InProcessBridge {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn generate_session_token() -> String {
    let rng = SystemRandom::new();
    let mut raw = [0u8; 32];
    rng.fill(&mut raw).expect("CSPRNG");
    hex_encode(&raw)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn extract_query_param<'a>(url_path: &'a str, key: &str) -> Option<&'a str> {
    let (_, query) = url_path.split_once('?')?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(v);
        }
    }
    None
}

async fn rpc(sock: &Path, req: &IpcRequest) -> Result<IpcResponse, String> {
    rpc_async(sock, req).await
}

fn build_v3_state(snap: &DaemonSnapshot, prefs: &UiPrefs) -> Value {
    let status = &snap.status;
    let is_wayland = status.stack_summary.contains("Wayland");
    let session_type = if is_wayland { "wayland" } else { "x11" };
    let active_peer = snap.peers.first();
    let phone_live = status.phone.as_ref().filter(|p| p.connected);
    let link_state = if snap.pending_pair.is_some() {
        "pairing"
    } else if active_peer.is_some() || phone_live.is_some() {
        "connected"
    } else {
        "idle"
    };

    let found_json: Vec<Value> = snap
        .discovered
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

    let guests_json: Vec<Value> = snap
        .paired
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

    let pair_banner = snap.pending_pair.as_ref().map(|p| {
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

    let notifs_recent: Vec<Value> = snap
        .notifs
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

    let displays_json: Vec<Value> = snap
        .displays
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

    let call_val = status
        .call_state_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Null);

    let phone_apps_list = status
        .phone_apps_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.get("apps").cloned())
        .unwrap_or_else(|| json!([]));

    let caps_val = serde_json::from_str::<Value>(&status.capabilities_json).unwrap_or_else(|_| json!({}));
    let needs_clip_helper = is_wayland
        && !caps_val
            .get("clipboard_text")
            .and_then(Value::as_bool)
            .unwrap_or(true);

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
                "chrome": "none (System WebKitGTK)",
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
            "paired": !snap.paired.is_empty() || active_peer.is_some(),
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
        "wake": { "on": true, "supported": true, "checked": true, "peers": {}, "waking": null },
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
            "enabled": prefs.clip_on,
            "needsWlClipboard": needs_clip_helper,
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
        "updates": {
            "current": format!("{} (Rust v4)", status.version),
            "auto": false,
            "install": false,
            "checking": false,
            "latest": Value::Null,
            "available": false,
            "error": "",
            "checkedAt": 0,
            "noReleases": false,
            "skipped": false,
            "promptUpdate": false,
            "canInstall": false,
            "stage": "",
            "progress": 0,
            "installError": "",
            "download": Value::Null,
            "releaseUrl": "https://github.com/InukaAsith/TwinDesk/releases",
        },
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
        "pcScreen": { "sharing": false, "mode": "mirror" },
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
        "apps": { "list": phone_apps_list },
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
        "startup": snap.autostart,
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
            "assets": usize::from(ph.has_wallpaper),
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
            "call": call_val,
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
            "rxFiles": status.received_files,
            "rxKvmMoves": status.rx_kvm_moves,
            "rxKvmKeys": status.rx_kvm_keys,
            "stack": status.stack_summary,
            "capabilities": caps_val,
        }
    })
}

async fn query_v3_state(st: &BridgeState) -> Result<Value, String> {
    let snap = match rpc(&st.sock, &IpcRequest::GetSnapshot).await? {
        IpcResponse::Snapshot(s) => s,
        other => return Err(format!("unexpected GetSnapshot reply: {other:?}")),
    };
    let prefs = st.prefs.lock().await.clone();
    Ok(build_v3_state(&snap, &prefs))
}

async fn persist_prefs(st: &BridgeState) {
    let json = {
        let p = st.prefs.lock().await;
        serde_json::to_string(&*p).unwrap_or_else(|_| "{}".into())
    };
    let _ = rpc(&st.sock, &IpcRequest::SetUiPrefs { json }).await;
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
        // Safe non-crashing UI compat values for unimplemented v3 cosmetic queries (honestly tracked as gaps).
        return match method {
            "wallpaper" => Value::Null,
            "qrShare" => json!({ "on": false, "until": 0 }),
            "soundSpeakers" => json!({ "ok": true }),
            "soundVolume" => json!({ "ok": true, "volume": 100, "muted": false }),
            _ => {
                eprintln!("\x1b[33m[GAP ]\x1b[0m window.macshare.{method}({args:?}) -> stub");
                json!({ "ok": false, "stub": true, "method": method })
            }
        };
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
        "disconnect" => {
            let id = args
                .first()
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("*")
                .to_string();
            match rpc(&st.sock, &IpcRequest::DisconnectPeer { id }).await {
                Ok(IpcResponse::Ok) => json!({ "ok": true }),
                Ok(IpcResponse::Error(e)) | Err(e) => json!({ "ok": false, "error": e }),
                _ => json!({ "ok": true }),
            }
        }
        "phoneAssets" => {
            let wall = match rpc(&st.sock, &IpcRequest::GetPhoneWallpaper).await {
                Ok(IpcResponse::PhoneWallpaper(w)) => w.unwrap_or_default(),
                _ => String::new(),
            };
            let apps = match rpc(&st.sock, &IpcRequest::GetStatus).await {
                Ok(IpcResponse::Status(s)) => s
                    .phone_apps_json
                    .as_deref()
                    .and_then(|j| serde_json::from_str::<Value>(j).ok())
                    .and_then(|v| v.get("apps").cloned())
                    .unwrap_or_else(|| json!([])),
                _ => json!([]),
            };
            json!({ "apk": false, "adb": false, "wallpaper": wall, "apps": apps })
        }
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
                    persist_prefs(st).await;
                    let _ = rpc(&st.sock, &IpcRequest::PhoneSendJson { json: policy }).await;
                    push_state = true;
                }
                "ask" => {
                    if let Some(what) = req.and_then(|o| o.get("what")).and_then(Value::as_str) {
                        let msg = json!({ "t": "hub.ask", "what": what }).to_string();
                        let _ = rpc(&st.sock, &IpcRequest::PhoneSendJson { json: msg }).await;
                    }
                }
                "call" => {
                    if let Some(obj) = req {
                        let mut msg = obj.clone();
                        msg.remove("do");
                        msg.insert("t".into(), json!("call.do"));
                        let _ = rpc(
                            &st.sock,
                            &IpcRequest::PhoneSendJson {
                                json: Value::Object(msg).to_string(),
                            },
                        )
                        .await;
                    }
                }
                "upload" => {
                    if let Some(obj) = req {
                        let mut msg = obj.clone();
                        msg.remove("do");
                        msg.insert("t".into(), json!("fs.expect"));
                        let _ = rpc(
                            &st.sock,
                            &IpcRequest::PhoneSendJson {
                                json: Value::Object(msg).to_string(),
                            },
                        )
                        .await;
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
            Ok(IpcResponse::Discovered(list)) => json!({ "ok": true, "count": list.len() }),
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
                    "hint": "Provide discovered peer or (addr, sha256_fp)"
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
            let dir = st
                .sock
                .parent()
                .and_then(|p| p.parent())
                .map(|r| r.join("cache").join("received"))
                .unwrap_or_else(|| AppPaths::resolve().cache_dir.join("received"));
            let _ = fs::create_dir_all(&dir);
            match twindesk_os::open_target(&dir.display().to_string()) {
                Ok(()) => json!({ "ok": true }),
                Err(e) => json!({ "ok": false, "error": e }),
            }
        }
        "chooseSendFiles" => {
            match rpc(
                &st.sock,
                &IpcRequest::PickFiles {
                    title: "Send files".into(),
                    multiple: true,
                },
            )
            .await
            {
                Ok(IpcResponse::PickedPaths(paths)) => json!(paths),
                _ => json!([]),
            }
        }
        "chooseReceivedFolder" => {
            match rpc(
                &st.sock,
                &IpcRequest::PickFolder {
                    title: "Choose received folder".into(),
                },
            )
            .await
            {
                Ok(IpcResponse::PickedPaths(paths)) => {
                    paths.into_iter().next().map(Value::String).unwrap_or(Value::Null)
                }
                _ => Value::Null,
            }
        }
        "openLink" => {
            let key = args.first().and_then(Value::as_str).unwrap_or("");
            let url = match key {
                "site" => "https://twindesk.app",
                "siteAndroid" => "https://twindesk.app/android",
                "siteIos" => "https://twindesk.app/ios",
                "portfolio" => "https://inukaasith.vercel.app",
                "github" => "https://github.com/InukaAsith/TwinDesk",
                "releases" => "https://github.com/InukaAsith/TwinDesk/releases",
                "licence" => "https://github.com/InukaAsith/TwinDesk/blob/main/LICENSE",
                "logs" => {
                    let log_dir = st
                        .sock
                        .parent()
                        .and_then(|p| p.parent())
                        .map(|r| r.join("state"))
                        .unwrap_or_else(|| AppPaths::resolve().state_dir);
                    let _ = fs::create_dir_all(&log_dir);
                    return match twindesk_os::open_target(&log_dir.display().to_string()) {
                        Ok(()) => json!({ "ok": true }),
                        Err(e) => json!({ "ok": false, "error": e }),
                    };
                }
                s if s.starts_with("https://") || s.starts_with("http://") => s,
                _ => "",
            };
            if !url.is_empty() {
                match twindesk_os::open_target(url) {
                    Ok(()) => json!({ "ok": true }),
                    Err(e) => json!({ "ok": false, "error": e }),
                }
            } else {
                json!({ "ok": false, "error": "unknown link key" })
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
                {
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
                }
                persist_prefs(st).await;
                push_state = true;
            }
            json!({ "ok": true })
        }
        "setLanguage" => {
            if let Some(lang) = args.first().and_then(Value::as_str) {
                st.prefs.lock().await.language = lang.into();
                persist_prefs(st).await;
                push_state = true;
            }
            json!({ "ok": true })
        }
        "setTab" => {
            if let Some(tab) = args.first().and_then(Value::as_str) {
                st.prefs.lock().await.tab = tab.into();
            }
            // Do NOT bounce a full SSE state broadcast back on tab switch (eliminates double-render flicker).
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
                persist_prefs(st).await;
                if obj.contains_key("capture")
                    || obj.contains_key("pcSide")
                    || obj.contains_key("resistance")
                    || obj.contains_key("cursorLock")
                {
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
            }
            json!({ "ok": true })
        }
        "setClipboard" => {
            if let Some(v) = args
                .first()
                .and_then(|o| o.get("on").or_else(|| o.get("enabled")))
                .and_then(Value::as_bool)
            {
                st.prefs.lock().await.clip_on = v;
                persist_prefs(st).await;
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
                persist_prefs(st).await;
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
                persist_prefs(st).await;
            }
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
        _ => json!({ "ok": true }),
    };

    if push_state && let Ok(v) = query_v3_state(st).await {
        let _ = st.events_tx.send(pack_state_event(&v));
    }
    reply
}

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

fn render_shim_js(token: &str) -> String {
    format!(
        r#"// TwinDesk v4 Authenticated In-Process Shim (window.macshare -> twindesk-ui -> twindeskd 0600 IPC)
(() => {{
  const TD4_TOKEN = "{token}";
  try {{
    const u = new URL(window.location.href);
    if (u.searchParams.has('token')) {{
      u.searchParams.delete('token');
      history.replaceState(null, '', u.pathname + u.search + u.hash);
    }}
  }} catch (_) {{}}

  const listeners = {{ state: [], go: [], showUpdate: [], phoneLink: [], hub: [], camPreview: [] }};
  const rpc = async (name, args) => {{
    const res = await fetch('/__td4__/rpc/' + encodeURIComponent(name), {{
      method: 'POST',
      headers: {{
        'Content-Type': 'application/json',
        'X-TD4-Token': TD4_TOKEN,
      }},
      body: JSON.stringify(args || []),
    }});
    const data = await res.json();
    if (data && data.stub) {{
      console.warn('[TwinDesk v4 GAP] window.macshare.' + name + '()', args);
    }}
    return data;
  }};

  const base = {{
    onState: (fn) => listeners.state.push(fn),
    onGo: (fn) => listeners.go.push(fn),
    onShowUpdate: (fn) => listeners.showUpdate.push(fn),
    onPhoneLink: (fn) => listeners.phoneLink.push(fn),
    onHub: (fn) => listeners.hub.push(fn),
    onCamPreview: (fn) => listeners.camPreview.push(fn),
    onSendPick: () => {{}},
    pathsOf: (files) => Array.from(files || []).map((f) => f && (f.path || f.name) || ''),
    padState: () => {{}},
  }};

  window.macshare = new Proxy(base, {{
    get(target, prop) {{
      if (typeof prop !== 'string') return undefined;
      if (prop in target) return target[prop];
      if (/^on[A-Z]/.test(prop)) return () => {{}};
      return (...args) => rpc(prop, args);
    }},
  }});

  let lastStateRaw = '';
  const es = new EventSource('/__td4__/events?token=' + encodeURIComponent(TD4_TOKEN));
  es.onmessage = (ev) => {{
    if (ev.data === lastStateRaw) return;
    lastStateRaw = ev.data;
    try {{
      const st = JSON.parse(ev.data);
      for (const fn of listeners.state) {{
        try {{ fn(st); }} catch (e) {{ console.error('[TwinDesk v4 state listener]', e); }}
      }}
    }} catch (_) {{}}
  }};
  es.addEventListener('hub', (ev) => {{
    try {{
      const msg = JSON.parse(ev.data);
      for (const fn of listeners.hub) {{
        try {{ fn(msg); }} catch (e) {{ console.error('[TwinDesk v4 hub listener]', e); }}
      }}
    }} catch (_) {{}}
  }});

  // Fix upstream ui-home.js calling Qr.canvas(url, 132) where 2nd arg is per-module px (creates
  // a 6996x6996 / 195 MiB canvas that exceeds WebKitGTK's 4096px GPU backing limit and renders white).
  const wrapQr = (qObj) => {{
    if (!qObj || qObj.__td4Patched || typeof qObj.canvas !== 'function') return qObj;
    const orig = qObj.canvas;
    qObj.canvas = (text, px = 4) => {{
      let modPx = px;
      if (typeof px === 'number' && px > 24) {{
        try {{
          const q = qObj.encode(text);
          const n = q.size + 8;
          modPx = Math.max(2, Math.floor((px * (window.devicePixelRatio || 1)) / n));
        }} catch (_) {{
          modPx = 4;
        }}
      }}
      const c = orig(text, modPx);
      if (typeof px === 'number' && px > 24) {{
        c.style.width = px + 'px';
        c.style.height = px + 'px';
      }}
      return c;
    }};
    qObj.__td4Patched = true;
    return qObj;
  }};
  let _qrVal = undefined;
  try {{
    Object.defineProperty(window, 'Qr', {{
      configurable: true,
      get() {{ return _qrVal; }},
      set(v) {{ _qrVal = wrapQr(v); }},
    }});
  }} catch (_) {{
    document.addEventListener('DOMContentLoaded', () => wrapQr(window.Qr));
  }}
  // Pre-build lazy sidebar pages once after initial paint so first-click tab switches never flash.
  window.addEventListener('load', () => {{
    setTimeout(() => {{
      try {{
        if (window.UI && typeof window.UI.buildPages === 'function') {{
          window.UI.buildPages();
        }}
      }} catch (_) {{}}
    }}, 350);
  }});
}})();
"#
    )
}

const NATIVE_CSS: &str = r#"/* TwinDesk v4 native WebKitGTK smoothness (GPU DMA-BUF mode preserves full Electron frosted glass & feel). */
#content {
  scrollbar-gutter: stable;
}
/* Eliminate opacity:0 + translateY staggered re-render flash on tab switches */
.page:not([hidden]) .page-head,
.page:not([hidden]) .page-body > * {
  animation: none !important;
}
/* WebKitGTK 2.54 Skia drops backdrop-filter placed directly on position:sticky elements.
 * Move the blur onto an isolated ::before layer bled across #pages padding with soft edge masks
 * so scrolling cards blur cleanly without dark boxes or hard vertical seams. */
.glass .page:has(.sections) .page-head {
  background: transparent !important;
  -webkit-backdrop-filter: none !important;
  backdrop-filter: none !important;
  isolation: isolate;
}
.glass .page:has(.sections) .page-head::before {
  content: "";
  position: absolute;
  inset: -8px -28px 0;
  z-index: -1;
  pointer-events: none;
  background: transparent;
  -webkit-backdrop-filter: blur(24px) saturate(140%);
  backdrop-filter: blur(24px) saturate(140%);
  -webkit-mask-image:
    linear-gradient(to right, transparent, #000 28px, #000 calc(100% - 28px), transparent),
    linear-gradient(to bottom, #000 72%, transparent);
  -webkit-mask-composite: source-in;
  mask-image:
    linear-gradient(to right, transparent, #000 28px, #000 calc(100% - 28px), transparent),
    linear-gradient(to bottom, #000 72%, transparent);
  mask-composite: intersect;
}
"#;

const NATIVE_SW_CSS: &str = r#"/* Software/SHM fallback only (WEBKIT_DISABLE_DMABUF_RENDERER=1 or WEBKIT_DMABUF_RENDERER_FORCE_SHM=1).
 * Disables expensive CPU backdrop-filter readbacks & idle spinners while preserving theme palette and soft edges. */
*, *::before, *::after {
  backdrop-filter: none !important;
  -webkit-backdrop-filter: none !important;
}
.glass .page:has(.sections) .page-head {
  background: transparent !important;
}
.glass .page:has(.sections) .page-head::before {
  background: linear-gradient(
    to bottom,
    color-mix(in srgb, var(--base, #18181c) 88%, transparent) 62%,
    transparent
  ) !important;
  -webkit-backdrop-filter: none !important;
  backdrop-filter: none !important;
}
.glass .updater-banner {
  background: color-mix(in srgb, var(--base, #18181c) 92%, transparent) !important;
  -webkit-backdrop-filter: none !important;
  backdrop-filter: none !important;
}
.spin,
.ios-spin,
.dot.good,
.feature-art .fa-dash,
.ios-hero .ring,
.ios-hero .app,
.ios-hero .tick,
.dv-tiles.editing .dv-tile {
  animation: none !important;
}
.nav-item,
.nav-item .tile,
.btn,
.seg button,
.row.clickable,
.chev,
.card,
.hg-card {
  transition: none !important;
}
.switch {
  transition: background-color 0.14s linear !important;
}
.switch::after {
  width: 18px !important;
  transition: transform 0.14s ease-out !important;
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

async fn write_forbidden(stream: &mut TcpStream, reason: &str) {
    let body = json!({ "ok": false, "error": reason }).to_string();
    let _ = write_http(
        stream,
        "403 Forbidden",
        "application/json; charset=utf-8",
        body.as_bytes(),
    )
    .await;
}

async fn handle_http_conn(mut stream: TcpStream, st: Arc<BridgeState>) {
    let mut buf = [0u8; 8 * 1024];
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
    let mut host_hdr = String::new();
    let mut origin_hdr: Option<String> = None;
    let mut token_hdr: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.parse().unwrap_or(0);
            } else if k.eq_ignore_ascii_case("host") {
                host_hdr = v.to_string();
            } else if k.eq_ignore_ascii_case("origin") {
                origin_hdr = Some(v.to_string());
            } else if k.eq_ignore_ascii_case("x-td4-token") {
                token_hdr = Some(v.to_string());
            }
        }
    }

    // Anti-DNS-rebinding & anti-CSRF checks.
    if !host_hdr.eq_ignore_ascii_case(&st.expected_host) {
        write_forbidden(&mut stream, "invalid host header").await;
        return;
    }
    if let Some(ref origin) = origin_hdr
        && !origin.eq_ignore_ascii_case(&st.expected_origin)
    {
        write_forbidden(&mut stream, "cross-origin request blocked").await;
        return;
    }

    let mut body = req_raw[hdr_end + 4..].to_vec();
    while body.len() < content_len && body.len() < 1024 * 1024 {
        let mut tmp = [0u8; 4096];
        match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(k) => body.extend_from_slice(&tmp[..k]),
        }
    }

    let clean_path = path.split('?').next().unwrap_or(path);
    let has_valid_token = |hdr: Option<&str>, url: &str| -> bool {
        let candidate = hdr.or_else(|| extract_query_param(url, "token"));
        candidate.is_some_and(|t| constant_time_eq(t.as_bytes(), st.session_token.as_bytes()))
    };

    if method == "GET" && (clean_path == "/" || clean_path == "/index.html") {
        if !has_valid_token(token_hdr.as_deref(), path) {
            write_forbidden(&mut stream, "missing session token").await;
            return;
        }
        let loc = format!("/linux/app.html?token={}", st.session_token);
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        return;
    }

    if method == "GET" && clean_path == "/favicon.ico" {
        if let Some(icon) = safe_static_path(&st.v3_root, "/linux/assets/icon.png")
            && let Ok(bytes) = fs::read(&icon)
        {
            let _ = write_http(&mut stream, "200 OK", "image/png", &bytes).await;
            return;
        }
        let _ = write_http(&mut stream, "204 No Content", "text/plain", b"").await;
        return;
    }

    if method == "GET" && clean_path == "/__td4__/shim.js" {
        if !has_valid_token(token_hdr.as_deref(), path) {
            write_forbidden(&mut stream, "missing session token").await;
            return;
        }
        let js = render_shim_js(&st.session_token);
        let _ = write_http(
            &mut stream,
            "200 OK",
            "application/javascript; charset=utf-8",
            js.as_bytes(),
        )
        .await;
        return;
    }

    if method == "GET" && clean_path == "/__td4__/native.css" {
        let sw_render = std::env::var("WEBKIT_DISABLE_DMABUF_RENDERER")
            .ok()
            .as_deref()
            == Some("1")
            || std::env::var("WEBKIT_DMABUF_RENDERER_FORCE_SHM")
                .ok()
                .as_deref()
                == Some("1");
        let css = if sw_render {
            format!("{NATIVE_CSS}{NATIVE_SW_CSS}")
        } else {
            NATIVE_CSS.to_string()
        };
        let _ = write_http(
            &mut stream,
            "200 OK",
            "text/css; charset=utf-8",
            css.as_bytes(),
        )
        .await;
        return;
    }

    if method == "GET" && clean_path == "/__td4__/parity" {
        if !has_valid_token(token_hdr.as_deref(), path) {
            write_forbidden(&mut stream, "missing session token").await;
            return;
        }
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

    if method == "GET" && clean_path == "/__td4__/events" {
        if !has_valid_token(token_hdr.as_deref(), path) {
            write_forbidden(&mut stream, "missing session token").await;
            return;
        }
        let sse_hdr = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
        if stream.write_all(sse_hdr.as_bytes()).await.is_err() {
            return;
        }
        let mut last_key: Option<u64> = None;
        if let Ok(initial) = query_v3_state(&st).await
            && let SseEvent::State { payload, diff_key } = pack_state_event(&initial)
        {
            let msg = format!("data: {payload}\n\n");
            if stream.write_all(msg.as_bytes()).await.is_err() {
                return;
            }
            last_key = Some(diff_key);
        }
        let mut rx = st.events_tx.subscribe();
        let mut keepalive = tokio::time::interval(Duration::from_secs(20));
        loop {
            tokio::select! {
                ev = rx.recv() => {
                    match ev {
                        Ok(SseEvent::State { payload, diff_key }) => {
                            if last_key != Some(diff_key) {
                                let msg = format!("data: {payload}\n\n");
                                if stream.write_all(msg.as_bytes()).await.is_err() { break; }
                                last_key = Some(diff_key);
                            }
                        }
                        Ok(SseEvent::Hub(json_str)) => {
                            let msg = format!("event: hub\ndata: {json_str}\n\n");
                            if stream.write_all(msg.as_bytes()).await.is_err() { break; }
                        }
                        Ok(SseEvent::Daemon(json_str)) => {
                            let msg = format!("event: daemon\ndata: {json_str}\n\n");
                            if stream.write_all(msg.as_bytes()).await.is_err() { break; }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            if let Ok(v) = query_v3_state(&st).await
                                && let SseEvent::State { payload, diff_key } = pack_state_event(&v)
                                && last_key != Some(diff_key)
                            {
                                if stream.write_all(format!("data: {payload}\n\n").as_bytes()).await.is_err() { break; }
                                last_key = Some(diff_key);
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = keepalive.tick() => {
                    if stream.write_all(b": keepalive\n\n").await.is_err() { break; }
                }
            }
        }
        return;
    }

    if method == "POST"
        && let Some(rpc_name) = clean_path.strip_prefix("/__td4__/rpc/")
    {
        if !has_valid_token(token_hdr.as_deref(), path) {
            write_forbidden(&mut stream, "invalid or missing X-TD4-Token").await;
            return;
        }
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
        && let Some(file_path) = safe_static_path(&st.v3_root, clean_path)
        && let Ok(mut bytes) = fs::read(&file_path)
    {
        let mut cache_ctl = "public, max-age=3600";
        if clean_path == "/linux/app.html" {
            if !has_valid_token(token_hdr.as_deref(), path) {
                write_forbidden(&mut stream, "missing session token").await;
                return;
            }
            if let Ok(html) = String::from_utf8(bytes.clone())
                && let Some(idx) = html.find("<head>")
            {
                let mut patched = String::with_capacity(html.len() + 240);
                patched.push_str(&html[..idx + 6]);
                patched.push_str(&format!(
                    "\n  <script src=\"/__td4__/shim.js?token={}\"></script>",
                    st.session_token
                ));
                let rest = &html[idx + 6..];
                if let Some(end_head) = rest.find("</head>") {
                    patched.push_str(&rest[..end_head]);
                    // Cache-bust native.css per session so WebKitCache never serves stale rules across rebuilds.
                    patched.push_str(&format!(
                        "  <link rel=\"stylesheet\" href=\"/__td4__/native.css?v={}\">\n",
                        st.session_token
                    ));
                    patched.push_str(&rest[end_head..]);
                } else {
                    patched.push_str(rest);
                }
                bytes = patched.into_bytes();
                cache_ctl = "no-store";
            }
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

/// Persistent real-time `IpcRequest::Subscribe` push listener with backoff & burst coalescing.
async fn run_daemon_subscriber(st: Arc<BridgeState>, mut shutdown: watch::Receiver<bool>) {
    let mut was_offline = false;
    let mut logged_err = false;
    let mut state_dirty = false;
    let mut coalesce_tick = tokio::time::interval(Duration::from_millis(25));
    coalesce_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if *shutdown.borrow() {
            break;
        }
        let Ok(mut stream) = connect_async(&st.sock).await else {
            if !was_offline {
                was_offline = true;
                let _ = st
                    .events_tx
                    .send(SseEvent::Daemon(r#"{"online":false}"#.into()));
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
            }
        };
        if let Err(e) = write_framed(&mut stream, &IpcRequest::Subscribe).await {
            if !logged_err {
                eprintln!("[twindesk-ui] IPC Subscribe send failed: {e}");
                logged_err = true;
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
            }
        }
        if let Err(e) = read_framed::<_, IpcResponse>(&mut stream).await {
            if !logged_err {
                eprintln!("[twindesk-ui] IPC Subscribe ack failed: {e}");
                logged_err = true;
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
            }
        }
        logged_err = false;
        if was_offline {
            was_offline = false;
            let _ = st
                .events_tx
                .send(SseEvent::Daemon(r#"{"online":true}"#.into()));
            state_dirty = true;
        }

        loop {
            tokio::select! {
                _ = shutdown.changed() => return,
                _ = coalesce_tick.tick(), if state_dirty => {
                    state_dirty = false;
                    if let Ok(v) = query_v3_state(&st).await {
                        let _ = st.events_tx.send(pack_state_event(&v));
                    }
                }
                res = read_framed::<_, DaemonPushEvent>(&mut stream) => {
                    match res {
                        Ok(DaemonPushEvent::HubEvent(ev)) => {
                            let _ = st.events_tx.send(SseEvent::Hub(ev.json));
                        }
                        Ok(DaemonPushEvent::StateChanged) => {
                            state_dirty = true;
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    }
}

/// Spawns the in-process authenticated UI adapter on a dedicated lightweight Tokio thread.
pub fn spawn_in_process(
    sock: PathBuf,
    v3_root: PathBuf,
    bind: SocketAddr,
    fallback_ephemeral: bool,
) -> Result<InProcessBridge, String> {
    if !v3_root.join("linux/app.html").is_file() {
        return Err(format!(
            "UI root {} does not contain linux/app.html",
            v3_root.display()
        ));
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(SocketAddr, String), String>>();

    let handle = std::thread::Builder::new()
        .name("td4-ui-bridge".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("tokio runtime: {e}")));
                    return;
                }
            };
            rt.block_on(async move {
                let listener = match TcpListener::bind(bind).await {
                    Ok(l) => l,
                    Err(_) if fallback_ephemeral => {
                        match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await {
                            Ok(l) => l,
                            Err(e) => {
                                let _ = ready_tx.send(Err(format!("bind ephemeral: {e}")));
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("bind {bind}: {e}")));
                        return;
                    }
                };
                let actual_addr = match listener.local_addr() {
                    Ok(a) => a,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("local_addr: {e}")));
                        return;
                    }
                };

                let initial_prefs = match rpc(&sock, &IpcRequest::GetSnapshot).await {
                    Ok(IpcResponse::Snapshot(snap)) => {
                        serde_json::from_str::<UiPrefs>(&snap.ui_prefs_json).unwrap_or_default()
                    }
                    _ => UiPrefs::default(),
                };
                let token = generate_session_token();
                let expected_host = format!("127.0.0.1:{}", actual_addr.port());
                let expected_origin = format!("http://{expected_host}");
                let (events_tx, _) = broadcast::channel(512);
                let state = Arc::new(BridgeState {
                    sock,
                    v3_root,
                    session_token: token.clone(),
                    expected_host,
                    expected_origin,
                    prefs: Mutex::new(initial_prefs),
                    parity: Mutex::new(ParityTracker::default()),
                    events_tx,
                });

                let sub_task = tokio::spawn(run_daemon_subscriber(
                    Arc::clone(&state),
                    shutdown_rx.clone(),
                ));

                let _ = ready_tx.send(Ok((actual_addr, token)));

                let mut stop = shutdown_rx;
                loop {
                    tokio::select! {
                        _ = stop.changed() => break,
                        accepted = listener.accept() => {
                            if let Ok((stream, _)) = accepted {
                                let st = Arc::clone(&state);
                                tokio::spawn(handle_http_conn(stream, st));
                            }
                        }
                    }
                }
                sub_task.abort();
            });
        })
        .map_err(|e| format!("spawn bridge thread: {e}"))?;

    let (addr, token) = ready_rx
        .recv()
        .map_err(|_| "in-process bridge exited before ready".to_string())??;
    let base_url = format!("http://127.0.0.1:{}", addr.port());
    let url = format!("{base_url}/linux/app.html?token={token}");
    Ok(InProcessBridge {
        url,
        base_url,
        token,
        shutdown_tx,
        thread: Some(handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthenticated_rpc_is_blocked_with_403_csrf_protection() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let token = generate_session_token();
            let expected_host = format!("127.0.0.1:{}", addr.port());
            let expected_origin = format!("http://{expected_host}");
            let (events_tx, _) = broadcast::channel(8);
            let st = Arc::new(BridgeState {
                sock: PathBuf::from("/tmp/nonexistent-td4-test.sock"),
                v3_root: PathBuf::from("/tmp"),
                session_token: token.clone(),
                expected_host: expected_host.clone(),
                expected_origin,
                prefs: Mutex::new(UiPrefs::default()),
                parity: Mutex::new(ParityTracker::default()),
                events_tx,
            });
            let st_srv = Arc::clone(&st);
            let srv = tokio::spawn(async move {
                for _ in 0..2 {
                    if let Ok((s, _)) = listener.accept().await {
                        handle_http_conn(s, Arc::clone(&st_srv)).await;
                    }
                }
            });

            // 1. Missing X-TD4-Token -> 403 Forbidden
            let mut c1 = TcpStream::connect(addr).await.unwrap();
            let req1 = format!(
                "POST /__td4__/rpc/quit HTTP/1.1\r\nHost: {expected_host}\r\nContent-Length: 2\r\n\r\n[]"
            );
            c1.write_all(req1.as_bytes()).await.unwrap();
            let mut resp1 = Vec::new();
            c1.read_to_end(&mut resp1).await.unwrap();
            let resp1_s = String::from_utf8_lossy(&resp1);
            assert!(
                resp1_s.starts_with("HTTP/1.1 403 Forbidden"),
                "expected 403 without token, got: {resp1_s}"
            );

            // 2. Evil cross-origin header even with token -> 403 Forbidden
            let mut c2 = TcpStream::connect(addr).await.unwrap();
            let req2 = format!(
                "POST /__td4__/rpc/quit HTTP/1.1\r\nHost: {expected_host}\r\nOrigin: https://evil.example\r\nX-TD4-Token: {token}\r\nContent-Length: 2\r\n\r\n[]"
            );
            c2.write_all(req2.as_bytes()).await.unwrap();
            let mut resp2 = Vec::new();
            c2.read_to_end(&mut resp2).await.unwrap();
            let resp2_s = String::from_utf8_lossy(&resp2);
            assert!(
                resp2_s.starts_with("HTTP/1.1 403 Forbidden"),
                "expected 403 on cross-origin, got: {resp2_s}"
            );

            srv.await.unwrap();
        });
    }
}
