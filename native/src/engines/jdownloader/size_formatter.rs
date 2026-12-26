//! 逐行移植自 AppWork Utilities `org.appwork.utils.formatter.SizeFormatter` 中
//! `Unit`/`getSmallerUnit`/`getBiggerUnit`/`getBestUnit`/`formatBytes`/`getSize` 部分。
//! AppWork Utilities Copyright (c) 2009-2015 AppWork GmbH；非商业用途按 AGPL-3.0 使用，
//! 本项目按 AGPL-3.0-or-later 兼容移植（保留上游版权与许可声明）。

use once_cell::sync::Lazy;
use regex::Regex;

static DOUBLE_PATTERN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"([0-9]+)[.,:]([0-9]+)").expect("valid DOUBLE pattern"));
static NUMBER_PATTERN: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"([0-9]+)").expect("valid NUMBER pattern"));

/// 对应 `SizeFormatter.Unit`（枚举顺序 TB/GB/MB/KB/B 决定 ordinal）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SizeUnit {
    TB,
    GB,
    MB,
    KB,
    B,
}

impl SizeUnit {
    pub fn get_bytes_1024(self) -> i64 {
        match self {
            SizeUnit::TB => 1024i64 * 1024 * 1024 * 1024,
            SizeUnit::GB => 1024i64 * 1024 * 1024,
            SizeUnit::MB => 1024i64 * 1024,
            SizeUnit::KB => 1024,
            SizeUnit::B => 1,
        }
    }

    pub fn get_bytes_1000(self) -> i64 {
        match self {
            SizeUnit::TB => 1000i64 * 1000 * 1000 * 1000,
            SizeUnit::GB => 1000i64 * 1000 * 1000,
            SizeUnit::MB => 1000i64 * 1000,
            SizeUnit::KB => 1000,
            SizeUnit::B => 1,
        }
    }
}

pub fn get_smaller_unit(unit: SizeUnit) -> SizeUnit {
    match unit {
        SizeUnit::TB => SizeUnit::GB,
        SizeUnit::GB => SizeUnit::MB,
        SizeUnit::MB => SizeUnit::KB,
        SizeUnit::KB | SizeUnit::B => SizeUnit::B,
    }
}

pub fn get_bigger_unit(unit: SizeUnit) -> SizeUnit {
    match unit {
        SizeUnit::TB | SizeUnit::GB => SizeUnit::TB,
        SizeUnit::MB => SizeUnit::GB,
        SizeUnit::KB => SizeUnit::MB,
        SizeUnit::B => SizeUnit::KB,
    }
}

pub fn get_best_unit(file_size: i64) -> SizeUnit {
    let abs = file_size.unsigned_abs();
    if abs >= SizeUnit::TB.get_bytes_1024() as u64 {
        SizeUnit::TB
    } else if abs >= SizeUnit::GB.get_bytes_1024() as u64 {
        SizeUnit::GB
    } else if abs >= SizeUnit::MB.get_bytes_1024() as u64 {
        SizeUnit::MB
    } else if abs >= SizeUnit::KB.get_bytes_1024() as u64 {
        SizeUnit::KB
    } else {
        SizeUnit::B
    }
}

fn get_best_unit_from_text(unit_text: &str) -> SizeUnit {
    let lower = unit_text.to_ascii_lowercase();
    if ["tb", "tbyte", "tig", "tib"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return SizeUnit::TB;
    }
    if ["gb", "gbyte", "gig", "gib"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return SizeUnit::GB;
    }
    if ["mb", "mbyte", "megabyte", "mib"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return SizeUnit::MB;
    }
    if ["kb", "kbyte", "kilobyte", "kib"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return SizeUnit::KB;
    }
    SizeUnit::B
}

/// 对应 `Pattern.compile("\\D*\\-.*").matcher(string).matches()`：
/// 第一个数字之前出现 `-` 才判定为负数。
fn matches_negative_pattern(string: &str) -> bool {
    string
        .chars()
        .take_while(|character| !character.is_ascii_digit())
        .any(|character| character == '-')
}

fn parse_long_like_java(value: &str) -> i64 {
    // 上游在超过 long 范围时抛 NumberFormatException；Rust 侧统一视为解析失败返回 -1。
    value.parse::<i64>().unwrap_or(-1)
}

