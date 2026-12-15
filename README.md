# SSDWriteGuard

A lightweight (~650 KB), native Windows 11 system tray utility written in Rust that monitors physical SSD write throughput and per-process write rates—catching runaway background disk-thrashing bugs (IDE language-server log rewrite loops, NVIDIA `NVDisplay.Container.exe` log storms, AMD `AMDRSServ.exe` telemetry leaks, etc.) before they burn through your drive's TBW.

**No Administrator privileges required** and **zero disk writes during normal monitoring**.

---

## Features

- **Physical Drive Monitoring (Windows PDH):** Polls `\PhysicalDisk(*)\Disk Write Bytes/sec` every 2 seconds to track live write throughput (MB/s) per physical drive and `_Total`, plus cumulative rolling 24-hour GB written.
- **Per-Process I/O Attribution (Zero Admin Required):** Uses `NtQuerySystemInformation(SystemProcessInformation)` (with `ToolHelp32` + `GetProcessIoCounters` fallback) plus `QueryFullProcessImageNameW` to track live MB/s and rolling 24-hour GB written for **all** processes—including `SYSTEM` and `TrustedInstaller` services (`TiWorker.exe`, `NVDisplay.Container.exe`, `AMDRSServ.exe`, `System`, `MsMpEng.exe`)—without Administrator privileges, plus an unaccounted-write guard so kernel/pagefile writes never misblame low-rate user apps.
- **Two Independent Alert Triggers:**
  1. **Sustained Write Spike:** Physical drive write throughput stays `>= 25 MB/s` for `30` consecutive seconds while the #1 writing process is not on the allowlist.
  2. **Silent Daily Leak:** Any single non-allowlisted process exceeds `25 GB` (`single_process_daily_gb_threshold`) or total non-allowlisted physical drive writes exceed `75 GB` (`daily_gb_threshold`) within a rolling 24-hour window, even if instantaneous write speed stays below 25 MB/s. Re-alerts are step-gated (`+10 GB` by default) so crossing a daily threshold doesn't repeat every 5 minutes.
- **Impossible-to-Miss Alerts:**
  1. Plays an audible alarm (`MessageBeep(MB_ICONHAND)` + `Beep(880, 300)` twice).
  2. Appends a structured incident report (timestamp, trigger, affected drives, live MB/s, 30s average, rolling 24h GB, and Top 5 writing processes with full paths) to `%LocalAppData%\SSDWriteGuard\alerts.log`.
  3. Automatically opens `alerts.log` in **Notepad++** jumped directly to the new alert block (`-n<lineNumber>`), falling back to `notepad.exe` only if Notepad++ is absent.
  4. Displays a non-blocking, topmost Win32 error dialog (`MB_TOPMOST | MB_SETFOREGROUND`).
- **Native System Tray UI:**
  - Dynamic 16×16 status icon: **Green** (normal), **Amber** (`> 10 MB/s`), **Red** (alert active or snoozed).
  - Live tooltip updated every 2 seconds: `Live: X.X MB/s | 24h: XX.X GB | Top: <process.exe>`.
  - Right-click menu:
    - **Open Alert Log in Notepad++**
    - **Quick Status Snapshot**
    - **Edit Config (`config.json`) in Notepad++** (hot-reloads automatically when saved)
    - **Test Alerts** submenu clearly separated into:
      - **Synthetic (Dry-Run — No Disk Writes)**: 3 instant simulated alerts (`[SIMULATED TEST]`)
      - **Live-Fire (Real Physical SSD Writes)**: **Quick ~2s Crazy-Write Burst** (triggers real PDH + `GetProcessIoCounters` detection immediately) and **Full 35s Sustained Spike** (exercises the full 30s timer with no shortcut)
      - **Reset Alert Cooldowns**
    - **Snooze Alerts for 1 Hour**
    - **Exit**

---

## Building from Source

### Prerequisites
- Windows 10/11 (x86_64)
- Rust toolchain (`x86_64-pc-windows-msvc`) + Visual Studio Build Tools (C++ workload)

### Compile Release Binaries
```powershell
cargo build --release
```

This builds two standalone executables:
- `target\release\SSDWriteGuard.exe` — the native GUI system tray utility
- `target\release\ssd_bug_sim.exe` — companion live disk-write simulator for end-to-end alert testing

---

## Add SSDWriteGuard to Windows Startup

### Option 1: PowerShell Script (Recommended)

Run the included script from the repository root to create a Startup shortcut in `%AppData%\Microsoft\Windows\Start Menu\Programs\Startup\SSDWriteGuard.lnk`:

```powershell
# If you already ran `cargo build --release`:
.\scripts\install-startup.ps1 -StartNow

# Or build and install to Startup in one step:
.\scripts\install-startup.ps1 -Build -StartNow
```

To remove it from Windows Startup later:

```powershell
.\scripts\uninstall-startup.ps1 -StopRunning
```

> **Note:** If PowerShell blocks script execution due to execution policy, run with `-ExecutionPolicy Bypass`:
> ```powershell
> powershell -ExecutionPolicy Bypass -File .\scripts\install-startup.ps1 -StartNow
> ```

### Option 2: Manual One-Liner (PowerShell)

