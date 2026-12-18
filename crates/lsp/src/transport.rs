//! Byte transport and process lifecycle for language servers.
//!
//! Production servers are spawned as stdio child processes; tests use an
//! in-memory duplex pipe speaking the exact same `Content-Length` framing.

use std::env;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{
    Receiver as CrossReceiver, RecvTimeoutError, Sender as CrossSender, bounded, unbounded,
};
use serde_json::Value;

use crate::protocol::{encode_message, read_message, write_message};

/// A resolved executable and its argument vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedServerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub display_name: String,
}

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
            let mut inner = cmd_quote_program(&program.to_string_lossy());
            for arg in args {
                inner.push(' ');
                inner.push_str(&cmd_quote_argument(arg));
            }
            // With `/S`, cmd strips the first and last quote of the payload, so
            // wrap the already-quoted command in one extra pair of quotes.
            let payload = format!("\"{inner}\"");
            let wrapped = vec!["/D".to_owned(), "/S".to_owned(), "/C".to_owned(), payload];
            return Some(ResolvedServerCommand {
                program: cmd_exe,
                args: wrapped,
                display_name,
            });
        }
    }
    Some(ResolvedServerCommand {
        program,
        args: args.to_vec(),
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
fn cmd_quote_program(program: &str) -> String {
    cmd_quote_inner(program, true)
}

#[cfg(windows)]
fn cmd_quote_argument(argument: &str) -> String {
    cmd_quote_inner(argument, false)
}

#[cfg(windows)]
fn cmd_quote_inner(value: &str, force_quotes: bool) -> String {
    if value.is_empty() {
        return "\"\"".to_owned();
    }
    let needs_quotes = force_quotes
        || value.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '"' | '&' | '|' | '<' | '>' | '^' | '(' | ')' | '%' | '!' | ';' | ','
                )
        });
    if !needs_quotes {
        return value.to_owned();
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    let mut backslashes = 0usize;
    for ch in value.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
                quoted.push('\\');
            }
            '"' => {
                for _ in 0..=backslashes {
                    quoted.push('\\');
                }
                quoted.push('"');
                backslashes = 0;
            }
            _ => {
                backslashes = 0;
                quoted.push(ch);
            }
        }
    }
    for _ in 0..backslashes {
        quoted.push('\\');
    }
    quoted.push('"');
    quoted
}

#[cfg(windows)]
fn cmd_wrapped_payload(command: &ResolvedServerCommand) -> Option<&str> {
    let name = command.program.file_name()?.to_string_lossy();
    if !name.eq_ignore_ascii_case("cmd") && !name.eq_ignore_ascii_case("cmd.exe") {
        return None;
    }
    if command.args.len() == 4
        && command.args[0].eq_ignore_ascii_case("/D")
        && command.args[1].eq_ignore_ascii_case("/S")
        && command.args[2].eq_ignore_ascii_case("/C")
    {
        Some(command.args[3].as_str())
    } else {
        None
    }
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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
        if let Some(payload) = cmd_wrapped_payload(command) {
            cmd.args(&command.args[..3]);
            cmd.raw_arg(payload);
        } else {
            cmd.args(&command.args);
        }
    }
    #[cfg(not(windows))]
    {
        cmd.args(&command.args);
    }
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
/// callers can bound every write with a timeout. A timed-out write can be
/// recovered by terminating the child process, which closes the pipe and
/// unblocks the writer thread.
pub(crate) struct TimedWriter {
    jobs: CrossSender<WriteJob>,
    join: Option<thread::JoinHandle<()>>,
}

enum WriteJob {
    Frame(Vec<u8>, CrossSender<io::Result<()>>),
    Close(CrossSender<()>),
}

