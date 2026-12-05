//! Upload sinks: where dirty ranges go.
//!
//! [`StagingSink`] is API-agnostic. It packs the dirty bytes back to back into
//! a staging buffer and records one [`BufferCopy`] per range. To upload with
//! D3D12, Vulkan or any other API, copy `staging()` into a mapped upload
//! buffer and issue one buffer-to-buffer copy per entry of `copies()` (see
//! `examples/d3d12_upload.rs`).

use std::marker::PhantomData;

use crate::{DirtyRange, Error, Result};

/// Read access to a tracked region for the duration of a borrow.
#[derive(Clone, Copy)]
pub struct RegionView<'a> {
    ptr: *const u8,
    len: usize,
    _borrow: PhantomData<&'a [u8]>,
}

impl<'a> RegionView<'a> {
    /// # Safety
    /// `ptr` must be valid for reads of `len` bytes for `'a`.
    pub(crate) unsafe fn new(ptr: *const u8, len: usize) -> Self {
        RegionView {
            ptr,
            len,
            _borrow: PhantomData,
        }
    }

    /// Start of the region.
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr
    }

    /// Size in bytes.
    pub fn len_bytes(&self) -> usize {
        self.len
    }

    /// Copies `range` into `dst` (which must be exactly `range.len` long).
    pub fn copy_to(&self, range: DirtyRange, dst: &mut [u8]) -> Result<()> {
        if range.end() > self.len {
            return Err(Error::InvalidArgument("range outside the region"));
        }
        if dst.len() != range.len {
            return Err(Error::InvalidArgument(
                "destination length differs from range length",
            ));
        }
        // SAFETY: the range is inside the region (checked) and `dst` is a
        // distinct, exclusively borrowed buffer of the same length.
        unsafe {
            std::ptr::copy_nonoverlapping(self.ptr.add(range.offset), dst.as_mut_ptr(), range.len)
        };
        Ok(())
    }
}

/// Receives the dirty ranges of one frame.
pub trait UploadSink {
    /// Uploads `ranges` (sorted, non-overlapping) from `region`.
    fn upload(&mut self, region: &RegionView<'_>, ranges: &[DirtyRange]) -> Result<()>;
}

/// One copy from the staging buffer to the destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferCopy {
    /// Offset in the staging buffer.
    pub src_offset: usize,
    /// Offset in the destination (the same as in the tracked region).
    pub dst_offset: usize,
    /// Bytes to copy.
    pub len: usize,
}

/// Packs dirty bytes into a staging `Vec` and lists the copies to make.
#[derive(Debug, Default)]
pub struct StagingSink {
    staging: Vec<u8>,
    copies: Vec<BufferCopy>,
    align: usize,
}

impl StagingSink {
    /// A sink with no alignment between packed ranges.
    pub fn new() -> Self {
        StagingSink {
            staging: Vec::new(),
            copies: Vec::new(),
            align: 1,
        }
    }

    /// A sink that starts every packed range at a multiple of `align`
    /// (a power of two), for APIs that require aligned source offsets.
    pub fn with_alignment(align: usize) -> Result<Self> {
        if !align.is_power_of_two() {
            return Err(Error::InvalidArgument("alignment must be a power of two"));
        }
        Ok(StagingSink {
            align,
            ..Self::new()
        })
    }

    /// Packed bytes of the last upload.
    pub fn staging(&self) -> &[u8] {
        &self.staging
    }

    /// Copies of the last upload, in destination order.
    pub fn copies(&self) -> &[BufferCopy] {
        &self.copies
    }

    /// Applies the last upload to `dst`, a CPU-side stand-in for the GPU
    /// buffer. Useful for tests and for software renderers.
    pub fn apply_to(&self, dst: &mut [u8]) -> Result<()> {
        for c in &self.copies {
            let target = dst
                .get_mut(c.dst_offset..c.dst_offset + c.len)
                .ok_or(Error::InvalidArgument("destination too small"))?;
            target.copy_from_slice(&self.staging[c.src_offset..c.src_offset + c.len]);
        }
        Ok(())
    }
}

impl UploadSink for StagingSink {
    fn upload(&mut self, region: &RegionView<'_>, ranges: &[DirtyRange]) -> Result<()> {
        self.staging.clear();
        self.copies.clear();
        let align = self.align.max(1);
        for &r in ranges {
            let src_offset = self.staging.len().next_multiple_of(align);
            self.staging.resize(src_offset + r.len, 0);
            region.copy_to(r, &mut self.staging[src_offset..])?;
            self.copies.push(BufferCopy {
                src_offset,
                dst_offset: r.offset,
                len: r.len,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_ranges_with_alignment_and_applies() {
        let src: Vec<u8> = (0..64u8).collect();
        // SAFETY: `src` outlives the view.
        let view = unsafe { RegionView::new(src.as_ptr(), src.len()) };
        let mut sink = StagingSink::with_alignment(16).unwrap();
        sink.upload(&view, &[DirtyRange::new(2, 3), DirtyRange::new(40, 5)])
            .unwrap();
        assert_eq!(
            sink.copies(),
            &[
                BufferCopy {
                    src_offset: 0,
                    dst_offset: 2,
                    len: 3
                },
                BufferCopy {
                    src_offset: 16,
                    dst_offset: 40,
                    len: 5
                }
            ]
        );
        assert_eq!(&sink.staging()[..3], &[2, 3, 4]);
        assert_eq!(&sink.staging()[16..21], &[40, 41, 42, 43, 44]);

        let mut dst = vec![0u8; 64];
        sink.apply_to(&mut dst).unwrap();
        assert_eq!(&dst[2..5], &[2, 3, 4]);
        assert_eq!(&dst[40..45], &[40, 41, 42, 43, 44]);
        assert_eq!(dst.iter().filter(|&&b| b != 0).count(), 8);
    }

    #[test]
    fn rejects_out_of_range_and_bad_alignment() {
        let src = [0u8; 8];
        // SAFETY: `src` outlives the view.
        let view = unsafe { RegionView::new(src.as_ptr(), src.len()) };
        let mut sink = StagingSink::new();
        assert!(sink.upload(&view, &[DirtyRange::new(4, 8)]).is_err());
        assert!(StagingSink::with_alignment(3).is_err());
    }
}
