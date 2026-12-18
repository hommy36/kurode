//! Process-tree lifetime guards.
//!
//! On Windows every ConPTY child is assigned to a Job Object configured with
//! `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, so grandchildren such as Node.js or
//! tool subprocesses are terminated when a session closes or the host process
//! dies. On Unix process-group guards deliver SIGTERM and escalate to SIGKILL
//! so children that ignore SIGHUP cannot leak after a session closes.

use portable_pty::Child;

/// Owns the platform-specific process-tree guard for one PTY session.
pub struct ProcessTreeGuard {
    #[cfg(windows)]
    job: windows::JobHandle,
    #[cfg(unix)]
    pgids: Vec<i32>,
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
            Ok(Self { pgids: Vec::new() })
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
                self.include_process_group(pid as i32);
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
        if pgid > 1 && !self.pgids.contains(&pgid) {
            self.pgids.push(pgid);
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessTreeGuard {
    fn drop(&mut self) {
        for pgid in self.pgids.drain(..) {
            terminate_process_group(pgid);
        }
    }
}

#[cfg(unix)]
fn terminate_process_group(pgid: i32) {
    if pgid <= 1 || pgid == unsafe { libc::getpgrp() } {
        return;
    }
    unsafe {
        libc::killpg(pgid, libc::SIGTERM);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(150);
    while std::time::Instant::now() < deadline {
        if !process_group_exists(pgid) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
}

#[cfg(unix)]
fn process_group_exists(pgid: i32) -> bool {
    let result = unsafe { libc::killpg(pgid, 0) };
    if result == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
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
