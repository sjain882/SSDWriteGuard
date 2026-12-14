use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FlushFileBuffers, WriteFile,
};
use windows::core::PCWSTR;

const BYTES_PER_MB: usize = 1024 * 1024;
const CHUNK_SIZE: usize = 1024 * 1024; // 1 MB write-through chunks

#[derive(Debug, Clone, Copy)]
pub struct LiveFireResult {
    pub bytes_written: u64,
    pub elapsed_secs: f64,
    pub avg_mb_per_sec: f64,
}

struct WriteThroughFile {
    handle: HANDLE,
}

impl WriteThroughFile {
    fn create_always(path: &Path) -> io::Result<Self> {
        let wide: Vec<u16> = path
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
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
        .map_err(|e| io::Error::other(format!("CreateFileW failed: {e}")))?;

        Ok(Self { handle })
    }

    fn write_all(&self, data: &[u8]) -> io::Result<()> {
        let mut offset = 0usize;
        while offset < data.len() {
            let mut written: u32 = 0;
            unsafe {
                WriteFile(
                    self.handle,
                    Some(&data[offset..]),
                    Some(&mut written),
                    None,
                )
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

struct DirCleanupGuard(PathBuf);

impl Drop for DirCleanupGuard {
    fn drop(&mut self) {
        cleanup_dir_retries(&self.0);
    }
}

fn cleanup_dir_retries(dir: &Path) {
    if !dir.exists() {
        return;
    }
    for _ in 0..10 {
        if fs::remove_dir_all(dir).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(80));
    }
}

fn build_patterned_chunk() -> Vec<u8> {
    let mut buf = vec![0u8; CHUNK_SIZE];
    for (i, b) in buf.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(37) ^ (i >> 7)) as u8) | 1;
    }
    buf
}

/// Performs a real physical SSD write burst using Win32 `CreateFileW(FILE_FLAG_WRITE_THROUGH)`
/// plus `FlushFileBuffers` into `%TEMP%\SSDWriteGuard_LiveFire\`, stopping early if either
/// `app_stop` or `early_stop` becomes `true`, and always deleting all temp files on exit.
pub fn run_write_burst(
    target_mbps: f64,
    max_duration: Duration,
    max_file_mb: usize,
    app_stop: &Arc<AtomicBool>,
    early_stop: Option<&Arc<AtomicBool>>,
) -> io::Result<LiveFireResult> {
    let dir = std::env::temp_dir().join(format!(
        "SSDWriteGuard_LiveFire_{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;
    let _cleanup = DirCleanupGuard(dir.clone());

    let file_path = dir.join("livefire_burst.tmp");
    let chunk = build_patterned_chunk();
    let max_file_bytes = (max_file_mb.max(16) * BYTES_PER_MB) as u64;

    let mut file = WriteThroughFile::create_always(&file_path)?;
    let mut file_bytes: u64 = 0;
    let mut total_bytes: u64 = 0;

    let start = Instant::now();
    let deadline = start + max_duration;

    while Instant::now() < deadline {
        if app_stop.load(Ordering::Relaxed)
            || early_stop.is_some_and(|flag| flag.load(Ordering::Acquire))
        {
            break;
        }

        if file_bytes >= max_file_bytes {
            file.flush()?;
            drop(file);
            file = WriteThroughFile::create_always(&file_path)?;
            file_bytes = 0;
        }

        file.write_all(&chunk)?;
        total_bytes += chunk.len() as u64;
        file_bytes += chunk.len() as u64;

        if file_bytes.is_multiple_of((4 * BYTES_PER_MB) as u64) {
            file.flush()?;
        }

        // Pace writes if target_mbps is finite and positive.
        if target_mbps.is_finite() && target_mbps > 0.0 {
            let desired_secs = total_bytes as f64 / (target_mbps * BYTES_PER_MB as f64);
            let actual_secs = start.elapsed().as_secs_f64();
            if desired_secs > actual_secs {
                let wait = Duration::from_secs_f64(desired_secs - actual_secs);
                let sleep_end = Instant::now() + wait;
                while Instant::now() < sleep_end {
                    if app_stop.load(Ordering::Relaxed)
                        || early_stop.is_some_and(|flag| flag.load(Ordering::Acquire))
                    {
                        break;
                    }
                    let rem = sleep_end.saturating_duration_since(Instant::now());
                    thread::sleep(rem.min(Duration::from_millis(25)));
                }
            }
        }
    }

    let _ = file.flush();
    drop(file);

    let elapsed_secs = start.elapsed().as_secs_f64().max(0.001);
    let avg_mb_per_sec = (total_bytes as f64 / BYTES_PER_MB as f64) / elapsed_secs;

    Ok(LiveFireResult {
        bytes_written: total_bytes,
        elapsed_secs,
        avg_mb_per_sec,
    })
}
