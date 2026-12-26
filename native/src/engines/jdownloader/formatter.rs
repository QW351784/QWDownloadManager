//! 逐行移植自 JDownloader 2 `src/jd/nutils/Formatter.java` 的 `formatSeconds` 与
//! `fillInteger` 辅助（等待跳过原因文案使用）。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

fn fill_integer(value: i64, num_fill: usize, fill: &str) -> String {
    let text = value.to_string();
    if text.len() >= num_fill {
        return text;
    }
    let mut out = String::new();
    for _ in 0..(num_fill - text.len()) {
        out.push_str(fill);
    }
    out.push_str(&text);
    out
}

/// 对应 `Formatter.formatSeconds(long eta)`（`showsec=true`）。
pub fn format_seconds(eta: i64) -> String {
    format_seconds_with_option(eta, true)
}

/// 对应 `Formatter.formatSeconds(long eta, boolean showsec)`。
pub fn format_seconds_with_option(mut eta: i64, showsec: bool) -> String {
    if eta < 0 {
        return "~".to_string();
    }
    let days = eta / (24 * 60 * 60);
    eta -= days * 24 * 60 * 60;
    let hours = eta / (60 * 60);
    eta -= hours * 60 * 60;
    let minutes = eta / 60;
    let seconds = eta - minutes * 60;
    let mut ret = String::new();
    if days != 0 {
        ret.push_str(&days.to_string());
        ret.push('d');
    }
    if hours != 0 || !ret.is_empty() {
        if !ret.is_empty() {
            ret.push(':');
        }
        ret.push_str(&hours.to_string());
        ret.push('h');
    }
    if minutes != 0 || !ret.is_empty() {
        let num_fill = if !ret.is_empty() { 2 } else { 1 };
        if !ret.is_empty() {
            ret.push(':');
        }
        ret.push_str(&fill_integer(minutes, num_fill, "0"));
        ret.push('m');
    }
    if showsec {
        let num_fill = if !ret.is_empty() { 2 } else { 1 };
        if !ret.is_empty() {
            ret.push(':');
        }
        ret.push_str(&fill_integer(seconds, num_fill, "0"));
        ret.push('s');
    }
    ret
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_seconds_matches_upstream_day_hour_minute_layout() {
        assert_eq!(format_seconds(-1), "~");
        assert_eq!(format_seconds(0), "0s");
        assert_eq!(format_seconds(5), "5s");
        assert_eq!(format_seconds(65), "1m:05s");
        assert_eq!(format_seconds(3600), "1h:00m:00s");
        assert_eq!(format_seconds(3665), "1h:01m:05s");
        assert_eq!(format_seconds(86_400), "1d:0h:00m:00s");
        assert_eq!(format_seconds_with_option(3665, false), "1h:01m");
        assert_eq!(format_seconds_with_option(59, false), "");
    }
}
