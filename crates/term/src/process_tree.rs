//! Process-tree lifetime guards.
//!
//! On Windows every ConPTY child is assigned to a Job Object configured with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so grandchildren such as Node.js or
//! tool subprocesses are terminated when a session closes or the host process
//! dies. On Unix the guard records the child's session/process-group identity
//! (including its start time on Linux to reject PID reuse), scans the live
//! process table at teardown to find every process in that session or tree,
//! and delivers SIGTERM before escalating to SIGKILL.

use portable_pty::Child;

/// Owns the platform-specific process-tree guard for one PTY session.
pub struct ProcessTreeGuard {
    #[cfg(windows)]
    job: windows::JobHandle,
    #[cfg(unix)]
    state: unix::TreeState,
}

impl ProcessTreeGuard {
    /// Prepare the platform isolation primitive before the child is spawned so
    /// the child can be attached immediately after creation.
    pub fn prepare() -> Result<Self, String> {
        #[cfg(windows)]
        {
            Ok(Self {
                job: windows::JobHandle::create()?,
            })
        }
        #[cfg(unix)]
        {
            Ok(Self {
                state: unix::TreeState::new(),
            })
        }
        #[cfg(not(any(windows, unix)))]
        {
            Ok(Self {})
        }
    }

    /// Attach a freshly spawned child to the prepared guard. Returns an error
    /// if isolation cannot be established.
    pub fn assign(&mut self, child: &(dyn Child + Send + Sync)) -> Result<(), String> {
        #[cfg(windows)]
        {
            let handle = child
                .as_raw_handle()
                .ok_or_else(|| "child process has no Win32 handle".to_owned())?;
            self.job.assign(handle)
        }
        #[cfg(unix)]
        {
            if let Some(pid) = child.process_id() {
                self.state.assign_child(pid as i32);
            }
            Ok(())
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = child;
            Ok(())
        }
    }

    /// Track an additional process group (for example the foreground job of an
    /// interactive shell) that must be terminated with the session.
    #[cfg(unix)]
    pub fn include_process_group(&mut self, pgid: i32) {
        self.state.include_group(pgid);
    }
}

#[cfg(unix)]
impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        self.state.terminate();
    }
}

/// Parsed identity of a process as seen in `/proc/<pid>/stat` or `ps`.
#[cfg(any(unix, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcessInfo {
    pid: i32,
    ppid: i32,
    pgid: i32,
    session: i32,
    starttime: Option<u64>,
}

/// Identity of the spawned root child recorded at assign time.
#[cfg(any(unix, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcessIdentity {
    pid: i32,
    starttime: Option<u64>,
    pgid: i32,
    session: i32,
}

/// Identity of an additionally tracked process group.
#[cfg(any(unix, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GroupIdentity {
    pgid: i32,
    leader_starttime: Option<u64>,
}

/// IDs of the current (host) process that must never be targeted.
#[cfg(any(unix, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SelfIds {
    pid: i32,
    pgid: i32,
    session: i32,
}

/// Parse one `/proc/<pid>/stat` line. Field 2 (`comm`) may contain spaces and
/// parentheses, so split at the final `)`.
#[cfg(any(unix, test))]
fn parse_proc_stat(content: &str) -> Option<ProcessInfo> {
    let open = content.find('(')?;
    let close = content.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid = content[..open].trim().parse::<i32>().ok()?;
    let rest = content[close + 1..].trim_start();
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // fields[0] is stat field 3 (state), fields[19] is field 22 (starttime).
    if fields.len() <= 19 {
        return None;
    }
    let ppid = fields[1].parse::<i32>().ok()?;
    let pgid = fields[2].parse::<i32>().ok()?;
    let session = fields[3].parse::<i32>().ok()?;
    let starttime = fields[19].parse::<u64>().ok()?;
    Some(ProcessInfo {
        pid,
        ppid,
        pgid,
        session,
        starttime: Some(starttime),
    })
}

#[cfg(any(unix, test))]
fn parse_ps_id(token: &str) -> Option<i32> {
    if let Ok(value) = token.parse::<i32>() {
        return Some(value);
    }
    let trimmed = token.strip_prefix("0x").unwrap_or(token);
    i32::from_str_radix(trimmed, 16).ok()
}

