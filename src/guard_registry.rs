//! Process-wide registry of guarded regions, read by the fault handler.
//!
//! The fault handler runs on whatever thread wrote to a guarded page, at any
//! time, so it must not lock or allocate. The registry is therefore a fixed
//! array of atomic pointers. A handler announces itself in `ACTIVE` before it
//! reads a slot; dropping a [`Registration`] clears the slot and then waits
//! until `ACTIVE` is zero before it frees the state. With `SeqCst` ordering on both sides a
//! handler either sees the slot cleared or is waited for.
//!
//! The handler only touches regions in this registry. A fault anywhere else is
//! reported as "not ours" and passed on to the next handler unchanged.

use std::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering::SeqCst};

/// Maximum number of live guard trackers in one process.
pub const MAX_REGIONS: usize = 64;

/// Shared state of one guarded region.
pub struct GuardState {
    pub base: usize,
    pub len: usize,
    pub page_shift: u32,
    /// OS-specific protection modifiers to keep when unprotecting.
    pub os_modifiers: u32,
    /// One bit per page: written since the last collect.
    pub dirty: Box<[AtomicU64]>,
    /// Faults handled for this region since the last `take_faults`.
    pub faults: AtomicU64,
}

impl GuardState {
    pub fn new(base: usize, len: usize, page_size: usize, os_modifiers: u32) -> Self {
        debug_assert!(page_size.is_power_of_two());
        let pages = len / page_size;
        let words = pages.div_ceil(64);
        GuardState {
            base,
            len,
            page_shift: page_size.trailing_zeros(),
            os_modifiers,
            dirty: (0..words).map(|_| AtomicU64::new(0)).collect(),
            faults: AtomicU64::new(0),
        }
    }
}

const NULL: *mut GuardState = std::ptr::null_mut();
#[allow(clippy::declare_interior_mutable_const)]
const EMPTY: AtomicPtr<GuardState> = AtomicPtr::new(NULL);
static SLOTS: [AtomicPtr<GuardState>; MAX_REGIONS] = [EMPTY; MAX_REGIONS];
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

/// Handle returned by [`register`]. Dropping it unregisters the region, so
/// it must be dropped before the region's memory is unmapped.
pub struct Registration {
    slot: usize,
    state: *mut GuardState,
}

impl Drop for Registration {
    /// Removes the region and frees its state once no handler can still see
    /// it.
    fn drop(&mut self) {
        SLOTS[self.slot].store(NULL, SeqCst);
        while ACTIVE.load(SeqCst) != 0 {
            std::thread::yield_now();
        }
        // SAFETY: the slot is cleared and no handler is running, so nobody
        // else holds this pointer.
        drop(unsafe { Box::from_raw(self.state) });
    }
}

// SAFETY: the pointed-to state is only mutated through atomics.
unsafe impl Send for Registration {}

impl Registration {
    pub fn state(&self) -> &GuardState {
        // SAFETY: the state lives until `unregister` consumes the registration.
        unsafe { &*self.state }
    }
}

/// Publishes a region to the fault handler.
pub fn register(state: GuardState) -> crate::Result<Registration> {
    let ptr = Box::into_raw(Box::new(state));
    for (i, slot) in SLOTS.iter().enumerate() {
        if slot.compare_exchange(NULL, ptr, SeqCst, SeqCst).is_ok() {
            return Ok(Registration {
                slot: i,
                state: ptr,
            });
        }
    }
    // SAFETY: `ptr` was never published.
    drop(unsafe { Box::from_raw(ptr) });
    Err(crate::Error::TooManyRegions)
}

/// Called by the OS fault handler for a write fault at `addr`.
///
/// If `addr` lies in a registered region, calls
/// `unprotect(page_addr, page_size, os_modifiers)`, then marks the page dirty,
/// and returns whether the unprotect succeeded. Returns `false` for addresses outside every region.
///
/// Lock-free and allocation-free, so it is safe to call from a signal or
/// exception handler.
pub fn handle_write_fault(addr: usize, unprotect: fn(usize, usize, u32) -> bool) -> bool {
    ACTIVE.fetch_add(1, SeqCst);
    let mut handled = false;
    for slot in SLOTS.iter() {
        let p = slot.load(SeqCst);
        if p.is_null() {
            continue;
        }
        // SAFETY: a non-null slot points to live state while ACTIVE > 0.
        let st = unsafe { &*p };
        if addr < st.base || addr >= st.base + st.len {
            continue;
        }
        let page = (addr - st.base) >> st.page_shift;
        let page_size = 1usize << st.page_shift;
        // Unprotect first, then set the bit. So a writable page always has
        // its bit set, or a handler is about to set it, and a `collect` that
        // clears the bit also re-protects the page. The other order loses
        // writes: set bit, collect clears it and protects, unprotect, the
        // write lands after the caller's copy on a writable page with bit 0,
        // and it is never reported.
        handled = unprotect(
            st.base + (page << st.page_shift),
            page_size,
            st.os_modifiers,
        );
        st.dirty[page / 64].fetch_or(1u64 << (page % 64), SeqCst);
        st.faults.fetch_add(1, SeqCst);
        break;
    }
    ACTIVE.fetch_sub(1, SeqCst);
    handled
}
