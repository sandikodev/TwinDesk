// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-GC headless TwinDesk v4 core daemon (`twindeskd`).

mod kvm_capture;
mod v1_server;

use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc, oneshot, watch};
use tracing::{info, warn};
use twindesk_core::clipboard::ClipboardEngine;
use twindesk_core::config::Config;
use twindesk_core::ipc::{
    AdbDeviceInfo, DaemonPushEvent, DaemonSnapshot, DaemonStatus, DiscoveredPeer, DisplayRect,
    EvdevInfo, HubEvent, IpcRequest, IpcResponse, NotifItem, PairedPeerInfo, PendingPairInfo,
    PhoneInfo,
};
use twindesk_core::local_ipc::{LocalListener, LocalStream, read_framed, write_framed};
use twindesk_core::paired::{PairedStore, QrTicket, now_unix_ms};
use twindesk_core::peer_manager::{ConnectedPeer, PeerManager};
use twindesk_core::xdg::AppPaths;
use twindesk_net::discovery::{Beacon, decode_beacon, send_beacon};
use twindesk_net::identity::NodeIdentity;
use twindesk_net::quic::{
    Connection, Endpoint, Incoming, RecvStream, SendStream, bind_endpoint, dial_pinned,
    recv_control, recv_datagram, send_control, send_datagram,
};
use twindesk_net::transfer::{recv_file_stream, send_file_stream};
use twindesk_proto::PROTOCOL_V2;
use twindesk_proto::ring::AtomicMoveCoalescer;
use twindesk_proto::sas::hex_encode;
use twindesk_proto::v2::{Capabilities, ControlMsg, Datagram, OsKind, PoolStamp};

const MAX_HUB_EVENTS: usize = 512;
const MAX_HUB_BYTES: usize = 32 * 1024 * 1024;
const MAX_POLL_HUB_BYTES: usize = 2 * 1024 * 1024;

struct ActivePeerLink {
    conn: Connection,
    control_tx: Arc<Mutex<SendStream>>,
}

pub(crate) struct DaemonState {
    pub paths: AppPaths,
    pub config: Config,
    pub identity: NodeIdentity,
    pub endpoint: Endpoint,
    pub listen_addr: SocketAddr,
    pub v1_wss_addr: SocketAddr,
    pub discovery_ok: AtomicBool,
    pub discovery_error: RwLock<String>,
    pub stack_summary: String,
    pub capabilities_json: String,
    pub peers: RwLock<PeerManager>,
    links: RwLock<HashMap<String, ActivePeerLink>>,
    pub discovered: RwLock<HashMap<String, (Beacon, IpAddr, Instant)>>,
    pub displays_cache: Mutex<Option<(Instant, Vec<DisplayRect>)>>,
    pub paired: RwLock<PairedStore>,
    pub qr_ticket: Mutex<Option<QrTicket>>,
    pub pending_pair: RwLock<Option<PendingPairInfo>>,
    pub pair_decision_tx: Mutex<Option<oneshot::Sender<bool>>>,
    pub phone: RwLock<Option<PhoneInfo>>,
    pub phone_session_gen: AtomicU64,
    pub phone_cancel: Mutex<Option<oneshot::Sender<()>>>,
    pub hub_state_json: RwLock<Option<String>>,
    pub call_state_json: RwLock<Option<String>>,
    pub phone_apps_json: RwLock<Option<String>>,
    pub ui_prefs_json: RwLock<String>,
    pub hub_events: RwLock<VecDeque<HubEvent>>,
    pub hub_events_bytes: AtomicU64,
    pub hub_event_seq: AtomicU64,
    pub push_tx: broadcast::Sender<DaemonPushEvent>,
    pub phone_json_tx: broadcast::Sender<String>,
    pub phone_file_tx: mpsc::Sender<v1_server::PhoneFileSendReq>,
    pub phone_file_rx: Mutex<mpsc::Receiver<v1_server::PhoneFileSendReq>>,
    pub notifs: RwLock<Vec<NotifItem>>,
    pub clipboard: RwLock<ClipboardEngine>,
    pub clip_broadcast: broadcast::Sender<String>,
    pub clip_png_broadcast: broadcast::Sender<Vec<u8>>,
    #[cfg(target_os = "linux")]
    uinput: Option<std::sync::Mutex<twindesk_os::linux_uinput::UinputBackend>>,
    next_transfer_id: AtomicU64,
    next_clip_seq: AtomicU64,
    next_kvm_seq: AtomicU64,
    pub received_files: AtomicU64,
    rx_kvm_moves: AtomicU64,
    rx_kvm_keys: AtomicU64,
    kvm_coalescer: AtomicMoveCoalescer,
    kvm_capture_cfg: Arc<std::sync::Mutex<kvm_capture::KvmCaptureConfig>>,
    kvm_capture_enabled: Arc<AtomicBool>,
    has_quic_peer: Arc<AtomicBool>,
    kvm_capture_started: AtomicBool,
    kvm_capture_stop: Arc<AtomicBool>,
    kvm_ev_tx: mpsc::UnboundedSender<kvm_capture::KvmForwardedEvent>,
}

impl DaemonState {
    pub fn notify_state_changed(&self) {
        let _ = self.push_tx.send(DaemonPushEvent::StateChanged);
    }

    pub async fn push_hub_event(&self, json: String) {
        let seq = self.hub_event_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let bytes = json.len() as u64;
        let ev = HubEvent { seq, json };
        {
            let mut ring = self.hub_events.write().await;
            ring.push_back(ev.clone());
            let mut total = self.hub_events_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
            while ring.len() > MAX_HUB_EVENTS || total > MAX_HUB_BYTES as u64 {
                if let Some(old) = ring.pop_front() {
                    let old_len = old.json.len() as u64;
                    total = total.saturating_sub(old_len);
                    self.hub_events_bytes.store(total, Ordering::Relaxed);
                } else {
                    break;
                }
            }
        }
        let _ = self.push_tx.send(DaemonPushEvent::HubEvent(ev));
    }

    async fn build_status(&self) -> DaemonStatus {
        let pm = self.peers.read().await;
        let (clip, clip_history) = {
            let c = self.clipboard.read().await;
            (
                c.current_text().map(|s| s.chars().take(64).collect()),
                c.history().to_vec(),
            )
        };
        let mut phone = self.phone.read().await.clone();
        // Keep the up-to-2 MiB wallpaper data URI out of every periodic/event snapshot;
        // UI fetches it lazily via `IpcRequest::GetPhoneWallpaper` inside `phoneAssets()`.
        if let Some(ref mut p) = phone {
            p.wallpaper = None;
        }
        let hub_state_json = self.hub_state_json.read().await.clone();
        let call_state_json = self.call_state_json.read().await.clone();
        let phone_apps_json = self.phone_apps_json.read().await.clone();
        let lan_addrs = twindesk_os::lan_ipv4_strings();
        let discovery_ok = self.discovery_ok.load(Ordering::Relaxed);
        let discovery_error = self.discovery_error.read().await.clone();
        DaemonStatus {
            version: env!("CARGO_PKG_VERSION").into(),
            device_id: self.config.device_id.clone(),
            device_name: self.config.device_name.clone(),
            fingerprint: self.identity.fingerprint.clone(),
            listen_addr: self.listen_addr.to_string(),
            v1_wss_addr: self.v1_wss_addr.to_string(),
            lan_addrs,
            discovery_ok,
            discovery_error,
            mode: pm.mode(),
            kvm_phase: pm.kvm_phase().clone(),
            kvm_capture_enabled: self.kvm_capture_enabled.load(Ordering::Relaxed),
            peer_count: pm.peers().len()
                + usize::from(phone.as_ref().is_some_and(|p| p.connected)),
            phone,
            hub_state_json,
            call_state_json,
            phone_apps_json,
            last_clip_preview: clip,
            clip_history,
            received_files: self.received_files.load(Ordering::Relaxed),
            rx_kvm_moves: self.rx_kvm_moves.load(Ordering::Relaxed),
            rx_kvm_keys: self.rx_kvm_keys.load(Ordering::Relaxed),
            stack_summary: self.stack_summary.clone(),
            capabilities_json: self.capabilities_json.clone(),
        }
    }

