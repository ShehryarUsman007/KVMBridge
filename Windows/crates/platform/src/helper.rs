//! The input helper: this computer's keyboard and mouse (the hooks and
//! SendInput, [`crate::input`] and [`crate::emulation`]) in a process of
//! their own, running as the system account in this user's session.
//!
//! Windows keeps a program without admin rights away from windows of
//! programs that run as administrator (its hooks see nothing typed into
//! them, and what it injects does not reach them), and away from the secure
//! desktop of the UAC prompt and the lock screen. The whole app cannot run
//! with more rights, because Windows also blocks drag and drop between
//! Explorer and an app that has them. So only input runs in the helper: the
//! same exe started with `--input-helper <pipe> <app pid>` by the input
//! service ([`crate::service`], installed by the installer), which the app
//! asks for one. It talks to the app over a named pipe that only this user
//! and the system can open: the engine's capture and emulation messages,
//! and what input and drag and drop tell each other.
//!
//! Without the service (not installed with the installer), or when the
//! helper stops, input runs in the app as before.
//!
//! Safety: hooks end with the helper, so input is free if it stops; it stops
//! when the app does (the pipe closes); a key or button it pressed for the
//! controlling computer is let go again by the app's own input when it
//! takes over.

use crate::{dnd, input, service, task};
use kvmbridge_core::layout::Desktop;
use kvmbridge_core::platform::{
    backend_pair, BackendSide, BackendStatus, CaptureCommand, CaptureEvent, EmulationCommand, EmulationEvent,
    GuardStatus,
};
use kvmbridge_core::types::{Edge, Point};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;

type CaptureSide = BackendSide<CaptureCommand, CaptureEvent>;
type EmulationSide = BackendSide<EmulationCommand, EmulationEvent>;

/// How long the app waits for the helper to start and answer.
const START_WAIT: Duration = Duration::from_secs(5);
/// Largest message on the pipe.
const MAX_FRAME: usize = 4 << 20;

// ---------------------------------------------------------------- messages

#[derive(Serialize, Deserialize, Debug)]
enum ToHelper {
    Capture(Capture),
    Emulation(Emulation),
    /// A drag is over the drag-and-drop thread's guard window.
    GuardOver(bool),
    /// Move the parked cursor a pixel and back.
    Nudge,
}

#[derive(Serialize, Deserialize, Debug)]
enum ToMain {
    Hello { version: String },
    Captured(Captured),
    Emulated(Emulated),
    /// Input is taken for another screen.
    Taken(bool),
    Dnd(DndSignal),
    Log { level: u8, message: String },
}

/// What input tells drag and drop ([`crate::dnd`]'s functions of the same names).
#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
pub(crate) enum DndSignal {
    LeftHeldAcross,
    LeftLetGo,
    LeftBackHome,
    CarryHeld,
    CarryLetGo,
}

#[derive(Serialize, Deserialize, Debug)]
enum Capture {
    SetEdges(Vec<Edge>),
    Release { pos: Option<Point> },
    Enable(bool),
    Restart,
    BlockLocalInput(bool),
}

#[derive(Serialize, Deserialize, Debug)]
enum Captured {
    Status(BackendStatus),
    Geometry(Desktop),
    Activated { edge: Edge, pos: Point },
    Motion { dx: f64, dy: f64 },
    Button { button: u32, pressed: bool },
    Scroll { dx: f64, dy: f64 },
    ScrollDiscrete { dx: i32, dy: i32 },
    Key { code: u32, pressed: bool },
    Deactivated,
    Guard(GuardStatus),
}

#[derive(Serialize, Deserialize, Debug)]
enum Emulation {
    Enter { pos: Point },
    MoveAbs { pos: Point },
    MoveRel { dx: f64, dy: f64 },
    Button { button: u32, pressed: bool },
    Key { code: u32, pressed: bool },
    Scroll { dx: f64, dy: f64 },
    ScrollDiscrete { dx: i32, dy: i32 },
    Leave { park: Option<Point> },
    Restart,
}

#[derive(Serialize, Deserialize, Debug)]
enum Emulated {
    Status(BackendStatus),
    Geometry(Desktop),
}

