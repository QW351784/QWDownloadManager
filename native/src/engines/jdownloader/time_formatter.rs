//! 逐行移植自 AppWork Utilities `org.appwork.utils.formatter.TimeFormatter` 的最小片段：
//! `formatMilliSeconds`/`formatSeconds`（`HashCheckPluginProgress` 的 ETA 列文案使用）。
//! 上游 Copyright (c) 2009-2015, AppWork GmbH（AGPL-3.0，本项目按 AGPL-3.0-or-later 兼容并入）。

pub const HIDE_SECONDS: i32 = 1 << 1;
pub const HIDE_MARKER: i32 = 1 << 2;
pub const CLOCK: i32 = 1 << 3;

fn contains_all(flags: i32, mask: i32) -> bool {
    flags & mask == mask
}

fn contains_none(flags: i32, mask: i32) -> bool {
    flags & mask == 0
}

fn fill_start(value: i64, min_length: usize) -> String {
    let text = value.to_string();
    if text.len() >= min_length {
        return text;
    }
    let mut out = String::new();
    for _ in 0..(min_length - text.len()) {
        out.push('0');
    }
    out.push_str(&text);
    out
}

/// 对应 `TimeFormatter.formatMilliSeconds(long totalSeconds, int flags)`。
pub fn format_milli_seconds(total_milliseconds: i64, flags: i32) -> String {
    format_time_seconds(total_milliseconds / 1000, flags)
}

/// 对应 `TimeFormatter.formatSeconds(long totalSeconds, int flags)`。
/// 与 JD `Formatter.formatSeconds` 不同：分钟/秒固定两位补零，天/小时/分钟仅非 0 或
/// 已有更高位时显示；秒默认始终显示（除非 `HIDE_SECONDS`）。
pub fn format_time_seconds(mut total_seconds: i64, flags: i32) -> String {
    let mut days = total_seconds / (24 * 60 * 60);
    total_seconds -= days * 24 * 60 * 60;
    let mut hours = total_seconds / (60 * 60);
    total_seconds -= hours * 60 * 60;
    let minutes = total_seconds / 60;
    let seconds = total_seconds - minutes * 60;
    let mut string = String::new();
    if !contains_all(flags, CLOCK) {
        // show days as extra field
        if days != 0 {
            string.push_str(&days.to_string());
            string.push('d');
        }
    } else {
        // add days to hours field
        if days != 0 {
            hours += days * 24;
            days = 0;
        }
    }
    if hours != 0 || !string.is_empty() || contains_all(flags, CLOCK) {
        if !string.is_empty() {
            string.push(':');
        }
        string.push_str(&hours.to_string());
        if contains_none(flags, HIDE_MARKER) {
            string.push('h');
        }
    }
    if minutes != 0 || !string.is_empty() || contains_all(flags, CLOCK) {
        if !string.is_empty() {
            string.push(':');
        }
        string.push_str(&fill_start(minutes, 2));
        if contains_none(flags, HIDE_MARKER) {
            string.push('m');
        }
    }
    if contains_none(flags, HIDE_SECONDS) {
        if !string.is_empty() {
            string.push(':');
        }
        string.push_str(&fill_start(seconds, 2));
        if contains_none(flags, HIDE_MARKER) {
            string.push('s');
        }
    }
    string
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_milli_seconds_matches_appwork_layout() {
        assert_eq!(format_milli_seconds(0, 0), "00s");
        assert_eq!(format_milli_seconds(5_000, 0), "05s");
        assert_eq!(format_milli_seconds(65_000, 0), "01m:05s");
        assert_eq!(format_milli_seconds(3_600_000, 0), "1h:00m:00s");
        assert_eq!(format_milli_seconds(86_400_000 + 5_000, 0), "1d:0h:00m:05s");
        assert_eq!(format_milli_seconds(65_000, HIDE_MARKER), "01:05");
        assert_eq!(
            format_milli_seconds(86_400_000 + 3_600_000 + 5_000, CLOCK),
            "25h:00m:05s"
        );
        assert_eq!(
            format_milli_seconds(86_400_000 + 3_600_000 + 5_000, CLOCK | HIDE_MARKER),
            "25:00:05"
        );
        assert_eq!(format_milli_seconds(65_000, HIDE_SECONDS), "01m");
    }
}
