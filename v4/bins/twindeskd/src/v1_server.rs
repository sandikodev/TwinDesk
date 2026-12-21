// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! TwinDesk v3-compatible WSS/TLS v1 host server (TCP `47800`) inside `twindeskd`.
//! Enables real Android/iOS TwinDesk smartphones and v3 desktop peers to QR-pair, SAS-pair,
//! reconnect, sync 2-way clipboard, forward notifications, and transfer SHA-256 verified files.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use ring::digest::{Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tracing::{info, warn};
use twindesk_core::ipc::{NotifItem, PendingPairInfo, PhoneInfo};
use twindesk_core::paired::now_unix_ms;
use twindesk_net::v1_wss::{ServerConfig, TlsStream, WsStream, b64_decode, tls_server_config};
use twindesk_proto::sas::{commit_of, hex_encode, sas_code};

use crate::DaemonState;

const MAX_RECENT_NOTIFS: usize = 50;

fn random_hex(bytes: usize) -> String {
    let rng = SystemRandom::new();
    let mut buf = vec![0u8; bytes];
    rng.fill(&mut buf).expect("CSPRNG");
    hex_encode(&buf)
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

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accepted = listener.accept() => {
                match accepted {
                    Ok((tcp, peer_addr)) => {
                        let st = Arc::clone(&state);
                        let cfg = Arc::clone(&tls_cfg);
                        tokio::spawn(async move {
                            if let Err(e) = handle_v1_client(tcp, peer_addr, cfg, st).await {
                                info!(peer = %peer_addr, reason = %e, "v1 WSS client ended");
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
        let msg: Value = serde_json::from_str(&raw).map_err(|e| format!("bad JSON: {e}"))?;
        let t = msg["t"].as_str().unwrap_or("");
        match t {
            "pair.start" => {
                handle_v1_pairing(&mut ws, peer_addr, &msg, &state).await?;
                // After pair.ok, TwinDesk clients immediately send `hello` on the same socket.
            }
            "hello" => break msg,
            "ping" => {
                ws.send_json(&json!({"t": "pong", "ts": msg["ts"]})).await?;
            }
            _ => {
                let _ = ws
                    .send_json(&json!({"t": "error", "code": "bad_message", "message": "expected pair.start or hello"}))
                    .await;
                return Err(format!("unexpected pre-auth message {t}"));
            }
        }
    };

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

    ws.send_json(&json!({
        "t": "welcome",
        "v": 1,
        "macId": state.config.device_id,
        "macName": state.config.device_name,
        "os": std::env::consts::OS,
        "resume": resume_key,
        "lan": state.lan_addrs,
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

    if is_phone {
        *state.phone.write().await = Some(PhoneInfo {
            id: client_id.clone(),
            name: client_name.clone(),
            os: client_os.clone(),
            model: client_name.clone(),
            maker: String::new(),
            battery: None,
            charging: false,
            connected: true,
        });
    }

    // Enable 2-way clipboard, notifications, and file sync immediately (crucial for freshly paired phones!).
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
    ws.send_json(&json!({"t": "notif.policy", "accept": true, "rich": true}))
        .await?;
    send_host_dev_state(&mut ws).await?;

    // Phase 3: Active v1 session loop (ping/pong, phone.info, dev.state, 2-way clip, notifs, files).
    let mut clip_rx = state.clip_broadcast.subscribe();
    let mut ping_tick = tokio::time::interval(Duration::from_secs(1));
    let mut in_flight: HashMap<String, InFlightFile> = HashMap::new();
    let recv_dir = state.paths.cache_dir.join("received");
    let _ = fs::create_dir_all(&recv_dir);

    let result = loop {
        tokio::select! {
            _ = ping_tick.tick() => {
                if let Err(e) = ws.send_json(&json!({"t": "ping", "ts": now_unix_ms()})).await {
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
            frame = tokio::time::timeout(Duration::from_secs(12), ws.recv_text()) => {
                let raw = match frame {
                    Ok(Ok(Some(s))) => s,
                    Ok(Ok(None)) => break Ok(()),
                    Ok(Err(e)) => break Err(e),
                    Err(_) => break Err("v1 peer ping timeout".into()),
                };
                let Ok(msg) = serde_json::from_str::<Value>(&raw) else { continue };
                match msg["t"].as_str().unwrap_or("") {
                    "ping" => {
                        let _ = ws.send_json(&json!({"t": "pong", "ts": msg["ts"]})).await;
                    }
                    "pong" | "idle" | "clip.policy" | "notif.policy" | "pair.sync" => {}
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
                        }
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
                            #[cfg(target_os = "linux")]
                            twindesk_os::linux_wayland::spawn_wayland_clipboard_writer(text.to_string());
                        }
                    }
                    "clip.request" => {
                        if let Some(text) = state.clipboard.read().await.current_text().map(str::to_string) {
                            let _ = ws.send_json(&json!({"t": "clip", "text": text})).await;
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
                        #[cfg(target_os = "linux")]
                        {
                            let _ = twindesk_os::linux_dbus::send_notification("TwinDesk", &summary, &body).await;
                        }
                        #[cfg(not(target_os = "linux"))]
                        let _ = (summary, body);
                    }
                    "file.offer" => {
                        if let Some(fid) = msg["id"].as_str() {
                            let safe = sanitize_filename(msg["name"].as_str().unwrap_or("file.bin"));
                            let final_path = recv_dir.join(&safe);
                            let part_path = recv_dir.join(format!(".{safe}.{fid}.part"));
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
                                            batch: msg["batch"].as_str().map(str::to_string),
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
                            if sha_ok && fs::rename(&entry.part_path, &entry.final_path).is_ok() {
                                state.received_files.fetch_add(1, Ordering::Relaxed);
                                info!(peer = %client_id, file = %entry.name, "v1 file received and verified");
                                let _ = ws
                                    .send_json(&json!({
                                        "t": "file.done",
                                        "id": fid,
                                        "ok": true,
                                        "path": entry.final_path.display().to_string()
                                    }))
                                    .await;
                                if let Some(batch) = entry.batch {
                                    let _ = ws
                                        .send_json(&json!({
                                            "t": "files.done",
                                            "batch": batch,
                                            "ok": true,
                                            "where": recv_dir.display().to_string(),
                                            "files": 1
                                        }))
                                        .await;
                                }
                            } else {
                                let _ = fs::remove_file(&entry.part_path);
                                let _ = ws
                                    .send_json(&json!({"t": "file.done", "id": fid, "ok": false, "error": "sha256_mismatch"}))
                                    .await;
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
        }
    };

    if is_phone {
        let mut ph = state.phone.write().await;
        if let Some(ref mut p) = *ph
            && p.id == client_id
        {
            p.connected = false;
        }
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
        "os": std::env::consts::OS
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
    if nw.len() != 32 || commit_of(nw).as_deref() != Some(commit.as_str()) {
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
        });
        *state.pair_decision_tx.lock().await = Some(tx);
    }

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
                host_allowed = Some(dec.unwrap_or(false));
            }
            frame = ws.recv_text(), if !client_confirmed => {
                match frame? {
                    Some(raw) => {
                        let v: Value = serde_json::from_str(&raw).unwrap_or_default();
                        match v["t"].as_str().unwrap_or("") {
                            "pair.confirm" => {
                                client_confirmed = true;
                                if let Some(ref mut p) = *state.pending_pair.write().await {
                                    p.client_confirmed = true;
                                }
                            }
                            "pair.cancel" => {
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
        "os": std::env::consts::OS,
    }))
    .await?;

    info!(id = %client_id, name = %client_name, os = %client_os, "pairing succeeded (saved to paired.json)");
    Ok(())
}

async fn clear_pending(state: &Arc<DaemonState>) {
    *state.pending_pair.write().await = None;
    *state.pair_decision_tx.lock().await = None;
}