    async fn list_discovered_now(&self) -> Vec<DiscoveredPeer> {
        let now = Instant::now();
        let mut map = self.discovered.write().await;
        map.retain(|_, (_, _, seen)| now.duration_since(*seen).as_secs() <= 30);
        let mut list: Vec<DiscoveredPeer> = map
            .values()
            .map(|(b, ip, seen)| DiscoveredPeer {
                device_id: b.id.clone(),
                name: b.name.clone(),
                addr: SocketAddr::new(*ip, b.port).to_string(),
                fp: b.fp.clone(),
                os: b.os.clone(),
                quic_v2: b.quic_v2,
                age_secs: now.duration_since(*seen).as_secs(),
            })
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    async fn list_displays_now() -> Vec<DisplayRect> {
        #[cfg(target_os = "linux")]
        {
            match tokio::task::spawn_blocking(|| {
                twindesk_os::linux_wayland::list_wayland_displays()
                    .or_else(|_| twindesk_os::linux_x11::list_x11_displays())
            })
            .await
            {
                Ok(Ok(list)) => list
                    .into_iter()
                    .map(|d| DisplayRect {
                        name: d.name,
                        x: d.x,
                        y: d.y,
                        width: d.width,
                        height: d.height,
                        primary: d.primary,
                    })
                    .collect(),
                _ => Vec::new(),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Vec::new()
        }
    }

    async fn list_displays_cached(&self) -> Vec<DisplayRect> {
        const TTL: Duration = Duration::from_secs(5);
        if let Some((at, ref list)) = *self.displays_cache.lock().await
            && at.elapsed() < TTL
        {
            return list.clone();
        }
        let fresh = Self::list_displays_now().await;
        *self.displays_cache.lock().await = Some((Instant::now(), fresh.clone()));
        fresh
    }

    async fn build_snapshot(&self) -> DaemonSnapshot {
        let status = self.build_status().await;
        let peers = self.peers.read().await.peers();
        let discovered = self.list_discovered_now().await;
        let displays = self.list_displays_cached().await;
        let paired = self
            .paired
            .read()
            .await
            .list()
            .into_iter()
            .map(|d| PairedPeerInfo {
                id: d.id,
                name: d.name,
                os: d.os,
                last_addr: d.last_addr,
                last_seen_ms: d.last_seen_ms,
            })
            .collect();
        let pending_pair = self.pending_pair.read().await.clone();
        let notifs = self.notifs.read().await.clone();
        let ui_prefs_json = self.ui_prefs_json.read().await.clone();
        #[cfg(target_os = "linux")]
        let autostart = twindesk_os::linux::is_autostart_enabled();
        #[cfg(not(target_os = "linux"))]
        let autostart = false;
        let hub_tail_seq = self.hub_event_seq.load(Ordering::Relaxed);
        DaemonSnapshot {
            status,
            peers,
            discovered,
            displays,
            paired,
            pending_pair,
            notifs,
            ui_prefs_json,
            autostart,
            hub_tail_seq,
        }
    }
}

fn save_ui_prefs_atomic(path: &Path, json: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create ui prefs dir: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json.as_bytes()).map_err(|e| format!("write ui prefs: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).map_err(|e| format!("rename ui prefs: {e}"))?;
    Ok(())
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn random_device_id() -> String {
    let rng = SystemRandom::new();
    let mut buf = [0u8; 16];
    rng.fill(&mut buf).expect("CSPRNG");
    hex_encode(&buf)
}

fn default_hostname() -> String {
    twindesk_os::hostname()
}

struct CliArgs {
    root: Option<PathBuf>,
    bind: Option<SocketAddr>,
    discovery_port: Option<u16>,
    inject_input: bool,
    capture_kvm: bool,
}

fn parse_args() -> CliArgs {
    let mut args = env::args().skip(1);
    let mut out = CliArgs {
        root: None,
        bind: None,
        discovery_port: None,
        inject_input: false,
        capture_kvm: false,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => out.root = args.next().map(PathBuf::from),
            "--bind" => {
                if let Some(s) = args.next() {
                    out.bind = s.parse().ok();
                }
            }
            "--discovery-port" => {
                if let Some(s) = args.next() {
                    out.discovery_port = s.parse().ok();
                }
            }
            "--inject-input" => out.inject_input = true,
            "--capture-kvm" => out.capture_kvm = true,
            _ => {}
        }
    }
    out
}

fn our_caps() -> Capabilities {
    Capabilities {
        quic_v2: true,
        mesh: true,
        gamepad_udp: true,
        raw_binary_clip: true,
        crossing_modifier_v1: true,
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    twindesk_os::harden_process();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cli = parse_args();
    let paths = match cli.root {
        Some(dir) => AppPaths::from_root(&dir),
        None => AppPaths::resolve(),
    };
    paths.ensure_dirs()?;

    if let Some(legacy) = paths.legacy_config_dir() {
        info!(path = %legacy.display(), "detected legacy v3 config directory (untouched)");
    }

    let config = Config::load_or_create(&paths.config_file(), random_device_id, default_hostname())?;
    let identity = NodeIdentity::load_or_generate(&paths.identity_dir(), &config.device_name)?;

    let bind_addr: SocketAddr =
        cli.bind.unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], config.listen_port)));
    let endpoint = match bind_endpoint(bind_addr, &identity) {
        Ok(ep) => ep,
        Err(_) if bind_addr.port() != 0 => {
            warn!(port = bind_addr.port(), "QUIC port busy, falling back to ephemeral port");
            bind_endpoint(SocketAddr::new(bind_addr.ip(), 0), &identity)?
        }
        Err(e) => return Err(e.into()),
    };
    let listen_addr = endpoint.local_addr()?;

    // Dual-stack v1 WSS/TLS TCP server for real TwinDesk Android/iOS smartphones & v3 desktops.
    let v1_bind = SocketAddr::new(bind_addr.ip(), bind_addr.port());
    let v1_listener = match TcpListener::bind(v1_bind).await {
        Ok(l) => l,
        Err(_) => {
            warn!(port = v1_bind.port(), "v1 WSS TCP port busy, falling back to ephemeral port");
            TcpListener::bind(SocketAddr::new(bind_addr.ip(), 0)).await?
        }
    };
    let v1_wss_addr = v1_listener.local_addr()?;

