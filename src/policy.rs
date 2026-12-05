//! The hot/cold page policy.
//!
//! Tracking a page that is written every frame is pure overhead: with guard
//! pages it costs a fault per frame, with hashing it costs a read per frame,
//! and the page is copied anyway. The policy therefore splits pages in two:
//!
//! * **hot** pages were written in recent frames. They are untracked and
//!   copied whole every frame.
//! * **cold** pages are tracked by the backend and copied only when written.
//!
//! Transitions use hysteresis so a page does not flip every frame:
//!
//! * A cold page turns hot after it was written in `promote_after`
//!   consecutive frames.
//! * A hot page stays hot for its *lifetime* (in frames), then turns cold and
//!   is tracked again, which is how the policy notices that writing stopped.
//! * A page that turns hot again within one lifetime of turning cold
//!   "bounced": it is promoted at once and its next lifetime doubles, up to
//!   `hot_frames_max`. A page that stays cold longer starts again at
//!   `hot_frames_min`.
//! * The hot set never exceeds `max_hot_bytes`, because every hot page is
//!   copied every frame and bytes per frame are what cost the most.

/// Tuning for [`Policy::HotCold`](crate::Policy::HotCold).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotColdConfig {
    /// Consecutive written frames before a cold page turns hot. Minimum 1.
    pub promote_after: u32,
    /// First lifetime of a hot page, in frames. Minimum 1.
    pub hot_frames_min: u32,
    /// Largest lifetime after repeated bounces, in frames.
    pub hot_frames_max: u32,
    /// Upper bound for the hot set, in bytes.
    pub max_hot_bytes: usize,
}

impl Default for HotColdConfig {
    fn default() -> Self {
        HotColdConfig {
            promote_after: 2,
            hot_frames_min: 8,
            hot_frames_max: 256,
            max_hot_bytes: 64 << 20,
        }
    }
}

/// Per-page bookkeeping. Frame numbers are stored +1 so 0 means "never".
#[derive(Debug, Clone, Copy, Default)]
struct PageState {
    last_dirty: u64,
    streak: u32,
    demoted_at: u64,
    lifetime: u32,
}

/// What one policy step decided.
#[derive(Debug, Default)]
pub(crate) struct Step {
    pub promote: Vec<usize>,
    pub demote: Vec<usize>,
}

/// The policy's state across frames. Work per frame is proportional to the
/// dirty and hot pages, not to the region size.
#[derive(Debug)]
pub(crate) struct HotCold {
    cfg: HotColdConfig,
    page_size: usize,
    pages: Vec<PageState>,
    /// Hot pages, sorted, with the frame at which each expires.
    hot: Vec<(usize, u64)>,
}

impl HotCold {
    pub fn new(cfg: HotColdConfig, page_count: usize, page_size: usize) -> Self {
        let cfg = HotColdConfig {
            promote_after: cfg.promote_after.max(1),
            hot_frames_min: cfg.hot_frames_min.max(1),
            hot_frames_max: cfg.hot_frames_max.max(cfg.hot_frames_min.max(1)),
            ..cfg
        };
        HotCold {
            cfg,
            page_size,
            pages: vec![PageState::default(); page_count],
            hot: Vec::new(),
        }
    }

