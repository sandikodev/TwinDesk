// TwinDesk v4 — GPL-3.0-only, see LICENSE.
//! Tiny static privileged helper daemon (`org.twindesk.System1` over D-Bus + Polkit).
//! Replaces 15x `pkexec sh -c`, vulnerable `/tmp/twindesk-fix-*` setgid helpers,
//! and the 229 MB root Electron `twindesk-fullkvm.service`.
//!
//! Security invariants:
//! - NEVER spawns `/bin/sh`, `apt`, `pacman`, `dnf`, or arbitrary commands.
//! - Every mutating method requires Polkit authorization (`org.freedesktop.PolicyKit1.Authority`)
//!   against the caller's unique bus name before touching any kernel device.

use std::fs::OpenOptions;
use std::os::fd::OwnedFd;

use tracing::info;
use zbus::connection::Builder;
use zbus::message::Header;
use zbus::zvariant::OwnedFd as ZbusOwnedFd;
use zbus::{Connection, fdo, interface};

struct SystemService {
    conn: Connection,
}

async fn check_polkit(conn: &Connection, sender: &str, action_id: &str) -> Result<bool, fdo::Error> {
    let details: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let subject_details: std::collections::HashMap<&str, zbus::zvariant::Value<'_>> =
        std::collections::HashMap::from([("name", zbus::zvariant::Value::from(sender))]);
    let reply = conn
        .call_method(
            Some("org.freedesktop.PolicyKit1"),
            "/org/freedesktop/PolicyKit1/Authority",
            Some("org.freedesktop.PolicyKit1.Authority"),
            "CheckAuthorization",
            &(
                ("system-bus-name", subject_details),
                action_id,
                details,
                1u32, // AllowUserInteraction
                "",
            ),
        )
        .await
        .map_err(|e| fdo::Error::AccessDenied(format!("polkit check failed: {e}")))?;

    let (authorized, _challenge, _out): (bool, bool, std::collections::HashMap<String, String>) =
        reply
            .body()
            .deserialize()
            .map_err(|e| fdo::Error::Failed(format!("polkit reply decode: {e}")))?;
    Ok(authorized)
}

fn is_allowed_action(action_id: &str) -> bool {
    action_id == "org.twindesk.system.uinput"
}

#[interface(name = "org.twindesk.System1")]
impl SystemService {
    /// Read-only probe: reports available privileged capabilities without elevation.
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }

    /// Polkit-gated FD-passing for `/dev/uinput` (eliminates setgid-`input` binaries and `/tmp` races).
    async fn open_uinput(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<ZbusOwnedFd> {
        let sender = header
            .sender()
            .ok_or_else(|| fdo::Error::AccessDenied("missing D-Bus sender".into()))?
            .as_str();
        let action = "org.twindesk.system.uinput";
        if !is_allowed_action(action) {
            return Err(fdo::Error::AccessDenied("disallowed action".into()));
        }
        let allowed = check_polkit(&self.conn, sender, action).await?;
        if !allowed {
            return Err(fdo::Error::AccessDenied(
                "Polkit denied org.twindesk.system.uinput".into(),
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/uinput")
            .map_err(|e| fdo::Error::Failed(format!("open /dev/uinput failed: {e}")))?;
        let owned: OwnedFd = file.into();
        Ok(ZbusOwnedFd::from(owned))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    twindesk_os::harden_process();
    tracing_subscriber::fmt().init();

    let conn = Connection::system().await?;
    let service = SystemService { conn: conn.clone() };
    let _registered = Builder::system()?
        .name("org.twindesk.System1")?
        .serve_at("/org/twindesk/System1", service)?
        .build()
        .await?;

    info!(
        version = env!("CARGO_PKG_VERSION"),
        "twindesk-sysd listening on system D-Bus org.twindesk.System1"
    );
    tokio::signal::ctrl_c().await?;
    info!("twindesk-sysd stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_uinput_polkit_action_is_permitted() {
        assert!(is_allowed_action("org.twindesk.system.uinput"));
        assert!(!is_allowed_action("org.freedesktop.policykit.exec"));
        assert!(!is_allowed_action(""));
    }
}
