use crate::alert::{IncidentReport, dispatch_alert};
use crate::config::{Config, ConfigWatcher};
use crate::icons::TrayStatusColor;
use crate::pdh_monitor::{DriveWriteRate, PdhDiskMonitor};
use crate::process_monitor::{ProcessMonitor, ProcessWriteInfo, RollingWindow24h};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW;
use windows::core::w;

const AVG_WINDOW_SECS: u64 = 30;
const AMBER_THRESHOLD_MBPS: f64 = 10.0;

#[derive(Debug, Clone)]
pub struct MonitorSnapshot {
    pub live_drive_mbps: f64,
    pub avg_30s_mbps: f64,
    pub rolling_24h_gb: f64,
    pub drives: Vec<DriveWriteRate>,
    pub top_processes: Vec<ProcessWriteInfo>,
    pub top_process_label: String,
    pub status_color: TrayStatusColor,
    pub snoozed_remaining_mins: Option<u64>,
    pub active_config: Config,
    pub effective_leak_multiplier: f64,
    pub pdh_error: Option<u32>,
}

impl Default for MonitorSnapshot {
    fn default() -> Self {
        Self {
            live_drive_mbps: 0.0,
            avg_30s_mbps: 0.0,
            rolling_24h_gb: 0.0,
            drives: Vec::new(),
            top_processes: Vec::new(),
            top_process_label: "Idle".to_string(),
            status_color: TrayStatusColor::Green,
            snoozed_remaining_mins: None,
            active_config: Config::default(),
            effective_leak_multiplier: 1.0,
            pdh_error: None,
        }
    }
}

pub struct SharedState {
    pub snapshot: MonitorSnapshot,
    pub snoozed_until: Option<Instant>,
    /// When set to a future Instant, a single real PDH sample >= threshold fires immediately
    /// (used by the quick ~2s Live-Fire tray test so real PDH + process detection can be verified
    /// without waiting 30 seconds).
    pub live_fire_quick_until: Option<Instant>,
}

impl SharedState {
    pub fn new(initial_config: Config, effective_leak_multiplier: f64) -> Self {
        Self {
            snapshot: MonitorSnapshot {
                active_config: initial_config,
                effective_leak_multiplier,
                ..Default::default()
            },
            snoozed_until: None,
            live_fire_quick_until: None,
        }
    }

    pub fn is_snoozed(&self, now: Instant) -> bool {
        self.snoozed_until.is_some_and(|until| now < until)
    }

    pub fn snooze_remaining_mins(&self, now: Instant) -> Option<u64> {
        self.snoozed_until.and_then(|until| {
            if now < until {
                let secs = until.duration_since(now).as_secs();
                Some(secs.div_ceil(60).max(1))
            } else {
                None
            }
        })
    }
}

struct EventGuard(HANDLE);

impl Drop for EventGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn create_named_auto_reset_event(name: windows::core::PCWSTR) -> Option<EventGuard> {
    match unsafe { CreateEventW(None, false, false, name) } {
        Ok(h) if !h.is_invalid() => Some(EventGuard(h)),
        _ => None,
    }
}

fn poll_event_signaled(event: &Option<EventGuard>) -> bool {
    match event {
        Some(ev) => unsafe { WaitForSingleObject(ev.0, 0) == WAIT_OBJECT_0 },
        None => false,
    }
}

pub fn should_trigger_stepped(
    current_gb: f64,
    threshold_gb: f64,
    step_gb: f64,
    last_alert_gb: Option<f64>,
) -> bool {
    if current_gb < threshold_gb {
        return false;
    }
    match last_alert_gb {
        None => true,
        Some(prev) => current_gb >= prev + step_gb.max(1.0),
    }
}

pub fn resolve_leak_multiplier(cli_override: Option<f64>, cfg: &Config) -> f64 {
    if let Some(m) = cli_override
        && m.is_finite()
        && m >= 1.0
    {
        return m;
    }
    if let Ok(raw) = std::env::var("SSDWRITEGUARD_TEST_LEAK_MULTIPLIER")
        && let Ok(m) = raw.trim().parse::<f64>()
        && m.is_finite()
        && m >= 1.0
    {
        return m;
    }
    if let Some(m) = cfg.test_leak_multiplier
        && m.is_finite()
        && m >= 1.0
    {
        return m;
    }
    1.0
}

