// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust Linux `/dev/input/event*` capability probe (zero C `linux-helper`, zero `evtest`).
//! Safely inspects readable input devices (keyboards & pointers) using `EVIOCGNAME` / `EVIOCGBIT`.

use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

// Linux ioctl constants (<linux/input.h>)
const EV_KEY: usize = 0x01;
const EV_REL: usize = 0x02;
const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const KEY_A: usize = 30;
const BTN_LEFT: usize = 0x110;
const EVIOCGRAB: libc::Ioctl = 0x4004_4590;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct RawKernelInputEvent {
    tv_sec: libc::time_t,
    tv_usec: libc::suseconds_t,
    type_: u16,
    code: u16,
    value: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawInputEvent {
    RelMove { dx: i32, dy: i32 },
    Wheel { dx: i32, dy: i32 },
    Button { button: u8, down: bool },
    Key { code: &'static str, down: bool },
}

/// Maps Linux `KEY_*` codes back to standard DOM `KeyboardEvent.code` names (TwinDesk wire format).
pub fn linux_key_to_dom_code(key: u16) -> Option<&'static str> {
    Some(match key {
        1 => "Escape",
        2 => "Digit1",
        3 => "Digit2",
        4 => "Digit3",
        5 => "Digit4",
        6 => "Digit5",
        7 => "Digit6",
        8 => "Digit7",
        9 => "Digit8",
        10 => "Digit9",
        11 => "Digit0",
        12 => "Minus",
        13 => "Equal",
        14 => "Backspace",
        15 => "Tab",
        16 => "KeyQ",
        17 => "KeyW",
        18 => "KeyE",
        19 => "KeyR",
        20 => "KeyT",
        21 => "KeyY",
        22 => "KeyU",
        23 => "KeyI",
        24 => "KeyO",
        25 => "KeyP",
        26 => "BracketLeft",
        27 => "BracketRight",
        28 => "Enter",
        29 => "ControlLeft",
        30 => "KeyA",
        31 => "KeyS",
        32 => "KeyD",
        33 => "KeyF",
        34 => "KeyG",
        35 => "KeyH",
        36 => "KeyJ",
        37 => "KeyK",
        38 => "KeyL",
        39 => "Semicolon",
        40 => "Quote",
        41 => "Backquote",
        42 => "ShiftLeft",
        43 => "Backslash",
        44 => "KeyZ",
        45 => "KeyX",
        46 => "KeyC",
        47 => "KeyV",
        48 => "KeyB",
        49 => "KeyN",
        50 => "KeyM",
        51 => "Comma",
        52 => "Period",
        53 => "Slash",
        54 => "ShiftRight",
        56 => "AltLeft",
        57 => "Space",
        58 => "CapsLock",
        59 => "F1",
        60 => "F2",
        61 => "F3",
        62 => "F4",
        63 => "F5",
        64 => "F6",
        65 => "F7",
        66 => "F8",
        67 => "F9",
        68 => "F10",
        87 => "F11",
        88 => "F12",
        97 => "ControlRight",
        100 => "AltRight",
        102 => "Home",
        103 => "ArrowUp",
        104 => "PageUp",
        105 => "ArrowLeft",
        106 => "ArrowRight",
        107 => "End",
        108 => "ArrowDown",
        109 => "PageDown",
        110 => "Insert",
        111 => "Delete",
        125 => "MetaLeft",
        126 => "MetaRight",
        _ => return None,
    })
}

pub fn decode_kernel_event(type_: u16, code: u16, value: i32) -> Option<RawInputEvent> {
    match usize::from(type_) {
        EV_REL => match code {
            REL_X => Some(RawInputEvent::RelMove { dx: value, dy: 0 }),
            REL_Y => Some(RawInputEvent::RelMove { dx: 0, dy: value }),
            REL_WHEEL => Some(RawInputEvent::Wheel { dx: 0, dy: value }),
            REL_HWHEEL => Some(RawInputEvent::Wheel { dx: value, dy: 0 }),
            _ => None,
        },
        EV_KEY => {
            if value == 2 {
                return None; // ignore key autorepeat on wire; remote OS synthesizes repeat
            }
            let down = value != 0;
            match code {
                0x110..=0x114 => Some(RawInputEvent::Button {
                    button: (code - 0x110) as u8,
                    down,
                }),
                _ => linux_key_to_dom_code(code).map(|dom| RawInputEvent::Key { code: dom, down }),
            }
        }
        _ => None,
    }
}

/// Safe RAII `/dev/input/event*` reader with optional exclusive `EVIOCGRAB`.
/// Always releases `EVIOCGRAB` in `Drop` so local input can never remain stuck grabbed.
pub struct EvdevGrabber {
    file: File,
    grabbed: bool,
}

impl EvdevGrabber {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        Ok(Self {
            file,
            grabbed: false,
        })
    }

    pub fn open_nonblocking(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)?;
        Ok(Self {
            file,
            grabbed: false,
        })
    }

    pub fn raw_fd(&self) -> libc::c_int {
        self.file.as_raw_fd()
    }
}

