use crate::config::alert_log_path;
use crate::pdh_monitor::DriveWriteRate;
use crate::process_monitor::ProcessWriteInfo;
use chrono::Local;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;
use windows::Win32::System::Diagnostics::Debug::{Beep, MessageBeep};
use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONERROR, MB_ICONHAND, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MB_TOPMOST,
    MESSAGEBOX_STYLE, MessageBoxW,
};
use windows::core::PCWSTR;

pub struct IncidentReport {
    pub trigger_reason: String,
    pub drives: Vec<DriveWriteRate>,
    pub live_drive_mbps: f64,
    pub avg_30s_mbps: f64,
    pub rolling_24h_gb: f64,
    pub top_processes: Vec<ProcessWriteInfo>,
    pub is_simulated_test: bool,
}

/// Executes all four alert actions: audible alert, incident log append, Notepad++ launch, and topmost error dialog.
pub fn dispatch_alert(report: IncidentReport) {
    // 1. Play audible alert on a worker thread so it never stalls monitoring or UI.
    play_audible_alert_async();

    // 2. Append incident block to %LocalAppData%\SSDWriteGuard\alerts.log and record exact starting line.
    let log_path = alert_log_path();
    let start_line = append_incident_log(&log_path, &report).unwrap_or(1);

    // 3. Auto-open the log in Notepad++ jumping directly to the newly appended alert block.
    let opened_in_npp = open_in_notepad_plus_plus(&log_path, Some(start_line));

    // 4. Show topmost, non-blocking Win32 error dialog.
    let offender_summary = match report.top_processes.first() {
        Some(proc) => format!(
            "{} (PID {}) — Live: {:.2} MB/s | 24h: {:.2} GB",
            proc.name, proc.pid, proc.live_mb_per_sec, proc.rolling_24h_gb
        ),
        None => "System / Protected Process (PID unavailable)".to_string(),
    };

    let editor_note = if opened_in_npp {
        format!(
            "The detailed report has been appended and opened in Notepad++ (line {start_line}):\n{}",
            log_path.display()
        )
    } else {
        format!(
            "The detailed report has been appended and opened in Notepad:\n{}",
            log_path.display()
        )
    };

    let (dialog_title, dialog_header) = if report.is_simulated_test {
        (
            "SSDWriteGuard — [SIMULATED TEST] High SSD Write Alert".to_string(),
            "[SIMULATED TEST] Synthetic dry-run alert (no real hardware fault):",
        )
    } else {
        (
            "SSDWriteGuard — High SSD Write Alert".to_string(),
            "SSDWriteGuard detected excessive SSD write activity!",
        )
    };

    let dialog_body = format!(
        "{}\n\n\
         Trigger: {}\n\
         Live Drive Write: {:.2} MB/s (30s Avg: {:.2} MB/s)\n\
         Rolling 24h Drive Writes: {:.2} GB\n\
         #1 Writing Process: {}\n\n\
         {}",
        dialog_header,
        report.trigger_reason,
        report.live_drive_mbps,
        report.avg_30s_mbps,
        report.rolling_24h_gb,
        offender_summary,
        editor_note
    );

    show_topmost_error_box(dialog_title, dialog_body);
}

pub fn play_audible_alert_async() {
    thread::spawn(|| {
        for i in 0..2 {
            unsafe {
                let _ = MessageBeep(MB_ICONHAND);
                let _ = Beep(880, 300);
            }
            if i == 0 {
                thread::sleep(Duration::from_millis(120));
            }
        }
    });
}