pub fn spawn_monitor_thread(
    shared: Arc<Mutex<SharedState>>,
    stop_flag: Arc<AtomicBool>,
    cooldown_reset_flag: Arc<AtomicBool>,
    live_fire_triggered_flag: Arc<AtomicBool>,
    cli_leak_multiplier: Option<f64>,
    main_thread_id: u32,
    tray_update_msg: u32,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut config_watcher = ConfigWatcher::load_or_create();
        let mut pdh = PdhDiskMonitor::new();
        let mut proc_monitor = ProcessMonitor::new();
        let mut drive_rolling_24h = RollingWindow24h::default();
        let mut recent_drive_samples: VecDeque<(Instant, f64)> = VecDeque::new();

        // Named Win32 events allow `ssd_bug_sim` to detect a running SSDWriteGuard instance
        // and reset cooldowns (and synthetic 24h test windows when multiplier > 1x) cleanly.
        let ipc_reset_cooldowns =
            create_named_auto_reset_event(w!("Local\\SSDWriteGuard_ResetCooldowns"));
        let ipc_reset_test_window =
            create_named_auto_reset_event(w!("Local\\SSDWriteGuard_ResetTestWindow"));

        // Prime initial process baseline so the very first tick has accurate deltas.
        let mut last_tick = Instant::now();
        let mut poll_interval =
            Duration::from_secs(config_watcher.current().poll_interval_secs.max(1));
        let _ = proc_monitor.sample(last_tick, poll_interval.as_secs_f64());

        let mut sustained_start: Option<Instant> = None;
        let mut last_sustained_alert: Option<Instant> = None;
        let mut last_daily_alert: Option<Instant> = None;
        let mut last_any_alert: Option<Instant> = None;
        let mut last_daily_drive_alert_gb: Option<f64> = None;
        let mut last_daily_proc_alert_gb: HashMap<String, f64> = HashMap::new();

        while !stop_flag.load(Ordering::Relaxed) {
            // Sleep in short slices so Exit terminates promptly without waiting a full poll interval.
            let sleep_deadline = Instant::now() + poll_interval;
            while Instant::now() < sleep_deadline {
                if stop_flag.load(Ordering::Relaxed) {
                    return;
                }
                let remaining = sleep_deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(Duration::from_millis(100)));
            }

            let now = Instant::now();
            let elapsed_secs = now.duration_since(last_tick).as_secs_f64().clamp(0.2, 60.0);
            last_tick = now;

            // Reload config.json if modified on disk.
            config_watcher.reload_if_changed();
            let cfg = config_watcher.current().clone();
            poll_interval = Duration::from_secs(cfg.poll_interval_secs.max(1));
            let leak_multiplier = resolve_leak_multiplier(cli_leak_multiplier, &cfg);

            // Handle manual tray cooldown reset or external `ssd_bug_sim` cooldown reset signal.
            let reset_cooldowns = cooldown_reset_flag.swap(false, Ordering::AcqRel)
                || poll_event_signaled(&ipc_reset_cooldowns);
            if reset_cooldowns {
                last_sustained_alert = None;
                last_daily_alert = None;
                last_any_alert = None;
                last_daily_drive_alert_gb = None;
                last_daily_proc_alert_gb.clear();
                sustained_start = None;
            }

            // In test-multiplier mode, allow `ssd_bug_sim` to clear prior synthetic 24h totals
            // between consecutive test scenarios so earlier spikes do not bleed into later tests.
            if poll_event_signaled(&ipc_reset_test_window) && leak_multiplier > 1.0 {
                drive_rolling_24h = RollingWindow24h::default();
                proc_monitor = ProcessMonitor::new();
                let _ = proc_monitor.sample(now, poll_interval.as_secs_f64());
                recent_drive_samples.clear();
                last_daily_drive_alert_gb = None;
                last_daily_proc_alert_gb.clear();
                sustained_start = None;
            }

            // Retry PDH initialization if it failed previously.
            if pdh.is_err() {
                pdh = PdhDiskMonitor::new();
            }

            let (pdh_sample, pdh_error) = match pdh.as_mut() {
                Ok(mon) => match mon.sample() {
                    Ok(s) => (s, None),
                    Err(code) => (Default::default(), Some(code)),
                },
                Err(code) => (Default::default(), Some(*code)),
            };

            let minute_index = proc_monitor.current_minute_index(now);
            let interval_drive_bytes =
                (pdh_sample.total_bytes_per_sec * elapsed_secs).round().max(0.0) as u64;
            drive_rolling_24h.add(minute_index, interval_drive_bytes);
            let drive_24h_gb = drive_rolling_24h.total_gb() * leak_multiplier;

            // Effective live drive throughput: max of _Total and busiest individual physical drive.
            let max_single_drive_mbps = pdh_sample
                .drives
                .iter()
                .map(|d| d.mb_per_sec)
                .fold(0.0_f64, f64::max);
            let live_drive_mbps = pdh_sample.total_mb_per_sec.max(max_single_drive_mbps);

            // Track rolling 30-second average MB/s.
            recent_drive_samples.push_back((now, live_drive_mbps));
            while let Some(&(ts, _)) = recent_drive_samples.front() {
                if now.duration_since(ts).as_secs() > AVG_WINDOW_SECS {
                    recent_drive_samples.pop_front();
                } else {
                    break;
                }
            }
            let avg_30s_mbps = if recent_drive_samples.is_empty() {
                live_drive_mbps
            } else {
                let sum: f64 = recent_drive_samples.iter().map(|&(_, v)| v).sum();
                sum / recent_drive_samples.len() as f64
            };

            // Sample per-process I/O counters and apply leak multiplier to 24h totals when active.
            let mut processes = proc_monitor.sample(now, elapsed_secs);
            if leak_multiplier > 1.0 {
                for proc in &mut processes {
                    proc.rolling_24h_gb *= leak_multiplier;
                    proc.rolling_24h_bytes =
                        ((proc.rolling_24h_bytes as f64) * leak_multiplier).min(u64::MAX as f64)
                            as u64;
                }
            }

            // Sort by live MB/s descending (tie-break by 24h GB descending) for live monitoring & spikes.
            processes.sort_by(|a, b| {
                b.live_mb_per_sec
                    .total_cmp(&a.live_mb_per_sec)
                    .then_with(|| b.rolling_24h_bytes.cmp(&a.rolling_24h_bytes))
                    .then_with(|| a.pid.cmp(&b.pid))
            });

            // Unaccounted-write guard: if physical drive throughput is high (>= 10 MB/s) and
            // far exceeds all visible processes combined (e.g., kernel pagefile/dirty-page flush
            // or storage filter driver I/O), insert an explicit `<System / Kernel / Unattributed>`
            // entry so a low-rate user app (~1 MB/s) is never misblamed as the #1 culprit.
            let sum_proc_live_mbps: f64 = processes.iter().map(|p| p.live_mb_per_sec).sum();
            let top_proc_live_mbps = processes
                .first()
                .map(|p| p.live_mb_per_sec)
                .unwrap_or(0.0);
            let unaccounted_mbps = (live_drive_mbps - sum_proc_live_mbps).max(0.0);
            if live_drive_mbps >= AMBER_THRESHOLD_MBPS
                && unaccounted_mbps > 5.0
                && unaccounted_mbps > top_proc_live_mbps
            {
                processes.insert(
                    0,
                    ProcessWriteInfo {
                        pid: 4,
                        name: "<System / Kernel / Unattributed>".to_string(),
                        full_path: "<Windows Kernel / Pagefile / Unattributed Physical Drive I/O>"
                            .to_string(),
                        live_mb_per_sec: unaccounted_mbps,
                        rolling_24h_bytes: 0,
                        rolling_24h_gb: 0.0,
                        is_running: true,
                    },
                );
            }

            let top_live_process = processes.first().cloned();
            let top_live_is_allowlisted = top_live_process
                .as_ref()
                .is_some_and(|p| cfg.is_allowlisted(&p.name));

            // Check snooze state (and clear expired snooze / expired quick live-fire arm).
            let (is_snoozed, snoozed_remaining_mins, quick_live_fire_armed) = {
                let mut guard = shared.lock().unwrap();
                if let Some(until) = guard.snoozed_until
                    && now >= until
                {
                    guard.snoozed_until = None;
                }
                if let Some(until) = guard.live_fire_quick_until
                    && now >= until
                {
                    guard.live_fire_quick_until = None;
                }
                (
                    guard.is_snoozed(now),
                    guard.snooze_remaining_mins(now),
                    guard.live_fire_quick_until.is_some(),
                )
            };

            let cooldown = Duration::from_secs(cfg.cooldown_minutes.saturating_mul(60));

            // --- Trigger 1: Sustained Write Spike (or Quick Live-Fire real-hardware trigger) ---
            let mut alert_to_fire: Option<IncidentReport> = None;

            if live_drive_mbps >= cfg.sustained_mbps_threshold && !top_live_is_allowlisted {
                if quick_live_fire_armed && !is_snoozed {
                    // Quick Live-Fire mode: real PDH >= threshold + real process I/O attribution,
                    // triggering on the first qualifying 2s sample instead of waiting 30s.
                    {
                        let mut guard = shared.lock().unwrap();
                        guard.live_fire_quick_until = None;
                    }
                    live_fire_triggered_flag.store(true, Ordering::Release);
                    let top5: Vec<ProcessWriteInfo> =
                        processes.iter().take(5).cloned().collect();
                    alert_to_fire = Some(IncidentReport {
                        trigger_reason: format!(
                            "[LIVE-FIRE TEST] Real Physical Write Spike ({:.1} MB/s >= {:.1} MB/s threshold)",
                            live_drive_mbps, cfg.sustained_mbps_threshold
                        ),
                        drives: pdh_sample.drives.clone(),
                        live_drive_mbps,
                        avg_30s_mbps,
                        rolling_24h_gb: drive_24h_gb,
                        top_processes: top5,
                        is_simulated_test: false,
                    });
                    last_sustained_alert = Some(now);
                    last_any_alert = Some(now);
                    sustained_start = None;
                } else {
                    let start = *sustained_start.get_or_insert(now);
                    let sustained_elapsed = now.duration_since(start).as_secs();
                    if sustained_elapsed >= cfg.sustained_seconds {
                        let cooldown_ok = last_sustained_alert
                            .is_none_or(|prev| now.duration_since(prev) >= cooldown);
                        if !is_snoozed && cooldown_ok {
                            live_fire_triggered_flag.store(true, Ordering::Release);
                            let top5: Vec<ProcessWriteInfo> =
                                processes.iter().take(5).cloned().collect();
                            alert_to_fire = Some(IncidentReport {
                                trigger_reason: format!(
                                    "Sustained Write Spike (>= {:.1} MB/s for {}s)",
                                    cfg.sustained_mbps_threshold, cfg.sustained_seconds
                                ),
                                drives: pdh_sample.drives.clone(),
                                live_drive_mbps,
                                avg_30s_mbps,
                                rolling_24h_gb: drive_24h_gb,
                                top_processes: top5,
                                is_simulated_test: false,
                            });
                            last_sustained_alert = Some(now);
                            last_any_alert = Some(now);
                            sustained_start = None;
                        }
                    }
                }
            } else {
                sustained_start = None;
            }

            // --- Trigger 2: Silent Daily Leak (Split Per-Process vs Total Drive + Step Gating) ---
            // Hold off only while an active non-allowlisted >= threshold spike is counting up
            // toward Trigger 1, so high-speed spikes trigger Sustained Write Spike cleanly even
            // when `--test-leak-multiplier` is enabled.
            if alert_to_fire.is_none() && sustained_start.is_none() {
                let allowlisted_24h_gb: f64 = processes
                    .iter()
                    .filter(|p| cfg.is_allowlisted(&p.name))
                    .map(|p| p.rolling_24h_gb)
                    .sum();
                let non_allowlisted_drive_24h_gb = (drive_24h_gb - allowlisted_24h_gb).max(0.0);

                // Reset drive high-water mark if 24h rolling total drops back below threshold.
                if non_allowlisted_drive_24h_gb < cfg.daily_gb_threshold {
                    last_daily_drive_alert_gb = None;
                }

                // Clear per-process high-water marks once a process drops below threshold.
                last_daily_proc_alert_gb.retain(|name_lc, _| {
                    processes
                        .iter()
                        .filter(|p| p.name.to_ascii_lowercase() == *name_lc)
                        .map(|p| p.rolling_24h_gb)
                        .fold(0.0_f64, f64::max)
                        >= cfg.single_process_daily_gb_threshold
                });

                let single_proc_offender = processes
                    .iter()
                    .filter(|p| !cfg.is_allowlisted(&p.name))
                    .filter(|p| {
                        let key = p.name.to_ascii_lowercase();
                        let prev_gb = last_daily_proc_alert_gb.get(&key).copied();
                        should_trigger_stepped(
                            p.rolling_24h_gb,
                            cfg.single_process_daily_gb_threshold,
                            cfg.daily_leak_step_gb,
                            prev_gb,
                        )
                    })
                    .max_by(|a, b| a.rolling_24h_bytes.cmp(&b.rolling_24h_bytes));

                let total_drive_exceeded = should_trigger_stepped(
                    non_allowlisted_drive_24h_gb,
                    cfg.daily_gb_threshold,
                    cfg.daily_leak_step_gb,
                    last_daily_drive_alert_gb,
                );

                if single_proc_offender.is_some() || total_drive_exceeded {
                    let cooldown_ok = last_daily_alert
                        .is_none_or(|prev| now.duration_since(prev) >= cooldown);
                    if !is_snoozed && cooldown_ok {
                        // Sort by rolling 24h GB written descending so the leaking process is #1.
                        let mut by_24h = processes.clone();
                        by_24h.sort_by(|a, b| {
                            b.rolling_24h_bytes
                                .cmp(&a.rolling_24h_bytes)
                                .then_with(|| b.live_mb_per_sec.total_cmp(&a.live_mb_per_sec))
                        });

                        let mult_note = if leak_multiplier > 1.0 {
                            format!(" [test-leak-multiplier: {leak_multiplier:.0}x]")
                        } else {
                            String::new()
                        };

                        let reason = if let Some(offender) = single_proc_offender {
                            last_daily_proc_alert_gb.insert(
                                offender.name.to_ascii_lowercase(),
                                offender.rolling_24h_gb,
                            );
                            format!(
                                "Silent Daily Leak ({} PID {} wrote {:.2} GB >= {:.1} GB/proc in 24h){mult_note}",
                                offender.name,
                                offender.pid,
                                offender.rolling_24h_gb,
                                cfg.single_process_daily_gb_threshold
                            )
                        } else {
                            last_daily_drive_alert_gb = Some(non_allowlisted_drive_24h_gb);
                            format!(
                                "Silent Daily Leak (Physical drive non-allowlisted writes {:.2} GB >= {:.1} GB/drive in 24h){mult_note}",
                                non_allowlisted_drive_24h_gb, cfg.daily_gb_threshold
                            )
                        };

                        alert_to_fire = Some(IncidentReport {
                            trigger_reason: reason,
                            drives: pdh_sample.drives.clone(),
                            live_drive_mbps,
                            avg_30s_mbps,
                            rolling_24h_gb: drive_24h_gb,
                            top_processes: by_24h.into_iter().take(5).collect(),
                            is_simulated_test: false,
                        });
                        last_daily_alert = Some(now);
                        last_any_alert = Some(now);
                    }
                }
            }

            if let Some(report) = alert_to_fire {
                dispatch_alert(report);
            }

            // Compute tray icon color:
            // Red = alert triggered (within cooldown window) or snoozed
            // Amber = live write rate > 10 MB/s
            // Green = normal
            let alert_active = last_any_alert
                .is_some_and(|prev| now.duration_since(prev) < cooldown);
            let status_color = if is_snoozed || alert_active {
                TrayStatusColor::Red
            } else if live_drive_mbps > AMBER_THRESHOLD_MBPS {
                TrayStatusColor::Amber
            } else {
                TrayStatusColor::Green
            };

            let top_process_label = match &top_live_process {
                Some(p) if p.live_mb_per_sec >= 0.05 || p.rolling_24h_bytes > 0 => p.name.clone(),
                _ => "Idle".to_string(),
            };

            let snapshot = MonitorSnapshot {
                live_drive_mbps,
                avg_30s_mbps,
                rolling_24h_gb: drive_24h_gb,
                drives: pdh_sample.drives,
                top_processes: processes.into_iter().take(5).collect(),
                top_process_label,
                status_color,
                snoozed_remaining_mins,
                active_config: cfg,
                effective_leak_multiplier: leak_multiplier,
                pdh_error,
            };

            {
                let mut guard = shared.lock().unwrap();
                guard.snapshot = snapshot;
            }

            unsafe {
                let _ = PostThreadMessageW(
                    main_thread_id,
                    tray_update_msg,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    })
}
