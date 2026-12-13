//! 上游 `utils/SplitToRange.kt` 的逐行移植。
//!
//! 按“最小分片大小”先算需要多少片，再与最大连接数取小；余数从第一片开始
//! 每片多分 1 字节，保证所有区间连续且覆盖 `0..size-1`。

pub fn split_to_range(
    size: i64,
    min_part_size: i64,
    max_part_count: i64,
) -> Result<Vec<(i64, i64)>, String> {
    if size < 1 {
        return Err(format!("size must be >=1 passed :{size}"));
    }
    if min_part_size < 1 {
        return Err(format!("minPartSize must be >=1 passed :{min_part_size}"));
    }
    if max_part_count < 1 {
        return Err(format!("maxPartCount must be >=1 passed :{max_part_count}"));
    }

    let min_parts = (size + min_part_size - 1) / min_part_size;
    let actual_part_count = max_part_count.min(min_parts);
    let ideal_part_size = size / actual_part_count;
    let mut ranges = Vec::with_capacity(actual_part_count as usize);
    let mut start = 0i64;
    for index in 1..=actual_part_count {
        let mut end = start + ideal_part_size - 1;
        if index <= size % actual_part_count {
            end += 1;
        }
        ranges.push((start, end));
        start = end + 1;
    }
    Ok(ranges)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_evenly_when_divisible() {
        assert_eq!(
            split_to_range(100, 10, 4).unwrap(),
            vec![(0, 24), (25, 49), (50, 74), (75, 99)]
        );
    }

    #[test]
    fn remainder_goes_to_the_first_parts() {
        assert_eq!(
            split_to_range(10, 1, 3).unwrap(),
            vec![(0, 3), (4, 6), (7, 9)]
        );
    }

    #[test]
    fn part_count_is_limited_by_size_and_min_part_size() {
        assert_eq!(
            split_to_range(9, 4, 8).unwrap(),
            vec![(0, 2), (3, 5), (6, 8)]
        );
        assert_eq!(split_to_range(5, 100, 8).unwrap(), vec![(0, 4)]);
    }

    #[test]
    fn rejects_invalid_arguments() {
        assert!(split_to_range(0, 1, 1).is_err());
        assert!(split_to_range(1, 0, 1).is_err());
        assert!(split_to_range(1, 1, 0).is_err());
    }
}