impl From<CaptureCommand> for Capture {
    fn from(c: CaptureCommand) -> Self {
        match c {
            CaptureCommand::SetEdges(e) => Capture::SetEdges(e),
            CaptureCommand::Release { pos } => Capture::Release { pos },
            CaptureCommand::Enable(on) => Capture::Enable(on),
            CaptureCommand::Restart => Capture::Restart,
            CaptureCommand::BlockLocalInput(on) => Capture::BlockLocalInput(on),
        }
    }
}

impl From<Capture> for CaptureCommand {
    fn from(c: Capture) -> Self {
        match c {
            Capture::SetEdges(e) => CaptureCommand::SetEdges(e),
            Capture::Release { pos } => CaptureCommand::Release { pos },
            Capture::Enable(on) => CaptureCommand::Enable(on),
            Capture::Restart => CaptureCommand::Restart,
            Capture::BlockLocalInput(on) => CaptureCommand::BlockLocalInput(on),
        }
    }
}

impl From<CaptureEvent> for Captured {
    fn from(e: CaptureEvent) -> Self {
        match e {
            CaptureEvent::Status(s) => Captured::Status(s),
            CaptureEvent::Geometry(d) => Captured::Geometry(d),
            CaptureEvent::Activated { edge, pos } => Captured::Activated { edge, pos },
            CaptureEvent::Motion { dx, dy } => Captured::Motion { dx, dy },
            CaptureEvent::Button { button, pressed } => Captured::Button { button, pressed },
            CaptureEvent::Scroll { dx, dy } => Captured::Scroll { dx, dy },
            CaptureEvent::ScrollDiscrete { dx, dy } => Captured::ScrollDiscrete { dx, dy },
            CaptureEvent::Key { code, pressed } => Captured::Key { code, pressed },
            CaptureEvent::Deactivated => Captured::Deactivated,
            CaptureEvent::Guard(g) => Captured::Guard(g),
        }
    }
}

impl From<Captured> for CaptureEvent {
    fn from(e: Captured) -> Self {
        match e {
            Captured::Status(s) => CaptureEvent::Status(s),
            Captured::Geometry(d) => CaptureEvent::Geometry(d),
            Captured::Activated { edge, pos } => CaptureEvent::Activated { edge, pos },
            Captured::Motion { dx, dy } => CaptureEvent::Motion { dx, dy },
            Captured::Button { button, pressed } => CaptureEvent::Button { button, pressed },
            Captured::Scroll { dx, dy } => CaptureEvent::Scroll { dx, dy },
            Captured::ScrollDiscrete { dx, dy } => CaptureEvent::ScrollDiscrete { dx, dy },
            Captured::Key { code, pressed } => CaptureEvent::Key { code, pressed },
            Captured::Deactivated => CaptureEvent::Deactivated,
            Captured::Guard(g) => CaptureEvent::Guard(g),
        }
    }
}

impl From<EmulationCommand> for Emulation {
    fn from(c: EmulationCommand) -> Self {
        match c {
            EmulationCommand::Enter { pos } => Emulation::Enter { pos },
            EmulationCommand::MoveAbs { pos } => Emulation::MoveAbs { pos },
            EmulationCommand::MoveRel { dx, dy } => Emulation::MoveRel { dx, dy },
            EmulationCommand::Button { button, pressed } => Emulation::Button { button, pressed },
            EmulationCommand::Key { code, pressed } => Emulation::Key { code, pressed },
            EmulationCommand::Scroll { dx, dy } => Emulation::Scroll { dx, dy },
            EmulationCommand::ScrollDiscrete { dx, dy } => Emulation::ScrollDiscrete { dx, dy },
            EmulationCommand::Leave { park } => Emulation::Leave { park },
            EmulationCommand::Restart => Emulation::Restart,
        }
    }
}