    /// Hot pages, sorted.
    pub fn hot_pages(&self) -> impl Iterator<Item = usize> + '_ {
        self.hot.iter().map(|&(p, _)| p)
    }

    pub fn hot_count(&self) -> usize {
        self.hot.len()
    }

    /// One frame: `dirty` are the cold pages the backend found written
    /// (sorted). Returns the pages to promote and to demote. The caller
    /// applies them to the backend; demoted pages are still copied this frame.
    pub fn step(&mut self, frame: u64, dirty: &[usize]) -> Step {
        let now = frame + 1;
        let mut step = Step::default();

        // Expire hot pages whose lifetime is over.
        let mut kept = Vec::with_capacity(self.hot.len());
        for &(page, expires) in &self.hot {
            if expires <= now {
                self.pages[page].demoted_at = now;
                step.demote.push(page);
            } else {
                kept.push((page, expires));
            }
        }
        self.hot = kept;

        // Promote dirty cold pages that earned it.
        let budget = self.cfg.max_hot_bytes / self.page_size.max(1);
        for &page in dirty {
            // Backends do not report untracked pages; stay safe if one does.
            if self.hot.binary_search_by_key(&page, |&(p, _)| p).is_ok() {
                continue;
            }
            let st = &mut self.pages[page];
            st.streak = if st.last_dirty + 1 == now {
                st.streak + 1
            } else {
                1
            };
            st.last_dirty = now;
            let bounced = st.demoted_at != 0 && now - st.demoted_at <= u64::from(st.lifetime);
            if !(bounced || st.streak >= self.cfg.promote_after) {
                continue;
            }
            if self.hot.len() + step.promote.len() >= budget {
                continue;
            }
            st.lifetime = if bounced {
                st.lifetime.saturating_mul(2).min(self.cfg.hot_frames_max)
            } else {
                self.cfg.hot_frames_min
            };
            st.streak = 0;
            step.promote.push(page);
        }
        for &page in &step.promote {
            let expires = now + u64::from(self.pages[page].lifetime);
            self.hot.push((page, expires));
        }
        self.hot.sort_unstable_by_key(|&(p, _)| p);
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(promote_after: u32, min: u32, max: u32) -> HotCold {
        HotCold::new(
            HotColdConfig {
                promote_after,
                hot_frames_min: min,
                hot_frames_max: max,
                max_hot_bytes: usize::MAX,
            },
            16,
            4096,
        )
    }

    #[test]
    fn promotes_after_consecutive_frames_only() {
        let mut p = policy(2, 4, 16);
        assert!(p.step(0, &[3]).promote.is_empty());
        assert!(p.step(1, &[]).promote.is_empty()); // streak broken
        assert!(p.step(2, &[3]).promote.is_empty());
        assert_eq!(p.step(3, &[3]).promote, vec![3]);
        assert_eq!(p.hot_pages().collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn hot_page_demotes_after_lifetime() {
        let mut p = policy(1, 3, 16);
        assert_eq!(p.step(0, &[5]).promote, vec![5]);
        assert!(p.step(1, &[]).demote.is_empty());
        assert!(p.step(2, &[]).demote.is_empty());
        assert_eq!(p.step(3, &[]).demote, vec![5]);
        assert_eq!(p.hot_count(), 0);
    }

    #[test]
    fn bounce_doubles_lifetime_up_to_max() {
        let mut p = policy(2, 2, 5);
        p.step(0, &[1]);
        assert_eq!(p.step(1, &[1]).promote, vec![1]); // lifetime 2, expires frame 3
        assert_eq!(p.step(3, &[]).demote, vec![1]);
        // Written right after demotion: bounced, promoted at once, lifetime 4.
        assert_eq!(p.step(4, &[1]).promote, vec![1]);
        assert!(p.step(7, &[]).demote.is_empty());
        assert_eq!(p.step(8, &[]).demote, vec![1]);
        // Bounce again: lifetime would be 8, capped at 5.
        assert_eq!(p.step(9, &[1]).promote, vec![1]);
        assert!(p.step(13, &[]).demote.is_empty());
        assert_eq!(p.step(14, &[]).demote, vec![1]);
    }

    #[test]
    fn long_cold_resets_lifetime_and_needs_a_streak_again() {
        let mut p = policy(2, 2, 64);
        p.step(0, &[1]);
        p.step(1, &[1]); // hot, lifetime 2
        assert_eq!(p.step(3, &[]).demote, vec![1]);
        // Quiet for longer than the lifetime: a single write does not promote.
        assert!(p.step(20, &[1]).promote.is_empty());
        assert_eq!(p.step(21, &[1]).promote, vec![1]);
        assert_eq!(
            p.step(23, &[]).demote,
            vec![1],
            "lifetime back to the minimum"
        );
    }

    #[test]
    fn budget_caps_the_hot_set() {
        let mut p = HotCold::new(
            HotColdConfig {
                promote_after: 1,
                max_hot_bytes: 2 * 4096,
                ..Default::default()
            },
            16,
            4096,
        );
        let s = p.step(0, &[1, 2, 3, 4]);
        assert_eq!(s.promote, vec![1, 2]);
        assert_eq!(p.hot_count(), 2);
    }
}