/// Polls a slice of non-blocking `EvdevGrabber`s up to `timeout_ms` and returns indices ready to read.
pub fn poll_grabbers(grabbers: &[EvdevGrabber], timeout_ms: i32) -> Vec<usize> {
    if grabbers.is_empty() {
        return Vec::new();
    }
    let mut pollfds: Vec<libc::pollfd> = grabbers
        .iter()
        .map(|g| libc::pollfd {
            fd: g.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect();
    // SAFETY: `pollfds` is valid for `pollfds.len()` entries with open fds.
    let rc = unsafe {
        libc::poll(
            pollfds.as_mut_ptr(),
            pollfds.len() as libc::nfds_t,
            timeout_ms,
        )
    };
    if rc <= 0 {
        return Vec::new();
    }
    pollfds
        .iter()
        .enumerate()
        .filter_map(|(i, p)| ((p.revents & libc::POLLIN) != 0).then_some(i))
        .collect()
}

impl EvdevGrabber {

    pub fn set_grab(&mut self, grab: bool) -> io::Result<()> {
        if self.grabbed == grab {
            return Ok(());
        }
        let arg: libc::c_int = i32::from(grab);
        // SAFETY: `EVIOCGRAB` takes an integer 0/1 controlling exclusive input grab on this fd.
        if unsafe { libc::ioctl(self.file.as_raw_fd(), EVIOCGRAB, arg) } < 0 {
            return Err(io::Error::last_os_error());
        }
        self.grabbed = grab;
        Ok(())
    }

    pub fn is_grabbed(&self) -> bool {
        self.grabbed
    }

    pub fn read_next(&mut self) -> io::Result<Option<RawInputEvent>> {
        let mut raw = [0u8; std::mem::size_of::<RawKernelInputEvent>()];
        self.file.read_exact(&mut raw)?;
        // SAFETY: `RawKernelInputEvent` is `#[repr(C)]` plain old data matching kernel `struct input_event`.
        let ev: RawKernelInputEvent =
            unsafe { std::ptr::read_unaligned(raw.as_ptr().cast::<RawKernelInputEvent>()) };
        Ok(decode_kernel_event(ev.type_, ev.code, ev.value))
    }
}

impl Drop for EvdevGrabber {
    fn drop(&mut self) {
        if self.grabbed {
            // SAFETY: Best-effort guaranteed ungrab on drop.
            unsafe {
                libc::ioctl(self.file.as_raw_fd(), EVIOCGRAB, 0 as libc::c_int);
            }
            self.grabbed = false;
        }
    }
}

// _IOC(_IOC_READ, 'E', 0x06, len) for EVIOCGNAME(len)
const fn eviocgname(len: usize) -> libc::Ioctl {
    (2 << 30) | ((len as libc::Ioctl) << 16) | ((b'E' as libc::Ioctl) << 8) | 0x06
}

// _IOC(_IOC_READ, 'E', 0x20 + ev, len) for EVIOCGBIT(ev, len)
const fn eviocgbit(ev: usize, len: usize) -> libc::Ioctl {
    (2 << 30) | ((len as libc::Ioctl) << 16) | ((b'E' as libc::Ioctl) << 8) | (0x20 + ev as libc::Ioctl)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputDeviceInfo {
    pub path: PathBuf,
    pub name: String,
    pub has_keyboard: bool,
    pub has_pointer: bool,
}

fn bit_is_set(mask: &[u8], bit: usize) -> bool {
    let byte = bit / 8;
    let shift = bit % 8;
    mask.get(byte).is_some_and(|b| (b & (1 << shift)) != 0)
}

/// Scans `/dev/input/event*` for readable keyboards and pointers.
/// Never fails if permissions are restricted; returns only accessible devices (plus total unreadable count).
pub fn probe_evdev_devices() -> (Vec<InputDeviceInfo>, usize) {
    let mut found = Vec::new();
    let mut denied = 0usize;
    let Ok(entries) = fs::read_dir("/dev/input") else {
        return (found, denied);
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !fname.starts_with("event") {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            denied += 1;
            continue;
        };
        let fd = file.as_raw_fd();

        let mut name_buf = [0u8; 128];
        // SAFETY: `EVIOCGNAME(128)` writes at most 128 bytes into `name_buf`.
        let name = if unsafe { libc::ioctl(fd, eviocgname(name_buf.len()), name_buf.as_mut_ptr()) } >= 0 {
            let end = name_buf.iter().position(|&b| b == 0).unwrap_or(name_buf.len());
            String::from_utf8_lossy(&name_buf[..end]).into_owned()
        } else {
            fname.to_string()
        };

        let mut ev_bits = [0u8; 8];
        // SAFETY: `EVIOCGBIT(0, 8)` reads top-level EV_* capability bits.
        if unsafe { libc::ioctl(fd, eviocgbit(0, ev_bits.len()), ev_bits.as_mut_ptr()) } < 0 {
            continue;
        }

        let mut key_bits = [0u8; 96]; // covers up to key/btn 767
        if bit_is_set(&ev_bits, EV_KEY) {
            // SAFETY: `EVIOCGBIT(EV_KEY, 96)` reads key/button bitmask.
            let _ = unsafe { libc::ioctl(fd, eviocgbit(EV_KEY, key_bits.len()), key_bits.as_mut_ptr()) };
        }

        let has_keyboard = bit_is_set(&ev_bits, EV_KEY) && bit_is_set(&key_bits, KEY_A);
        let has_pointer = bit_is_set(&ev_bits, EV_REL) && bit_is_set(&key_bits, BTN_LEFT);
        if has_keyboard || has_pointer {
            found.push(InputDeviceInfo {
                path,
                name,
                has_keyboard,
                has_pointer,
            });
        }
    }
    found.sort_by(|a, b| a.path.cmp(&b.path));
    (found, denied)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_mask_helper_works() {
        let mut mask = [0u8; 96];
        mask[KEY_A / 8] |= 1 << (KEY_A % 8);
        mask[BTN_LEFT / 8] |= 1 << (BTN_LEFT % 8);
        assert!(bit_is_set(&mask, KEY_A));
        assert!(bit_is_set(&mask, BTN_LEFT));
        assert!(!bit_is_set(&mask, KEY_A + 1));
    }

    #[test]
    fn kernel_event_decoding_and_dom_roundtrip() {
        assert_eq!(linux_key_to_dom_code(30), Some("KeyA"));
        assert_eq!(linux_key_to_dom_code(1), Some("Escape"));
        assert_eq!(linux_key_to_dom_code(125), Some("MetaLeft"));
        assert_eq!(
            decode_kernel_event(EV_REL as u16, REL_X, -12),
            Some(RawInputEvent::RelMove { dx: -12, dy: 0 })
        );
        assert_eq!(
            decode_kernel_event(EV_KEY as u16, BTN_LEFT as u16, 1),
            Some(RawInputEvent::Button {
                button: 0,
                down: true
            })
        );
        assert_eq!(
            decode_kernel_event(EV_KEY as u16, 30, 1),
            Some(RawInputEvent::Key {
                code: "KeyA",
                down: true
            })
        );
        // Autorepeat (value == 2) is suppressed on the wire.
        assert_eq!(decode_kernel_event(EV_KEY as u16, 30, 2), None);
    }
}
