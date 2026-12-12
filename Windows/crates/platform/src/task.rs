//! This process's user, and the scheduled tasks that started the input
//! helper before the input service did ([`crate::service`]): installing
//! and uninstalling removes them.

use windows::core::{BSTR, PWSTR};
use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::TaskScheduler::*;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::Variant::VARIANT;

/// Task names start with this, then the user's SID.
const PREFIX: &str = "KVM Bridge input helper ";

/// Runs `f` on a thread of its own with COM set up.
fn with_com<R: Send + 'static>(f: impl FnOnce() -> windows::core::Result<R> + Send + 'static) -> windows::core::Result<R> {
    std::thread::spawn(move || unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let r = f();
        CoUninitialize();
        r
    })
    .join()
    .unwrap_or_else(|_| Err(windows::core::Error::from_hresult(windows::core::HRESULT(-1))))
}

fn service() -> windows::core::Result<ITaskService> {
    let s: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)? };
    let none = VARIANT::default();
    unsafe { s.Connect(&none, &none, &none, &none)? };
    Ok(s)
}

fn root(s: &ITaskService) -> windows::core::Result<ITaskFolder> {
    unsafe { s.GetFolder(&BSTR::from("\\")) }
}

/// This process's user, as a SID string.
pub(crate) fn user_sid() -> windows::core::Result<String> {
    unsafe {
        let mut h = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut h)?;
        let token = Owned(h);
        let mut buf = vec![0u8; 256];
        let mut len = 0;
        GetTokenInformation(token.0, TokenUser, Some(buf.as_mut_ptr().cast()), buf.len() as u32, &mut len)?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut sid)?;
        let text = sid.to_string().unwrap_or_default();
        let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
        Ok(text)
    }
}

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Removes every user's task (the uninstaller). Returns how many there were.
pub fn unregister_all() -> Result<usize, String> {
    with_com(|| unsafe {
        let s = service()?;
        let folder = root(&s)?;
        let tasks = folder.GetTasks(TASK_ENUM_HIDDEN.0)?;
        let mut names = vec![];
        for i in 1..=tasks.Count()? {
            let name = tasks.get_Item(&VARIANT::from(i))?.Name()?.to_string();
            if name.starts_with(PREFIX) {
                names.push(name);
            }
        }
        for n in &names {
            folder.DeleteTask(&BSTR::from(n.as_str()), 0)?;
        }
        Ok(names.len())
    })
    .map_err(|e| e.to_string())
}