    let stack_summary = twindesk_os::detect_stack_summary().await;
    let capabilities = twindesk_os::detect_capabilities().await;
    let capabilities_json = serde_json::to_string(&capabilities).unwrap_or_else(|_| "{}".into());
    let peers = PeerManager::new(config.mode, config.edges.clone());
    let paired = PairedStore::load(paths.paired_file());
    let ui_prefs_json = fs::read_to_string(paths.ui_prefs_file())
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "{}".to_string());
    let (push_tx, _) = broadcast::channel(1024);
    let (clip_broadcast, _) = broadcast::channel(32);
    let (clip_png_broadcast, _) = broadcast::channel(8);
    let (phone_json_tx, _) = broadcast::channel(64);
    let (phone_file_tx, phone_file_rx) = mpsc::channel(8);
    let (kvm_ev_tx, mut kvm_ev_rx) = mpsc::unbounded_channel();
    let kvm_capture_cfg = Arc::new(std::sync::Mutex::new(kvm_capture::KvmCaptureConfig {
        enabled: cli.capture_kvm,
        ..kvm_capture::KvmCaptureConfig::default()
    }));
    let kvm_capture_enabled = Arc::new(AtomicBool::new(cli.capture_kvm));
    let has_quic_peer = Arc::new(AtomicBool::new(false));
    let kvm_capture_stop = Arc::new(AtomicBool::new(false));

    #[cfg(target_os = "linux")]
    let uinput = if cli.inject_input {
        match twindesk_os::linux_uinput::UinputBackend::open_direct() {
            Ok(b) => {
                info!("live kernel /dev/uinput injection enabled (direct)");
                Some(std::sync::Mutex::new(b))
            }
            Err(direct_err) => match twindesk_os::linux_dbus::open_uinput_via_sysd().await {
                Ok(fd) => match twindesk_os::linux_uinput::UinputBackend::from_owned_fd(fd) {
                    Ok(b) => {
                        info!("live kernel /dev/uinput injection enabled via twindesk-sysd Polkit FD");
                        Some(std::sync::Mutex::new(b))
                    }
                    Err(e) => {
                        warn!(error = %e, "twindesk-sysd FD uinput setup failed");
                        None
                    }
                },
                Err(sysd_err) => {
                    warn!(direct = %direct_err, sysd = %sysd_err, "could not open /dev/uinput; running without live injection");
                    None
                }
            },
        }
    } else {
        None
    };

    let discovery_port = cli.discovery_port.unwrap_or(twindesk_proto::DISCOVERY_PORT);

    let state = Arc::new(DaemonState {
        paths: paths.clone(),
        config,
        identity,
        endpoint: endpoint.clone(),
        listen_addr,
        v1_wss_addr,
        discovery_ok: AtomicBool::new(discovery_port == 0),
        discovery_error: RwLock::new(String::new()),
        stack_summary,
        capabilities_json,
        peers: RwLock::new(peers),
        links: RwLock::new(HashMap::new()),
        discovered: RwLock::new(HashMap::new()),
        displays_cache: Mutex::new(None),
        paired: RwLock::new(paired),
        qr_ticket: Mutex::new(None),
        pending_pair: RwLock::new(None),
        pair_decision_tx: Mutex::new(None),
        phone: RwLock::new(None),
        phone_session_gen: AtomicU64::new(0),
        phone_cancel: Mutex::new(None),
        hub_state_json: RwLock::new(None),
        call_state_json: RwLock::new(None),
        phone_apps_json: RwLock::new(None),
        ui_prefs_json: RwLock::new(ui_prefs_json),
        hub_events: RwLock::new(VecDeque::new()),
        hub_events_bytes: AtomicU64::new(0),
        hub_event_seq: AtomicU64::new(0),
        push_tx,
        phone_json_tx,
        phone_file_tx,
        phone_file_rx: Mutex::new(phone_file_rx),
        notifs: RwLock::new(Vec::new()),
        clipboard: RwLock::new(ClipboardEngine::new()),
        clip_broadcast,
        clip_png_broadcast,
        #[cfg(target_os = "linux")]
        uinput,
        next_transfer_id: AtomicU64::new(1),
        next_clip_seq: AtomicU64::new(1),
        next_kvm_seq: AtomicU64::new(1),
        received_files: AtomicU64::new(0),
        rx_kvm_moves: AtomicU64::new(0),
        rx_kvm_keys: AtomicU64::new(0),
        kvm_coalescer: AtomicMoveCoalescer::new(),
        kvm_capture_cfg,
        kvm_capture_enabled,
        has_quic_peer,
        kvm_capture_started: AtomicBool::new(false),
        kvm_capture_stop,
        kvm_ev_tx,
    });

    #[cfg(target_os = "linux")]
    if cli.capture_kvm && !state.kvm_capture_started.swap(true, Ordering::SeqCst) {
        kvm_capture::spawn_evdev_capture_thread(
            Arc::clone(&state.kvm_capture_cfg),
            Arc::clone(&state.kvm_capture_enabled),
            Arc::clone(&state.has_quic_peer),
            Arc::clone(&state.kvm_capture_stop),
            state.kvm_ev_tx.clone(),
        );
    }

    let ipc_listener = LocalListener::bind(&paths)?;
    let ipc_endpoint = ipc_listener.display_endpoint();

    info!(
        version = env!("CARGO_PKG_VERSION"),
        device_id = %state.config.device_id,
        fp = %&state.identity.fingerprint[..16],
        quic = %state.listen_addr,
        v1_wss = %state.v1_wss_addr,
        lan = ?twindesk_os::lan_ipv4_strings(),
        ipc = %ipc_endpoint,
        stack = %state.stack_summary,
        "twindeskd started"
    );

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    // v1 WSS/TLS server for real TwinDesk Android/iOS smartphones & v3 desktop interop.
    let v1_task = tokio::spawn(v1_server::run_v1_wss_server(
        v1_listener,
        Arc::clone(&state),
        shutdown_rx.clone(),
    ));

    // QUIC v2 accept loop.
    let quic_state = Arc::clone(&state);
    let mut quic_shutdown = shutdown_rx.clone();
    let quic_ep = endpoint.clone();
    let quic_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = quic_shutdown.changed() => break,
                incoming = quic_ep.accept() => {
                    let Some(inc) = incoming else { break };
                    let st = Arc::clone(&quic_state);
                    tokio::spawn(async move {
                        if let Err(e) = handle_inbound_quic_peer(inc, st).await {
                            warn!(error = %e, "inbound quic peer session ended");
                        }
                    });
                }
            }
        }
    });

    // Binary 0600 Unix-socket IPC accept loop.
    let ipc_state = Arc::clone(&state);
    let ipc_shutdown_tx = shutdown_tx.clone();
    let mut ipc_shutdown_rx = shutdown_rx.clone();
    let ipc_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = ipc_shutdown_rx.changed() => break,
                accepted = ipc_listener.accept() => {
                    match accepted {
                        Ok(stream) => {
                            let st = Arc::clone(&ipc_state);
                            let tx = ipc_shutdown_tx.clone();
                            let sub_stop = ipc_shutdown_rx.clone();
                            tokio::spawn(async move {
                                if let Err(e) = handle_ipc_client(stream, st, tx, sub_stop).await {
                                    warn!(error = %e, "ipc client error");
                                }
                            });
                        }
                        Err(e) => warn!(error = %e, "ipc accept error"),
                    }
                }
            }
        }
        ipc_listener.cleanup();
    });

    // Offline-tolerant LAN UDP discovery loop (optional; port 0 disables).
    let disc_state = Arc::clone(&state);
    let mut disc_shutdown = shutdown_rx.clone();
    let disc_task = tokio::spawn(async move {
        if discovery_port == 0 {
            return;
        }
        let sock = match UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], discovery_port))).await {
            Ok(s) => {
                disc_state.discovery_ok.store(true, Ordering::Relaxed);
                *disc_state.discovery_error.write().await = String::new();
                s
            }
            Err(e) => {
                let msg = format!("UDP port {discovery_port} in use (is TwinDesk v3 running?): {e}");
                warn!(port = discovery_port, error = %e, "UDP discovery port busy; passive discovery skipped");
                disc_state.discovery_ok.store(false, Ordering::Relaxed);
                *disc_state.discovery_error.write().await = msg;
                return;
            }
        };
        let _ = sock.set_broadcast(true);
        let beacon = Beacon::host_v1_v2(
            disc_state.config.device_id.clone(),
            disc_state.config.device_name.clone(),
            disc_state.v1_wss_addr.port(),
            disc_state.identity.fingerprint.clone(),
        );
        let bcast = SocketAddr::from(([255, 255, 255, 255], discovery_port));
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        let mut buf = [0u8; 2048];
        loop {
            tokio::select! {
                _ = disc_shutdown.changed() => break,
                _ = tick.tick() => {
                    for subnet_bcast in twindesk_os::lan_broadcast_ipv4() {
                        let _ = send_beacon(&sock, &beacon, SocketAddr::from((subnet_bcast, discovery_port))).await;
                    }
                    let _ = send_beacon(&sock, &beacon, bcast).await;
                }
                res = sock.recv_from(&mut buf) => {
                    if let Ok((n, from)) = res
                        && let Some(peer_beacon) = decode_beacon(&buf[..n])
                        && peer_beacon.id != disc_state.config.device_id
                    {
                        if peer_beacon.is_probe() {
                            // Unicast reply required by iOS & Android subnet probes.
                            let _ = send_beacon(&sock, &beacon, from).await;
                        } else {
                            let is_new = {
                                let mut map = disc_state.discovered.write().await;
                                let existed = map.contains_key(&peer_beacon.id);
                                map.insert(peer_beacon.id.clone(), (peer_beacon, from.ip(), Instant::now()));
                                !existed
                            };
                            if is_new {
                                disc_state.notify_state_changed();
                            }
                        }
                    }
                }
            }
        }
    });

    // Event-driven Wayland clipboard watcher (zero 800ms busy polling when idle).
    let clip_stop = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    let clip_watching = {
        let rt_handle = tokio::runtime::Handle::current();
        let rt_handle_png = rt_handle.clone();
        let st_txt = Arc::clone(&state);
        let st_png = Arc::clone(&state);
        twindesk_os::linux_wayland::spawn_wayland_clipboard_watcher(
            Arc::clone(&clip_stop),
            move |text| {
                let st = Arc::clone(&st_txt);
                rt_handle.spawn(async move {
                    if st.clipboard.write().await.accept_text(text.clone()) {
                        st.notify_state_changed();
                        let _ = st.clip_broadcast.send(text);
                    }
                });
            },
            move |png| {
                let st = Arc::clone(&st_png);
                rt_handle_png.spawn(async move {
                    if st.clipboard.write().await.accept_png(png.clone()) {
                        st.notify_state_changed();
                        let _ = st.clip_png_broadcast.send(png);
                    }
                });
            },
        )
    };
    #[cfg(target_os = "linux")]
    if clip_watching {
        info!("event-driven zwlr_data_control_v1 clipboard watcher active");
    }
    #[cfg(not(target_os = "linux"))]
    let _ = &clip_stop;

    // Forward captured local evdev KVM events to active QUIC v2 peer.
    let kvm_state = Arc::clone(&state);
    let mut kvm_shutdown = shutdown_rx.clone();
    let kvm_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = kvm_shutdown.changed() => break,
                maybe_ev = kvm_ev_rx.recv() => {
                    let Some(ev) = maybe_ev else { break };
                    let link = {
                        let links = kvm_state.links.read().await;
                        links.iter().next().map(|(id, l)| (id.clone(), l.conn.clone(), Arc::clone(&l.control_tx)))
                    };
                    match ev {
                        kvm_capture::KvmForwardedEvent::EnterRemote => {
                            if let Some((pid, _, _)) = link {
                                let edge = kvm_state
                                    .kvm_capture_cfg
                                    .lock()
                                    .map(|c| c.edge)
                                    .unwrap_or(twindesk_proto::v2::EdgeSide::Right);
                                kvm_state.peers.write().await.enter_driving(&pid, edge);
                                kvm_state.notify_state_changed();
                                info!(peer = %pid, "KVM entered remote peer");
                            }
                        }
                        kvm_capture::KvmForwardedEvent::ReturnHome => {
                            kvm_state.peers.write().await.return_home();
                            kvm_state.notify_state_changed();
                            info!("KVM returned home (local input ungrabbed)");
                        }
                        kvm_capture::KvmForwardedEvent::Move { dx, dy } => {
                            if let Some((_, conn, _)) = link {
                                let mn = kvm_state.next_kvm_seq.fetch_add(1, Ordering::Relaxed) as u32;
                                let _ = send_datagram(&conn, &Datagram::Move {
                                    route: 1,
                                    mn,
                                    es: 0,
                                    cx: f64::from(dx),
                                    cy: f64::from(dy),
                                });
                            }
                        }
                        kvm_capture::KvmForwardedEvent::Button { button, down } => {
                            if let Some((_, _, ctrl_tx)) = link {
                                let es = kvm_state.next_kvm_seq.fetch_add(1, Ordering::Relaxed) as u32;
                                let _ = send_control(
                                    &mut *ctrl_tx.lock().await,
                                    &ControlMsg::MouseButton { es, down, button },
                                ).await;
                            }
                        }
                        kvm_capture::KvmForwardedEvent::Wheel { dx, dy } => {
                            if let Some((_, _, ctrl_tx)) = link {
                                let es = kvm_state.next_kvm_seq.fetch_add(1, Ordering::Relaxed) as u32;
                                let _ = send_control(
                                    &mut *ctrl_tx.lock().await,
                                    &ControlMsg::Wheel {
                                        es,
                                        dx: dx as f32,
                                        dy: dy as f32,
                                    },
                                ).await;
                            }
                        }
                        kvm_capture::KvmForwardedEvent::Key { code, down } => {
                            if let Some((_, _, ctrl_tx)) = link {
                                let es = kvm_state.next_kvm_seq.fetch_add(1, Ordering::Relaxed) as u32;
                                let _ = send_control(
                                    &mut *ctrl_tx.lock().await,
                                    &ControlMsg::KeyEvent { es, down, code: code.into() },
                                ).await;
                            }
                        }
                    }
                }
            }
        }
    });

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("received ctrl-c, shutting down");
            let _ = shutdown_tx.send(true);
        }
        _ = shutdown_rx.changed() => {
            info!("shutdown requested via IPC");
        }
    }

    state.kvm_capture_stop.store(true, Ordering::SeqCst);
    clip_stop.store(true, Ordering::SeqCst);
    if let Some(tx) = state.phone_cancel.lock().await.take() {
        let _ = tx.send(());
    }
    endpoint.close(0u32.into(), b"shutdown");
    let _ = kvm_task.await;
    let _ = v1_task.await;
    let _ = disc_task.await;
    let _ = quic_task.await;
    let _ = ipc_task.await;
    info!("twindeskd stopped cleanly");
    Ok(())
}