impl From<Emulation> for EmulationCommand {
    fn from(c: Emulation) -> Self {
        match c {
            Emulation::Enter { pos } => EmulationCommand::Enter { pos },
            Emulation::MoveAbs { pos } => EmulationCommand::MoveAbs { pos },
            Emulation::MoveRel { dx, dy } => EmulationCommand::MoveRel { dx, dy },
            Emulation::Button { button, pressed } => EmulationCommand::Button { button, pressed },
            Emulation::Key { code, pressed } => EmulationCommand::Key { code, pressed },
            Emulation::Scroll { dx, dy } => EmulationCommand::Scroll { dx, dy },
            Emulation::ScrollDiscrete { dx, dy } => EmulationCommand::ScrollDiscrete { dx, dy },
            Emulation::Leave { park } => EmulationCommand::Leave { park },
            Emulation::Restart => EmulationCommand::Restart,
        }
    }
}

impl From<EmulationEvent> for Emulated {
    fn from(e: EmulationEvent) -> Self {
        match e {
            EmulationEvent::Status(s) => Emulated::Status(s),
            EmulationEvent::Geometry(d) => Emulated::Geometry(d),
        }
    }
}

impl From<Emulated> for EmulationEvent {
    fn from(e: Emulated) -> Self {
        match e {
            Emulated::Status(s) => EmulationEvent::Status(s),
            Emulated::Geometry(d) => EmulationEvent::Geometry(d),
        }
    }
}

// ---------------------------------------------------------------- the link

/// In the helper: messages to the app.
static TO_MAIN: OnceLock<UnboundedSender<ToMain>> = OnceLock::new();
/// In the app, while the helper runs: messages to it.
static TO_HELPER: Mutex<Option<UnboundedSender<ToHelper>>> = Mutex::new(None);

impl DndSignal {
    fn apply(self) {
        match self {
            DndSignal::LeftHeldAcross => dnd::left_held_across(),
            DndSignal::LeftLetGo => dnd::left_let_go(),
            DndSignal::LeftBackHome => dnd::left_back_home(),
            DndSignal::CarryHeld => dnd::carry_held(),
            DndSignal::CarryLetGo => dnd::carry_let_go(),
        }
    }
}

/// Input tells drag and drop something: right here, or in the app when this
/// is the helper.
pub(crate) fn dnd_signal(s: DndSignal) {
    match TO_MAIN.get() {
        Some(tx) => {
            if matches!(s, DndSignal::LeftHeldAcross) {
                // As the app's drag-and-drop thread does: no drag is over the
                // guard window it is about to show.
                dnd::mirror_guard_over(false);
            }
            let _ = tx.send(ToMain::Dnd(s));
        }
        None => s.apply(),
    }
}

/// Input was taken or given back (in the helper: tell the app).
pub(crate) fn taken_changed(on: bool) {
    if let Some(tx) = TO_MAIN.get() {
        let _ = tx.send(ToMain::Taken(on));
    }
}

fn to_helper(m: ToHelper) -> bool {
    match TO_HELPER.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(tx) => tx.send(m).is_ok(),
        None => false,
    }
}

/// The drag-and-drop thread's guard window got or lost a drag (in the app:
/// tell the helper, whose hook asks).
pub(crate) fn guard_over_changed(on: bool) {
    to_helper(ToHelper::GuardOver(on));
}

/// Drag and drop wants the parked cursor nudged, and input runs in the helper.
pub(crate) fn nudge_helper() {
    to_helper(ToHelper::Nudge);
}

// ---------------------------------------------------------------- pipe

struct Conn {
    incoming: UnboundedReceiver<ToMain>,
    outgoing: UnboundedSender<ToHelper>,
    tasks: [JoinHandle<()>; 2],
}

