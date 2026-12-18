//! Byte transport and process lifecycle for language servers.
//!
//! Production servers are spawned as stdio child processes; tests use an
//! in-memory duplex pipe speaking the exact same `Content-Length` framing.

use std::collections::VecDeque;
use std::env;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver as CrossReceiver, Sender as CrossSender, bounded, unbounded};
use serde_json::Value;

use crate::protocol::{encode_message, read_message, write_message};

/// A resolved executable, its argument vector, and any environment variables
/// required to launch it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedServerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Extra environment variables that must be set on the spawned process
    /// (Windows `.cmd`/`.bat` wrappers use these as quoting placeholders).
    pub env: Vec<(String, String)>,
    pub display_name: String,
}

#[cfg(windows)]
const CMD_ENV_SPACE: &str = "KURODE_LSP_CMD_SPACE";
#[cfg(windows)]
const CMD_ENV_TAB: &str = "KURODE_LSP_CMD_TAB";
#[cfg(windows)]
const CMD_ENV_LF: &str = "KURODE_LSP_CMD_LF";
#[cfg(windows)]
const CMD_ENV_CR: &str = "KURODE_LSP_CMD_CR";
#[cfg(windows)]
const CMD_ENV_QUOTE: &str = "KURODE_LSP_CMD_QUOTE";
#[cfg(windows)]
const CMD_ENV_PERCENT: &str = "KURODE_LSP_CMD_PERCENT";

/// Find an executable on PATH (honoring `PATHEXT` on Windows) and wrap
/// `.cmd`/`.bat` shims through `cmd.exe` like the PTY command resolver does.
pub fn resolve_server_command(cmd: &str, args: &[String]) -> Option<ResolvedServerCommand> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let program = find_executable(trimmed)?;
    let display_name = Path::new(trimmed)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(trimmed)
        .to_owned();
    #[cfg(windows)]
    {
        let extension = program
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if extension == "cmd" || extension == "bat" {
            let cmd_exe = find_executable("cmd").or_else(comspec)?;
            // `@` suppresses command echo without `call`'s second parse pass.
            // Each token is made only of literal-safe characters plus
            // `%KURODE_LSP_CMD_*%` placeholders expanded by cmd.exe after its
            // metacharacter/percent parsing, so arguments reach the batch file
            // as a single quoted argument even with `&`, `|`, quotes or `%VAR%`.
            let mut wrapped = vec![
                "/D".to_owned(),
                "/S".to_owned(),
                "/C".to_owned(),
                "@".to_owned(),
                cmd_wrap_arg(&program.to_string_lossy()),
            ];
            wrapped.extend(args.iter().map(|arg| cmd_wrap_arg(arg)));
            return Some(ResolvedServerCommand {
                program: cmd_exe,
                args: wrapped,
                env: cmd_env(),
                display_name,
            });
        }
    }
    Some(ResolvedServerCommand {
        program,
        args: args.to_vec(),
        env: Vec::new(),
        display_name,
    })
}

fn find_executable(name: &str) -> Option<PathBuf> {
    let name = name.trim().trim_matches('"');
    if name.is_empty() {
        return None;
    }
    let path = Path::new(name);
    let has_separator = name.contains('/') || name.contains('\\');
    if path.is_absolute() || has_separator {
        let base = if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir().ok()?.join(path)
        };
        return first_executable_candidate(&base);
    }
    let path_var = env::var_os("PATH")?;
    for directory in env::split_paths(&path_var) {
        let directory_text = directory.to_string_lossy();
        let directory = PathBuf::from(directory_text.trim_matches('"'));
        if directory.as_os_str().is_empty() {
            continue;
        }
        if let Some(found) = first_executable_candidate(&directory.join(name)) {
            return Some(found);
        }
    }
    None
}

fn first_executable_candidate(base: &Path) -> Option<PathBuf> {
    executable_candidates(base)
        .into_iter()
        .find(|candidate| is_executable(candidate))
}