fn spawn_peer_loops(
    peer_id: String,
    conn: Connection,
    control_rx: RecvStream,
    state: Arc<DaemonState>,
) {
    // Control message receive loop.
    let st_ctrl = Arc::clone(&state);
    let pid_ctrl = peer_id.clone();
    let conn_ctrl = conn.clone();
    tokio::spawn(async move {
        let mut rx = control_rx;
        while let Ok(msg) = recv_control(&mut rx).await {
            match msg {
                ControlMsg::Ping { nonce } => {
                    if let Some(link) = st_ctrl.links.read().await.get(&pid_ctrl) {
                        let _ = send_control(&mut *link.control_tx.lock().await, &ControlMsg::Pong { nonce }).await;
                    }
                }
                ControlMsg::ClipText { text, stamp } => {
                    let allow = match &stamp {
                        Some(s) => !st_ctrl.peers.write().await.fanout_clipboard(Some(&pid_ctrl), s).is_empty() || st_ctrl.peers.read().await.peers().len() == 1,
                        None => true,
                    };
                    if allow && st_ctrl.clipboard.write().await.accept_text(text.clone()) {
                        info!(peer = %pid_ctrl, bytes = text.len(), "received clipboard text");
                    }
                }
                ControlMsg::KeyEvent { es, down, code } => {
                    st_ctrl.rx_kvm_keys.fetch_add(1, Ordering::Relaxed);
                    #[cfg(target_os = "linux")]
                    if let Some(ref uinput) = st_ctrl.uinput
                        && let Ok(mut guard) = uinput.lock()
                    {
                        use twindesk_os::traits::InputBackend;
                        let _ = guard.inject_key(&code, down);
                    }
                    info!(peer = %pid_ctrl, es, down, code = %code, "received KVM key event");
                }
                ControlMsg::MouseButton { button, down, .. } => {
                    #[cfg(target_os = "linux")]
                    if let Some(ref uinput) = st_ctrl.uinput
                        && let Ok(mut guard) = uinput.lock()
                    {
                        let _ = guard.inject_button(button, down);
                    }
                    #[cfg(not(target_os = "linux"))]
                    let _ = (button, down);
                }
                ControlMsg::Wheel { dx, dy, .. } => {
                    #[cfg(target_os = "linux")]
                    if let Some(ref uinput) = st_ctrl.uinput
                        && let Ok(mut guard) = uinput.lock()
                    {
                        let _ = guard.inject_wheel(dx, dy);
                    }
                    #[cfg(not(target_os = "linux"))]
                    let _ = (dx, dy);
                }
                _ => {}
            }
        }
        let _ = conn_ctrl.close_reason();
        let remaining = {
            let mut links = st_ctrl.links.write().await;
            links.remove(&pid_ctrl);
            !links.is_empty()
        };
        st_ctrl.has_quic_peer.store(remaining, Ordering::Relaxed);
        st_ctrl.peers.write().await.disconnect(&pid_ctrl);
        st_ctrl.notify_state_changed();
    });

    // Unreliable QUIC v2 datagram receive loop (zero-HoL mouse moves, gamepad, audio).
    let st_dg = Arc::clone(&state);
    let pid_dg = peer_id.clone();
    let conn_dg = conn.clone();
    tokio::spawn(async move {
        while let Ok(dg) = recv_datagram(&conn_dg).await {
            if let Datagram::Move { cx, cy, .. } = dg {
                st_dg.rx_kvm_moves.fetch_add(1, Ordering::Relaxed);
                st_dg.kvm_coalescer.add(cx, cy);
                #[cfg(target_os = "linux")]
                if let Some(ref uinput) = st_dg.uinput
                    && let Some((dx, dy)) = st_dg.kvm_coalescer.drain()
                    && let Ok(mut guard) = uinput.lock()
                {
                    use twindesk_os::traits::InputBackend;
                    let _ = guard.inject_relative(dx, dy);
                }
            }
        }
        let _ = pid_dg;
    });

    // Unidirectional QUIC file receive loop.
    let st_uni = Arc::clone(&state);
    let pid_uni = peer_id;
    let recv_dir = state.paths.cache_dir.join("received");
    tokio::spawn(async move {
        while let Ok(uni) = conn.accept_uni().await {
            let dir = recv_dir.clone();
            let st = Arc::clone(&st_uni);
            let pid = pid_uni.clone();
            tokio::spawn(async move {
                match recv_file_stream(uni, &dir).await {
                    Ok(rcpt) => {
                        st.received_files.fetch_add(1, Ordering::Relaxed);
                        st.notify_state_changed();
                        info!(peer = %pid, path = %rcpt.path.display(), bytes = rcpt.bytes, "received verified QUIC file");
                    }
                    Err(e) => warn!(peer = %pid, error = %e, "file stream receive failed"),
                }
            });
        }
    });
}

