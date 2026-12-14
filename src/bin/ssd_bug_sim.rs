use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FlushFileBuffers, WriteFile,
};
use windows::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler};
use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
use windows::core::{BOOL, PCWSTR, w};

const BYTES_PER_MB: usize = 1024 * 1024;
const BYTES_PER_KB: usize = 1024;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => {
            STOP_REQUESTED.store(true, Ordering::SeqCst);
            BOOL(1)
        }
        _ => BOOL(0),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Antigravity,
    Nvidia,
    Amd,
    AllowlistControl,
    DailyLeak,
}

impl Scenario {
    fn from_name(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "antigravity" => Some(Self::Antigravity),
            "nvidia" => Some(Self::Nvidia),
            "amd" => Some(Self::Amd),
            "allowlist-control" | "allowlist" => Some(Self::AllowlistControl),
            "daily-leak" | "dailyleak" => Some(Self::DailyLeak),
            _ => None,
        }
    }

    fn all() -> &'static [Scenario] {
        &[
            Self::Antigravity,
            Self::Nvidia,
            Self::Amd,
            Self::AllowlistControl,
            Self::DailyLeak,
        ]
    }

    fn id(self) -> &'static str {
        match self {
            Self::Antigravity => "antigravity",
            Self::Nvidia => "nvidia",
            Self::Amd => "amd",
            Self::AllowlistControl => "allowlist-control",
            Self::DailyLeak => "daily-leak",
        }
    }

    fn exe_name(self) -> &'static str {
        match self {
            Self::Antigravity => "language_server.exe",
            Self::Nvidia => "NVDisplay.Container.exe",
            Self::Amd => "AMDRSServ.exe",
            Self::AllowlistControl => "Steam.exe",
            Self::DailyLeak => "RogueUpdater.exe",
        }
    }

    fn summary(self) -> &'static str {
        match self {
            Self::Antigravity => {
                "Full-file 32 MB truncate/rewrite of task-sim.log every 1.0s for 38s (~32 MB/s)"
            }
            Self::Nvidia => {
                "Continuous 256 KB appends to nvlog.nvlgstg at ~45 MB/s for 36s"
            }
            Self::Amd => {
                "Rotate/rewrite 10 telemetry .etl/.log files at ~35 MB/s for 36s"
            }
            Self::AllowlistControl => {
                "Allowlisted Steam.exe writes at ~45 MB/s for 36s (expect ZERO alert)"
            }
            Self::DailyLeak => {
                "Low-speed RogueUpdater.exe writes at ~8 MB/s for 34s (~272 MB => 26.6 GB @ 100x)"
            }
        }
    }
}

struct WriteThroughFile {
    handle: HANDLE,
}

impl WriteThroughFile {
    fn create_always(path: &Path) -> io::Result<Self> {
        let wide = to_wide_null(&path.to_string_lossy());
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                CREATE_ALWAYS,
                FILE_FLAG_WRITE_THROUGH | FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|e| io::Error::other(format!("CreateFileW failed for {}: {e}", path.display())))?;

        Ok(Self { handle })
    }

    fn write_all(&self, data: &[u8]) -> io::Result<()> {
        let mut offset = 0usize;
        while offset < data.len() {
            let chunk = &data[offset..];
            let mut written: u32 = 0;
            unsafe {
                WriteFile(self.handle, Some(chunk), Some(&mut written), None)
            }
            .map_err(|e| io::Error::other(format!("WriteFile failed: {e}")))?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "WriteFile wrote 0 bytes",
                ));
            }
            offset += written as usize;
        }
        Ok(())
    }

    fn flush(&self) -> io::Result<()> {
        unsafe { FlushFileBuffers(self.handle) }
            .map_err(|e| io::Error::other(format!("FlushFileBuffers failed: {e}")))
    }
}