#[cfg(windows)]
fn executable_candidates(base: &Path) -> Vec<PathBuf> {
    if base.extension().is_some() {
        return vec![base.to_path_buf()];
    }
    let pathext =
        env::var_os("PATHEXT").unwrap_or_else(|| std::ffi::OsString::from(".COM;.EXE;.BAT;.CMD"));
    let mut candidates = Vec::new();
    for extension in pathext.to_string_lossy().split(';') {
        let extension = extension.trim();
        if extension.is_empty() {
            continue;
        }
        let suffix = if extension.starts_with('.') {
            extension.to_owned()
        } else {
            format!(".{extension}")
        };
        let mut path = base.as_os_str().to_os_string();
        path.push(&suffix);
        candidates.push(PathBuf::from(path));
    }
    candidates.push(base.to_path_buf());
    candidates
}

#[cfg(not(windows))]
fn executable_candidates(base: &Path) -> Vec<PathBuf> {
    vec![base.to_path_buf()]
}

#[cfg(windows)]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(not(any(windows, unix)))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(windows)]
fn comspec() -> Option<PathBuf> {
    env::var_os("ComSpec")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

#[cfg(windows)]
fn cmd_env() -> Vec<(String, String)> {
    vec![
        (CMD_ENV_SPACE.to_owned(), " ".to_owned()),
        (CMD_ENV_TAB.to_owned(), "\t".to_owned()),
        (CMD_ENV_LF.to_owned(), "\n".to_owned()),
        (CMD_ENV_CR.to_owned(), "\r".to_owned()),
        (CMD_ENV_QUOTE.to_owned(), "\"".to_owned()),
        (CMD_ENV_PERCENT.to_owned(), "%".to_owned()),
    ]
}

/// Encode one argv token for a `cmd.exe /C @ ...` command line.
///
/// The returned token contains no whitespace, quotes or raw percent/metachar
/// sequences: whitespace, quotes and `%` are represented by environment
/// placeholders (see [`cmd_env`]) that cmd.exe expands after parsing, and
/// quotes inside the value are represented as two adjacent quote placeholders.
#[cfg(windows)]
fn cmd_wrap_arg(arg: &str) -> String {
    let mut output = String::with_capacity(arg.len() + 32);
    push_cmd_env(&mut output, CMD_ENV_QUOTE);
    for ch in arg.chars() {
        match ch {
            ' ' => push_cmd_env(&mut output, CMD_ENV_SPACE),
            '\t' => push_cmd_env(&mut output, CMD_ENV_TAB),
            '\n' => push_cmd_env(&mut output, CMD_ENV_LF),
            '\r' => push_cmd_env(&mut output, CMD_ENV_CR),
            '"' => {
                push_cmd_env(&mut output, CMD_ENV_QUOTE);
                push_cmd_env(&mut output, CMD_ENV_QUOTE);
            }
            '%' => push_cmd_env(&mut output, CMD_ENV_PERCENT),
            _ => output.push(ch),
        }
    }
    push_cmd_env(&mut output, CMD_ENV_QUOTE);
    output
}

#[cfg(windows)]
fn push_cmd_env(output: &mut String, name: &str) {
    output.push('%');
    output.push_str(name);
    output.push('%');
}

/// Platform lifecycle guard for a spawned server process, including child
/// process-tree cleanup.
pub trait ServerGuard: Send {
    fn terminate(&mut self, grace: Duration);
}

/// One live server transport (stdin writer, stdout reader and lifecycle).
pub struct ServerTransport {
    pub writer: Box<dyn Write + Send>,
    pub reader: Box<dyn Read + Send>,
    pub guard: Box<dyn ServerGuard>,
}

/// Spawn a language server process with piped stdio.
pub fn spawn_process(command: &ResolvedServerCommand, root: &Path) -> io::Result<ServerTransport> {
    let mut cmd = Command::new(&command.program);
    cmd.current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in &command.env {
        cmd.env(key, value);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.args(&command.args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn()?;
    let stdin = match child.stdin.take() {
        Some(stdin) => stdin,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("server stdin unavailable"));
        }
    };
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other("server stdout unavailable"));
        }
    };
    let guard = ProcessGuard::new(child)?;
    Ok(ServerTransport {
        writer: Box::new(stdin),
        reader: Box::new(stdout),
        guard: Box::new(guard),
    })
}

/// Writer wrapper that moves blocking pipe writes onto a dedicated thread so
/// callers can bound every write with a timeout. Queued frames can be discarded
/// and in-flight waits aborted when shutdown starts; terminating the child
/// process then closes the pipe and unblocks the writer thread.
pub(crate) struct TimedWriter {
    control: WriterControl,
    join: Option<thread::JoinHandle<()>>,
}

