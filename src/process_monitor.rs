use std::collections::{HashMap, HashSet, VecDeque};
use std::mem::size_of;
use std::time::Instant;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetProcessIoCounters, IO_COUNTERS, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::core::PWSTR;

pub const BYTES_PER_MB: f64 = 1024.0 * 1024.0;
pub const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;
const WINDOW_MINUTES_24H: u64 = 24 * 60;

/// Memory-efficient rolling 24-hour byte accumulator backed by 1-minute buckets.
#[derive(Debug, Clone, Default)]
pub struct RollingWindow24h {
    buckets: VecDeque<(u64, u64)>,
    total_bytes: u64,
}

impl RollingWindow24h {
    pub fn add(&mut self, minute_index: u64, bytes: u64) {
        self.prune(minute_index);
        if bytes == 0 {
            return;
        }
        if let Some((last_min, last_bytes)) = self.buckets.back_mut()
            && *last_min == minute_index
        {
            *last_bytes = last_bytes.saturating_add(bytes);
        } else {
            self.buckets.push_back((minute_index, bytes));
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
    }

    pub fn prune(&mut self, current_minute: u64) {
        let cutoff = current_minute.saturating_sub(WINDOW_MINUTES_24H - 1);
        while let Some(&(min_idx, bytes)) = self.buckets.front() {
            if min_idx < cutoff {
                self.buckets.pop_front();
                self.total_bytes = self.total_bytes.saturating_sub(bytes);
            } else {
                break;
            }
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn total_gb(&self) -> f64 {
        self.total_bytes as f64 / BYTES_PER_GB
    }
}

#[derive(Debug, Clone)]
pub struct ProcessWriteInfo {
    pub pid: u32,
    pub name: String,
    pub full_path: String,
    pub live_mb_per_sec: f64,
    pub rolling_24h_bytes: u64,
    pub rolling_24h_gb: f64,
    pub is_running: bool,
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct ActiveProcessState {
    name: String,
    full_path: String,
    last_write_bytes: u64,
    live_mb_per_sec: f64,
    rolling_24h: RollingWindow24h,
}

struct ExitedProcessState {
    pid: u32,
    name: String,
    full_path: String,
    rolling_24h: RollingWindow24h,
}

pub struct ProcessMonitor {
    started_at: Instant,
    active: HashMap<u32, ActiveProcessState>,
    exited: Vec<ExitedProcessState>,
    initialized: bool,
}

impl ProcessMonitor {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            active: HashMap::new(),
            exited: Vec::new(),
            initialized: false,
        }
    }

    pub fn current_minute_index(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started_at).as_secs() / 60
    }

    /// Samples all accessible running processes via ToolHelp32 + `GetProcessIoCounters`.
    /// Returns a list of tracked processes with live MB/s and rolling 24h GB written.
    pub fn sample(&mut self, now: Instant, elapsed_secs: f64) -> Vec<ProcessWriteInfo> {
        let minute_index = self.current_minute_index(now);
        let safe_elapsed = elapsed_secs.max(0.1);
        let mut seen_pids = HashSet::new();

        let snapshot_handle = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
            Ok(h) if !h.is_invalid() => HandleGuard(h),
            _ => return self.build_snapshot(minute_index),
        };

        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };

        let has_first = unsafe { Process32FirstW(snapshot_handle.0, &mut entry) }.is_ok();
        if has_first {
            loop {
                let pid = entry.th32ProcessID;
                if pid > 0 {
                    let exe_name = utf16_slice_to_string(&entry.szExeFile);
                    if !exe_name.is_empty() {
                        seen_pids.insert(pid);
                        self.update_process(pid, exe_name, minute_index, safe_elapsed);
                    }
                }

                if unsafe { Process32NextW(snapshot_handle.0, &mut entry) }.is_err() {
                    break;
                }
            }
        }

        // Move vanished PIDs to `exited` if they wrote data within the last 24h.
        let missing_pids: Vec<u32> = self
            .active
            .keys()
            .copied()
            .filter(|pid| !seen_pids.contains(pid))
            .collect();

        for pid in missing_pids {
            if let Some(mut state) = self.active.remove(&pid) {
                state.rolling_24h.prune(minute_index);
                if state.rolling_24h.total_bytes() > 0 {
                    self.exited.push(ExitedProcessState {
                        pid,
                        name: state.name,
                        full_path: state.full_path,
                        rolling_24h: state.rolling_24h,
                    });
                }
            }
        }

