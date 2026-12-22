// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-GC, native Wayland desktop UI (`twindesk-ui`):
//! - Speaks binary `postcard` over `0600` Unix socket to `twindeskd` (zero Electron, zero browser).
//! - 4-tab 720x460 Wayland `xdg_shell` + `wl_shm` (`memfd`) desktop application:
//!   [1 HOME] Native scannable QR code + connected phone/PC card + interactive ALLOW/DENY pairing banner
//!   [2 CONNECT] Nearby LAN discovery (Invite) + Saved paired devices (Forget) + USB ADB devices
//!   [3 KVM/MEDIA] Live displays, evdev count, KVM capture toggle, isolated media worker control
//!   [4 ACTIVITY] Clipboard history (Clear) + live smartphone notifications
//! - Also provides `--tray` (`org.kde.StatusNotifierItem` via `zbus`) and `--once` for CI verification.

mod font;
mod qr;
#[cfg(target_os = "linux")]
mod tray;

use std::env;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use twindesk_core::ipc::{
    AdbDeviceInfo, DaemonStatus, DiscoveredPeer, DisplayRect, IpcRequest, IpcResponse,
    MAX_IPC_FRAME, NotifItem, PairedPeerInfo, PendingPairInfo, decode_frame, encode_frame,
};
use twindesk_core::xdg::AppPaths;

const WIN_W: u32 = 720;
const WIN_H: u32 = 460;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Home,
    Connect,
    KvmMedia,
    Activity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum UiAction {
    SwitchTab(Tab),
    AllowPair,
    DenyPair,
    InviteFirst,
    ForgetFirst,
    ToggleKvm,
    ToggleMedia,
    ClearClip,
    Refresh,
    Close,
}

#[derive(Clone, Debug)]
struct HitRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    action: UiAction,
}

#[derive(Clone, Debug)]
struct UiSnapshot {
    status: DaemonStatus,
    qr_url: String,
    pending_pair: Option<PendingPairInfo>,
    discovered: Vec<DiscoveredPeer>,
    paired: Vec<PairedPeerInfo>,
    displays: Vec<DisplayRect>,
    evdev_count: usize,
    adb_devices: Vec<AdbDeviceInfo>,
    notifs: Vec<NotifItem>,
}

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

fn fetch_snapshot(sock: &Path) -> Result<UiSnapshot, String> {
    let status = match send_ipc(sock, &IpcRequest::GetStatus)? {
        IpcResponse::Status(s) => s,
        IpcResponse::Error(e) => return Err(e),
        other => return Err(format!("unexpected GetStatus reply: {other:?}")),
    };
    let qr_url = match send_ipc(sock, &IpcRequest::GetQrPair) {
        Ok(IpcResponse::QrPair { url, .. }) => url,
        _ => String::new(),
    };
    let pending_pair = match send_ipc(sock, &IpcRequest::GetPendingPair) {
        Ok(IpcResponse::PendingPair(p)) => p,
        _ => None,
    };
    let discovered = match send_ipc(sock, &IpcRequest::ListDiscovered) {
        Ok(IpcResponse::Discovered(d)) => d,
        _ => Vec::new(),
    };
    let paired = match send_ipc(sock, &IpcRequest::ListPaired) {
        Ok(IpcResponse::PairedList(l)) => l,
        _ => Vec::new(),
    };
    let displays = match send_ipc(sock, &IpcRequest::ListDisplays) {
        Ok(IpcResponse::Displays(d)) => d,
        _ => Vec::new(),
    };
    let evdev_count = match send_ipc(sock, &IpcRequest::ListEvdev) {
        Ok(IpcResponse::EvdevDevices { devices, .. }) => devices.len(),
        _ => 0,
    };
    let adb_devices = match send_ipc(sock, &IpcRequest::ListAdbDevices) {
        Ok(IpcResponse::AdbDevices(devs)) => devs,
        _ => Vec::new(),
    };
    let notifs = match send_ipc(sock, &IpcRequest::ListNotifs) {
        Ok(IpcResponse::Notifs(n)) => n,
        _ => Vec::new(),
    };
    Ok(UiSnapshot {
        status,
        qr_url,
        pending_pair,
        discovered,
        paired,
        displays,
        evdev_count,
        adb_devices,
        notifs,
    })
}

fn clip_str(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(2)).collect();
        out.push_str("..");
        out
    }
}

fn hit_test(rects: &[HitRect], px: f64, py: f64) -> Option<UiAction> {
    if px < 0.0 || py < 0.0 {
        return None;
    }
    let (ux, uy) = (px as u32, py as u32);
    rects
        .iter()
        .find(|r| ux >= r.x && ux < r.x + r.w && uy >= r.y && uy < r.y + r.h)
        .map(|r| r.action.clone())
}

