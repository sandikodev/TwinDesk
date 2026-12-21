// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Pure-Rust Linux `/dev/input/event*` capability probe (zero C `linux-helper`, zero `evtest`).
//! Safely inspects readable input devices (keyboards & pointers) using `EVIOCGNAME` / `EVIOCGBIT`.

use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::path::PathBuf;

// Linux ioctl constants (<linux/input.h>)
const EV_KEY: usize = 0x01;
const EV_REL: usize = 0x02;
const KEY_A: usize = 30;
const BTN_LEFT: usize = 0x110;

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
}