impl Drop for WriteThroughFile {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

struct SimDirGuard {
    dir: PathBuf,
}

impl Drop for SimDirGuard {
    fn drop(&mut self) {
        cleanup_directory_with_retries(&self.dir);
    }
}

fn cleanup_directory_with_retries(dir: &Path) {
    if !dir.exists() {
        return;
    }
    for _ in 0..15 {
        if fs::remove_dir_all(dir).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(120));
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn build_patterned_buffer(len: usize, seed: u8) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    for (i, b) in buf.iter_mut().enumerate() {
        *b = seed.wrapping_add((i.wrapping_mul(31) ^ (i >> 8)) as u8) | 1;
    }
    buf
}

fn sleep_interruptible(duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            return false;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        thread::sleep(rem.min(Duration::from_millis(50)));
    }
    !STOP_REQUESTED.load(Ordering::SeqCst)
}

fn signal_named_event(name: PCWSTR) -> bool {
    match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, name) } {
        Ok(h) if !h.is_invalid() => {
            let ok = unsafe { SetEvent(h) }.is_ok();
            unsafe {
                let _ = CloseHandle(h);
            }
            ok
        }
        _ => false,
    }
}

fn is_ssdwriteguard_running() -> bool {
    match unsafe {
        OpenEventW(
            EVENT_MODIFY_STATE,
            false,
            w!("Local\\SSDWriteGuard_ResetCooldowns"),
        )
    } {
        Ok(h) if !h.is_invalid() => {
            unsafe {
                let _ = CloseHandle(h);
            }
            true
        }
        _ => false,
    }
}

