// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust native Wayland display enumeration (`wl_output` + `xdg_output_v1`)
//! and clipboard reader (`zwlr_data_control_v1`).
//! Replaces `swaymsg`, `hyprctl`, `xrandr`, `wl-paste`, `qdbus` (120 KiB argv cap), and `x11clip.js`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};

use wayland_client::protocol::{wl_output, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1, zwlr_data_control_manager_v1, zwlr_data_control_offer_v1,
    zwlr_data_control_source_v1,
};

use crate::traits::{DisplayInfo, OsError};

const MAX_CLIP_BYTES: usize = 4 * 1024 * 1024;

// ---- Native Wayland Display Enumeration (wl_output + zxdg_output_v1) ----

#[derive(Default)]
struct OutputAcc {
    name: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    logical_x: Option<i32>,
    logical_y: Option<i32>,
    logical_w: Option<i32>,
    logical_h: Option<i32>,
}

struct DisplayState {
    xdg_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: HashMap<u32, (wl_output::WlOutput, OutputAcc)>,
    xdg_to_global: HashMap<wayland_client::backend::ObjectId, u32>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for DisplayState {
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
            if interface == "wl_output" {
                let out: wl_output::WlOutput = reg.bind(name, version.min(4), qh, name);
                state.outputs.insert(name, (out, OutputAcc::default()));
            } else if interface == "zxdg_output_manager_v1" {
                let mgr: zxdg_output_manager_v1::ZxdgOutputManagerV1 =
                    reg.bind(name, version.min(3), qh, ());
                state.xdg_mgr = Some(mgr);
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for DisplayState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global_id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, acc)) = state.outputs.get_mut(global_id) else {
            return;
        };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                acc.x = x;
                acc.y = y;
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if matches!(flags, wayland_client::WEnum::Value(f) if f.contains(wl_output::Mode::Current))
                {
                    acc.width = width;
                    acc.height = height;
                }
            }
            wl_output::Event::Name { name } => acc.name = name,
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for DisplayState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global_id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some((_, acc)) = state.outputs.get_mut(global_id) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                acc.logical_x = Some(x);
                acc.logical_y = Some(y);
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                acc.logical_w = Some(width);
                acc.logical_h = Some(height);
            }
            zxdg_output_v1::Event::Name { name } if acc.name.is_empty() => acc.name = name,
            _ => {}
        }
    }
}

delegate_noop!(DisplayState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);

/// Queries live logical monitor geometry directly from the Wayland compositor.
/// Works across Sway, Hyprland, GNOME, KDE, River, LabWC, COSMIC, Niri, and FreeBSD Wayland.
pub fn list_wayland_displays() -> Result<Vec<DisplayInfo>, OsError> {
    let conn =
        Connection::connect_to_env().map_err(|e| OsError::Unavailable(format!("wayland: {e}")))?;
    let mut queue = conn.new_event_queue::<DisplayState>();
    let qh = queue.handle();
    let display = conn.display();
    let _reg = display.get_registry(&qh, ());

    let mut state = DisplayState {
        xdg_mgr: None,
        outputs: HashMap::new(),
        xdg_to_global: HashMap::new(),
    };
    queue
        .roundtrip(&mut state)
        .map_err(|e| OsError::Platform(e.to_string()))?;

    let mut xdg_objs = Vec::new();
    if let Some(ref mgr) = state.xdg_mgr {
        for (&gid, (out, _)) in &state.outputs {
            let xo = mgr.get_xdg_output(out, &qh, gid);
            state
                .xdg_to_global
                .insert(wayland_client::Proxy::id(&xo), gid);
            xdg_objs.push(xo);
        }
    }
    queue
        .roundtrip(&mut state)
        .map_err(|e| OsError::Platform(e.to_string()))?;
    drop(xdg_objs);

    let mut list: Vec<DisplayInfo> = state
        .outputs
        .into_iter()
        .enumerate()
        .map(|(idx, (gid, (_, acc)))| DisplayInfo {
            name: if acc.name.is_empty() {
                format!("output-{gid}")
            } else {
                acc.name
            },
            x: acc.logical_x.unwrap_or(acc.x),
            y: acc.logical_y.unwrap_or(acc.y),
            width: acc.logical_w.unwrap_or(acc.width).max(0) as u32,
            height: acc.logical_h.unwrap_or(acc.height).max(0) as u32,
            primary: idx == 0,
        })
        .collect();
    list.sort_by(|a, b| a.x.cmp(&b.x).then(a.y.cmp(&b.y)).then(a.name.cmp(&b.name)));
    for (i, d) in list.iter_mut().enumerate() {
        d.primary = i == 0;
    }
    Ok(list)
}

