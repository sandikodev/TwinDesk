// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Cross-OS native adapter structure for non-Linux targets:
//! - Windows: pure `windows-rs` (`WH_MOUSE_LL`/`SendInput`, `EnumDisplayMonitors`, WASAPI loopback,
//!   WinRT BLE, `INetFwPolicy2` COM, Owner-DACL Named Pipe) — zero `.NET 4.x`, zero `.ps1`.
//! - macOS: `objc2`/`core-graphics` (`CGEventTap`, `NSPasteboard`) + thin Swift shim for Apple-only
//!   frameworks (`ScreenCaptureKit`, `CGVirtualDisplay`, `CoreBluetooth`, `CMIOExtension`).
//! - FreeBSD / OpenBSD: shares Unix Wayland (`wayland-client`), `x11rb`, `zbus`, `pipewire-rs` / `sndio`.

pub fn detect_stack_summary() -> String {
    #[cfg(target_os = "windows")]
    {
        "windows/win32-native input=Win32Hooks(windows-rs) ipc=NamedPipe(OwnerDACL)".to_string()
    }
    #[cfg(target_os = "macos")]
    {
        "macos/cocoa-native input=CGEventTap capture=ScreenCaptureKit(SwiftShim) ipc=UnixSocket0600"
            .to_string()
    }
    #[cfg(target_os = "freebsd")]
    {
        "freebsd/unix-native display=Wayland|X11(x11rb) sandbox=Capsicum".to_string()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "freebsd")))]
    {
        format!("{}/native-stub", std::env::consts::OS)
    }
}
