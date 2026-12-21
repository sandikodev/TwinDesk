// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-GC headless TwinDesk v4 core daemon (`twindeskd`).

use std::env;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{RwLock, watch};
use tracing::{info, warn};
use twindesk_core::config::Config;
use twindesk_core::ipc::{
    DaemonStatus, IpcRequest, IpcResponse, MAX_IPC_FRAME, decode_frame, encode_frame,
};
use twindesk_core::peer_manager::{ConnectedPeer, PeerManager};
use twindesk_core::xdg::AppPaths;
use twindesk_net::identity::NodeIdentity;
use twindesk_net::quic::{Incoming, bind_endpoint, recv_control, send_control};
use twindesk_proto::PROTOCOL_V2;
use twindesk_proto::sas::hex_encode;
use twindesk_proto::v2::{Capabilities, ControlMsg, OsKind};

struct DaemonState {
    config: Config,
    identity: NodeIdentity,
    listen_addr: SocketAddr,
    stack_summary: String,
    peers: RwLock<PeerManager>,
}

fn random_device_id() -> String {
    let rng = SystemRandom::new();
    let mut buf = [0u8; 16];
    rng.fill(&mut buf).expect("CSPRNG");
    hex_encode(&buf)
}

fn default_hostname() -> String {
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "TwinDesk-Host".into())
}

fn parse_args() -> (Option<PathBuf>, Option<SocketAddr>) {
    let mut args = env::args().skip(1);
    let mut root = None;
    let mut bind = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" => root = args.next().map(PathBuf::from),
            "--bind" => {
                if let Some(s) = args.next() {
                    bind = s.parse().ok();
                }
            }
            _ => {}
        }
    }
    (root, bind)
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

    let (root_override, bind_override) = parse_args();
    let paths = match root_override {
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
        bind_override.unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], config.listen_port)));
    let endpoint = bind_endpoint(bind_addr, &identity)?;
    let listen_addr = endpoint.local_addr()?;

    let stack_summary = twindesk_os::detect_stack_summary().await;
    let peers = PeerManager::new(config.mode, config.edges.clone());

    let state = Arc::new(DaemonState {
        config,
        identity,
        listen_addr,
        stack_summary,
        peers: RwLock::new(peers),
    });

    let sock_path = paths.control_socket();
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    let ipc_listener = UnixListener::bind(&sock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
    }

    info!(
        version = env!("CARGO_PKG_VERSION"),
        device_id = %state.config.device_id,
        fp = %&state.identity.fingerprint[..16],
        quic = %state.listen_addr,
        ipc = %sock_path.display(),
        stack = %state.stack_summary,
        "twindeskd started"
    );

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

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
                        if let Err(e) = handle_quic_peer(inc, st).await {
                            warn!(error = %e, "quic peer session ended");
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
                        Ok((stream, _)) => {
                            let st = Arc::clone(&ipc_state);
                            let tx = ipc_shutdown_tx.clone();
                            tokio::spawn(async move {
                                if let Err(e) = handle_ipc_client(stream, st, tx).await {
                                    warn!(error = %e, "ipc client error");
                                }
                            });
                        }
                        Err(e) => warn!(error = %e, "ipc accept error"),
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

    endpoint.close(0u32.into(), b"shutdown");
    let _ = quic_task.await;
    let _ = ipc_task.await;
    let _ = fs::remove_file(&sock_path);
    info!("twindeskd stopped cleanly");
    Ok(())
}

async fn handle_quic_peer(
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
        name,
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
            caps: Capabilities {
                quic_v2: true,
                mesh: true,
                gamepad_udp: true,
                raw_binary_clip: true,
                crossing_modifier_v1: true,
            },
        },
    )
    .await?;

    conn.closed().await;
    state.peers.write().await.disconnect(&device_id);
    Ok(())
}

async fn handle_ipc_client(
    mut stream: UnixStream,
    state: Arc<DaemonState>,
    shutdown_tx: watch::Sender<bool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    #[cfg(target_os = "linux")]
    {
        let uid = twindesk_os::linux::peer_uid(&stream)?;
        let me = twindesk_os::linux::current_uid();
        if uid != me {
            return Err(format!("rejected IPC peer uid {uid} != {me}").into());
        }
    }

    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME {
        return Err("IPC frame too large".into());
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    let req: IpcRequest = decode_frame(&body)?;

    let resp = match req {
        IpcRequest::Ping => IpcResponse::Pong,
        IpcRequest::GetStatus => {
            let pm = state.peers.read().await;
            IpcResponse::Status(DaemonStatus {
                version: env!("CARGO_PKG_VERSION").into(),
                device_id: state.config.device_id.clone(),
                device_name: state.config.device_name.clone(),
                fingerprint: state.identity.fingerprint.clone(),
                listen_addr: state.listen_addr.to_string(),
                mode: pm.mode(),
                kvm_phase: pm.kvm_phase().clone(),
                peer_count: pm.peers().len(),
                stack_summary: state.stack_summary.clone(),
            })
        }
        IpcRequest::ListPeers => IpcResponse::Peers(state.peers.read().await.peers()),
        IpcRequest::SelectPeer { device_id } => {
            if state.peers.write().await.select(&device_id) {
                IpcResponse::Ok
            } else {
                IpcResponse::Error(format!("unknown peer {device_id}"))
            }
        }
        IpcRequest::Shutdown => {
            let _ = shutdown_tx.send(true);
            IpcResponse::Ok
        }
    };

    let bytes = encode_frame(&resp)?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}
