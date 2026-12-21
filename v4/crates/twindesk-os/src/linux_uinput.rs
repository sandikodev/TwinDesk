// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust Linux kernel `/dev/uinput` virtual mouse + keyboard injector (zero C helpers, zero ydotool).
//! Supports either direct `/dev/uinput` (when `uaccess` permits) or a Polkit-granted `OwnedFd`
//! passed over D-Bus from `twindesk-sysd`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd};

use twindesk_proto::kvm::EdgeZone;

use crate::traits::{InputBackend, OsError};

// Linux input event types & codes (<linux/input-event-codes.h>)
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const SYN_REPORT: u16 = 0x00;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;

// Linux uinput ioctl numbers (x86_64 / aarch64 standard asm-generic _IO/_IOW encoding)
const UI_DEV_CREATE: libc::Ioctl = 0x5501;
const UI_DEV_DESTROY: libc::Ioctl = 0x5502;
const UI_SET_EVBIT: libc::Ioctl = 0x4004_5564;
const UI_SET_KEYBIT: libc::Ioctl = 0x4004_5565;
const UI_SET_RELBIT: libc::Ioctl = 0x4004_5566;
const UI_DEV_SETUP: libc::Ioctl = 0x405c_5503;

const BUS_VIRTUAL: u16 = 0x06;

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct InputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

/// Maps standard DOM `KeyboardEvent.code` names (TwinDesk wire format) to Linux `KEY_*` codes.
pub fn dom_code_to_linux_key(code: &str) -> Option<u16> {
    Some(match code {
        "Escape" => 1,
        "Digit1" => 2,
        "Digit2" => 3,
        "Digit3" => 4,
        "Digit4" => 5,
        "Digit5" => 6,
        "Digit6" => 7,
        "Digit7" => 8,
        "Digit8" => 9,
        "Digit9" => 10,
        "Digit0" => 11,
        "Minus" => 12,
        "Equal" => 13,
        "Backspace" => 14,
        "Tab" => 15,
        "KeyQ" => 16,
        "KeyW" => 17,
        "KeyE" => 18,
        "KeyR" => 19,
        "KeyT" => 20,
        "KeyY" => 21,
        "KeyU" => 22,
        "KeyI" => 23,
        "KeyO" => 24,
        "KeyP" => 25,
        "BracketLeft" => 26,
        "BracketRight" => 27,
        "Enter" => 28,
        "ControlLeft" => 29,
        "KeyA" => 30,
        "KeyS" => 31,
        "KeyD" => 32,
        "KeyF" => 33,
        "KeyG" => 34,
        "KeyH" => 35,
        "KeyJ" => 36,
        "KeyK" => 37,
        "KeyL" => 38,
        "Semicolon" => 39,
        "Quote" => 40,
        "Backquote" => 41,
        "ShiftLeft" => 42,
        "Backslash" => 43,
        "KeyZ" => 44,
        "KeyX" => 45,
        "KeyC" => 46,
        "KeyV" => 47,
        "KeyB" => 48,
        "KeyN" => 49,
        "KeyM" => 50,
        "Comma" => 51,
        "Period" => 52,
        "Slash" => 53,
        "ShiftRight" => 54,
        "AltLeft" => 56,
        "Space" => 57,
        "CapsLock" => 58,
        "F1" => 59,
        "F2" => 60,
        "F3" => 61,
        "F4" => 62,
        "F5" => 63,
        "F6" => 64,
        "F7" => 65,
        "F8" => 66,
        "F9" => 67,
        "F10" => 68,
        "F11" => 87,
        "F12" => 88,
        "ControlRight" => 97,
        "AltRight" => 100,
        "Home" => 102,
        "ArrowUp" => 103,
        "PageUp" => 104,
        "ArrowLeft" => 105,
        "ArrowRight" => 106,
        "End" => 107,
        "ArrowDown" => 108,
        "PageDown" => 109,
        "Insert" => 110,
        "Delete" => 111,
        "MetaLeft" => 125,
        "MetaRight" => 126,
        _ => return None,
    })
}

pub fn button_to_linux_btn(button: u8) -> Option<u16> {
    match button {
        0 => Some(BTN_LEFT),
        1 => Some(BTN_RIGHT),
        2 => Some(BTN_MIDDLE),
        3 => Some(BTN_SIDE),
        4 => Some(BTN_EXTRA),
        _ => None,
    }
}

pub struct UinputBackend {
    file: File,
    rem_x: f64,
    rem_y: f64,
}