/// Parse one line of `ps -axo pid=,ppid=,pgid=,sess=`.
#[cfg(any(unix, test))]
fn parse_ps_line(line: &str) -> Option<ProcessInfo> {
    let mut fields = line.split_whitespace();
    let pid = parse_ps_id(fields.next()?)?;
    let ppid = parse_ps_id(fields.next()?)?;
    let pgid = parse_ps_id(fields.next()?)?;
    let session = parse_ps_id(fields.next()?)?;
    Some(ProcessInfo {
        pid,
        ppid,
        pgid,
        session,
        starttime: None,
    })
}

/// Select every process in the tracked session/process-group/descendant tree,
/// rejecting reused PIDs and never targeting the host process, its process
/// group, or its session.
#[cfg(any(unix, test))]
fn select_tree_processes(
    procs: &[ProcessInfo],
    root: Option<ProcessIdentity>,
    groups: &[GroupIdentity],
    this: SelfIds,
) -> Vec<i32> {
    use std::collections::HashSet;

    let mut seeds: Vec<i32> = Vec::new();
    let mut session_seed: Option<i32> = None;
    let mut group_seeds: Vec<i32> = Vec::new();

    if let Some(identity) = root {
        let live = procs.iter().find(|proc| proc.pid == identity.pid);
        let reused = match (identity.starttime, live.and_then(|proc| proc.starttime)) {
            (Some(expected), Some(actual)) => expected != actual,
            _ => false,
        };
        if !reused {
            if let Some(proc) = live {
                seeds.push(proc.pid);
            }
            let session = live.map(|proc| proc.session).unwrap_or(identity.session);
            // Only match the whole session when the root was its leader. A
            // non-leader root is tracked via its process group and descendants.
            if session > 1 && session == identity.pid && session != this.session {
                session_seed = Some(session);
            }
            let pgid = live.map(|proc| proc.pgid).unwrap_or(identity.pgid);
            if pgid > 1 && pgid != this.pgid {
                group_seeds.push(pgid);
            }
        }
    }

    for group in groups {
        let leader_starttime = procs
            .iter()
            .find(|proc| proc.pid == group.pgid)
            .and_then(|proc| proc.starttime);
        let reused = match (group.leader_starttime, leader_starttime) {
            (Some(expected), Some(actual)) => expected != actual,
            _ => false,
        };
        if !reused && group.pgid > 1 && group.pgid != this.pgid {
            group_seeds.push(group.pgid);
        }
    }

    let mut selected: HashSet<i32> = HashSet::new();
    for pid in seeds {
        if pid > 1 {
            selected.insert(pid);
        }
    }
    for proc in procs {
        if proc.pid <= 1 {
            continue;
        }
        if let Some(session) = session_seed
            && proc.session == session
        {
            selected.insert(proc.pid);
        }
        if group_seeds.contains(&proc.pgid) {
            selected.insert(proc.pid);
        }
    }

    // Include descendants through the parent chain.
    let mut changed = true;
    while changed {
        changed = false;
        for proc in procs {
            if proc.pid <= 1 || proc.pid == this.pid || proc.pgid == this.pgid {
                continue;
            }
            if selected.contains(&proc.ppid) && selected.insert(proc.pid) {
                changed = true;
            }
        }
    }

    let mut result: Vec<i32> = procs
        .iter()
        .filter(|proc| selected.contains(&proc.pid))
        .filter(|proc| {
            proc.pid > 1
                && proc.pid != this.pid
                && proc.pid != this.pgid
                && proc.pid != this.session
                && proc.pgid != this.pgid
        })
        .map(|proc| proc.pid)
        .collect();
    result.sort_unstable();
    result.dedup();
    result
}

#[cfg(unix)]
mod unix {
    use std::time::{Duration, Instant};

    use super::{
        GroupIdentity, ProcessIdentity, ProcessInfo, SelfIds, parse_proc_stat,
        select_tree_processes,
    };

    #[derive(Debug, Default)]
    pub struct TreeState {
        root: Option<ProcessIdentity>,
        groups: Vec<GroupIdentity>,
    }

    impl TreeState {
        pub fn new() -> Self {
            Self::default()
        }

