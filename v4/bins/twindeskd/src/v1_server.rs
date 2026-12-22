// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! TwinDesk v3-compatible WSS/TLS v1 host server (TCP `47800`) inside `twindeskd`.
//! Enables real Android/iOS TwinDesk smartphones and v3 desktop peers to QR-pair, SAS-pair,
//! reconnect, sync 2-way clipboard, forward notifications, and transfer SHA-256 verified files.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ring::digest::{Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tracing::{debug, info, warn};
use twindesk_core::ipc::{NotifItem, PendingPairInfo, PhoneInfo};
use twindesk_core::paired::now_unix_ms;
use twindesk_net::discovery::wire_os_name;
use twindesk_net::v1_wss::{ServerConfig, TlsStream, WsStream, b64_decode, b64_encode, tls_server_config};
use twindesk_proto::sas::{commit_of, hex_encode, sas_code};

use crate::DaemonState;

const MAX_RECENT_NOTIFS: usize = 50;
const MAX_CLIP_IMG_BYTES: usize = 10 * 1024 * 1024;
const FILE_CHUNK_RAW: usize = 64 * 1024;
const MAX_RX_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MIN_FREE_DISK_BYTES: u64 = 128 * 1024 * 1024;
const MAX_UNAUTH_CONNS: usize = 32;

struct SlidingLimiter {
    window: Duration,
    max_hits: usize,
    hits: std::sync::Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl SlidingLimiter {
    fn new(window: Duration, max_hits: usize) -> Self {
        Self {
            window,
            max_hits,
            hits: std::sync::Mutex::new(HashMap::new()),
        }
    }

    fn allow(&self, ip: IpAddr, now: Instant) -> bool {
        let Ok(mut map) = self.hits.lock() else {
            return false;
        };
        if map.len() > 256 {
            map.retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) < self.window));
        }
        let q = map.entry(ip).or_default();
        while q.front().is_some_and(|t| now.duration_since(*t) >= self.window) {
            q.pop_front();
        }
        if q.len() >= self.max_hits {
            return false;
        }
        q.push_back(now);
        true
    }
}

fn check_file_offer_limits(offered_size: u64, free_bytes: Option<u64>) -> Result<(), &'static str> {
    if offered_size > MAX_RX_FILE_BYTES {
        return Err("file_too_large");
    }
    if let Some(free) = free_bytes
        && free < offered_size.saturating_add(MIN_FREE_DISK_BYTES)
    {
        return Err("insufficient_disk_space");
    }
    Ok(())
}

struct UnauthGuard(Arc<AtomicUsize>);
impl Drop for UnauthGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct PhoneFileSendReq {
    pub path: PathBuf,
    pub reply: oneshot::Sender<Result<(u64, String), String>>,
}

struct InFlightClipImage {
    parts_total: usize,
    parts: Vec<Option<Vec<u8>>>,
    received: usize,
    total_bytes: usize,
}

struct OutgoingPhoneFile {
    path: PathBuf,
    reply: Option<oneshot::Sender<Result<(u64, String), String>>>,
}

fn random_hex(bytes: usize) -> String {
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; bytes];
    rng.fill(&mut buf).expect("CSPRNG");
    hex_encode(&buf)
}

fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sanitize_filename(name: &str) -> String {
    let base = std::path::Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("received.bin");
    let clean: String = base
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '\0' {
                '_'
            } else {
                c
            }
        })
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        "received.bin".into()
    } else {
        clean
    }
}

struct InFlightFile {
    name: String,
    part_path: PathBuf,
    final_path: PathBuf,
    file: File,
    hasher: Context,
    expected_seq: u64,
    batch: Option<String>,
}

struct BatchTrack {
    total: usize,
    done: usize,
    all_ok: bool,
}

pub async fn run_v1_wss_server(
    listener: TcpListener,
    state: Arc<DaemonState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let tls_cfg = match tls_server_config(&state.identity) {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "failed building TLS config for v1 WSS server");
            return;
        }
    };

    let accept_limiter = Arc::new(SlidingLimiter::new(Duration::from_secs(10), 30));
    let pair_limiter = Arc::new(SlidingLimiter::new(Duration::from_secs(60), 5));
    let unauth_count = Arc::new(AtomicUsize::new(0));

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((tcp, peer_addr)) => {
                        if !accept_limiter.allow(peer_addr.ip(), Instant::now()) {
                            debug!(peer = %peer_addr, "v1 WSS connection rate-limited");
                            continue;
                        }
                        if unauth_count.fetch_add(1, Ordering::Relaxed) >= MAX_UNAUTH_CONNS {
                            unauth_count.fetch_sub(1, Ordering::Relaxed);
                            debug!(peer = %peer_addr, "v1 WSS unauthenticated connection cap reached");
                            continue;
                        }
                        let st = Arc::clone(&state);
                        let cfg = Arc::clone(&tls_cfg);
                        let plim = Arc::clone(&pair_limiter);
                        let guard = UnauthGuard(Arc::clone(&unauth_count));
                        tokio::spawn(async move {
                            if let Err(e) = handle_v1_client(tcp, peer_addr, cfg, st, plim, guard).await {
                                if e == "EOF during TLS handshake" {
                                    debug!(peer = %peer_addr, "v1 TCP reachability probe closed");
                                } else {
                                    info!(peer = %peer_addr, reason = %e, "v1 WSS client ended");
                                }
                            }
                        });
                    }
                    Err(e) => warn!(error = %e, "v1 WSS accept error"),
                }
            }
        }
    }
}

