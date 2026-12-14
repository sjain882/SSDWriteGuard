use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::time::Instant;
use windows::Wdk::System::SystemInformation::{
    NtQuerySystemInformation, SystemProcessInformation,
};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, STATUS_INFO_LENGTH_MISMATCH, UNICODE_STRING,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetProcessIoCounters, IO_COUNTERS, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION;
use windows::core::PWSTR;

pub const BYTES_PER_MB: f64 = 1024.0 * 1024.0;
pub const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;
const WINDOW_MINUTES_24H: u64 = 24 * 60;
const INITIAL_NT_BUFFER_U64S: usize = 65_536; // 512 KiB, 8-byte aligned
const MAX_NT_BUFFER_U64S: usize = 4 * 1024 * 1024; // 32 MiB cap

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
    create_time: i64,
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

struct RawProcessIo {
    pid: u32,
    name: String,
    create_time: i64,
    write_transfer_bytes: u64,
}

pub struct ProcessMonitor {
    started_at: Instant,
    active: HashMap<u32, ActiveProcessState>,
    exited: Vec<ExitedProcessState>,
    nt_buffer: Vec<u64>,
    initialized: bool,
}

impl ProcessMonitor {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            active: HashMap::new(),
            exited: Vec::new(),
            nt_buffer: vec![0u64; INITIAL_NT_BUFFER_U64S],
            initialized: false,
        }
    }

    pub fn current_minute_index(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started_at).as_secs() / 60
    }

    /// Samples all running processes using `NtQuerySystemInformation(SystemProcessInformation)`
    /// (which sees SYSTEM/TrustedInstaller services like `TiWorker.exe`, `NVDisplay.Container.exe`,
    /// `AMDRSServ.exe`, and `System` without Administrator privileges), falling back to ToolHelp32
    /// + `GetProcessIoCounters` only if the kernel query unexpectedly fails.
    pub fn sample(&mut self, now: Instant, elapsed_secs: f64) -> Vec<ProcessWriteInfo> {
        let minute_index = self.current_minute_index(now);
        let safe_elapsed = elapsed_secs.max(0.1);

        let raw_entries = match self.query_all_processes_nt() {
            Ok(list) if !list.is_empty() => list,
            _ => query_accessible_processes_toolhelp(),
        };

        let mut seen_pids = HashSet::with_capacity(raw_entries.len());

        for entry in raw_entries {
            seen_pids.insert(entry.pid);
            self.update_process(entry, minute_index, safe_elapsed);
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

    fn query_all_processes_nt(&mut self) -> Result<Vec<RawProcessIo>, i32> {
        let mut return_len: u32 = 0;

        loop {
            let byte_len = (self.nt_buffer.len() * size_of::<u64>()) as u32;
            let status = unsafe {
                NtQuerySystemInformation(
                    SystemProcessInformation,
                    self.nt_buffer.as_mut_ptr() as *mut c_void,
                    byte_len,
                    &mut return_len,
                )
            };

            if status == STATUS_INFO_LENGTH_MISMATCH {
                let needed_bytes = (return_len as usize).max(byte_len as usize * 2) + 65_536;
                let needed_u64s = needed_bytes.div_ceil(size_of::<u64>());
                if needed_u64s > MAX_NT_BUFFER_U64S {
                    return Err(status.0);
                }
                self.nt_buffer.resize(needed_u64s, 0);
                continue;
            }

            if status.0 < 0 {
                return Err(status.0);
            }

            break;
        }

        let valid_bytes = (return_len as usize)
            .min(self.nt_buffer.len() * size_of::<u64>());
        let base_ptr = self.nt_buffer.as_ptr() as *const u8;
        let mut offset = 0usize;
        let mut results = Vec::with_capacity(256);

        while offset + size_of::<SYSTEM_PROCESS_INFORMATION>() <= valid_bytes {
            let info = unsafe { &*(base_ptr.add(offset) as *const SYSTEM_PROCESS_INFORMATION) };
            let pid = info.UniqueProcessId.0 as usize as u32;

            // Skip PID 0 (System Idle Process); keep PID 4 (System) and all services/apps.
            if pid > 0 {
                let name = if info.ImageName.Length == 0 && pid == 4 {
                    "System".to_string()
                } else {
                    unicode_string_to_string(&info.ImageName)
                };

                if !name.is_empty() {
                    // On x86_64 Windows `SYSTEM_PROCESS_INFORMATION`:
                    //   Reserved1[24..32] == CreateTime (LARGE_INTEGER, offset 0x20)
                    //   Reserved7[4]      == WriteTransferCount (LARGE_INTEGER, offset 0xF0)
                    let create_time = i64::from_le_bytes([
                        info.Reserved1[24],
                        info.Reserved1[25],
                        info.Reserved1[26],
                        info.Reserved1[27],
                        info.Reserved1[28],
                        info.Reserved1[29],
                        info.Reserved1[30],
                        info.Reserved1[31],
                    ]);
                    let write_transfer_bytes = info.Reserved7[4] as u64;

                    results.push(RawProcessIo {
                        pid,
                        name,
                        create_time,
                        write_transfer_bytes,
                    });
                }
            }

            if info.NextEntryOffset == 0 {
                break;
            }
            let next = offset.saturating_add(info.NextEntryOffset as usize);
            if next <= offset || next >= valid_bytes {
                break;
            }
            offset = next;
        }

        Ok(results)
    }

    fn update_process(&mut self, entry: RawProcessIo, minute_index: u64, elapsed_secs: f64) {
        let pid = entry.pid;
        let current_write_bytes = entry.write_transfer_bytes;

        // Detect PID reuse (creation time changed, exe name changed, or counter dropped).
        let pid_reused = self.active.get(&pid).is_some_and(|prev| {
            (entry.create_time != 0 && prev.create_time != 0 && prev.create_time != entry.create_time)
                || !prev.name.eq_ignore_ascii_case(&entry.name)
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
        } else {
            let full_path = resolve_process_path_non_admin(pid, &entry.name);
            let mut rolling_24h = RollingWindow24h::default();
            // On steady-state ticks (after initial baseline), if a newly spawned process
            // already wrote data before its first observation, credit its bytes so rapid
            // spawners are still caught.
            let live_mb_per_sec = if self.initialized && current_write_bytes > 0 {
                rolling_24h.add(minute_index, current_write_bytes);
                (current_write_bytes as f64 / elapsed_secs) / BYTES_PER_MB
            } else {
                0.0
            };

            self.active.insert(
                pid,
                ActiveProcessState {
                    name: entry.name,
                    full_path,
                    create_time: entry.create_time,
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

    #[cfg(test)]
    pub fn debug_query_nt_snapshot(&mut self) -> Result<Vec<(u32, String, u64)>, i32> {
        self.query_all_processes_nt().map(|list| {
            list.into_iter()
                .map(|r| (r.pid, r.name, r.write_transfer_bytes))
                .collect()
        })
    }
}

/// Fallback enumerator using ToolHelp32 + `OpenProcess` + `GetProcessIoCounters`.
fn query_accessible_processes_toolhelp() -> Vec<RawProcessIo> {
    let mut results = Vec::new();
    let snapshot_handle = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(h) if !h.is_invalid() => HandleGuard(h),
        _ => return results,
    };

    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    if unsafe { Process32FirstW(snapshot_handle.0, &mut entry) }.is_ok() {
        loop {
            let pid = entry.th32ProcessID;
            if pid > 0 {
                let exe_name = utf16_slice_to_string(&entry.szExeFile);
                if !exe_name.is_empty()
                    && let Ok(h) =
                        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
                    && !h.is_invalid()
                {
                    let guard = HandleGuard(h);
                    let mut io_counters = IO_COUNTERS::default();
                    if unsafe { GetProcessIoCounters(guard.0, &mut io_counters) }.is_ok() {
                        results.push(RawProcessIo {
                            pid,
                            name: exe_name,
                            create_time: 0,
                            write_transfer_bytes: io_counters.WriteTransferCount,
                        });
                    }
                }
            }

            if unsafe { Process32NextW(snapshot_handle.0, &mut entry) }.is_err() {
                break;
            }
        }
    }

    results
}

fn resolve_process_path_non_admin(pid: u32, exe_name: &str) -> String {
    if pid == 4 {
        return "<Windows Kernel / System>".to_string();
    }
    if let Ok(h) = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        && !h.is_invalid()
    {
        let guard = HandleGuard(h);
        if let Some(path) = query_full_process_path(guard.0) {
            return path;
        }
    }
    format!("<SYSTEM / Protected Service: {exe_name}>")
}

fn unicode_string_to_string(us: &UNICODE_STRING) -> String {
    if us.Length == 0 || us.Buffer.is_null() {
        return String::new();
    }
    let char_len = (us.Length as usize) / 2;
    let slice = unsafe { std::slice::from_raw_parts(us.Buffer.0, char_len) };
    String::from_utf16_lossy(slice)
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