        pub fn assign_child(&mut self, pid: i32) {
            let starttime = capture_starttime(pid);
            let own_pgid = unsafe { libc::getpgrp() };
            let own_session = unsafe { libc::getsid(0) };
            let mut pgid = pid;
            let mut session = pid;
            // The child executes `setsid()` between fork and exec; wait very
            // briefly if we observe it still sharing the host's group/session.
            let deadline = Instant::now() + Duration::from_millis(20);
            loop {
                let observed_pgid = unsafe { libc::getpgid(pid) };
                let observed_session = unsafe { libc::getsid(pid) };
                if observed_pgid > 1 {
                    pgid = observed_pgid;
                }
                if observed_session > 1 {
                    session = observed_session;
                }
                let shares_host = pgid == own_pgid && session == own_session;
                if !shares_host || !proc_exists(pid) || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            self.root = Some(ProcessIdentity {
                pid,
                starttime,
                pgid,
                session,
            });
        }

        pub fn include_group(&mut self, pgid: i32) {
            if pgid <= 1 || pgid == unsafe { libc::getpgrp() } {
                return;
            }
            let leader_starttime = capture_starttime(pgid);
            if let Some(existing) = self.groups.iter_mut().find(|group| group.pgid == pgid) {
                if existing.leader_starttime.is_none() {
                    existing.leader_starttime = leader_starttime;
                }
                return;
            }
            self.groups.push(GroupIdentity {
                pgid,
                leader_starttime,
            });
        }

        pub fn terminate(&mut self) {
            if self.root.is_none() && self.groups.is_empty() {
                return;
            }
            let this = current_self_ids();
            let procs = read_processes();
            let targets = collect_targets(&procs, self.root, &self.groups, this);
            for &(pid, starttime) in &targets {
                signal_verified(pid, starttime, libc::SIGTERM, this);
            }

            let deadline = Instant::now() + Duration::from_millis(150);
            while Instant::now() < deadline {
                if !targets
                    .iter()
                    .any(|&(pid, starttime)| process_alive(pid, starttime, this))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }

            let refreshed = read_processes();
            let mut remaining = collect_targets(&refreshed, self.root, &self.groups, this);
            for &(pid, starttime) in &targets {
                if process_alive(pid, starttime, this)
                    && !remaining
                        .iter()
                        .any(|&(remaining_pid, _)| remaining_pid == pid)
                {
                    remaining.push((pid, starttime));
                }
            }
            for (pid, starttime) in remaining {
                signal_verified(pid, starttime, libc::SIGKILL, this);
            }
        }
    }

    fn collect_targets(
        procs: &[ProcessInfo],
        root: Option<ProcessIdentity>,
        groups: &[GroupIdentity],
        this: SelfIds,
    ) -> Vec<(i32, Option<u64>)> {
        let selected = select_tree_processes(procs, root, groups, this);
        selected
            .into_iter()
            .filter_map(|pid| {
                procs
                    .iter()
                    .find(|proc| proc.pid == pid)
                    .map(|proc| (pid, proc.starttime))
            })
            .collect()
    }

    fn current_self_ids() -> SelfIds {
        let pid = unsafe { libc::getpid() };
        let pgid = unsafe { libc::getpgrp() };
        let session = unsafe { libc::getsid(0) };
        SelfIds {
            pid,
            pgid,
            session: if session > 1 { session } else { pgid },
        }
    }