impl TimedWriter {
    pub(crate) fn new(mut writer: Box<dyn Write + Send>) -> io::Result<Self> {
        let (jobs_tx, jobs_rx) = unbounded::<WriteJob>();
        let join = thread::Builder::new()
            .name("kurode-lsp-write".to_owned())
            .spawn(move || {
                while let Ok(job) = jobs_rx.recv() {
                    match job {
                        WriteJob::Frame(frame, ack) => {
                            let result = writer.write_all(&frame).and_then(|_| writer.flush());
                            let failed = result.is_err();
                            let _ = ack.send(result);
                            if failed {
                                break;
                            }
                        }
                        WriteJob::Close(ack) => {
                            drop(writer);
                            let _ = ack.send(());
                            break;
                        }
                    }
                }
            })
            .map_err(|error| {
                io::Error::other(format!("failed to spawn LSP writer thread: {error}"))
            })?;
        Ok(Self {
            jobs: jobs_tx,
            join: Some(join),
        })
    }

    pub(crate) fn write_value(&mut self, value: &Value, timeout: Duration) -> io::Result<()> {
        let frame = encode_message(value)?;
        let (ack_tx, ack_rx) = bounded::<io::Result<()>>(1);
        self.jobs
            .send(WriteJob::Frame(frame, ack_tx))
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "language server stdin writer closed",
                )
            })?;
        match ack_rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "language server stdin write timed out",
            )),
            Err(RecvTimeoutError::Disconnected) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "language server stdin writer closed",
            )),
        }
    }

    pub(crate) fn close(&mut self, timeout: Duration) {
        let (ack_tx, ack_rx) = bounded::<()>(1);
        if self.jobs.send(WriteJob::Close(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(timeout);
        }
        if let Some(join) = self.join.take()
            && join.is_finished()
        {
            let _ = join.join();
        }
    }
}

impl Drop for TimedWriter {
    fn drop(&mut self) {
        let (ack_tx, _ack_rx) = bounded::<()>(1);
        let _ = self.jobs.send(WriteJob::Close(ack_tx));
        if let Some(join) = self.join.take()
            && join.is_finished()
        {
            let _ = join.join();
        }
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

    #[cfg(windows)]
    #[test]
    fn quotes_cmd_wrapper_program_and_arguments() {
        assert_eq!(cmd_quote_argument("plain"), "plain");
        assert_eq!(cmd_quote_argument("a b"), "\"a b\"");
        assert_eq!(cmd_quote_argument("a&b"), "\"a&b\"");
        assert_eq!(cmd_quote_argument(""), "\"\"");
        assert_eq!(cmd_quote_argument("say \"hi\""), "\"say \\\"hi\\\"\"");
        assert_eq!(cmd_quote_argument("a b\\"), "\"a b\\\\\"");
        assert_eq!(
            cmd_quote_program(r"C:\Program Files\demo.cmd"),
            "\"C:\\Program Files\\demo.cmd\""
        );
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
        assert_eq!(resolved.args[0..3], ["/D", "/S", "/C"]);
        assert!(
            !resolved.args.iter().any(|arg| arg == "call"),
            "wrapper must avoid `call` double parsing"
        );
        let expected_inner = format!(
            "\"{}\" --flag \"a b\" \"x&y\" \"quote\\\"inside\"",
            script.to_string_lossy()
        );
        assert_eq!(resolved.args[3], format!("\"{expected_inner}\""));
        assert_eq!(resolved.display_name, "fake shim");
    }

    #[cfg(windows)]
    #[test]
    fn spawns_cmd_shim_with_quoted_arguments() {
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("echo args.cmd");
        std::fs::write(
            &script,
            "@echo off\r\n> \"%~dp0out.txt\" echo \"%~1\" \"%~2\"\r\n",
        )
        .unwrap();
        let args = vec!["hello world".to_owned(), "x&y".to_owned()];
        let resolved = resolve_server_command(&script.to_string_lossy(), &args).unwrap();
        let mut transport = spawn_process(&resolved, temp.path()).unwrap();
        let out = temp.path().join("out.txt");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let ready = std::fs::read_to_string(&out)
                .map(|content| !content.trim().is_empty())
                .unwrap_or(false);
            if ready {
                break;
            }
            assert!(Instant::now() < deadline, "cmd shim did not write output");
            thread::sleep(Duration::from_millis(20));
        }
        let content = std::fs::read_to_string(&out).unwrap();
        assert!(content.contains("hello world"), "{content}");
        assert!(content.contains("x&y"), "{content}");
        transport.guard.terminate(Duration::from_millis(200));
    }
}
