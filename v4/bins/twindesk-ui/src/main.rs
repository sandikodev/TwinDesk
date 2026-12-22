// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-GC, on-demand native desktop UI (`twindesk-ui`):
//! - Speaks binary `postcard` over `0600` Unix socket to `twindeskd` (zero localhost HTTP/CSRF).
//! - Renders a crisp native Wayland `xdg_shell` + `wl_shm` (`memfd`) status dashboard with
//!   embedded 5x7 bitmap text and interactive pointer/keyboard buttons (REFRESH, MEDIA, CLOSE).
//! - Also provides `--tray` (native Freedesktop `org.kde.StatusNotifierItem` via `zbus`) and
//!   `--once` for deterministic live/CI verification.

mod font;
#[cfg(target_os = "linux")]
mod tray;

use std::env;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use twindesk_core::ipc::{
    DaemonStatus, IpcRequest, IpcResponse, MAX_IPC_FRAME, decode_frame, encode_frame,
};
use twindesk_core::xdg::AppPaths;

const WIN_W: u32 = 560;
const WIN_H: u32 = 340;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UiAction {
    Refresh,
    ToggleMedia,
    Close,
}

#[derive(Clone, Copy, Debug)]
struct ButtonRect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    action: UiAction,
}

const BUTTONS: [ButtonRect; 3] = [
    ButtonRect {
        x: 18,
        y: 288,
        w: 150,
        h: 34,
        action: UiAction::Refresh,
    },
    ButtonRect {
        x: 184,
        y: 288,
        w: 192,
        h: 34,
        action: UiAction::ToggleMedia,
    },
    ButtonRect {
        x: 392,
        y: 288,
        w: 150,
        h: 34,
        action: UiAction::Close,
    },
];

