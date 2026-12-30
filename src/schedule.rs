//! 归档条目的并行分组。
//!
//! 输出每组只含原输入下标，调用方据此切分工作。
//! `balanced = false` 复现原有的 `par_chunks` 顺序切块；
//! `balanced = true` 用确定性的 LPT（大条目优先）把条目放进累计成本最低的组。

use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// 每个条目的固定开销（字节当量）。
///
/// 用来给空文件和小文件一个非零成本，避免它们全部堆进同一个组。
const ENTRY_OVERHEAD: u128 = 64 * 1024;

/// `jobs` 的上限。
const MAX_JOBS: usize = 32;

/// `auto_jobs` 的上限。
const MAX_AUTO_JOBS: usize = 8;

/// 条目数达到该值才考虑并行。
const AUTO_MIN_ITEMS: usize = 64;

/// 总工作量达到该值才考虑并行。
const AUTO_MIN_BYTES: u128 = 4 * 1024 * 1024;

/// 每多少个条目换算成一个并行度。
const AUTO_ITEMS_PER_JOB: usize = 256;

/// 每多少字节换算成一个并行度。
const AUTO_BYTES_PER_JOB: u128 = 64 * 1024 * 1024;

/// 条目数达到该值且全部条目都很小，视为“小文件批量”。
const SMALL_BATCH_MIN_ITEMS: usize = 512;

/// “小文件批量”中单个条目的最大字节数。
const SMALL_BATCH_MAX_SIZE: u64 = 64 * 1024;

fn clamp_jobs(jobs: usize) -> usize {
    jobs.clamp(1, MAX_JOBS)
}

/// 顺序切块：块大小为 `ceil(n / min(jobs, n))`，与原 `par_chunks` 一致。
fn chunk_groups(n: usize, workers: usize) -> Vec<Vec<usize>> {
    let chunk = n.div_ceil(workers).max(1);
    let mut out = Vec::with_capacity(workers);
    let mut start = 0;
    while start < n {
        let end = (start + chunk).min(n);
        out.push((start..end).collect());
        start = end;
    }
    out
}

/// 堆元素：按成本降序、下标升序出堆（`Reverse` 语义）。
#[derive(Eq, PartialEq)]
struct Item {
    cost: u128,
    index: usize,
}

impl Ord for Item {
    fn cmp(&self, other: &Self) -> Ordering {
        self.cost
            .cmp(&other.cost)
            .then_with(|| other.index.cmp(&self.index))
    }
}

impl PartialOrd for Item {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// LPT 分组：大条目先放入当前累计成本最低的组。
fn balanced_groups(sizes: &[u64], workers: usize) -> Vec<Vec<usize>> {
    let mut heap: BinaryHeap<Item> = sizes
        .iter()
        .enumerate()
        .map(|(index, &size)| Item {
            cost: u128::from(size) + ENTRY_OVERHEAD,
            index,
        })
        .collect();

    let mut groups: Vec<Vec<usize>> = vec![Vec::new(); workers];
    let mut totals = vec![0u128; workers];

    while let Some(item) = heap.pop() {
        let mut best = 0;
        for g in 1..workers {
            if totals[g] < totals[best] {
                best = g;
            }
        }
        totals[best] = totals[best].saturating_add(item.cost);
        groups[best].push(item.index);
    }

    for group in &mut groups {
        group.sort_unstable();
    }
    groups
}

/// 大量且全部很小的条目：顺序连续切块比 LPT 交错更快。
fn is_small_batch(sizes: &[u64]) -> bool {
    sizes.len() >= SMALL_BATCH_MIN_ITEMS && sizes.iter().all(|&s| s <= SMALL_BATCH_MAX_SIZE)
}

/// 把 `sizes` 切成至多 `jobs` 组，每组是原输入下标。
///
/// - `sizes` 为空时返回空。
/// - `jobs` 被限制在 `1..=32`。
/// - `balanced = false`：按归档顺序连续切块，块大小 `ceil(n / min(jobs, n))`。
/// - `balanced = true`：LPT，组内下标升序，结果完全确定；
///   但“小文件批量”改用连续切块。
pub(crate) fn groups(sizes: &[u64], jobs: usize, balanced: bool) -> Vec<Vec<usize>> {
    if sizes.is_empty() {
        return Vec::new();
    }
    let workers = clamp_jobs(jobs).min(sizes.len());
    if !balanced || is_small_batch(sizes) {
        return chunk_groups(sizes.len(), workers);
    }
    balanced_groups(sizes, workers)
}

/// 保守地选择并行度，范围 `1..=8`，且不超过 `cap`。
///
/// 硬件、条目数和工作量三项都要够才提高并行度：
/// 少量小文件固定返回 1，大量小文件可以并行。
/// “小文件批量”不受最低总字节数和字节路数限制，只按每 256 条目一路计算。
pub(crate) fn auto_jobs(sizes: &[u64], cap: usize) -> usize {
    let cap = cap.clamp(1, MAX_AUTO_JOBS);
    let n = sizes.len();
    if n < 2 {
        return 1;
    }

    if is_small_batch(sizes) {
        let hw = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        return n
            .div_ceil(AUTO_ITEMS_PER_JOB)
            .min(hw)
            .min(cap)
            .clamp(1, MAX_AUTO_JOBS);
    }

    // 少量条目时，只有存在至少两个大文件才值得并行。
    const AUTO_BIG_BYTES: u64 = 8 * 1024 * 1024;
    let big = sizes.iter().filter(|&&s| s >= AUTO_BIG_BYTES).count();
    if n < AUTO_MIN_ITEMS && big < 2 {
        return 1;
    }

    let total: u128 = sizes.iter().map(|&s| u128::from(s)).sum();
    if total < AUTO_MIN_BYTES {
        return 1;
    }

    let hw = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);