// ---- Native Wayland Clipboard Read (zwlr_data_control_v1) ----

struct ClipState {
    seat: Option<wl_seat::WlSeat>,
    mgr: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    offers: HashMap<
        wayland_client::backend::ObjectId,
        (
            zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
            Vec<String>,
        ),
    >,
    selection: Option<wayland_client::backend::ObjectId>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ClipState {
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
            if interface == "wl_seat" && state.seat.is_none() {
                state.seat = Some(reg.bind(name, version.min(7), qh, ()));
            } else if interface == "zwlr_data_control_manager_v1" && state.mgr.is_none() {
                state.mgr = Some(reg.bind(name, version.min(2), qh, ()));
            }
        }
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for ClipState {
    fn event(
        state: &mut Self,
        _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                let oid = wayland_client::Proxy::id(&id);
                state.offers.insert(oid, (id, Vec::new()));
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.selection = id.map(|o| wayland_client::Proxy::id(&o));
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(ClipState, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()> for ClipState {
    fn event(
        state: &mut Self,
        offer: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Some((_, mimes)) = state.offers.get_mut(&wayland_client::Proxy::id(offer))
        {
            mimes.push(mime_type);
        }
    }
}

delegate_noop!(ClipState: ignore wl_seat::WlSeat);
delegate_noop!(ClipState: ignore zwlr_data_control_manager_v1::ZwlrDataControlManagerV1);

fn make_cloexec_pipe() -> Result<(OwnedFd, OwnedFd), OsError> {
    let mut fds = [-1i32; 2];
    // SAFETY: `fds` is a valid 2-element i32 array; `O_CLOEXEC` prevents FD leaks to children.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if rc != 0 {
        return Err(OsError::Platform(std::io::Error::last_os_error().to_string()));
    }
    // SAFETY: `pipe2` succeeded and returned two newly opened owned file descriptors.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

/// Returns true if the active Wayland compositor exposes `zwlr_data_control_manager_v1`.
/// Note: wlroots (Sway, Hyprland, Niri, River, LabWC) and KDE Plasma expose this; GNOME Mutter does not.
pub fn has_wlr_data_control() -> bool {
    let Ok(conn) = Connection::connect_to_env() else {
        return false;
    };
    let mut queue = conn.new_event_queue::<ClipState>();
    let qh = queue.handle();
    let _reg = conn.display().get_registry(&qh, ());
    let mut state = ClipState {
        seat: None,
        mgr: None,
        offers: HashMap::new(),
        selection: None,
    };
    queue.roundtrip(&mut state).is_ok() && state.seat.is_some() && state.mgr.is_some()
}

/// Reads current UTF-8 text clipboard natively via `zwlr_data_control_v1` (no `wl-paste`, no 120 KiB cap).
pub fn read_wayland_clipboard_text() -> Result<Option<String>, OsError> {
    let conn =
        Connection::connect_to_env().map_err(|e| OsError::Unavailable(format!("wayland: {e}")))?;
    let mut queue = conn.new_event_queue::<ClipState>();
    let qh = queue.handle();
    let _reg = conn.display().get_registry(&qh, ());

    let mut state = ClipState {
        seat: None,
        mgr: None,
        offers: HashMap::new(),
        selection: None,
    };
    queue
        .roundtrip(&mut state)
        .map_err(|e| OsError::Platform(e.to_string()))?;

    let (Some(seat), Some(mgr)) = (state.seat.clone(), state.mgr.clone()) else {
        return Err(OsError::Unavailable(
            "compositor does not expose zwlr_data_control_manager_v1".into(),
        ));
    };
    let _dev = mgr.get_data_device(&seat, &qh, ());
    queue
        .roundtrip(&mut state)
        .map_err(|e| OsError::Platform(e.to_string()))?;

    let Some(sel_id) = state.selection else {
        return Ok(None);
    };
    let Some((offer, mimes)) = state.offers.get(&sel_id) else {
        return Ok(None);
    };
    let chosen = [
        "text/plain;charset=utf-8",
        "UTF8_STRING",
        "text/plain",
        "STRING",
    ]
    .into_iter()
    .find(|want| mimes.iter().any(|m| m == want));
    let Some(mime) = chosen else {
        return Ok(None);
    };

    let (read_fd, write_fd) = make_cloexec_pipe()?;
    offer.receive(mime.to_string(), write_fd.as_fd());
    conn.flush()
        .map_err(|e| OsError::Platform(e.to_string()))?;
    drop(write_fd); // close our write end so reader sees EOF when source finishes

    let mut file = File::from(read_fd);
    let mut buf = Vec::new();
    let mut limited = (&mut file).take((MAX_CLIP_BYTES + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| OsError::Platform(e.to_string()))?;
    if buf.len() > MAX_CLIP_BYTES {
        buf.truncate(MAX_CLIP_BYTES);
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

// ---- Native Wayland Clipboard Write (zwlr_data_control_source_v1) ----

struct ClipWriteState {
    seat: Option<wl_seat::WlSeat>,
    mgr: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    payload: Vec<u8>,
    cancelled: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ClipWriteState {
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
            if interface == "wl_seat" && state.seat.is_none() {
                state.seat = Some(reg.bind(name, version.min(7), qh, ()));
            } else if interface == "zwlr_data_control_manager_v1" && state.mgr.is_none() {
                state.mgr = Some(reg.bind(name, version.min(2), qh, ()));
            }
        }
    }
}

impl Dispatch<zwlr_data_control_source_v1::ZwlrDataControlSourceV1, ()> for ClipWriteState {
    fn event(
        state: &mut Self,
        _: &zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { fd, .. } => {
                let mut f = File::from(fd);
                let _ = f.write_all(&state.payload);
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                state.cancelled = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for ClipWriteState {
    fn event(
        _: &mut Self,
        _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        _: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    wayland_client::event_created_child!(ClipWriteState, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()),
    ]);
}

delegate_noop!(ClipWriteState: ignore wl_seat::WlSeat);
delegate_noop!(ClipWriteState: ignore zwlr_data_control_manager_v1::ZwlrDataControlManagerV1);
delegate_noop!(ClipWriteState: ignore zwlr_data_control_offer_v1::ZwlrDataControlOfferV1);

/// Sets the Wayland clipboard natively via `zwlr_data_control_v1` on a lightweight background thread
/// that serves paste requests until another application takes over the selection (zero `wl-copy`).
pub fn spawn_wayland_clipboard_writer(text: String) {
    if text.is_empty() || text.len() > MAX_CLIP_BYTES {
        return;
    }
    spawn_wayland_clipboard_mime_writer(
        text.into_bytes(),
        &[
            "text/plain;charset=utf-8",
            "UTF8_STRING",
            "text/plain",
            "STRING",
        ],
    );
}

/// Sets a PNG image (≤10 MiB) on the native Wayland clipboard via `zwlr_data_control_source_v1`.
pub fn spawn_wayland_clipboard_png_writer(png: Vec<u8>) {
    if png.is_empty() || png.len() > 10 * 1024 * 1024 {
        return;
    }
    spawn_wayland_clipboard_mime_writer(png, &["image/png"]);
}

/// Reads current `image/png` clipboard payload (≤10 MiB) natively via `zwlr_data_control_v1`.
pub fn read_wayland_clipboard_png() -> Result<Option<Vec<u8>>, OsError> {
    const MAX_PNG: usize = 10 * 1024 * 1024;
    let conn =
        Connection::connect_to_env().map_err(|e| OsError::Unavailable(format!("wayland: {e}")))?;
    let mut queue = conn.new_event_queue::<ClipState>();
    let qh = queue.handle();
    let _reg = conn.display().get_registry(&qh, ());

    let mut state = ClipState {
        seat: None,
        mgr: None,
        offers: HashMap::new(),
        selection: None,
    };
    queue
        .roundtrip(&mut state)
        .map_err(|e| OsError::Platform(e.to_string()))?;

    let (Some(seat), Some(mgr)) = (state.seat.clone(), state.mgr.clone()) else {
        return Err(OsError::Unavailable(
            "compositor does not expose zwlr_data_control_manager_v1".into(),
        ));
    };
    let _dev = mgr.get_data_device(&seat, &qh, ());
    queue
        .roundtrip(&mut state)
        .map_err(|e| OsError::Platform(e.to_string()))?;

    let Some(sel_id) = state.selection else {
        return Ok(None);
    };
    let Some((offer, mimes)) = state.offers.get(&sel_id) else {
        return Ok(None);
    };
    if !mimes.iter().any(|m| m == "image/png") {
        return Ok(None);
    }

    let (read_fd, write_fd) = make_cloexec_pipe()?;
    offer.receive("image/png".to_string(), write_fd.as_fd());
    conn.flush()
        .map_err(|e| OsError::Platform(e.to_string()))?;
    drop(write_fd);

    let mut file = File::from(read_fd);
    let mut buf = Vec::new();
    let mut limited = (&mut file).take((MAX_PNG + 1) as u64);
    limited
        .read_to_end(&mut buf)
        .map_err(|e| OsError::Platform(e.to_string()))?;
    if buf.is_empty() || buf.len() > MAX_PNG {
        return Ok(None);
    }
    Ok(Some(buf))
}

struct ClipWatchState {
    seat: Option<wl_seat::WlSeat>,
    mgr: Option<zwlr_data_control_manager_v1::ZwlrDataControlManagerV1>,
    offers: HashMap<
        wayland_client::backend::ObjectId,
        (
            zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
            Vec<String>,
        ),
    >,
    pending_selection: Option<Option<wayland_client::backend::ObjectId>>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for ClipWatchState {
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
            if interface == "wl_seat" && state.seat.is_none() {
                state.seat = Some(reg.bind(name, version.min(7), qh, ()));
            } else if interface == "zwlr_data_control_manager_v1" && state.mgr.is_none() {
                state.mgr = Some(reg.bind(name, version.min(2), qh, ()));
            }
        }
    }
}

impl Dispatch<zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, ()> for ClipWatchState {
    fn event(
        state: &mut Self,
        _: &zwlr_data_control_device_v1::ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                let oid = wayland_client::Proxy::id(&id);
                state.offers.insert(oid, (id, Vec::new()));
            }
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.pending_selection = Some(id.map(|o| wayland_client::Proxy::id(&o)));
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(ClipWatchState, zwlr_data_control_device_v1::ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<zwlr_data_control_offer_v1::ZwlrDataControlOfferV1, ()> for ClipWatchState {
    fn event(
        state: &mut Self,
        offer: &zwlr_data_control_offer_v1::ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Some((_, mimes)) = state.offers.get_mut(&wayland_client::Proxy::id(offer))
        {
            mimes.push(mime_type);
        }
    }
}

delegate_noop!(ClipWatchState: ignore wl_seat::WlSeat);
delegate_noop!(ClipWatchState: ignore zwlr_data_control_manager_v1::ZwlrDataControlManagerV1);

/// Event-driven Wayland clipboard watcher using `zwlr_data_control_v1` (`poll` + `read_events`).
/// Zero 800ms busy polling when the desktop clipboard is idle.
pub fn spawn_wayland_clipboard_watcher(
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    on_text: impl Fn(String) + Send + 'static,
    on_png: impl Fn(Vec<u8>) + Send + 'static,
) -> bool {
    if !has_wlr_data_control() {
        return false;
    }
    let _ = std::thread::Builder::new()
        .name("td4-clip-watch".into())
        .spawn(move || {
            use std::os::fd::AsRawFd;
            use std::sync::atomic::Ordering;
            let Ok(conn) = Connection::connect_to_env() else {
                return;
            };
            let mut queue = conn.new_event_queue::<ClipWatchState>();
            let qh = queue.handle();
            let _reg = conn.display().get_registry(&qh, ());
            let mut state = ClipWatchState {
                seat: None,
                mgr: None,
                offers: HashMap::new(),
                pending_selection: None,
            };
            if queue.roundtrip(&mut state).is_err() {
                return;
            }
            let (Some(seat), Some(mgr)) = (state.seat.clone(), state.mgr.clone()) else {
                return;
            };
            let _dev = mgr.get_data_device(&seat, &qh, ());
            let _ = conn.flush();
            let _ = queue.roundtrip(&mut state);
            // Ignore initial selection so connecting a peer doesn't blast stale clipboard content.
            state.pending_selection = None;
            state.offers.clear();

            while !stop.load(Ordering::Relaxed) {
                let Some(guard) = queue.prepare_read() else {
                    if queue.dispatch_pending(&mut state).is_err() {
                        break;
                    }
                    continue;
                };
                let fd = guard.connection_fd().as_raw_fd();
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: `pfd` points to a valid stack `pollfd`.
                let rc = unsafe { libc::poll(&mut pfd, 1, 500) };
                if rc > 0 {
                    if guard.read().is_err() {
                        break;
                    }
                } else {
                    drop(guard);
                }
                if queue.dispatch_pending(&mut state).is_err() {
                    break;
                }
                if let Some(sel_opt) = state.pending_selection.take() {
                    if let Some(sel_id) = sel_opt
                        && let Some((offer, mimes)) = state.offers.remove(&sel_id)
                    {
                        let text_mime = [
                            "text/plain;charset=utf-8",
                            "UTF8_STRING",
                            "text/plain",
                            "STRING",
                        ]
                        .into_iter()
                        .find(|want| mimes.iter().any(|m| m == want));
                        if let Some(mime) = text_mime
                            && let Ok((read_fd, write_fd)) = make_cloexec_pipe()
                        {
                            offer.receive(mime.to_string(), write_fd.as_fd());
                            let _ = conn.flush();
                            drop(write_fd);
                            let mut buf = Vec::new();
                            let _ = File::from(read_fd)
                                .take((MAX_CLIP_BYTES + 1) as u64)
                                .read_to_end(&mut buf);
                            if !buf.is_empty() {
                                if buf.len() > MAX_CLIP_BYTES {
                                    buf.truncate(MAX_CLIP_BYTES);
                                }
                                on_text(String::from_utf8_lossy(&buf).into_owned());
                            }
                        } else if mimes.iter().any(|m| m == "image/png")
                            && let Ok((read_fd, write_fd)) = make_cloexec_pipe()
                        {
                            const MAX_PNG: usize = 10 * 1024 * 1024;
                            offer.receive("image/png".to_string(), write_fd.as_fd());
                            let _ = conn.flush();
                            drop(write_fd);
                            let mut buf = Vec::new();
                            let _ = File::from(read_fd)
                                .take((MAX_PNG + 1) as u64)
                                .read_to_end(&mut buf);
                            if !buf.is_empty() && buf.len() <= MAX_PNG {
                                on_png(buf);
                            }
                        }
                        offer.destroy();
                    }
                    for (_, (old_offer, _)) in state.offers.drain() {
                        old_offer.destroy();
                    }
                }
            }
        });
    true
}

fn spawn_wayland_clipboard_mime_writer(payload: Vec<u8>, mimes: &[&'static str]) {
    let offered: Vec<String> = mimes.iter().map(|s| (*s).to_string()).collect();
    let _ = std::thread::Builder::new()
        .name("td4-wl-clip".into())
        .spawn(move || {
            let Ok(conn) = Connection::connect_to_env() else {
                return;
            };
            let mut queue = conn.new_event_queue::<ClipWriteState>();
            let qh = queue.handle();
            let _reg = conn.display().get_registry(&qh, ());

            let mut state = ClipWriteState {
                seat: None,
                mgr: None,
                payload,
                cancelled: false,
            };
            if queue.roundtrip(&mut state).is_err() {
                return;
            }
            let (Some(seat), Some(mgr)) = (state.seat.clone(), state.mgr.clone()) else {
                return;
            };
            let dev = mgr.get_data_device(&seat, &qh, ());
            let src = mgr.create_data_source(&qh, ());
            for mime in offered {
                src.offer(mime);
            }
            dev.set_selection(Some(&src));
            let _ = conn.flush();

            while !state.cancelled {
                if queue.blocking_dispatch(&mut state).is_err() {
                    break;
                }
            }
        });
}
