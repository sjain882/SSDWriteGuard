#![cfg_attr(not(test), windows_subsystem = "windows")]

mod alert;
mod config;
mod icons;
mod live_fire;
mod monitor;
mod pdh_monitor;
mod process_monitor;

use alert::{IncidentReport, dispatch_alert, open_in_notepad_plus_plus, show_info_box};
use config::{ConfigWatcher, alert_log_path, config_file_path};
use icons::{TrayStatusColor, build_status_icon};
use monitor::{MonitorSnapshot, SharedState, resolve_leak_multiplier, spawn_monitor_thread};
use pdh_monitor::DriveWriteRate;
use process_monitor::{BYTES_PER_GB, BYTES_PER_MB, ProcessWriteInfo};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::TrayIconBuilder;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostQuitMessage, PostThreadMessageW, TranslateMessage,
    WM_APP,
};

const WM_APP_TRAY_UPDATE: u32 = WM_APP + 1;
const WM_APP_MENU_EVENT: u32 = WM_APP + 2;

const MENU_ID_OPEN_LOG: &str = "open_alert_log";
const MENU_ID_STATUS_SNAPSHOT: &str = "quick_status_snapshot";
const MENU_ID_EDIT_CONFIG: &str = "edit_config";
const MENU_ID_TEST_ANTIGRAVITY: &str = "test_sim_antigravity";
const MENU_ID_TEST_NVIDIA: &str = "test_sim_nvidia";
const MENU_ID_TEST_AMD: &str = "test_sim_amd";
const MENU_ID_LIVEFIRE_QUICK: &str = "test_livefire_quick";
const MENU_ID_LIVEFIRE_SUSTAINED: &str = "test_livefire_sustained";
const MENU_ID_RESET_COOLDOWNS: &str = "reset_alert_cooldowns";
const MENU_ID_SNOOZE_1H: &str = "snooze_1h";
const MENU_ID_EXIT: &str = "exit";

const SNOOZE_DURATION: Duration = Duration::from_secs(60 * 60);

fn parse_cli_leak_multiplier() -> Option<f64> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--test-leak-multiplier" {
            if let Some(val) = args.next()
                && let Ok(n) = val.parse::<f64>()
                && n.is_finite()
                && n >= 1.0
            {
                return Some(n);
            }
        } else if let Some(rest) = arg.strip_prefix("--test-leak-multiplier=")
            && let Ok(n) = rest.parse::<f64>()
            && n.is_finite()
            && n >= 1.0
        {
            return Some(n);
        }
    }
    None
}