struct WriterState {
    jobs: VecDeque<WriteJob>,
    in_flight: Option<InFlight>,
    shutting_down: bool,
    aborted: bool,
    closed: bool,
    next_id: u64,
}

struct InFlight {
    completion: Arc<JobCompletion>,
    control: bool,
}

struct WriteJob {
    id: u64,
    kind: WriteJobKind,
    control: bool,
    completion: Arc<JobCompletion>,
}

enum WriteJobKind {
    Frame(Vec<u8>),
    Close,
}

struct JobCompletion {
    result: Mutex<Option<io::Result<()>>>,
    cond: Condvar,
}

impl JobCompletion {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            cond: Condvar::new(),
        }
    }

    fn complete(&self, result: io::Result<()>) {
        let mut guard = self
            .result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.is_none() {
            *guard = Some(result);
            self.cond.notify_all();
        }
    }

    fn wait(&self, timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        let mut guard = self
            .result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(result) = guard.take() {
                return result;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "language server stdin write timed out",
                ));
            }
            let (next, _) = self
                .cond
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard = next;
        }
    }
}

/// Shared handle to a [`TimedWriter`] queue. The manager holds one so it can
/// discard queued writes and release waiting writes when shutdown starts.
#[derive(Clone)]
pub(crate) struct WriterControl {
    inner: Arc<WriterControlInner>,
}

struct WriterControlInner {
    state: Mutex<WriterState>,
    cond: Condvar,
}

impl WriterControl {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(WriterControlInner {
                state: Mutex::new(WriterState {
                    jobs: VecDeque::new(),
                    in_flight: None,
                    shutting_down: false,
                    aborted: false,
                    closed: false,
                    next_id: 0,
                }),
                cond: Condvar::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, WriterState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn enqueue(&self, kind: WriteJobKind, control: bool) -> io::Result<(u64, Arc<JobCompletion>)> {
        let control = control || matches!(kind, WriteJobKind::Close);
        let mut state = self.lock();
        if state.aborted || state.closed {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "language server stdin writer closed",
            ));
        }
        if state.shutting_down && !control {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "language server stdin writer is shutting down",
            ));
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        let completion = Arc::new(JobCompletion::new());
        state.jobs.push_back(WriteJob {
            id,
            kind,
            control,
            completion: completion.clone(),
        });
        self.inner.cond.notify_all();
        Ok((id, completion))
    }

    fn cancel_queued(&self, id: u64) -> bool {
        let mut state = self.lock();
        if let Some(index) = state.jobs.iter().position(|job| job.id == id) {
            state.jobs.remove(index);
            true
        } else {
            false
        }
    }

    /// Discard queued ordinary frames and release a waiter for an ordinary
    /// in-flight write, without preventing later ordinary writes. Used by the
    /// manager when shutdown starts so commands queued ahead of `Shutdown` can
    /// still finish if the writer is healthy, while a blocked write fails fast.
    pub(crate) fn interrupt_pending(&self) {
        let mut state = self.lock();
        let mut kept = VecDeque::new();
        while let Some(job) = state.jobs.pop_front() {
            if job.control {
                kept.push_back(job);
            } else {
                job.completion.complete(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "language server shutting down",
                )));
            }
        }
        state.jobs = kept;
        let in_flight = state
            .in_flight
            .as_ref()
            .filter(|in_flight| !in_flight.control)
            .map(|in_flight| in_flight.completion.clone());
        drop(state);
        if let Some(completion) = in_flight {
            completion.complete(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "language server shutting down",
            )));
        }
        self.inner.cond.notify_all();
    }

    /// Drop every queued ordinary frame, keep pending control frames
    /// (shutdown/exit/close), release waits for rejected frames, and reject
    /// subsequent ordinary writes so the supervisor can finish shutdown without
    /// waiting for a blocked pipe.
    pub(crate) fn begin_shutdown(&self) {
        let mut state = self.lock();
        state.shutting_down = true;
        let mut kept = VecDeque::new();
        while let Some(job) = state.jobs.pop_front() {
            if job.control {
                kept.push_back(job);
            } else {
                job.completion.complete(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "language server shutting down",
                )));
            }
        }
        state.jobs = kept;
        let in_flight = state
            .in_flight
            .as_ref()
            .filter(|in_flight| !in_flight.control)
            .map(|in_flight| in_flight.completion.clone());
        drop(state);
        if let Some(completion) = in_flight {
            completion.complete(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "language server shutting down",
            )));
        }
        self.inner.cond.notify_all();
    }

    /// Non-blocking abort: fail all queued and waiting writes and stop the
    /// writer thread once its current blocking write returns.
    pub(crate) fn abort(&self) {
        let mut state = self.lock();
        state.aborted = true;
        state.shutting_down = true;
        while let Some(job) = state.jobs.pop_front() {
            job.completion.complete(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "language server stdin writer aborted",
            )));
        }
        let in_flight = state.in_flight.take();
        drop(state);
        if let Some(in_flight) = in_flight {
            in_flight.completion.complete(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "language server stdin writer aborted",
            )));
        }
        self.inner.cond.notify_all();
    }
}