/// 对应 `SizeFormatter.getSize(String)`：`kibi=true, allowNegative=false`。
pub fn get_size(string: &str) -> i64 {
    get_size_with_options(string, true, false)
}

/// 对应 `SizeFormatter.getSize(String, boolean kibi)`。
pub fn get_size_with_kibi(string: &str, kibi: bool) -> i64 {
    get_size_with_options(string, kibi, false)
}

/// 对应 `SizeFormatter.getSize(String string, boolean kibi, boolean allowNegative)`。
pub fn get_size_with_options(string: &str, kibi: bool, allow_negative: bool) -> i64 {
    let negative = allow_negative && matches_negative_pattern(string);
    let double_matches = DOUBLE_PATTERN.captures(string);
    let captures: Vec<String> = if let Some(captures) = double_matches {
        vec![
            captures
                .get(1)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default(),
            captures
                .get(2)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default(),
        ]
    } else if let Some(captures) = NUMBER_PATTERN.captures(string) {
        vec![captures
            .get(1)
            .map(|m| m.as_str().to_string())
            .unwrap_or_default()]
    } else {
        return -1;
    };
    let unit = get_best_unit_from_text(string);
    let unit_long = if kibi {
        unit.get_bytes_1024()
    } else {
        unit.get_bytes_1000()
    };
    if captures.len() == 2 && parse_long_like_java(&captures[1]) > 0 {
        let decimal = format!("{}.{}", captures[0], captures[1]);
        let Ok(value) = decimal.parse::<f64>() else {
            return -1;
        };
        let ret = value * unit_long as f64;
        // 上游在正数上调用 Math.round；Rust f64::round 对正数等价于 floor(x + 0.5)。
        let rounded = ret.round() as i64;
        if negative {
            -rounded
        } else {
            rounded
        }
    } else {
        let ret = parse_long_like_java(&captures[0]).wrapping_mul(unit_long);
        if negative {
            -ret
        } else {
            ret
        }
    }
}

