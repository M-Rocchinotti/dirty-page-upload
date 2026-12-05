//! A plain (non-atomic) bit set, one bit per page.

#[derive(Debug, Clone, Default)]
pub struct Bitmap {
    words: Vec<u64>,
    ones: usize,
}

impl Bitmap {
    pub fn new(bits: usize) -> Self {
        Bitmap {
            words: vec![0; bits.div_ceil(64)],
            ones: 0,
        }
    }

    pub fn get(&self, i: usize) -> bool {
        self.words[i / 64] & (1 << (i % 64)) != 0
    }

    /// Sets bit `i` to `v`; returns the previous value.
    pub fn set(&mut self, i: usize, v: bool) -> bool {
        let w = &mut self.words[i / 64];
        let mask = 1u64 << (i % 64);
        let old = *w & mask != 0;
        if v {
            *w |= mask;
        } else {
            *w &= !mask;
        }
        match (old, v) {
            (false, true) => self.ones += 1,
            (true, false) => self.ones -= 1,
            _ => {}
        }
        old
    }

    /// Number of set bits.
    pub fn count(&self) -> usize {
        self.ones
    }

    /// First index `>= from` whose bit equals `value`, or `limit` if none
    /// below `limit`. Scans a word at a time.
    pub fn next(&self, from: usize, value: bool, limit: usize) -> usize {
        let mut i = from;
        while i < limit {
            let raw = self.words[i / 64];
            let word = if value { raw } else { !raw };
            let masked = word & (!0u64 << (i % 64));
            if masked != 0 {
                return (i / 64 * 64 + masked.trailing_zeros() as usize).min(limit);
            }
            i = (i / 64 + 1) * 64;
        }
        limit
    }
}

#[cfg(test)]
mod tests {
    use super::Bitmap;

    #[test]
    fn set_get_count() {
        let mut b = Bitmap::new(130);
        assert!(!b.set(0, true));
        assert!(!b.set(129, true));
        assert!(b.set(129, true));
        assert!(b.get(0) && b.get(129) && !b.get(64));
        assert_eq!(b.count(), 2);
        assert!(b.set(0, false));
        assert_eq!(b.count(), 1);
    }

    #[test]
    fn next_scans_across_words() {
        let mut b = Bitmap::new(200);
        b.set(70, true);
        b.set(71, true);
        b.set(199, true);
        assert_eq!(b.next(0, true, 200), 70);
        assert_eq!(b.next(70, false, 200), 72);
        assert_eq!(b.next(72, true, 200), 199);
        assert_eq!(b.next(72, true, 150), 150, "limit caps the search");
        assert_eq!(b.next(0, false, 200), 0);
        // Bits past `limit` in the last word are ignored.
        let mut c = Bitmap::new(10);
        c.set(9, true);
        assert_eq!(c.next(0, true, 9), 9);
    }
}
