//! Byte ranges and range coalescing.
//!
//! Every copy call has a fixed cost, but in practice the bytes moved per frame
//! dominate. Coalescing trades a few extra clean bytes for fewer calls: two
//! dirty ranges whose gap is at most `max_gap` bytes become one range that
//! also copies the gap. [`CoalesceStats`] reports both sides of that trade.

/// A dirty byte range inside a tracked region, relative to the region start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DirtyRange {
    /// Offset of the first byte, relative to the region start.
    pub offset: usize,
    /// Length in bytes.
    pub len: usize,
}

impl DirtyRange {
    /// Creates a range.
    pub const fn new(offset: usize, len: usize) -> Self {
        DirtyRange { offset, len }
    }

    /// One past the last byte.
    pub const fn end(&self) -> usize {
        self.offset + self.len
    }
}

/// What a coalescing pass produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CoalesceStats {
    /// Number of ranges, i.e. copy calls.
    pub ranges: usize,
    /// Total bytes covered by the ranges, gaps included.
    pub bytes: usize,
    /// Clean bytes that are copied only because a gap was merged.
    pub gap_bytes: usize,
}

/// Turns a **sorted, deduplicated** list of page indices into byte ranges.
///
/// Adjacent pages always merge. Runs separated by at most `max_gap` bytes of
/// clean pages also merge. The ranges are appended to `out` (which is cleared
/// first) and the totals are returned.
///
/// # Panics
///
/// Panics in debug builds if `pages` is not strictly increasing.
pub fn pages_to_ranges(
    pages: &[usize],
    page_size: usize,
    max_gap: usize,
    out: &mut Vec<DirtyRange>,
) -> CoalesceStats {
    out.clear();
    debug_assert!(
        pages.windows(2).all(|w| w[0] < w[1]),
        "pages must be sorted and unique"
    );
    let mut stats = CoalesceStats::default();
    let mut iter = pages.iter().copied();
    let Some(first) = iter.next() else {
        return stats;
    };
    let mut cur = DirtyRange::new(first * page_size, page_size);
    for page in iter {
        let start = page * page_size;
        let gap = start - cur.end();
        if gap <= max_gap {
            stats.gap_bytes += gap;
            cur.len = start + page_size - cur.offset;
        } else {
            out.push(cur);
            cur = DirtyRange::new(start, page_size);
        }
    }
    out.push(cur);
    stats.ranges = out.len();
    stats.bytes = out.iter().map(|r| r.len).sum();
    stats
}

/// Sorts arbitrary byte ranges and merges overlapping, touching and
/// near ranges (gap at most `max_gap` bytes). Empty ranges are dropped.
pub fn coalesce(ranges: &mut Vec<DirtyRange>, max_gap: usize) -> CoalesceStats {
    ranges.retain(|r| r.len > 0);
    ranges.sort_unstable_by_key(|r| r.offset);
    let mut stats = CoalesceStats::default();
    let mut merged: Vec<DirtyRange> = Vec::with_capacity(ranges.len());
    for r in ranges.drain(..) {
        match merged.last_mut() {
            Some(cur) if r.offset <= cur.end().saturating_add(max_gap) => {
                if r.offset > cur.end() {
                    stats.gap_bytes += r.offset - cur.end();
                }
                let end = cur.end().max(r.end());
                cur.len = end - cur.offset;
            }
            _ => merged.push(r),
        }
    }
    *ranges = merged;
    stats.ranges = ranges.len();
    stats.bytes = ranges.iter().map(|r| r.len).sum();
    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: usize = 4096;

    fn ranges(pages: &[usize], gap: usize) -> (Vec<DirtyRange>, CoalesceStats) {
        let mut out = vec![DirtyRange::new(1, 1)]; // must be cleared
        let s = pages_to_ranges(pages, P, gap, &mut out);
        (out, s)
    }

    #[test]
    fn empty_input_gives_no_ranges() {
        let (r, s) = ranges(&[], 0);
        assert!(r.is_empty());
        assert_eq!(s, CoalesceStats::default());
    }

    #[test]
    fn adjacent_pages_merge_without_gap() {
        let (r, s) = ranges(&[3, 4, 5, 9], 0);
        assert_eq!(
            r,
            vec![DirtyRange::new(3 * P, 3 * P), DirtyRange::new(9 * P, P)]
        );
        assert_eq!(
            s,
            CoalesceStats {
                ranges: 2,
                bytes: 4 * P,
                gap_bytes: 0
            }
        );
    }

    #[test]
    fn gap_exactly_max_merges_and_one_more_does_not() {
        // pages 0 and 3: gap is pages 1..3 = 2 pages.
        let (r, s) = ranges(&[0, 3], 2 * P);
        assert_eq!(r, vec![DirtyRange::new(0, 4 * P)]);
        assert_eq!(
            s,
            CoalesceStats {
                ranges: 1,
                bytes: 4 * P,
                gap_bytes: 2 * P
            }
        );

        let (r, s) = ranges(&[0, 3], 2 * P - 1);
        assert_eq!(r.len(), 2);
        assert_eq!(
            s,
            CoalesceStats {
                ranges: 2,
                bytes: 2 * P,
                gap_bytes: 0
            }
        );
    }

    #[test]
    fn gap_bytes_accumulate_over_a_chain() {
        let (r, s) = ranges(&[0, 2, 4, 6], P);
        assert_eq!(r, vec![DirtyRange::new(0, 7 * P)]);
        assert_eq!(s.gap_bytes, 3 * P);
        assert_eq!(s.bytes - s.gap_bytes, 4 * P, "dirty bytes are preserved");
    }

    #[test]
    fn coalesce_handles_unsorted_overlapping_and_empty() {
        let mut v = vec![
            DirtyRange::new(100, 10),
            DirtyRange::new(0, 50),
            DirtyRange::new(40, 20), // overlaps the first
            DirtyRange::new(500, 0), // empty, dropped
            DirtyRange::new(60, 5),  // touches 40..60
        ];
        let s = coalesce(&mut v, 0);
        assert_eq!(v, vec![DirtyRange::new(0, 65), DirtyRange::new(100, 10)]);
        assert_eq!(
            s,
            CoalesceStats {
                ranges: 2,
                bytes: 75,
                gap_bytes: 0
            }
        );

        let s = coalesce(&mut v, 35);
        assert_eq!(v, vec![DirtyRange::new(0, 110)]);
        assert_eq!(
            s,
            CoalesceStats {
                ranges: 1,
                bytes: 110,
                gap_bytes: 35
            }
        );
    }

    #[test]
    fn coalesce_contained_range_does_not_shrink() {
        let mut v = vec![DirtyRange::new(0, 100), DirtyRange::new(10, 5)];
        coalesce(&mut v, 0);
        assert_eq!(v, vec![DirtyRange::new(0, 100)]);
    }
}
