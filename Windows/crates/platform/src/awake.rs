//! Keeping the computer awake, screen included: a turned-off or locked
//! screen stops input sharing. While it is wanted, one power request asks
//! Windows to keep the system running and the display on, so it neither
//! sleeps nor turns the screen off (and locks) after the idle timeout. The
//! reason is shown by `powercfg /requests`. Closing the request's handle
//! ends it, and Windows closes it when the process ends.

use tokio::sync::watch;
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Power::{PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired, PowerSetRequest};
use windows::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
use windows::Win32::System::Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};

const REASON: &str = "KVM Bridge: connected to other computers";

pub(crate) async fn run(mut on: watch::Receiver<bool>) {
    let mut held: Option<Held> = None;
    loop {
        let want = *on.borrow_and_update();
        if want && held.is_none() {
            held = hold().map_err(|e| tracing::warn!("cannot keep this computer awake: {e}")).ok();
        } else if !want && held.take().is_some() {
            tracing::info!("letting this computer sleep again");
        }
        if on.changed().await.is_err() {
            break;
        }
    }
}

struct Held(HANDLE);

// A power request handle is not tied to the thread that made it.
unsafe impl Send for Held {}

impl Drop for Held {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn hold() -> windows::core::Result<Held> {
    let mut reason: Vec<u16> = REASON.encode_utf16().chain([0]).collect();
    let context = REASON_CONTEXT {
        Version: POWER_REQUEST_CONTEXT_VERSION,
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(reason.as_mut_ptr()) },
    };
    // Windows copies the reason, so `reason` only has to live through the call.
    let held = Held(unsafe { PowerCreateRequest(&context)? });
    unsafe {
        PowerSetRequest(held.0, PowerRequestSystemRequired)?;
        PowerSetRequest(held.0, PowerRequestDisplayRequired)?;
    }
    tracing::info!("keeping this computer awake (screen included)");
    Ok(held)
}