/// Appends an incident report block to `log_path` and returns the 1-based starting line number.
pub fn append_incident_log(log_path: &Path, report: &IncidentReport) -> io::Result<usize> {
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let existing_lines = count_existing_lines(log_path);
    let start_line = existing_lines + 1;

    let timestamp = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();

    let drives_summary = if report.drives.is_empty() {
        format!("_Total ({:.2} MB/s)", report.live_drive_mbps)
    } else {
        report
            .drives
            .iter()
            .map(|d| format!("{} ({:.2} MB/s)", d.name, d.mb_per_sec))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut block = String::with_capacity(1024);
    block.push_str("================================================================================\n");
    if report.is_simulated_test {
        block.push_str(&format!(
            "[{timestamp}] [SIMULATED TEST] SSDWriteGuard INCIDENT REPORT\n"
        ));
    } else {
        block.push_str(&format!("[{timestamp}] SSDWriteGuard INCIDENT REPORT\n"));
    }
    block.push_str(&format!("Trigger Reason    : {}\n", report.trigger_reason));
    block.push_str(&format!("Affected Drive(s) : {drives_summary}\n"));
    block.push_str(&format!(
        "Live Drive Write  : {:.2} MB/s\n",
        report.live_drive_mbps
    ));
    block.push_str(&format!(
        "30-Second Average : {:.2} MB/s\n",
        report.avg_30s_mbps
    ));
    block.push_str(&format!(
        "Rolling 24h Total : {:.2} GB\n",
        report.rolling_24h_gb
    ));
    block.push_str("--------------------------------------------------------------------------------\n");
    block.push_str("Top 5 Writing Processes:\n");

    if report.top_processes.is_empty() {
        block.push_str("  (No accessible user-mode process I/O counters available — possibly kernel/System)\n");
    } else {
        for (idx, proc) in report.top_processes.iter().take(5).enumerate() {
            let status_tag = if proc.is_running { "" } else { " [exited]" };
            block.push_str(&format!(
                "  #{}  {} (PID {}){} | Live: {:.2} MB/s | 24h: {:.2} GB\n",
                idx + 1,
                proc.name,
                proc.pid,
                status_tag,
                proc.live_mb_per_sec,
                proc.rolling_24h_gb
            ));
            block.push_str(&format!("      Path: {}\n", proc.full_path));
        }
    }

    block.push_str("================================================================================\n\n");

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    file.write_all(block.as_bytes())?;
    file.flush()?;

    Ok(start_line)
}

fn count_existing_lines(path: &Path) -> usize {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return 0,
    };
    BufReader::new(file).lines().count()
}

pub fn find_notepad_plus_plus() -> Option<PathBuf> {
    let candidates = [
        PathBuf::from(r"C:\Program Files\Notepad++\notepad++.exe"),
        PathBuf::from(r"C:\Program Files (x86)\Notepad++\notepad++.exe"),
    ];
    for candidate in candidates {
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("notepad++.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Opens `file_path` in Notepad++ (jumping to `line` via `-n<line>` if provided),
/// falling back to `notepad.exe` only if Notepad++ is absent.
/// Returns `true` if Notepad++ was launched.
pub fn open_in_notepad_plus_plus(file_path: &Path, line: Option<usize>) -> bool {
    if let Some(npp_path) = find_notepad_plus_plus() {
        let mut cmd = Command::new(&npp_path);
        if let Some(line_num) = line {
            cmd.arg(format!("-n{line_num}"));
        }
        cmd.arg(file_path);
        if cmd.spawn().is_ok() {
            return true;
        }
    }

    let _ = Command::new("notepad.exe").arg(file_path).spawn();
    false
}

pub fn show_topmost_error_box(title: String, body: String) {
    show_message_box_async(
        title,
        body,
        MB_OK | MB_ICONERROR | MB_TOPMOST | MB_SETFOREGROUND,
    );
}

pub fn show_info_box(title: String, body: String) {
    show_message_box_async(
        title,
        body,
        MB_OK | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND,
    );
}

fn show_message_box_async(title: String, body: String, style: MESSAGEBOX_STYLE) {
    thread::spawn(move || {
        let wide_title = to_wide_null(&title);
        let wide_body = to_wide_null(&body);
        unsafe {
            let _ = MessageBoxW(
                None,
                PCWSTR(wide_body.as_ptr()),
                PCWSTR(wide_title.as_ptr()),
                style,
            );
        }
    });
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