    fn signal_verified(
        pid: i32,
        expected_starttime: Option<u64>,
        signal: i32,
        this: SelfIds,
    ) -> bool {
        if pid <= 1 || pid == this.pid || pid == this.pgid || pid == this.session {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Some(expected) = expected_starttime {
            match read_single_stat(pid) {
                Some(info)
                    if info.starttime == Some(expected)
                        && info.pid != this.pid
                        && info.pgid != this.pgid => {}
                _ => return false,
            }
        }
        let result = unsafe { libc::kill(pid, signal) };
        if result == 0 {
            return true;
        }
        signal == 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    fn process_alive(pid: i32, expected_starttime: Option<u64>, this: SelfIds) -> bool {
        if pid <= 1 || pid == this.pid || pid == this.pgid || pid == this.session {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Some(expected) = expected_starttime {
            return match read_single_stat(pid) {
                Some(info) => {
                    info.starttime == Some(expected)
                        && info.pid != this.pid
                        && info.pgid != this.pgid
                }
                None => false,
            };
        }
        let _ = expected_starttime;
        signal_verified(pid, None, 0, this)
    }

    #[cfg(target_os = "linux")]
    fn capture_starttime(pid: i32) -> Option<u64> {
        read_single_stat(pid).and_then(|info| info.starttime)
    }

    #[cfg(not(target_os = "linux"))]
    fn capture_starttime(_pid: i32) -> Option<u64> {
        None
    }

    #[cfg(target_os = "linux")]
    fn proc_exists(pid: i32) -> bool {
        std::path::Path::new(&format!("/proc/{pid}/stat")).exists()
    }

    #[cfg(not(target_os = "linux"))]
    fn proc_exists(_pid: i32) -> bool {
        true
    }

    #[cfg(target_os = "linux")]
    fn read_single_stat(pid: i32) -> Option<ProcessInfo> {
        let content = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        parse_proc_stat(&content)
    }

    #[cfg(target_os = "linux")]
    fn read_processes() -> Vec<ProcessInfo> {
        let mut processes = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return processes;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_digit()) {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            if let Some(info) = parse_proc_stat(&content) {
                processes.push(info);
            }
        }
        processes
    }

    #[cfg(not(target_os = "linux"))]
    fn read_processes() -> Vec<ProcessInfo> {
        let Ok(output) = std::process::Command::new("ps")
            .args(["-axo", "pid=,ppid=,pgid=,sess="])
            .output()
        else {
            return Vec::new();
        };
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(super::parse_ps_line)
            .collect()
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

    // The handle is a kernel object owned by this guard; closing it from any
    // thread is safe and the guard has exclusive ownership.
    unsafe impl Send for JobHandle {}

    impl JobHandle {
        pub fn create() -> Result<Self, String> {
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(format!(
                    "CreateJobObjectW failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let job = Self { handle };
            // SAFETY: zeroed is valid for the Win32 limit-information structs.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let result = unsafe {
                SetInformationJobObject(
                    job.handle,
                    JobObjectExtendedLimitInformation,
                    &limits as *const _ as *const c_void,
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if result == 0 {
                return Err(format!(
                    "SetInformationJobObject failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(job)
        }

        pub fn assign(&self, child_handle: RawHandle) -> Result<(), String> {
            let result = unsafe { AssignProcessToJobObject(self.handle, child_handle as HANDLE) };
            if result == 0 {
                return Err(format!(
                    "AssignProcessToJobObject failed: {}",
                    std::io::Error::last_os_error()
                ));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_info(pid: i32, ppid: i32, pgid: i32, session: i32, starttime: u64) -> ProcessInfo {
        ProcessInfo {
            pid,
            ppid,
            pgid,
            session,
            starttime: Some(starttime),
        }
    }

    fn root_identity(pid: i32, starttime: u64, pgid: i32, session: i32) -> ProcessIdentity {
        ProcessIdentity {
            pid,
            starttime: Some(starttime),
            pgid,
            session,
        }
    }

    fn host_ids() -> SelfIds {
        SelfIds {
            pid: 10,
            pgid: 10,
            session: 10,
        }
    }

    #[test]
    fn parses_proc_stat_with_spaces_and_parentheses_in_comm() {
        let line = "1234 (my (odd) prog) S 100 1234 1234 0 -1 4194304 123456 0 0 0 10 20 30 40 20 0 1 0 987654321 1000 10 0 0 0";
        let parsed = parse_proc_stat(line).expect("stat line parses");
        assert_eq!(
            parsed,
            ProcessInfo {
                pid: 1234,
                ppid: 100,
                pgid: 1234,
                session: 1234,
                starttime: Some(987_654_321),
            }
        );
        assert!(parse_proc_stat("malformed").is_none());
        assert!(parse_proc_stat("123 (short) S 1 2 3").is_none());
    }

    #[test]
    fn parses_ps_lines_with_decimal_and_hex_session_ids() {
        assert_eq!(
            parse_ps_line(" 1234  100 1234 1234\n"),
            Some(ProcessInfo {
                pid: 1234,
                ppid: 100,
                pgid: 1234,
                session: 1234,
                starttime: None,
            })
        );
        let hex = parse_ps_line(" 42 1 42 0x2a").expect("hex session parses");
        assert_eq!((hex.pid, hex.ppid, hex.pgid, hex.session), (42, 1, 42, 42));
        assert!(parse_ps_line("not a ps line").is_none());
    }

    #[test]
    fn selects_session_descendants_and_extra_group_children() {
        let procs = vec![
            proc_info(1, 0, 1, 1, 1),
            proc_info(10, 1, 10, 10, 10),
            proc_info(100, 10, 100, 100, 100),
            proc_info(101, 100, 101, 100, 101),
            proc_info(102, 101, 101, 100, 102),
            proc_info(103, 102, 103, 103, 103),
            proc_info(200, 1, 200, 200, 200),
            proc_info(300, 1, 300, 300, 300),
            proc_info(301, 300, 300, 300, 301),
        ];
        let groups = [GroupIdentity {
            pgid: 300,
            leader_starttime: Some(300),
        }];
        assert_eq!(
            select_tree_processes(
                &procs,
                Some(root_identity(100, 100, 100, 100)),
                &groups,
                host_ids(),
            ),
            vec![100, 101, 102, 103, 300, 301]
        );
    }

    #[test]
    fn exited_root_still_selects_same_session_members() {
        let procs = vec![
            proc_info(10, 1, 10, 10, 10),
            proc_info(101, 100, 101, 100, 101),
            proc_info(102, 101, 101, 100, 102),
            proc_info(200, 1, 200, 200, 200),
        ];
        assert_eq!(
            select_tree_processes(
                &procs,
                Some(root_identity(100, 100, 100, 100)),
                &[],
                host_ids(),
            ),
            vec![101, 102]
        );
    }

    #[test]
    fn reused_root_pid_or_group_leader_is_skipped_by_starttime() {
        let reused_root = vec![
            proc_info(10, 1, 10, 10, 10),
            proc_info(100, 10, 100, 100, 999),
            proc_info(101, 100, 101, 100, 101),
            proc_info(103, 100, 100, 100, 103),
        ];
        assert_eq!(
            select_tree_processes(
                &reused_root,
                Some(root_identity(100, 500, 100, 100)),
                &[],
                host_ids(),
            ),
            Vec::<i32>::new()
        );

        let reused_group = vec![
            proc_info(10, 1, 10, 10, 10),
            proc_info(300, 1, 300, 300, 222),
            proc_info(301, 300, 300, 300, 301),
        ];
        let groups = [GroupIdentity {
            pgid: 300,
            leader_starttime: Some(111),
        }];
        assert_eq!(
            select_tree_processes(&reused_group, None, &groups, host_ids()),
            Vec::<i32>::new()
        );
    }

    #[test]
    fn non_session_leader_root_uses_pgid_and_descendants_without_touching_host() {
        let procs = vec![
            proc_info(10, 1, 10, 10, 10),
            proc_info(11, 10, 10, 10, 11),
            proc_info(12, 1, 60, 10, 12),
            proc_info(100, 10, 50, 10, 100),
            proc_info(101, 100, 50, 10, 101),
            proc_info(102, 10, 70, 10, 102),
        ];
        assert_eq!(
            select_tree_processes(
                &procs,
                Some(root_identity(100, 100, 50, 10)),
                &[],
                host_ids(),
            ),
            vec![100, 101]
        );
    }

    #[test]
    fn host_pid_group_and_session_are_never_selected() {
        let procs = vec![
            proc_info(10, 1, 10, 10, 10),
            proc_info(11, 10, 10, 10, 11),
            proc_info(12, 1, 12, 10, 12),
            proc_info(100, 1, 100, 100, 100),
            proc_info(101, 100, 100, 100, 101),
        ];
        // Even if a recorded group equals the host group, it is not seeded.
        let groups = [GroupIdentity {
            pgid: 10,
            leader_starttime: Some(10),
        }];
        assert_eq!(
            select_tree_processes(
                &procs,
                Some(root_identity(100, 100, 100, 100)),
                &groups,
                host_ids(),
            ),
            vec![100, 101]
        );
    }
}