impl UinputBackend {
    pub fn open_direct() -> Result<Self, OsError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/uinput")
            .map_err(|e| OsError::PermissionDenied(format!("/dev/uinput: {e}")))?;
        Self::from_file(file)
    }

    pub fn from_owned_fd(fd: OwnedFd) -> Result<Self, OsError> {
        Self::from_file(File::from(fd))
    }

    fn from_file(file: File) -> Result<Self, OsError> {
        let fd = file.as_raw_fd();
        let ioctl_int = |req: libc::Ioctl, val: libc::c_int| -> Result<(), OsError> {
            // SAFETY: Standard Linux uinput bit-enable ioctls taking an integer code.
            let rc = unsafe { libc::ioctl(fd, req, val) };
            if rc < 0 {
                return Err(OsError::Platform(std::io::Error::last_os_error().to_string()));
            }
            Ok(())
        };

        ioctl_int(UI_SET_EVBIT, EV_KEY as i32)?;
        ioctl_int(UI_SET_EVBIT, EV_REL as i32)?;
        for rel in [REL_X, REL_Y, REL_WHEEL, REL_HWHEEL] {
            ioctl_int(UI_SET_RELBIT, rel as i32)?;
        }
        for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA] {
            ioctl_int(UI_SET_KEYBIT, btn as i32)?;
        }
        for key in 1u16..=127u16 {
            ioctl_int(UI_SET_KEYBIT, key as i32)?;
        }

        let mut setup = UinputSetup {
            id: InputId {
                bustype: BUS_VIRTUAL,
                vendor: 0x1d6b,
                product: 0x5444, // 'TD'
                version: 4,
            },
            name: [0u8; 80],
            ff_effects_max: 0,
        };
        let label = b"TwinDesk v4 Virtual Input";
        setup.name[..label.len()].copy_from_slice(label);

        // SAFETY: `setup` matches kernel `struct uinput_setup` layout exactly.
        if unsafe { libc::ioctl(fd, UI_DEV_SETUP, &setup) } < 0 {
            return Err(OsError::Platform(std::io::Error::last_os_error().to_string()));
        }
        // SAFETY: `UI_DEV_CREATE` takes no arguments.
        if unsafe { libc::ioctl(fd, UI_DEV_CREATE) } < 0 {
            return Err(OsError::Platform(std::io::Error::last_os_error().to_string()));
        }

        Ok(Self {
            file,
            rem_x: 0.0,
            rem_y: 0.0,
        })
    }

    fn emit(&mut self, events: &[(u16, u16, i32)]) -> Result<(), OsError> {
        let mut buf = Vec::with_capacity(events.len() * std::mem::size_of::<InputEvent>());
        for &(type_, code, value) in events {
            let ev = InputEvent {
                tv_sec: 0,
                tv_usec: 0,
                type_,
                code,
                value,
            };
            // SAFETY: `InputEvent` is `#[repr(C)]` plain old data with no uninit padding read issues
            // since all fields are initialized (`time_t`/`suseconds_t` are 8-byte aligned on 64-bit).
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    (&ev as *const InputEvent).cast::<u8>(),
                    std::mem::size_of::<InputEvent>(),
                )
            };
            buf.extend_from_slice(bytes);
        }
        self.file
            .write_all(&buf)
            .map_err(|e| OsError::Platform(e.to_string()))
    }

    pub fn inject_button(&mut self, button: u8, down: bool) -> Result<(), OsError> {
        let Some(btn) = button_to_linux_btn(button) else {
            return Ok(());
        };
        self.emit(&[(EV_KEY, btn, i32::from(down)), (EV_SYN, SYN_REPORT, 0)])
    }

    pub fn inject_wheel(&mut self, dx: f32, dy: f32) -> Result<(), OsError> {
        let mut evs = Vec::with_capacity(3);
        let ix = dx.round() as i32;
        let iy = dy.round() as i32;
        if ix != 0 {
            evs.push((EV_REL, REL_HWHEEL, ix));
        }
        if iy != 0 {
            evs.push((EV_REL, REL_WHEEL, iy));
        }
        if evs.is_empty() {
            return Ok(());
        }
        evs.push((EV_SYN, SYN_REPORT, 0));
        self.emit(&evs)
    }
}

impl InputBackend for UinputBackend {
    fn backend_name(&self) -> &'static str {
        "linux-uinput"
    }

    fn configure_edges(&mut self, _zones: &[EdgeZone]) -> Result<(), OsError> {
        Ok(())
    }

    fn inject_relative(&mut self, dx: f64, dy: f64) -> Result<(), OsError> {
        self.rem_x += dx;
        self.rem_y += dy;
        let ix = self.rem_x.trunc() as i32;
        let iy = self.rem_y.trunc() as i32;
        self.rem_x -= f64::from(ix);
        self.rem_y -= f64::from(iy);
        let mut evs = Vec::with_capacity(3);
        if ix != 0 {
            evs.push((EV_REL, REL_X, ix));
        }
        if iy != 0 {
            evs.push((EV_REL, REL_Y, iy));
        }
        if evs.is_empty() {
            return Ok(());
        }
        evs.push((EV_SYN, SYN_REPORT, 0));
        self.emit(&evs)
    }

    fn inject_key(&mut self, code: &str, down: bool) -> Result<(), OsError> {
        let Some(k) = dom_code_to_linux_key(code) else {
            return Ok(());
        };
        self.emit(&[(EV_KEY, k, i32::from(down)), (EV_SYN, SYN_REPORT, 0)])
    }
}

impl Drop for UinputBackend {
    fn drop(&mut self) {
        // SAFETY: Best-effort cleanup of our virtual uinput device.
        unsafe {
            libc::ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dom_key_and_button_mapping_works() {
        assert_eq!(dom_code_to_linux_key("KeyA"), Some(30));
        assert_eq!(dom_code_to_linux_key("ControlLeft"), Some(29));
        assert_eq!(dom_code_to_linux_key("MetaLeft"), Some(125));
        assert_eq!(dom_code_to_linux_key("Enter"), Some(28));
        assert_eq!(dom_code_to_linux_key("UnknownKey"), None);
        assert_eq!(button_to_linux_btn(0), Some(BTN_LEFT));
        assert_eq!(button_to_linux_btn(4), Some(BTN_EXTRA));
        assert_eq!(button_to_linux_btn(9), None);
    }
}
