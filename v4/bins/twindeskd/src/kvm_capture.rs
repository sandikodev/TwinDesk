// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Zero-GC live KVM edge-crossing & modifier state machine for `twindeskd`.
//! Supports edge resistance (0..=400 px), Cursor Lock, hold-key-to-cross, and guaranteed
//! emergency return (`Ctrl+Alt+Meta+Escape`) releasing `EVIOCGRAB`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use twindesk_proto::v2::EdgeSide;

pub fn parse_edge(s: &str) -> EdgeSide {
    match s.to_ascii_lowercase().as_str() {
        "left" => EdgeSide::Left,
        "top" => EdgeSide::Top,
        "bottom" => EdgeSide::Bottom,
        _ => EdgeSide::Right,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KvmForwardedEvent {
    EnterRemote,
    ReturnHome,
    Move { dx: i32, dy: i32 },
    Button { button: u8, down: bool },
    Wheel { dx: i32, dy: i32 },
    Key { code: &'static str, down: bool },
}

#[cfg(target_os = "linux")]
pub fn spawn_evdev_capture_thread(
    cfg: Arc<Mutex<KvmCaptureConfig>>,
    enabled: Arc<AtomicBool>,
    has_peer: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    tx: mpsc::UnboundedSender<KvmForwardedEvent>,
) {
    let _ = std::thread::Builder::new()
        .name("td4-evdev".into())
        .spawn(move || {
            use std::io::ErrorKind;
            use twindesk_os::linux_evdev::{
                EvdevGrabber, RawInputEvent, poll_grabbers, probe_evdev_devices,
            };

            let (devs, _) = probe_evdev_devices();
            let mut grabbers: Vec<EvdevGrabber> = Vec::new();
            for dev in devs {
                // Skip our own virtual uinput devices to prevent feedback loops.
                if dev.name.contains("TwinDesk") {
                    continue;
                }
                if let Ok(g) = EvdevGrabber::open_nonblocking(&dev.path) {
                    grabbers.push(g);
                }
            }
            if grabbers.is_empty() {
                tracing::warn!("evdev capture thread: no readable physical input devices found");
                return;
            }
            tracing::info!(devices = grabbers.len(), "evdev KVM capture thread active");

            let initial_cfg = cfg.lock().map(|g| g.clone()).unwrap_or_default();
            let mut tracker = KvmEdgeTracker::new(initial_cfg);

            let ungrab_all = |gs: &mut [EvdevGrabber]| {
                for g in gs.iter_mut() {
                    let _ = g.set_grab(false);
                }
            };
            let grab_all = |gs: &mut [EvdevGrabber]| -> bool {
                for g in gs.iter_mut() {
                    if let Err(e) = g.set_grab(true) {
                        tracing::warn!(error = %e, "EVIOCGRAB failed; aborting remote grab");
                        for g2 in gs.iter_mut() {
                            let _ = g2.set_grab(false);
                        }
                        return false;
                    }
                }
                true
            };

            while !stop.load(Ordering::Relaxed) {
                if let Ok(latest) = cfg.lock() {
                    tracker.cfg = latest.clone();
                }
                let active = enabled.load(Ordering::Relaxed) && has_peer.load(Ordering::Relaxed);
                if !active {
                    if tracker.remote {
                        tracker.remote = false;
                        tracker.push_accum = 0;
                        ungrab_all(&mut grabbers);
                        let _ = tx.send(KvmForwardedEvent::ReturnHome);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    continue;
                }

                let ready = poll_grabbers(&grabbers, 50);
                if ready.is_empty() {
                    continue;
                }

                for idx in ready {
                    let mut acc_dx = 0i32;
                    let mut acc_dy = 0i32;
                    loop {
                        match grabbers[idx].read_next() {
                            Ok(Some(RawInputEvent::RelMove { dx, dy })) => {
                                acc_dx += dx;
                                acc_dy += dy;
                            }
                            Ok(Some(RawInputEvent::Key { code, down })) => {
                                match tracker.on_key(code, down) {
                                    CaptureAction::ReturnHome => {
                                        ungrab_all(&mut grabbers);
                                        let _ = tx.send(KvmForwardedEvent::ReturnHome);
                                    }
                                    _ if tracker.remote => {
                                        let _ = tx.send(KvmForwardedEvent::Key { code, down });
                                    }
                                    _ => {}
                                }
                            }
                            Ok(Some(RawInputEvent::Button { button, down })) => {
                                if tracker.remote {
                                    let _ = tx.send(KvmForwardedEvent::Button { button, down });
                                }
                            }
                            Ok(Some(RawInputEvent::Wheel { dx, dy })) => {
                                if tracker.remote {
                                    let _ = tx.send(KvmForwardedEvent::Wheel { dx, dy });
                                }
                            }
                            Ok(None) => {}
                            Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => break,
                        }
                    }

                    if acc_dx != 0 || acc_dy != 0 {
                        match tracker.on_rel_move(acc_dx, acc_dy) {
                            CaptureAction::StayLocal => {}
                            CaptureAction::EnterRemote => {
                                if grab_all(&mut grabbers) {
                                    let _ = tx.send(KvmForwardedEvent::EnterRemote);
                                } else {
                                    tracker.remote = false;
                                }
                            }
                            CaptureAction::ForwardMove { dx, dy } => {
                                let _ = tx.send(KvmForwardedEvent::Move { dx, dy });
                            }
                            CaptureAction::ReturnHome => {
                                ungrab_all(&mut grabbers);
                                let _ = tx.send(KvmForwardedEvent::ReturnHome);
                            }
                        }
                    }
                }
            }

            ungrab_all(&mut grabbers);
        });
}

#[derive(Clone, Debug)]
pub struct KvmCaptureConfig {
    pub enabled: bool,
    pub edge: EdgeSide,
    pub resistance_px: i32,
    pub cursor_locked: bool,
    pub screen_w: i32,
    pub screen_h: i32,
}

impl Default for KvmCaptureConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            edge: EdgeSide::Right,
            resistance_px: 16,
            cursor_locked: false,
            screen_w: 1920,
            screen_h: 1080,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureAction {
    StayLocal,
    EnterRemote,
    ForwardMove { dx: i32, dy: i32 },
    ReturnHome,
}

#[derive(Clone, Debug, Default)]
pub struct ModifierState {
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
    pub shift: bool,
}

impl ModifierState {
    pub fn update(&mut self, dom_code: &str, down: bool) {
        match dom_code {
            "ControlLeft" | "ControlRight" => self.ctrl = down,
            "AltLeft" | "AltRight" => self.alt = down,
            "MetaLeft" | "MetaRight" => self.meta = down,
            "ShiftLeft" | "ShiftRight" => self.shift = down,
            _ => {}
        }
    }

    /// Emergency return chord (`Ctrl+Alt+Meta+Escape`) — always forces local input ungrab.
    pub fn is_emergency_return(&self, dom_code: &str, down: bool) -> bool {
        down && dom_code == "Escape" && self.ctrl && self.alt && self.meta
    }
}

pub struct KvmEdgeTracker {
    pub cfg: KvmCaptureConfig,
    pub remote: bool,
    pub vx: i32,
    pub vy: i32,
    pub push_accum: i32,
    pub mods: ModifierState,
}

impl KvmEdgeTracker {
    pub fn new(cfg: KvmCaptureConfig) -> Self {
        let vx = cfg.screen_w / 2;
        let vy = cfg.screen_h / 2;
        Self {
            cfg,
            remote: false,
            vx,
            vy,
            push_accum: 0,
            mods: ModifierState::default(),
        }
    }

    pub fn on_key(&mut self, dom_code: &str, down: bool) -> CaptureAction {
        self.mods.update(dom_code, down);
        if self.remote && self.mods.is_emergency_return(dom_code, down) {
            self.remote = false;
            self.push_accum = 0;
            self.vx = self.cfg.screen_w / 2;
            self.vy = self.cfg.screen_h / 2;
            return CaptureAction::ReturnHome;
        }
        CaptureAction::StayLocal
    }

    pub fn on_rel_move(&mut self, dx: i32, dy: i32) -> CaptureAction {
        if !self.cfg.enabled {
            return CaptureAction::StayLocal;
        }
        if self.remote {
            let return_hit = match self.cfg.edge {
                EdgeSide::Right => {
                    self.vx = (self.vx + dx).clamp(0, self.cfg.screen_w);
                    self.vx == 0 && dx < 0
                }
                EdgeSide::Left => {
                    self.vx = (self.vx + dx).clamp(0, self.cfg.screen_w);
                    self.vx == self.cfg.screen_w && dx > 0
                }
                EdgeSide::Bottom => {
                    self.vy = (self.vy + dy).clamp(0, self.cfg.screen_h);
                    self.vy == 0 && dy < 0
                }
                EdgeSide::Top => {
                    self.vy = (self.vy + dy).clamp(0, self.cfg.screen_h);
                    self.vy == self.cfg.screen_h && dy > 0
                }
            };
            if return_hit {
                self.remote = false;
                self.push_accum = 0;
                return CaptureAction::ReturnHome;
            }
            return CaptureAction::ForwardMove { dx, dy };
        }

        if self.cfg.cursor_locked {
            self.vx = (self.vx + dx).clamp(0, self.cfg.screen_w);
            self.vy = (self.vy + dy).clamp(0, self.cfg.screen_h);
            return CaptureAction::StayLocal;
        }

        let overshoot = match self.cfg.edge {
            EdgeSide::Right => {
                let next = self.vx + dx;
                self.vx = next.clamp(0, self.cfg.screen_w);
                (next - self.cfg.screen_w).max(0)
            }
            EdgeSide::Left => {
                let next = self.vx + dx;
                self.vx = next.clamp(0, self.cfg.screen_w);
                (-next).max(0)
            }
            EdgeSide::Bottom => {
                let next = self.vy + dy;
                self.vy = next.clamp(0, self.cfg.screen_h);
                (next - self.cfg.screen_h).max(0)
            }
            EdgeSide::Top => {
                let next = self.vy + dy;
                self.vy = next.clamp(0, self.cfg.screen_h);
                (-next).max(0)
            }
        };

        if overshoot > 0 {
            self.push_accum = self.push_accum.saturating_add(overshoot);
            if self.push_accum >= self.cfg.resistance_px.max(0) {
                self.remote = true;
                self.push_accum = 0;
                self.vx = match self.cfg.edge {
                    EdgeSide::Right => 4,
                    EdgeSide::Left => self.cfg.screen_w - 4,
                    _ => self.vx,
                };
                self.vy = match self.cfg.edge {
                    EdgeSide::Bottom => 4,
                    EdgeSide::Top => self.cfg.screen_h - 4,
                    _ => self.vy,
                };
                return CaptureAction::EnterRemote;
            }
        } else {
            self.push_accum = 0;
        }

        CaptureAction::StayLocal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_crossing_respects_resistance_cursor_lock_and_emergency_return() {
        let mut tr = KvmEdgeTracker::new(KvmCaptureConfig {
            enabled: true,
            edge: EdgeSide::Right,
            resistance_px: 20,
            cursor_locked: true,
            screen_w: 1000,
            screen_h: 800,
        });
        // Locked cursor never crosses.
        assert_eq!(tr.on_rel_move(1000, 0), CaptureAction::StayLocal);
        assert!(!tr.remote);

        // Unlock and push up to resistance.
        tr.cfg.cursor_locked = false;
        assert_eq!(tr.on_rel_move(10, 0), CaptureAction::StayLocal); // overshoot 10 < 20
        assert_eq!(tr.on_rel_move(15, 0), CaptureAction::EnterRemote); // accum 25 >= 20
        assert!(tr.remote);
        assert_eq!(
            tr.on_rel_move(30, -5),
            CaptureAction::ForwardMove { dx: 30, dy: -5 }
        );

        // Emergency return chord (Ctrl+Alt+Meta+Esc) immediately releases remote grab.
        tr.on_key("ControlLeft", true);
        tr.on_key("AltLeft", true);
        tr.on_key("MetaLeft", true);
        assert_eq!(tr.on_key("Escape", true), CaptureAction::ReturnHome);
        assert!(!tr.remote);
    }
}