async fn handle_inbound_quic_peer(
    incoming: Incoming,
    state: Arc<DaemonState>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let conn = incoming.await?;
    let (mut tx, mut rx) = conn.accept_bi().await?;
    let ControlMsg::Hello {
        protocol,
        device_id,
        name,
        os,
        caps,
    } = recv_control(&mut rx).await?
    else {
        return Ok(());
    };

    let peer = ConnectedPeer {
        device_id: device_id.clone(),
        name: name.clone(),
        os,
        protocol,
        caps,
        idle: false,
    };
    state.peers.write().await.connect(peer)?;

    send_control(
        &mut tx,
        &ControlMsg::Welcome {
            protocol: PROTOCOL_V2,
            device_id: state.config.device_id.clone(),
            name: state.config.device_name.clone(),
            os: OsKind::Linux,
            caps: our_caps(),
        },
    )
    .await?;

    state.links.write().await.insert(
        device_id.clone(),
        ActivePeerLink {
            conn: conn.clone(),
            control_tx: Arc::new(Mutex::new(tx)),
        },
    );
    state.has_quic_peer.store(true, Ordering::Relaxed);
    state.notify_state_changed();
    info!(peer = %device_id, name = %name, "accepted QUIC v2 peer");
    spawn_peer_loops(device_id, conn, rx, state);
    Ok(())
}

