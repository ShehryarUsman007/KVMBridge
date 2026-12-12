//! Windows backends for KVM Bridge.
//!
//! [`start`] wires the engine's backend channels to the Windows
//! implementation. The engine is the Linux folder's core crate. The
//! keyboard and mouse run in an input helper with admin rights when they
//! can ([`helper`]).

mod awake;
mod clipboard;
mod desktop;
pub mod clipfmt;
pub mod dnd;
pub mod edges;
mod emulation;
mod helper;
mod input;
pub mod keymap;
mod screens;
mod service;
mod task;

use kvmbridge_core::platform::*;
pub use input::TEST_TAG;
use std::path::PathBuf;

/// Pausing this computer's keyboard and mouse needs no one-time setup on
/// Windows.
pub fn setup_input_pause() -> Result<(), String> {
    Err("Not needed on this system".into())
}

/// Keeps this computer and its screen awake while `on` is true, until the
/// sender is dropped.
pub async fn keep_awake(on: tokio::sync::watch::Receiver<bool>) {
    awake::run(on).await
}

/// Start the input, clipboard and drag-and-drop backends. `state_dir` is
/// used for small state. Must run before any window is created (it makes the
/// process per-monitor DPI aware), inside a tokio runtime.
pub fn start(sides: PlatformSides, state_dir: PathBuf) {
    let _ = state_dir;
    let PlatformSides { capture, emulation, clipboard, dnd } = sides;
    // Debug aid: run without touching input, the clipboard or drags (e.g. a
    // second instance on the same machine for testing).
    if std::env::var_os("KVMBRIDGE_NO_INPUT").is_some() {
        let why = "Disabled (KVMBRIDGE_NO_INPUT is set)";
        capture.unavailable(why, CaptureEvent::Status);
        emulation.unavailable(why, EmulationEvent::Status);
        clipboard.unavailable(why, ClipboardEvent::Status);
        dnd.unavailable(why, DndEvent::Status);
        return;
    }
    screens::init_dpi();
    let _ = emulation.events.send(EmulationEvent::Geometry(screens::desktop()));
    tokio::spawn(helper::start(capture, emulation));
    match clipboard::ClipThread::spawn(clipboard.events.clone(), tokio::runtime::Handle::current()) {
        Ok(thread) => {
            tokio::spawn(clipboard_commands(clipboard, thread));
        }
        Err(e) => {
            tracing::warn!("clipboard unavailable: {e}");
            clipboard.unavailable(format!("The clipboard is not available: {e}"), ClipboardEvent::Status);
        }
    }
    dnd::start(dnd);
}

/// `kvmbridge.exe --input-helper <pipe> [<app pid>]`: the input helper (see
/// [`helper`]), started by the input service for the app with that process
/// id. Returns the process's exit code.
pub fn run_input_helper(pipe: &str, app: Option<u32>) -> i32 {
    helper::run(pipe, app)
}

/// `kvmbridge.exe --service`: the input service, started by Windows.
pub fn run_input_service() -> i32 {
    service::run()
}

/// `kvmbridge.exe --register-helper`, run by the installer with admin
/// rights: installs and starts the input service (and removes the scheduled
/// tasks that started the helper before).
pub fn register_input_helper() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let _ = task::unregister_all();
    service::install(&exe)
}

/// `kvmbridge.exe --unregister-helpers`, run by the uninstaller: stops and
/// removes the input service (and old scheduled tasks).
pub fn unregister_input_helpers() -> Result<(), String> {
    let tasks = task::unregister_all();
    service::uninstall().and(tasks.map(|_| ()))
}

/// This computer's keyboard and mouse, in this process: the hooks and
/// SendInput (in the app, or in the input helper).
fn start_input(capture: BackendSide<CaptureCommand, CaptureEvent>, emulation: BackendSide<EmulationCommand, EmulationEvent>) {
    match input::InputThread::spawn(capture.events.clone(), emulation.events.clone()) {
        Ok(thread) => {
            tokio::spawn(capture_commands(capture, thread));
        }
        Err(e) => {
            tracing::warn!("input capture unavailable: {e}");
            capture.unavailable(format!("Input capture is not available: {e}"), CaptureEvent::Status);
        }
    }
    // A thread of its own: it moves to the desktop Windows shows.
    let spawned = std::thread::Builder::new().name("kvmb-emulation".into()).spawn(move || {
        match tokio::runtime::Builder::new_current_thread().enable_time().build() {
            Ok(rt) => rt.block_on(emulation::run(emulation)),
            Err(e) => {
                tracing::warn!("input emulation unavailable: {e}");
                emulation.unavailable(format!("Input emulation is not available: {e}"), EmulationEvent::Status);
            }
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("input emulation unavailable: {e}");
    }
}

/// Hands the engine's clipboard commands to the clipboard thread.
async fn clipboard_commands(mut side: BackendSide<ClipboardCommand, ClipboardEvent>, clip: clipboard::ClipThread) {
    while let Some(c) = side.commands.recv().await {
        clip.send(clipboard::Cmd::Engine(c));
    }
    clip.send(clipboard::Cmd::Stop);
}

/// Hands the engine's capture commands to the input thread.
async fn capture_commands(mut side: BackendSide<CaptureCommand, CaptureEvent>, input: input::InputThread) {
    while let Some(c) = side.commands.recv().await {
        input.send(match c {
            CaptureCommand::SetEdges(e) => input::Cmd::Edges(e),
            CaptureCommand::Release { pos } => input::Cmd::Release(pos),
            CaptureCommand::Enable(on) => input::Cmd::Enable(on),
            CaptureCommand::Restart => input::Cmd::Restart,
            CaptureCommand::BlockLocalInput(on) => input::Cmd::Block(on),
        });
    }
    // The engine is gone: input must be free.
    input.send(input::Cmd::Stop);
}