fn main() {
    let cli_leak_multiplier = parse_cli_leak_multiplier();

    // Ensure %LocalAppData%\SSDWriteGuard\config.json is initialized on first run.
    let initial_config = ConfigWatcher::load_or_create().current().clone();
    let effective_multiplier = resolve_leak_multiplier(cli_leak_multiplier, &initial_config);
    let shared = Arc::new(Mutex::new(SharedState::new(
        initial_config,
        effective_multiplier,
    )));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let cooldown_reset_flag = Arc::new(AtomicBool::new(false));
    let live_fire_triggered_flag = Arc::new(AtomicBool::new(false));
    let live_fire_in_progress = Arc::new(AtomicBool::new(false));
    let main_thread_id = unsafe { GetCurrentThreadId() };

    // Build right-click tray context menu.
    let menu = Menu::new();
    let mut last_poll_label = format_poll_menu_label(&shared.lock().unwrap().snapshot.active_config);
    let poll_info_item = MenuItem::new(&last_poll_label, false, None);
    let open_log_item =
        MenuItem::with_id(MENU_ID_OPEN_LOG, "Open Alert Log in Notepad++", true, None);
    let snapshot_item =
        MenuItem::with_id(MENU_ID_STATUS_SNAPSHOT, "Quick Status Snapshot", true, None);
    let edit_config_item = MenuItem::with_id(
        MENU_ID_EDIT_CONFIG,
        "Edit Config (config.json) in Notepad++",
        true,
        None,
    );

    // Build "Test Alerts" submenu clearly separating Synthetic (Dry-Run) vs Live-Fire (Real SSD Writes).
    let test_alerts_submenu = Submenu::new("Test Alerts", true);
    let synthetic_header = MenuItem::new("── Synthetic (Dry-Run — No Disk Writes) ──", false, None);
    let sim_antigravity_item = MenuItem::with_id(
        MENU_ID_TEST_ANTIGRAVITY,
        "Synthetic: Antigravity language_server.exe Loop",
        true,
        None,
    );
    let sim_nvidia_item = MenuItem::with_id(
        MENU_ID_TEST_NVIDIA,
        "Synthetic: NVIDIA NVDisplay.Container.exe Bug",
        true,
        None,
    );
    let sim_amd_item = MenuItem::with_id(
        MENU_ID_TEST_AMD,
        "Synthetic: AMD AMDRSServ.exe Telemetry Leak",
        true,
        None,
    );

    let livefire_header = MenuItem::new("── Live-Fire (Real Physical SSD Writes) ──", false, None);
    let livefire_quick_item = MenuItem::with_id(
        MENU_ID_LIVEFIRE_QUICK,
        "Live-Fire: Quick ~2s Crazy-Write Burst (Real PDH + I/O)",
        true,
        None,
    );
    let livefire_sustained_item = MenuItem::with_id(
        MENU_ID_LIVEFIRE_SUSTAINED,
        "Live-Fire: Full 35s Sustained Spike (Real Threshold)",
        true,
        None,
    );

    let reset_cooldowns_item = MenuItem::with_id(
        MENU_ID_RESET_COOLDOWNS,
        "Reset Alert Cooldowns",
        true,
        None,
    );
    let _ = test_alerts_submenu.append_items(&[
        &synthetic_header,
        &sim_antigravity_item,
        &sim_nvidia_item,
        &sim_amd_item,
        &PredefinedMenuItem::separator(),
        &livefire_header,
        &livefire_quick_item,
        &livefire_sustained_item,
        &PredefinedMenuItem::separator(),
        &reset_cooldowns_item,
    ]);

    let snooze_item = CheckMenuItem::with_id(
        MENU_ID_SNOOZE_1H,
        "Snooze Alerts for 1 Hour",
        true,
        false,
        None,
    );
    let exit_item = MenuItem::with_id(MENU_ID_EXIT, "Exit", true, None);

    let _ = menu.append_items(&[
        &poll_info_item,
        &PredefinedMenuItem::separator(),
        &open_log_item,
        &snapshot_item,
        &edit_config_item,
        &PredefinedMenuItem::separator(),
        &test_alerts_submenu,
        &PredefinedMenuItem::separator(),
        &snooze_item,
        &PredefinedMenuItem::separator(),
        &exit_item,
    ]);

    // Queue menu events and wake the Win32 message loop immediately.
    let menu_queue: Arc<Mutex<VecDeque<MenuEvent>>> = Arc::new(Mutex::new(VecDeque::new()));
    let menu_queue_for_handler = Arc::clone(&menu_queue);
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if let Ok(mut q) = menu_queue_for_handler.lock() {
            q.push_back(event);
        }
        unsafe {
            let _ = PostThreadMessageW(
                main_thread_id,
                WM_APP_MENU_EVENT,
                WPARAM(0),
                LPARAM(0),
            );
        }
    })));

    // Create initial system tray icon.
    let mut current_color = TrayStatusColor::Green;
    let initial_tooltip = "Live: 0.0 MB/s | 24h: 0.0 GB | Top: Idle";
    let tray_icon = match TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(initial_tooltip)
        .with_icon(build_status_icon(current_color))
        .build()
    {
        Ok(icon) => icon,
        Err(err) => {
            alert::show_topmost_error_box(
                "SSDWriteGuard — Startup Error".to_string(),
                format!("Failed to initialize system tray icon:\n{err}"),
            );
            return;
        }
    };

    // Start the dedicated 2-second background monitoring thread.
    let monitor_handle = spawn_monitor_thread(
        Arc::clone(&shared),
        Arc::clone(&stop_flag),
        Arc::clone(&cooldown_reset_flag),
        Arc::clone(&live_fire_triggered_flag),
        cli_leak_multiplier,
        main_thread_id,
        WM_APP_TRAY_UPDATE,
    );

    // Standard Win32 message loop on the main thread.
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }

        if msg.hwnd.0.is_null() {
            match msg.message {
                WM_APP_TRAY_UPDATE => {
                    let snapshot = shared.lock().unwrap().snapshot.clone();
                    let tooltip = format_tooltip(&snapshot);
                    let _ = tray_icon.set_tooltip(Some(tooltip));

                    if snapshot.status_color != current_color {
                        current_color = snapshot.status_color;
                        let _ = tray_icon.set_icon(Some(build_status_icon(current_color)));
                    }

                    let should_be_checked = snapshot.snoozed_remaining_mins.is_some();
                    if snooze_item.is_checked() != should_be_checked {
                        snooze_item.set_checked(should_be_checked);
                    }

                    let poll_label = format_poll_menu_label(&snapshot.active_config);
                    if poll_label != last_poll_label {
                        poll_info_item.set_text(&poll_label);
                        last_poll_label = poll_label;
                    }
                    continue;
                }
                WM_APP_MENU_EVENT => {
                    let events: Vec<MenuEvent> = {
                        let mut q = menu_queue.lock().unwrap();
                        q.drain(..).collect()
                    };

                    for event in events {
                        match event.id.as_ref() {
                            MENU_ID_OPEN_LOG => handle_open_alert_log(),
                            MENU_ID_STATUS_SNAPSHOT => {
                                let snapshot = shared.lock().unwrap().snapshot.clone();
                                show_quick_status_snapshot(&snapshot);
                            }
                            MENU_ID_EDIT_CONFIG => {
                                let _ = ConfigWatcher::load_or_create();
                                let cfg_path = config_file_path();
                                let _ = open_in_notepad_plus_plus(&cfg_path, None);
                            }
                            MENU_ID_TEST_ANTIGRAVITY => {
                                trigger_simulated_alert(build_sim_antigravity_report());
                            }
                            MENU_ID_TEST_NVIDIA => {
                                trigger_simulated_alert(build_sim_nvidia_report());
                            }
                            MENU_ID_TEST_AMD => {
                                trigger_simulated_alert(build_sim_amd_report());
                            }
                            MENU_ID_LIVEFIRE_QUICK => {
                                start_live_fire_test(
                                    true,
                                    &shared,
                                    &stop_flag,
                                    &cooldown_reset_flag,
                                    &live_fire_triggered_flag,
                                    &live_fire_in_progress,
                                );
                            }
                            MENU_ID_LIVEFIRE_SUSTAINED => {
                                start_live_fire_test(
                                    false,
                                    &shared,
                                    &stop_flag,
                                    &cooldown_reset_flag,
                                    &live_fire_triggered_flag,
                                    &live_fire_in_progress,
                                );
                            }
                            MENU_ID_RESET_COOLDOWNS => {
                                cooldown_reset_flag.store(true, Ordering::Release);
                                let snapshot = shared.lock().unwrap().snapshot.clone();
                                if snapshot.snoozed_remaining_mins.is_none() {
                                    let target_color = if snapshot.live_drive_mbps > 10.0 {
                                        TrayStatusColor::Amber
                                    } else {
                                        TrayStatusColor::Green
                                    };
                                    if target_color != current_color {
                                        current_color = target_color;
                                        let _ = tray_icon
                                            .set_icon(Some(build_status_icon(current_color)));
                                    }
                                }
                                show_info_box(
                                    "SSDWriteGuard — Cooldowns Reset".to_string(),
                                    "All per-trigger alert cooldown timers have been cleared.\n\n\
                                     Back-to-back live tests will trigger immediately."
                                        .to_string(),
                                );
                            }
                            MENU_ID_SNOOZE_1H => {
                                let now = Instant::now();
                                let now_snoozed = {
                                    let mut guard = shared.lock().unwrap();
                                    if guard.is_snoozed(now) {
                                        guard.snoozed_until = None;
                                        guard.snapshot.snoozed_remaining_mins = None;
                                        false
                                    } else {
                                        guard.snoozed_until = Some(now + SNOOZE_DURATION);
                                        guard.snapshot.snoozed_remaining_mins = Some(60);
                                        guard.snapshot.status_color = TrayStatusColor::Red;
                                        true
                                    }
                                };

                                snooze_item.set_checked(now_snoozed);
                                let snapshot = shared.lock().unwrap().snapshot.clone();
                                let target_color = if now_snoozed {
                                    TrayStatusColor::Red
                                } else if snapshot.live_drive_mbps > 10.0 {
                                    TrayStatusColor::Amber
                                } else {
                                    TrayStatusColor::Green
                                };
                                if target_color != current_color {
                                    current_color = target_color;
                                    let _ = tray_icon
                                        .set_icon(Some(build_status_icon(current_color)));
                                }
                                let _ = tray_icon.set_tooltip(Some(format_tooltip(&snapshot)));
                            }
                            MENU_ID_EXIT => {
                                stop_flag.store(true, Ordering::Relaxed);
                                unsafe { PostQuitMessage(0) };
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                _ => {}
            }
        }

        unsafe {
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    drop(tray_icon);
    let _ = monitor_handle.join();
}

fn trigger_simulated_alert(report: IncidentReport) {
    thread::spawn(move || {
        dispatch_alert(report);
    });
}

fn start_live_fire_test(
    quick_burst: bool,
    shared: &Arc<Mutex<SharedState>>,
    stop_flag: &Arc<AtomicBool>,
    cooldown_reset_flag: &Arc<AtomicBool>,
    live_fire_triggered_flag: &Arc<AtomicBool>,
    live_fire_in_progress: &Arc<AtomicBool>,
) {
    let now = Instant::now();
    let (is_snoozed, threshold_mbps, sustained_secs) = {
        let guard = shared.lock().unwrap();
        (
            guard.is_snoozed(now),
            guard.snapshot.active_config.sustained_mbps_threshold,
            guard.snapshot.active_config.sustained_seconds,
        )
    };

    if is_snoozed {
        show_info_box(
            "SSDWriteGuard — Live-Fire Test Blocked (Snoozed)".to_string(),
            "Alerts are currently snoozed.\n\n\
             Uncheck \"Snooze Alerts for 1 Hour\" in the tray menu before running a Live-Fire test."
                .to_string(),
        );
        return;
    }

    if live_fire_in_progress
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        show_info_box(
            "SSDWriteGuard — Live-Fire Test Already Running".to_string(),
            "A Live-Fire physical write test is already in progress.\n\
             Please wait for it to finish and clean up."
                .to_string(),
        );
        return;
    }

    // Clear cooldowns and reset the trigger sentinel before writing.
    cooldown_reset_flag.store(true, Ordering::Release);
    live_fire_triggered_flag.store(false, Ordering::Release);

    if quick_burst {
        let mut guard = shared.lock().unwrap();
        guard.live_fire_quick_until = Some(Instant::now() + Duration::from_secs(12));
    }

    let stop_clone = Arc::clone(stop_flag);
    let triggered_clone = Arc::clone(live_fire_triggered_flag);
    let running_clone = Arc::clone(live_fire_in_progress);
    let shared_clone = Arc::clone(shared);

    thread::spawn(move || {
        let result = if quick_burst {
            // Write hard (~3x threshold, min 90 MB/s) for up to 4.5s, stopping immediately
            // once the real 2s PDH + process monitor tick fires the alert (typically ~2s).
            let target_mbps = (threshold_mbps * 3.5).clamp(90.0, 250.0);
            live_fire::run_write_burst(
                target_mbps,
                Duration::from_millis(4500),
                256,
                &stop_clone,
                Some(&triggered_clone),
            )
        } else {
            // Full real-world sustained spike test: exceeds sustained_mbps_threshold for
            // sustained_seconds + 6s (e.g., 36s) with no shortcut, stopping once alerted.
            let target_mbps = (threshold_mbps * 1.5).max(38.0);
            let duration = Duration::from_secs(sustained_secs.saturating_add(8));
            live_fire::run_write_burst(
                target_mbps,
                duration,
                512,
                &stop_clone,
                Some(&triggered_clone),
            )
        };

        // Ensure quick-trigger arm is cleared once the burst finishes.
        if quick_burst
            && let Ok(mut guard) = shared_clone.lock()
        {
            guard.live_fire_quick_until = None;
        }
        running_clone.store(false, Ordering::Release);

        match result {
            Ok(res) => {
                if !stop_clone.load(Ordering::Relaxed)
                    && !triggered_clone.load(Ordering::Acquire)
                {
                    let mb_written = res.bytes_written as f64 / BYTES_PER_MB;
                    show_info_box(
                        "SSDWriteGuard — Live-Fire Test Did Not Trigger".to_string(),
                        format!(
                            "The Live-Fire write burst finished without crossing the alert threshold.\n\n\
                             Written   : {:.1} MB in {:.2}s (avg {:.1} MB/s)\n\
                             Threshold : >= {:.1} MB/s\n\n\
                             Check your config.json threshold, allowlist, or drive speed.",
                            mb_written, res.elapsed_secs, res.avg_mb_per_sec, threshold_mbps
                        ),
                    );
                }
            }
            Err(err) => {
                alert::show_topmost_error_box(
                    "SSDWriteGuard — Live-Fire Test Error".to_string(),
                    format!("Failed to write temporary live-fire file in %TEMP%:\n{err}"),
                );
            }
        }
    });
}

fn build_sim_antigravity_report() -> IncidentReport {
    let mbps = 42.5_f64;
    let gb_24h = (mbps * 32.0) / 1024.0;
    IncidentReport {
        trigger_reason:
            "[SIMULATED TEST] Sustained Write Spike (42.5 MB/s for 32s writing task-sim.log)"
                .to_string(),
        drives: vec![DriveWriteRate {
            name: "0 C:".to_string(),
            bytes_per_sec: mbps * BYTES_PER_MB,
            mb_per_sec: mbps,
        }],
        live_drive_mbps: mbps,
        avg_30s_mbps: 42.5,
        rolling_24h_gb: gb_24h,
        top_processes: vec![ProcessWriteInfo {
            pid: 9001,
            name: "language_server.exe".to_string(),
            full_path: r"C:\Users\Simulated\AppData\Local\Antigravity\language_server.exe (writing task-sim.log)".to_string(),
            live_mb_per_sec: mbps,
            rolling_24h_bytes: (gb_24h * BYTES_PER_GB) as u64,
            rolling_24h_gb: gb_24h,
            is_running: true,
        }],
        is_simulated_test: true,
    }
}

fn build_sim_nvidia_report() -> IncidentReport {
    let mbps = 68.0_f64;
    let gb_24h = (mbps * 35.0) / 1024.0;
    IncidentReport {
        trigger_reason:
            "[SIMULATED TEST] Sustained Write Spike (68.0 MB/s for 35s writing nvlog.nvlgstg)"
                .to_string(),
        drives: vec![DriveWriteRate {
            name: "0 C:".to_string(),
            bytes_per_sec: mbps * BYTES_PER_MB,
            mb_per_sec: mbps,
        }],
        live_drive_mbps: mbps,
        avg_30s_mbps: 68.0,
        rolling_24h_gb: gb_24h,
        top_processes: vec![ProcessWriteInfo {
            pid: 9002,
            name: "NVDisplay.Container.exe".to_string(),
            full_path: r"C:\Windows\System32\DriverStore\FileRepository\nv_dispi.inf\NVDisplay.Container.exe (writing nvlog.nvlgstg)".to_string(),
            live_mb_per_sec: mbps,
            rolling_24h_bytes: (gb_24h * BYTES_PER_GB) as u64,
            rolling_24h_gb: gb_24h,
            is_running: true,
        }],
        is_simulated_test: true,
    }
}

fn build_sim_amd_report() -> IncidentReport {
    let mbps = 1.8_f64;
    let gb_24h = 26.4_f64;
    IncidentReport {
        trigger_reason:
            "[SIMULATED TEST] Silent Daily Leak (AMDRSServ.exe PID 9003 wrote 26.40 GB >= 25.0 GB in 24h at 1.8 MB/s)"
                .to_string(),
        drives: vec![DriveWriteRate {
            name: "0 C:".to_string(),
            bytes_per_sec: mbps * BYTES_PER_MB,
            mb_per_sec: mbps,
        }],
        live_drive_mbps: mbps,
        avg_30s_mbps: 1.8,
        rolling_24h_gb: gb_24h,
        top_processes: vec![ProcessWriteInfo {
            pid: 9003,
            name: "AMDRSServ.exe".to_string(),
            full_path: r"C:\Program Files\AMD\CNext\CNext\AMDRSServ.exe".to_string(),
            live_mb_per_sec: mbps,
            rolling_24h_bytes: (gb_24h * BYTES_PER_GB) as u64,
            rolling_24h_gb: gb_24h,
            is_running: true,
        }],
        is_simulated_test: true,
    }
}

fn format_poll_menu_label(cfg: &config::Config) -> String {
    format!(
        "Poll: {}s  |  Alert: >= {:.0} MB/s ({}s)  |  24h: {:.0} GB/proc, {:.0} GB/drive (+{:.0} GB step)",
        cfg.poll_interval_secs,
        cfg.sustained_mbps_threshold,
        cfg.sustained_seconds,
        cfg.single_process_daily_gb_threshold,
        cfg.daily_gb_threshold,
        cfg.daily_leak_step_gb
    )
}

fn format_tooltip(snapshot: &MonitorSnapshot) -> String {
    let snooze_suffix = match snapshot.snoozed_remaining_mins {
        Some(mins) => format!(" [Snoozed {mins}m]"),
        None => String::new(),
    };

    // Windows NOTIFYICONDATAW szTip supports up to 127 characters (+ NUL).
    let prefix = format!(
        "Live: {:.1} MB/s | 24h: {:.1} GB | Top: ",
        snapshot.live_drive_mbps, snapshot.rolling_24h_gb
    );
    let max_proc_len = 127usize
        .saturating_sub(prefix.len())
        .saturating_sub(snooze_suffix.len())
        .max(8);

    let proc_name = truncate_chars(&snapshot.top_process_label, max_proc_len);
    format!("{prefix}{proc_name}{snooze_suffix}")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else if max_chars > 3 {
        let mut out: String = s.chars().take(max_chars - 3).collect();
        out.push_str("...");
        out
    } else {
        s.chars().take(max_chars).collect()
    }
}

fn handle_open_alert_log() {
    let log_path = alert_log_path();
    if log_path.exists() {
        let _ = open_in_notepad_plus_plus(&log_path, None);
    } else {
        show_info_box(
            "SSDWriteGuard — Alert Log".to_string(),
            format!(
                "No alerts have been recorded yet.\n\n\
                 SSDWriteGuard writes nothing to disk during normal monitoring.\n\
                 When an alert triggers, it will be logged to:\n{}",
                log_path.display()
            ),
        );
    }
}

fn show_quick_status_snapshot(snapshot: &MonitorSnapshot) {
    let mut text = String::with_capacity(768);
    text.push_str(&format!(
        "Live Physical Drive Write : {:.2} MB/s\n",
        snapshot.live_drive_mbps
    ));
    text.push_str(&format!(
        "30-Second Average         : {:.2} MB/s\n",
        snapshot.avg_30s_mbps
    ));
    text.push_str(&format!(
        "Rolling 24h Drive Writes  : {:.2} GB\n",
        snapshot.rolling_24h_gb
    ));

    if let Some(mins) = snapshot.snoozed_remaining_mins {
        text.push_str(&format!(
            "Alert Status              : SNOOZED ({mins} min remaining)\n"
        ));
    } else {
        text.push_str("Alert Status              : Active\n");
    }

    text.push_str(&format!(
        "Poll Delay                : every {}s\n",
        snapshot.active_config.poll_interval_secs
    ));
    text.push_str(&format!(
        "Sustained Spike Limit     : >= {:.1} MB/s for {}s (cooldown {}m)\n",
        snapshot.active_config.sustained_mbps_threshold,
        snapshot.active_config.sustained_seconds,
        snapshot.active_config.cooldown_minutes,
    ));
    text.push_str(&format!(
        "Daily Leak Limit (24h)    : >= {:.1} GB/proc or >= {:.1} GB/drive (re-alert +{:.1} GB)\n",
        snapshot.active_config.single_process_daily_gb_threshold,
        snapshot.active_config.daily_gb_threshold,
        snapshot.active_config.daily_leak_step_gb,
    ));

    if snapshot.effective_leak_multiplier > 1.0 {
        text.push_str(&format!(
            "Test Leak Multiplier      : {:.0}x (ACTIVE)\n",
            snapshot.effective_leak_multiplier
        ));
    }

    if let Some(code) = snapshot.pdh_error {
        text.push_str(&format!("PDH Counter Warning       : status 0x{code:08X}\n"));
    }

    if !snapshot.drives.is_empty() {
        text.push_str("\nPhysical Drives:\n");
        for drive in &snapshot.drives {
            text.push_str(&format!("  • {} : {:.2} MB/s\n", drive.name, drive.mb_per_sec));
        }
    }

    text.push_str("\nTop 5 Writing Processes Right Now:\n");
    if snapshot.top_processes.is_empty() {
        text.push_str("  (No active disk-writing processes recorded yet)\n");
    } else {
        for (idx, proc) in snapshot.top_processes.iter().take(5).enumerate() {
            let allow_tag = if snapshot.active_config.is_allowlisted(&proc.name) {
                " [allowlisted]"
            } else {
                ""
            };
            let exited_tag = if proc.is_running { "" } else { " [exited]" };
            text.push_str(&format!(
                "  #{}  {} (PID {}){}{} — Live: {:.2} MB/s | 24h: {:.2} GB\n",
                idx + 1,
                proc.name,
                proc.pid,
                allow_tag,
                exited_tag,
                proc.live_mb_per_sec,
                proc.rolling_24h_gb
            ));
        }
    }

    show_info_box("SSDWriteGuard — Quick Status Snapshot".to_string(), text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alert::append_incident_log;
    use crate::config::Config;
    use crate::pdh_monitor::PdhDiskMonitor;
    use crate::process_monitor::{ProcessMonitor, RollingWindow24h};

    #[test]
    fn config_defaults_and_allowlist() {
        let cfg = Config::default();
        assert_eq!(cfg.poll_interval_secs, 2);
        assert_eq!(cfg.sustained_mbps_threshold, 25.0);
        assert_eq!(cfg.sustained_seconds, 30);
        assert_eq!(cfg.single_process_daily_gb_threshold, 25.0);
        assert_eq!(cfg.daily_gb_threshold, 75.0);
        assert_eq!(cfg.daily_leak_step_gb, 10.0);
        assert_eq!(cfg.cooldown_minutes, 5);
        assert!(cfg.is_allowlisted("steam.exe"));
        assert!(cfg.is_allowlisted("STEAM.EXE"));
        assert!(cfg.is_allowlisted("qbittorrent.exe"));
        assert!(cfg.is_allowlisted("robocopy.exe"));
        assert!(cfg.is_allowlisted("TiWorker.exe"));
        assert!(cfg.is_allowlisted("TrustedInstaller.exe"));
        assert!(!cfg.is_allowlisted("language_server.exe"));
    }

    #[test]
    fn stepped_daily_leak_prevents_5min_alert_spam() {
        use crate::monitor::should_trigger_stepped;

        // Below threshold -> never fires.
        assert!(!should_trigger_stepped(24.9, 25.0, 10.0, None));
        // Crosses threshold first time -> fires.
        assert!(should_trigger_stepped(25.1, 25.0, 10.0, None));
        // 5 minutes later at 25.4 GB -> suppressed (needs +10 GB step).
        assert!(!should_trigger_stepped(25.4, 25.0, 10.0, Some(25.1)));
        assert!(!should_trigger_stepped(35.0, 25.0, 10.0, Some(25.1)));
        // Climbs +10 GB to 35.1 GB -> re-alerts!
        assert!(should_trigger_stepped(35.1, 25.0, 10.0, Some(25.1)));
    }

    #[test]
    fn rolling_24h_window_prunes_old_minutes() {
        let mut win = RollingWindow24h::default();
        win.add(0, 1_000);
        win.add(0, 500);
        win.add(10, 2_000);
        assert_eq!(win.total_bytes(), 3_500);

        win.add(1440, 100);
        assert_eq!(win.total_bytes(), 2_100);

        win.prune(1450);
        assert_eq!(win.total_bytes(), 100);
    }

    #[test]
    fn incident_log_appends_simulated_and_real_with_exact_start_line() {
        let temp_path = std::env::temp_dir().join(format!(
            "ssdwriteguard_test_{}.log",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&temp_path);

        let real_report = IncidentReport {
            trigger_reason: "Sustained Write Spike (>= 25.0 MB/s for 30s)".to_string(),
            drives: vec![DriveWriteRate {
                name: "0 C:".to_string(),
                bytes_per_sec: 42.0 * BYTES_PER_MB,
                mb_per_sec: 42.0,
            }],
            live_drive_mbps: 42.0,
            avg_30s_mbps: 35.5,
            rolling_24h_gb: 12.34,
            top_processes: vec![ProcessWriteInfo {
                pid: 1234,
                name: "test_writer.exe".to_string(),
                full_path: r"C:\Test\test_writer.exe".to_string(),
                live_mb_per_sec: 40.0,
                rolling_24h_bytes: 5 * 1024 * 1024 * 1024,
                rolling_24h_gb: 5.0,
                is_running: true,
            }],
            is_simulated_test: false,
        };

        let first_line = append_incident_log(&temp_path, &real_report).expect("append first");
        assert_eq!(first_line, 1);

        let sim_report = build_sim_antigravity_report();
        let second_line = append_incident_log(&temp_path, &sim_report).expect("append second");
        let content = std::fs::read_to_string(&temp_path).expect("read log");
        let lines: Vec<&str> = content.lines().collect();
        assert!(second_line > first_line);
        assert!(lines[second_line - 1].starts_with("========"));
        assert!(lines[second_line].contains("[SIMULATED TEST]"));

        let _ = std::fs::remove_file(&temp_path);
    }

    #[test]
    fn tooltip_respects_win32_127_char_limit() {
        let snapshot = MonitorSnapshot {
            live_drive_mbps: 123.4,
            rolling_24h_gb: 56.7,
            top_process_label: "a".repeat(200),
            snoozed_remaining_mins: Some(59),
            ..Default::default()
        };
        let tip = format_tooltip(&snapshot);
        assert!(tip.chars().count() <= 127);
        assert!(tip.starts_with("Live: 123.4 MB/s | 24h: 56.7 GB | Top: "));
    }

    #[test]
    fn live_pdh_and_process_monitors_sample_without_error() {
        let mut pdh = PdhDiskMonitor::new().expect("PDH monitor initializes");
        let mut pm = ProcessMonitor::new();
        let t0 = Instant::now();
        let _ = pm.sample(t0, 1.0);
        thread::sleep(Duration::from_millis(250));
        let pdh_sample = pdh.sample().expect("PDH sample succeeds");
        assert!(pdh_sample.total_mb_per_sec >= 0.0);
        assert!(
            !pdh_sample.drives.is_empty(),
            "expected at least one physical drive from PDH"
        );
        let procs = pm.sample(Instant::now(), 0.25);
        println!(
            "PDH OK: total={:.3} MB/s, drives={:?}, active_writers={}",
            pdh_sample.total_mb_per_sec,
            pdh_sample.drives.iter().map(|d| &d.name).collect::<Vec<_>>(),
            procs.len()
        );
    }

    #[test]
    fn real_world_live_fire_burst_triggers_pdh_and_process_io() {
        let mut pdh = PdhDiskMonitor::new().expect("PDH monitor initializes");
        let mut pm = ProcessMonitor::new();
        let my_pid = std::process::id();

        let t0 = Instant::now();
        let _ = pm.sample(t0, 2.0);

        let app_stop = Arc::new(AtomicBool::new(false));
        let early_stop = Arc::new(AtomicBool::new(false));
        let app_stop_bg = Arc::clone(&app_stop);
        let early_stop_bg = Arc::clone(&early_stop);

        // Launch a real 2.5s write-through burst (~100 MB/s) in the background.
        let writer = thread::spawn(move || {
            live_fire::run_write_burst(
                100.0,
                Duration::from_millis(3000),
                256,
                &app_stop_bg,
                Some(&early_stop_bg),
            )
            .expect("live-fire burst succeeds")
        });

        // Wait one real 2-second SSDWriteGuard sampling interval, then sample PDH + process I/O.
        thread::sleep(Duration::from_secs(2));
        let now = Instant::now();
        let elapsed = now.duration_since(t0).as_secs_f64();
        let pdh_sample = pdh.sample().expect("PDH sample succeeds");
        let mut procs = pm.sample(now, elapsed);
        procs.sort_by(|a, b| b.live_mb_per_sec.total_cmp(&a.live_mb_per_sec));

        // Signal early stop as soon as we sampled (mirroring real monitor trigger).
        early_stop.store(true, Ordering::Release);
        let burst_res = writer.join().expect("writer thread joins");

        let max_single = pdh_sample
            .drives
            .iter()
            .map(|d| d.mb_per_sec)
            .fold(0.0_f64, f64::max);
        let live_drive_mbps = pdh_sample.total_mb_per_sec.max(max_single);

        let self_proc = procs.iter().find(|p| p.pid == my_pid);
        println!(
            "LIVE-FIRE REAL-WORLD CHECK: wrote {:.1} MB in {:.2}s (writer {:.1} MB/s) | PDH measured {:.1} MB/s | #1 proc: {:?} | self proc: {:?}",
            burst_res.bytes_written as f64 / BYTES_PER_MB,
            burst_res.elapsed_secs,
            burst_res.avg_mb_per_sec,
            live_drive_mbps,
            procs.first().map(|p| (&p.name, p.pid, format!("{:.1} MB/s", p.live_mb_per_sec))),
            self_proc.map(|p| (&p.name, p.pid, format!("{:.1} MB/s", p.live_mb_per_sec), &p.full_path)),
        );

        assert!(
            live_drive_mbps >= 25.0,
            "Expected real PDH drive write >= 25 MB/s during live-fire burst, got {:.2} MB/s",
            live_drive_mbps
        );
        let me = self_proc.expect("ProcessMonitor detected our own PID writing");
        assert!(
            me.live_mb_per_sec >= 25.0,
            "Expected ProcessMonitor live rate >= 25 MB/s for self PID, got {:.2} MB/s",
            me.live_mb_per_sec
        );
        assert!(!me.full_path.is_empty());

        let expected_temp_dir = std::env::temp_dir().join(format!("SSDWriteGuard_LiveFire_{my_pid}"));
        assert!(
            !expected_temp_dir.exists(),
            "Temp live-fire directory should be cleaned up automatically"
        );
    }

    #[test]
    fn nt_query_sees_system_processes_and_matches_get_process_io_counters() {
        use windows::Win32::System::Threading::{
            GetCurrentProcess, GetProcessIoCounters, IO_COUNTERS,
        };

        let mut pm = ProcessMonitor::new();
        let snap = pm
            .debug_query_nt_snapshot()
            .expect("NtQuerySystemInformation succeeds without admin");

        let has_system_pid4 = snap.iter().any(|(pid, name, _)| *pid == 4 && name == "System");
        assert!(
            has_system_pid4,
            "Expected System (PID 4) to be visible via NtQuerySystemInformation"
        );

        let system_services: Vec<&str> = snap
            .iter()
            .filter(|(_, name, _)| {
                name.eq_ignore_ascii_case("svchost.exe")
                    || name.eq_ignore_ascii_case("TiWorker.exe")
                    || name.eq_ignore_ascii_case("TrustedInstaller.exe")
                    || name.eq_ignore_ascii_case("NVDisplay.Container.exe")
                    || name.eq_ignore_ascii_case("MsMpEng.exe")
            })
            .map(|(_, name, _)| name.as_str())
            .collect();
        assert!(
            !system_services.is_empty(),
            "Expected SYSTEM services (e.g. svchost.exe / NVDisplay.Container.exe) to be visible"
        );

        // Verify Reserved7[4] == WriteTransferCount against GetProcessIoCounters for our own PID.
        let my_pid = std::process::id();
        let mut io_before = IO_COUNTERS::default();
        unsafe { GetProcessIoCounters(GetCurrentProcess(), &mut io_before) }
            .expect("GetProcessIoCounters succeeds");

        let nt_self = snap
            .iter()
            .find(|(pid, _, _)| *pid == my_pid)
            .expect("Self PID present in NtQuerySystemInformation");

        // Compare within a small tolerance for stdout/test harness writes occurring between calls.
        let diff = nt_self.2.abs_diff(io_before.WriteTransferCount);
        println!(
            "NT QUERY VERIFIED: total_procs={}, system_services_seen={}, self_nt_bytes={}, self_io_bytes={}, diff={}",
            snap.len(),
            system_services.len(),
            nt_self.2,
            io_before.WriteTransferCount,
            diff
        );
        assert!(
            diff < 256 * 1024,
            "Expected NtQuerySystemInformation Reserved7[4] ({}) to match GetProcessIoCounters.WriteTransferCount ({})",
            nt_self.2,
            io_before.WriteTransferCount
        );
    }
}
