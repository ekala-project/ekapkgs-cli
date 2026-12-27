/// Format a byte count as a human-readable string (KiB, MiB, GiB).
pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;

    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Format a duration in seconds coarsely: "45s", "12m", "3h 5m", "2d 4h".
pub fn format_duration_secs(secs: u64) -> String {
    const MIN: u64 = 60;
    const HOUR: u64 = 60 * MIN;
    const DAY: u64 = 24 * HOUR;

    let (major, major_unit, minor, minor_unit) = if secs >= DAY {
        (secs / DAY, "d", (secs % DAY) / HOUR, "h")
    } else if secs >= HOUR {
        (secs / HOUR, "h", (secs % HOUR) / MIN, "m")
    } else if secs >= MIN {
        (secs / MIN, "m", 0, "")
    } else {
        (secs, "s", 0, "")
    };
    if minor == 0 {
        format!("{major}{major_unit}")
    } else {
        format!("{major}{major_unit} {minor}{minor_unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(format_duration_secs(45), "45s");
        assert_eq!(format_duration_secs(300), "5m");
        assert_eq!(format_duration_secs(3600), "1h");
        assert_eq!(format_duration_secs(3 * 3600 + 5 * 60), "3h 5m");
        assert_eq!(format_duration_secs(7 * 86400), "7d");
        assert_eq!(format_duration_secs(2 * 86400 + 4 * 3600), "2d 4h");
    }
}