/// 给整数部分插入千位分隔符（对应 NumberFormat 默认 grouping）。
fn group_integer_digits(digits: &str) -> String {
    let (sign, body) = if let Some(rest) = digits.strip_prefix('-') {
        ("-", rest)
    } else {
        ("", digits)
    };
    let mut grouped = String::with_capacity(body.len() + body.len() / 3);
    let first_group = match body.len() % 3 {
        0 => 3,
        rest => rest,
    };
    for (index, ch) in body.chars().enumerate() {
        if index >= first_group && (index - first_group) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    format!("{sign}{grouped}")
}

/// 对应 `NumberFormat.getInstance().format(long)`。
fn format_java_long(value: i64) -> String {
    group_integer_digits(&value.to_string())
}

/// 对应 `NumberFormat.getInstance().format(double)` 默认 en 风格：最多 3 位小数，
/// 去掉尾随 0 与小数点，整数部分按 3 位分组。
fn format_java_double(value: f64) -> String {
    let raw = format!("{value:.3}");
    let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
    if let Some((integer, fraction)) = trimmed.split_once('.') {
        format!("{}.{}", group_integer_digits(integer), fraction)
    } else {
        group_integer_digits(trimmed)
    }
}

/// 对应 `SizeFormatter.formatBytes(long)`：默认 `NumberFormat` 与 `_AWU` 英文单位
/// （TB/GB/MB/KB/B，按 1024 进制选择，单位文案沿用上游 "TB/GB/MB/KB"）。
pub fn format_bytes(file_size: i64) -> String {
    let abs = file_size.wrapping_abs();
    if abs >= SizeUnit::TB.get_bytes_1024() {
        format!(
            "{} TB",
            format_java_double(file_size as f64 / SizeUnit::TB.get_bytes_1024() as f64)
        )
    } else if abs >= SizeUnit::GB.get_bytes_1024() {
        format!(
            "{} GB",
            format_java_double(file_size as f64 / SizeUnit::GB.get_bytes_1024() as f64)
        )
    } else if abs >= SizeUnit::MB.get_bytes_1024() {
        format!(
            "{} MB",
            format_java_double(file_size as f64 / SizeUnit::MB.get_bytes_1024() as f64)
        )
    } else if abs >= SizeUnit::KB.get_bytes_1024() {
        format!(
            "{} KB",
            format_java_double(file_size as f64 / SizeUnit::KB.get_bytes_1024() as f64)
        )
    } else {
        format!("{} B", format_java_long(file_size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_ordering_and_best_unit_match_java_enum_order() {
        assert_eq!(SizeUnit::TB.get_bytes_1024(), 1_099_511_627_776);
        assert_eq!(SizeUnit::GB.get_bytes_1024(), 1_073_741_824);
        assert_eq!(SizeUnit::MB.get_bytes_1024(), 1_048_576);
        assert_eq!(SizeUnit::KB.get_bytes_1024(), 1024);
        assert_eq!(SizeUnit::B.get_bytes_1024(), 1);
        assert_eq!(SizeUnit::GB.get_bytes_1000(), 1_000_000_000);
        assert_eq!(get_smaller_unit(SizeUnit::TB), SizeUnit::GB);
        assert_eq!(get_smaller_unit(SizeUnit::B), SizeUnit::B);
        assert_eq!(get_bigger_unit(SizeUnit::B), SizeUnit::KB);
        assert_eq!(get_bigger_unit(SizeUnit::TB), SizeUnit::TB);
        assert_eq!(get_best_unit(1023), SizeUnit::B);
        assert_eq!(get_best_unit(-1024), SizeUnit::KB);
        assert_eq!(get_best_unit(1_048_576), SizeUnit::MB);
        assert_eq!(get_best_unit(1_073_741_824), SizeUnit::GB);
        assert_eq!(get_best_unit(1_099_511_627_776), SizeUnit::TB);
    }

    #[test]
    fn get_size_handles_decimals_separators_units_and_negative() {
        // 小数 + kibi 单位。
        assert_eq!(get_size("1.5 GB"), 1_610_612_736);
        assert_eq!(get_size("1,5 GB"), 1_610_612_736);
        assert_eq!(get_size("1:5 GB"), 1_610_612_736);
        // 小数位 >0 才走 double 分支；".0" 走整数字段。
        assert_eq!(get_size("1.0 GB"), 1_073_741_824);
        // 常见单位别名与子串匹配顺序（TB>GB>MB>KB）。
        assert_eq!(get_size("2 TByte"), 2 * 1_099_511_627_776);
        assert_eq!(get_size("3 gib"), 3 * 1_073_741_824);
        assert_eq!(get_size("4 megabyte"), 4 * 1_048_576);
        assert_eq!(get_size("5 kib"), 5 * 1024);
        assert_eq!(get_size("6"), 6);
        // kibi=false 使用 1000 进制。
        assert_eq!(get_size_with_kibi("2 GB", false), 2_000_000_000);
        assert_eq!(get_size_with_options("1.5 GB", false, false), 1_500_000_000);
        // allowNegative=false 忽略负号；true 仅识别首个数字前的负号。
        assert_eq!(get_size("-2 GB"), 2 * 1_073_741_824);
        assert_eq!(
            get_size_with_options("-2 GB", true, true),
            -2 * 1_073_741_824
        );
        assert_eq!(
            get_size_with_options("usd -2 GB", true, true),
            -2 * 1_073_741_824
        );
        assert_eq!(
            get_size_with_options("2- GB", true, true),
            2 * 1_073_741_824
        );
        // 无数字返回 -1。
        assert_eq!(get_size("unknown"), -1);
        assert_eq!(get_size(""), -1);
    }

    #[test]
    fn format_bytes_matches_java_number_format_and_binary_units() {
        assert_eq!(format_bytes(-1), "-1 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1_048_576), "1 MB");
        assert_eq!(format_bytes(1_610_612_736), "1.5 GB");
        assert_eq!(format_bytes(1_099_511_627_776), "1 TB");
        assert_eq!(format_bytes(123_456_789), "117.738 MB");
        assert_eq!(format_bytes(1234), "1.205 KB");
        assert_eq!(format_bytes(-1024), "-1 KB");
        assert_eq!(format_bytes(i64::MIN), "-9,223,372,036,854,775,808 B");
    }
}