/// Renders the 720x460 Catppuccin Mocha 4-tab native Wayland dashboard + hit-test rectangles.
fn render_dashboard(
    snap: &UiSnapshot,
    tab: Tab,
    hovered: Option<&UiAction>,
    w: u32,
    h: u32,
) -> (Vec<u8>, Vec<HitRect>) {
    // Little-endian BGRA Catppuccin Mocha palette
    const BG: [u8; 4] = [0x2e, 0x1e, 0x1e, 0xff];
    const HEADER: [u8; 4] = [0x3b, 0x26, 0x24, 0xff];
    const CARD: [u8; 4] = [0x44, 0x32, 0x31, 0xff];
    const TAB_ACTIVE: [u8; 4] = [0x6e, 0x52, 0x4b, 0xff];
    const BTN: [u8; 4] = [0x5a, 0x47, 0x45, 0xff];
    const BTN_HOVER: [u8; 4] = [0x70, 0x5b, 0x58, 0xff];
    const TEXT: [u8; 4] = [0xf4, 0xd6, 0xcd, 0xff];
    const SUBTEXT: [u8; 4] = [0xc8, 0xad, 0xa6, 0xff];
    const GREEN: [u8; 4] = [0xa1, 0xe3, 0xa6, 0xff];
    const GREEN_BG: [u8; 4] = [0x3f, 0x6b, 0x3f, 0xff];
    const RED_BG: [u8; 4] = [0x42, 0x36, 0x8a, 0xff];
    const BLUE: [u8; 4] = [0xfa, 0xb4, 0x89, 0xff];
    const PEACH: [u8; 4] = [0x87, 0xb3, 0xfa, 0xff];
    const WHITE: [u8; 4] = [0xff, 0xff, 0xff, 0xff];
    const BLACK: [u8; 4] = [0x11, 0x11, 0x11, 0xff];

    let mut buf = vec![0u8; (w * h * 4) as usize];
    let mut hits = Vec::new();

    let fill_rect = |b: &mut [u8], x0: u32, y0: u32, rw: u32, rh: u32, bgra: [u8; 4]| {
        let x1 = (x0 + rw).min(w);
        let y1 = (y0 + rh).min(h);
        for y in y0..y1 {
            for x in x0..x1 {
                let off = ((y * w + x) * 4) as usize;
                b[off..off + 4].copy_from_slice(&bgra);
            }
        }
    };

    let draw_btn = |b: &mut [u8],
                    hs: &mut Vec<HitRect>,
                    x: u32,
                    y: u32,
                    bw: u32,
                    bh: u32,
                    label: &str,
                    base_col: [u8; 4],
                    act: UiAction| {
        let col = if hovered == Some(&act) {
            BTN_HOVER
        } else {
            base_col
        };
        fill_rect(b, x, y, bw, bh, col);
        let lw = (label.len() as u32) * 12;
        let tx = x + bw.saturating_sub(lw) / 2;
        let ty = y + bh.saturating_sub(14) / 2;
        font::draw_text(b, w, h, tx, ty, 2, label, TEXT);
        hs.push(HitRect {
            x,
            y,
            w: bw,
            h: bh,
            action: act,
        });
    };

    fill_rect(&mut buf, 0, 0, w, h, BG);
    fill_rect(&mut buf, 0, 0, w, 46, HEADER);

    let st = &snap.status;
    let pill = if st.peer_count > 0 { GREEN } else { BLUE };
    fill_rect(&mut buf, 18, 15, 16, 16, pill);
    let hdr = clip_str(&format!("TWINDESK V{} - {}", st.version, st.device_name), 52);
    font::draw_text(&mut buf, w, h, 44, 16, 2, &hdr, TEXT);

    // Top 4-tab bar
    let tabs = [
        (Tab::Home, "1 HOME"),
        (Tab::Connect, "2 CONNECT"),
        (Tab::KvmMedia, "3 KVM/MEDIA"),
        (Tab::Activity, "4 ACTIVITY"),
    ];
    let tab_w = (w - 36 - 30) / 4;
    for (i, (t, label)) in tabs.iter().enumerate() {
        let tx = 18 + (i as u32) * (tab_w + 10);
        let col = if *t == tab { TAB_ACTIVE } else { CARD };
        draw_btn(
            &mut buf,
            &mut hits,
            tx,
            56,
            tab_w,
            30,
            label,
            col,
            UiAction::SwitchTab(*t),
        );
    }

    match tab {
        Tab::Home => {
            // Left status panel
            fill_rect(&mut buf, 18, 98, 434, 150, CARD);
            let lan = if st.lan_addrs.is_empty() {
                "127.0.0.1".to_string()
            } else {
                st.lan_addrs[0].clone()
            };
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                110,
                2,
                &clip_str(&format!("LAN: {lan}  WSS: {}", st.v1_wss_addr), 33),
                TEXT,
            );
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                134,
                2,
                &clip_str(&format!("QUIC: {}  MODE: {:?}", st.listen_addr, st.mode), 33),
                SUBTEXT,
            );
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                158,
                2,
                &format!(
                    "PEERS: {}  RX FILES: {}  KVM: {}M/{}K",
                    st.peer_count, st.received_files, st.rx_kvm_moves, st.rx_kvm_keys
                ),
                TEXT,
            );
            if let Some(ref ph) = st.phone {
                let bat = ph.battery.map_or_else(|| "?".into(), |b| format!("{b}%"));
                let p_line = clip_str(
                    &format!(
                        "PHONE: {} ({}) BAT {}{}",
                        ph.name,
                        if ph.connected { "ON" } else { "OFF" },
                        bat,
                        if ph.charging { "+" } else { "" }
                    ),
                    33,
                );
                font::draw_text(
                    &mut buf,
                    w,
                    h,
                    30,
                    182,
                    2,
                    &p_line,
                    if ph.connected { GREEN } else { PEACH },
                );
            } else {
                font::draw_text(
                    &mut buf,
                    w,
                    h,
                    30,
                    182,
                    2,
                    "PHONE: SCAN QR ON RIGHT TO PAIR",
                    PEACH,
                );
            }
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                210,
                2,
                &clip_str(&st.stack_summary, 33),
                SUBTEXT,
            );

            // Right QR code card (native Wayland pixel matrix!)
            fill_rect(&mut buf, 464, 98, 238, 244, CARD);
            font::draw_text(&mut buf, w, h, 492, 108, 2, "SCAN WITH PHONE", TEXT);
            if let Some(mat) = qr::encode_text(&snap.qr_url) {
                let quiet = 3usize;
                let total_mods = mat.size + quiet * 2;
                let scale = (200 / total_mods).max(2);
                let box_px = (total_mods * scale) as u32;
                let qx = 464 + (238u32.saturating_sub(box_px)) / 2;
                let qy = 132 + (200u32.saturating_sub(box_px)) / 2;
                fill_rect(&mut buf, qx, qy, box_px, box_px, WHITE);
                for my in 0..mat.size {
                    for mx in 0..mat.size {
                        if mat.get(mx, my) {
                            fill_rect(
                                &mut buf,
                                qx + ((mx + quiet) * scale) as u32,
                                qy + ((my + quiet) * scale) as u32,
                                scale as u32,
                                scale as u32,
                                BLACK,
                            );
                        }
                    }
                }
            } else {
                font::draw_text(&mut buf, w, h, 494, 210, 2, "NO LAN IP READY", PEACH);
            }

            // Bottom-left: Interactive incoming pairing banner OR quick guide
            fill_rect(&mut buf, 18, 260, 434, 82, CARD);
            if let Some(ref req) = snap.pending_pair {
                font::draw_text(
                    &mut buf,
                    w,
                    h,
                    30,
                    270,
                    2,
                    &clip_str(&format!("PAIR: {} ({}) CODE {}", req.name, req.os, req.code), 33),
                    GREEN,
                );
                draw_btn(
                    &mut buf,
                    &mut hits,
                    30,
                    298,
                    180,
                    34,
                    "ALLOW [A]",
                    GREEN_BG,
                    UiAction::AllowPair,
                );
                draw_btn(
                    &mut buf,
                    &mut hits,
                    226,
                    298,
                    180,
                    34,
                    "DENY [D]",
                    RED_BG,
                    UiAction::DenyPair,
                );
            } else {
                font::draw_text(&mut buf, w, h, 30, 274, 2, "PURE RUST ZERO-GC DESKTOP", BLUE);
                font::draw_text(
                    &mut buf,
                    w,
                    h,
                    30,
                    300,
                    2,
                    "KEYS: 1-4 TABS  R REFRESH  M MEDIA",
                    SUBTEXT,
                );
            }
        }
        Tab::Connect => {
            fill_rect(&mut buf, 18, 98, w - 36, 118, CARD);
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                108,
                2,
                &format!("NEARBY LAN DEVICES ({})", snap.discovered.len()),
                BLUE,
            );
            if snap.discovered.is_empty() {
                font::draw_text(&mut buf, w, h, 30, 140, 2, "NO NEARBY LAN PEERS YET", SUBTEXT);
            } else {
                for (i, d) in snap.discovered.iter().take(3).enumerate() {
                    let line = clip_str(&format!("{} ({}) @ {}", d.name, d.os, d.addr), 42);
                    font::draw_text(&mut buf, w, h, 30, 134 + (i as u32) * 24, 2, &line, TEXT);
                }
                draw_btn(
                    &mut buf,
                    &mut hits,
                    556,
                    106,
                    136,
                    30,
                    "INVITE #1",
                    BTN,
                    UiAction::InviteFirst,
                );
            }

            fill_rect(&mut buf, 18, 228, w - 36, 114, CARD);
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                238,
                2,
                &format!(
                    "SAVED PAIRED ({})   USB ADB ({})",
                    snap.paired.len(),
                    snap.adb_devices.len()
                ),
                GREEN,
            );
            if snap.paired.is_empty() {
                font::draw_text(&mut buf, w, h, 30, 270, 2, "NO PAIRED DEVICES SAVED", SUBTEXT);
            } else {
                for (i, p) in snap.paired.iter().take(3).enumerate() {
                    let line = clip_str(&format!("{} ({}) {}", p.name, p.os, p.last_addr), 42);
                    font::draw_text(&mut buf, w, h, 30, 264 + (i as u32) * 24, 2, &line, TEXT);
                }
                draw_btn(
                    &mut buf,
                    &mut hits,
                    556,
                    236,
                    136,
                    30,
                    "FORGET #1",
                    RED_BG,
                    UiAction::ForgetFirst,
                );
            }
        }
        Tab::KvmMedia => {
            fill_rect(&mut buf, 18, 98, w - 36, 124, CARD);
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                110,
                2,
                &format!(
                    "KVM PHASE: {:?}   CAPTURE: {}",
                    st.kvm_phase,
                    if st.kvm_capture_enabled { "ON" } else { "OFF" }
                ),
                if st.kvm_capture_enabled { GREEN } else { PEACH },
            );
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                136,
                2,
                &format!(
                    "EVDEV DEVICES: {}   RX: {} MOVES / {} KEYS",
                    snap.evdev_count, st.rx_kvm_moves, st.rx_kvm_keys
                ),
                TEXT,
            );
            let disp_summary = if snap.displays.is_empty() {
                "DISPLAYS: NONE DETECTED".to_string()
            } else {
                snap.displays
                    .iter()
                    .take(2)
                    .map(|d| format!("{} {}X{}", d.name, d.width, d.height))
                    .collect::<Vec<_>>()
                    .join("  ")
            };
            font::draw_text(&mut buf, w, h, 30, 162, 2, &clip_str(&disp_summary, 52), SUBTEXT);
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                188,
                2,
                "EMERGENCY UNGRAB: CTRL+ALT+META+ESC",
                BLUE,
            );

            fill_rect(&mut buf, 18, 234, w - 36, 108, CARD);
            let media_txt = if st.media_running {
                format!("ISOLATED MEDIA WORKER: RUNNING (PID {})", st.media_pid.unwrap_or(0))
            } else {
                "ISOLATED MEDIA WORKER: STOPPED (MEMFD SHMRING READY)".into()
            };
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                250,
                2,
                &clip_str(&media_txt, 52),
                if st.media_running { GREEN } else { PEACH },
            );
            draw_btn(
                &mut buf,
                &mut hits,
                30,
                288,
                260,
                36,
                if st.kvm_capture_enabled {
                    "STOP KVM CAPTURE [K]"
                } else {
                    "START KVM CAPTURE [K]"
                },
                BTN,
                UiAction::ToggleKvm,
            );
            draw_btn(
                &mut buf,
                &mut hits,
                310,
                288,
                260,
                36,
                if st.media_running {
                    "STOP MEDIA WORKER [M]"
                } else {
                    "START MEDIA WORKER [M]"
                },
                BTN,
                UiAction::ToggleMedia,
            );
        }
        Tab::Activity => {
            fill_rect(&mut buf, 18, 98, w - 36, 118, CARD);
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                108,
                2,
                &format!("CLIPBOARD HISTORY ({})", st.clip_history.len()),
                BLUE,
            );
            draw_btn(
                &mut buf,
                &mut hits,
                556,
                106,
                136,
                28,
                "CLEAR [C]",
                BTN,
                UiAction::ClearClip,
            );
            if st.clip_history.is_empty() {
                font::draw_text(&mut buf, w, h, 30, 142, 2, "CLIPBOARD HISTORY EMPTY", SUBTEXT);
            } else {
                for (i, item) in st.clip_history.iter().take(3).enumerate() {
                    font::draw_text(
                        &mut buf,
                        w,
                        h,
                        30,
                        138 + (i as u32) * 24,
                        2,
                        &clip_str(item, 52),
                        TEXT,
                    );
                }
            }

            fill_rect(&mut buf, 18, 228, w - 36, 114, CARD);
            font::draw_text(
                &mut buf,
                w,
                h,
                30,
                238,
                2,
                &format!("PHONE NOTIFICATIONS ({})", snap.notifs.len()),
                GREEN,
            );
            if snap.notifs.is_empty() {
                font::draw_text(&mut buf, w, h, 30, 272, 2, "NO PHONE NOTIFICATIONS YET", SUBTEXT);
            } else {
                for (i, n) in snap.notifs.iter().take(3).enumerate() {
                    let line = clip_str(&format!("[{}] {}: {}", n.app_name, n.title, n.body), 52);
                    font::draw_text(&mut buf, w, h, 30, 266 + (i as u32) * 24, 2, &line, TEXT);
                }
            }
        }
    }

    // Bottom persistent action bar
    draw_btn(&mut buf, &mut hits, 18, 404, 160, 38, "REFRESH [R]", BTN, UiAction::Refresh);
    draw_btn(
        &mut buf,
        &mut hits,
        192,
        404,
        168,
        38,
        if st.media_running { "STOP MEDIA" } else { "START MEDIA" },
        BTN,
        UiAction::ToggleMedia,
    );
    draw_btn(
        &mut buf,
        &mut hits,
        374,
        404,
        160,
        38,
        if st.kvm_capture_enabled { "KVM: ON [K]" } else { "KVM: OFF [K]" },
        BTN,
        UiAction::ToggleKvm,
    );
    draw_btn(&mut buf, &mut hits, 548, 404, 154, 38, "CLOSE [Q]", BTN, UiAction::Close);

    (buf, hits)
}