fn next_job(control: &WriterControl) -> Option<WriteJob> {
    let mut state = control.lock();
    loop {
        if state.aborted || state.closed {
            return None;
        }
        if let Some(job) = state.jobs.pop_front() {
            state.in_flight = Some(InFlight {
                completion: job.completion.clone(),
                control: job.control,
            });
            return Some(job);
        }
        state = control
            .inner
            .cond
            .wait(state)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

fn finish_frame(control: &WriterControl, completion: &Arc<JobCompletion>, result: io::Result<()>) {
    let failed = result.is_err();
    let mut state = control.lock();
    let is_current = state
        .in_flight
        .as_ref()
        .is_some_and(|in_flight| Arc::ptr_eq(&in_flight.completion, completion));
    if is_current {
        state.in_flight = None;
    }
    if failed {
        state.aborted = true;
        while let Some(pending) = state.jobs.pop_front() {
            pending.completion.complete(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "language server stdin writer failed",
            )));
        }
    }
    drop(state);
    completion.complete(result);
    control.inner.cond.notify_all();
}

fn finish_close(control: &WriterControl, completion: &Arc<JobCompletion>) {
    let mut state = control.lock();
    if state
        .in_flight
        .as_ref()
        .is_some_and(|in_flight| Arc::ptr_eq(&in_flight.completion, completion))
    {
        state.in_flight = None;
    }
    state.closed = true;
    while let Some(pending) = state.jobs.pop_front() {
        pending.completion.complete(Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "language server stdin writer closed",
        )));
    }
    drop(state);
    completion.complete(Ok(()));
    control.inner.cond.notify_all();
}

impl TimedWriter {
    #[cfg(test)]
    pub(crate) fn new(writer: Box<dyn Write + Send>) -> io::Result<Self> {
        Self::new_with_control(writer, WriterControl::new())
    }

    pub(crate) fn new_with_control(
        writer: Box<dyn Write + Send>,
        control: WriterControl,
    ) -> io::Result<Self> {
        let thread_control = control.clone();
        let join = thread::Builder::new()
            .name("kurode-lsp-write".to_owned())
            .spawn(move || {
                let mut writer = writer;
                while let Some(job) = next_job(&thread_control) {
                    let completion = job.completion.clone();
                    match job.kind {
                        WriteJobKind::Frame(frame) => {
                            let result = writer.write_all(&frame).and_then(|_| writer.flush());
                            let failed = result.is_err();
                            finish_frame(&thread_control, &completion, result);
                            if failed {
                                return;
                            }
                        }
                        WriteJobKind::Close => {
                            drop(writer);
                            finish_close(&thread_control, &completion);
                            return;
                        }
                    }
                }
            })
            .map_err(|error| {
                io::Error::other(format!("failed to spawn LSP writer thread: {error}"))
            })?;
        Ok(Self {
            control,
            join: Some(join),
        })
    }

    pub(crate) fn begin_shutdown(&self) {
        self.control.begin_shutdown();
    }

    pub(crate) fn abort(&self) {
        self.control.abort();
    }

    /// Write one framed value as an ordinary write.
    ///
    /// If the wait times out, a frame still sitting in the queue is removed so
    /// it cannot be written later; a frame already handed to the writer thread
    /// may still be in flight until the process exits. Shutdown discards any
    /// remaining queued ordinary frames.
    pub(crate) fn write_value(&mut self, value: &Value, timeout: Duration) -> io::Result<()> {
        self.write_encoded(value, timeout, false)
    }

