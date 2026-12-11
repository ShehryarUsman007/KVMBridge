//! Keeping the computer awake, screen included: a turned-off or locked
//! screen stops input sharing. Two blocks are held while it is wanted:
//!
//! * systemd-logind's "sleep" and "idle" inhibitor, which stops the system
//!   from suspending;
//! * the desktop portal's Inhibit request (freedesktop standard) for suspend
//!   and idle, which keeps the screen from turning off and locking, and
//!   covers the desktop's own automatic suspend: that only checks the
//!   desktop's inhibitors, and logind lets a user's suspend through despite
//!   that user's own blocks.
//!
//! Either one may be missing (no logind, no portal); the other still helps.

use ashpd::desktop::inhibit::{InhibitFlags, InhibitOptions, InhibitProxy};
use ashpd::desktop::Request;
use std::os::fd::OwnedFd;
use tokio::sync::watch;

const REASON: &str = "Connected to other computers";

struct Held {
    _logind: Option<OwnedFd>,
    portal: Option<Request<()>>,
}

pub(crate) fn start(mut on: watch::Receiver<bool>) {
    super::spawn_thread("keep-awake", move || async move {
        let mut held: Option<Held> = None;
        loop {
            let want = *on.borrow_and_update();
            if want && held.is_none() {
                held = Some(hold().await);
            } else if !want {
                if let Some(h) = held.take() {
                    release(h).await;
                    tracing::info!("letting this computer sleep again");
                }
            }
            if on.changed().await.is_err() {
                break;
            }
        }
        if let Some(h) = held.take() {
            release(h).await;
        }
    });
}

async fn hold() -> Held {
    let logind = logind_inhibit().await.map_err(|e| tracing::warn!("logind won't block sleep: {e}")).ok();
    let portal = portal_inhibit().await.map_err(|e| tracing::warn!("the desktop won't keep the screen on: {e}")).ok();
    if logind.is_some() || portal.is_some() {
        tracing::info!(
            "keeping this computer awake (system: {}, desktop: {})",
            if logind.is_some() { "yes" } else { "no" },
            if portal.is_some() { "yes" } else { "no" }
        );
    }
    Held { _logind: logind, portal }
}

/// The logind block ends when its file descriptor is closed (also when the
/// process ends); the portal request has to be closed.
async fn release(h: Held) {
    if let Some(r) = h.portal {
        if let Err(e) = r.close().await {
            tracing::warn!("cannot end the desktop's screen and sleep block: {e}");
        }
    }
}

async fn logind_inhibit() -> zbus::Result<OwnedFd> {
    let bus = zbus::Connection::system().await?;
    let reply = bus
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "Inhibit",
            &("sleep:idle", "KVM Bridge", REASON, "block"),
        )
        .await?;
    let fd: zbus::zvariant::OwnedFd = reply.body().deserialize()?;
    Ok(fd.into())
}

async fn portal_inhibit() -> ashpd::Result<Request<()>> {
    let proxy = InhibitProxy::new().await?;
    proxy.inhibit(None, InhibitFlags::Suspend | InhibitFlags::Idle, InhibitOptions::default().set_reason(REASON)).await
}
