//! Platform layer: page size, owned mappings, protection and the fault handler.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod unix;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use self::unix::*;

/// Rounds `len` up to a whole number of pages.
pub fn round_to_pages(len: usize, page_size: usize) -> usize {
    len.div_ceil(page_size) * page_size
}
