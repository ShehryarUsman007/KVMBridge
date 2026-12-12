//! The scheduled task that starts the input helper with admin rights
//! without asking (see [`crate::helper`]).
//!
//! The installer runs with admin rights and registers one task for the user
//! who installs (`kvmbridge.exe --register-helper`): run it on demand, as
//! that user, with the highest rights the user has. The app, running
//! without admin rights, may start it (the task's security allows that user
//! to run it), and passes the pipe to connect to as its one argument. The
//! uninstaller removes every user's task (`--unregister-helpers`).
//!
//! A user without admin rights has no higher rights to give; their task
//! would run the helper like the app itself, so none is registered for them.

use windows::core::{Interface, BSTR, PWSTR};
use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree, VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TokenElevationType, TokenUser, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::TaskScheduler::*;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::System::Variant::VARIANT;

/// Task names start with this, then the user's SID.
const PREFIX: &str = "KVM Bridge input helper ";
/// TokenElevationTypeLimited: a user with admin rights, running without them.
const ELEVATION_LIMITED: i32 = 3;
/// TokenElevationTypeFull.
const ELEVATION_FULL: i32 = 2;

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

/// This process's token: its user's SID (as a string) and elevation type.
fn token() -> windows::core::Result<(String, i32, bool)> {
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
        let mut kind = TOKEN_ELEVATION_TYPE(0);
        GetTokenInformation(token.0, TokenElevationType, Some((&mut kind as *mut TOKEN_ELEVATION_TYPE).cast()), 4, &mut len)?;
        let mut elevation = TOKEN_ELEVATION::default();
        GetTokenInformation(token.0, TokenElevation, Some((&mut elevation as *mut TOKEN_ELEVATION).cast()), 4, &mut len)?;
        Ok((text, kind.0, elevation.TokenIsElevated != 0))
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

/// This process's user, as a SID string.
pub(crate) fn user_sid() -> windows::core::Result<String> {
    token().map(|(sid, _, _)| sid)
}

/// Registers the task for the user running this, with admin rights (the
/// installer). `exe` is the app that the task starts.
pub fn register(exe: std::path::PathBuf) -> Result<String, String> {
    let (sid, kind, elevated) = token().map_err(|e| e.to_string())?;
    if !elevated || kind != ELEVATION_FULL {
        return Err("only an administrator with admin rights in use can register the helper".into());
    }
    with_com(move || unsafe {
        let s = service()?;
        let task = s.NewTask(0)?;
        let info = task.RegistrationInfo()?;
        info.SetAuthor(&BSTR::from("KVM Bridge"))?;
        info.SetDescription(&BSTR::from(
            "Starts KVM Bridge's keyboard and mouse helper with admin rights, so windows of programs running as administrator can be used from another computer too. Started by KVM Bridge itself; removed when KVM Bridge is uninstalled.",
        ))?;
        let principal = task.Principal()?;
        principal.SetUserId(&BSTR::from(sid.as_str()))?;
        principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
        principal.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;
        let settings = task.Settings()?;
        settings.SetAllowDemandStart(VARIANT_TRUE)?;
        settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
        settings.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
        // No time limit (the default stops a task after 3 days).
        settings.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
        settings.SetMultipleInstances(TASK_INSTANCES_PARALLEL)?;
        // Normal priority (the default, 7, is below normal: the hooks must
        // answer quickly).
        settings.SetPriority(4)?;
        settings.SetAllowHardTerminate(VARIANT_TRUE)?;
        let idle = settings.IdleSettings()?;
        idle.SetStopOnIdleEnd(VARIANT_FALSE)?;
        let action: IExecAction = task.Actions()?.Create(TASK_ACTION_EXEC)?.cast()?;
        action.SetPath(&BSTR::from(exe.to_string_lossy().as_ref()))?;
        action.SetArguments(&BSTR::from("--input-helper $(Arg0)"))?;
        // That user may read and run it; administrators and the system own it.
        let sddl = format!("D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;{sid})");
        root(&s)?.RegisterTaskDefinition(
            &BSTR::from(format!("{PREFIX}{sid}")),
            &task,
            TASK_CREATE_OR_UPDATE.0,
            &VARIANT::from(sid.as_str()),
            &VARIANT::default(),
            TASK_LOGON_INTERACTIVE_TOKEN,
            &VARIANT::from(sddl.as_str()),
        )?;
        Ok(sid)
    })
    .map_err(|e| e.to_string())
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

/// Why the helper cannot be started for this user.
#[derive(Debug)]
pub enum NotStarted {
    /// This user has no higher rights to give (or the app has them already).
    NoAdminRights,
    /// The task is missing (not installed with the installer, or installed
    /// by another user).
    NotSetUp,
    Failed(String),
}

/// Starts the helper through this user's task, telling it the pipe to
/// connect to.
pub fn run(pipe: String) -> Result<(), NotStarted> {
    let (sid, kind, elevated) = token().map_err(|e| NotStarted::Failed(e.to_string()))?;
    if elevated || kind != ELEVATION_LIMITED {
        return Err(NotStarted::NoAdminRights);
    }
    with_com(move || unsafe {
        let task = root(&service()?)?.GetTask(&BSTR::from(format!("{PREFIX}{sid}")))?;
        task.Run(&VARIANT::from(pipe.as_str()))?;
        Ok(())
    })
    .map_err(|e| {
        // The task is not there: ERROR_FILE_NOT_FOUND.
        if e.code().0 as u32 == 0x8007_0002 {
            NotStarted::NotSetUp
        } else {
            NotStarted::Failed(e.to_string())
        }
    })
}