```powershell
$startupDir = [Environment]::GetFolderPath('Startup')
$shortcutPath = Join-Path $startupDir 'SSDWriteGuard.lnk'
$targetExe = (Resolve-Path '.\target\release\SSDWriteGuard.exe').Path

$wsh = New-Object -ComObject WScript.Shell
$shortcut = $wsh.CreateShortcut($shortcutPath)
$shortcut.TargetPath = $targetExe
$shortcut.WorkingDirectory = Split-Path -Parent $targetExe
$shortcut.Description = 'SSDWriteGuard - Physical Drive & Per-Process Write Monitor'
$shortcut.Save()
```

### Option 3: Manual GUI Steps (`shell:startup`)

1. Press **`Win + R`**, type `shell:startup`, and press **Enter** to open your user Startup folder.
2. Locate `target\release\SSDWriteGuard.exe` in File Explorer.
3. Right-click `SSDWriteGuard.exe` → **Show more options** → **Create shortcut**.
4. Move the created shortcut into the `Startup` folder.

---

## Configuration

On first launch, SSDWriteGuard automatically creates `%LocalAppData%\SSDWriteGuard\config.json`:

```json
{
  "poll_interval_secs": 2,
  "sustained_mbps_threshold": 25.0,
  "sustained_seconds": 30,
  "single_process_daily_gb_threshold": 25.0,
  "daily_gb_threshold": 75.0,
  "daily_leak_step_gb": 10.0,
  "cooldown_minutes": 5,
  "allowlist": [
    "Steam.exe",
    "qbittorrent.exe",
    "robocopy.exe",
    "TiWorker.exe",
    "TrustedInstaller.exe"
  ]
}
```

Edit it anytime via **Tray Icon → Edit Config (`config.json`) in Notepad++**. Changes are hot-reloaded automatically on the next 2-second tick whenever the file's modified timestamp changes.

---

## Testing & Verification

### 1. Tray Menu Tests: Synthetic (Dry-Run) vs. Live-Fire (Real SSD Writes)
Right-click the tray icon → **Test Alerts**:

- **Synthetic (Dry-Run — No Disk Writes):**
  - **Synthetic: Antigravity `language_server.exe` Loop**
  - **Synthetic: NVIDIA `NVDisplay.Container.exe` Bug**
  - **Synthetic: AMD `AMDRSServ.exe` Telemetry Leak**
  - *Zero disk writes (except appending to `alerts.log`). Tagged `[SIMULATED TEST]` in both the log and popup while exercising the exact same sound, logging, Notepad++ `-n<line>`, and topmost dialog pipeline.*
- **Live-Fire (Real Physical SSD Writes):**
  - **Live-Fire: Quick ~2s Crazy-Write Burst (Real PDH + I/O)** — writes a brief high-speed burst (`FILE_FLAG_WRITE_THROUGH` + `FlushFileBuffers` into `%TEMP%\SSDWriteGuard_LiveFire_<pid>\`) and arms a one-shot quick trigger so your **real** Windows PDH disk counters and `GetProcessIoCounters` attribution fire on the very first qualifying 2-second sample (stops immediately once triggered and deletes the temp file). Tagged `[LIVE-FIRE TEST]` in `alerts.log`.
  - **Live-Fire: Full 35s Sustained Spike (Real Threshold)** — sustains real physical disk writes above your threshold for the full `sustained_seconds` window (no shortcut) to verify real-world sustained spike detection end-to-end.
- **Reset Alert Cooldowns** — clears all active cooldown timers immediately for back-to-back testing.

### 2. Live End-to-End Simulator (`ssd_bug_sim.exe`)
`ssd_bug_sim.exe` writes real physical bytes to `%TEMP%\SSDWriteGuard_Sim\` using Win32 `CreateFileW(FILE_FLAG_WRITE_THROUGH)` + `FlushFileBuffers` under impersonated process names and cleans up all temporary files on completion or `Ctrl+C`.

1. Launch `SSDWriteGuard.exe` with `--test-leak-multiplier 100` (scales 24h accumulation 100× so scenario 5 can verify the 25 GB Silent Daily Leak alert using only ~270 MB of physical writes):
   ```powershell
   Start-Process .\target\release\SSDWriteGuard.exe -ArgumentList '--test-leak-multiplier', '100'
   ```
2. Run all 5 scenarios (or a single scenario via `--scenario <name>`):
   ```powershell
   .\target\release\ssd_bug_sim.exe --all
   ```

| Scenario | Impersonated Process | Pattern | Expected Result |
| --- | --- | --- | --- |
| `antigravity` | `language_server.exe` | Truncate/rewrite 32 MB `task-sim.log` every 1s for 38s (~32 MB/s) | **Sustained Write Spike** alert |
| `nvidia` | `NVDisplay.Container.exe` | Append 256 KB chunks to `nvlog.nvlgstg` at ~45 MB/s for 36s | **Sustained Write Spike** alert |
| `amd` | `AMDRSServ.exe` | Rotate/rewrite 10 telemetry `.etl`/`.log` files at ~35 MB/s for 36s | **Sustained Write Spike** alert |
| `allowlist-control` | `Steam.exe` | Write at ~45 MB/s for 36s | Amber tray icon, **zero alert** |
| `daily-leak` | `RogueUpdater.exe` | Write at ~8 MB/s for 34s (~272 MB → 26.6 GB at 100×) | **Silent Daily Leak** alert only |

---

## License

MIT
