//! Verified downloaded byte-range tracking for safe partial reads and live preview.

/// Disjoint, sorted, coalesced half-open intervals `[start, end)` of bytes that
/// have been verified written to disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DownloadedRanges {
    intervals: Vec<(u64, u64)>,
    pub total: Option<u64>,
    pub complete: bool,
}

impl DownloadedRanges {
    pub fn new(total: Option<u64>) -> Self {
        Self { intervals: Vec::new(), total, complete: false }
    }

    /// Build verified downloaded ranges as the exact complement of `remaining`
    /// segments inside `[0, total)`.
    pub fn from_remaining(total: u64, remaining: &[[u64; 2]]) -> Self {
        let mut sorted: Vec<[u64; 2]> = remaining
            .iter()
            .copied()
            .filter(|&[s, e]| s < e && s < total)
            .map(|[s, e]| [s, e.min(total)])
            .collect();
        sorted.sort_unstable_by_key(|s| (s[0], s[1]));

        let mut intervals = Vec::new();
        let mut cursor = 0u64;
        for [s, e] in sorted {
            if s > cursor {
                intervals.push((cursor, s));
            }
            cursor = cursor.max(e);
        }
        if cursor < total {
            intervals.push((cursor, total));
        }
        let complete = total > 0 && intervals.len() == 1 && intervals[0] == (0, total);
        Self { intervals, total: Some(total), complete }
    }

    /// Record `[start, end)` as verified downloaded on disk, coalescing adjacent
    /// or overlapping intervals.
    pub fn mark(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        // Fast path: extending the tail interval (common for sequential/HLS writes).
        if let Some(last) = self.intervals.last_mut() {
            if start >= last.0 && start <= last.1 {
                if end > last.1 {
                    last.1 = end;
                }
                return;
            }
            if start > last.1 {
                self.intervals.push((start, end));
                return;
            }
        }
        let pos = self.intervals.partition_point(|&(s, _)| s < start);
        let mut merge_start = start;
        let mut merge_end = end;
        let mut left = pos;
        if left > 0 && self.intervals[left - 1].1 >= merge_start {
            left -= 1;
            merge_start = self.intervals[left].0.min(merge_start);
            merge_end = self.intervals[left].1.max(merge_end);
        }
        let mut right = pos;
        while right < self.intervals.len() && self.intervals[right].0 <= merge_end {
            merge_end = merge_end.max(self.intervals[right].1);
            right += 1;
        }
        self.intervals.splice(left..right, std::iter::once((merge_start, merge_end)));
    }

    pub fn mark_complete(&mut self, total: u64) {
        self.total = Some(total);
        self.complete = true;
        self.intervals.clear();
        if total > 0 {
            self.intervals.push((0, total));
        }
    }

    /// If `offset` lies inside a verified interval `[s, e)`, returns `Some(e)`.
    /// Bytes `[offset, e)` are guaranteed to be verified written on disk.
    pub fn contiguous_end_at(&self, offset: u64) -> Option<u64> {
        if self.complete {
            return self.total.filter(|&t| offset < t);
        }
        let idx = self.intervals.partition_point(|&(s, _)| s <= offset);
        if idx == 0 {
            return None;
        }
        let (_, e) = self.intervals[idx - 1];
        (offset < e).then_some(e)
    }

    /// Length of the verified contiguous prefix starting at byte 0.
    pub fn contiguous_prefix(&self) -> u64 {
        self.contiguous_end_at(0).unwrap_or(0)
    }

    /// First unverified byte offset `>= offset` (or `None` if everything up to `total` is verified).
    pub fn next_gap_from(&self, offset: u64) -> Option<u64> {
        if self.complete {
            return None;
        }
        match self.contiguous_end_at(offset) {
            Some(end) => {
                if self.total.is_some_and(|t| end >= t) {
                    None
                } else {
                    Some(end)
                }
            }
            None => {
                if self.total.is_some_and(|t| offset >= t) {
                    None
                } else {
                    Some(offset)
                }
            }
        }
    }

    pub fn intervals(&self) -> &[(u64, u64)] {
        &self.intervals
    }

    pub fn verified_bytes(&self) -> u64 {
        self.intervals.iter().map(|&(s, e)| e.saturating_sub(s)).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_out_of_order_and_computes_complement() {
        let mut r = DownloadedRanges::new(Some(100));
        r.mark(20, 40);
        r.mark(0, 10);
        r.mark(10, 20);
        r.mark(80, 100);
        assert_eq!(r.intervals(), &[(0, 40), (80, 100)]);
        assert_eq!(r.contiguous_prefix(), 40);
        assert_eq!(r.contiguous_end_at(15), Some(40));
        assert_eq!(r.contiguous_end_at(40), None);
        assert_eq!(r.contiguous_end_at(85), Some(100));
        assert_eq!(r.next_gap_from(0), Some(40));
        assert_eq!(r.next_gap_from(50), Some(50));
        assert_eq!(r.next_gap_from(85), None);

        let comp = DownloadedRanges::from_remaining(100, &[[40, 80]]);
        assert_eq!(comp.intervals(), &[(0, 40), (80, 100)]);
        assert!(!comp.complete);

        let done = DownloadedRanges::from_remaining(100, &[]);
        assert!(done.complete);
        assert_eq!(done.contiguous_end_at(0), Some(100));
    }
}