    /// Write a shutdown/exit frame that is retained by `begin_shutdown`.
    pub(crate) fn write_control_value(
        &mut self,
        value: &Value,
        timeout: Duration,
    ) -> io::Result<()> {
        self.write_encoded(value, timeout, true)
    }

    fn write_encoded(&mut self, value: &Value, timeout: Duration, control: bool) -> io::Result<()> {
        let frame = encode_message(value)?;
        let (id, completion) = self.control.enqueue(WriteJobKind::Frame(frame), control)?;
        match completion.wait(timeout) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                self.control.cancel_queued(id);
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn close(&mut self, timeout: Duration) {
        if let Ok((_id, completion)) = self.control.enqueue(WriteJobKind::Close, true) {
            let _ = completion.wait(timeout);
        }
        self.join_finished();
    }

    fn join_finished(&mut self) {
        if self
            .join
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
            && let Some(join) = self.join.take()
        {
            let _ = join.join();
        }
    }
}

impl Drop for TimedWriter {
    fn drop(&mut self) {
        self.control.abort();
        self.join_finished();
    }
}

struct ProcessGuard {
    child: Child,
    exited: bool,
    #[cfg(windows)]
    _job: Option<windows::JobHandle>,
    #[cfg(unix)]
    pgid: Option<i32>,
}

impl ProcessGuard {
    fn new(child: Child) -> io::Result<Self> {
        #[cfg(windows)]
        let (child, job) = {
            let mut child = child;
            let job = match windows::JobHandle::create() {
                Ok(job) => job,
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::other(format!(
                        "failed to create job object for language server: {error}"
                    )));
                }
            };
            {
                use std::os::windows::io::AsRawHandle;
                if let Err(error) = job.assign(child.as_raw_handle()) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::other(format!(
                        "failed to assign language server to job object: {error}"
                    )));
                }
            }
            (child, Some(job))
        };
        #[cfg(unix)]
        let pgid = Some(child.id() as i32);
        Ok(Self {
            child,
            exited: false,
            #[cfg(windows)]
            _job: job,
            #[cfg(unix)]
            pgid,
        })
    }
}

impl ServerGuard for ProcessGuard {
    fn terminate(&mut self, grace: Duration) {
        if self.exited {
            return;
        }
        let deadline = Instant::now() + grace;
        let mut child_exited = false;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    child_exited = true;
                    break;
                }
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                _ => break,
            }
        }
        // Even when the server leader exited on its own, descendants it
        // spawned may still share its process group; always sweep the group.
        #[cfg(unix)]
        if let Some(pgid) = self.pgid
            && pgid > 0
        {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
        if !child_exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.exited = true;
    }
}

impl Drop for ProcessGuard {
    fn drop(&mut self) {
        self.terminate(Duration::ZERO);
    }
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::os::windows::io::RawHandle;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    #[derive(Debug)]
    pub struct JobHandle {
        handle: HANDLE,
    }

    unsafe impl Send for JobHandle {}

    impl JobHandle {
        pub fn create() -> Result<Self, String> {
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err("CreateJobObjectW failed".to_owned());
            }
            let job = Self { handle };
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    job.handle,
                    JobObjectExtendedLimitInformation,
                    &limits as *const _ as *const c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err("SetInformationJobObject failed".to_owned());
            }
            Ok(job)
        }

        pub fn assign(&self, child_handle: RawHandle) -> Result<(), String> {
            let ok = unsafe { AssignProcessToJobObject(self.handle, child_handle as HANDLE) };
            if ok == 0 {
                return Err("AssignProcessToJobObject failed".to_owned());
            }
            Ok(())
        }
    }

    impl Drop for JobHandle {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// In-memory duplex transport for tests
// ---------------------------------------------------------------------------

struct PipeWriter {
    tx: CrossSender<Vec<u8>>,
}

impl Write for PipeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tx
            .send(buf.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "mock pipe closed"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct PipeReader {
    rx: CrossReceiver<Vec<u8>>,
    current: Vec<u8>,
    offset: usize,
}

impl PipeReader {
    fn new(rx: CrossReceiver<Vec<u8>>) -> Self {
        Self {
            rx,
            current: Vec::new(),
            offset: 0,
        }
    }
}

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.offset >= self.current.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.current = chunk;
                    self.offset = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let available = &self.current[self.offset..];
        let count = available.len().min(buf.len());
        buf[..count].copy_from_slice(&available[..count]);
        self.offset += count;
        Ok(count)
    }
}

