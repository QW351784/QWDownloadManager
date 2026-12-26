//! 逐行移植自 JDownloader 2 `src/jd/nutils/NaturalOrderComparator.java`。
//!
//! 上游原始版权声明（必须保留）：
//! NaturalOrderComparator.java -- Perform 'natural order' comparisons of strings in Java.
//! Copyright (C) 2003 by Pierre-Luc Paour <natorder@paour.com>
//! Based on the C version by Martin Pool, of which this is more or less a straight conversion.
//! Copyright (C) 2000 by Martin Pool <mbp@humbug.org.au>
//!
//! 上游为 zlib 风格许可（允许任意用途、修改与再分发，要求保留来源声明且不得虚假表示为原版），
//! 本项目按 AGPL-3.0-or-later 兼容移植并保留上述版权说明。

/// 对应 `NaturalOrderComparator.charAt(String, int)`：越界返回 NUL（Java char 0）。
fn char_at(chars: &[char], index: usize) -> char {
    chars.get(index).copied().unwrap_or('\0')
}

/// 对应 `Character.isDigit(char)`（Unicode 十进制数字；Rust 标准库以 `is_numeric` 近似）。
fn is_java_digit(value: char) -> bool {
    value.is_numeric()
}

/// 对应 `Character.isSpaceChar(char)`（Unicode 空格分隔符；Rust `is_whitespace` 近似）。
fn is_java_space_char(value: char) -> bool {
    value.is_whitespace()
}

/// 对应 `NaturalOrderComparator.compareRight(String, String)`：比较连续数字串，
/// 长度更长者大，等长时逐位比较，前导差异发生在更低位时后者优先。
pub fn compare_right(a: &[char], b: &[char]) -> i32 {
    let mut bias = 0i32;
    let mut ia = 0usize;
    let mut ib = 0usize;
    loop {
        let ca = char_at(a, ia);
        let cb = char_at(b, ib);
        if !is_java_digit(ca) && !is_java_digit(cb) {
            return bias;
        } else if !is_java_digit(ca) {
            return -1;
        } else if !is_java_digit(cb) {
            return 1;
        } else if ca < cb {
            if bias == 0 {
                bias = -1;
            }
        } else if ca > cb {
            if bias == 0 {
                bias = 1;
            }
        } else if ca == '\0' && cb == '\0' {
            return bias;
        }
        ia += 1;
        ib += 1;
    }
}

/// 对应 `NaturalOrderComparator.compare(String, String)`。
pub fn natural_order_compare(a_in: &str, b_in: &str) -> i32 {
    let a: Vec<char> = a_in.to_lowercase().chars().collect();
    let b: Vec<char> = b_in.to_lowercase().chars().collect();
    let mut ia = 0usize;
    let mut ib = 0usize;
    loop {
        // only count the number of zeroes leading the last number compared
        let mut nza = 0i32;
        let mut nzb = 0i32;

        let mut ca = char_at(&a, ia);
        let mut cb = char_at(&b, ib);

        // skip over leading spaces or zeros
        while is_java_space_char(ca) || ca == '0' {
            if ca == '0' {
                nza += 1;
            } else {
                // only count consecutive zeroes
                nza = 0;
            }
            ia += 1;
            ca = char_at(&a, ia);
        }

        while is_java_space_char(cb) || cb == '0' {
            if cb == '0' {
                nzb += 1;
            } else {
                // only count consecutive zeroes
                nzb = 0;
            }
            ib += 1;
            cb = char_at(&b, ib);
        }

        // process run of digits
        if is_java_digit(ca) && is_java_digit(cb) {
            let result = compare_right(&a[ia..], &b[ib..]);
            if result != 0 {
                return result;
            }
        }

        if ca == '\0' && cb == '\0' {
            // The strings compare the same. Perhaps the caller
            // will want to call strcmp to break the tie.
            return nza - nzb;
        }

        if ca < cb {
            return -1;
        }
        if ca > cb {
            return 1;
        }

        ia += 1;
        ib += 1;
    }
}