    let by_items = n.div_ceil(AUTO_ITEMS_PER_JOB);
    let by_bytes = usize::try_from(total / AUTO_BYTES_PER_JOB)
        .unwrap_or(usize::MAX)
        .saturating_add(1);
    let want = by_items.max(by_bytes).max(big);

    want.min(hw).min(cap).clamp(1, MAX_AUTO_JOBS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_partition(sizes: &[u64], out: &[Vec<usize>]) {
        let mut seen = vec![false; sizes.len()];
        let mut count = 0;
        for group in out {
            for &i in group {
                assert!(i < sizes.len(), "下标越界");
                assert!(!seen[i], "下标重复");
                seen[i] = true;
                count += 1;
            }
        }
        assert_eq!(count, sizes.len(), "漏掉条目");
    }

    fn group_cost(sizes: &[u64], group: &[usize]) -> u128 {
        group
            .iter()
            .map(|&i| u128::from(sizes[i]) + ENTRY_OVERHEAD)
            .sum()
    }

    #[test]
    fn empty_input() {
        assert!(groups(&[], 4, false).is_empty());
        assert!(groups(&[], 4, true).is_empty());
    }

    #[test]
    fn chunk_mode_matches_par_chunks() {
        let sizes: Vec<u64> = (0..10).collect();
        // jobs = 4 → ceil(10 / 4) = 3 → [0..3] [3..6] [6..9] [9..10]
        assert_eq!(
            groups(&sizes, 4, false),
            vec![vec![0, 1, 2], vec![3, 4, 5], vec![6, 7, 8], vec![9]]
        );
        // jobs > n → 每组一个
        assert_eq!(
            groups(&sizes, 32, false),
            (0..10).map(|i| vec![i]).collect::<Vec<_>>()
        );
        // jobs = 0 被钳到 1
        assert_eq!(groups(&sizes, 0, false), vec![(0..10).collect::<Vec<_>>()]);
        // jobs > 32 被钳到 32
        assert_eq!(groups(&sizes, 100, false).len(), 10);
    }

    #[test]
    fn balanced_fixes_skew() {
        // 一个大文件加很多小文件：顺序切块会把大文件独占一组。
        let mut sizes = vec![1u64; 99];
        sizes[50] = 10_000_000;
        let balanced = groups(&sizes, 4, true);
        check_partition(&sizes, &balanced);
        assert_eq!(balanced.len(), 4);

        let costs: Vec<u128> = balanced.iter().map(|g| group_cost(&sizes, g)).collect();
        // 大文件独占最重的一组，其余小文件被平摊到另外三组。
        assert_eq!(costs[0], u128::from(10_000_000u64) + ENTRY_OVERHEAD);
        for (i, group) in balanced.iter().enumerate() {
            if i == 0 {
                assert_eq!(group, &[50]);
            } else {
                assert!(
                    (30..=36).contains(&group.len()),
                    "小文件没有平摊: {balanced:?}"
                );
            }
        }
    }

    #[test]
    fn balanced_spreads_empty_files() {
        // 全是空文件：开销项必须让它们分散，而不是集中在一组。
        let sizes = vec![0u64; 64];
        let out = groups(&sizes, 4, true);
        check_partition(&sizes, &out);
        for group in &out {
            assert_eq!(group.len(), 16, "空文件集中: {out:?}");
        }
    }

    #[test]
    fn balanced_is_deterministic() {
        let sizes: Vec<u64> = (0u64..200).map(|i| i * 7919 % 1000).collect();
        let a = groups(&sizes, 8, true);
        let b = groups(&sizes, 8, true);
        assert_eq!(a, b);
        for group in &a {
            let mut sorted = group.clone();
            sorted.sort_unstable();
            assert_eq!(*group, sorted, "组内下标必须升序");
        }
    }

    #[test]
    fn no_loss_no_dup() {
        let sizes: Vec<u64> = (0u64..257).map(|i| i * 3).collect();
        for jobs in [1usize, 2, 3, 7, 16, 32] {
            for balanced in [false, true] {
                let out = groups(&sizes, jobs, balanced);
                check_partition(&sizes, &out);
                assert!(out.len() <= jobs.clamp(1, 32));
                assert!(out.len() <= sizes.len());
            }
        }
    }

    #[test]
    fn extremes() {
        let sizes = [u64::MAX, u64::MAX, 0, 1, u64::MAX];
        for balanced in [false, true] {
            let out = groups(&sizes, 3, balanced);
            check_partition(&sizes, &out);
        }
        let big = vec![u64::MAX; 100];
        let out = groups(&big, 32, true);
        check_partition(&big, &out);
        assert_eq!(out.len(), 32);

        assert_eq!(groups(&[1], 8, true), vec![vec![0]]);
        assert_eq!(groups(&[1], 8, false), vec![vec![0]]);
    }

    #[test]
    fn auto_small_is_one() {
        assert_eq!(auto_jobs(&[], 8), 1);
        assert_eq!(auto_jobs(&[0; 10], 8), 1);
        // 条目多但总字节数很小（未达到小文件批量门槛）
        assert_eq!(auto_jobs(&[1; 511], 8), 1);
        // 单个大文件
        assert_eq!(auto_jobs(&[1 << 30], 8), 1);
        assert_eq!(auto_jobs(&[1 << 30; 100], 0), 1);
    }

    #[test]
    fn auto_bounds_and_cap() {
        let many_small = vec![1024u64; 8192];
        let out = auto_jobs(&many_small, 8);
        assert!((1..=8).contains(&out));
        let hw = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        if hw >= 2 {
            assert!(out >= 2, "大量小文件应当可以并行");
        }
        assert_eq!(out, auto_jobs(&many_small, 8), "结果必须确定");

        for cap in 0..=64 {
            let v = auto_jobs(&many_small, cap);
            assert!((1..=8).contains(&v));
            assert!(v <= cap.max(1));
        }

        let heavy = vec![64 * 1024 * 1024u64; 64];
        let v = auto_jobs(&heavy, 3);
        assert!((1..=3).contains(&v));
    }

    #[test]
    fn auto_few_items_with_two_big_files() {
        // 条目数不足 64，但有两个大文件：仍然应当并行。
        let mut sizes = vec![1024u64; 6];
        sizes.push(32 * 1024 * 1024);
        sizes.push(32 * 1024 * 1024);
        let v = auto_jobs(&sizes, 8);
        let hw = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        if hw >= 2 {
            assert!(v >= 2, "两个大文件应当可以并行: {v}");
        }
        assert!(v <= 8);

        // 只有一个大文件时保持单路。
        sizes.pop();
        assert_eq!(auto_jobs(&sizes, 8), 1);
    }

    #[test]
    fn small_batch_balanced_uses_contiguous_chunks() {
        let sizes = vec![512u64; 2000];
        for jobs in [1usize, 4, 8, 32] {
            assert_eq!(groups(&sizes, jobs, true), groups(&sizes, jobs, false));
        }
        check_partition(&sizes, &groups(&sizes, 4, true));

        // 恰好达到门槛与字节上限仍算小文件批量。
        assert_eq!(
            groups(&vec![SMALL_BATCH_MAX_SIZE; SMALL_BATCH_MIN_ITEMS], 2, true),
            groups(&vec![SMALL_BATCH_MAX_SIZE; SMALL_BATCH_MIN_ITEMS], 2, false)
        );
    }

    #[test]
    fn non_small_batch_keeps_lpt() {
        // 条目数不足。
        assert_ne!(
            groups(&[1u64; 511], 4, true),
            groups(&[1u64; 511], 4, false)
        );
        // 存在超过 64 KiB 的条目。
        let mut sizes = vec![1u64; 2000];
        sizes[1000] = SMALL_BATCH_MAX_SIZE + 1;
        let out = groups(&sizes, 4, true);
        check_partition(&sizes, &out);
        assert_ne!(out, groups(&sizes, 4, false));
    }

    #[test]
    fn auto_small_batch_uses_item_count() {
        let hw = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1);
        let expected = |n: usize, cap: usize| {
            n.div_ceil(AUTO_ITEMS_PER_JOB)
                .min(hw)
                .min(cap.clamp(1, MAX_AUTO_JOBS))
                .max(1)
        };

        // 512 条 → 2 路；1024 条 → 4 路；超过上限时被 cap 截断。
        assert_eq!(auto_jobs(&[1u64; 512], 8), expected(512, 8));
        assert_eq!(auto_jobs(&[1u64; 1024], 8), expected(1024, 8));
        assert_eq!(auto_jobs(&[1u64; 2000], 8), expected(2000, 8));
        assert_eq!(auto_jobs(&[1u64; 2000], 0), 1);
        assert_eq!(auto_jobs(&[1u64; 2000], 64), expected(2000, 64));

        // 有一个大文件就不走小文件批量，保持原逻辑。
        let mut mixed = vec![1u64; 2000];
        mixed[0] = SMALL_BATCH_MAX_SIZE + 1;
        assert_eq!(auto_jobs(&mixed, 8), 1);
    }
}