/// A mock language server endpoint. `recv` blocks until the next client
/// message arrives (or returns `None` when the client disconnects); `send`
/// queues a JSON-RPC message back to the client.
pub struct MockServerConn {
    incoming: Receiver<Value>,
    outgoing: Sender<Value>,
}

impl MockServerConn {
    pub fn recv(&self) -> Option<Value> {
        self.incoming.recv().ok()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Option<Value> {
        self.incoming.recv_timeout(timeout).ok()
    }

    pub fn send(&self, value: Value) {
        let _ = self.outgoing.send(value);
    }
}

/// Handler executed on a dedicated mock-server thread.
pub type MockHandler = Arc<dyn Fn(MockServerConn) + Send + Sync>;

struct MockGuard {
    join: Option<thread::JoinHandle<()>>,
}

impl ServerGuard for MockGuard {
    fn terminate(&mut self, grace: Duration) {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if self
                .join
                .as_ref()
                .is_some_and(thread::JoinHandle::is_finished)
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if self
            .join
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished)
            && let Some(handle) = self.join.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for MockGuard {
    fn drop(&mut self) {
        self.terminate(Duration::ZERO);
    }
}

/// Spawn an in-memory mock server speaking the same framed JSON-RPC protocol.
pub fn spawn_mock(handler: MockHandler) -> ServerTransport {
    let (client_to_server_tx, client_to_server_rx) = unbounded::<Vec<u8>>();
    let (server_to_client_tx, server_to_client_rx) = unbounded::<Vec<u8>>();

    let (handler_in_tx, handler_in_rx) = std::sync::mpsc::channel::<Value>();
    let (handler_out_tx, handler_out_rx) = std::sync::mpsc::channel::<Value>();

    let server_reader = PipeReader::new(client_to_server_rx);
    let mut server_writer = PipeWriter {
        tx: server_to_client_tx,
    };
    thread::spawn(move || {
        let mut reader = BufReader::new(server_reader);
        while let Ok(Some(value)) = read_message(&mut reader) {
            if handler_in_tx.send(value).is_err() {
                break;
            }
        }
    });
    thread::spawn(move || {
        while let Ok(value) = handler_out_rx.recv() {
            if write_message(&mut server_writer, &value).is_err() {
                break;
            }
        }
    });
    let join = thread::spawn(move || {
        let conn = MockServerConn {
            incoming: handler_in_rx,
            outgoing: handler_out_tx,
        };
        handler(conn);
    });

    ServerTransport {
        writer: Box::new(PipeWriter {
            tx: client_to_server_tx,
        }),
        reader: Box::new(PipeReader::new(server_to_client_rx)),
        guard: Box::new(MockGuard { join: Some(join) }),
    }
}

/// Convenience helper for tests that want a bounded channel pair.
pub fn bounded_channel<T>(capacity: usize) -> (CrossSender<T>, CrossReceiver<T>) {
    bounded(capacity)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_missing_and_present_commands() {
        assert!(resolve_server_command("kurode-missing-lsp-server-xyz", &[]).is_none());
        assert!(resolve_server_command("   ", &[]).is_none());
        #[cfg(windows)]
        {
            let resolved = resolve_server_command("cmd", &["/C".to_owned(), "exit 0".to_owned()]);
            assert!(resolved.is_some());
        }
    }

    #[test]
    fn timed_writer_bounds_blocked_writes() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct BlockingWriter {
            entered: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
        }

        impl Write for BlockingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.entered.store(true, Ordering::SeqCst);
                while !self.release.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let mut writer = TimedWriter::new(Box::new(BlockingWriter {
            entered: entered.clone(),
            release: release.clone(),
        }))
        .unwrap();
        let error = writer
            .write_value(
                &serde_json::json!({"jsonrpc": "2.0", "id": 1}),
                Duration::from_millis(50),
            )
            .expect_err("blocked write must time out");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(entered.load(Ordering::SeqCst));
        release.store(true, Ordering::SeqCst);
        writer.close(Duration::from_millis(200));
    }