fn hit_test_button(px: f64, py: f64) -> Option<UiAction> {
    if px < 0.0 || py < 0.0 {
        return None;
    }
    let (ux, uy) = (px as u32, py as u32);
    BUTTONS
        .iter()
        .find(|b| ux >= b.x && ux < b.x + b.w && uy >= b.y && uy < b.y + b.h)
        .map(|b| b.action)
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

fn fetch_status(sock: &Path) -> Result<DaemonStatus, String> {
    match send_ipc(sock, &IpcRequest::GetStatus)? {
        IpcResponse::Status(s) => Ok(s),
        IpcResponse::Error(e) => Err(e),
        other => Err(format!("unexpected IPC reply: {other:?}")),
    }
}

fn wrap_two_lines(s: &str, max_chars: usize) -> (String, String) {
    if s.len() <= max_chars {
        return (s.to_string(), String::new());
    }
    let cut = s[..max_chars].rfind(' ').unwrap_or(max_chars);
    let first = s[..cut].trim().to_string();
    let rest = s[cut..].trim();
    let second = if rest.len() > max_chars {
        format!("{}..", &rest[..max_chars.saturating_sub(2)])
    } else {
        rest.to_string()
    };
    (first, second)
}

/// Renders a readable dark Catppuccin Mocha ARGB8888 dashboard directly into a byte buffer.
fn render_status_argb(status: &DaemonStatus, hovered: Option<UiAction>, w: u32, h: u32) -> Vec<u8> {
    // Little-endian BGRA palette (Catppuccin Mocha)
    const BG: [u8; 4] = [0x2e, 0x1e, 0x1e, 0xff];
    const HEADER: [u8; 4] = [0x3b, 0x26, 0x24, 0xff];
    const CARD: [u8; 4] = [0x44, 0x32, 0x31, 0xff];
    const BTN: [u8; 4] = [0x5a, 0x47, 0x45, 0xff];
    const BTN_HOVER: [u8; 4] = [0x70, 0x5b, 0x58, 0xff];
    const TEXT: [u8; 4] = [0xf4, 0xd6, 0xcd, 0xff];
    const SUBTEXT: [u8; 4] = [0xc8, 0xad, 0xa6, 0xff];
    const GREEN: [u8; 4] = [0xa1, 0xe3, 0xa6, 0xff];
    const BLUE: [u8; 4] = [0xfa, 0xb4, 0x89, 0xff];
    const PEACH: [u8; 4] = [0x87, 0xb3, 0xfa, 0xff];

    let mut buf = vec![0u8; (w * h * 4) as usize];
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

    fill_rect(&mut buf, 0, 0, w, h, BG);
    fill_rect(&mut buf, 0, 0, w, 46, HEADER);

    let pill = if status.peer_count > 0 { GREEN } else { BLUE };
    fill_rect(&mut buf, 18, 15, 16, 16, pill);
    let hdr = format!("TWINDESK V{} - {}", status.version, status.device_name);
    font::draw_text(&mut buf, w, h, 44, 16, 2, &hdr, TEXT);

    // Card 1: Identity & QUIC
    fill_rect(&mut buf, 18, 60, w - 36, 62, CARD);
    let fp_short = &status.fingerprint[..status.fingerprint.len().min(16)];
    let l1 = format!("QUIC: {}  MODE: {:?}", status.listen_addr, status.mode);
    let l2 = format!("FP: {}..  KVM: {:?}", fp_short, status.kvm_phase);
    font::draw_text(&mut buf, w, h, 30, 72, 2, &l1, TEXT);
    font::draw_text(&mut buf, w, h, 30, 96, 2, &l2, SUBTEXT);

    // Card 2: Peers, KVM & Media
    fill_rect(&mut buf, 18, 134, w - 36, 62, CARD);
    let l3 = format!(
        "PEERS: {}  RX FILES: {}  KVM: {}M/{}K",
        status.peer_count, status.received_files, status.rx_kvm_moves, status.rx_kvm_keys
    );
    let media_txt = if status.media_running {
        format!("MEDIA: RUNNING (PID {})", status.media_pid.unwrap_or(0))
    } else {
        "MEDIA: STOPPED (ISOLATED WORKER)".into()
    };
    font::draw_text(&mut buf, w, h, 30, 146, 2, &l3, TEXT);
    font::draw_text(
        &mut buf,
        w,
        h,
        30,
        170,
        2,
        &media_txt,
        if status.media_running { GREEN } else { PEACH },
    );

    // Card 3: Native Stack (wrapped cleanly within card padding)
    fill_rect(&mut buf, 18, 208, w - 36, 68, CARD);
    let (s1, s2) = wrap_two_lines(&status.stack_summary, 40);
    font::draw_text(&mut buf, w, h, 30, 220, 2, &s1, SUBTEXT);
    if !s2.is_empty() {
        font::draw_text(&mut buf, w, h, 30, 244, 2, &s2, SUBTEXT);
    }

    // Bottom interactive buttons (horizontally centered labels)
    for btn in BUTTONS {
        let color = if hovered == Some(btn.action) {
            BTN_HOVER
        } else {
            BTN
        };
        fill_rect(&mut buf, btn.x, btn.y, btn.w, btn.h, color);
        let label = match btn.action {
            UiAction::Refresh => "REFRESH [R]",
            UiAction::ToggleMedia => {
                if status.media_running {
                    "STOP MEDIA [M]"
                } else {
                    "START MEDIA [M]"
                }
            }
            UiAction::Close => "CLOSE [Q]",
        };
        let label_w = (label.len() as u32) * 12;
        let tx = btn.x + btn.w.saturating_sub(label_w) / 2;
        font::draw_text(&mut buf, w, h, tx, btn.y + 10, 2, label, TEXT);
    }

    buf
}

#[cfg(target_os = "linux")]
mod wayland_window {
    use std::fs::File;
    use std::io::Write;
    use std::os::fd::{AsFd, FromRawFd, OwnedFd};
    use std::path::Path;

    use wayland_client::protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    };
    use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, delegate_noop};
    use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

    use super::{DaemonStatus, IpcRequest, UiAction, WIN_H, WIN_W, fetch_status, hit_test_button, render_status_argb, send_ipc};

    const BTN_LEFT: u32 = 0x110;
    const KEY_ESC: u32 = 1;
    const KEY_Q: u32 = 16;
    const KEY_R: u32 = 19;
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
                    "wl_compositor" => state.compositor = Some(reg.bind(name, version.min(5), qh, ())),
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
                    let next = hit_test_button(surface_x, surface_y);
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
                    if let Some(act) = hit_test_button(state.cursor_x, state.cursor_y) {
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
                    KEY_R => state.pending_action = Some(UiAction::Refresh),
                    KEY_M => state.pending_action = Some(UiAction::ToggleMedia),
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
        mut status: DaemonStatus,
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

        let title = format!("TwinDesk v{} — {}", status.version, status.device_name);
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

        let pixels = render_status_argb(&status, state.hovered, WIN_W, WIN_H);
        let frame_bytes = pixels.len();
        let mut _active_buf = Some(commit_frame(&shm, &surf, &qh, &pixels)?);
        queue.roundtrip(&mut state).map_err(|e| e.to_string())?;

        if auto_close_after_configure {
            return Ok(frame_bytes);
        }

        while !state.closed {
            queue
                .blocking_dispatch(&mut state)
                .map_err(|e| e.to_string())?;

            if let Some(action) = state.pending_action.take() {
                match action {
                    UiAction::Close => {
                        state.closed = true;
                        break;
                    }
                    UiAction::Refresh => {
                        if let Ok(next) = fetch_status(sock) {
                            status = next;
                            state.needs_redraw = true;
                        }
                    }
                    UiAction::ToggleMedia => {
                        let req = if status.media_running {
                            IpcRequest::StopMedia
                        } else {
                            IpcRequest::StartMedia { target_fps: 60 }
                        };
                        let _ = send_ipc(sock, &req);
                        if let Ok(next) = fetch_status(sock) {
                            status = next;
                            state.needs_redraw = true;
                        }
                    }
                }
            }

            if state.needs_redraw {
                state.needs_redraw = false;
                let pixels = render_status_argb(&status, state.hovered, WIN_W, WIN_H);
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
        rt.block_on(tray::run_tray(title, tip, sock, once))?;
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        let peer_count = status.peer_count;
        let bytes = wayland_window::open_native_window(&sock, status, once)?;
        if once {
            println!(
                "twindesk-ui native Wayland frame committed ({WIN_W}x{WIN_H}, {bytes} bytes shm, text+buttons, peer_count={peer_count})"
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (once, tray_mode, sock);
        println!("TwinDesk v{} ({})", status.version, status.device_name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use twindesk_core::config::SessionMode;
    use twindesk_core::ipc::KvmPhase;

    #[test]
    fn bitmap_dashboard_and_button_hit_testing() {
        let st = DaemonStatus {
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
            clip_history: vec![],
            received_files: 2,
            rx_kvm_moves: 10,
            rx_kvm_keys: 4,
            media_running: true,
            media_pid: Some(4242),
            stack_summary: "linux/Wayland desktop=sway:wlroots:swayfx".into(),
        };
        let frame = render_status_argb(&st, Some(UiAction::Refresh), WIN_W, WIN_H);
        assert_eq!(frame.len(), (WIN_W * WIN_H * 4) as usize);
        // Verify crisp foreground text pixels were painted (TEXT = [0xf4, 0xd6, 0xcd, 0xff])
        let text_pixels = frame
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px == [0xf4, 0xd6, 0xcd, 0xff])
            .count();
        assert!(text_pixels > 500, "expected rendered bitmap text pixels");

        assert_eq!(hit_test_button(30.0, 300.0), Some(UiAction::Refresh));
        assert_eq!(hit_test_button(220.0, 300.0), Some(UiAction::ToggleMedia));
        assert_eq!(hit_test_button(420.0, 300.0), Some(UiAction::Close));
        assert_eq!(hit_test_button(5.0, 5.0), None);
    }
}
