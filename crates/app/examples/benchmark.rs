//! Reproducible local benchmark for Kurode's release binary.
//!
//! Usage:
//!   cargo run --release --example benchmark -- target/release/kurode[.exe] [workspace]
//!
//! Measures:
//! - app cold start: process entry -> first rendered frame, reported by the
//!   binary itself through `KURODE_STARTUP_MARK` (excludes PTY/ConPTY spawn
//!   overhead of the benchmark harness, which is reported separately as
//!   `pty_wall_start_ms`)
//! - resident set size (RSS / WorkingSet64) after initial settle
//! - idle CPU usage over a 2 second quiet window (metric queries run outside
//!   the measured window; see the comment at the sampling site)
//!
//! The benchmark fails with a non-zero exit code if the M5 targets are missed:
//! cold start < 30 ms, RSS < 40 MB, idle CPU ~ 0%.

use std::io::{Read, Write};
use std::path::PathBuf;
#[cfg(any(windows, target_os = "macos"))]
use std::process::Command;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};

fn main() {
    if let Err(error) = run() {
        eprintln!("benchmark failed: {error}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let binary = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(default_binary_path);
    let workspace = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let binary = std::fs::canonicalize(&binary)
        .map_err(|error| format!("binary {}: {error}", binary.display()))?;
    let workspace = std::fs::canonicalize(&workspace)
        .map_err(|error| format!("workspace {}: {error}", workspace.display()))?;
    let config_dir = tempfile::tempdir().map_err(|error| error.to_string())?;

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 40,
            cols: 140,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|error| format!("openpty: {error}"))?;
    let writer = Arc::new(Mutex::new(
        pair.master
            .take_writer()
            .map_err(|error| format!("pty writer: {error}"))?,
    ));
    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|error| format!("pty reader: {error}"))?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reader_writer = writer.clone();
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 8192];
        let mut tail: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let chunk = buffer[..read].to_vec();
                    tail.extend_from_slice(&chunk);
                    if let Ok(mut out) = reader_writer.lock() {
                        respond_to_queries(&mut tail, &mut **out);
                    }
                    if tx.send(chunk).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut command = CommandBuilder::new(&binary);
    command.arg(&workspace);
    command.cwd(&workspace);
    command.env("KURODE_CONFIG_DIR", config_dir.path());
    command.env("TERM", "xterm-256color");
    let startup_mark = config_dir.path().join("startup_ms.txt");
    command.env("KURODE_STARTUP_MARK", &startup_mark);
    let started = Instant::now();
    let mut child = pair
        .slave
        .spawn_command(command)
        .map_err(|error| format!("spawn {}: {error}", binary.display()))?;
    drop(pair.slave);
    let pid = child
        .process_id()
        .ok_or_else(|| "child has no process id".to_owned())?;

    let mut collected: Vec<u8> = Vec::new();
    let mut cold_start = None;
    let first_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < first_deadline {
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(chunk) => {
                collected.extend_from_slice(&chunk);
                if cold_start.is_none() && find_bytes(&collected, b"Kurode").is_some() {
                    cold_start = Some(started.elapsed());
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let pty_wall_start_ms = cold_start
        .ok_or_else(|| "first frame marker 'Kurode' was not rendered in time".to_owned())?
        .as_secs_f64()
        * 1000.0;
    let app_cold_start_ms = read_startup_mark(&startup_mark)?;

    // Let startup settle (default shell prompt, initial watcher events, git
    // refresh) until the PTY has been quiet for a while, so startup work is
    // never sampled as idle CPU.
    settle_quiet(&rx, Duration::from_millis(400), Duration::from_secs(3));
    if let Ok(Some(status)) = child.try_wait() {
        return Err(format!("kurode exited before idle sampling ({status})"));
    }
    // The CPU delta and the elapsed window must describe the same interval.
    // Metric queries (PowerShell on Windows, `ps` on macOS, /proc reads on
    // Linux) are measured outside the idle window: the window starts right
    // after the first query and ends right before the second, so the reported
    // `idle_window_s` is the quiet settle duration rather than including query
    // overhead. The metric sample points bracket that window with a small skew
    // (the tail of query 1 / head of query 2); the child is idle during the
    // queries, so any CPU accrued there is negligible.
    let (rss_bytes, cpu_start) = process_metrics(pid)?;
    let window_started = Instant::now();
    settle(&rx, Duration::from_secs(2));
    let window_ended = Instant::now();
    let (rss_bytes_after, cpu_end) = process_metrics(pid)?;
    let idle_elapsed = window_ended.duration_since(window_started).as_secs_f64();
    let rss_mb = rss_bytes_after.max(rss_bytes) as f64 / (1024.0 * 1024.0);
    let cpu_delta = (cpu_end - cpu_start).max(0.0);
    let idle_cpu_percent = cpu_delta / idle_elapsed.max(f64::EPSILON) * 100.0;

    // Ask the TUI to quit with Ctrl+Q; fall back to kill if it does not exit.
    if let Ok(mut out) = writer.lock() {
        let _ = out.write_all(&[0x11]);
        let _ = out.flush();
    }
    let exit_deadline = Instant::now() + Duration::from_millis(1200);
    let mut exited = false;
    while Instant::now() < exit_deadline {
        if let Ok(Some(_)) = child.try_wait() {
            exited = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !exited {
        let _ = child.kill();
        // Reap the killed child so it cannot linger as a zombie.
        let _ = child.wait();
    }
    drop(pair.master);

    println!("binary={}", binary.display());
    println!("workspace={}", workspace.display());
    println!("cold_start_ms={app_cold_start_ms:.2}");
    println!("pty_wall_start_ms={pty_wall_start_ms:.2}");
    println!("rss_mb={rss_mb:.2}");
    println!("idle_window_s={idle_elapsed:.2}");
    println!("idle_cpu_percent={idle_cpu_percent:.2}");

    let mut failed = Vec::new();
    if app_cold_start_ms >= COLD_START_LIMIT_MS {
        failed.push(format!(
            "cold start {app_cold_start_ms:.2} ms >= {COLD_START_LIMIT_MS:.0} ms"
        ));
    }
    if rss_mb >= RSS_LIMIT_MB {
        failed.push(format!("RSS {rss_mb:.2} MB >= {RSS_LIMIT_MB:.0} MB"));
    }
    if idle_cpu_percent > IDLE_CPU_LIMIT_PERCENT {
        failed.push(format!(
            "idle CPU {idle_cpu_percent:.2}% > {IDLE_CPU_LIMIT_PERCENT:.1}%"
        ));
    }
    if !failed.is_empty() {
        return Err(failed.join("; "));
    }
    println!("result=PASS");
    Ok(())
}

const COLD_START_LIMIT_MS: f64 = 30.0;
const RSS_LIMIT_MB: f64 = 40.0;
const IDLE_CPU_LIMIT_PERCENT: f64 = 0.5;

const TERMINAL_QUERIES: &[(&[u8], &[u8])] = &[
    (b"\x1b[6n", b"\x1b[1;1R"),
    (b"\x1b[?u", b"\x1b[?0u"),
    (b"\x1b[0c", b"\x1b[?1;2c"),
    (b"\x1b[c", b"\x1b[?1;2c"),
];

fn respond_to_queries(tail: &mut Vec<u8>, writer: &mut dyn Write) {
    loop {
        let mut earliest: Option<(usize, usize, &[u8])> = None;
        for (query, response) in TERMINAL_QUERIES {
            if let Some(position) = find_bytes(tail, query)
                && earliest.is_none_or(|(best, _, _)| position < best)
            {
                earliest = Some((position, query.len(), *response));
            }
        }
        let Some((position, query_len, response)) = earliest else {
            break;
        };
        let _ = writer.write_all(response);
        let _ = writer.flush();
        tail.drain(..position + query_len);
    }
    if tail.len() > 32 {
        let keep = tail.len() - 32;
        tail.drain(..keep);
    }
}

fn read_startup_mark(path: &std::path::Path) -> Result<f64, String> {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(value) = text.trim().parse::<f64>()
        {
            return Ok(value);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "startup mark {} was not written (binary missing KURODE_STARTUP_MARK support?)",
                path.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn settle_quiet(rx: &mpsc::Receiver<Vec<u8>>, quiet: Duration, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    let mut last_output = Instant::now();
    while Instant::now() < deadline {
        let quiet_remaining = quiet.saturating_sub(last_output.elapsed());
        if quiet_remaining.is_zero() {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait = quiet_remaining
            .min(remaining)
            .min(Duration::from_millis(50));
        match rx.recv_timeout(wait) {
            Ok(_) => last_output = Instant::now(),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn settle(rx: &mpsc::Receiver<Vec<u8>>, duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::sleep(remaining);
                break;
            }
        }
    }
}

fn default_binary_path() -> PathBuf {
    let mut path = PathBuf::from("target");
    path.push("release");
    path.push(if cfg!(windows) {
        "kurode.exe"
    } else {
        "kurode"
    });
    path
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn process_metrics(pid: u32) -> Result<(u64, f64), String> {
    #[cfg(windows)]
    {
        windows_metrics(pid)
    }
    #[cfg(target_os = "linux")]
    {
        linux_metrics(pid)
    }
    #[cfg(target_os = "macos")]
    {
        macos_metrics(pid)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        Err("unsupported platform for process metrics".to_owned())
    }
}

#[cfg(windows)]
fn windows_metrics(pid: u32) -> Result<(u64, f64), String> {
    let script = format!(
        "$p = Get-Process -Id {pid} -ErrorAction Stop; \
         Write-Output $p.WorkingSet64; \
         Write-Output ($p.CPU.ToString([System.Globalization.CultureInfo]::InvariantCulture))"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .map_err(|error| format!("powershell: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "powershell metrics failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let rss = lines
        .next()
        .and_then(|line| line.parse::<u64>().ok())
        .ok_or_else(|| format!("invalid WorkingSet64 output: {text}"))?;
    let cpu = lines
        .next()
        .and_then(|line| line.parse::<f64>().ok())
        .ok_or_else(|| format!("invalid process CPU output: {text}"))?;
    Ok((rss, cpu))
}

#[cfg(target_os = "linux")]
fn linux_metrics(pid: u32) -> Result<(u64, f64), String> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))
        .map_err(|error| format!("/proc/{pid}/status: {error}"))?;
    let rss_kb = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| "VmRSS not found".to_owned())?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map_err(|error| format!("/proc/{pid}/stat: {error}"))?;
    let close = stat
        .rfind(')')
        .ok_or_else(|| "malformed /proc stat".to_owned())?;
    let fields: Vec<&str> = stat[close + 2..].split_whitespace().collect();
    let utime = fields
        .get(11)
        .and_then(|v| v.parse::<f64>().ok())
        .ok_or_else(|| format!("invalid /proc stat utime: {stat}"))?;
    let stime = fields
        .get(12)
        .and_then(|v| v.parse::<f64>().ok())
        .ok_or_else(|| format!("invalid /proc stat stime: {stat}"))?;
    // Linux USER_HZ is 100 on standard builds.
    Ok((rss_kb * 1024, (utime + stime) / 100.0))
}

#[cfg(target_os = "macos")]
fn macos_metrics(pid: u32) -> Result<(u64, f64), String> {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-o", "time=", "-p", &pid.to_string()])
        .output()
        .map_err(|error| format!("ps: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "ps failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.split_whitespace();
    let rss_kb = parts
        .next()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| format!("invalid ps rss: {text}"))?;
    let time = parts
        .next()
        .ok_or_else(|| format!("missing ps time: {text}"))?;
    let cpu = parse_ps_time(time).ok_or_else(|| format!("invalid ps time: {text}"))?;
    Ok((rss_kb * 1024, cpu))
}

#[cfg(target_os = "macos")]
fn parse_ps_time(time: &str) -> Option<f64> {
    let mut parts = time.rsplit(':');
    let seconds: f64 = parts.next()?.parse().ok()?;
    let minutes: f64 = parts.next()?.parse().ok()?;
    let hours: f64 = match parts.next() {
        Some(hours) => hours.parse().ok()?,
        None => 0.0,
    };
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}