impl Drop for Conn {
    fn drop(&mut self) {
        // Closes the pipe, so the helper stops.
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// Reads one message (`None`: the pipe closed, or a bad message).
pub(crate) async fn read_frame<R: AsyncRead + Unpin, T: DeserializeOwned>(r: &mut R) -> Option<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await.ok()?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return None;
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await.ok()?;
    serde_json::from_slice(&buf).ok()
}

/// Writes one message.
pub(crate) async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(w: &mut W, m: &T) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(m)?;
    let mut frame = (bytes.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(&bytes);
    w.write_all(&frame).await
}

/// Reads messages until the pipe closes.
fn reader<R: AsyncRead + Unpin + Send + 'static, T: DeserializeOwned + Send + 'static>(
    mut r: R,
) -> (UnboundedReceiver<T>, JoinHandle<()>) {
    let (tx, rx) = unbounded_channel();
    let task = tokio::spawn(async move {
        loop {
            let mut len = [0u8; 4];
            if r.read_exact(&mut len).await.is_err() {
                break;
            }
            let len = u32::from_le_bytes(len) as usize;
            if len > MAX_FRAME {
                tracing::warn!("input helper: message too large ({len} bytes)");
                break;
            }
            let mut buf = vec![0u8; len];
            if r.read_exact(&mut buf).await.is_err() {
                break;
            }
            match serde_json::from_slice(&buf) {
                Ok(m) => {
                    if tx.send(m).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!("input helper: bad message: {e}");
                    break;
                }
            }
        }
    });
    (rx, task)
}

/// Writes messages until they stop coming or the pipe closes.
fn writer<W: AsyncWrite + Unpin + Send + 'static, T: Serialize + Send + 'static>(
    mut w: W,
) -> (UnboundedSender<T>, JoinHandle<()>) {
    let (tx, mut rx) = unbounded_channel::<T>();
    let task = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            let Ok(bytes) = serde_json::to_vec(&m) else { continue };
            let mut frame = (bytes.len() as u32).to_le_bytes().to_vec();
            frame.extend_from_slice(&bytes);
            if w.write_all(&frame).await.is_err() {
                break;
            }
        }
    });
    (tx, task)
}

/// The process id at the other end of a pipe (its server, or its client).
pub(crate) fn peer_pid(pipe: windows::Win32::Foundation::HANDLE, server: bool) -> Option<u32> {
    use windows::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};
    let mut pid = 0u32;
    unsafe {
        if server {
            GetNamedPipeServerProcessId(pipe, &mut pid).ok()?;
        } else {
            GetNamedPipeClientProcessId(pipe, &mut pid).ok()?;
        }
    }
    Some(pid)
}

/// The full path of the process at the other end of a pipe.
fn peer_exe(pipe: windows::Win32::Foundation::HANDLE, server: bool) -> Option<std::path::PathBuf> {
    process_exe(peer_pid(pipe, server)?)
}

/// The full path of a process's exe.
pub(crate) fn process_exe(pid: u32) -> Option<std::path::PathBuf> {
    use windows::core::PWSTR;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = windows::Win32::Foundation::CloseHandle(h);
        r.ok()?;
        Some(std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
    }
}

pub(crate) fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// A pipe only this user and the system can open (not other users, not
/// programs running with less than this app's rights).
fn create_pipe(name: &str) -> Result<NamedPipeServer, String> {
    let sid = task::user_sid().map_err(|e| format!("cannot read this user: {e}"))?;
    secure_pipe(name, &format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)"), true, Some(1))
}

/// A local pipe with the security `sddl`.
pub(crate) fn secure_pipe(name: &str, sddl: &str, first: bool, max: Option<usize>) -> Result<NamedPipeServer, String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    let sddl = HSTRING::from(sddl);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None)
            .map_err(|e| format!("cannot make the pipe's security: {e}"))?;
    }
    let mut attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let mut options = ServerOptions::new();
    options.first_pipe_instance(first).reject_remote_clients(true);
    if let Some(max) = max {
        options.max_instances(max);
    }
    let server = unsafe { options.create_with_security_attributes_raw(name, (&mut attrs as *mut SECURITY_ATTRIBUTES).cast()) };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    server.map_err(|e| format!("cannot make the pipe: {e}"))
}

// ---------------------------------------------------------------- the app