async fn dial_outbound_peer(
    addr_str: &str,
    fingerprint: &str,
    state: &Arc<DaemonState>,
) -> Result<(String, String), String> {
    let addr: SocketAddr = addr_str.parse().map_err(|e| format!("bad addr: {e}"))?;
    let conn = dial_pinned(&state.endpoint, addr, fingerprint)
        .await
        .map_err(|e| format!("dial failed: {e}"))?;
    let (mut tx, mut rx) = conn
        .open_bi()
        .await
        .map_err(|e| format!("open_bi failed: {e}"))?;
    send_control(
        &mut tx,
        &ControlMsg::Hello {
            protocol: PROTOCOL_V2,
            device_id: state.config.device_id.clone(),
            name: state.config.device_name.clone(),
            os: OsKind::Linux,
            caps: our_caps(),
        },
    )
    .await
    .map_err(|e| format!("send hello failed: {e}"))?;

    let ControlMsg::Welcome {
        protocol,
        device_id,
        name,
        os,
        caps,
    } = recv_control(&mut rx)
        .await
        .map_err(|e| format!("recv welcome failed: {e}"))?
    else {
        return Err("peer did not reply with Welcome".into());
    };

    state
        .peers
        .write()
        .await
        .connect(ConnectedPeer {
            device_id: device_id.clone(),
            name: name.clone(),
            os,
            protocol,
            caps,
            idle: false,
        })
        .map_err(|e| e.to_string())?;

    state.links.write().await.insert(
        device_id.clone(),
        ActivePeerLink {
            conn: conn.clone(),
            control_tx: Arc::new(Mutex::new(tx)),
        },
    );
    state.has_quic_peer.store(true, Ordering::Relaxed);
    state.notify_state_changed();
    spawn_peer_loops(device_id.clone(), conn, rx, Arc::clone(state));
    Ok((device_id, name))
}

