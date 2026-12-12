//! The desktop Windows shows: the normal one ("Default"), or a secure one
//! ("Winlogon": the lock screen, the UAC prompt, Ctrl+Alt+Del).
//!
//! Input injected by a thread reaches only the desktop that thread is on.
//! The input helper runs as the system account, which may switch to the
//! secure desktop, so another computer can answer a UAC prompt and unlock
//! this one; the app itself may not, and its input stops there.

use std::cell::Cell;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop, DESKTOP_READOBJECTS,
    HDESK, UOI_NAME,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

/// GENERIC_ALL: injecting input needs DESKTOP_JOURNALPLAYBACK, among others.
const ALL_ACCESS: u32 = 0x1000_0000;

thread_local! {
    /// The desktop this thread switched to (closed when it switches again).
    static ATTACHED: Cell<HDESK> = const { Cell::new(std::ptr::null_mut()) };
}

fn name(h: HDESK) -> Option<String> {
    let mut buf = [0u16; 64];
    let mut len = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(h, UOI_NAME, buf.as_mut_ptr().cast(), std::mem::size_of_val(&buf) as u32, &mut len)
    };
    if ok == 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..n]))
}

/// The desktop the user sees is the one this thread is on (not the lock
/// screen or a UAC prompt, for the input thread on the normal desktop).
pub(crate) fn input_is_on_this_desktop() -> bool {
    let h = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if h.is_null() {
        // Not allowed to look: a secure desktop, and this is not the system.
        return false;
    }
    let input = name(h);
    unsafe { CloseDesktop(h) };
    let mine = name(unsafe { GetThreadDesktop(GetCurrentThreadId()) });
    input.is_some() && input == mine
}

/// Moves this thread to the desktop the user sees, if it is on another one
/// and may switch. Returns whether it moved. The thread must not own windows
/// or hooks (Windows refuses then).
pub(crate) fn follow_input() -> bool {
    let h = unsafe { OpenInputDesktop(0, 0, ALL_ACCESS) };
    if h.is_null() {
        return false;
    }
    let input = name(h);
    let mine = name(unsafe { GetThreadDesktop(GetCurrentThreadId()) });
    if input.is_none() || input == mine || unsafe { SetThreadDesktop(h) } == 0 {
        unsafe { CloseDesktop(h) };
        return false;
    }
    let old = ATTACHED.with(|a| a.replace(h));
    if !old.is_null() {
        unsafe { CloseDesktop(old) };
    }
    tracing::info!("injected input goes to the {} desktop now", input.unwrap_or_default());
    true
}
