//! The user's time zone, for showing message times.
//!
//! CONTRACT: `local_secs(unix_secs)` is the same moment as seconds since 1970 on the
//! wall clock here, with daylight saving as it was then. UTC where the OS can't tell.

/// Dates outside 1970–9999 (a peer can claim any) are pulled into it.
const MAX_UNIX_SECS: i64 = 253_402_300_799;

pub fn local_secs(unix_secs: i64) -> i64 {
    let t = unix_secs.clamp(0, MAX_UNIX_SECS);
    imp::local_secs(t).unwrap_or(t)
}

#[cfg(windows)]
mod imp {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime([u16; 8]);

    // Declared here because the app's `windows` features don't include the time API.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToSystemTime(file_time: *const u64, out: *mut SystemTime) -> i32;
        fn SystemTimeToTzSpecificLocalTime(tz: *const u8, utc: *const SystemTime, out: *mut SystemTime) -> i32;
        fn SystemTimeToFileTime(time: *const SystemTime, out: *mut u64) -> i32;
    }

    /// Seconds from 1601 (FILETIME's start) to 1970.
    const EPOCH_GAP: i64 = 11_644_473_600;

    pub fn local_secs(unix_secs: i64) -> Option<i64> {
        let ft = u64::try_from(unix_secs + EPOCH_GAP).ok()? * 10_000_000;
        let (mut utc, mut local, mut out) = (SystemTime::default(), SystemTime::default(), 0u64);
        // SAFETY: every pointer is to a live local of the layout the call expects
        // (SYSTEMTIME is eight WORDs; FILETIME is a little-endian u64 in two halves,
        // over-aligned here), and a null time zone means the current one.
        let ok = unsafe {
            FileTimeToSystemTime(&ft, &mut utc) != 0
                && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
                && SystemTimeToFileTime(&local, &mut out) != 0
        };
        ok.then(|| (out / 10_000_000) as i64 - EPOCH_GAP)
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn local_secs(_unix_secs: i64) -> Option<i64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_time_is_a_whole_zone_offset_away_and_never_panics() {
        for t in [0, 1_000_000_000, 1_767_225_600, 1_782_864_000] {
            let off = local_secs(t) - t;
            assert!(off.abs() <= 14 * 3600 && off % 900 == 0, "offset {off} at {t}");
        }
        for t in [i64::MIN, -1, MAX_UNIX_SECS, i64::MAX] {
            let v = local_secs(t);
            assert!((-14 * 3600..=MAX_UNIX_SECS + 14 * 3600).contains(&v), "{t} -> {v}");
        }
    }
}