    #[test]
    fn timed_writer_shutdown_discards_queued_frames_and_keeps_control() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RecordingBlockingWriter {
            entered: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
            writes: Arc<Mutex<Vec<Vec<u8>>>>,
        }

        impl Write for RecordingBlockingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.entered.store(true, Ordering::SeqCst);
                while !self.release.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
                self.writes.lock().unwrap().push(buf.to_vec());
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let writes = Arc::new(Mutex::new(Vec::new()));
        let control = WriterControl::new();
        let mut writer = TimedWriter::new_with_control(
            Box::new(RecordingBlockingWriter {
                entered: entered.clone(),
                release: release.clone(),
                writes: writes.clone(),
            }),
            control.clone(),
        )
        .unwrap();

        let (_id, first) = control
            .enqueue(WriteJobKind::Frame(b"first".to_vec()), false)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "writer never started first frame"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let (_id, ordinary) = control
            .enqueue(WriteJobKind::Frame(b"ordinary".to_vec()), false)
            .unwrap();
        let (_id, another) = control
            .enqueue(WriteJobKind::Frame(b"another".to_vec()), false)
            .unwrap();
        let (_id, control_frame) = control
            .enqueue(WriteJobKind::Frame(b"control".to_vec()), true)
            .unwrap();

        control.begin_shutdown();
        assert_eq!(
            ordinary
                .wait(Duration::from_millis(100))
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            another.wait(Duration::from_millis(100)).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert_eq!(
            first.wait(Duration::from_millis(100)).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );

        release.store(true, Ordering::SeqCst);
        control_frame
            .wait(Duration::from_secs(2))
            .expect("control frame must be retained by shutdown");
        let deadline = Instant::now() + Duration::from_secs(2);
        while writes.lock().unwrap().len() < 2 {
            assert!(Instant::now() < deadline, "control frame was not written");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            writes.lock().unwrap().as_slice(),
            [b"first".to_vec(), b"control".to_vec()]
        );
        assert_eq!(
            writer
                .write_value(
                    &serde_json::json!({"jsonrpc": "2.0", "method": "late"}),
                    Duration::from_millis(50),
                )
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        writer.close(Duration::from_millis(200));
    }

    #[cfg(windows)]
    #[test]
    fn quotes_cmd_wrapper_program_and_arguments() {
        use std::collections::HashMap;

        let env: HashMap<_, _> = cmd_env().into_iter().collect();
        assert_eq!(env[CMD_ENV_SPACE], " ");
        assert_eq!(env[CMD_ENV_TAB], "\t");
        assert_eq!(env[CMD_ENV_LF], "\n");
        assert_eq!(env[CMD_ENV_CR], "\r");
        assert_eq!(env[CMD_ENV_QUOTE], "\"");
        assert_eq!(env[CMD_ENV_PERCENT], "%");

        assert_eq!(
            cmd_wrap_arg("plain"),
            "%KURODE_LSP_CMD_QUOTE%plain%KURODE_LSP_CMD_QUOTE%"
        );
        assert_eq!(
            cmd_wrap_arg("a b"),
            "%KURODE_LSP_CMD_QUOTE%a%KURODE_LSP_CMD_SPACE%b%KURODE_LSP_CMD_QUOTE%"
        );
        assert_eq!(
            cmd_wrap_arg("a%PATH%b"),
            "%KURODE_LSP_CMD_QUOTE%a%KURODE_LSP_CMD_PERCENT%PATH%KURODE_LSP_CMD_PERCENT%b%KURODE_LSP_CMD_QUOTE%"
        );
        assert_eq!(
            cmd_wrap_arg("say \"hi\""),
            "%KURODE_LSP_CMD_QUOTE%say%KURODE_LSP_CMD_SPACE%%KURODE_LSP_CMD_QUOTE%%KURODE_LSP_CMD_QUOTE%hi%KURODE_LSP_CMD_QUOTE%%KURODE_LSP_CMD_QUOTE%%KURODE_LSP_CMD_QUOTE%"
        );
        assert_eq!(
            cmd_wrap_arg("a\tb\nc\rd"),
            "%KURODE_LSP_CMD_QUOTE%a%KURODE_LSP_CMD_TAB%b%KURODE_LSP_CMD_LF%c%KURODE_LSP_CMD_CR%d%KURODE_LSP_CMD_QUOTE%"
        );
        for token in [
            cmd_wrap_arg("plain"),
            cmd_wrap_arg("a b"),
            cmd_wrap_arg("a%PATH%b"),
            cmd_wrap_arg("say \"hi\""),
            cmd_wrap_arg("a\tb\nc\rd"),
        ] {
            assert!(!token.contains('"'), "literal quote in {token:?}");
            assert!(
                !token.chars().any(char::is_whitespace),
                "whitespace in {token:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn wraps_cmd_shims_without_call_double_parse() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("fake shim.cmd");
        std::fs::write(&script, "@echo off\r\n").unwrap();
        let args = vec![
            "--flag".to_owned(),
            "a b".to_owned(),
            "x&y".to_owned(),
            "quote\"inside".to_owned(),
            "a%PATH%b".to_owned(),
            "one,two;three".to_owned(),
        ];
        let resolved = resolve_server_command(&script.to_string_lossy(), &args).unwrap();
        assert_eq!(
            resolved
                .program
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_ascii_lowercase(),
            "cmd.exe"
        );
        assert_eq!(resolved.args[0..4], ["/D", "/S", "/C", "@"]);
        assert!(
            !resolved.args.iter().any(|arg| arg == "call"),
            "wrapper must avoid `call` double parsing"
        );
        assert!(resolved.args[3..].iter().all(|arg| arg != "call"));
        assert_eq!(resolved.args[4], cmd_wrap_arg(&script.to_string_lossy()));
        for (index, arg) in args.iter().enumerate() {
            assert_eq!(resolved.args[5 + index], cmd_wrap_arg(arg));
            assert_ne!(resolved.args[5 + index], *arg);
        }
        assert_eq!(resolved.env, cmd_env());
        assert_eq!(resolved.env.len(), 6);
        for token in &resolved.args[4..] {
            assert!(!token.contains('"'), "literal quote in {token:?}");
            assert!(
                !token.chars().any(char::is_whitespace),
                "whitespace in {token:?}"
            );
        }
        assert_eq!(resolved.display_name, "fake shim");
    }

    #[cfg(windows)]
    #[test]
    fn spawns_cmd_shim_with_quoted_arguments() {
        let temp = tempfile::tempdir().unwrap();
        let spaced = temp.path().join("dir with space");
        std::fs::create_dir_all(&spaced).unwrap();
        let script = spaced.join("echo args.cmd");
        std::fs::write(
            &script,
            "@echo off\r\necho \"%~1\"\r\necho \"%~2\"\r\necho \"%~3\"\r\n",
        )
        .unwrap();
        let args = vec![
            "a & b %PATH%".to_owned(),
            "say \"hi\"".to_owned(),
            "one,two;three=four&five|six".to_owned(),
        ];
        let resolved = resolve_server_command(&script.to_string_lossy(), &args).unwrap();
        let err = resolve_server_command("kurode-missing-cmd-xyz", &[]);
        assert!(err.is_none());
        assert!(resolve_server_command("cmd", &[]).unwrap().env.is_empty());
        let ServerTransport {
            writer,
            reader,
            mut guard,
        } = spawn_process(&resolved, temp.path()).unwrap();
        drop(writer);
        let (output_tx, output_rx) = bounded::<Vec<u8>>(1);
        thread::spawn(move || {
            let mut reader = reader;
            let mut bytes = Vec::new();
            let _ = reader.read_to_end(&mut bytes);
            let _ = output_tx.send(bytes);
        });
        let output = match output_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => {
                guard.terminate(Duration::from_millis(200));
                panic!("cmd shim produced no output: {error}");
            }
        };
        guard.terminate(Duration::from_millis(200));
        assert!(
            output.contains("a & b %PATH%"),
            "percent/metachar arg corrupted: {output:?}"
        );
        assert!(
            output.contains("say \"\"hi\"\""),
            "quoted arg corrupted: {output:?}"
        );
        assert!(
            output.contains("one,two;three=four&five|six"),
            "delimiter arg corrupted: {output:?}"
        );
    }
}
