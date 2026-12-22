// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Native Linux GTK3 + WebKitGTK 4.1 desktop window via dynamic `dlopen` (zero Electron, zero Node.js,
//! zero Chromium, zero compile-time C-header breakage across Arch/Fedora/Debian/Ubuntu/NixOS).
//! Renders the exact TwinDesk Lampiran 1 frontend directly over `twindeskd` `0600` IPC.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_ulong, c_void};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const GTK_WINDOW_TOPLEVEL: c_int = 0;
const WEBKIT_LOAD_FINISHED: c_int = 3;
// WebKitHardwareAccelerationPolicy::WEBKIT_HARDWARE_ACCELERATION_POLICY_ALWAYS = 1
// Keeps the Wayland GPU compositing layer permanently attached across page switches so
// toggling DOM sections / backdrop-filter cards does not tear down and flash backing tiles.
const WEBKIT_HW_ACCEL_ALWAYS: c_int = 1;

#[repr(C)]
struct GdkRgba {
    red: f64,
    green: f64,
    blue: f64,
    alpha: f64,
}

type GtkInitCheckFn = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char) -> c_int;
type GtkWindowNewFn = unsafe extern "C" fn(c_int) -> *mut c_void;
type GtkWindowSetTitleFn = unsafe extern "C" fn(*mut c_void, *const c_char);
type GtkWindowSetDefaultSizeFn = unsafe extern "C" fn(*mut c_void, c_int, c_int);
type GtkWindowSetIconFromFileFn =
    unsafe extern "C" fn(*mut c_void, *const c_char, *mut *mut c_void) -> c_int;
type GtkWidgetSetSizeRequestFn = unsafe extern "C" fn(*mut c_void, c_int, c_int);
type GtkContainerAddFn = unsafe extern "C" fn(*mut c_void, *mut c_void);
type GtkWidgetShowAllFn = unsafe extern "C" fn(*mut c_void);
type GtkMainFn = unsafe extern "C" fn();
type GtkMainQuitFn = unsafe extern "C" fn();

type GSetPrgnameFn = unsafe extern "C" fn(*const c_char);
type GSignalConnectDataFn = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const c_void,
    *mut c_void,
    *const c_void,
    c_uint,
) -> c_ulong;
type GTimeoutAddFn =
    unsafe extern "C" fn(c_uint, extern "C" fn(*mut c_void) -> c_int, *mut c_void) -> c_uint;

type WebkitWebViewNewFn = unsafe extern "C" fn() -> *mut c_void;
type WebkitWebViewLoadUriFn = unsafe extern "C" fn(*mut c_void, *const c_char);
type WebkitWebViewGetSettingsFn = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type WebkitSettingsSetBoolFn = unsafe extern "C" fn(*mut c_void, c_int);
type WebkitWebViewSetBgColorFn = unsafe extern "C" fn(*mut c_void, *const GdkRgba);
type WebkitWebViewGetTitleFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;

struct WebkitApi {
    gtk_init_check: GtkInitCheckFn,
    gtk_window_new: GtkWindowNewFn,
    gtk_window_set_title: GtkWindowSetTitleFn,
    gtk_window_set_default_size: GtkWindowSetDefaultSizeFn,
    gtk_window_set_icon_from_file: GtkWindowSetIconFromFileFn,
    gtk_widget_set_size_request: GtkWidgetSetSizeRequestFn,
    gtk_container_add: GtkContainerAddFn,
    gtk_widget_show_all: GtkWidgetShowAllFn,
    gtk_main: GtkMainFn,
    gtk_main_quit: GtkMainQuitFn,
    g_set_prgname: GSetPrgnameFn,
    g_signal_connect_data: GSignalConnectDataFn,
    g_timeout_add: GTimeoutAddFn,
    webkit_web_view_new: WebkitWebViewNewFn,
    webkit_web_view_load_uri: WebkitWebViewLoadUriFn,
    webkit_web_view_get_settings: WebkitWebViewGetSettingsFn,
    webkit_settings_set_enable_developer_extras: WebkitSettingsSetBoolFn,
    webkit_settings_set_enable_smooth_scrolling: WebkitSettingsSetBoolFn,
    webkit_settings_set_hardware_acceleration_policy: Option<WebkitSettingsSetBoolFn>,
    webkit_web_view_set_background_color: WebkitWebViewSetBgColorFn,
    webkit_web_view_get_title: WebkitWebViewGetTitleFn,
}

unsafe fn dlopen_any(names: &[&str]) -> Result<*mut c_void, String> {
    for name in names {
        let cname = CString::new(*name).map_err(|e| e.to_string())?;
        // SAFETY: `cname` is a valid NUL-terminated library soname.
        let handle = unsafe { libc::dlopen(cname.as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL) };
        if !handle.is_null() {
            return Ok(handle);
        }
    }
    Err(format!(
        "could not load shared library ({}). Install webkit2gtk-4.1 and gtk3 via your distro package manager.",
        names.join(" / ")
    ))
}