/// Starts this computer's keyboard and mouse: in the helper if it can run,
/// here otherwise (and here again if the helper stops).
pub(crate) async fn start(capture: CaptureSide, emulation: EmulationSide) {
    let (capture, emulation, replay) = if std::env::var_os("KVMBRIDGE_NO_HELPER").is_some() {
        (capture, emulation, Replay::default())
    } else {
        match connect().await {
            Ok(conn) => {
                tracing::info!("keyboard and mouse run in the input helper (system account)");
                match bridge(conn, capture, emulation).await {
                    Some(back) => back,
                    None => return,
                }
            }
            Err(why) => {
                tracing::info!("keyboard and mouse run in the app: {why}");
                (capture, emulation, Replay::default())
            }
        }
    };
    let (capture, emulation) = replay.apply(capture, emulation);
    crate::start_input(capture, emulation);
}

async fn connect() -> Result<Conn, String> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let name = format!("{PIPE_PREFIX}{}-{:x}", std::process::id(), nanos as u64);
    let server = create_pipe(&name)?;
    let pipe = name.clone();
    // Debug aid for tests: start the helper as a plain child process,
    // `program|arg|...` with the pipe in KVMBRIDGE_HELPER_PIPE, instead of
    // by the input service (installed by the installer).
    if let Ok(cmd) = std::env::var("KVMBRIDGE_TEST_HELPER") {
        let mut parts = cmd.split('|');
        let program = parts.next().unwrap_or_default();
        std::process::Command::new(program)
            .args(parts)
            .env("KVMBRIDGE_HELPER_PIPE", &pipe)
            .spawn()
            .map_err(|e| format!("cannot start the test helper: {e}"))?;
    } else {
        service::ask(pipe).await?;
    }
    finish_connect(server).await
}

async fn finish_connect(server: NamedPipeServer) -> Result<Conn, String> {
    match tokio::time::timeout(START_WAIT, server.connect()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(format!("the input helper did not connect: {e}")),
        Err(_) => return Err("the input helper did not connect in time".into()),
    }
    use std::os::windows::io::AsRawHandle;
    let handle = windows::Win32::Foundation::HANDLE(server.as_raw_handle());
    match (peer_exe(handle, false), std::env::current_exe()) {
        (Some(peer), Ok(me)) if !same_file(&peer, &me) => {
            tracing::info!("the input helper is {} (this app is {})", peer.display(), me.display());
        }
        // A process of the system account (the helper the service started)
        // does not let this user look at it; only this user and the system
        // may open the pipe anyway.
        _ => {}
    }
    let (r, w) = tokio::io::split(server);
    let (incoming, read) = reader::<_, ToMain>(r);
    let (outgoing, write) = writer::<_, ToHelper>(w);
    // Dropped on any error below, which closes the pipe and stops the helper.
    let mut conn = Conn { incoming, outgoing, tasks: [read, write] };
    match tokio::time::timeout(START_WAIT, conn.incoming.recv()).await {
        Ok(Some(ToMain::Hello { version })) if version == env!("CARGO_PKG_VERSION") => Ok(conn),
        Ok(Some(ToMain::Hello { version })) => {
            Err(format!("the input helper is version {version}, this app {}", env!("CARGO_PKG_VERSION")))
        }
        _ => Err("the input helper did not answer".into()),
    }
}

/// Passes messages between the engine and the helper until either is gone.
/// The helper gone, the engine's sides come back (with what the app's own
/// input has to do to take over).
async fn bridge(
    mut conn: Conn,
    mut capture: CaptureSide,
    mut emulation: EmulationSide,
) -> Option<(CaptureSide, EmulationSide, Replay)> {
    *TO_HELPER.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn.outgoing.clone());
    let mut replay = Replay::default();
    let mut taken = false;
    loop {
        tokio::select! {
            c = capture.commands.recv() => match c {
                Some(c) => {
                    replay.capture(&c);
                    let _ = conn.outgoing.send(ToHelper::Capture(c.into()));
                }
                None => break,
            },
            c = emulation.commands.recv() => match c {
                Some(c) => {
                    replay.emulation(&c);
                    let _ = conn.outgoing.send(ToHelper::Emulation(c.into()));
                }
                None => break,
            },
            m = conn.incoming.recv() => match m {
                Some(ToMain::Captured(e)) => {
                    let _ = capture.events.send(e.into());
                }
                Some(ToMain::Emulated(e)) => {
                    let _ = emulation.events.send(e.into());
                }
                Some(ToMain::Taken(on)) => {
                    taken = on;
                    input::mirror_taken(on);
                }
                Some(ToMain::Dnd(s)) => s.apply(),
                Some(ToMain::Log { level, message }) => match level {
                    0 => tracing::error!("input helper: {message}"),
                    1 => tracing::warn!("input helper: {message}"),
                    _ => tracing::info!("input helper: {message}"),
                },
                Some(ToMain::Hello { .. }) => {}
                None => {
                    *TO_HELPER.lock().unwrap_or_else(|e| e.into_inner()) = None;
                    tracing::warn!("the input helper stopped: keyboard and mouse run in the app now");
                    if taken {
                        input::mirror_taken(false);
                        let _ = capture.events.send(CaptureEvent::Deactivated);
                    }
                    return Some((capture, emulation, replay));
                }
            },
        }
    }
    // The engine is gone: dropping the pipe stops the helper.
    *TO_HELPER.lock().unwrap_or_else(|e| e.into_inner()) = None;
    input::mirror_taken(false);
    None
}