        // Prune aged-out exited processes.
        self.exited.retain_mut(|ex| {
            ex.rolling_24h.prune(minute_index);
            ex.rolling_24h.total_bytes() > 0
        });

        self.initialized = true;
        self.build_snapshot(minute_index)
    }

    fn update_process(
        &mut self,
        pid: u32,
        exe_name: String,
        minute_index: u64,
        elapsed_secs: f64,
    ) {
        let proc_handle =
            match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
                Ok(h) if !h.is_invalid() => HandleGuard(h),
                _ => return,
            };

        let mut io_counters = IO_COUNTERS::default();
        if unsafe { GetProcessIoCounters(proc_handle.0, &mut io_counters) }.is_err() {
            return;
        }
        let current_write_bytes = io_counters.WriteTransferCount;

        // Detect PID reuse (exe name changed or cumulative counter dropped).
        let pid_reused = self.active.get(&pid).is_some_and(|prev| {
            !prev.name.eq_ignore_ascii_case(&exe_name)
                || current_write_bytes < prev.last_write_bytes
        });

        if pid_reused
            && let Some(mut old_state) = self.active.remove(&pid)
        {
            old_state.rolling_24h.prune(minute_index);
            if old_state.rolling_24h.total_bytes() > 0 {
                self.exited.push(ExitedProcessState {
                    pid,
                    name: old_state.name,
                    full_path: old_state.full_path,
                    rolling_24h: old_state.rolling_24h,
                });
            }
        }

        if let Some(state) = self.active.get_mut(&pid) {
            let delta_bytes = current_write_bytes.saturating_sub(state.last_write_bytes);
            state.last_write_bytes = current_write_bytes;
            state.live_mb_per_sec = (delta_bytes as f64 / elapsed_secs) / BYTES_PER_MB;
            state.rolling_24h.add(minute_index, delta_bytes);
            if state.full_path.is_empty() {
                state.full_path = query_full_process_path(proc_handle.0)
                    .unwrap_or_else(|| exe_name.clone());
            }
        } else {
            let full_path =
                query_full_process_path(proc_handle.0).unwrap_or_else(|| exe_name.clone());
            let mut rolling_24h = RollingWindow24h::default();
            // On steady-state ticks (after initial baseline), if a brand-new short-lived process
            // already wrote data before its first observation, credit its bytes to the 24h window
            // and current tick rate so rapid spawners are still caught.
            let live_mb_per_sec = if self.initialized && current_write_bytes > 0 {
                rolling_24h.add(minute_index, current_write_bytes);
                (current_write_bytes as f64 / elapsed_secs) / BYTES_PER_MB
            } else {
                0.0
            };

            self.active.insert(
                pid,
                ActiveProcessState {
                    name: exe_name,
                    full_path,
                    last_write_bytes: current_write_bytes,
                    live_mb_per_sec,
                    rolling_24h,
                },
            );
        }
    }

    fn build_snapshot(&mut self, minute_index: u64) -> Vec<ProcessWriteInfo> {
        let mut results = Vec::with_capacity(self.active.len() + self.exited.len());

        for (&pid, state) in &mut self.active {
            state.rolling_24h.prune(minute_index);
            let rolling_bytes = state.rolling_24h.total_bytes();
            if state.live_mb_per_sec > 0.0 || rolling_bytes > 0 {
                results.push(ProcessWriteInfo {
                    pid,
                    name: state.name.clone(),
                    full_path: state.full_path.clone(),
                    live_mb_per_sec: state.live_mb_per_sec,
                    rolling_24h_bytes: rolling_bytes,
                    rolling_24h_gb: state.rolling_24h.total_gb(),
                    is_running: true,
                });
            }
        }

        for ex in &mut self.exited {
            ex.rolling_24h.prune(minute_index);
            let rolling_bytes = ex.rolling_24h.total_bytes();
            if rolling_bytes > 0 {
                results.push(ProcessWriteInfo {
                    pid: ex.pid,
                    name: ex.name.clone(),
                    full_path: ex.full_path.clone(),
                    live_mb_per_sec: 0.0,
                    rolling_24h_bytes: rolling_bytes,
                    rolling_24h_gb: ex.rolling_24h.total_gb(),
                    is_running: false,
                });
            }
        }

        results
    }
}

fn utf16_slice_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn query_full_process_path(handle: HANDLE) -> Option<String> {
    let mut buffer = vec![0u16; 1024];
    let mut len = buffer.len() as u32;
    let res = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
    };
    if res.is_ok() && len > 0 {
        Some(String::from_utf16_lossy(&buffer[..len as usize]))
    } else {
        None
    }
}