#[cfg(target_os = "linux")]
mod wayland_window {
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
    use std::path::Path;
    use std::time::Instant;

    use wayland_client::protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    };
    use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

    use super::{
        HitRect, IpcRequest, Tab, UiAction, UiSnapshot, WIN_H, WIN_W, fetch_snapshot, hit_test,
        render_dashboard, send_ipc,
    };

    const BTN_LEFT: u32 = 0x110;
    const KEY_ESC: u32 = 1;
    const KEY_1: u32 = 2;
    const KEY_2: u32 = 3;
    const KEY_3: u32 = 4;
    const KEY_4: u32 = 5;
    const KEY_Q: u32 = 16;
    const KEY_R: u32 = 19;
    const KEY_A: u32 = 30;
    const KEY_D: u32 = 32;
    const KEY_K: u32 = 37;
    const KEY_C: u32 = 46;
    const KEY_M: u32 = 50;

    struct UiState {
        compositor: Option<wl_compositor::WlCompositor>,
        shm: Option<wl_shm::WlShm>,
        wm_base: Option<xdg_wm_base::XdgWmBase>,
        seat: Option<wl_seat::WlSeat>,
        pointer: Option<wl_pointer::WlPointer>,
        keyboard: Option<wl_keyboard::WlKeyboard>,
        configured: bool,
        closed: bool,
        cursor_x: f64,
        cursor_y: f64,
        hits: Vec<HitRect>,
        hovered: Option<UiAction>,
        pending_action: Option<UiAction>,
        needs_redraw: bool,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for UiState {
        fn event(
            state: &mut Self,
            reg: &wl_registry::WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                match interface.as_str() {
                    "wl_compositor" => {
                        state.compositor = Some(reg.bind(name, version.min(5), qh, ()));
                    }
                    "wl_shm" => state.shm = Some(reg.bind(name, 1, qh, ())),
                    "xdg_wm_base" => state.wm_base = Some(reg.bind(name, version.min(3), qh, ())),
                    "wl_seat" => state.seat = Some(reg.bind(name, version.min(5), qh, ())),
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<wl_seat::WlSeat, ()> for UiState {
        fn event(
            state: &mut Self,
            seat: &wl_seat::WlSeat,
            event: wl_seat::Event,
            _: &(),
            _: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(caps),
            } = event
            {
                if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                }
                if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(qh, ()));
                }
            }
        }
    }

    impl Dispatch<wl_pointer::WlPointer, ()> for UiState {
        fn event(
            state: &mut Self,
            _: &wl_pointer::WlPointer,
            event: wl_pointer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_pointer::Event::Motion {
                    surface_x,
                    surface_y,
                    ..
                } => {
                    state.cursor_x = surface_x;
                    state.cursor_y = surface_y;
                    let next = hit_test(&state.hits, surface_x, surface_y);
                    if next != state.hovered {
                        state.hovered = next;
                        state.needs_redraw = true;
                    }
                }
                wl_pointer::Event::Leave { .. } => {
                    if state.hovered.is_some() {
                        state.hovered = None;
                        state.needs_redraw = true;
                    }
                }
                wl_pointer::Event::Button {
                    button,
                    state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                    ..
                } if button == BTN_LEFT => {
                    if let Some(act) = hit_test(&state.hits, state.cursor_x, state.cursor_y) {
                        state.pending_action = Some(act);
                    }
                }
                _ => {}
            }
        }
    }

    impl Dispatch<wl_keyboard::WlKeyboard, ()> for UiState {
        fn event(
            state: &mut Self,
            _: &wl_keyboard::WlKeyboard,
            event: wl_keyboard::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } = event
            {
                match key {
                    KEY_ESC | KEY_Q => state.pending_action = Some(UiAction::Close),
                    KEY_1 => state.pending_action = Some(UiAction::SwitchTab(Tab::Home)),
                    KEY_2 => state.pending_action = Some(UiAction::SwitchTab(Tab::Connect)),
                    KEY_3 => state.pending_action = Some(UiAction::SwitchTab(Tab::KvmMedia)),
                    KEY_4 => state.pending_action = Some(UiAction::SwitchTab(Tab::Activity)),
                    KEY_R => state.pending_action = Some(UiAction::Refresh),
                    KEY_M => state.pending_action = Some(UiAction::ToggleMedia),
                    KEY_K => state.pending_action = Some(UiAction::ToggleKvm),
                    KEY_A => state.pending_action = Some(UiAction::AllowPair),
                    KEY_D => state.pending_action = Some(UiAction::DenyPair),
                    KEY_C => state.pending_action = Some(UiAction::ClearClip),
                    _ => {}
                }
            }
        }
    }

    impl Dispatch<xdg_wm_base::XdgWmBase, ()> for UiState {
        fn event(
            _: &mut Self,
            wm: &xdg_wm_base::XdgWmBase,
            event: xdg_wm_base::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_wm_base::Event::Ping { serial } = event {
                wm.pong(serial);
            }
        }
    }

    impl Dispatch<xdg_surface::XdgSurface, ()> for UiState {
        fn event(
            state: &mut Self,
            surf: &xdg_surface::XdgSurface,
            event: xdg_surface::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_surface::Event::Configure { serial } = event {
                surf.ack_configure(serial);
                state.configured = true;
            }
        }
    }

    impl Dispatch<xdg_toplevel::XdgToplevel, ()> for UiState {
        fn event(
            state: &mut Self,
            _: &xdg_toplevel::XdgToplevel,
            event: xdg_toplevel::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let xdg_toplevel::Event::Close = event {
                state.closed = true;
            }
        }
    }

    delegate_noop!(UiState: ignore wl_compositor::WlCompositor);
    delegate_noop!(UiState: ignore wl_surface::WlSurface);
    delegate_noop!(UiState: ignore wl_shm::WlShm);
    delegate_noop!(UiState: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(UiState: ignore wl_buffer::WlBuffer);

    fn create_memfd(pixels: &[u8]) -> Result<OwnedFd, String> {
        let name = c"twindesk-ui-shm";
        // SAFETY: `memfd_create` creates an anonymous RAM-backed FD with `MFD_CLOEXEC`.
        let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // SAFETY: `raw` is a newly created valid file descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let mut file = File::from(owned);
        file.write_all(pixels).map_err(|e| e.to_string())?;
        Ok(OwnedFd::from(file))
    }

    fn commit_frame(
        shm: &wl_shm::WlShm,
        surf: &wl_surface::WlSurface,
        qh: &QueueHandle<UiState>,
        pixels: &[u8],
    ) -> Result<(wl_shm_pool::WlShmPool, wl_buffer::WlBuffer), String> {
        let fd = create_memfd(pixels)?;
        let pool = shm.create_pool(fd.as_fd(), pixels.len() as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            WIN_W as i32,
            WIN_H as i32,
            (WIN_W * 4) as i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        surf.attach(Some(&buffer), 0, 0);
        surf.damage_buffer(0, 0, WIN_W as i32, WIN_H as i32);
        surf.commit();
        Ok((pool, buffer))
    }

    pub fn open_native_window(
        sock: &Path,
        mut snap: UiSnapshot,
        auto_close_after_configure: bool,
    ) -> Result<usize, String> {
        let conn = Connection::connect_to_env().map_err(|e| format!("wayland: {e}"))?;
        let mut queue = conn.new_event_queue::<UiState>();
        let qh = queue.handle();
        let _reg = conn.display().get_registry(&qh, ());

        let mut state = UiState {
            compositor: None,
            shm: None,
            wm_base: None,
            seat: None,
            pointer: None,
            keyboard: None,
            configured: false,
            closed: false,
            cursor_x: 0.0,
            cursor_y: 0.0,
            hits: Vec::new(),
            hovered: None,
            pending_action: None,
            needs_redraw: false,
        };
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;

        let (Some(comp), Some(shm), Some(wm)) = (
            state.compositor.clone(),
            state.shm.clone(),
            state.wm_base.clone(),
        ) else {
            return Err("Wayland compositor missing xdg_wm_base or wl_shm".into());
        };

        let title = format!(
            "TwinDesk v{} — {}",
            snap.status.version, snap.status.device_name
        );
        let surf = comp.create_surface(&qh, ());
        let xdg_surf = wm.get_xdg_surface(&surf, &qh, ());
        let toplevel = xdg_surf.get_toplevel(&qh, ());
        toplevel.set_title(title);
        toplevel.set_app_id("org.twindesk.TwinDesk".to_string());
        surf.commit();

        while !state.configured && !state.closed {
            queue
                .blocking_dispatch(&mut state)
                .map_err(|e| e.to_string())?;
        }

        let mut tab = Tab::Home;
        let (pixels, hits) = render_dashboard(&snap, tab, state.hovered.as_ref(), WIN_W, WIN_H);
        state.hits = hits;
        let frame_bytes = pixels.len();
        let mut _active_buf = Some(commit_frame(&shm, &surf, &qh, &pixels)?);
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;

        if auto_close_after_configure {
            return Ok(frame_bytes);
        }

        let mut last_poll = Instant::now();
        while !state.closed {
            let _ = queue.flush();
            if let Some(guard) = queue.prepare_read() {
                let mut pfd = libc::pollfd {
                    fd: guard.connection_fd().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: Polling valid Wayland socket fd for up to 500ms so incoming pairing alerts auto-refresh.
                let rc = unsafe { libc::poll(&mut pfd, 1, 500) };
                if rc > 0 {
                    let _ = guard.read();
                } else {
                    drop(guard);
                }
            }
            let _ = queue.dispatch_pending(&mut state);

            if last_poll.elapsed().as_millis() >= 1000 {
                last_poll = Instant::now();
                if let Ok(next) = fetch_snapshot(sock) {
                    snap = next;
                    state.needs_redraw = true;
                }
            }

            if let Some(action) = state.pending_action.take() {
                match action {
                    UiAction::Close => {
                        state.closed = true;
                        break;
                    }
                    UiAction::SwitchTab(t) => {
                        tab = t;
                        state.needs_redraw = true;
                    }
                    UiAction::Refresh => {
                        if let Ok(next) = fetch_snapshot(sock) {
                            snap = next;
                            state.needs_redraw = true;
                        }
                    }
                    UiAction::AllowPair => {
                        let _ = send_ipc(sock, &IpcRequest::RespondPair { allow: true });
                        if let Ok(next) = fetch_snapshot(sock) {
                            snap = next;
                            state.needs_redraw = true;
                        }
                    }
                    UiAction::DenyPair => {
                        let _ = send_ipc(sock, &IpcRequest::RespondPair { allow: false });
                        if let Ok(next) = fetch_snapshot(sock) {
                            snap = next;
                            state.needs_redraw = true;
                        }
                    }
                    UiAction::InviteFirst => {
                        if let Some(first) = snap.discovered.first() {
                            let _ = send_ipc(
                                sock,
                                &IpcRequest::InvitePeer {
                                    device_id: first.device_id.clone(),
                                },
                            );
                        }
                    }
                    UiAction::ForgetFirst => {
                        if let Some(first) = snap.paired.first() {
                            let _ = send_ipc(
                                sock,
                                &IpcRequest::ForgetPaired {
                                    id: first.id.clone(),
                                },
                            );
                            if let Ok(next) = fetch_snapshot(sock) {
                                snap = next;
                                state.needs_redraw = true;
                            }
                        }
                    }
                    UiAction::ToggleKvm => {
                        let _ = send_ipc(
                            sock,
                            &IpcRequest::SetKvmConfig {
                                enabled: !snap.status.kvm_capture_enabled,
                                edge: "right".into(),
                                resistance_px: 16,
                                cursor_locked: false,
                            },
                        );
                        if let Ok(next) = fetch_snapshot(sock) {
                            snap = next;
                            state.needs_redraw = true;
                        }
                    }
                    UiAction::ToggleMedia => {
                        let req = if snap.status.media_running {
                            IpcRequest::StopMedia
                        } else {
                            IpcRequest::StartMedia { target_fps: 60 }
                        };
                        let _ = send_ipc(sock, &req);
                        if let Ok(next) = fetch_snapshot(sock) {
                            snap = next;
                            state.needs_redraw = true;
                        }
                    }
                    UiAction::ClearClip => {
                        let _ = send_ipc(sock, &IpcRequest::ClearClipHistory);
                        if let Ok(next) = fetch_snapshot(sock) {
                            snap = next;
                            state.needs_redraw = true;
                        }
                    }
                }
            }

            if state.needs_redraw {
                state.needs_redraw = false;
                let (pixels, hits) =
                    render_dashboard(&snap, tab, state.hovered.as_ref(), WIN_W, WIN_H);
                state.hits = hits;
                _active_buf = Some(commit_frame(&shm, &surf, &qh, &pixels)?);
                let _ = queue.flush();
            }
        }
        Ok(frame_bytes)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    twindesk_os::harden_process();

    let mut args = env::args().skip(1);
    let mut root = None;
    let mut once = false;
    let mut tray_mode = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--root" => root = args.next().map(PathBuf::from),
            "--once" => once = true,
            "--tray" => tray_mode = true,
            _ => {}
        }
    }

    let paths = match root {
        Some(dir) => AppPaths::from_root(&dir),
        None => AppPaths::resolve(),
    };
    let sock = paths.control_socket();
    let snap = fetch_snapshot(&sock)?;

    #[cfg(target_os = "linux")]
    if tray_mode {
        let title = format!("TwinDesk v{}", snap.status.version);
        let tip = format!(
            "{} — {} peer(s), QUIC {}",
            snap.status.device_name, snap.status.peer_count, snap.status.listen_addr
        );
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(tray::run_tray(title, tip, sock, once))?;
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        let peer_count = snap.status.peer_count;
        let bytes = wayland_window::open_native_window(&sock, snap, once)?;
        if once {
            println!(
                "twindesk-ui native Wayland frame committed ({WIN_W}x{WIN_H}, {bytes} bytes shm, 4-tab+QR, peer_count={peer_count})"
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (once, tray_mode, sock);
        println!(
            "TwinDesk v{} ({})",
            snap.status.version, snap.status.device_name
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use twindesk_core::config::SessionMode;
    use twindesk_core::ipc::KvmPhase;

    #[test]
    fn multitab_dashboard_renders_qr_and_pairing_buttons() {
        let snap = UiSnapshot {
            status: DaemonStatus {
                version: "4.0.0-alpha.1".into(),
                device_id: "dev1".into(),
                device_name: "enigma".into(),
                fingerprint: "0123456789abcdef0123456789abcdef".into(),
                listen_addr: "127.0.0.1:47800".into(),
                v1_wss_addr: "0.0.0.0:47800".into(),
                lan_addrs: vec!["203.0.113.5".into()],
                discovery_ok: true,
                discovery_error: String::new(),
                mode: SessionMode::Exclusive,
                kvm_phase: KvmPhase::Home,
                kvm_capture_enabled: false,
                peer_count: 1,
                phone: None,
                hub_state_json: None,
                last_clip_preview: None,
                clip_history: vec!["hello world".into()],
                received_files: 2,
                rx_kvm_moves: 10,
                rx_kvm_keys: 4,
                media_running: true,
                media_pid: Some(4242),
                stack_summary: "linux/Wayland desktop=sway:wlroots:swayfx".into(),
            },
            qr_url: "twindesk://pair?id=dev1&n=enigma&a=203.0.113.5&p=47800&k=0123456789abcdef"
                .into(),
            pending_pair: Some(PendingPairInfo {
                id: "ph1".into(),
                name: "Pixel 9".into(),
                os: "android".into(),
                code: "615146".into(),
                is_qr: true,
                client_confirmed: true,
                host_allowed: false,
            }),
            discovered: vec![],
            paired: vec![],
            displays: vec![],
            evdev_count: 3,
            adb_devices: vec![],
            notifs: vec![],
        };
        let (frame, hits) =
            render_dashboard(&snap, Tab::Home, Some(&UiAction::Refresh), WIN_W, WIN_H);
        assert_eq!(frame.len(), (WIN_W * WIN_H * 4) as usize);
        // Verify white QR quiet-zone pixels and interactive ALLOW/DENY hit boxes exist.
        let white_px = frame
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px == [0xff, 0xff, 0xff, 0xff])
            .count();
        assert!(white_px > 5000, "expected native QR matrix pixels");
        assert_eq!(hit_test(&hits, 80.0, 310.0), Some(UiAction::AllowPair));
        assert_eq!(hit_test(&hits, 280.0, 310.0), Some(UiAction::DenyPair));
        assert_eq!(hit_test(&hits, 80.0, 420.0), Some(UiAction::Refresh));
        assert_eq!(hit_test(&hits, 600.0, 420.0), Some(UiAction::Close));
    }
}