/// What the app's own input needs to carry on where the helper stopped.
#[derive(Default)]
struct Replay {
    edges: Option<Vec<Edge>>,
    enabled: Option<bool>,
    blocking: Option<bool>,
    /// Pressed for the controlling computer and not let go yet.
    keys: HashSet<u32>,
    buttons: HashSet<u32>,
}

impl Replay {
    fn capture(&mut self, c: &CaptureCommand) {
        match c {
            CaptureCommand::SetEdges(e) => self.edges = Some(e.clone()),
            CaptureCommand::Enable(on) => self.enabled = Some(*on),
            CaptureCommand::BlockLocalInput(on) => self.blocking = Some(*on),
            _ => {}
        }
    }

    fn emulation(&mut self, c: &EmulationCommand) {
        match c {
            EmulationCommand::Key { code, pressed: true } => {
                self.keys.insert(*code);
            }
            EmulationCommand::Key { code, pressed: false } => {
                self.keys.remove(code);
            }
            EmulationCommand::Button { button, pressed: true } => {
                self.buttons.insert(*button);
            }
            EmulationCommand::Button { button, pressed: false } => {
                self.buttons.remove(button);
            }
            EmulationCommand::Leave { .. } => {
                self.keys.clear();
                self.buttons.clear();
            }
            _ => {}
        }
    }

    /// The engine's sides, with this sent first.
    fn apply(self, capture: CaptureSide, emulation: EmulationSide) -> (CaptureSide, EmulationSide) {
        let mut first = vec![];
        first.extend(self.edges.map(CaptureCommand::SetEdges));
        first.extend(self.enabled.map(CaptureCommand::Enable));
        first.extend(self.blocking.map(CaptureCommand::BlockLocalInput));
        let capture = prepend(capture, first);
        let mut first = vec![];
        first.extend(self.keys.into_iter().map(|code| EmulationCommand::Key { code, pressed: false }));
        first.extend(self.buttons.into_iter().map(|button| EmulationCommand::Button { button, pressed: false }));
        let emulation = prepend(emulation, first);
        (capture, emulation)
    }
}

fn prepend<C: Send + 'static, E>(side: BackendSide<C, E>, first: Vec<C>) -> BackendSide<C, E> {
    if first.is_empty() {
        return side;
    }
    let BackendSide { mut commands, events } = side;
    let (tx, rx) = unbounded_channel();
    for c in first {
        let _ = tx.send(c);
    }
    tokio::spawn(async move {
        while let Some(c) = commands.recv().await {
            if tx.send(c).is_err() {
                break;
            }
        }
    });
    BackendSide { commands: rx, events }
}

// ---------------------------------------------------------------- the helper

/// The start of every pipe the app makes for the helper.
pub(crate) const PIPE_PREFIX: &str = r"\\.\pipe\kvmbridge-input-";

/// `kvmbridge.exe --input-helper <pipe> [<app pid>]`: runs until the app
/// closes the pipe.
pub fn run(pipe: &str, app: Option<u32>) -> i32 {
    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => rt,
        Err(_) => return 1,
    };
    rt.block_on(helper_main(pipe, app))
}