async fn handle_ipc_client(
    mut stream: LocalStream,
    state: Arc<DaemonState>,
    shutdown_tx: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    #[cfg(target_os = "linux")]
    {
        let uid = twindesk_os::linux::peer_uid(&stream)?;
        let me = twindesk_os::linux::current_uid();
        if uid != me {
            return Err(format!("rejected IPC peer uid {uid} != {me}").into());
        }
    }

    let req: IpcRequest = read_framed(&mut stream).await?;

    if matches!(req, IpcRequest::Subscribe) {
        let mut rx = state.push_tx.subscribe();
        write_framed(&mut stream, &IpcResponse::Ok).await?;
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => break,
                msg = rx.recv() => {
                    let ev = match msg {
                        Ok(ev) => ev,
                        Err(broadcast::error::RecvError::Lagged(_)) => DaemonPushEvent::StateChanged,
                        Err(broadcast::error::RecvError::Closed) => break,
                    };
                    if write_framed(&mut stream, &ev).await.is_err() {
                        break;
                    }
                }
            }
        }
        return Ok(());
    }

    let resp = match req {
        IpcRequest::Subscribe => unreachable!(),
        IpcRequest::Ping => IpcResponse::Pong,
        IpcRequest::GetStatus => IpcResponse::Status(state.build_status().await),
        IpcRequest::GetSnapshot => IpcResponse::Snapshot(state.build_snapshot().await),
        IpcRequest::ListPeers => IpcResponse::Peers(state.peers.read().await.peers()),
        IpcRequest::ListDiscovered => IpcResponse::Discovered(state.list_discovered_now().await),
        IpcRequest::ListDisplays => IpcResponse::Displays(DaemonState::list_displays_now().await),
        IpcRequest::ListEvdev => {
            #[cfg(target_os = "linux")]
            match tokio::task::spawn_blocking(twindesk_os::linux_evdev::probe_evdev_devices).await {
                Ok((list, denied)) => IpcResponse::EvdevDevices {
                    devices: list
                        .into_iter()
                        .map(|d| EvdevInfo {
                            path: d.path.display().to_string(),
                            name: d.name,
                            has_keyboard: d.has_keyboard,
                            has_pointer: d.has_pointer,
                        })
                        .collect(),
                    denied,
                },
                Err(e) => IpcResponse::Error(e.to_string()),
            }
            #[cfg(not(target_os = "linux"))]
            IpcResponse::EvdevDevices {
                devices: Vec::new(),
                denied: 0,
            }
        }
        IpcRequest::GetQrPair => {
            let now_ms = now_unix_ms();
            let ticket = {
                let mut guard = state.qr_ticket.lock().await;
                if !guard.as_ref().is_some_and(|t| t.is_valid(now_ms)) {
                    let rng = SystemRandom::new();
                    let mut raw = [0u8; 8];
                    rng.fill(&mut raw).expect("CSPRNG");
                    *guard = Some(QrTicket {
                        nonce: hex_encode(&raw),
                        until_ms: now_ms + 10 * 60 * 1000,
                    });
                }
                guard.clone().unwrap()
            };
            let addrs: Vec<String> = twindesk_os::lan_ipv4_strings().into_iter().take(4).collect();
            let port = state.v1_wss_addr.port();
            let url = if addrs.is_empty() || state.v1_wss_addr.ip().is_loopback() {
                String::new()
            } else {
                format!(
                    "twindesk://pair?id={}&n={}&a={}&p={}&k={}",
                    percent_encode(&state.config.device_id),
                    percent_encode(&state.config.device_name),
                    addrs.join(","),
                    port,
                    ticket.nonce
                )
            };
            IpcResponse::QrPair {
                url,
                until_ms: ticket.until_ms,
                addresses: addrs,
                port,
            }
        }
        IpcRequest::GetPendingPair => {
            IpcResponse::PendingPair(state.pending_pair.read().await.clone())
        }
        IpcRequest::GetPhoneWallpaper => {
            let wall = state.phone.read().await.as_ref().and_then(|p| p.wallpaper.clone());
            IpcResponse::PhoneWallpaper(wall)
        }
        IpcRequest::RespondPair { allow } => {
            if let Some(tx) = state.pair_decision_tx.lock().await.take() {
                let _ = tx.send(allow);
                IpcResponse::Ok
            } else {
                IpcResponse::Error("no pending pairing request".into())
            }
        }
        IpcRequest::ListPaired => {
            let list = state
                .paired
                .read()
                .await
                .list()
                .into_iter()
                .map(|d| PairedPeerInfo {
                    id: d.id,
                    name: d.name,
                    os: d.os,
                    last_addr: d.last_addr,
                    last_seen_ms: d.last_seen_ms,
                })
                .collect();
            IpcResponse::PairedList(list)
        }
        IpcRequest::ForgetPaired { id } => {
            if state.paired.write().await.forget(&id) {
                state.notify_state_changed();
                IpcResponse::Ok
            } else {
                IpcResponse::Error(format!("paired device {id} not found"))
            }
        }
        IpcRequest::DisconnectPeer { id } => {
            let mut any = false;
            let phone_matches = state
                .phone
                .read()
                .await
                .as_ref()
                .is_some_and(|p| p.connected && (id == "*" || id == "phone" || p.id == id));
            if phone_matches {
                if let Some(cancel) = state.phone_cancel.lock().await.take() {
                    let _ = cancel.send(());
                }
                if let Some(ref mut p) = *state.phone.write().await {
                    p.connected = false;
                }
                *state.hub_state_json.write().await = None;
                *state.call_state_json.write().await = None;
                *state.phone_apps_json.write().await = None;
                any = true;
            }
            if id == "*" {
                let mut links = state.links.write().await;
                let ids: Vec<String> = links.keys().cloned().collect();
                for (_, link) in links.drain() {
                    link.conn.close(0u32.into(), b"disconnect");
                    any = true;
                }
                drop(links);
                state.has_quic_peer.store(false, Ordering::Relaxed);
                let mut pm = state.peers.write().await;
                for pid in ids {
                    pm.disconnect(&pid);
                }
            } else {
                let removed = {
                    let mut links = state.links.write().await;
                    let r = links.remove(&id);
                    let remaining = !links.is_empty();
                    r.map(|l| (l, remaining))
                };
                if let Some((link, remaining)) = removed {
                    link.conn.close(0u32.into(), b"disconnect");
                    state.has_quic_peer.store(remaining, Ordering::Relaxed);
                    state.peers.write().await.disconnect(&id);
                    any = true;
                }
            }
            if any {
                state.notify_state_changed();
            }
            IpcResponse::Ok
        }
        IpcRequest::InvitePeer { device_id } => {
            let target_ip = state
                .discovered
                .read()
                .await
                .get(&device_id)
                .map(|(_, ip, _)| *ip);
            if let Some(ip) = target_ip {
                let invite = serde_json::json!({
                    "t": "invite",
                    "v": 1,
                    "id": state.config.device_id,
                    "name": state.config.device_name,
                    "os": twindesk_net::discovery::wire_os_name(),
                    "port": state.v1_wss_addr.port(),
                    "fp": state.identity.fingerprint,
                })
                .to_string();
                let dst = SocketAddr::new(ip, twindesk_proto::DISCOVERY_PORT);
                tokio::spawn(async move {
                    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await {
                        let _ = sock.send_to(invite.as_bytes(), dst).await;
                        tokio::time::sleep(Duration::from_millis(700)).await;
                        let _ = sock.send_to(invite.as_bytes(), dst).await;
                    }
                });
                IpcResponse::Ok
            } else {
                IpcResponse::Error(format!("peer {device_id} not in nearby discovery"))
            }
        }
        IpcRequest::PhoneSendJson { json } => {
            let _ = state.phone_json_tx.send(json);
            IpcResponse::Ok
        }
        IpcRequest::PollHubEvents { after_seq } => {
            let mut list = Vec::new();
            let mut budget = 0usize;
            for ev in state.hub_events.read().await.iter() {
                if ev.seq > after_seq {
                    if !list.is_empty() && budget + ev.json.len() > MAX_POLL_HUB_BYTES {
                        break;
                    }
                    budget += ev.json.len();
                    list.push(ev.clone());
                }
            }
            IpcResponse::HubEvents(list)
        }
        IpcRequest::ListNotifs => IpcResponse::Notifs(state.notifs.read().await.clone()),
        IpcRequest::PickFiles { title, multiple } => {
            #[cfg(target_os = "linux")]
            match twindesk_os::linux_dbus::portal_pick_paths(&title, false, multiple).await {
                Ok(list) => IpcResponse::PickedPaths(
                    list.into_iter().map(|p| p.display().to_string()).collect(),
                ),
                Err(e) => IpcResponse::Error(e),
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (title, multiple);
                IpcResponse::Error("native file chooser not implemented on this OS yet".into())
            }
        }
        IpcRequest::PickFolder { title } => {
            #[cfg(target_os = "linux")]
            match twindesk_os::linux_dbus::portal_pick_paths(&title, true, false).await {
                Ok(list) => IpcResponse::PickedPaths(
                    list.into_iter().map(|p| p.display().to_string()).collect(),
                ),
                Err(e) => IpcResponse::Error(e),
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = title;
                IpcResponse::Error("native folder chooser not implemented on this OS yet".into())
            }
        }
        IpcRequest::SetUiPrefs { json } => {
            if json.len() > 256 * 1024 {
                IpcResponse::Error("ui prefs payload too large".into())
            } else {
                *state.ui_prefs_json.write().await = json.clone();
                let path = state.paths.ui_prefs_file();
                let res = tokio::task::spawn_blocking(move || save_ui_prefs_atomic(&path, &json))
                    .await
                    .unwrap_or_else(|e| Err(format!("ui prefs task join: {e}")));
                state.notify_state_changed();
                match res {
                    Ok(()) => IpcResponse::Ok,
                    Err(e) => IpcResponse::Error(e),
                }
            }
        }
        IpcRequest::SelectPeer { device_id } => {
            if state.peers.write().await.select(&device_id) {
                IpcResponse::Ok
            } else {
                IpcResponse::Error(format!("unknown peer {device_id}"))
            }
        }
        IpcRequest::DialPeer { addr, fingerprint } => {
            match dial_outbound_peer(&addr, &fingerprint, &state).await {
                Ok((device_id, name)) => IpcResponse::PeerConnected { device_id, name },
                Err(e) => IpcResponse::Error(e),
            }
        }
        IpcRequest::SendFile { peer_id, path } => {
            let conn = state.links.read().await.get(&peer_id).map(|l| l.conn.clone());
            if let Some(c) = conn {
                let tid = state.next_transfer_id.fetch_add(1, Ordering::Relaxed);
                let t0 = Instant::now();
                match send_file_stream(&c, tid, Path::new(&path)).await {
                    Ok(rcpt) => IpcResponse::FileSent {
                        bytes: rcpt.bytes,
                        sha256_hex: hex_encode(&rcpt.sha256),
                        elapsed_ms: t0.elapsed().as_millis() as u64,
                    },
                    Err(e) => IpcResponse::Error(e.to_string()),
                }
            } else {
                let phone_match = state
                    .phone
                    .read()
                    .await
                    .as_ref()
                    .is_some_and(|p| p.connected && (peer_id == "phone" || peer_id == "*" || p.id == peer_id));
                if phone_match {
                    let t0 = Instant::now();
                    let (reply_tx, reply_rx) = oneshot::channel();
                    let req = v1_server::PhoneFileSendReq {
                        path: PathBuf::from(&path),
                        reply: reply_tx,
                    };
                    if state.phone_file_tx.send(req).await.is_err() {
                        IpcResponse::Error("phone file channel closed".into())
                    } else {
                        match tokio::time::timeout(Duration::from_secs(30), reply_rx).await {
                            Ok(Ok(Ok((bytes, sha256_hex)))) => IpcResponse::FileSent {
                                bytes,
                                sha256_hex,
                                elapsed_ms: t0.elapsed().as_millis() as u64,
                            },
                            Ok(Ok(Err(e))) => IpcResponse::Error(e),
                            _ => IpcResponse::Error("phone file transfer timed out".into()),
                        }
                    }
                } else {
                    IpcResponse::Error(format!("peer {peer_id} is not connected"))
                }
            }
        }
        IpcRequest::SendClipboard { peer_id, text } => {
            state.clipboard.write().await.accept_text(text.clone());
            state.notify_state_changed();
            let _ = state.clip_broadcast.send(text.clone());
            if peer_id == "*" || peer_id == "phone" {
                IpcResponse::Ok
            } else {
                let tx = state
                    .links
                    .read()
                    .await
                    .get(&peer_id)
                    .map(|l| Arc::clone(&l.control_tx));
                match tx {
                    Some(control_tx) => {
                        let seq = state.next_clip_seq.fetch_add(1, Ordering::Relaxed);
                        let msg = ControlMsg::ClipText {
                            text,
                            stamp: Some(PoolStamp {
                                origin: state.config.device_id.clone(),
                                seq,
                                hops: 0,
                            }),
                        };
                        match send_control(&mut *control_tx.lock().await, &msg).await {
                            Ok(()) => IpcResponse::Ok,
                            Err(e) => IpcResponse::Error(e.to_string()),
                        }
                    }
                    None => IpcResponse::Ok,
                }
            }
        }
        IpcRequest::KvmMove { peer_id, dx, dy } => {
            let conn = state.links.read().await.get(&peer_id).map(|l| l.conn.clone());
            match conn {
                Some(c) => {
                    let mn = state.next_kvm_seq.fetch_add(1, Ordering::Relaxed) as u32;
                    let dg = Datagram::Move {
                        route: 1,
                        mn,
                        es: 0,
                        cx: f64::from(dx),
                        cy: f64::from(dy),
                    };
                    match send_datagram(&c, &dg) {
                        Ok(()) => IpcResponse::Ok,
                        Err(e) => IpcResponse::Error(e.to_string()),
                    }
                }
                None => IpcResponse::Error(format!("peer {peer_id} is not connected")),
            }
        }
        IpcRequest::KvmKey {
            peer_id,
            code,
            down,
        } => {
            let tx = state
                .links
                .read()
                .await
                .get(&peer_id)
                .map(|l| Arc::clone(&l.control_tx));
            match tx {
                Some(control_tx) => {
                    let es = state.next_kvm_seq.fetch_add(1, Ordering::Relaxed) as u32;
                    let msg = ControlMsg::KeyEvent { es, down, code };
                    match send_control(&mut *control_tx.lock().await, &msg).await {
                        Ok(()) => IpcResponse::Ok,
                        Err(e) => IpcResponse::Error(e.to_string()),
                    }
                }
                None => IpcResponse::Error(format!("peer {peer_id} is not connected")),
            }
        }
        IpcRequest::SetKvmConfig {
            enabled,
            edge,
            resistance_px,
            cursor_locked,
        } => {
            if let Ok(mut cfg) = state.kvm_capture_cfg.lock() {
                cfg.enabled = enabled;
                cfg.edge = kvm_capture::parse_edge(&edge);
                cfg.resistance_px = resistance_px.clamp(0, 400);
                cfg.cursor_locked = cursor_locked;
            }
            state.kvm_capture_enabled.store(enabled, Ordering::SeqCst);
            #[cfg(target_os = "linux")]
            if enabled && !state.kvm_capture_started.swap(true, Ordering::SeqCst) {
                kvm_capture::spawn_evdev_capture_thread(
                    Arc::clone(&state.kvm_capture_cfg),
                    Arc::clone(&state.kvm_capture_enabled),
                    Arc::clone(&state.has_quic_peer),
                    Arc::clone(&state.kvm_capture_stop),
                    state.kvm_ev_tx.clone(),
                );
            }
            state.notify_state_changed();
            IpcResponse::Ok
        }
        IpcRequest::ReadClipboard => {
            #[cfg(target_os = "linux")]
            match tokio::task::spawn_blocking(
                twindesk_os::linux_wayland::read_wayland_clipboard_text,
            )
            .await
            {
                Ok(Ok(txt)) => IpcResponse::ClipboardText(txt),
                Ok(Err(e)) => IpcResponse::Error(e.to_string()),
                Err(e) => IpcResponse::Error(e.to_string()),
            }
            #[cfg(not(target_os = "linux"))]
            IpcResponse::ClipboardText(None)
        }
        IpcRequest::ClearClipHistory => {
            state.clipboard.write().await.clear_history();
            state.notify_state_changed();
            IpcResponse::Ok
        }
        IpcRequest::ListAdbDevices => {
            let addr: SocketAddr = twindesk_net::adb::DEFAULT_ADB_ADDR
                .parse()
                .expect("valid default adb addr");
            match twindesk_net::adb::list_devices(addr).await {
                Ok(devs) => IpcResponse::AdbDevices(
                    devs.into_iter()
                        .map(|d| AdbDeviceInfo {
                            serial: d.serial,
                            state: d.state,
                            model: d.model,
                        })
                        .collect(),
                ),
                Err(e) => IpcResponse::Error(e),
            }
        }
        IpcRequest::AdbReverse { serial, port } => {
            let addr: SocketAddr = twindesk_net::adb::DEFAULT_ADB_ADDR
                .parse()
                .expect("valid default adb addr");
            let local_port = if port == 0 {
                state.v1_wss_addr.port()
            } else {
                port
            };
            match twindesk_net::adb::setup_reverse(addr, &serial, local_port, local_port).await {
                Ok(()) => IpcResponse::Ok,
                Err(e) => IpcResponse::Error(e),
            }
        }
        IpcRequest::WakeLan { mac } => {
            let bcasts = twindesk_os::lan_broadcast_ipv4();
            match twindesk_net::wol::send_magic_packet(&mac, &bcasts) {
                Ok(()) => IpcResponse::Ok,
                Err(e) => IpcResponse::Error(e),
            }
        }
        IpcRequest::GetAutostart => {
            #[cfg(target_os = "linux")]
            {
                IpcResponse::Autostart(twindesk_os::linux::is_autostart_enabled())
            }
            #[cfg(not(target_os = "linux"))]
            {
                IpcResponse::Autostart(false)
            }
        }
        IpcRequest::SetAutostart { enabled } => {
            #[cfg(target_os = "linux")]
            {
                let exe = env::current_exe()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "twindeskd".into());
                match twindesk_os::linux::set_autostart(enabled, &exe) {
                    Ok(on) => {
                        state.notify_state_changed();
                        IpcResponse::Autostart(on)
                    }
                    Err(e) => IpcResponse::Error(e),
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = enabled;
                IpcResponse::Error("autostart not implemented on this OS yet".into())
            }
        }
        IpcRequest::Notify { summary, body } => {
            #[cfg(target_os = "linux")]
            match twindesk_os::linux_dbus::send_notification("TwinDesk", &summary, &body).await {
                Ok(id) => IpcResponse::Notified { id },
                Err(e) => IpcResponse::Error(e),
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (summary, body);
                IpcResponse::Error("notifications not implemented on this OS yet".into())
            }
        }
        IpcRequest::Shutdown => {
            let _ = shutdown_tx.send(true);
            IpcResponse::Ok
        }
    };

    write_framed(&mut stream, &resp).await?;
    Ok(())
}