unsafe fn load_sym<T: Copy>(handle: *mut c_void, name: &str) -> Result<T, String> {
    let cname = CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: `handle` is a valid dlopen handle and `cname` is NUL-terminated.
    let ptr = unsafe { libc::dlsym(handle, cname.as_ptr()) };
    if ptr.is_null() {
        return Err(format!("missing symbol {name}"));
    }
    // SAFETY: Caller guarantees `T` matches the exact C function pointer signature of `name`.
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

impl WebkitApi {
    fn load() -> Result<Self, String> {
        // SAFETY: Loading standard system GTK3/GLib/GObject/WebKitGTK shared libraries.
        unsafe {
            let glib = dlopen_any(&["libglib-2.0.so.0", "libglib-2.0.so"])?;
            let gobj = dlopen_any(&["libgobject-2.0.so.0", "libgobject-2.0.so"])?;
            let gtk = dlopen_any(&["libgtk-3.so.0", "libgtk-3.so"])?;
            let wk = dlopen_any(&[
                "libwebkit2gtk-4.1.so.0",
                "libwebkit2gtk-4.1.so",
                "libwebkit2gtk-4.0.so.37",
                "libwebkit2gtk-4.0.so",
            ])?;
            Ok(Self {
                gtk_init_check: load_sym(gtk, "gtk_init_check")?,
                gtk_window_new: load_sym(gtk, "gtk_window_new")?,
                gtk_window_set_title: load_sym(gtk, "gtk_window_set_title")?,
                gtk_window_set_default_size: load_sym(gtk, "gtk_window_set_default_size")?,
                gtk_window_set_icon_from_file: load_sym(gtk, "gtk_window_set_icon_from_file")?,
                gtk_widget_set_size_request: load_sym(gtk, "gtk_widget_set_size_request")?,
                gtk_container_add: load_sym(gtk, "gtk_container_add")?,
                gtk_widget_show_all: load_sym(gtk, "gtk_widget_show_all")?,
                gtk_main: load_sym(gtk, "gtk_main")?,
                gtk_main_quit: load_sym(gtk, "gtk_main_quit")?,
                g_set_prgname: load_sym(glib, "g_set_prgname")?,
                g_signal_connect_data: load_sym(gobj, "g_signal_connect_data")?,
                g_timeout_add: load_sym(glib, "g_timeout_add")?,
                webkit_web_view_new: load_sym(wk, "webkit_web_view_new")?,
                webkit_web_view_load_uri: load_sym(wk, "webkit_web_view_load_uri")?,
                webkit_web_view_get_settings: load_sym(wk, "webkit_web_view_get_settings")?,
                webkit_settings_set_enable_developer_extras: load_sym(
                    wk,
                    "webkit_settings_set_enable_developer_extras",
                )?,
                webkit_settings_set_enable_smooth_scrolling: load_sym(
                    wk,
                    "webkit_settings_set_enable_smooth_scrolling",
                )?,
                webkit_settings_set_hardware_acceleration_policy: load_sym(
                    wk,
                    "webkit_settings_set_hardware_acceleration_policy",
                )
                .ok(),
                webkit_web_view_set_background_color: load_sym(
                    wk,
                    "webkit_web_view_set_background_color",
                )?,
                webkit_web_view_get_title: load_sym(wk, "webkit_web_view_get_title")?,
            })
        }
    }
}

struct CallbackCtx {
    quit_fn: GtkMainQuitFn,
    get_title_fn: WebkitWebViewGetTitleFn,
    auto_close_on_load: bool,
    loaded_ok: AtomicBool,
    loaded_title: std::sync::Mutex<String>,
}

extern "C" fn on_window_destroy(_widget: *mut c_void, data: *mut c_void) {
    if !data.is_null() {
        // SAFETY: `data` points to `CallbackCtx` alive for the entire duration of `gtk_main()`.
        let ctx = unsafe { &*(data.cast::<CallbackCtx>()) };
        unsafe { (ctx.quit_fn)() };
    }
}

extern "C" fn on_load_changed(web_view: *mut c_void, load_event: c_int, data: *mut c_void) {
    if load_event == WEBKIT_LOAD_FINISHED && !data.is_null() {
        // SAFETY: `data` points to `CallbackCtx` alive for the entire duration of `gtk_main()`.
        let ctx = unsafe { &*(data.cast::<CallbackCtx>()) };
        let title_ptr = unsafe { (ctx.get_title_fn)(web_view) };
        if !title_ptr.is_null()
            && let Ok(mut guard) = ctx.loaded_title.lock()
        {
            *guard = unsafe { CStr::from_ptr(title_ptr).to_string_lossy().into_owned() };
        }
        ctx.loaded_ok.store(true, Ordering::SeqCst);
        if ctx.auto_close_on_load {
            unsafe { (ctx.quit_fn)() };
        }
    }
}

extern "C" fn on_once_timeout(data: *mut c_void) -> c_int {
    if !data.is_null() {
        // SAFETY: `data` points to `CallbackCtx` alive for the entire duration of `gtk_main()`.
        let ctx = unsafe { &*(data.cast::<CallbackCtx>()) };
        unsafe { (ctx.quit_fn)() };
    }
    0 // G_SOURCE_REMOVE
}

/// Opens a native GTK3 + WebKitGTK 4.1 window rendering the exact TwinDesk GUI at `url`.
pub fn open_native_webview(
    url: &str,
    icon_path: Option<&Path>,
    once: bool,
) -> Result<(bool, String), String> {
    let api = WebkitApi::load()?;

    // SAFETY: Standard GTK3 + WebKitGTK 4.1 initialization and main loop on main thread.
    unsafe {
        let prg = CString::new("org.twindesk.TwinDesk").unwrap();
        (api.g_set_prgname)(prg.as_ptr());

        let mut argc: c_int = 0;
        let mut argv: *mut *mut c_char = std::ptr::null_mut();
        if (api.gtk_init_check)(&mut argc, &mut argv) == 0 {
            return Err("GTK3 display initialization failed (no Wayland/X11 display?)".into());
        }

        let win = (api.gtk_window_new)(GTK_WINDOW_TOPLEVEL);
        if win.is_null() {
            return Err("gtk_window_new returned null".into());
        }
        let title = CString::new("TwinDesk").unwrap();
        (api.gtk_window_set_title)(win, title.as_ptr());
        (api.gtk_window_set_default_size)(win, 1120, 720);
        (api.gtk_widget_set_size_request)(win, 860, 560);

        if let Some(icon) = icon_path
            && icon.is_file()
            && let Ok(c_icon) = CString::new(icon.display().to_string())
        {
            let mut err: *mut c_void = std::ptr::null_mut();
            let _ = (api.gtk_window_set_icon_from_file)(win, c_icon.as_ptr(), &mut err);
        }

        let webview = (api.webkit_web_view_new)();
        if webview.is_null() {
            return Err("webkit_web_view_new returned null".into());
        }

        let settings = (api.webkit_web_view_get_settings)(webview);
        if !settings.is_null() {
            (api.webkit_settings_set_enable_developer_extras)(settings, 1);
            (api.webkit_settings_set_enable_smooth_scrolling)(settings, 1);
            if let Some(set_hw) = api.webkit_settings_set_hardware_acceleration_policy {
                set_hw(settings, WEBKIT_HW_ACCEL_ALWAYS);
            }
        }

        let bg = GdkRgba {
            red: 12.0 / 255.0,
            green: 14.0 / 255.0,
            blue: 20.0 / 255.0,
            alpha: 1.0,
        };
        (api.webkit_web_view_set_background_color)(webview, &bg);

        let ctx = Box::new(CallbackCtx {
            quit_fn: api.gtk_main_quit,
            get_title_fn: api.webkit_web_view_get_title,
            auto_close_on_load: once,
            loaded_ok: AtomicBool::new(false),
            loaded_title: std::sync::Mutex::new(String::new()),
        });
        let ctx_ptr = (&*ctx as *const CallbackCtx) as *mut c_void;

        let sig_destroy = CString::new("destroy").unwrap();
        (api.g_signal_connect_data)(
            win,
            sig_destroy.as_ptr(),
            on_window_destroy as *const c_void,
            ctx_ptr,
            std::ptr::null(),
            0,
        );

        let sig_load = CString::new("load-changed").unwrap();
        (api.g_signal_connect_data)(
            webview,
            sig_load.as_ptr(),
            on_load_changed as *const c_void,
            ctx_ptr,
            std::ptr::null(),
            0,
        );

        if once {
            (api.g_timeout_add)(5000, on_once_timeout, ctx_ptr);
        }

        (api.gtk_container_add)(win, webview);
        let c_url = CString::new(url).map_err(|e| e.to_string())?;
        (api.webkit_web_view_load_uri)(webview, c_url.as_ptr());
        (api.gtk_widget_show_all)(win);

        (api.gtk_main)();

        let ok = ctx.loaded_ok.load(Ordering::SeqCst);
        let title_out = ctx
            .loaded_title
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        Ok((ok, title_out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_gtk3_and_webkitgtk_symbols_load() {
        // Verifies our dynamic FFI table resolves cleanly on Linux hosts with GTK3 + WebKitGTK 4.1.
        let res = WebkitApi::load();
        assert!(res.is_ok(), "WebkitApi::load failed: {:?}", res.err());
    }
}