async fn helper_main(pipe: &str, app: Option<u32>) -> i32 {
    let (out, out_rx) = unbounded_channel::<ToMain>();
    let _ = TO_MAIN.set(out.clone());
    let _ = tracing::subscriber::set_global_default(Forward);
    if !pipe.starts_with(PIPE_PREFIX) {
        return 2;
    }
    let mut tries = 0;
    let client = loop {
        match ClientOptions::new().open(pipe) {
            Ok(c) => break c,
            Err(_) if tries < 20 => {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(_) => return 3,
        }
    };
    // Only the app itself gets this computer's keyboard and mouse.
    use std::os::windows::io::AsRawHandle;
    let handle = windows::Win32::Foundation::HANDLE(client.as_raw_handle());
    match (peer_exe(handle, true), std::env::current_exe()) {
        (Some(peer), Ok(me)) if same_file(&peer, &me) => {}
        _ => return 4,
    }
    // And only the app that asked the service for this helper.
    if app.is_some_and(|pid| peer_pid(handle, true) != Some(pid)) {
        return 4;
    }
    let (r, w) = tokio::io::split(client);
    let (mut incoming, _read) = reader::<_, ToHelper>(r);
    let (to_pipe, _write) = writer::<_, ToMain>(w);
    tokio::spawn(forward(out_rx, to_pipe));

    crate::screens::init_dpi();
    let (cap, cap_side) = backend_pair::<CaptureCommand, CaptureEvent>();
    let (emu, emu_side) = backend_pair::<EmulationCommand, EmulationEvent>();
    crate::start_input(cap_side, emu_side);
    let _ = out.send(ToMain::Hello { version: env!("CARGO_PKG_VERSION").into() });
    let (cap_cmd, mut cap_events) = (cap.cmd, cap.events);
    let (emu_cmd, mut emu_events) = (emu.cmd, emu.events);
    loop {
        tokio::select! {
            m = incoming.recv() => match m {
                Some(ToHelper::Capture(c)) => {
                    let _ = cap_cmd.send(c.into());
                }
                Some(ToHelper::Emulation(c)) => {
                    let _ = emu_cmd.send(c.into());
                }
                Some(ToHelper::GuardOver(on)) => dnd::mirror_guard_over(on),
                Some(ToHelper::Nudge) => input::nudge(),
                None => break,
            },
            Some(e) = cap_events.recv() => {
                let _ = out.send(ToMain::Captured(e.into()));
            }
            Some(e) = emu_events.recv() => {
                let _ = out.send(ToMain::Emulated(e.into()));
            }
        }
    }
    // The app is gone: input is let go (the input thread unhooks, the
    // emulation lets go of what it pressed) before the process ends.
    drop(cap_cmd);
    drop(emu_cmd);
    tokio::time::sleep(Duration::from_millis(500)).await;
    0
}

async fn forward(mut rx: UnboundedReceiver<ToMain>, to: UnboundedSender<ToMain>) {
    while let Some(m) = rx.recv().await {
        if to.send(m).is_err() {
            break;
        }
    }
}

/// The helper's log goes to the app's log.
struct Forward;

struct Message(String);

impl tracing::field::Visit for Message {
    fn record_debug(&mut self, f: &tracing::field::Field, v: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        if f.name() == "message" {
            let _ = write!(self.0, "{v:?}");
        } else {
            let _ = write!(self.0, "{}={v:?}", f.name());
        }
    }
}

impl tracing::Subscriber for Forward {
    fn enabled(&self, m: &tracing::Metadata<'_>) -> bool {
        *m.level() <= tracing::Level::INFO
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, e: &tracing::Event<'_>) {
        let mut m = Message(String::new());
        e.record(&mut m);
        let level = match *e.metadata().level() {
            tracing::Level::ERROR => 0,
            tracing::Level::WARN => 1,
            _ => 2,
        };
        if let Some(tx) = TO_MAIN.get() {
            let _ = tx.send(ToMain::Log { level, message: m.0 });
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}
