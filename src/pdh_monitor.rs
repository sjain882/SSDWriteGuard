use std::mem::size_of;
use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
    PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery,
    PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::core::{PCWSTR, w};

pub const BYTES_PER_MB: f64 = 1024.0 * 1024.0;

#[derive(Debug, Clone)]
pub struct DriveWriteRate {
    pub name: String,
    pub bytes_per_sec: f64,
    pub mb_per_sec: f64,
}

#[derive(Debug, Clone, Default)]
pub struct PdhSample {
    pub total_bytes_per_sec: f64,
    pub total_mb_per_sec: f64,
    pub drives: Vec<DriveWriteRate>,
}

pub struct PdhDiskMonitor {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

// PDH handles are exclusively owned by the monitor thread after creation.
unsafe impl Send for PdhDiskMonitor {}

impl PdhDiskMonitor {
    pub fn new() -> Result<Self, u32> {
        let mut query = PDH_HQUERY::default();
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        if status != 0 {
            return Err(status);
        }

        let mut counter = PDH_HCOUNTER::default();
        let status = unsafe {
            PdhAddEnglishCounterW(
                query,
                w!("\\PhysicalDisk(*)\\Disk Write Bytes/sec"),
                0,
                &mut counter,
            )
        };
        if status != 0 {
            unsafe {
                let _ = PdhCloseQuery(query);
            }
            return Err(status);
        }

        // Prime the rate counter with an initial baseline collection.
        let _ = unsafe { PdhCollectQueryData(query) };

        Ok(Self { query, counter })
    }

    pub fn sample(&mut self) -> Result<PdhSample, u32> {
        let status = unsafe { PdhCollectQueryData(self.query) };
        if status != 0 {
            return Err(status);
        }

        let mut buffer_size: u32 = 0;
        let mut item_count: u32 = 0;

        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut buffer_size,
                &mut item_count,
                None,
            )
        };

        if status != PDH_MORE_DATA && status != 0 {
            return Err(status);
        }

        if buffer_size == 0 {
            return Ok(PdhSample::default());
        }

        // Allocate with proper alignment for PDH_FMT_COUNTERVALUE_ITEM_W (the tail holds UTF-16 strings).
        let item_size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        let capacity_items = (buffer_size as usize).div_ceil(item_size).max(1);
        let mut buffer = vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); capacity_items];
        buffer_size = (capacity_items * item_size) as u32;

        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut buffer_size,
                &mut item_count,
                Some(buffer.as_mut_ptr()),
            )
        };

        if status != 0 {
            return Err(status);
        }

        let mut total_bytes_per_sec: Option<f64> = None;
        let mut drives = Vec::new();

        for item in buffer.iter().take(item_count as usize) {
            let cstatus = item.FmtValue.CStatus;
            if cstatus != PDH_CSTATUS_VALID_DATA && cstatus != PDH_CSTATUS_NEW_DATA {
                continue;
            }

            let name = unsafe { item.szName.to_string().unwrap_or_default() };
            if name.is_empty() {
                continue;
            }

            let raw = unsafe { item.FmtValue.Anonymous.doubleValue };
            let bytes_per_sec = if raw.is_finite() && raw > 0.0 { raw } else { 0.0 };

            if name.eq_ignore_ascii_case("_Total") {
                total_bytes_per_sec = Some(bytes_per_sec);
            } else {
                drives.push(DriveWriteRate {
                    name,
                    bytes_per_sec,
                    mb_per_sec: bytes_per_sec / BYTES_PER_MB,
                });
            }
        }

        drives.sort_by(|a, b| {
            b.bytes_per_sec
                .total_cmp(&a.bytes_per_sec)
                .then_with(|| a.name.cmp(&b.name))
        });

        let total_bps = total_bytes_per_sec
            .unwrap_or_else(|| drives.iter().map(|d| d.bytes_per_sec).sum());

        Ok(PdhSample {
            total_bytes_per_sec: total_bps,
            total_mb_per_sec: total_bps / BYTES_PER_MB,
            drives,
        })
    }
}

impl Drop for PdhDiskMonitor {
    fn drop(&mut self) {
        if !self.query.is_invalid() {
            unsafe {
                let _ = PdhCloseQuery(self.query);
            }
        }
    }
}