fn alert_log_path() -> PathBuf {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA")
        && !local_app_data.is_empty()
    {
        return PathBuf::from(local_app_data)
            .join("SSDWriteGuard")
            .join("alerts.log");
    }
    PathBuf::from("alerts.log")
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn read_from_offset(path: &Path, offset: u64) -> String {
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    if file.seek(SeekFrom::Start(offset)).is_err() {
        return String::new();
    }
    let mut out = String::new();
    let _ = file.read_to_string(&mut out);
    out
}

fn print_usage() {
    println!("ssd_bug_sim — Live SSD-Thrashing Simulator for SSDWriteGuard");
    println!();
    println!("USAGE:");
    println!("  ssd_bug_sim.exe --scenario <name>");
    println!("  ssd_bug_sim.exe --all");
    println!();
    println!("SCENARIOS:");
    for sc in Scenario::all() {
        println!("  {:<18} {}", sc.id(), sc.summary());
    }
    println!();
    println!("NOTES:");
    println!("  • Uses Win32 CreateFileW(FILE_FLAG_WRITE_THROUGH) + FlushFileBuffers for real disk writes.");
    println!("  • Copies itself to %TEMP%\\SSDWriteGuard_Sim\\<ProcessName>.exe and cleans up on exit or Ctrl+C.");
    println!("  • For scenario 'daily-leak', launch SSDWriteGuard.exe with: --test-leak-multiplier 100");
}

// ============================================================================
// Worker Mode (runs inside the renamed copy, e.g., language_server.exe)
// ============================================================================

fn run_worker(scenario: Scenario, work_dir: &Path) -> io::Result<()> {
    let _ = fs::create_dir_all(work_dir);
    let data_dir = work_dir.join("data");
    let _ = fs::create_dir_all(&data_dir);

    let start = Instant::now();
    let mut total_written: u64 = 0;

    let result = match scenario {
        Scenario::Antigravity => run_worker_antigravity(&data_dir, &mut total_written),
        Scenario::Nvidia => run_worker_nvidia(&data_dir, &mut total_written),
        Scenario::Amd => run_worker_amd(&data_dir, &mut total_written),
        Scenario::AllowlistControl => run_worker_allowlist(&data_dir, &mut total_written),
        Scenario::DailyLeak => run_worker_daily_leak(&data_dir, &mut total_written),
    };

    let elapsed = start.elapsed().as_secs_f64().max(0.001);
    let mb_written = total_written as f64 / BYTES_PER_MB as f64;
    let avg_mbps = mb_written / elapsed;
    println!(
        "\r  [worker {}] Finished: {:.1} MB written in {:.1}s (avg {:.2} MB/s)        ",
        scenario.exe_name(),
        mb_written,
        elapsed,
        avg_mbps
    );

    cleanup_directory_with_retries(&data_dir);
    result
}

/// Scenario 1: Truncates (CREATE_ALWAYS) and rewrites a 32 MB `task-sim.log` once per 1.0s for 38s.
fn run_worker_antigravity(data_dir: &Path, total_written: &mut u64) -> io::Result<()> {
    const FILE_SIZE_MB: usize = 32;
    const DURATION_SECS: u64 = 38;
    let chunk = build_patterned_buffer(BYTES_PER_MB, 0xA1);
    let log_path = data_dir.join("task-sim.log");

    let start = Instant::now();
    for sec in 0..DURATION_SECS {
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        let cycle_start = Instant::now();
        let file = WriteThroughFile::create_always(&log_path)?;
        for _ in 0..FILE_SIZE_MB {
            if STOP_REQUESTED.load(Ordering::SeqCst) {
                break;
            }
            file.write_all(&chunk)?;
            *total_written += chunk.len() as u64;
        }
        file.flush()?;
        drop(file);

        print_worker_progress(
            "language_server.exe",
            start.elapsed().as_secs(),
            DURATION_SECS,
            *total_written,
            start.elapsed().as_secs_f64(),
        );

        let next_tick = start + Duration::from_secs(sec + 1);
        let now = Instant::now();
        if now < next_tick && !sleep_interruptible(next_tick - now) {
            break;
        }
        let _ = cycle_start;
    }
    Ok(())
}

/// Scenario 2: Continuous 256 KB appends to `nvlog.nvlgstg` at ~45 MB/s for 36s.
fn run_worker_nvidia(data_dir: &Path, total_written: &mut u64) -> io::Result<()> {
    const TARGET_MBPS: f64 = 45.0;
    const DURATION_SECS: u64 = 36;
    const CHUNK_SIZE: usize = 256 * BYTES_PER_KB;

    let chunk = build_patterned_buffer(CHUNK_SIZE, 0xB2);
    let log_path = data_dir.join("nvlog.nvlgstg");
    let file = WriteThroughFile::create_always(&log_path)?;

    let start = Instant::now();
    let deadline = start + Duration::from_secs(DURATION_SECS);
    let mut last_print = Instant::now();
    let mut chunks_since_flush = 0usize;

    while Instant::now() < deadline && !STOP_REQUESTED.load(Ordering::SeqCst) {
        file.write_all(&chunk)?;
        *total_written += chunk.len() as u64;
        chunks_since_flush += 1;
        if chunks_since_flush >= 16 {
            file.flush()?;
            chunks_since_flush = 0;
        }

        pace_writes(start, *total_written, TARGET_MBPS);

        if last_print.elapsed() >= Duration::from_secs(1) {
            print_worker_progress(
                "NVDisplay.Container.exe",
                start.elapsed().as_secs(),
                DURATION_SECS,
                *total_written,
                start.elapsed().as_secs_f64(),
            );
            last_print = Instant::now();
        }
    }
    file.flush()?;
    Ok(())
}

/// Scenario 3: Rotates/rewrites 10 telemetry `.etl`/`.log` files at ~35 MB/s for 36s.
fn run_worker_amd(data_dir: &Path, total_written: &mut u64) -> io::Result<()> {
    const TARGET_MBPS: f64 = 35.0;
    const DURATION_SECS: u64 = 36;
    const FILE_COUNT: usize = 10;
    const CHUNK_SIZE: usize = 512 * BYTES_PER_KB;
    const CHUNKS_PER_FILE: usize = 4; // 2 MB per rotated telemetry file

    let chunk = build_patterned_buffer(CHUNK_SIZE, 0xC3);
    let file_paths: Vec<PathBuf> = (0..FILE_COUNT)
        .map(|i| {
            let ext = if i % 2 == 0 { "etl" } else { "log" };
            data_dir.join(format!("amdrs_telemetry_{i}.{ext}"))
        })
        .collect();

    let start = Instant::now();
    let deadline = start + Duration::from_secs(DURATION_SECS);
    let mut idx = 0usize;
    let mut last_print = Instant::now();

    while Instant::now() < deadline && !STOP_REQUESTED.load(Ordering::SeqCst) {
        let path = &file_paths[idx % FILE_COUNT];
        idx = idx.wrapping_add(1);

        let file = WriteThroughFile::create_always(path)?;
        for _ in 0..CHUNKS_PER_FILE {
            if STOP_REQUESTED.load(Ordering::SeqCst) || Instant::now() >= deadline {
                break;
            }
            file.write_all(&chunk)?;
            *total_written += chunk.len() as u64;
            pace_writes(start, *total_written, TARGET_MBPS);
        }
        file.flush()?;
        drop(file);

        if last_print.elapsed() >= Duration::from_secs(1) {
            print_worker_progress(
                "AMDRSServ.exe",
                start.elapsed().as_secs(),
                DURATION_SECS,
                *total_written,
                start.elapsed().as_secs_f64(),
            );
            last_print = Instant::now();
        }
    }
    Ok(())
}

/// Scenario 4: Allowlisted `Steam.exe` writes at ~45 MB/s for 36s (should trigger ZERO alerts).
fn run_worker_allowlist(data_dir: &Path, total_written: &mut u64) -> io::Result<()> {
    const TARGET_MBPS: f64 = 45.0;
    const DURATION_SECS: u64 = 36;
    const CHUNK_SIZE: usize = 512 * BYTES_PER_KB;
    const MAX_FILE_BYTES: u64 = 512 * BYTES_PER_MB as u64;

    let chunk = build_patterned_buffer(CHUNK_SIZE, 0xD4);
    let depot_path = data_dir.join("steam_depot_cache.tmp");
    let mut file = WriteThroughFile::create_always(&depot_path)?;
    let mut file_bytes: u64 = 0;

    let start = Instant::now();
    let deadline = start + Duration::from_secs(DURATION_SECS);
    let mut last_print = Instant::now();

    while Instant::now() < deadline && !STOP_REQUESTED.load(Ordering::SeqCst) {
        if file_bytes >= MAX_FILE_BYTES {
            file.flush()?;
            drop(file);
            file = WriteThroughFile::create_always(&depot_path)?;
            file_bytes = 0;
        }
        file.write_all(&chunk)?;
        *total_written += chunk.len() as u64;
        file_bytes += chunk.len() as u64;
        if file_bytes.is_multiple_of((8 * BYTES_PER_MB) as u64) {
            file.flush()?;
        }

        pace_writes(start, *total_written, TARGET_MBPS);

        if last_print.elapsed() >= Duration::from_secs(1) {
            print_worker_progress(
                "Steam.exe",
                start.elapsed().as_secs(),
                DURATION_SECS,
                *total_written,
                start.elapsed().as_secs_f64(),
            );
            last_print = Instant::now();
        }
    }
    file.flush()?;
    Ok(())
}

/// Scenario 5: Low-speed ~8.0 MB/s write for 34s (~272 MB physical => ~26.6 GB at 100x multiplier).
fn run_worker_daily_leak(data_dir: &Path, total_written: &mut u64) -> io::Result<()> {
    const TARGET_MBPS: f64 = 8.0;
    const DURATION_SECS: u64 = 34;
    const CHUNK_SIZE: usize = 256 * BYTES_PER_KB;

    let chunk = build_patterned_buffer(CHUNK_SIZE, 0xE5);
    let leak_path = data_dir.join("rogue_updater_cache.bin");
    let file = WriteThroughFile::create_always(&leak_path)?;

    let start = Instant::now();
    let deadline = start + Duration::from_secs(DURATION_SECS);
    let mut last_print = Instant::now();
    let mut chunks_since_flush = 0usize;

    while Instant::now() < deadline && !STOP_REQUESTED.load(Ordering::SeqCst) {
        file.write_all(&chunk)?;
        *total_written += chunk.len() as u64;
        chunks_since_flush += 1;
        if chunks_since_flush >= 4 {
            file.flush()?;
            chunks_since_flush = 0;
        }

        pace_writes(start, *total_written, TARGET_MBPS);

        if last_print.elapsed() >= Duration::from_secs(1) {
            print_worker_progress(
                "RogueUpdater.exe",
                start.elapsed().as_secs(),
                DURATION_SECS,
                *total_written,
                start.elapsed().as_secs_f64(),
            );
            last_print = Instant::now();
        }
    }
    file.flush()?;
    Ok(())
}

fn pace_writes(start: Instant, total_bytes: u64, target_mbps: f64) {
    let target_bytes_per_sec = target_mbps * BYTES_PER_MB as f64;
    let desired_elapsed_secs = total_bytes as f64 / target_bytes_per_sec;
    let actual_elapsed_secs = start.elapsed().as_secs_f64();
    if desired_elapsed_secs > actual_elapsed_secs {
        let wait = Duration::from_secs_f64(desired_elapsed_secs - actual_elapsed_secs);
        let _ = sleep_interruptible(wait);
    }
}

fn print_worker_progress(name: &str, elapsed_s: u64, total_s: u64, bytes: u64, elapsed_f: f64) {
    let mb = bytes as f64 / BYTES_PER_MB as f64;
    let rate = mb / elapsed_f.max(0.1);
    print!(
        "\r  [worker {name}] {:>2}/{total_s}s | Written: {:>6.1} MB | Live avg: {:>5.1} MB/s   ",
        elapsed_s.min(total_s),
        mb,
        rate
    );
    let _ = io::stdout().flush();
}

// ============================================================================
// Orchestrator Mode
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutcomeStatus {
    Pass,
    Fail,
    Aborted,
}

struct ScenarioOutcome {
    scenario: Scenario,
    status: OutcomeStatus,
    detail: String,
}

fn run_orchestrated_scenario(
    scenario: Scenario,
    sim_dir: &Path,
    guard_running: bool,
) -> ScenarioOutcome {
    println!();
    println!("================================================================================");
    println!("SCENARIO: {} (impersonating {})", scenario.id(), scenario.exe_name());
    println!("  Plan: {}", scenario.summary());
    println!("================================================================================");

    // Reset cooldowns & synthetic test window before starting the scenario.
    if guard_running {
        let reset_cd = signal_named_event(w!("Local\\SSDWriteGuard_ResetCooldowns"));
        let _ = signal_named_event(w!("Local\\SSDWriteGuard_ResetTestWindow"));
        if reset_cd {
            println!("  -> Signaled SSDWriteGuard to reset alert cooldowns; settling for 3s...");
            if !sleep_interruptible(Duration::from_secs(3)) {
                return ScenarioOutcome {
                    scenario,
                    status: OutcomeStatus::Aborted,
                    detail: "Interrupted by Ctrl+C before launch".to_string(),
                };
            }
        }
    }

    let log_path = alert_log_path();
    let log_len_before = file_len(&log_path);

    // Copy current binary to %TEMP%\SSDWriteGuard_Sim\<TargetName>.exe.
    let current_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            return ScenarioOutcome {
                scenario,
                status: OutcomeStatus::Fail,
                detail: format!("Could not resolve current executable path: {e}"),
            };
        }
    };

    if let Err(e) = fs::create_dir_all(sim_dir) {
        return ScenarioOutcome {
            scenario,
            status: OutcomeStatus::Fail,
            detail: format!("Failed to create {}: {e}", sim_dir.display()),
        };
    }

    let impersonated_exe = sim_dir.join(scenario.exe_name());
    if let Err(e) = fs::copy(&current_exe, &impersonated_exe) {
        return ScenarioOutcome {
            scenario,
            status: OutcomeStatus::Fail,
            detail: format!("Failed to copy simulator to {}: {e}", impersonated_exe.display()),
        };
    }

    let mut child = match Command::new(&impersonated_exe)
        .arg("--internal-worker")
        .arg(scenario.id())
        .arg("--work-dir")
        .arg(sim_dir)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let _ = fs::remove_file(&impersonated_exe);
            return ScenarioOutcome {
                scenario,
                status: OutcomeStatus::Fail,
                detail: format!("Failed to spawn {}: {e}", impersonated_exe.display()),
            };
        }
    };

    // Wait for child while watching for Ctrl+C.
    let mut aborted = false;
    loop {
        match child.try_wait() {
            Ok(Some(_status)) => break,
            Ok(None) => {
                if STOP_REQUESTED.load(Ordering::SeqCst) {
                    aborted = true;
                    // Give child a moment to exit via console Ctrl+C handler, then force-kill if needed.
                    let grace_deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < grace_deadline {
                        if matches!(child.try_wait(), Ok(Some(_))) {
                            break;
                        }
                        thread::sleep(Duration::from_millis(100));
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            Err(_) => break,
        }
    }

    // Remove the impersonated .exe copy right after child exits.
    for _ in 0..10 {
        if fs::remove_file(&impersonated_exe).is_ok() || !impersonated_exe.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    if aborted {
        return ScenarioOutcome {
            scenario,
            status: OutcomeStatus::Aborted,
            detail: "Interrupted by Ctrl+C (temp files cleaned up)".to_string(),
        };
    }

    if !guard_running {
        return ScenarioOutcome {
            scenario,
            status: OutcomeStatus::Fail,
            detail: "Disk write simulation completed, but SSDWriteGuard.exe was not detected running"
                .to_string(),
        };
    }

    // Wait 3s for SSDWriteGuard's 2-second poll tick to finish logging any pending alert.
    println!("  -> Waiting 3s for SSDWriteGuard to flush any alert to alerts.log...");
    let _ = sleep_interruptible(Duration::from_secs(3));

    let new_log_entries = read_from_offset(&log_path, log_len_before);
    evaluate_scenario(scenario, &new_log_entries)
}

fn evaluate_scenario(scenario: Scenario, new_log: &str) -> ScenarioOutcome {
    let lower = new_log.to_ascii_lowercase();
    let exe_lower = scenario.exe_name().to_ascii_lowercase();
    let has_sustained = lower.contains("sustained write spike");
    let has_daily = lower.contains("silent daily leak");
    let has_any_alert = !new_log.trim().is_empty();

    match scenario {
        Scenario::Antigravity | Scenario::Nvidia | Scenario::Amd => {
            if has_sustained && lower.contains(&exe_lower) {
                ScenarioOutcome {
                    scenario,
                    status: OutcomeStatus::Pass,
                    detail: format!(
                        "Sustained Write Spike logged naming {}",
                        scenario.exe_name()
                    ),
                }
            } else if has_sustained {
                ScenarioOutcome {
                    scenario,
                    status: OutcomeStatus::Fail,
                    detail: format!(
                        "Sustained Write Spike fired, but {} was not listed in the alert block",
                        scenario.exe_name()
                    ),
                }
            } else {
                ScenarioOutcome {
                    scenario,
                    status: OutcomeStatus::Fail,
                    detail: "No Sustained Write Spike alert detected in alerts.log (check if alerts are snoozed or drive throughput < 25 MB/s)".to_string(),
                }
            }
        }
        Scenario::AllowlistControl => {
            if !has_any_alert {
                ScenarioOutcome {
                    scenario,
                    status: OutcomeStatus::Pass,
                    detail: "Zero alerts fired for allowlisted Steam.exe (false positive suppressed)"
                        .to_string(),
                }
            } else {
                ScenarioOutcome {
                    scenario,
                    status: OutcomeStatus::Fail,
                    detail: "Unexpected alert appended to alerts.log during allowlisted Steam.exe run"
                        .to_string(),
                }
            }
        }
        Scenario::DailyLeak => {
            if has_daily && !has_sustained {
                ScenarioOutcome {
                    scenario,
                    status: OutcomeStatus::Pass,
                    detail: "Silent Daily Leak alert fired without triggering Sustained Write Spike"
                        .to_string(),
                }
            } else if has_sustained {
                ScenarioOutcome {
                    scenario,
                    status: OutcomeStatus::Fail,
                    detail: "Sustained Write Spike fired instead of Silent Daily Leak".to_string(),
                }
            } else {
                ScenarioOutcome {
                    scenario,
                    status: OutcomeStatus::Fail,
                    detail: "No Silent Daily Leak alert detected (ensure SSDWriteGuard.exe was launched with --test-leak-multiplier 100)".to_string(),
                }
            }
        }
    }
}

fn print_summary_checklist(outcomes: &[ScenarioOutcome]) {
    println!();
    println!("================================================================================");
    println!("SSDWriteGuard End-to-End Simulation Checklist");
    println!("================================================================================");
    for outcome in outcomes {
        let badge = match outcome.status {
            OutcomeStatus::Pass => "[PASS]",
            OutcomeStatus::Fail => "[FAIL]",
            OutcomeStatus::Aborted => "[STOP]",
        };
        println!(
            "  {badge} {:<18} ({:<23}) — {}",
            outcome.scenario.id(),
            outcome.scenario.exe_name(),
            outcome.detail
        );
    }
    println!("================================================================================");
    let passed = outcomes
        .iter()
        .filter(|o| o.status == OutcomeStatus::Pass)
        .count();
    println!("Summary: {passed}/{} scenarios passed.", outcomes.len());
}

fn main() -> ExitCode {
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();

    // Check internal child worker mode first.
    if let Some(pos) = args.iter().position(|a| a == "--internal-worker") {
        let scenario = args
            .get(pos + 1)
            .and_then(|s| Scenario::from_name(s))
            .expect("valid internal worker scenario");
        let work_dir = args
            .iter()
            .position(|a| a == "--work-dir")
            .and_then(|p| args.get(p + 1))
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("SSDWriteGuard_Sim"));

        return match run_worker(scenario, &work_dir) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Worker error: {e}");
                ExitCode::FAILURE
            }
        };
    }

    if args.is_empty() || args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let mut scenarios_to_run: Vec<Scenario> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--all" => {
                scenarios_to_run = Scenario::all().to_vec();
                break;
            }
            "--scenario" => {
                if let Some(name) = args.get(i + 1) {
                    if let Some(sc) = Scenario::from_name(name) {
                        scenarios_to_run.push(sc);
                    } else {
                        eprintln!("Unknown scenario: '{name}'");
                        print_usage();
                        return ExitCode::FAILURE;
                    }
                    i += 1;
                } else {
                    eprintln!("Missing value for --scenario");
                    print_usage();
                    return ExitCode::FAILURE;
                }
            }
            other => {
                if let Some(name) = other.strip_prefix("--scenario=") {
                    if let Some(sc) = Scenario::from_name(name) {
                        scenarios_to_run.push(sc);
                    } else {
                        eprintln!("Unknown scenario: '{name}'");
                        print_usage();
                        return ExitCode::FAILURE;
                    }
                } else {
                    eprintln!("Unknown argument: '{other}'");
                    print_usage();
                    return ExitCode::FAILURE;
                }
            }
        }
        i += 1;
    }

    if scenarios_to_run.is_empty() {
        print_usage();
        return ExitCode::FAILURE;
    }

    let sim_dir = std::env::temp_dir().join("SSDWriteGuard_Sim");
    // Clean up any leftovers from a previous hard crash before starting.
    cleanup_directory_with_retries(&sim_dir);
    let _cleanup_guard = SimDirGuard {
        dir: sim_dir.clone(),
    };

    let guard_running = is_ssdwriteguard_running();
    println!("SSDWriteGuard Live Bug Simulator");
    println!("  Temp Workspace : {}", sim_dir.display());
    println!("  Alert Log Path : {}", alert_log_path().display());
    if guard_running {
        println!("  SSDWriteGuard  : RUNNING (IPC cooldown reset available)");
    } else {
        println!("  SSDWriteGuard  : NOT DETECTED — start SSDWriteGuard.exe first for alert verification!");
    }
    if scenarios_to_run.contains(&Scenario::DailyLeak) {
        println!("  Reminder       : Launch SSDWriteGuard.exe with `--test-leak-multiplier 100` for 'daily-leak'.");
    }

    let mut outcomes = Vec::with_capacity(scenarios_to_run.len());
    for (idx, scenario) in scenarios_to_run.iter().copied().enumerate() {
        if STOP_REQUESTED.load(Ordering::SeqCst) {
            break;
        }
        let outcome = run_orchestrated_scenario(scenario, &sim_dir, guard_running);
        let was_aborted = outcome.status == OutcomeStatus::Aborted;
        outcomes.push(outcome);
        if was_aborted {
            break;
        }
        if idx + 1 < scenarios_to_run.len() {
            println!("  -> Cooling down 2s before next scenario...");
            if !sleep_interruptible(Duration::from_secs(2)) {
                break;
            }
        }
    }

    print_summary_checklist(&outcomes);

    let all_passed = !outcomes.is_empty()
        && outcomes.iter().all(|o| o.status == OutcomeStatus::Pass);
    if all_passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scenario_parsing_and_impersonation_names() {
        assert_eq!(Scenario::from_name("antigravity"), Some(Scenario::Antigravity));
        assert_eq!(Scenario::Antigravity.exe_name(), "language_server.exe");
        assert_eq!(Scenario::from_name("nvidia"), Some(Scenario::Nvidia));
        assert_eq!(Scenario::Nvidia.exe_name(), "NVDisplay.Container.exe");
        assert_eq!(Scenario::from_name("amd"), Some(Scenario::Amd));
        assert_eq!(Scenario::Amd.exe_name(), "AMDRSServ.exe");
        assert_eq!(
            Scenario::from_name("allowlist-control"),
            Some(Scenario::AllowlistControl)
        );
        assert_eq!(Scenario::AllowlistControl.exe_name(), "Steam.exe");
        assert_eq!(Scenario::from_name("daily-leak"), Some(Scenario::DailyLeak));
        assert_eq!(Scenario::DailyLeak.exe_name(), "RogueUpdater.exe");
    }

    #[test]
    fn write_through_file_writes_flushes_and_cleans_up() {
        let test_dir = std::env::temp_dir().join(format!(
            "SSDWriteGuard_Sim_UnitTest_{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&test_dir);
        let test_file = test_dir.join("wt_test.bin");
        let buf = build_patterned_buffer(64 * BYTES_PER_KB, 0x55);
        {
            let f = WriteThroughFile::create_always(&test_file).expect("CreateFileW write-through");
            f.write_all(&buf).expect("WriteFile");
            f.flush().expect("FlushFileBuffers");
        }
        assert_eq!(file_len(&test_file), (64 * BYTES_PER_KB) as u64);
        cleanup_directory_with_retries(&test_dir);
        assert!(!test_dir.exists());
    }

    #[test]
    fn scenario_evaluation_checks_expected_alerts() {
        let ag_log = "Trigger Reason : Sustained Write Spike (>= 25.0 MB/s for 30s)\n  #1 language_server.exe (PID 123)";
        assert_eq!(
            evaluate_scenario(Scenario::Antigravity, ag_log).status,
            OutcomeStatus::Pass
        );
        assert_eq!(
            evaluate_scenario(Scenario::Nvidia, ag_log).status,
            OutcomeStatus::Fail
        );
        assert_eq!(
            evaluate_scenario(Scenario::AllowlistControl, "").status,
            OutcomeStatus::Pass
        );
        assert_eq!(
            evaluate_scenario(Scenario::AllowlistControl, ag_log).status,
            OutcomeStatus::Fail
        );
        let leak_log = "Trigger Reason : Silent Daily Leak (RogueUpdater.exe PID 99 wrote 26.2 GB >= 25.0 GB in 24h)";
        assert_eq!(
            evaluate_scenario(Scenario::DailyLeak, leak_log).status,
            OutcomeStatus::Pass
        );
        assert_eq!(
            evaluate_scenario(Scenario::DailyLeak, ag_log).status,
            OutcomeStatus::Fail
        );
    }
}

