//! Uploads only the dirty ranges of a CPU region into a D3D12 default-heap
//! buffer with `CopyBufferRegion`, then reads the GPU buffer back and checks
//! it matches the CPU region.
//!
//! Run with: `cargo run --release --example d3d12_upload --features d3d12`
//!
//! If no D3D12 device can be created (no GPU, remote session), the example
//! says so and exits without error.

use std::ffi::c_void;

use dirty_page_upload::{
    HotColdConfig, Policy, StagingSink, Tracker, TrackerConfig, UploadSink, WriteWatchTracker,
};
use windows::core::Interface;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};

const REGION: usize = 16 << 20;

struct Gpu {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    fence_value: u64,
}

fn buffer(
    device: &ID3D12Device,
    heap: D3D12_HEAP_TYPE,
    size: usize,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let props = D3D12_HEAP_PROPERTIES {
        Type: heap,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: size as u64,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut res: Option<ID3D12Resource> = None;
    // SAFETY: valid descriptors; the out pointer receives an owned interface.
    unsafe {
        device.CreateCommittedResource(
            &props,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            state,
            None,
            &mut res,
        )?
    };
    Ok(res.expect("CreateCommittedResource returned no resource"))
}

impl Gpu {
    fn new() -> windows::core::Result<Self> {
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: default adapter; the out pointer receives an owned interface.
        unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device)? };
        let device = device.expect("D3D12CreateDevice returned no device");
        // SAFETY: plain object creation with valid descriptors.
        unsafe {
            let queue: ID3D12CommandQueue =
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })?;
            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            Ok(Gpu {
                device,
                queue,
                allocator,
                list,
                fence,
                fence_value: 0,
            })
        }
    }

    /// Records commands with `record`, submits them and waits for the GPU.
    fn submit_and_wait(
        &mut self,
        record: impl FnOnce(&ID3D12GraphicsCommandList),
    ) -> windows::core::Result<()> {
        // SAFETY: the previous submission finished (we always wait), so the
        // allocator and list can be reset.
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, None)?;
            record(&self.list);
            self.list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(self.list.cast()?)]);
            self.fence_value += 1;
            self.queue.Signal(&self.fence, self.fence_value)?;
            let event = CreateEventW(None, false, false, None)?;
            self.fence.SetEventOnCompletion(self.fence_value, event)?;
            WaitForSingleObject(event, INFINITE);
            CloseHandle(event)?;
        }
        Ok(())
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut gpu = match Gpu::new() {
        Ok(g) => g,
        Err(e) => {
            println!("no D3D12 device ({e}); nothing to do");
            return Ok(());
        }
    };

    let backend = WriteWatchTracker::new(REGION)?;
    let config = TrackerConfig {
        policy: Policy::HotCold(HotColdConfig::default()),
        max_gap: 64 << 10,
        initial_full: true,
    };
    let mut tracker = Tracker::new(backend, config);
    let mut sink = StagingSink::with_alignment(16)?;

    let gpu_buffer = buffer(
        &gpu.device,
        D3D12_HEAP_TYPE_DEFAULT,
        REGION,
        D3D12_RESOURCE_STATE_COMMON,
    )?;
    let upload = buffer(
        &gpu.device,
        D3D12_HEAP_TYPE_UPLOAD,
        REGION,
        D3D12_RESOURCE_STATE_GENERIC_READ,
    )?;
    let readback = buffer(
        &gpu.device,
        D3D12_HEAP_TYPE_READBACK,
        REGION,
        D3D12_RESOURCE_STATE_COPY_DEST,
    )?;

    let mut upload_ptr: *mut c_void = std::ptr::null_mut();
    // SAFETY: upload heaps stay mapped for their whole life.
    unsafe { upload.Map(0, None, Some(&mut upload_ptr))? };

    for frame in 0..6u32 {
        // Simulated CPU work: a small hot area every frame, a scattered write
        // every other frame.
        tracker.fill(0, 8192, frame as u8)?;
        if frame % 2 == 1 {
            tracker.write(5 << 20, &frame.to_le_bytes())?;
            tracker.write(9 << 20, &[0xAB; 100])?;
        }

        let f = tracker.take()?;
        let stats = f.stats;
        sink.upload(&f.region, f.ranges)?;
        // SAFETY: the staging bytes fit in the REGION-sized upload buffer
        // (aligned packing of at most REGION dirty bytes never exceeds it here).
        assert!(sink.staging().len() <= REGION);
        unsafe {
            std::ptr::copy_nonoverlapping(
                sink.staging().as_ptr(),
                upload_ptr.cast::<u8>(),
                sink.staging().len(),
            )
        };
        let copies = sink.copies().to_vec();
        gpu.submit_and_wait(|list| {
            for c in &copies {
                // SAFETY: offsets and lengths are inside both buffers.
                unsafe {
                    list.CopyBufferRegion(
                        &gpu_buffer,
                        c.dst_offset as u64,
                        &upload,
                        c.src_offset as u64,
                        c.len as u64,
                    )
                };
            }
        })?;
        println!(
            "frame {}: {} copies, {} KiB, {} hot pages, {} promoted, {} demoted",
            stats.frame,
            stats.ranges,
            stats.bytes / 1024,
            stats.hot_pages,
            stats.promoted,
            stats.demoted
        );
    }

    // Read the GPU buffer back and compare with the CPU region.
    gpu.submit_and_wait(|list| unsafe { list.CopyResource(&readback, &gpu_buffer) })?;
    let mut rb_ptr: *mut c_void = std::ptr::null_mut();
    let range = D3D12_RANGE {
        Begin: 0,
        End: REGION,
    };
    // SAFETY: the copy finished; the readback buffer holds REGION bytes.
    let gpu_bytes = unsafe {
        readback.Map(0, Some(&range), Some(&mut rb_ptr))?;
        std::slice::from_raw_parts(rb_ptr.cast::<u8>(), REGION).to_vec()
    };
    let mut cpu_bytes = vec![0u8; REGION];
    tracker.read(0, &mut cpu_bytes)?;
    if gpu_bytes == cpu_bytes {
        println!("GPU buffer matches the CPU region ({} MiB)", REGION >> 20);
        Ok(())
    } else {
        Err("GPU buffer differs from the CPU region".into())
    }
}