async fn handle_v1_client(
    tcp: TcpStream,
    peer_addr: SocketAddr,
    tls_cfg: Arc<ServerConfig>,
    state: Arc<DaemonState>,
    pair_limiter: Arc<SlidingLimiter>,
    unauth_guard: UnauthGuard,
) -> Result<(), String> {
    let tls = tokio::time::timeout(Duration::from_secs(10), TlsStream::accept(tcp, tls_cfg))
        .await
        .map_err(|_| "TLS handshake timed out".to_string())??;
    let mut ws = tokio::time::timeout(Duration::from_secs(10), WsStream::accept(tls))
        .await
        .map_err(|_| "WS upgrade timed out".to_string())??;

    // Phase 1: Pairing OR direct Hello (supports pair.ok -> hello on the exact same socket!).
    let hello_msg = loop {
        let Some(raw) = tokio::time::timeout(Duration::from_secs(70), ws.recv_text())
            .await
            .map_err(|_| "unauthenticated timeout".to_string())??
        else {
            return Ok(());
        };
        ws.flush_pending().await?;
        let msg: Value = serde_json::from_str(&raw).map_err(|e| format!("bad JSON: {e}"))?;
        let t = msg["t"].as_str().unwrap_or("");
        match t {
            "pair.start" => {
                if !pair_limiter.allow(peer_addr.ip(), Instant::now()) {
                    let _ = ws
                        .send_json(&json!({"t": "error", "code": "rate_limited", "message": "too many pairing attempts"}))
                        .await;
                    return Err("pair.start rate limited".into());
                }
                handle_v1_pairing(&mut ws, peer_addr, &msg, &state).await?;
            }
            "hello" => break msg,
            "ping" => {
                ws.send_json(&json!({"t": "pong", "ts": msg["ts"]})).await?;
            }
            "bye" => return Ok(()),
            _ => {
                let _ = ws
                    .send_json(&json!({"t": "error", "code": "bad_message", "message": "expected pair.start or hello"}))
                    .await;
                return Err(format!("unexpected pre-auth message {t}"));
            }
        }
    };

    if hello_msg["v"].as_u64() != Some(1) {
        let _ = ws
            .send_json(&json!({"t": "error", "code": "version_mismatch", "message": "unsupported protocol version"}))
            .await;
        return Err("hello version_mismatch".into());
    }
    let is_rc = hello_msg["rc"].as_u64() == Some(1);
    if !is_rc
        && hello_msg
            .get("resume")
            .and_then(Value::as_str)
            .is_some_and(|r| !r.is_empty())
    {
        let _ = ws
            .send_json(&json!({"t": "error", "code": "bad_message", "message": "resume not active"}))
            .await;
        return Err("unsupported socket resume".into());
    }

    // Phase 2: Verify token & send `welcome`.
    let client_id = hello_msg["id"]
        .as_str()
        .ok_or("missing hello.id")?
        .to_string();
    let client_name = hello_msg["name"]
        .as_str()
        .unwrap_or("TwinDesk Device")
        .to_string();
    let client_os = hello_msg["os"].as_str().unwrap_or("linux").to_string();
    let token = hello_msg["token"].as_str().unwrap_or("");

    let verified = state
        .paired
        .write()
        .await
        .verify_token(&client_id, token, &peer_addr.ip().to_string());
    if verified.is_none() {
        let _ = ws
            .send_json(&json!({"t": "error", "code": "bad_token", "message": "unrecognized pairing token"}))
            .await;
        return Err(format!("bad_token from {client_id}"));
    }

    let is_phone = matches!(client_os.as_str(), "android" | "ios");
    let resume_key = random_hex(16);
    let lan_port = state.v1_wss_addr.port();
    let live_lan: Vec<String> = twindesk_os::lan_ipv4_strings()
        .into_iter()
        .filter(|ip| !ip.starts_with("100."))
        .collect();

    ws.send_json(&json!({
        "t": "welcome",
        "v": 1,
        "macId": state.config.device_id,
        "macName": state.config.device_name,
        "os": wire_os_name(),
        "resume": resume_key,
        "lan": live_lan,
        "lanPort": lan_port,
        "rc": 1,
    }))
    .await?;

    info!(
        id = %client_id,
        name = %client_name,
        os = %client_os,
        addr = %peer_addr,
        "v1 WSS peer authenticated"
    );
    drop(unauth_guard);

    let session_gen = state.phone_session_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    if is_phone {
        if let Some(old) = state.phone_cancel.lock().await.replace(cancel_tx) {
            let _ = old.send(());
        }
        *state.hub_state_json.write().await = None;
        *state.call_state_json.write().await = None;
        *state.phone_apps_json.write().await = None;
        *state.phone.write().await = Some(PhoneInfo {
            id: client_id.clone(),
            name: client_name.clone(),
            os: client_os.clone(),
            model: client_name.clone(),
            maker: String::new(),
            battery: None,
            charging: false,
            connected: true,
            colors: Vec::new(),
            has_wallpaper: false,
            wallpaper: None,
        });
        state.notify_state_changed();
    } else {
        drop(cancel_tx);
    }

    // Enable 2-way clipboard, notifications, file sync, and PhoneHub immediately.
    ws.send_json(&json!({
        "t": "pair.sync",
        "all": {
            "clipboard": { "out": true, "in": true },
            "notifs": { "out": true, "in": true },
            "files": { "out": true, "in": true }
        }
    }))
    .await?;
    ws.send_json(&json!({"t": "clip.policy", "accept": true, "images": true, "queue": true}))
        .await?;
    ws.send_json(&json!({"t": "notif.policy", "accept": true, "rich": false}))
        .await?;
    if is_phone {
        ws.send_json(&json!({
            "t": "hub.policy",
            "calls": true,
            "messages": true,
            "media": true,
            "files": true,
            "bt": false
        }))
        .await?;
        ws.send_json(&json!({"t": "phone.apps.list"})).await?;
    }
    send_host_dev_state(&mut ws).await?;

    // Phase 3: Biased cancel-safe v1 session loop (Quiet Links, live last_rx, non-blocking I/O,
    // 2-way PNG clipboard, Host->Phone file send, full PhoneHub).
    let mut clip_rx = state.clip_broadcast.subscribe();
    let mut clip_png_rx = state.clip_png_broadcast.subscribe();
    let mut phone_tx_rx = state.phone_json_tx.subscribe();
    let mut file_send_rx = if is_phone {
        Some(state.phone_file_rx.lock().await)
    } else {
        None
    };
    let mut ping_tick = tokio::time::interval(Duration::from_secs(1));
    ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_rx = Instant::now();
    let mut last_ping_sent = Instant::now();
    let mut peer_idle = false;
    let mut in_flight: HashMap<String, InFlightFile> = HashMap::new();
    let mut in_flight_imgs: HashMap<String, InFlightClipImage> = HashMap::new();
    let mut out_files: HashMap<String, OutgoingPhoneFile> = HashMap::new();
    let mut batches: HashMap<String, BatchTrack> = HashMap::new();
    let recv_dir = state.paths.cache_dir.join("received");
    let _ = fs::create_dir_all(&recv_dir);

    let result = loop {
        tokio::select! {
            biased;
            _ = &mut cancel_rx, if is_phone => {
                let _ = ws.send_json(&json!({"t": "bye"})).await;
                break Ok(());
            }
            frame = ws.recv_text() => {
                let raw = match frame {
                    Ok(Some(s)) => s,
                    Ok(None) => break Ok(()),
                    Err(e) => break Err(e),
                };
                last_rx = Instant::now();
                let _ = ws.flush_pending().await;
                let Ok(msg) = serde_json::from_str::<Value>(&raw) else { continue };
                match msg["t"].as_str().unwrap_or("") {
                    "ping" => {
                        let _ = ws.send_json(&json!({"t": "pong", "ts": msg["ts"]})).await;
                    }
                    "idle" => {
                        peer_idle = msg["on"].as_bool().unwrap_or(false);
                        debug!(peer = %client_id, idle = peer_idle, "v1 peer quiet-link mode changed");
                    }
                    "pong" | "clip.policy" | "notif.policy" | "pair.sync" => {}
                    "bye" => break Ok(()),
                    "phone.info" => {
                        if let Some(ref mut p) = *state.phone.write().await {
                            if let Some(m) = msg["model"].as_str() {
                                p.model = m.to_string();
                            }
                            if let Some(mk) = msg["maker"].as_str() {
                                p.maker = mk.to_string();
                            }
                            if let Some(b) = msg["battery"].as_u64() {
                                p.battery = Some(b.min(100) as u8);
                            }
                            if let Some(c) = msg["charging"].as_bool() {
                                p.charging = c;
                            }
                            if let Some(cols) = msg["colors"].as_array() {
                                p.colors = cols
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .take(4)
                                    .map(str::to_string)
                                    .collect();
                            }
                            if let Some(w) = msg["wallpaper"].as_str()
                                && w.starts_with("data:image/")
                                && w.len() <= 2 * 1024 * 1024
                            {
                                p.has_wallpaper = true;
                                p.wallpaper = Some(w.to_string());
                            }
                        }
                        state.notify_state_changed();
                    }
                    "hub.state" => {
                        *state.hub_state_json.write().await = Some(raw);
                        state.notify_state_changed();
                    }
                    "call.state" => {
                        *state.call_state_json.write().await = Some(raw.clone());
                        state.push_hub_event(raw).await;
                        state.notify_state_changed();
                    }
                    "phone.apps" => {
                        *state.phone_apps_json.write().await = Some(raw.clone());
                        state.push_hub_event(raw).await;
                        state.notify_state_changed();
                    }
                    "notif.gone" => {
                        if let Some(nid) = msg["id"].as_str() {
                            state.notifs.write().await.retain(|n| n.id != nid);
                            state.notify_state_changed();
                        }
                    }
                    "call.done" | "call.log" | "contacts" | "sms.threads" | "sms.thread"
                    | "sms.part" | "sms.sent" | "sms.new" | "media.list" | "media.thumb"
                    | "media.view" | "media.delete" | "media.albums" | "media.index"
                    | "media.has" | "media.backup" | "media.changed" | "fs.list" | "fs.done"
                    | "hub.set" | "hub.bt" | "adb.state" | "phone.media" => {
                        state.push_hub_event(raw).await;
                    }
                    "dev.state" => {
                        if msg["ask"].as_bool() == Some(true) {
                            let _ = send_host_dev_state(&mut ws).await;
                        }
                    }
                    "clip" => {
                        if let Some(text) = msg["text"].as_str()
                            && state.clipboard.write().await.accept_text(text.to_string())
                        {
                            info!(peer = %client_id, bytes = text.len(), "v1 clipboard received");
                            state.notify_state_changed();
                            #[cfg(target_os = "linux")]
                            twindesk_os::linux_wayland::spawn_wayland_clipboard_writer(text.to_string());
                        }
                    }
                    "clip.request" => {
                        if let Some(text) = state.clipboard.read().await.current_text().map(str::to_string) {
                            let _ = ws.send_json(&json!({"t": "clip", "text": text})).await;
                        }
                    }
                    "clip.queue" => {
                        if let Some(items) = msg["items"].as_array() {
                            let mut latest = None;
                            for item in items.iter().take(30) {
                                if let Some(text) = item["text"].as_str()
                                    && state.clipboard.write().await.accept_text(text.to_string())
                                {
                                    latest = Some(text.to_string());
                                }
                            }
                            if latest.is_some() {
                                state.notify_state_changed();
                            }
                            #[cfg(target_os = "linux")]
                            if let Some(txt) = latest {
                                twindesk_os::linux_wayland::spawn_wayland_clipboard_writer(txt);
                            }
                            #[cfg(not(target_os = "linux"))]
                            let _ = latest;
                        }
                    }
                    "clip.image" => {
                        if let Some(id) = msg["id"].as_str() {
                            if let Some(inline_png) = msg["png"].as_str()
                                && let Some(bytes) = b64_decode(inline_png)
                                && state.clipboard.write().await.accept_png(bytes.clone())
                            {
                                info!(peer = %client_id, bytes = bytes.len(), "v1 inline PNG clipboard received");
                                state.notify_state_changed();
                                #[cfg(target_os = "linux")]
                                twindesk_os::linux_wayland::spawn_wayland_clipboard_png_writer(bytes);
                            } else {
                                let parts_total = msg["parts"].as_u64().unwrap_or(0) as usize;
                                let bytes_hint = msg["bytes"].as_u64().unwrap_or(0) as usize;
                                if (1..=64).contains(&parts_total) && bytes_hint <= MAX_CLIP_IMG_BYTES {
                                    in_flight_imgs.insert(
                                        id.to_string(),
                                        InFlightClipImage {
                                            parts_total,
                                            parts: vec![None; parts_total],
                                            received: 0,
                                            total_bytes: 0,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    "clip.image.part" => {
                        if let (Some(id), Some(idx), Some(b64)) = (
                            msg["id"].as_str(),
                            msg["i"].as_u64().map(|v| v as usize),
                            msg["data"].as_str(),
                        ) && let Some(decoded) = b64_decode(b64)
                        {
                            let finished = if let Some(img) = in_flight_imgs.get_mut(id)
                                && idx < img.parts_total
                                && img.parts[idx].is_none()
                                && img.total_bytes + decoded.len() <= MAX_CLIP_IMG_BYTES
                            {
                                img.total_bytes += decoded.len();
                                img.parts[idx] = Some(decoded);
                                img.received += 1;
                                img.received == img.parts_total
                            } else {
                                false
                            };
                            if finished && let Some(img) = in_flight_imgs.remove(id) {
                                let mut full = Vec::with_capacity(img.total_bytes);
                                for part in img.parts.into_iter().flatten() {
                                    full.extend_from_slice(&part);
                                }
                                if state.clipboard.write().await.accept_png(full.clone()) {
                                    info!(peer = %client_id, bytes = full.len(), "v1 chunked PNG clipboard received");
                                    state.notify_state_changed();
                                    #[cfg(target_os = "linux")]
                                    twindesk_os::linux_wayland::spawn_wayland_clipboard_png_writer(full);
                                }
                            }
                        }
                    }
                    "file.accept" => {
                        if let Some(fid) = msg["id"].as_str()
                            && let Some(out) = out_files.get_mut(fid)
                        {
                            match tokio::fs::read(&out.path).await {
                                Ok(bytes) => {
                                    let mut hasher = Context::new(&SHA256);
                                    hasher.update(&bytes);
                                    let sha = hex_encode(hasher.finish().as_ref());
                                    for (seq, chunk) in bytes.chunks(FILE_CHUNK_RAW).enumerate() {
                                        let _ = ws
                                            .send_json(&json!({
                                                "t": "file.chunk",
                                                "id": fid,
                                                "seq": seq,
                                                "data": b64_encode(chunk)
                                            }))
                                            .await;
                                    }
                                    let _ = ws
                                        .send_json(&json!({"t": "file.end", "id": fid, "sha256": sha}))
                                        .await;
                                    if let Some(reply) = out.reply.take() {
                                        let _ = reply.send(Ok((bytes.len() as u64, sha)));
                                    }
                                }
                                Err(e) => {
                                    let _ = ws
                                        .send_json(&json!({"t": "file.cancel", "id": fid}))
                                        .await;
                                    if let Some(reply) = out.reply.take() {
                                        let _ = reply.send(Err(format!("read file: {e}")));
                                    }
                                }
                            }
                        }
                    }
                    "file.refuse" => {
                        if let Some(fid) = msg["id"].as_str()
                            && let Some(mut out) = out_files.remove(fid)
                            && let Some(reply) = out.reply.take()
                        {
                            let why = msg["why"].as_str().unwrap_or("refused").to_string();
                            let _ = reply.send(Err(format!("phone refused file: {why}")));
                        }
                    }
                    "file.done" => {
                        if let Some(fid) = msg["id"].as_str() {
                            out_files.remove(fid);
                        }
                    }
                    "notif" => {
                        let item = NotifItem {
                            id: msg["id"].as_str().unwrap_or("").to_string(),
                            app: msg["app"].as_str().unwrap_or("phone").to_string(),
                            app_name: msg["appName"].as_str().unwrap_or(&client_name).to_string(),
                            title: msg["title"].as_str().unwrap_or("").to_string(),
                            body: msg["body"].as_str().unwrap_or("").to_string(),
                            at_ms: msg["at"].as_u64().unwrap_or_else(now_unix_ms),
                        };
                        let summary = if item.title.is_empty() {
                            item.app_name.clone()
                        } else {
                            format!("{} — {}", item.app_name, item.title)
                        };
                        let body = item.body.clone();
                        {
                            let mut list = state.notifs.write().await;
                            list.insert(0, item);
                            if list.len() > MAX_RECENT_NOTIFS {
                                list.truncate(MAX_RECENT_NOTIFS);
                            }
                        }
                        state.notify_state_changed();
                        #[cfg(target_os = "linux")]
                        tokio::spawn(async move {
                            let _ = twindesk_os::linux_dbus::send_notification("TwinDesk", &summary, &body).await;
                        });
                        #[cfg(not(target_os = "linux"))]
                        let _ = (summary, body);
                    }
                    "file.offer" => {
                        if let Some(fid) = msg["id"].as_str() {
                            let offered_size = msg["size"].as_u64().unwrap_or(0);
                            let free = twindesk_os::available_disk_bytes(&recv_dir);
                            if let Err(why) = check_file_offer_limits(offered_size, free) {
                                warn!(peer = %client_id, size = offered_size, ?free, reason = why, "refusing incoming file.offer");
                                let _ = ws.send_json(&json!({"t": "file.refuse", "id": fid, "why": why})).await;
                                continue;
                            }
                            let safe = sanitize_filename(msg["name"].as_str().unwrap_or("file.bin"));
                            let final_path = recv_dir.join(&safe);
                            if final_path.parent() != Some(recv_dir.as_path()) {
                                let _ = ws.send_json(&json!({"t": "file.refuse", "id": fid, "why": "invalid_name"})).await;
                                continue;
                            }
                            let part_path = recv_dir.join(format!(".{safe}.{fid}.part"));
                            let batch = msg["batch"].as_str().map(str::to_string);
                            let count = msg["count"].as_u64().unwrap_or(1).max(1) as usize;
                            if let Some(ref b) = batch {
                                batches.entry(b.clone()).or_insert(BatchTrack {
                                    total: count,
                                    done: 0,
                                    all_ok: true,
                                });
                            }
                            match File::create(&part_path) {
                                Ok(file) => {
                                    in_flight.insert(
                                        fid.to_string(),
                                        InFlightFile {
                                            name: safe,
                                            part_path,
                                            final_path,
                                            file,
                                            hasher: Context::new(&SHA256),
                                            expected_seq: 0,
                                            batch,
                                        },
                                    );
                                    let _ = ws.send_json(&json!({"t": "file.accept", "id": fid})).await;
                                }
                                Err(e) => {
                                    let _ = ws.send_json(&json!({"t": "file.refuse", "id": fid, "why": e.to_string()})).await;
                                }
                            }
                        }
                    }
                    "file.chunk" => {
                        if let (Some(fid), Some(b64)) = (msg["id"].as_str(), msg["data"].as_str())
                            && let Some(entry) = in_flight.get_mut(fid)
                            && let Some(raw_bytes) = b64_decode(b64)
                        {
                            let seq = msg["seq"].as_u64().unwrap_or(entry.expected_seq);
                            if seq == entry.expected_seq && entry.file.write_all(&raw_bytes).is_ok() {
                                entry.hasher.update(&raw_bytes);
                                entry.expected_seq += 1;
                            }
                        }
                    }
                    "file.end" => {
                        if let Some(fid) = msg["id"].as_str()
                            && let Some(mut entry) = in_flight.remove(fid)
                        {
                            let _ = entry.file.flush();
                            drop(entry.file);
                            let actual = hex_encode(entry.hasher.finish().as_ref());
                            let expected = msg["sha256"].as_str().unwrap_or("");
                            let sha_ok = expected.is_empty() || expected.eq_ignore_ascii_case(&actual);
                            let file_ok = sha_ok && fs::rename(&entry.part_path, &entry.final_path).is_ok();
                            if file_ok {
                                state.received_files.fetch_add(1, Ordering::Relaxed);
                                state.notify_state_changed();
                                info!(peer = %client_id, file = %entry.name, "v1 file received and verified");
                                let _ = ws
                                    .send_json(&json!({
                                        "t": "file.done",
                                        "id": fid,
                                        "ok": true,
                                        "path": entry.final_path.display().to_string()
                                    }))
                                    .await;
                            } else {
                                let _ = fs::remove_file(&entry.part_path);
                                let _ = ws
                                    .send_json(&json!({"t": "file.done", "id": fid, "ok": false, "error": "sha256_mismatch"}))
                                    .await;
                            }
                            if let Some(batch) = entry.batch
                                && let Some(tr) = batches.get_mut(&batch)
                            {
                                tr.done += 1;
                                tr.all_ok &= file_ok;
                                if tr.done >= tr.total {
                                    let done_count = tr.done;
                                    let all_ok = tr.all_ok;
                                    batches.remove(&batch);
                                    let _ = ws
                                        .send_json(&json!({
                                            "t": "files.done",
                                            "batch": batch,
                                            "ok": all_ok,
                                            "where": recv_dir.display().to_string(),
                                            "files": done_count
                                        }))
                                        .await;
                                }
                            }
                        }
                    }
                    "file.cancel" => {
                        if let Some(fid) = msg["id"].as_str()
                            && let Some(entry) = in_flight.remove(fid)
                        {
                            drop(entry.file);
                            let _ = fs::remove_file(&entry.part_path);
                        }
                    }
                    _ => {}
                }
            }
            raw_out = phone_tx_rx.recv(), if is_phone => {
                if let Ok(payload) = raw_out
                    && let Err(e) = ws.send_text(&payload).await
                {
                    break Err(e);
                }
            }
            clip = clip_rx.recv() => {
                if let Ok(text) = clip
                    && let Err(e) = ws.send_json(&json!({"t": "clip", "text": text})).await
                {
                    break Err(e);
                }
            }
            png = clip_png_rx.recv() => {
                if let Ok(bytes) = png
                    && !bytes.is_empty()
                    && bytes.len() <= MAX_CLIP_IMG_BYTES
                {
                    let img_id = random_hex(8);
                    let chunks: Vec<&[u8]> = bytes.chunks(FILE_CHUNK_RAW).collect();
                    if ws
                        .send_json(&json!({
                            "t": "clip.image",
                            "id": img_id,
                            "parts": chunks.len(),
                            "bytes": bytes.len(),
                            "mime": "image/png"
                        }))
                        .await
                        .is_err()
                    {
                        break Err("clip.image header send failed".into());
                    }
                    for (idx, chunk) in chunks.into_iter().enumerate() {
                        if ws
                            .send_json(&json!({
                                "t": "clip.image.part",
                                "id": img_id,
                                "i": idx,
                                "data": b64_encode(chunk)
                            }))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            send_req = async {
                match file_send_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Some(req) = send_req {
                    match tokio::fs::metadata(&req.path).await {
                        Ok(meta) => {
                            let fid = random_hex(8);
                            let name = req.path.file_name().and_then(|s| s.to_str()).unwrap_or("file.bin").to_string();
                            let batch = random_hex(8);
                            let size = meta.len();
                            out_files.insert(fid.clone(), OutgoingPhoneFile { path: req.path, reply: Some(req.reply) });
                            let _ = ws.send_json(&json!({
                                "t": "file.offer",
                                "id": fid,
                                "name": name,
                                "size": size,
                                "index": 0,
                                "count": 1,
                                "drop": "send",
                                "batch": batch,
                                "rel": name,
                                "bytes": size
                            })).await;
                        }
                        Err(e) => {
                            let _ = req.reply.send(Err(format!("stat file: {e}")));
                        }
                    }
                }
            }
            _ = ping_tick.tick() => {
                let effective_rx = last_rx.max(ws.last_rx_at());
                let timeout = if peer_idle {
                    Duration::from_secs(660)
                } else {
                    Duration::from_secs(20)
                };
                if effective_rx.elapsed() > timeout {
                    break Err("v1 peer ping timeout".into());
                }
                if let Err(e) = ws.flush_pending().await {
                    break Err(e);
                }
                let ping_every = if peer_idle {
                    Duration::from_secs(300)
                } else {
                    Duration::from_secs(1)
                };
                if last_ping_sent.elapsed() >= ping_every {
                    last_ping_sent = Instant::now();
                    if let Err(e) = ws.send_json(&json!({"t": "ping", "ts": now_unix_ms()})).await {
                        break Err(e);
                    }
                }
            }
        }
    };

    // Only clear connected state if no newer session replaced us!
    if is_phone && state.phone_session_gen.load(Ordering::SeqCst) == session_gen {
        *state.hub_state_json.write().await = None;
        *state.call_state_json.write().await = None;
        *state.phone_apps_json.write().await = None;
        let mut ph = state.phone.write().await;
        if let Some(ref mut p) = *ph
            && p.id == client_id
        {
            p.connected = false;
        }
        drop(ph);
        state.notify_state_changed();
    }
    result
}

async fn send_host_dev_state(ws: &mut WsStream) -> Result<(), String> {
    ws.send_json(&json!({
        "t": "dev.state",
        "can": {
            "ring": false,
            "ringStop": false,
            "lock": false,
            "sleep": false,
            "bluetooth": false,
            "dnd": false,
            "volume": false
        },
        "ringing": false,
        "app": { "v": env!("CARGO_PKG_VERSION") },
        "asks": 1
    }))
    .await
}

async fn handle_v1_pairing(
    ws: &mut WsStream,
    peer_addr: SocketAddr,
    start_msg: &Value,
    state: &Arc<DaemonState>,
) -> Result<(), String> {
    if start_msg["v"].as_u64() != Some(1) {
        let _ = ws
            .send_json(&json!({"t": "error", "code": "version_mismatch", "message": "unsupported protocol version"}))
            .await;
        return Err("pair.start version_mismatch".into());
    }
    if state.pending_pair.read().await.is_some() {
        let _ = ws
            .send_json(&json!({"t": "error", "code": "busy", "message": "Another pairing is in progress"}))
            .await;
        return Err("pairing busy".into());
    }

    let client_id = start_msg["id"]
        .as_str()
        .ok_or("missing pair.start id")?
        .to_string();
    let client_name = start_msg["name"]
        .as_str()
        .unwrap_or("New Device")
        .to_string();
    let client_os = start_msg["os"].as_str().unwrap_or("android").to_string();
    let commit = start_msg["commit"]
        .as_str()
        .ok_or("missing pair.start commit")?
        .to_string();
    if !is_lower_hex(&commit, 64) {
        let _ = ws
            .send_json(&json!({"t": "error", "code": "bad_message", "message": "invalid commit"}))
            .await;
        return Err("invalid pair.start commit".into());
    }
    let wired = start_msg["wired"].as_str().unwrap_or("");

    let is_qr = {
        let guard = state.qr_ticket.lock().await;
        guard
            .as_ref()
            .is_some_and(|t| t.matches(wired, now_unix_ms()))
    };

    let nm = random_hex(16);
    ws.send_json(&json!({
        "t": "pair.nonce",
        "nonce": nm,
        "os": wire_os_name()
    }))
    .await?;

    let Some(reveal_raw) = tokio::time::timeout(Duration::from_secs(30), ws.recv_text())
        .await
        .map_err(|_| "pair.reveal timeout".to_string())??
    else {
        return Err("EOF awaiting pair.reveal".into());
    };
    let reveal: Value = serde_json::from_str(&reveal_raw).map_err(|e| format!("bad reveal: {e}"))?;
    if reveal["t"].as_str() != Some("pair.reveal") {
        return Err("expected pair.reveal".into());
    }
    let nw = reveal["nonce"].as_str().ok_or("missing pair.reveal nonce")?;
    if !is_lower_hex(nw, 32) || commit_of(nw).as_deref() != Some(commit.as_str()) {
        let _ = ws
            .send_json(&json!({"t": "error", "code": "bad_message", "message": "commit mismatch"}))
            .await;
        return Err("pair.reveal commit mismatch".into());
    }

    let code = sas_code(&state.identity.fingerprint, nw, &nm).ok_or("SAS compute failed")?;
    info!(id = %client_id, name = %client_name, os = %client_os, is_qr, code = %code, "pairing request awaiting confirmation");

    let (tx, mut rx) = oneshot::channel::<bool>();
    {
        *state.pending_pair.write().await = Some(PendingPairInfo {
            id: client_id.clone(),
            name: client_name.clone(),
            os: client_os.clone(),
            code: code.clone(),
            is_qr,
            client_confirmed: false,
            host_allowed: false,
        });
        *state.pair_decision_tx.lock().await = Some(tx);
    }
    state.notify_state_changed();

    let mut client_confirmed = false;
    let mut host_allowed: Option<bool> = None;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !(client_confirmed && host_allowed == Some(true)) {
        if host_allowed == Some(false) {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                clear_pending(state).await;
                let _ = ws.send_json(&json!({"t": "error", "code": "pair_timeout", "message": "pairing timed out"})).await;
                return Err("pair_timeout".into());
            }
            dec = &mut rx, if host_allowed.is_none() => {
                let allowed = dec.unwrap_or(false);
                host_allowed = Some(allowed);
                if allowed && let Some(ref mut p) = *state.pending_pair.write().await {
                    p.host_allowed = true;
                }
                state.notify_state_changed();
            }
            frame = ws.recv_text() => {
                match frame? {
                    Some(raw) => {
                        let _ = ws.flush_pending().await;
                        let v: Value = serde_json::from_str(&raw).unwrap_or_default();
                        match v["t"].as_str().unwrap_or("") {
                            "pair.confirm" => {
                                client_confirmed = true;
                                if let Some(ref mut p) = *state.pending_pair.write().await {
                                    p.client_confirmed = true;
                                }
                                state.notify_state_changed();
                            }
                            "pair.cancel" | "bye" => {
                                clear_pending(state).await;
                                return Err("client cancelled pairing".into());
                            }
                            _ => {}
                        }
                    }
                    None => {
                        clear_pending(state).await;
                        return Err("client closed during pairing".into());
                    }
                }
            }
        }
    }

    clear_pending(state).await;

    if host_allowed != Some(true) {
        let _ = ws
            .send_json(&json!({"t": "error", "code": "pair_refused", "message": "pairing refused"}))
            .await;
        return Err("pair_refused".into());
    }

    if is_qr {
        *state.qr_ticket.lock().await = None;
    }

    let token = random_hex(32);
    state
        .paired
        .write()
        .await
        .upsert_with_token(
            client_id.clone(),
            client_name.clone(),
            client_os.clone(),
            &token,
            peer_addr.ip().to_string(),
        )
        .map_err(|e| format!("save paired.json: {e}"))?;

    ws.send_json(&json!({
        "t": "pair.ok",
        "token": token,
        "macId": state.config.device_id,
        "macName": state.config.device_name,
        "os": wire_os_name(),
    }))
    .await?;

    info!(id = %client_id, name = %client_name, os = %client_os, "pairing succeeded (saved to paired.json)");
    state.notify_state_changed();
    Ok(())
}

async fn clear_pending(state: &Arc<DaemonState>) {
    *state.pending_pair.write().await = None;
    *state.pair_decision_tx.lock().await = None;
    state.notify_state_changed();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sliding_limiter_blocks_bursts_and_recovers() {
        let lim = SlidingLimiter::new(Duration::from_secs(10), 2);
        let ip: IpAddr = "203.0.113.10".parse().unwrap();
        let t0 = Instant::now();
        assert!(lim.allow(ip, t0));
        assert!(lim.allow(ip, t0 + Duration::from_secs(1)));
        assert!(!lim.allow(ip, t0 + Duration::from_secs(2)));
        assert!(lim.allow(ip, t0 + Duration::from_secs(11)));
    }

    #[test]
    fn file_offer_guard_rejects_huge_or_low_disk_files() {
        assert!(check_file_offer_limits(1024, Some(512 * 1024 * 1024)).is_ok());
        assert_eq!(
            check_file_offer_limits(MAX_RX_FILE_BYTES + 1, Some(10 * MAX_RX_FILE_BYTES)),
            Err("file_too_large")
        );
        assert_eq!(
            check_file_offer_limits(64 * 1024 * 1024, Some(100 * 1024 * 1024)),
            Err("insufficient_disk_space")
        );
    }

    #[test]
    fn sanitize_filename_blocks_path_traversal() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename(".."), "received.bin");
        assert_eq!(sanitize_filename(""), "received.bin");
        assert_eq!(sanitize_filename("photo.png"), "photo.png");
    }
}