/// 对应 `Collections.sort(list, new NaturalOrderComparator())`（稳定升序）。
pub fn natural_order_sort(items: &mut [String]) {
    items.sort_by(|a, b| natural_order_compare(a, b).cmp(&0));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmp(a: &str, b: &str) -> i32 {
        natural_order_compare(a, b)
    }

    #[test]
    fn compares_numeric_runs_naturally() {
        assert_eq!(cmp("a1", "a2"), -1);
        assert_eq!(cmp("a2", "a10"), -1);
        assert_eq!(cmp("a10", "a2"), 1);
        assert_eq!(cmp("x2y", "x10y"), -1);
        assert_eq!(cmp("1.2", "1.10"), -1);
        assert_eq!(cmp("A2", "a10"), -1);
        assert_eq!(cmp("a1", "a1"), 0);
    }

    #[test]
    fn compare_right_uses_run_length_then_high_order_digit() {
        let a: Vec<char> = "199".chars().collect();
        let b: Vec<char> = "20".chars().collect();
        assert_eq!(compare_right(&a, &b), 1); // 20 > 199 (longer run wins)
        let a: Vec<char> = "12x".chars().collect();
        let b: Vec<char> = "13y".chars().collect();
        assert_eq!(compare_right(&a, &b), -1);
        let a: Vec<char> = "12".chars().collect();
        let b: Vec<char> = "12".chars().collect();
        assert_eq!(compare_right(&a, &b), 0);
        let a: Vec<char> = "1x".chars().collect();
        let b: Vec<char> = "1".chars().collect();
        // compareRight 仅在双方都不是数字时返回 bias（0）；后续比较由 compare 继续。
        assert_eq!(compare_right(&a, &b), 0);
    }

    #[test]
    fn leading_spaces_and_zeroes_follow_upstream_tie_break() {
        // "a " 跳过尾随空格后与 "a" 相等。
        assert_eq!(cmp("a", "a "), 0);
        assert_eq!(cmp("a ", "a"), 0);
        // 前导零只在同一次外层循环内参与平局比较；数字后还有公共后缀时重入循环，
        // 计数被重置，因此上游对 "a1b" 与 "a01b" 返回 0。
        assert_eq!(cmp("a1b", "a01b"), 0);
        assert_eq!(cmp("a01b", "a1b"), 0);
        // 若零串后两边直接结束，才使用零计数差："a1" vs "a01" 同为 0；
        // "a" vs "a0" 在末次循环产生 nzb=1 → -1。
        assert_eq!(cmp("a1", "a01"), 0);
        assert_eq!(cmp("a", "a0"), -1);
        assert_eq!(cmp("a0", "a"), 1);
        // 纯零串：零更多者更大。
        assert_eq!(cmp("000", "0"), 2);
        assert_eq!(cmp("0", "000"), -2);
        // 空格后会重置连续零计数。
        assert_eq!(cmp("0 0", "00"), -1);
    }

    #[test]
    fn prefix_and_end_of_string_ordering() {
        assert_eq!(cmp("a1", "a1a"), -1);
        assert_eq!(cmp("a1a", "a1"), 1);
        assert_eq!(cmp("", "a"), -1);
        assert_eq!(cmp("", ""), 0);
        assert_eq!(cmp("", "0"), -1); // "" 0 个零， "0" 1 个零 → nza - nzb = -1
    }

    #[test]
    fn sorts_like_collections_sort_with_comparator() {
        let mut items: Vec<String> = [
            "file10.txt",
            "file2.txt",
            "file1.txt",
            "File02.txt",
            "file1a.txt",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        natural_order_sort(&mut items);
        assert_eq!(
            items,
            vec![
                "file1.txt",
                "file1a.txt",
                "file2.txt",
                "File02.txt",
                "file10.txt"
            ]
        );
    }
}
