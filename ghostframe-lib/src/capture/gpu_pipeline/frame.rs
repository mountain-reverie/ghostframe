// SPDX-License-Identifier: AGPL-3.0-or-later
//! Per-frame compute dispatch path for [`GpuFrameProcessor`].
//!
//! Owns the orchestrator methods (`process_frame_inner`,
//! `process_frame_with_imported`, `run_first_frame_passes`) that record the
//! 9-stage compute pipeline into a command buffer, the per-frame Vulkan
//! resource lifecycle (`ensure_nv12_buffer`, `import_dmabuf`,
//! `destroy_prev_frame`, `allocate_owned_image`), and the RAII guards used
//! to keep per-frame descriptor-set / command-buffer / fence allocations
//! safely scoped.

use ash::vk;
use std::io;

use super::super::pipeline_builder::{
    Defer, alloc_host_readback_buffer_mapped, fail_point, find_memory_type, note_released,
};
use super::*;
use crate::frame_damage::RowRun;
use crate::tile::TILE_SIZE;

/// Build a whole-queue-family-ignoring [`vk::BufferMemoryBarrier`] at offset 0.
fn buf_barrier(
    buffer: vk::Buffer,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
    size: vk::DeviceSize,
) -> vk::BufferMemoryBarrier<'static> {
    vk::BufferMemoryBarrier::default()
        .src_access_mask(src_access)
        .dst_access_mask(dst_access)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .buffer(buffer)
        .offset(0)
        .size(size)
}

// ---------------------------------------------------------------------------
// RAII guards for per-frame transient Vulkan resources
// ---------------------------------------------------------------------------
//
// `process_frame_with_imported` and `run_first_frame_passes` allocate descriptor
// sets, command buffers, and fences per call. Without RAII guards, any `?`
// early-exit would leak those resources — and the descriptor pool has bounded
// capacity (`max_sets=20`), so leaked sets would exhaust the pool and brick
// subsequent frames.
//
// Each guard frees its resource on drop; for these per-frame transients the
// success path also goes through drop (no ownership transfer), so there is no
// explicit cleanup at the end of it: the guard drops normally at end of scope.

struct ScopedDescriptorSets<'a> {
    device: &'a ash::Device,
    pool: vk::DescriptorPool,
    sets: Vec<vk::DescriptorSet>,
}

impl Drop for ScopedDescriptorSets<'_> {
    fn drop(&mut self) {
        if !self.sets.is_empty() {
            // SAFETY: sets/pool came from a successful allocate_descriptor_sets
            // on `self.device`; freeing on drop is the matching deallocation.
            // The pool was created with FREE_DESCRIPTOR_SET so this is legal.
            // Errors are ignored — there's nothing useful to do on a free
            // failure during teardown.
            unsafe {
                let _ = self.device.free_descriptor_sets(self.pool, &self.sets);
            }
        }
    }
}

/// One descriptor binding for `GpuFrameProcessor::record_stage`; the
/// position in the binding slice is the shader's binding number.
#[derive(Clone, Copy)]
enum StageBinding {
    Image(vk::ImageView),
    Buffer(vk::Buffer),
}

/// How `GpuFrameProcessor::record_stage` dispatches.
#[derive(Clone, Copy)]
enum StageDispatch<'a> {
    Direct(u32, u32, u32),
    /// One dispatch per run of tile rows: `cols` workgroups wide, a run
    /// `(first, count)` being `count * unit` workgroup rows from `first *
    /// unit`, the last run cut at `limit` workgroup rows (a partial bottom
    /// tile row). `unit` is workgroup rows per tile row.
    Runs {
        cols: u32,
        runs: &'a [RowRun],
        unit: u32,
        limit: u32,
    },
    Indirect(vk::Buffer),
}

/// Largest descriptor-binding count of any compute stage (palette_fold,
/// pal_rle_index).
const MAX_STAGE_BINDINGS: usize = 6;

// ---------------------------------------------------------------------------
// Persistent per-processor command buffer + fence
// ---------------------------------------------------------------------------

impl GpuFrameProcessor {
    /// Hand out the processor's single command buffer, reset and ready for
    /// `begin_command_buffer`.
    ///
    /// Invariant: every frame submits `frame_cmd` once and waits on
    /// `frame_fence` before returning, so at frame start nothing is in
    /// flight. The one exception is a previous frame whose `queue_submit`
    /// succeeded but whose `wait_for_fences` failed (`frame_fence_pending`):
    /// then the GPU may still own the buffer, so we wait again first, and if
    /// that fails too (device lost) we return the error without touching
    /// either object.
    ///
    /// Both resets are unconditionally safe after that: resetting a command
    /// buffer left in the recording/executable state by an early `?` return
    /// is legal (the pool has RESET_COMMAND_BUFFER), and resetting a fence
    /// that is signalled (normal case) or unsignalled (previous frame failed
    /// before/at submit) is legal as long as it is not attached to a pending
    /// submission, which the wait above rules out.
    pub(super) unsafe fn begin_frame_cmd(&self) -> Result<vk::CommandBuffer, GpuError> {
        // SAFETY: `frame_cmd` and `frame_fence` belong to this processor and come from
        // `self.device`. If the previous frame's `queue_submit` succeeded but its wait failed
        // (`frame_fence_pending`), the fence is waited on again before either object is reset,
        // so the GPU no longer owns them; the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            if self.frame_fence_pending.get() {
                self.device
                    .wait_for_fences(&[self.frame_fence], true, u64::MAX)?;
                self.frame_fence_pending.set(false);
            }
            self.device.reset_fences(&[self.frame_fence])?;
            self.device
                .reset_command_buffer(self.frame_cmd, vk::CommandBufferResetFlags::empty())?;
            Ok(self.frame_cmd)
        }
    }

    /// End-of-frame: submit `cmd` (already `end_command_buffer`ed) and block
    /// until the GPU is done with it.
    pub(super) unsafe fn submit_frame_cmd_and_wait(
        &self,
        cmd: vk::CommandBuffer,
    ) -> Result<(), GpuError> {
        // SAFETY: the caller hands over a command buffer it has already ended (this fn's contract);
        // `queue`, `frame_fence` and `self.device` belong to this processor, the fence was reset by
        // `begin_frame_cmd`, and the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's external-
        // synchronisation rule. The wait blocks until the fence signals, so the GPU is done with
        // `cmd` and what it recorded when this returns `Ok`. A failed fence wait is the known
        // exception (normally a lost device, where destroying the objects is allowed):
        // `frame_fence_pending` stays set and the cleanup after it still runs.
        unsafe {
            let cmds = [cmd];
            let submit_info = vk::SubmitInfo::default().command_buffers(&cmds);
            self.device
                .queue_submit(self.queue, &[submit_info], self.frame_fence)?;
            // Submitted: until the wait returns the GPU owns cmd and the fence.
            self.frame_fence_pending.set(true);
            self.device
                .wait_for_fences(&[self.frame_fence], true, u64::MAX)?;
            self.frame_fence_pending.set(false);
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// NV12 buffer allocation
// ---------------------------------------------------------------------------

impl GpuFrameProcessor {
    /// Allocate (or re-allocate) the HOST_VISIBLE NV12 output buffer.
    unsafe fn ensure_nv12_buffer(&mut self, width: u32, height: u32) -> Result<(), GpuError> {
        // SAFETY: `&mut self` is exclusive, every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`. A buffer of another size is `take()`n out of `self`, then unmapped,
        // destroyed and freed exactly once. No frame is in flight, since every frame waits on its
        // fence before it returns; the exception is a previous frame whose wait failed
        // (`frame_fence_pending`, normally a lost device), which this fn does not check. The new
        // buffer is allocated from `self.device` with the memory properties of
        // `self.physical_device`.
        unsafe {
            // Check if already correctly sized.
            if let Some(ref b) = self.nv12_buffer {
                if b.width == width && b.height == height {
                    return Ok(());
                }
                // Resolution changed — destroy old buffer.
                let old = self.nv12_buffer.take().unwrap();
                self.device.unmap_memory(old.memory);
                self.device.destroy_buffer(old.buffer, None);
                self.device.free_memory(old.memory, None);
            }

            // Y plane: width * height bytes, stride = width (packed).
            // UV plane: width * (height/2) bytes (interleaved U,V, half height).
            let y_stride = width;
            // Interleaved U,V: ceil(width/2) pairs per row, so the stride is
            // width rounded UP to even. For odd widths `width` bytes would put
            // the last V on the next row's first U (and one byte past the
            // buffer on the last row).
            let uv_stride = width.next_multiple_of(2);
            let uv_offset = y_stride * height; // UV follows immediately after Y
            // The shader writes whole u32 words (atomicAnd/Or on `data[addr / 4]`),
            // so the buffer must be a whole number of words or the last 1-3 UV
            // bytes fall in a word past the descriptor range.
            let total = ((uv_offset + uv_stride * height.div_ceil(2)) as vk::DeviceSize)
                .next_multiple_of(4);

            let mem_props = self
                .instance
                .get_physical_device_memory_properties(self.physical_device);
            let (buffer, memory, ptr) = alloc_host_readback_buffer_mapped::<u8>(
                &self.device,
                &mem_props,
                total,
                vk::BufferUsageFlags::STORAGE_BUFFER,
                "NV12 buffer",
            )?;

            self.nv12_buffer = Some(NV12Buffer {
                buffer,
                memory,
                ptr,
                size: total as usize,
                width,
                height,
                y_stride,
                uv_stride,
                uv_offset,
            });

            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// process_frame() — main public API
// ---------------------------------------------------------------------------

/// Most dispatches a damaged frame makes per stage; runs beyond it are merged
/// smallest gap first, which only adds tiles to compare.
const MAX_DISPATCH_RUNS: usize = 16;

/// Merge `runs` (sorted, disjoint tile-row runs) into at most `max` by
/// joining the neighbours with the smallest gap between them first. The result
/// covers every row of the input, plus the gap rows it joined.
pub(super) fn merge_runs(runs: &[RowRun], max: usize) -> Vec<RowRun> {
    let mut out = runs.to_vec();
    while out.len() > max.max(1) {
        let i = (0..out.len() - 1)
            .min_by_key(|&i| out[i + 1].0 - (out[i].0 + out[i].1))
            .expect("two or more runs");
        let end = out[i + 1].0 + out[i + 1].1;
        out[i].1 = end - out[i].0;
        out.remove(i + 1);
    }
    out
}

fn check_pixels(pixels: &[u8], width: u32, height: u32, stride: u32) -> Result<(), GpuError> {
    // A stride below one row of pixels would leave the tail of every GPU
    // row uninitialised and the frame would be garbage, not an error.
    if (stride as u64) < (width as u64) * 4 {
        return Err(GpuError::Geometry(format!(
            "import_pixels: stride {stride} < width*4 = {}",
            (width as u64) * 4
        )));
    }
    let required = (stride as usize) * (height as usize);
    if pixels.len() < required {
        return Err(GpuError::Geometry(format!(
            "import_pixels: pixels.len()={} < stride*height={}",
            pixels.len(),
            required
        )));
    }
    Ok(())
}

/// Copy rows `rows` of `src` (pitch `src_pitch`) to `dst` (pitch `dst_pitch`,
/// pointing at row 0), `width * 4` bytes of each; the source padding is not
/// copied.
///
/// # Safety
///
/// `dst` must be valid for `dst_pitch` bytes per row over `rows`, `src`
/// must hold `rows.end` rows of `src_pitch` bytes, `width * 4` must not
/// exceed `src_pitch`, and the two must not overlap.
unsafe fn copy_rows(
    src: &[u8],
    src_pitch: usize,
    dst: *mut u8,
    dst_pitch: usize,
    width: u32,
    rows: std::ops::Range<u32>,
) {
    // SAFETY: the caller's contract (`# Safety`) holds: `dst` is valid for `dst_pitch` bytes
    // per row over `rows`, `src` holds `rows.end` rows of `src_pitch`, `width * 4 <= src_pitch`
    // and the two do not overlap. Each copy reads `row_bytes` (at most `dst_pitch` and `width *
    // 4`) from inside `src` and writes the same count inside `dst`.
    unsafe {
        let row_bytes = (width as usize * 4).min(dst_pitch);
        if src_pitch == dst_pitch && row_bytes == src_pitch {
            let first = rows.start as usize * src_pitch;
            let n = rows.len() * src_pitch;
            std::ptr::copy_nonoverlapping(src.as_ptr().add(first), dst.add(first), n);
            return;
        }
        for row in rows {
            let row = row as usize;
            std::ptr::copy_nonoverlapping(
                src.as_ptr().add(row * src_pitch),
                dst.add(row * dst_pitch),
                row_bytes,
            );
        }
    }
}

impl UploadImage {
    /// Write rows `rows` of `pixels` into the persistent image.
    ///
    /// # Safety
    ///
    /// `pixels` must hold `rows.end` rows of `stride` bytes with `width * 4 <=
    /// stride`, and `width` and `rows` must lie within the image's own size.
    unsafe fn copy_rows(
        &mut self,
        pixels: &[u8],
        stride: u32,
        width: u32,
        rows: std::ops::Range<u32>,
    ) {
        // SAFETY: `self.map` is the live mapping of the image's memory (`create_upload` mapped
        // it whole and it stays mapped until `destroy_upload`), `offset` and `row_pitch` are
        // what `create_linear_image` returned for that image, and the caller's contract (`#
        // Safety`: `pixels` holds `rows.end` rows of `stride`, `width` and `rows` lie within
        // the image) gives `copy_rows` what it requires of `src` and `dst`; the pixels are in
        // host memory and the mapping is the GPU image's, so they do not overlap.
        unsafe {
            copy_rows(
                pixels,
                stride as usize,
                self.map.add(self.offset),
                self.row_pitch,
                width,
                rows,
            );
        }
    }
}

impl GpuFrameProcessor {
    pub(super) unsafe fn process_frame_inner(
        &mut self,
        fd: std::os::fd::BorrowedFd<'_>,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<FrameAnalysis, GpuError> {
        // SAFETY: every callee is an `unsafe fn` of this processor whose contract this fn's own
        // caller already upholds: the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule, `&mut self` gives exclusive access, and every Vulkan
        // handle used here belongs to this processor and was created from `self.device`, which
        // is destroyed only in `Drop` after `device_wait_idle`. `fd` is borrowed and open for
        // the whole call; `import_dmabuf` duplicates it and validates the geometry against the
        // fd's size before any GPU read, and the imported frame is destroyed on every path out.
        unsafe {
            #[cfg(test)]
            let _gpu = crate::gpu_test_lock::lock();
            self.begin_frame();
            // This frame replaces the screen an unchanged tick runs against,
            // or fails and leaves none.
            self.drop_dmabuf_screen();
            // Capture the escalation count staged by set_escalation_candidates
            // (called by io_bridge before this frame), then immediately reset it to 0
            // so a caller that forgets set_escalation_candidates on the next frame
            // does not replay the current frame's list.
            // A failed frame must not leave the previous frame's tier readable.
            let prev_ingest = self.last_ingest.take();
            let escalation_count_this_frame = self.staged_escalation_count;
            self.staged_escalation_count = 0;

            // Reject bad geometry before touching any other state: a zero dimension
            // otherwise reaches ensure_nv12_buffer and creates zero-size buffers.
            dmabuf_frame_bytes(width, height, stride)?;

            let geom = FrameGeometry::from_dims(width, height);

            if geom.tile_count() > self.max_tiles {
                return Err(GpuError::TooManyTiles {
                    count: geom.tile_count(),
                    max: self.max_tiles,
                });
            }

            // Drop prev_image if resolution changed
            if width != self.last_width || height != self.last_height {
                if let Some(prev) = self.prev_image.take() {
                    self.destroy_prev_frame(prev);
                }
                self.last_width = width;
                self.last_height = height;
            }

            // Ensure the NV12 output buffer is allocated at the right size.
            self.ensure_nv12_buffer(width, height)?;
            // This frame bypasses the upload image, which does not mirror the
            // last frame the NV12 buffer and analysis describe.
            self.damage_baseline = false;

            // The producer may still be drawing: neither the import below nor
            // the CPU-mmap fallback may read the buffer before it is done.
            if !crate::capture::dmabuf::wait_for_writers(
                fd,
                crate::capture::dmabuf::WRITERS_DONE_TIMEOUT,
            ) {
                tracing::debug!("dma-buf still being written after the wait; reading it as it is");
            }

            // Import the dma-buf. The import is transient: it is released at the
            // end of this function, and with it every hold on the producer's
            // buffer. We never reuse it as the SAD `prev_image`
            // because PRIME-exported FBs share physical memory across imports
            // (active scanout BO doesn't change between captures), so a previous
            // import would always be byte-identical to a fresh one and SAD = 0.
            // What outlives a frame that succeeds is the pipeline image the
            // import was copied into, which is this processor's own.
            let current = match self.import_dmabuf(fd, width, height, stride) {
                Ok(c) => {
                    self.last_ingest = Some(IngestTier::DmabufBuffer);
                    c
                }
                Err(e) => {
                    // Not importable (see import_dmabuf). Read it through the CPU
                    // with DMA_BUF_IOCTL_SYNC and run the from-pixels path rather
                    // than analyse anything unvalidated.
                    // Warn on the transition only: a permanently unimportable
                    // source would otherwise log at frame rate.
                    if prev_ingest != Some(IngestTier::CpuMmap) {
                        tracing::warn!("dma-buf GPU import refused ({e}); using CPU-mmap ingest");
                    }
                    let tight = read_dmabuf_tight(fd, width, height, stride)?;
                    // Re-stage what was consumed above; the delegate consumes it.
                    self.staged_escalation_count = escalation_count_this_frame;
                    self.last_ingest = Some(IngestTier::CpuMmap);
                    return self.process_frame_inner_from_pixels(&tight, width, height, width * 4);
                }
            };
            let result =
                self.process_frame_with_imported(&current, geom, escalation_count_this_frame, None);
            match &result {
                Ok(_) => self.keep_dmabuf_screen(current),
                Err(_) => self.destroy_prev_frame(current),
            }
            result
        }
    }

    /// CPU-pixels variant of `process_frame_inner`: uploads BGRA pixels from
    /// host memory into a transient HOST_VISIBLE LINEAR STORAGE VkImage and
    /// runs the same SAD/NV12/classifier pipeline as the DMA-BUF path.
    ///
    /// Used by the `ghostframe-server`'s modesetting-FB capture path when DMA-BUF cross-
    /// device import is unreliable (e.g. VKMS exporter → discrete-GPU importer).
    pub(super) unsafe fn process_frame_inner_from_pixels(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<FrameAnalysis, GpuError> {
        // SAFETY: every callee is an `unsafe fn` of this processor whose contract this fn's own
        // caller already upholds: the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule, `&mut self` gives exclusive access, and every Vulkan
        // handle used here belongs to this processor and was created from `self.device`, which
        // is destroyed only in `Drop` after `device_wait_idle`.
        unsafe {
            self.process_frame_inner_from_pixels_damaged(
                pixels,
                width,
                height,
                stride,
                &FrameDamage::Unknown,
            )
        }
    }

    /// [`process_frame_inner_from_pixels`](Self::process_frame_inner_from_pixels)
    /// told what changed. The pixels go into a persistent upload image, and
    /// when `damage` names tile rows (and the last frame left the upload image,
    /// NV12 buffer and analysis consistent) only those rows are copied and
    /// compared; SAD decides over every tile in them. Anything else uploads
    /// and compares the whole frame.
    pub(super) unsafe fn process_frame_inner_from_pixels_damaged(
        &mut self,
        pixels: &[u8],
        width: u32,
        height: u32,
        stride: u32,
        damage: &FrameDamage,
    ) -> Result<FrameAnalysis, GpuError> {
        // SAFETY: every callee is an `unsafe fn` of this processor whose contract this fn's own
        // caller already upholds: the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's external-
        // synchronisation rule, `&mut self` gives exclusive access, and every Vulkan handle used
        // here belongs to this processor and was created from `self.device`, which is destroyed
        // only in `Drop` after `device_wait_idle`. `check_pixels` has validated the slice against
        // `stride * height` before it is copied into the upload image, and the persistent upload
        // image is replaced, not reused, when the size changes; the rows copied into it come from
        // `upload_runs(width, height)` (inside the tile grid) clamped to `height`, so they lie
        // within the `width x height` image.
        unsafe {
            #[cfg(test)]
            let _gpu = crate::gpu_test_lock::lock();
            self.begin_frame();
            // The screen is this frame's from here on, in the upload image.
            self.drop_dmabuf_screen();
            // Read, then clear: any way out below but the last leaves the
            // baseline unproven, because this frame's rows were not uploaded.
            let mut baseline = std::mem::replace(&mut self.damage_baseline, false);
            // Reject bad input before any other state changes (staged escalation
            // count, NV12 buffer, upload image). The baseline flag is already
            // cleared above, so a rejected frame costs one whole-frame compare.
            if width == 0 || height == 0 {
                return Err(GpuError::Geometry(format!(
                    "from-pixels frame has a zero dimension: {width}x{height}"
                )));
            }
            // The row copies below read `stride * height` bytes unchecked.
            check_pixels(pixels, width, height, stride)?;

            let escalation_count_this_frame = self.staged_escalation_count;
            self.staged_escalation_count = 0;

            let geom = FrameGeometry::from_dims(width, height);

            if geom.tile_count() > self.max_tiles {
                return Err(GpuError::TooManyTiles {
                    count: geom.tile_count(),
                    max: self.max_tiles,
                });
            }

            if width != self.last_width || height != self.last_height {
                if let Some(prev) = self.prev_image.take() {
                    self.destroy_prev_frame(prev);
                }
                if let Some(up) = self.upload.take() {
                    self.destroy_upload(up);
                }
                baseline = false;
                self.last_width = width;
                self.last_height = height;
            }

            self.ensure_nv12_buffer(width, height)?;

            let mut up = match self.upload.take() {
                Some(up) => up,
                None => self.create_upload(width, height)?,
            };
            // Tile rows to upload; `None` is the whole frame.
            let runs = if baseline {
                damage.upload_runs(width, height)
            } else {
                None
            };
            #[cfg(test)]
            let t_start = std::time::Instant::now();
            match &runs {
                Some(runs) => {
                    for &(first, count) in runs {
                        let y0 = first * TILE_SIZE;
                        let y1 = ((first + count) * TILE_SIZE).min(height);
                        up.copy_rows(pixels, stride, width, y0..y1);
                    }
                }
                None => up.copy_rows(pixels, stride, width, 0..height),
            }
            // A frame with no reference compares every tile whatever was named.
            let dispatch_runs = match (&runs, self.prev_image.is_some()) {
                (Some(r), true) => Some(merge_runs(r, MAX_DISPATCH_RUNS)),
                _ => None,
            };
            #[cfg(test)]
            let t_copied = std::time::Instant::now();
            let result = self.process_frame_with_imported(
                &up.frame,
                geom,
                escalation_count_this_frame,
                dispatch_runs.as_deref(),
            );
            #[cfg(test)]
            {
                let t_done = std::time::Instant::now();
                self.probe = DamageProbe {
                    upload_us: t_copied.duration_since(t_start).as_micros() as u64,
                    gpu_us: t_done.duration_since(t_copied).as_micros() as u64,
                    uploaded_rows: match &runs {
                        Some(r) => r
                            .iter()
                            .map(|&(f, n)| ((f + n) * TILE_SIZE).min(height) - f * TILE_SIZE)
                            .sum(),
                        None => height,
                    },
                    dispatched_tile_rows: match &dispatch_runs {
                        Some(r) => r.iter().map(|&(_, n)| n).sum(),
                        None => geom.rows,
                    },
                };
            }
            match result {
                Ok(analysis) => {
                    up.frame.layout = vk::ImageLayout::GENERAL;
                    self.upload = Some(up);
                    self.damage_baseline = true;
                    Ok(analysis)
                }
                Err(e) => {
                    self.destroy_upload(up);
                    Err(e)
                }
            }
        }
    }

    /// A tick on which the producer says nothing changed
    /// ([`crate::Content::Unchanged`]): run the frame's state machine against
    /// the image that holds what the screen shows, and upload and compare
    /// nothing. That image is the persistent upload image after a from-pixels
    /// frame, and the pipeline image the last dma-buf frame was copied into
    /// after a dma-buf frame (`DmabufScreen::Kept`); never the SAD reference,
    /// which keeps the old pixels of every tile that changed by less than
    /// the threshold.
    ///
    /// The same call as a damaged frame whose damage names no tile row, minus
    /// the pixels, so the escalation forward, the palette and classifier
    /// stages read the persistent image and the persistent NV12 and analysis
    /// buffers exactly as they do after a full compare of an identical frame.
    ///
    /// With no tile row dispatched, the one thing that reads the image is
    /// the escalation encode: the SAD, NV12 and analysis stages dispatch
    /// nothing, and the dirty CDF 5/3 encode and the PalRle index stage are
    /// dispatched indirectly with the count of dirty tiles, which is zero.
    /// So a tick with no escalation candidate is applied just the same after
    /// the image of a dma-buf frame was freed (`DmabufScreen::Released`): the
    /// same command buffer, with the SAD reference bound where the screen
    /// would be, read by nothing.
    ///
    /// Refused ([`GpuError::UnchangedRefused`], nothing else touched) when no
    /// image can stand in for the screen: the last frame did not leave one
    /// consistent, or it has another size (what there was is given up, so
    /// the next frame goes through whole). Also refused
    /// with no SAD reference (the session-reset cushion): that tick would
    /// re-send every tile and need their pixels, and reading the
    /// host-visible upload image back costs 30-190 ms (1080p-4K), so the
    /// next pixels frame does it instead. And refused with escalation
    /// candidates after the image of a dma-buf frame was freed: the producer
    /// sends the frame again, and its tiles are encoded from that.
    pub(super) unsafe fn process_frame_inner_unchanged(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<FrameAnalysis, GpuError> {
        // SAFETY: every callee is an `unsafe fn` of this processor whose contract this fn's own
        // caller already upholds: the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule, `&mut self` gives exclusive access, and every Vulkan
        // handle used here belongs to this processor and was created from `self.device`, which
        // is destroyed only in `Drop` after `device_wait_idle`. The screen image is checked to
        // be a consistent screen of this size, and it is put back in `self.upload` or
        // `self.dmabuf_screen`, or destroyed, exactly once, whichever way the frame ends.
        // `Screen::Unread` owns nothing: it names the image and view of `self.prev_image`,
        // which stays in place and alive for the whole call, and is dropped, not destroyed.
        unsafe {
            #[cfg(test)]
            let _gpu = crate::gpu_test_lock::lock();
            self.begin_frame();
            let baseline = std::mem::replace(&mut self.damage_baseline, false);
            let consistent = !matches!(self.dmabuf_screen, DmabufScreen::None)
                || (baseline && self.upload.is_some());
            if !consistent || width != self.last_width || height != self.last_height {
                self.drop_dmabuf_screen();
                return Err(GpuError::UnchangedRefused(format!(
                    "unchanged tick for {width}x{height} but no image is a consistent {}x{} screen",
                    self.last_width, self.last_height
                )));
            }
            if self.prev_image.is_none() {
                // The image is still the screen: keep trusting it.
                self.damage_baseline = baseline;
                return Err(GpuError::UnchangedRefused(
                    "unchanged tick with no SAD reference (reset cushion)".into(),
                ));
            }
            if matches!(self.dmabuf_screen, DmabufScreen::Released)
                && self.staged_escalation_count > 0
            {
                return Err(GpuError::UnchangedRefused(format!(
                    "unchanged tick with {} tiles to encode from the screen, whose image was freed",
                    self.staged_escalation_count
                )));
            }
            let escalation_count_this_frame = self.staged_escalation_count;
            self.staged_escalation_count = 0;
            let geom = FrameGeometry::from_dims(width, height);
            if let Err(e) = self.ensure_nv12_buffer(width, height) {
                self.drop_dmabuf_screen();
                return Err(e);
            }
            let screen = match std::mem::replace(&mut self.dmabuf_screen, DmabufScreen::None) {
                DmabufScreen::Kept(frame) => Screen::Dmabuf(frame),
                DmabufScreen::Released => {
                    let reference = self.prev_image.as_ref().expect("checked above");
                    Screen::Unread(PrevFrame {
                        image: reference.image,
                        memory: vk::DeviceMemory::null(),
                        view: reference.view,
                        layout: reference.layout,
                        width: reference.width,
                        height: reference.height,
                        ingest: None,
                    })
                }
                DmabufScreen::None => Screen::Upload(self.upload.take().expect("checked above")),
            };
            // Zero runs: nothing is dispatched and every tile reads as clean.
            let dispatch_runs: Option<&[RowRun]> = Some(&[]);
            #[cfg(test)]
            let t_start = std::time::Instant::now();
            let result = self.process_frame_with_imported(
                screen.frame(),
                geom,
                escalation_count_this_frame,
                dispatch_runs,
            );
            #[cfg(test)]
            {
                self.probe = DamageProbe {
                    upload_us: 0,
                    gpu_us: std::time::Instant::now()
                        .duration_since(t_start)
                        .as_micros() as u64,
                    uploaded_rows: 0,
                    dispatched_tile_rows: 0,
                };
            }
            match (result, screen) {
                (Ok(analysis), Screen::Upload(mut up)) => {
                    up.frame.layout = vk::ImageLayout::GENERAL;
                    self.upload = Some(up);
                    self.damage_baseline = true;
                    Ok(analysis)
                }
                (Ok(analysis), Screen::Dmabuf(frame)) => {
                    self.dmabuf_screen = DmabufScreen::Kept(frame);
                    Ok(analysis)
                }
                (Ok(analysis), Screen::Unread(_)) => {
                    self.dmabuf_screen = DmabufScreen::Released;
                    Ok(analysis)
                }
                (Err(e), Screen::Upload(up)) => {
                    self.destroy_upload(up);
                    Err(e)
                }
                (Err(e), Screen::Dmabuf(frame)) => {
                    self.destroy_prev_frame(frame);
                    Err(e)
                }
                (Err(e), Screen::Unread(_)) => Err(e),
            }
        }
    }

    /// Keep the pipeline image of a dma-buf frame that succeeded as the
    /// screen an unchanged tick runs against, and let go of the dma-buf: the
    /// imported buffer and its memory are released here, so nothing of the
    /// producer's outlives the frame.
    unsafe fn keep_dmabuf_screen(&mut self, mut frame: PrevFrame) {
        // SAFETY: `frame` is owned by value and its frame has returned, which waited on its
        // fence, so the GPU is done with the imported buffer; it and its memory were created
        // from `self.device` by `import_dmabuf` and are destroyed here once (`take`).
        unsafe {
            if let Some(ing) = frame.ingest.take() {
                self.device.destroy_buffer(ing.buffer, None);
                self.device.free_memory(ing.memory, None);
            }
        }
        // Where every path of a frame leaves `current`: the first frame's
        // snapshot copy puts it back.
        frame.layout = vk::ImageLayout::GENERAL;
        self.dmabuf_screen = DmabufScreen::Kept(frame);
    }

    /// Stop taking the last dma-buf frame for the screen, and free its image
    /// if it is kept: an unchanged tick is refused until a frame succeeds
    /// again.
    pub(super) unsafe fn drop_dmabuf_screen(&mut self) {
        // SAFETY: the image is owned by this processor and idle: every frame waits on its
        // fence before it returns, and this is called between frames or before a frame
        // records anything; `take` makes this the one destruction.
        unsafe {
            if let DmabufScreen::Kept(frame) =
                std::mem::replace(&mut self.dmabuf_screen, DmabufScreen::None)
            {
                self.destroy_prev_frame(frame);
            }
        }
    }

    /// Allocate and map the persistent upload image for `width` x `height`.
    unsafe fn create_upload(&self, width: u32, height: u32) -> Result<UploadImage, GpuError> {
        // SAFETY: every Vulkan handle used here belongs to this processor and was created from
        // `self.device`, which is destroyed only in `Drop` after `device_wait_idle`; the
        // image's memory is `HOST_VISIBLE` (`create_linear_image`), is not yet mapped, and is
        // mapped here once, whole, before anything writes through the pointer. If the map
        // fails, the guard frees the image.
        unsafe {
            let (frame, offset, row_pitch) = self.create_linear_image(width, height)?;
            let frame_guard = Defer::new(|| self.free_linear_image(&frame));
            let map = self.device.map_memory(
                frame.memory,
                0,
                vk::WHOLE_SIZE,
                vk::MemoryMapFlags::empty(),
            )? as *mut u8;
            frame_guard.disarm();
            Ok(UploadImage {
                frame,
                map,
                offset,
                row_pitch,
            })
        }
    }

    /// Free the upload image and its mapping.
    pub(super) unsafe fn destroy_upload(&self, up: UploadImage) {
        // SAFETY: `up` is owned by value, so its image and mapping are destroyed once; its
        // memory was mapped by `create_upload` and is unmapped before it is freed; the caller's
        // contract is that the GPU is done with it (every frame waits on its fence before
        // returning); every Vulkan handle used here belongs to this processor and was created
        // from `self.device`, which is destroyed only in `Drop` after `device_wait_idle`.
        unsafe {
            self.device.unmap_memory(up.frame.memory);
            self.destroy_prev_frame(up.frame);
        }
    }

    /// Run SAD + NV12 + snapshot-copy against an already-imported DMA-BUF
    /// VkImage. With `runs` (subsequent frames only) the SAD, NV12 and
    /// analysis stages cover just those tile rows and every other tile reads
    /// as clean; `current` must then differ from the last frame only inside
    /// them, which the persistent upload image guarantees. Splits out the destruction of `current` from
    /// [`process_frame_inner`] so the cleanup path is bullet-proof regardless
    /// of which step errors out.
    unsafe fn process_frame_with_imported(
        &mut self,
        current: &PrevFrame,
        geom: FrameGeometry,
        escalation_count: u32,
        runs: Option<&[RowRun]>,
    ) -> Result<FrameAnalysis, GpuError> {
        // SAFETY: every callee is an `unsafe fn` of this processor whose contract this fn's own
        // caller already upholds: the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's external-
        // synchronisation rule, `&mut self` gives exclusive access, and every Vulkan handle used
        // here belongs to this processor and was created from `self.device`, which is destroyed
        // only in `Drop` after `device_wait_idle`. `current` is a live image owned by the caller,
        // who destroys it after this returns; the command buffer and fence are reset by
        // `begin_frame_cmd` and submitted by `submit_frame_cmd_and_wait`, which blocks until the
        // GPU is done, so nothing recorded here runs past the call, and the descriptor-set guards
        // drop after that wait. A failed fence wait is the known exception (normally a lost device,
        // where destroying the objects is allowed): `frame_fence_pending` stays set and the cleanup
        // after it still runs. The final reads of `palrle_compact_count` and `frame_palette_count`
        // are of persistent `HOST_VISIBLE` mappings of one `u32` each, which live as long as
        // `self`, and happen after that wait.
        unsafe {
            let FrameGeometry {
                width,
                height,
                cols,
                rows,
            } = geom;
            let tile_count = geom.tile_count();
            let nv12 = self.nv12_buffer.as_ref().unwrap();
            let nv12_layout = Nv12OutputLayout::from_buffer(nv12);
            let Nv12OutputLayout {
                y_stride: nv12_y_stride,
                uv_offset: nv12_uv_offset,
                uv_stride: nv12_uv_stride,
                ..
            } = nv12_layout;

            // --- First frame: no SAD (no prev to compare), mark all dirty, run
            // NV12 + tile_analysis, copy current → newly-allocated owned snapshot
            // for next frame's SAD source.
            //
            // tile_analysis runs on the first frame because it only reads the
            // current frame's pixels (no dependency on prev_image). Without it,
            // every tile's `unique_colors` stays at UNIQUE_COLORS_UNKNOWN, which
            // keeps the classifier from seeing real colour counts for static content where the
            // first frame is the only frame with dirty tiles.
            //
            // The downstream Stage 1.5/2a/2b/3 passes (palrle_compact /
            // palette_fold / palette_subset_fold / pal_rle_index) intentionally
            // remain skipped on the first frame: they feed the PalRle
            // encoding, which is keyed by classifier output, not by historical
            // state — so tile_analysis populated is sufficient for the classifier
            // to pick Solid/PalRle. ---
            if self.prev_image.is_none() {
                return self.process_first_frame(current, geom, nv12_layout, escalation_count);
            }

            let RecordedFrame {
                cmd,
                sad_ds_guard,
                nv12_ds_guard,
                analysis_ds_guard,
                guards,
            } = self.record_frame(current, geom, nv12_layout, escalation_count, runs)?;

            // 6. Submit and wait on the persistent fence.
            self.submit_frame_cmd_and_wait(cmd)?;

            let (dirty, dirty_faint) = self.read_back_dirty_tiles(tile_count);

            // 8. Per-frame descriptor sets are freed when their RAII guards drop
            //    at end of scope. We touch the
            //    guards here to keep them alive past the `wait_for_fences` above.
            //    sad_ds_guard, nv12_ds_guard, analysis_ds_guard,
            //    palrle_compact_ds_guard, palrle_indirect_args_ds_guard,
            //    cdf53_compact_ds_guard, cdf53_indirect_args_ds_guard,
            //    cdf53_encode_ds_guard (and cdf53_diag_forward_ds_guard under cdf53-diag),
            //    cdf53_escalation_ds_guard,
            //    palette_fold_ds_guard, palette_subset_fold_init_ds_guard,
            //    palette_subset_fold_ds_guard, and pal_rle_index_ds_guard are
            //    dropped explicitly before step 9 to
            //    release the immutable borrows on self (all are returned from helper
            //    methods whose lifetimes are tied to &self) before the mutable
            //    self.prev_image borrow.
            //    GPU-safety: these drops must NOT move above the `wait_for_fences` at
            //    step 6 — releasing descriptor sets while the GPU is still using them
            //    is undefined behaviour (use-after-free in the descriptor pool).
            let _ = (&nv12_ds_guard, &analysis_ds_guard, &guards);
            drop(sad_ds_guard);
            drop(nv12_ds_guard);
            drop(analysis_ds_guard);
            guards.release_forward();

            // 9. prev_image is persistent (own-allocated, always GENERAL). It holds
            // THIS frame's pixels for the tiles committed above and the old
            // reference for every other tile. The imported `current` is destroyed
            // by the caller (process_frame_inner).
            if let Some(prev_mut) = self.prev_image.as_mut() {
                prev_mut.layout = vk::ImageLayout::GENERAL;
            }

            Ok(FrameAnalysis {
                dirty_tiles: dirty,
                dirty_faint,
                nv12_width: width,
                nv12_height: height,
                nv12_y_stride,
                nv12_uv_stride,
                nv12_uv_offset,
                tile_analysis_len: cols * rows,
                palrle_compact_count: clamp_gpu_count(*self.palrle_compact_count.ptr, cols * rows),
                frame_palette_set_count: *self.frame_palette_count.ptr,
                token: self.frame_token(escalation_count),
            })
        }
    }

    /// The first frame (no `prev_image` yet): NV12 + tile_analysis + the
    /// snapshot, every tile dirty. Split from `process_frame_with_imported`.
    unsafe fn process_first_frame(
        &mut self,
        current: &PrevFrame,
        geom: FrameGeometry,
        nv12_layout: Nv12OutputLayout,
        escalation_count: u32,
    ) -> Result<FrameAnalysis, GpuError> {
        // SAFETY: every callee is an `unsafe fn` of this processor whose contract this fn's own
        // caller already upholds: the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's external-
        // synchronisation rule, `&mut self` gives exclusive access, and every Vulkan handle used
        // here belongs to this processor and was created from `self.device`, which is destroyed
        // only in `Drop` after `device_wait_idle`. `current` is a live image from the caller; the
        // snapshot image, when there is one, was freshly allocated by `allocate_owned_image`, so
        // its `UNDEFINED` starting layout is true, and it is destroyed again if the passes fail
        // (see `process_frame_with_imported` for the failed-wait exception). The final reads of
        // `palrle_compact_count` and `frame_palette_count` are of persistent `HOST_VISIBLE`
        // mappings of one `u32` each, which live as long as `self`, and happen after
        // `run_first_frame_passes` has waited on the fence.
        unsafe {
            let FrameGeometry {
                width,
                height,
                cols,
                rows,
            } = geom;
            let tile_count = geom.tile_count();
            let Nv12OutputLayout {
                y_stride: nv12_y_stride,
                uv_offset: nv12_uv_offset,
                uv_stride: nv12_uv_stride,
                ..
            } = nv12_layout;
            let all_dirty: Vec<u32> = (0..tile_count).collect();

            // Session-reset cushion: while the counter is > 0, run all stages
            // but DO NOT snapshot the current frame as the new baseline.
            // prev_image stays None so the next frame hits this branch again
            // and re-emits all tiles dirty. Mirrors the CPU path's
            // `force_dirty_frames` no-commit semantics — datagrams dropped
            // during QUIC slow-start re-surface as dirty until a real
            // commit-frame snapshot lands.
            let no_commit = self.force_all_dirty_remaining > 0;
            let snapshot = if no_commit {
                None
            } else {
                // Allocate the owned snapshot image once. It persists for the
                // lifetime of the processor (until resolution changes).
                Some(self.allocate_owned_image(width, height)?)
            };

            // Run NV12 conversion + tile_analysis + snapshot copy in one cmd
            // buffer. The snapshot is what we will compare future frames
            // against.
            if let Err(e) = self.run_first_frame_passes(
                current,
                snapshot.as_ref(),
                geom,
                nv12_layout,
                escalation_count,
            ) {
                // The snapshot is not stored yet; nobody else will free it.
                if let Some(snap) = snapshot {
                    self.destroy_prev_frame(snap);
                }
                return Err(e);
            }

            if let Some(mut snap) = snapshot {
                snap.layout = vk::ImageLayout::GENERAL;
                self.prev_image = Some(snap);
            }
            if no_commit {
                self.force_all_dirty_remaining -= 1;
            }

            Ok(FrameAnalysis {
                // A first or reset frame is a repaint, never faint.
                dirty_faint: vec![false; all_dirty.len()],
                dirty_tiles: all_dirty,
                nv12_width: width,
                nv12_height: height,
                nv12_y_stride,
                nv12_uv_stride,
                nv12_uv_offset,
                tile_analysis_len: cols * rows,
                palrle_compact_count: clamp_gpu_count(*self.palrle_compact_count.ptr, cols * rows),
                frame_palette_set_count: *self.frame_palette_count.ptr,
                token: self.frame_token(escalation_count),
            })
        }
    }

    /// Every later frame: the SAD, NV12 and analysis dispatches, the shared
    /// stages and the host-readback barriers, recorded into the frame's
    /// command buffer (ended, not yet submitted). The returned guards must
    /// outlive the fence wait.
    unsafe fn record_frame<'a>(
        &'a self,
        current: &PrevFrame,
        geom: FrameGeometry,
        nv12_layout: Nv12OutputLayout,
        escalation_count: u32,
        runs: Option<&[RowRun]>,
    ) -> Result<RecordedFrame<'a>, GpuError> {
        // SAFETY: every callee is an `unsafe fn` of this processor whose contract this fn's own
        // caller already upholds: the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule (`&self` here, so no other thread uses it during the
        // call), and every Vulkan handle used here belongs to this processor and was created
        // from `self.device`, which is destroyed only in `Drop` after `device_wait_idle`. `cmd`
        // comes from `begin_frame_cmd` and is ended before it is returned, `current` is a live
        // image owned by the caller, and the returned guards are the caller's to keep alive
        // until the fence wait (this fn's doc).
        unsafe {
            let FrameGeometry {
                width,
                height,
                cols,
                rows,
            } = geom;
            let tile_count = geom.tile_count();
            let Nv12OutputLayout {
                buffer: nv12_buffer,
                y_stride: nv12_y_stride,
                uv_offset: nv12_uv_offset,
                uv_stride: nv12_uv_stride,
            } = nv12_layout;

            // --- Subsequent frames: both SAD and NV12 in one command buffer ---
            // Pull the fields we need from prev_image up-front so we don't hold a
            // borrow on `self.prev_image` while we mutably touch other parts of
            // `self`. prev_image is owned (allocate_owned_image) and persistent —
            // its `image`/`view` handles stay valid until `prev_image` is replaced
            // (only on resolution change), so caching them by value is safe within
            // this call.
            let prev_image = self.prev_image.as_ref().unwrap().image;
            let prev_view = self.prev_image.as_ref().unwrap().view;
            let prev_layout = self.prev_image.as_ref().unwrap().layout;

            // Allocate descriptor sets for both passes. Wrap in RAII guards so any
            // subsequent `?` early-exit frees the sets back to the bounded pool.
            // Note: SAD descriptor set is allocated inside run_sad_stage (called below).
            // Note: NV12 descriptor set is allocated inside run_nv12_stage (called below).
            // Note: analysis descriptor set is allocated inside run_analysis_stage (called below).
            // Note: palrle_compact descriptor set is allocated inside run_palrle_compact_stage (called below).
            // Note: palrle_indirect_args descriptor set is allocated inside run_palrle_indirect_args_stage (called below).

            // Note: palette_fold descriptor set is allocated inside run_palette_fold_stage (called below).
            // Note: palette_subset_fold_init descriptor set is allocated inside run_palette_subset_fold_init_stage (called below).
            // Note: palette_subset_fold descriptor set is allocated inside run_palette_subset_fold_stage (called below).

            // Note: pal_rle_index descriptor set is allocated inside run_pal_rle_index_stage (called below).

            // --- Command buffer (persistent; reset per frame) ---
            let cmd = self.begin_frame_cmd()?;

            let begin_info = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device.begin_command_buffer(cmd, &begin_info)?;

            // 1. Image barriers: current (PREINITIALIZED→GENERAL) + prev (layout→GENERAL)
            let subresource_range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let barriers = [
                vk::ImageMemoryBarrier::default()
                    .old_layout(current.layout)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(current.image)
                    .subresource_range(subresource_range)
                    .src_access_mask(vk::AccessFlags::HOST_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ),
                vk::ImageMemoryBarrier::default()
                    .old_layout(prev_layout)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(prev_image)
                    .subresource_range(subresource_range)
                    // The previous frame's SAD dispatch wrote `prev` (it commits
                    // dirty tiles), so this is RAW + WAW against that submission.
                    .src_access_mask(if prev_layout == vk::ImageLayout::PREINITIALIZED {
                        vk::AccessFlags::HOST_WRITE
                    } else {
                        vk::AccessFlags::SHADER_WRITE
                    })
                    .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE),
            ];
            // A dma-buf ingest acquires `current` itself (copy + GENERAL); only
            // `prev` still needs the barrier then (element 1). So does an
            // unchanged tick with no image of the screen, where `current` is
            // `prev` (`Screen::Unread`): one image, one barrier.
            let acquired = current.image == prev_image || self.record_acquire_current(cmd, current);
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &barriers[usize::from(acquired)..],
            );

            // Stage dispatches: the whole grid, or only the uploaded tile rows.
            // Tiles outside the runs are not dispatched, so the SAD of every one
            // of them must read zero (clean): clear the host-visible buffer, which
            // still holds the last frame's scores.
            let (sad_dispatch, nv12_dispatch, analysis_dispatch) = match runs {
                None => (
                    StageDispatch::Direct(cols, rows, 1),
                    StageDispatch::Direct(width.div_ceil(2), height.div_ceil(2), 1),
                    StageDispatch::Direct(cols, rows, 1),
                ),
                Some(runs) => {
                    std::ptr::write_bytes(self.sad_buf.ptr, 0, tile_count as usize);
                    // One tile row is 16 NV12 workgroup rows (32 px / 2).
                    (
                        StageDispatch::Runs {
                            cols,
                            runs,
                            unit: 1,
                            limit: rows,
                        },
                        StageDispatch::Runs {
                            cols: width.div_ceil(2),
                            runs,
                            unit: TILE_SIZE / 2,
                            limit: height.div_ceil(2),
                        },
                        StageDispatch::Runs {
                            cols,
                            runs,
                            unit: 1,
                            limit: rows,
                        },
                    )
                }
            };

            // 2. SAD dispatch
            let sad_push: [u32; 4] = [width, height, cols, DIRTY_ABOVE];
            let sad_ds_guard =
                self.run_sad_stage(cmd, current.view, prev_view, &sad_push, sad_dispatch)?;

            // 3. No barrier needed between SAD and NV12 dispatches:
            //    - both read `current.image` (read-after-read is hazard-free),
            //    - SAD writes `sad_buffer` and NV12 writes `nv12_buffer` — disjoint
            //      regions, no overlap.
            //    A previous version inserted an empty execution-only
            //    COMPUTE→COMPUTE barrier here; per Vulkan 1.1 spec §6.1
            //    (Execution and Memory Dependencies), an execution barrier with no
            //    memory/buffer/image barriers and no access masks introduces no
            //    memory dependency, and same-queue same-stage sequential dispatches
            //    already have implicit execution ordering — so it was a no-op.
            //    The HOST-readback barrier at step 5 covers both buffers.

            // 4. NV12 dispatch
            let nv12_push: [u32; 5] =
                [width, height, nv12_y_stride, nv12_uv_offset, nv12_uv_stride];
            let nv12_ds_guard =
                self.run_nv12_stage(cmd, current.view, nv12_buffer, &nv12_push, nv12_dispatch)?;

            // 4b. Analysis dispatch. No barrier needed vs SAD/NV12 — all read
            // current_frame read-only and write to disjoint buffers; the final
            // HOST-readback barrier covers all three output buffers.
            let analysis_push: [u32; 3] = [width, height, cols];
            let analysis_ds_guard =
                self.run_analysis_stage(cmd, current.view, &analysis_push, analysis_dispatch)?;

            // Inter-dispatch barrier: SAD + tile_analysis writes must be visible to Stage 1.5a reads.
            let buf_barrier_inputs = [
                buf_barrier(
                    self.sad_buf.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                    vk::WHOLE_SIZE,
                ),
                buf_barrier(
                    self.analysis_buf.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                    vk::WHOLE_SIZE,
                ),
            ];
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &buf_barrier_inputs,
                &[],
            );

            let guards =
                self.record_shared_stages(cmd, current.view, cols, rows, escalation_count)?;
            let pal_id_bytes = guards.pal_id_bytes;

            // 5a. No snapshot copy here. `prev_image` is the per-tile
            // last-committed reference and the SAD shader already advanced it for
            // exactly the tiles whose SAD exceeded DIRTY_ABOVE (0: any difference;
            // the tiles reported dirty below). Only committed tiles advance the
            // reference, so the copy is proportional to them, not to the frame size. See
            // docs/specs/damage-driven-encoding-design.md section 3.2.

            // 5. Barriers: every output buffer -> HOST_READ.
            self.record_host_readback_barriers(
                cmd,
                nv12_buffer,
                vk::AccessFlags::SHADER_WRITE,
                pal_id_bytes,
            );

            self.device.end_command_buffer(cmd)?;

            Ok(RecordedFrame {
                cmd,
                sad_ds_guard,
                nv12_ds_guard,
                analysis_ds_guard,
                guards,
            })
        }
    }

    /// Step 7: the tiles with any difference (SAD above `DIRTY_ABOVE`), and for each whether it is
    /// faint (SAD at most `MOTION_SAD`).
    unsafe fn read_back_dirty_tiles(&self, tile_count: u32) -> (Vec<u32>, Vec<bool>) {
        // SAFETY: `self.sad_buf.ptr` is the persistent mapping of the SAD buffer, which holds
        // at least `max_tiles` `u32`s (`tile_count <= max_tiles` was checked by the caller);
        // the buffer is `HOST_VISIBLE | HOST_COHERENT`, the host-read barrier recorded before
        // the submit and the fence wait make the GPU writes visible, and nothing writes it
        // while the slice is alive.
        unsafe {
            // 7. Read SAD values
            let sad_slice = std::slice::from_raw_parts(self.sad_buf.ptr, tile_count as usize);
            let dirty: Vec<u32> = (0..tile_count)
                .filter(|&i| sad_slice[i as usize] > DIRTY_ABOVE)
                .collect();
            let faint: Vec<bool> = dirty
                .iter()
                .map(|&i| sad_slice[i as usize] <= MOTION_SAD)
                .collect();

            // Diagnostic: SAD distribution. Helps diagnose "no dirty tiles ever" cases
            // where the FB exported via PRIME isn't seeing Xorg renders (PageFlip,
            // ShadowFB-not-flushing, DMA-BUF coherency, etc.).
            if tracing::enabled!(tracing::Level::DEBUG) {
                let max_sad = sad_slice.iter().copied().max().unwrap_or(0);
                let nonzero = sad_slice.iter().filter(|&&s| s > 0).count();
                tracing::debug!(
                    tile_count,
                    dirty_count = dirty.len(),
                    max_sad,
                    nonzero_sad_tiles = nonzero,
                    threshold = DIRTY_ABOVE,
                    "SAD pass complete"
                );
            }
            (dirty, faint)
        }
    }

    /// First-frame helper: NV12 conversion + tile_analysis + snapshot copy.
    ///
    /// On the first frame we have no SAD comparison to do (no prev), so we
    /// run NV12 (chroma subsampling for the encoder) and tile_analysis (so
    /// the classifier sees a populated `unique_colors` on the only frame
    /// with dirty tiles for static content), then
    /// `cmdCopyImage(current → snapshot)` to seed `snapshot` with this
    /// frame's content for subsequent SAD passes.
    ///
    /// All three steps share a single command buffer + fence to keep
    /// first-frame submission cost identical in shape to the steady-state
    /// subsequent-frames branch.
    ///
    /// When `snapshot` is `Some`, the `PrevFrame` is always freshly allocated
    /// by the caller (`allocate_owned_image`), so its starting layout is
    /// `vk::ImageLayout::UNDEFINED` — we hardcode that transition.
    /// When `snapshot` is `None` the snapshot-copy block is skipped entirely.
    unsafe fn run_first_frame_passes(
        &self,
        current: &PrevFrame,
        snapshot: Option<&PrevFrame>,
        geom: FrameGeometry,
        nv12: Nv12OutputLayout,
        escalation_count: u32,
    ) -> Result<(), GpuError> {
        // SAFETY: every callee is an `unsafe fn` of this processor whose contract this fn's own
        // caller already upholds: the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's external-
        // synchronisation rule (`&self` here, so no other thread uses it during the call), and
        // every Vulkan handle used here belongs to this processor and was created from
        // `self.device`, which is destroyed only in `Drop` after `device_wait_idle`. The one
        // command buffer is begun, ended and submitted here and the fence waited on, and every
        // descriptor-set guard it creates drops after that wait. A failed fence wait is the known
        // exception (normally a lost device, where destroying the objects is allowed):
        // `frame_fence_pending` stays set and the cleanup after it still runs.
        unsafe {
            let FrameGeometry {
                width,
                height,
                cols,
                rows,
            } = geom;
            let Nv12OutputLayout {
                buffer: nv12_buffer,
                y_stride: nv12_y_stride,
                uv_offset: nv12_uv_offset,
                uv_stride: nv12_uv_stride,
            } = nv12;
            fail_point("run_first_frame_passes")?;
            // Note: NV12 descriptor set is allocated inside run_nv12_stage (called below).
            // Note: analysis descriptor set is allocated inside run_analysis_stage (called below).
            // Note: palrle_compact descriptor set is allocated inside run_palrle_compact_stage (called below).
            // Note: palrle_indirect_args descriptor set is allocated inside run_palrle_indirect_args_stage (called below).

            // Allocate descriptor sets for Stages 2b-3 (all RAII-guarded).
            // Note: palette_fold descriptor set is allocated inside run_palette_fold_stage (called below).
            // Note: palette_subset_fold_init descriptor set is allocated inside run_palette_subset_fold_init_stage (called below).
            // Note: palette_subset_fold descriptor set is allocated inside run_palette_subset_fold_stage (called below).
            // Note: pal_rle_index descriptor set is allocated inside run_pal_rle_index_stage (called below).

            let cmd = self.begin_frame_cmd()?;

            let begin_info = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            self.device.begin_command_buffer(cmd, &begin_info)?;

            let subresource_range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            // Transition current image PREINITIALIZED → GENERAL
            let img_barrier = [vk::ImageMemoryBarrier::default()
                .old_layout(current.layout)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(current.image)
                .subresource_range(subresource_range)
                .src_access_mask(vk::AccessFlags::HOST_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ)];
            if !self.record_acquire_current(cmd, current) {
                self.device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::HOST,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &img_barrier,
                );
            }

            // NV12 dispatch
            let nv12_push: [u32; 5] =
                [width, height, nv12_y_stride, nv12_uv_offset, nv12_uv_stride];
            let nv12_ds_guard = self.run_nv12_stage(
                cmd,
                current.view,
                nv12_buffer,
                &nv12_push,
                StageDispatch::Direct(width.div_ceil(2), height.div_ceil(2), 1),
            )?;

            // Analysis dispatch. No barrier needed vs NV12 — both read `current`
            // read-only (read-after-read is hazard-free) and write to disjoint
            // buffers (`nv12_buffer` vs `self.analysis_buf.buffer`). The
            // COMPUTE→HOST buffer barrier below covers both writes. This mirrors
            // the subsequent-frames branch comment at the SAD/NV12/Analysis
            // dispatch trio.
            let analysis_push: [u32; 3] = [width, height, cols];
            let analysis_ds_guard = self.run_analysis_stage(
                cmd,
                current.view,
                &analysis_push,
                StageDispatch::Direct(cols, rows, 1),
            )?;

            // ============================================================
            // Stages 1.5–3: PalRle compact, indirect args, palette fold,
            // subset fold, and index generation.
            //
            // No prev_image on the first frame means SAD didn't run.
            // Pre-fill sad_buffer with 0xFFFFFFFF so palrle_compact sees
            // every tile as dirty (DIRTY_ABOVE = 0, and
            // 0xFFFFFFFF > 0 is always TRUE).
            // ============================================================
            self.device.cmd_fill_buffer(
                cmd,
                self.sad_buf.buffer,
                0,
                vk::WHOLE_SIZE,
                0xFFFF_FFFFu32,
            );

            // Inter-dispatch barrier: analysis write + sad pre-fill must be
            // visible to Stage 1.5a reads.
            // srcStageMask covers COMPUTE_SHADER (analysis write) and TRANSFER
            // (cmd_fill_buffer).
            let buf_barrier_inputs = [
                buf_barrier(
                    self.sad_buf.buffer,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                    vk::WHOLE_SIZE,
                ),
                buf_barrier(
                    self.analysis_buf.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                    vk::WHOLE_SIZE,
                ),
            ];
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &buf_barrier_inputs,
                &[],
            );

            let guards =
                self.record_shared_stages(cmd, current.view, cols, rows, escalation_count)?;
            let pal_id_bytes = guards.pal_id_bytes;

            // Snapshot copy: current (GENERAL) → snapshot (TRANSFER_DST_OPTIMAL).
            // Inside this `Some` arm the `PrevFrame` is always freshly allocated
            // by `allocate_owned_image`, so its initial layout is UNDEFINED and we
            // hardcode that transition (no prior shader access to wait on).
            //
            // Stage 3 reads current.image (SHADER_READ). The srcAccessMask for
            // current covers all compute reads up to this point.
            //
            // When `snapshot` is `None` (session-reset cushion), the entire block
            // is skipped: `current.image` stays in `GENERAL` (no transition to
            // `TRANSFER_SRC_OPTIMAL` happens), and the subsequent `buf_barrier`
            // targets buffers only — it doesn't depend on `current`'s layout.
            if let Some(snap) = snapshot {
                self.record_snapshot_copy(cmd, current.image, snap.image, width, height);
            }

            // All output buffers -> HOST_READ. srcStageMask covers both
            // COMPUTE_SHADER (shader writes) and TRANSFER (cmd_fill_buffer on
            // sad_buffer and palrle_compact_count_buffer).
            self.record_host_readback_barriers(
                cmd,
                nv12_buffer,
                vk::AccessFlags::TRANSFER_WRITE,
                pal_id_bytes,
            );

            self.device.end_command_buffer(cmd)?;

            self.submit_frame_cmd_and_wait(cmd)?;

            // Per-frame descriptor sets are freed when their RAII guards drop at
            // end of scope. Touch them here
            // to keep them alive past `wait_for_fences`.
            let _ = (&nv12_ds_guard, &analysis_ds_guard, &guards);
            guards.release_reverse();

            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------
// DMA-BUF import helpers
// ---------------------------------------------------------------------------

impl GpuFrameProcessor {
    /// Import a DMA-BUF fd and return a pipeline image that will hold its
    /// pixels once the frame's command buffer has run `record_acquire_current`.
    ///
    /// The dma-buf's memory is imported as a `VkBuffer`, not as a `VkImage`.
    /// A LINEAR `VkImage` has a driver-chosen row pitch (RADV pads it to 256
    /// bytes) and `VK_EXT_external_memory_dma_buf` has no way to tell the
    /// driver the producer's pitch, so a zero-copy image import is only right
    /// when the two happen to coincide. A buffer has no pitch: the copy into
    /// the (driver-owned, OPTIMAL) pipeline image takes the real stride as
    /// `bufferRowLength`, so any stride that is a multiple of 4 is exact on
    /// any driver.
    ///
    /// Returns `Err` (caller takes the CPU-mmap path) when the input cannot be
    /// imported safely: bad geometry, fd smaller than the frame, a fd that is
    /// not a dma-buf, a driver without dma-buf buffer import, or a driver whose
    /// buffer requirements exceed the fd. Nothing is ever analysed unvalidated.
    pub(super) unsafe fn import_dmabuf(
        &self,
        fd: std::os::fd::BorrowedFd<'_>,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<PrevFrame, GpuError> {
        // SAFETY: every Vulkan handle used here belongs to this processor and was created from
        // `self.device`, which is destroyed only in `Drop` after `device_wait_idle`. `fd` is
        // borrowed and open; it is duplicated (`try_clone_to_owned`) before it is handed to
        // Vulkan, which takes ownership of the duplicate on a successful `vkAllocateMemory` and
        // no other. Geometry and the fd's size are validated first, and every partly built
        // Vulkan object is released on the error path (the fn doc: nothing is analysed
        // unvalidated).
        unsafe {
            use std::os::fd::{AsRawFd, IntoRawFd};
            let raw_fd = fd.as_raw_fd();

            let need = dmabuf_frame_bytes(width, height, stride)?;
            if !stride.is_multiple_of(4) {
                // bufferRowLength is in texels; a stride that is not a whole
                // number of texels cannot be expressed to the copy.
                return Err(GpuError::Import(format!(
                    "dma-buf import: stride {stride} is not a multiple of 4"
                )));
            }

            let fd_size = libc::lseek(raw_fd, 0, libc::SEEK_END);
            if fd_size < 0 {
                return Err(GpuError::Import(format!(
                    "dma-buf import: cannot size fd: {}",
                    io::Error::last_os_error()
                )));
            }
            // Leave the offset where a dma-buf mmap/read expects it.
            libc::lseek(raw_fd, 0, libc::SEEK_SET);
            if need > fd_size as u64 {
                return Err(GpuError::Import(format!(
                    "dma-buf import: frame needs {need} bytes, fd has {fd_size}"
                )));
            }

            // --- Does the driver import dma-buf memory as a buffer at all? ---
            let ext_buf_info = vk::PhysicalDeviceExternalBufferInfo::default()
                .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut ext_buf_props = vk::ExternalBufferProperties::default();
            self.instance
                .get_physical_device_external_buffer_properties(
                    self.physical_device,
                    &ext_buf_info,
                    &mut ext_buf_props,
                );
            let feats = ext_buf_props
                .external_memory_properties
                .external_memory_features;
            if !feats.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE) {
                return Err(GpuError::Import(
                    "dma-buf import: driver does not import dma-buf as a buffer".into(),
                ));
            }
            let dedicated_only = feats.contains(vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY);

            // --- What the fd itself says it can be imported as. ---
            let efd = ash::khr::external_memory_fd::Device::new(&self.instance, &self.device);
            let mut fd_props = vk::MemoryFdPropertiesKHR::default();
            efd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                raw_fd,
                &mut fd_props,
            )
            .map_err(|e| {
                GpuError::Import(format!(
                    "dma-buf import: vkGetMemoryFdProperties: {e:?} (not a dma-buf?)"
                ))
            })?;

            // Owns the fd until Vulkan accepts it; owns each object until the
            // PrevFrame is built. Drop order is reverse of creation.
            struct Pending<'a> {
                dev: &'a ash::Device,
                fd: Option<std::os::fd::OwnedFd>,
                buffer: vk::Buffer,
                buf_mem: vk::DeviceMemory,
                image: vk::Image,
                img_mem: vk::DeviceMemory,
                view: vk::ImageView,
            }
            impl Drop for Pending<'_> {
                fn drop(&mut self) {
                    // Destroying/freeing VK_NULL_HANDLE is a legal no-op.
                    // SAFETY: this runs only on an early return before the
                    // `mem::forget` below, so no `PrevFrame` owns these handles. Each is
                    // null or was created from `dev` by this import and is destroyed
                    // here once; none was submitted to the GPU, since the import
                    // records no commands.
                    unsafe {
                        self.dev.destroy_image_view(self.view, None);
                        self.dev.destroy_image(self.image, None);
                        self.dev.free_memory(self.img_mem, None);
                        self.dev.destroy_buffer(self.buffer, None);
                        self.dev.free_memory(self.buf_mem, None);
                    }
                }
            }
            let mut p = Pending {
                dev: &self.device,
                fd: Some(fd.try_clone_to_owned()?),
                buffer: vk::Buffer::null(),
                buf_mem: vk::DeviceMemory::null(),
                image: vk::Image::null(),
                img_mem: vk::DeviceMemory::null(),
                view: vk::ImageView::null(),
            };

            // --- The buffer over the dma-buf. ---
            let mut ext_buf_ci = vk::ExternalMemoryBufferCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let buf_ci = vk::BufferCreateInfo::default()
                .size(need)
                .usage(vk::BufferUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .push_next(&mut ext_buf_ci);
            p.buffer = self.device.create_buffer(&buf_ci, None)?;
            let buf_reqs = self.device.get_buffer_memory_requirements(p.buffer);
            if buf_reqs.size > fd_size as u64 {
                return Err(GpuError::Import(format!(
                    "dma-buf import: driver needs {} bytes for the buffer, fd has {fd_size}",
                    buf_reqs.size
                )));
            }
            // The memory type comes from the fd, intersected with what the buffer
            // can live in. No DEVICE_LOCAL preference: an import is whatever the
            // exporter's memory is.
            let usable = fd_props.memory_type_bits & buf_reqs.memory_type_bits;
            if usable == 0 {
                return Err(GpuError::Import(format!(
                    "dma-buf import: no common memory type (fd {:#x}, buffer {:#x})",
                    fd_props.memory_type_bits, buf_reqs.memory_type_bits
                )));
            }
            let buf_mem_type = usable.trailing_zeros();

            let mut import_info = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(AsRawFd::as_raw_fd(p.fd.as_ref().unwrap()));
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(p.buffer);
            let mut alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(buf_reqs.size)
                .memory_type_index(buf_mem_type)
                .push_next(&mut import_info);
            if dedicated_only {
                alloc_info = alloc_info.push_next(&mut dedicated);
            }
            p.buf_mem = self.device.allocate_memory(&alloc_info, None)?;
            // Vulkan owns the fd now; closing it would be a double close.
            let _ = p.fd.take().unwrap().into_raw_fd();
            self.device.bind_buffer_memory(p.buffer, p.buf_mem, 0)?;

            // --- The pipeline image the compute stages read. Owned, OPTIMAL: ---
            // STORAGE for imageLoad, TRANSFER_DST for the ingest copy, and
            // TRANSFER_SRC because record_snapshot_copy copies out of it.
            let image_ci = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(
                    vk::ImageUsageFlags::STORAGE
                        | vk::ImageUsageFlags::TRANSFER_DST
                        | vk::ImageUsageFlags::TRANSFER_SRC,
                )
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED);
            p.image = self.device.create_image(&image_ci, None)?;
            let img_reqs = self.device.get_image_memory_requirements(p.image);
            let mem_props = self
                .instance
                .get_physical_device_memory_properties(self.physical_device);
            let img_mem_type = find_memory_type(
                &mem_props,
                img_reqs.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .or_else(|| {
                find_memory_type(
                    &mem_props,
                    img_reqs.memory_type_bits,
                    vk::MemoryPropertyFlags::empty(),
                )
            })
            .ok_or(GpuError::NoMemory(
                "no memory type for the dma-buf ingest image",
            ))?;
            let img_alloc = vk::MemoryAllocateInfo::default()
                .allocation_size(img_reqs.size)
                .memory_type_index(img_mem_type);
            p.img_mem = self.device.allocate_memory(&img_alloc, None)?;
            self.device.bind_image_memory(p.image, p.img_mem, 0)?;

            let view_ci = vk::ImageViewCreateInfo::default()
                .image(p.image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .components(vk::ComponentMapping {
                    r: vk::ComponentSwizzle::IDENTITY,
                    g: vk::ComponentSwizzle::IDENTITY,
                    b: vk::ComponentSwizzle::IDENTITY,
                    a: vk::ComponentSwizzle::IDENTITY,
                })
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            p.view = self.device.create_image_view(&view_ci, None)?;

            let frame = PrevFrame {
                image: p.image,
                memory: p.img_mem,
                view: p.view,
                layout: vk::ImageLayout::UNDEFINED,
                width,
                height,
                ingest: Some(BufferIngest {
                    buffer: p.buffer,
                    memory: p.buf_mem,
                    row_length_texels: stride / 4,
                }),
            };
            // Ownership moves to the PrevFrame; disarm the guard.
            #[allow(
                clippy::mem_forget,
                reason = "ownership moved into the PrevFrame; forgetting disarms the guard's Drop"
            )]
            std::mem::forget(p);
            Ok(frame)
        }
    }

    /// Record the acquisition of `current` into `cmd`, leaving it in GENERAL
    /// with SHADER_READ visible. Returns `true` when this recorded everything
    /// (dma-buf ingest); `false` when the image is host-written and the caller
    /// still needs its own PREINITIALIZED -> GENERAL barrier.
    pub(super) unsafe fn record_acquire_current(
        &self,
        cmd: vk::CommandBuffer,
        current: &PrevFrame,
    ) -> bool {
        // SAFETY: `cmd` is recording (the caller's contract); `current` is a live image owned
        // by the caller, and the barrier only changes its layout and access; every Vulkan
        // handle used here belongs to this processor and was created from `self.device`, which
        // is destroyed only in `Drop` after `device_wait_idle`; and the processor holds
        // `Cell`s, so it is `!Sync` and its queue, command buffer and fence are used by one
        // thread at a time, which is Vulkan's external-synchronisation rule.
        unsafe {
            let Some(ing) = current.ingest.as_ref() else {
                return false;
            };
            let range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            // 1. Take the buffer from the foreign producer; image -> TRANSFER_DST.
            let buf_acquire = [vk::BufferMemoryBarrier::default()
                .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                .dst_queue_family_index(self.queue_family_index)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                .buffer(ing.buffer)
                .offset(0)
                .size(vk::WHOLE_SIZE)];
            let to_dst = [vk::ImageMemoryBarrier::default()
                .old_layout(current.layout)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(current.image)
                .subresource_range(range)
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)];
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &buf_acquire,
                &to_dst,
            );
            // 2. The copy. bufferRowLength is the real stride, in texels.
            let region = [vk::BufferImageCopy::default()
                .buffer_offset(0)
                .buffer_row_length(ing.row_length_texels)
                .buffer_image_height(0)
                .image_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .image_extent(vk::Extent3D {
                    width: current.width,
                    height: current.height,
                    depth: 1,
                })];
            self.device.cmd_copy_buffer_to_image(
                cmd,
                ing.buffer,
                current.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &region,
            );
            // 3. Hand the image to the compute stages.
            let to_general = [vk::ImageMemoryBarrier::default()
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(current.image)
                .subresource_range(range)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)];
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &to_general,
            );
            true
        }
    }

    /// Destroy all Vulkan resources held by a `PrevFrame`.
    pub(super) unsafe fn destroy_prev_frame(&self, frame: PrevFrame) {
        // SAFETY: `frame` is owned by value, so each of its views, images, buffers and memories
        // is destroyed once, and the null handles of an unused field are legal no-ops; the
        // caller's contract is that the GPU is done with it (every frame waits on its fence,
        // and `Drop` calls `device_wait_idle` first); every Vulkan handle used here belongs to
        // this processor and was created from `self.device`, which is destroyed only in `Drop`
        // after `device_wait_idle`.
        unsafe {
            note_released();
            self.device.destroy_image_view(frame.view, None);
            self.device.destroy_image(frame.image, None);
            self.device.free_memory(frame.memory, None);
            if let Some(ing) = frame.ingest {
                self.device.destroy_buffer(ing.buffer, None);
                self.device.free_memory(ing.memory, None);
            }
        }
    }

    /// Upload BGRA pixels from CPU memory into a HOST_VISIBLE LINEAR STORAGE
    /// VkImage and return it as a `PrevFrame`. Mirrors `import_dmabuf` for the
    /// non-zero-copy capture path used when DMA-BUF import is unreliable
    /// (e.g. VKMS exporter → discrete-GPU importer: same-GPU + UMA works, but
    /// cross-device produces stale/scrambled content).
    ///
    /// The result is a transient image: the caller passes it to
    /// `process_frame_with_imported` and then calls `destroy_prev_frame`.
    pub(super) unsafe fn import_pixels(
        &self,
        pixels: &[u8],
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<PrevFrame, GpuError> {
        // SAFETY: every callee is an `unsafe fn` of this processor whose contract this fn's own
        // caller already upholds: the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule (`&self` here, so no other thread uses it during the
        // call), and every Vulkan handle used here belongs to this processor and was created
        // from `self.device`, which is destroyed only in `Drop` after `device_wait_idle`. The
        // returned image is transient and the caller destroys it with `destroy_prev_frame`;
        // `check_pixels` has validated the slice against the stride and height before it is
        // copied.
        unsafe {
            check_pixels(pixels, width, height, stride)?;
            let (frame, gpu_offset, gpu_row_pitch) = self.create_linear_image(width, height)?;
            // Every `?` below releases what exists so far (disarmed on success).
            let frame_guard = Defer::new(|| self.free_linear_image(&frame));

            // Map and memcpy row-by-row.
            let map_ptr = self.device.map_memory(
                frame.memory,
                0,
                vk::WHOLE_SIZE,
                vk::MemoryMapFlags::empty(),
            )? as *mut u8;
            copy_rows(
                pixels,
                stride as usize,
                map_ptr.add(gpu_offset),
                gpu_row_pitch,
                width,
                0..height,
            );
            self.device.unmap_memory(frame.memory);
            frame_guard.disarm();
            Ok(frame)
        }
    }

    /// Release what [`create_linear_image`](Self::create_linear_image) made.
    unsafe fn free_linear_image(&self, f: &PrevFrame) {
        // SAFETY: `f` came from `create_linear_image`, so its handles are live and not yet
        // freed, or null (a legal no-op); the caller's contract is that the GPU is done with
        // the image; every Vulkan handle used here belongs to this processor and was created
        // from `self.device`, which is destroyed only in `Drop` after `device_wait_idle`.
        unsafe {
            self.device.destroy_image_view(f.view, None);
            self.device.destroy_image(f.image, None);
            self.device.free_memory(f.memory, None);
        }
    }

    /// A HOST_VISIBLE | HOST_COHERENT LINEAR STORAGE `B8G8R8A8_UNORM` image
    /// with its view, in `PREINITIALIZED`, plus the byte offset of row 0 and
    /// the row pitch the driver chose (LINEAR images may pad rows). Nothing is
    /// mapped or written.
    unsafe fn create_linear_image(
        &self,
        width: u32,
        height: u32,
    ) -> Result<(PrevFrame, usize, usize), GpuError> {
        // SAFETY: every Vulkan handle used here belongs to this processor and was created from
        // `self.device`, which is destroyed only in `Drop` after `device_wait_idle`. Each
        // object is created from `CreateInfo`s built here; the image and its memory sit behind
        // scope guards (`Defer`) that release them on any early `?`, and the guards are
        // disarmed only once the result owns the handles. The memory type comes from the
        // image's `memory_type_bits`, and the memory is bound once, at offset 0, to the image
        // it was sized for.
        unsafe {
            // Create LINEAR STORAGE image first so we can query its real row pitch.
            let image_ci = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::LINEAR)
                .usage(vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::PREINITIALIZED);
            let image = self.device.create_image(&image_ci, None)?;
            // Every `?` below releases what exists so far (disarmed on success).
            let image_guard = Defer::new(|| self.device.destroy_image(image, None));

            let mem_reqs = self.device.get_image_memory_requirements(image);
            let mem_props = self
                .instance
                .get_physical_device_memory_properties(self.physical_device);

            let mem_type = find_memory_type(
                &mem_props,
                mem_reqs.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .ok_or(GpuError::NoMemory(
                "no HOST_VISIBLE+HOST_COHERENT memory type for LINEAR STORAGE image",
            ))?;

            let alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(mem_reqs.size)
                .memory_type_index(mem_type);
            let memory = self.device.allocate_memory(&alloc_info, None)?;
            let memory_guard = Defer::new(|| self.device.free_memory(memory, None));
            self.device.bind_image_memory(image, memory, 0)?;
            fail_point("import_pixels:map")?;

            // Query subresource layout so we can copy row-by-row at the GPU's
            // expected row pitch.
            let subresource = vk::ImageSubresource::default()
                .aspect_mask(vk::ImageAspectFlags::COLOR)
                .mip_level(0)
                .array_layer(0);
            let sl = self.device.get_image_subresource_layout(image, subresource);

            // Create VkImageView.
            let view_ci = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .components(vk::ComponentMapping {
                    r: vk::ComponentSwizzle::IDENTITY,
                    g: vk::ComponentSwizzle::IDENTITY,
                    b: vk::ComponentSwizzle::IDENTITY,
                    a: vk::ComponentSwizzle::IDENTITY,
                })
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            let view = self.device.create_image_view(&view_ci, None)?;
            image_guard.disarm();
            memory_guard.disarm();

            Ok((
                PrevFrame {
                    image,
                    memory,
                    view,
                    layout: vk::ImageLayout::PREINITIALIZED,
                    width,
                    height,
                    ingest: None,
                },
                sl.offset as usize,
                sl.row_pitch as usize,
            ))
        }
    }

    /// Allocate an own (non-DMA-BUF, DEVICE_LOCAL) `B8G8R8A8_UNORM` image used
    /// as the persistent "previous frame" snapshot for SAD comparison.
    ///
    /// Why this exists: the live framebuffer exported via PRIME has unstable
    /// memory semantics — every `import_dmabuf()` call returns VkImages backed
    /// by the SAME physical memory (the active scanout buffer that Xorg/KMS
    /// keeps writing to). Using one of those imports as `prev_image` makes
    /// SAD compare two views of the SAME bytes at SAME instant → SAD always 0
    /// → no dirty tiles ever detected. We instead `cmdCopyImage(current →
    /// prev_snapshot)` after each frame to capture a true point-in-time
    /// snapshot independent of the live FB.
    pub(super) unsafe fn allocate_owned_image(
        &self,
        width: u32,
        height: u32,
    ) -> Result<PrevFrame, GpuError> {
        // SAFETY: every Vulkan handle used here belongs to this processor and was created from
        // `self.device`, which is destroyed only in `Drop` after `device_wait_idle`. Each
        // object is created from `CreateInfo`s built here; the image and its memory sit behind
        // scope guards (`Defer`) that release them on any early `?`, and the guards are
        // disarmed only once the result owns the handles. The memory type comes from the
        // image's `memory_type_bits`, and the memory is bound once, at offset 0, to the image
        // it was sized for.
        unsafe {
            // STORAGE so SAD shader can imageLoad; TRANSFER_DST so we can
            // cmdCopyImage from the imported DMA-BUF into it; OPTIMAL tiling
            // for best read perf (we never CPU-map this image).
            let image_ci = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::OPTIMAL)
                .usage(
                    vk::ImageUsageFlags::STORAGE
                        | vk::ImageUsageFlags::TRANSFER_DST
                        | vk::ImageUsageFlags::TRANSFER_SRC,
                )
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED);

            let image = self.device.create_image(&image_ci, None)?;
            let image_guard = Defer::new(|| self.device.destroy_image(image, None));
            let mem_reqs = self.device.get_image_memory_requirements(image);

            let mem_props = self
                .instance
                .get_physical_device_memory_properties(self.physical_device);
            let mem_type = find_memory_type(
                &mem_props,
                mem_reqs.memory_type_bits,
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )
            .or_else(|| {
                find_memory_type(
                    &mem_props,
                    mem_reqs.memory_type_bits,
                    vk::MemoryPropertyFlags::empty(),
                )
            })
            .ok_or(GpuError::NoMemory(
                "no suitable memory type for owned snapshot image",
            ))?;

            let alloc_info = vk::MemoryAllocateInfo::default()
                .allocation_size(mem_reqs.size)
                .memory_type_index(mem_type);
            let memory = self.device.allocate_memory(&alloc_info, None)?;
            let memory_guard = Defer::new(|| self.device.free_memory(memory, None));
            fail_point("allocate_owned_image:bind")?;
            self.device.bind_image_memory(image, memory, 0)?;

            let view_ci = vk::ImageViewCreateInfo::default()
                .image(image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(vk::Format::B8G8R8A8_UNORM)
                .components(vk::ComponentMapping {
                    r: vk::ComponentSwizzle::IDENTITY,
                    g: vk::ComponentSwizzle::IDENTITY,
                    b: vk::ComponentSwizzle::IDENTITY,
                    a: vk::ComponentSwizzle::IDENTITY,
                })
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            let view = self.device.create_image_view(&view_ci, None)?;
            image_guard.disarm();
            memory_guard.disarm();

            Ok(PrevFrame {
                image,
                memory,
                view,
                layout: vk::ImageLayout::UNDEFINED,
                width,
                height,
                ingest: None,
            })
        }
    }

    /// Generic compute-stage recorder shared by every `run_*_stage`.
    ///
    /// Allocates one descriptor set from the shared pool, writes
    /// `bindings` (index == binding number) in a single
    /// `update_descriptor_sets`, binds the pipeline and set, pushes `push`
    /// as raw `u32` words at offset 0 (skipped when empty), then dispatches.
    ///
    /// # Safety
    ///
    /// Same contract as the wrappers: `cmd` is recording, image views are
    /// in `GENERAL`, and the returned guard outlives `wait_for_fences`.
    unsafe fn record_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        stage: &ComputeStage,
        bindings: &[StageBinding],
        push: &[u32],
        dispatch: StageDispatch<'_>,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            debug_assert!(bindings.len() <= MAX_STAGE_BINDINGS);
            // Allocate one descriptor set from the pool. The returned guard frees
            // it on drop, ensuring the bounded pool doesn't leak on early-exit.
            let set_layouts = [stage.dsl];
            let ds_alloc = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(self.descriptor_pool)
                .set_layouts(&set_layouts);
            let guard = ScopedDescriptorSets {
                device: &self.device,
                pool: self.descriptor_pool,
                sets: self.device.allocate_descriptor_sets(&ds_alloc)?,
            };
            let ds = guard.sets[0];

            let mut image_infos = [vk::DescriptorImageInfo::default(); MAX_STAGE_BINDINGS];
            let mut buffer_infos = [vk::DescriptorBufferInfo::default(); MAX_STAGE_BINDINGS];
            for (i, b) in bindings.iter().enumerate() {
                match *b {
                    StageBinding::Image(view) => {
                        image_infos[i] = vk::DescriptorImageInfo::default()
                            .image_view(view)
                            .image_layout(vk::ImageLayout::GENERAL);
                    }
                    StageBinding::Buffer(buffer) => {
                        buffer_infos[i] = vk::DescriptorBufferInfo::default()
                            .buffer(buffer)
                            .offset(0)
                            .range(vk::WHOLE_SIZE);
                    }
                }
            }
            let mut writes = [vk::WriteDescriptorSet::default(); MAX_STAGE_BINDINGS];
            for (i, b) in bindings.iter().enumerate() {
                let w = vk::WriteDescriptorSet::default()
                    .dst_set(ds)
                    .dst_binding(i as u32);
                writes[i] = match *b {
                    StageBinding::Image(_) => w
                        .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                        .image_info(std::slice::from_ref(&image_infos[i])),
                    StageBinding::Buffer(_) => w
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(std::slice::from_ref(&buffer_infos[i])),
                };
            }
            self.device
                .update_descriptor_sets(&writes[..bindings.len()], &[]);

            // Bind + push + dispatch.
            self.device
                .cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, stage.pipeline);
            self.device.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                stage.layout,
                0,
                &[ds],
                &[],
            );
            if !push.is_empty() {
                let push_bytes =
                    std::slice::from_raw_parts(push.as_ptr() as *const u8, size_of_val(push));
                self.device.cmd_push_constants(
                    cmd,
                    stage.layout,
                    vk::ShaderStageFlags::COMPUTE,
                    0,
                    push_bytes,
                );
            }
            match dispatch {
                StageDispatch::Direct(x, y, z) => self.device.cmd_dispatch(cmd, x, y, z),
                StageDispatch::Runs {
                    cols,
                    runs,
                    unit,
                    limit,
                } => {
                    for &(first, count) in runs {
                        let base = first * unit;
                        let n = (count * unit).min(limit.saturating_sub(base));
                        if n > 0 {
                            self.device.cmd_dispatch_base(cmd, 0, base, 0, cols, n, 1);
                        }
                    }
                }
                StageDispatch::Indirect(buffer) => {
                    self.device.cmd_dispatch_indirect(cmd, buffer, 0)
                }
            }

            Ok(guard)
        }
    }

    /// SAD (Sum of Absolute Differences) compute dispatch.
    ///
    /// Reads the current frame image (binding 0) and the previous-frame
    /// owned-image snapshot (binding 1), writes per-tile SAD scores to
    /// the SAD output buffer (binding 2). Push constants are
    /// `[width, height, cols]` (12 bytes).
    ///
    /// Caller must invoke `cmd_pipeline_barrier` AFTER this call to make
    /// the SAD output buffer visible to downstream stages.
    ///
    /// # Safety
    ///
    /// Caller must ensure: `cmd` is currently recording; the image views
    /// passed are in `vk::ImageLayout::GENERAL` and remain valid for the
    /// duration of the recording; the workgroup count `(cols, rows, 1)`
    /// matches the SAD shader's expected dispatch shape; and the returned
    /// guard is held alive until `wait_for_fences` returns for the command
    /// buffer containing this dispatch — dropping it earlier returns the
    /// descriptor set to the pool while the GPU is still using it.
    unsafe fn run_sad_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        current_view: vk::ImageView,
        prev_view: vk::ImageView,
        push_constants: &[u32],
        dispatch: StageDispatch<'_>,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            self.record_stage(
                cmd,
                &self.sad,
                &[
                    StageBinding::Image(current_view),
                    StageBinding::Image(prev_view),
                    StageBinding::Buffer(self.sad_buf.buffer),
                ],
                push_constants,
                dispatch,
            )
        }
    }

    /// NV12 (BGRA → NV12) compute dispatch.
    ///
    /// Reads the current frame image (binding 0, STORAGE_IMAGE), writes
    /// to the NV12 HOST_VISIBLE output buffer (binding 1, STORAGE_BUFFER).
    /// Push constants are `[width, height, y_stride, uv_offset, uv_stride]`
    /// (20 bytes).
    ///
    /// Caller must invoke `cmd_pipeline_barrier` AFTER this call to make
    /// the NV12 buffer's HOST_VISIBLE memory writes visible to the host
    /// (HOST_READ access for the readback).
    ///
    /// # Safety
    ///
    /// Caller must ensure: `cmd` is currently recording; `current_view` is
    /// in `vk::ImageLayout::GENERAL`; `nv12_buffer` is bound to memory and
    /// sized for `width * height + uv_offset + (width * height / 2)` bytes;
    /// the workgroup count matches the shader's half-resolution NV12
    /// dispatch shape; and the returned guard is held alive until
    /// `wait_for_fences` returns for the command buffer (dropping it
    /// earlier returns the descriptor set to the pool while the GPU is
    /// still using it).
    unsafe fn run_nv12_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        current_view: vk::ImageView,
        nv12_buffer: vk::Buffer,
        push_constants: &[u32],
        dispatch: StageDispatch<'_>,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            // NV12 shader: workgroup = 2x2 pixels, dispatch = (width/2, height/2, 1)
            self.record_stage(
                cmd,
                &self.nv12,
                &[
                    StageBinding::Image(current_view),
                    StageBinding::Buffer(nv12_buffer),
                ],
                push_constants,
                dispatch,
            )
        }
    }

    /// Per-tile color analysis compute dispatch.
    ///
    /// Reads the current frame image (binding 0, STORAGE_IMAGE), writes
    /// per-tile `TileAnalysis` entries to the analysis buffer (binding 1,
    /// STORAGE_BUFFER). Push constants are `[width, height, cols]` (12 bytes).
    ///
    /// Caller must invoke `cmd_pipeline_barrier` AFTER this call to make
    /// the analysis buffer visible to downstream stages (palrle_compact /
    /// palette_fold) or to the host (HOST_READ on the persistent mapped
    /// pointer).
    ///
    /// # Safety
    ///
    /// Caller must ensure: `cmd` is recording; `current_view` is in GENERAL
    /// layout; workgroup count is `(cols, rows, 1)` (one workgroup per
    /// tile); and the returned guard is held alive until `wait_for_fences`
    /// returns for the command buffer (dropping it earlier returns the
    /// descriptor set to the pool while the GPU is still using it).
    unsafe fn run_analysis_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        current_view: vk::ImageView,
        push_constants: &[u32],
        dispatch: StageDispatch<'_>,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            self.record_stage(
                cmd,
                &self.analysis,
                &[
                    StageBinding::Image(current_view),
                    StageBinding::Buffer(self.analysis_buf.buffer),
                ],
                push_constants,
                dispatch,
            )
        }
    }

    /// PalRLE compact compute dispatch.
    ///
    /// Reads SAD output (binding 0, STORAGE_BUFFER) and tile analysis
    /// (binding 1, STORAGE_BUFFER); writes the compact list of
    /// PalRLE-feasible tile indices (binding 2) and the compact count
    /// (binding 3). Push constants are `[cols, rows, dirty_threshold]`.
    ///
    /// Caller must invoke `cmd_pipeline_barrier` AFTER this call so that
    /// the compact list and count buffers are visible to the downstream
    /// `palrle_indirect_args` and `palette_fold` stages.
    ///
    /// # Safety
    ///
    /// Caller must ensure: `cmd` is recording; the SAD and analysis buffers
    /// are populated and made visible via a preceding barrier (or were
    /// reset/zeroed appropriately); workgroup count `(cols * rows, 1, 1)`
    /// matches the shader's per-tile dispatch implementation; and the returned
    /// guard is held alive until `wait_for_fences` returns for the command
    /// buffer (dropping it earlier returns the descriptor set to the pool
    /// while the GPU is still using it).
    unsafe fn run_palrle_compact_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        push_constants: &[u32],
        workgroups: (u32, u32, u32),
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            self.record_stage(
                cmd,
                &self.palrle_compact,
                &[
                    StageBinding::Buffer(self.sad_buf.buffer),
                    StageBinding::Buffer(self.analysis_buf.buffer),
                    StageBinding::Buffer(self.palrle_compact_list.buffer),
                    StageBinding::Buffer(self.palrle_compact_count.buffer),
                ],
                push_constants,
                StageDispatch::Direct(workgroups.0, workgroups.1, workgroups.2),
            )
        }
    }

    /// Cdf53 compact compute dispatch (Stage 4a).
    ///
    /// Reads sad_buffer + analysis_buffer; writes cdf53_compact_list_buffer +
    /// cdf53_compact_count_buffer. Predicate: dirty (SAD > threshold) AND
    /// unique_colors > 16 AND unique_colors != unknown_sentinel.
    ///
    /// Mirrors run_palrle_compact_stage but uses the cdf53_compact pipeline.
    ///
    /// # Safety
    ///
    /// `cmd` is recording; the SAD and analysis buffers are populated and made
    /// visible by a barrier; `cdf53_compact_count_buffer` was zeroed and that
    /// fill barriered to `COMPUTE_SHADER` before this dispatch (the shader
    /// takes its list slot from an `atomicAdd` on it); `cols * rows` is at most
    /// `max_tiles`, the size of the SAD, analysis and list buffers; and the
    /// returned guard is held alive until `wait_for_fences` returns.
    unsafe fn run_cdf53_compact_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        push_constants: &[u32],
        workgroups: (u32, u32, u32),
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule (the contract is the same as
        // `run_palrle_compact_stage`'s, on the cdf53 compact pipeline)
        unsafe {
            self.record_stage(
                cmd,
                &self.cdf53_compact,
                &[
                    StageBinding::Buffer(self.sad_buf.buffer),
                    StageBinding::Buffer(self.analysis_buf.buffer),
                    StageBinding::Buffer(self.cdf53_compact_list_buffer),
                    StageBinding::Buffer(self.cdf53_compact_count_buffer),
                ],
                push_constants,
                StageDispatch::Direct(workgroups.0, workgroups.1, workgroups.2),
            )
        }
    }

    /// PalRLE indirect-args compute dispatch (builds the dispatch params
    /// for the pal_rle_index stage from the compact count).
    ///
    /// Reads the compact count (binding 0, STORAGE_BUFFER); writes
    /// indirect dispatch args (binding 1, STORAGE_BUFFER). No push
    /// constants. Workgroups `(1, 1, 1)` (single-workgroup transform).
    ///
    /// Caller must invoke `cmd_pipeline_barrier` AFTER this call so the
    /// indirect-args buffer is visible to the subsequent
    /// `cmd_dispatch_indirect` consumer (`pal_rle_index`).
    ///
    /// # Safety
    ///
    /// Caller must ensure: `cmd` is recording; the compact count buffer
    /// has been populated by a preceding palrle_compact dispatch and a
    /// barrier; the indirect args buffer is bound to memory; and the
    /// returned guard is held alive until `wait_for_fences` returns for
    /// the command buffer (dropping it earlier returns the descriptor set
    /// to the pool while the GPU is still using it).
    unsafe fn run_palrle_indirect_args_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            self.record_stage(
                cmd,
                &self.palrle_indirect_args,
                &[
                    StageBinding::Buffer(self.palrle_compact_count.buffer),
                    StageBinding::Buffer(self.palrle_indirect_args_buf.buffer),
                ],
                &[],
                StageDispatch::Direct(1, 1, 1),
            )
        }
    }

    /// Stage 4b — cdf53 indirect-args writer.
    ///
    /// Reads `cdf53_compact_count_buffer` (binding 0) and writes the
    /// vkCmdDispatchIndirect args `(count, 1, 1)` to `cdf53_dispatch_args_buffer`
    /// (binding 1). Dispatch is always (1, 1, 1): one thread sets the three u32s.
    ///
    /// Caller must have issued a SHADER_WRITE → SHADER_READ barrier on
    /// `cdf53_compact_count_buffer` before calling this (the post-cdf53_compact
    /// barrier covers this). Caller must issue a SHADER_WRITE →
    /// INDIRECT_COMMAND_READ barrier on `cdf53_dispatch_args_buffer` after
    /// returning.
    ///
    /// # Safety
    ///
    /// Caller must ensure: `cmd` is recording; `cdf53_compact_count_buffer`
    /// has been written and barriered; the returned guard is held alive until
    /// `wait_for_fences` returns.
    unsafe fn run_cdf53_indirect_args_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            self.record_stage(
                cmd,
                &self.cdf53_indirect_args,
                &[
                    StageBinding::Buffer(self.cdf53_compact_count_buffer),
                    StageBinding::Buffer(self.cdf53_dispatch_args.buffer),
                ],
                &[],
                StageDispatch::Direct(1, 1, 1),
            )
        }
    }

    /// Stage 2a — palette fold compute dispatch (builds the per-frame
    /// palette set by merging duplicate tile palettes).
    ///
    /// Six STORAGE_BUFFER bindings: tile analysis (0 r/o), compact list
    /// (1 r/o), frame_palette_set (2 r/w), frame_palette_count (3 r/w),
    /// hash_table scratch (4 r/w), per_tile_frame_palette_id (5 r/w).
    /// No push constants.
    ///
    /// Uses `cmd_dispatch_indirect` reading from
    /// `self.palrle_indirect_args_buf.buffer` at offset 0 (the workgroup
    /// count is determined at runtime by the palrle_indirect_args stage,
    /// not at record time — there is no fixed `(x, y, z)` tuple).
    ///
    /// Caller must invoke `cmd_pipeline_barrier` AFTER this call so the
    /// subsequent palette_subset_fold stages and the host-readback can
    /// see the writes to frame_palette_set / frame_palette_count /
    /// per_tile_frame_palette_id.
    ///
    /// # Safety
    ///
    /// Caller must ensure: `cmd` is recording; preceding stages have
    /// populated `analysis_buffer` and `palrle_compact_list_buffer` (with
    /// barriers); `hash_table_buffer` has been cleared earlier in the
    /// command buffer (`vkCmdFillBuffer`); `palrle_indirect_args_buffer`
    /// has been populated by `run_palrle_indirect_args_stage` and barriered
    /// for `INDIRECT_COMMAND_READ`; and the returned guard is held
    /// alive until `wait_for_fences` returns for the command buffer
    /// (dropping it earlier returns the descriptor set to the pool while
    /// the GPU is still using it).
    unsafe fn run_palette_fold_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            // palrle_indirect_args_buffer already barriered for INDIRECT_COMMAND_READ
            // by the Stage 1.5b barrier in the orchestrator.
            self.record_stage(
                cmd,
                &self.palette_fold,
                &[
                    StageBinding::Buffer(self.analysis_buf.buffer),
                    StageBinding::Buffer(self.palrle_compact_list.buffer),
                    StageBinding::Buffer(self.frame_palette_set.buffer),
                    StageBinding::Buffer(self.frame_palette_count.buffer),
                    StageBinding::Buffer(self.hash_table.buffer),
                    StageBinding::Buffer(self.per_tile_frame_palette_id.buffer),
                ],
                &[],
                StageDispatch::Indirect(self.palrle_indirect_args_buf.buffer),
            )
        }
    }

    /// Stage 2b init — zero out the `folded_into` array to the default-self
    /// sentinel before the subset-fold scan.
    ///
    /// Single STORAGE_BUFFER binding: `folded_into_buffer` at binding 0.
    /// No push constants.
    ///
    /// Caller must invoke `cmd_pipeline_barrier` AFTER this call so the
    /// folded_into writes are visible to the subsequent
    /// `palette_subset_fold` stage.
    ///
    /// # Safety
    ///
    /// Caller must ensure: `cmd` is recording; `folded_into_buffer` is
    /// bound to memory; the workgroup count provided initializes every
    /// `PALETTE_HASH_SLOTS` entry (consult the shader's `@workgroup_size`
    /// attribute); and the returned guard is held alive until
    /// `wait_for_fences` returns for the command buffer (dropping it
    /// earlier returns the descriptor set to the pool while the GPU is
    /// still using it).
    unsafe fn run_palette_subset_fold_init_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        workgroups: (u32, u32, u32),
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            self.record_stage(
                cmd,
                &self.palette_subset_fold_init,
                &[StageBinding::Buffer(self.folded_into.buffer)],
                &[],
                StageDispatch::Direct(workgroups.0, workgroups.1, workgroups.2),
            )
        }
    }

    /// Stage 2b — palette subset-fold compute dispatch (resolves subset
    /// palettes into their containing supersets).
    ///
    /// Two STORAGE_BUFFER bindings: frame_palette_set (0, r/o),
    /// folded_into (1, r/w). No push constants.
    ///
    /// Caller must invoke `cmd_pipeline_barrier` AFTER this call so the
    /// folded_into writes are visible to the subsequent pal_rle_index
    /// stage and to the host-readback.
    ///
    /// # Safety
    ///
    /// Caller must ensure: `cmd` is recording; `frame_palette_set_buffer`
    /// is populated by preceding palette_fold + barrier;
    /// palette_subset_fold_init has run earlier and a barrier makes its
    /// writes visible; and the returned guard is held alive until
    /// `wait_for_fences` returns for the command buffer.
    unsafe fn run_palette_subset_fold_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            // One workgroup per palette slot so each slot evaluates its own row.
            self.record_stage(
                cmd,
                &self.palette_subset_fold,
                &[
                    StageBinding::Buffer(self.frame_palette_set.buffer),
                    StageBinding::Buffer(self.folded_into.buffer),
                ],
                &[],
                StageDispatch::Direct(PALETTE_HASH_SLOTS as u32, 1, 1),
            )
        }
    }

    /// Stage 3 — pal_rle_index compute dispatch (emits the nibble-packed
    /// index buffer for each PalRLE-feasible tile).
    ///
    /// Bindings: current frame (0, STORAGE_IMAGE r/o), compact_list (1,
    /// STORAGE_BUFFER r/o), frame_palette_set (2, r/o),
    /// per_tile_frame_palette_id (3, r/o), folded_into (4, r/o),
    /// index_buffer (5, r/w). Push constants `[cols]` (4 bytes).
    ///
    /// Uses `cmd_dispatch_indirect` against
    /// `self.palrle_indirect_args_buf.buffer` at offset 0 — the workgroup count
    /// was computed at runtime by the preceding palrle_indirect_args stage.
    ///
    /// Caller must invoke `cmd_pipeline_barrier` AFTER this call so the
    /// index_buffer writes are visible to the host-readback.
    ///
    /// # Safety
    ///
    /// Caller must ensure: `cmd` is recording; `current_view` is in
    /// `vk::ImageLayout::GENERAL`; preceding stages (compact, fold,
    /// subset_fold) have populated their outputs with barriers; the
    /// indirect-args buffer holds a valid `(group_x, group_y, group_z)`
    /// triple at offset 0; and the returned guard is held alive until
    /// `wait_for_fences` returns for the command buffer.
    unsafe fn run_pal_rle_index_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        current_view: vk::ImageView,
        push_constants: &[u32],
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            // palrle_indirect_args_buffer already barriered for INDIRECT_COMMAND_READ
            // by the preceding palrle_indirect_args stage barrier in the orchestrator.
            self.record_stage(
                cmd,
                &self.pal_rle_index,
                &[
                    StageBinding::Image(current_view),
                    StageBinding::Buffer(self.palrle_compact_list.buffer),
                    StageBinding::Buffer(self.frame_palette_set.buffer),
                    StageBinding::Buffer(self.per_tile_frame_palette_id.buffer),
                    StageBinding::Buffer(self.folded_into.buffer),
                    StageBinding::Buffer(self.index.buffer),
                ],
                push_constants,
                StageDispatch::Indirect(self.palrle_indirect_args_buf.buffer),
            )
        }
    }

    /// Stage 4c, forward-only variant (the `cdf53-diag` comparison and the
    /// forward gate; not run in production) — CDF 5/3 forward wavelet, all three
    /// levels in one dispatch.
    ///
    /// One 96-invocation workgroup per list slot (`cdf53_encode.comp`,
    /// forward-only variant): reads the frame image and `list_buffer`,
    /// writes `CDF53_TOTAL_COEFFS` i32 coefficients per slot into
    /// `coeff_buffer`, in the layout `cdf53::forward` produces. Used for the
    /// frame's compact list (indirect), the escalation list and the fallback
    /// tiles (direct).
    ///
    /// # Safety
    ///
    /// Caller must:
    ///   - Ensure `current_view` is in `GENERAL` layout.
    ///   - For `StageDispatch::Indirect`, ensure the args buffer is barriered
    ///     for `INDIRECT_COMMAND_READ`.
    ///   - Add a SHADER_WRITE → HOST_READ barrier on `coeff_buffer` before
    ///     the host reads it.
    ///   - Hold the returned guard alive until after `wait_for_fences`.
    #[allow(
        clippy::too_many_arguments,
        reason = "the stage takes the frame's whole recording state; a struct for one private helper would only rename the arguments"
    )]
    // Diag builds only for now; the GPU-time measurement widens this to test builds.
    #[cfg(feature = "cdf53-diag")]
    unsafe fn run_cdf53_forward_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        current_view: vk::ImageView,
        cols: u32,
        rows: u32,
        list_buffer: vk::Buffer,
        coeff_buffer: vk::Buffer,
        dispatch: StageDispatch<'_>,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; the descriptor set comes from the processor's pool, the pipeline
        // and buffers from `self`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule; the caller's contract also covers the indirect-args
        // barrier and the host-read barrier on `coeff_buffer` that this fn's doc lists.
        unsafe {
            self.record_stage(
                cmd,
                &self.cdf53_forward,
                &[
                    StageBinding::Image(current_view),
                    StageBinding::Buffer(list_buffer),
                    StageBinding::Buffer(coeff_buffer),
                ],
                &[cols, rows],
                dispatch,
            )
        }
    }

    /// Stage 4c, encode variant: the whole of `cdf53::encode_passes_sparse` on
    /// the GPU. One 96-invocation workgroup per list slot (`cdf53_encode.comp`,
    /// the `_sg` or `_wg` variant by `encoder`) reads the frame image and
    /// `list_buffer` and writes the tile's payload, a record and the shared byte
    /// counter into `out`. Zeroes `out`'s counter first (a fill and a barrier)
    /// when `zero_used`; the frame's dirty list passes `false` because
    /// `record_cdf53_compact` zeroed it in its own fill. Ends with a `SHADER_WRITE` to `HOST_READ` barrier on all three of
    /// `out`'s buffers.
    ///
    /// # Safety
    ///
    /// Caller must:
    ///   - Ensure `current_view` is in `GENERAL` layout.
    ///   - For `StageDispatch::Indirect`, ensure the args buffer is barriered
    ///     for `INDIRECT_COMMAND_READ`, and that `list_buffer` is barriered
    ///     for `SHADER_READ`.
    ///   - Hold the returned guard alive until after `wait_for_fences`.
    ///   - Read `out` on the host only after that wait.
    #[allow(
        clippy::too_many_arguments,
        reason = "the stage takes the frame's whole recording state; a struct for one private helper would only rename the arguments"
    )]
    unsafe fn run_cdf53_encode_stage<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        encoder: Cdf53Encoder,
        current_view: vk::ImageView,
        cols: u32,
        rows: u32,
        list_buffer: vk::Buffer,
        out: &Cdf53Out,
        zero_used: bool,
        dispatch: StageDispatch<'_>,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it names the
        // recording state of `cmd`, the layouts and barriers the inputs need, and how long the
        // returned guard must live); every Vulkan handle used here belongs to this processor
        // and was created from `self.device`, which is destroyed only in `Drop` after
        // `device_wait_idle`; `out`'s buffers are the processor's own persistent allocations
        // (the fill, when `zero_used`, covers the 4 bytes of `used`, which was made `TRANSFER_DST`; with `zero_used` false the caller zeroed it, and barriered it for the shader, earlier in the same command buffer); the
        // processor holds `Cell`s, so it is `!Sync` and its queue, command buffer and fence
        // are used by one thread at a time, which is Vulkan's external-synchronisation rule.
        unsafe {
            let stage = match encoder {
                Cdf53Encoder::Subgroup => self.cdf53_encode_sg.as_ref().ok_or_else(|| {
                    GpuError::Cdf53Encode("the subgroup encode pipeline was not built".into())
                })?,
                Cdf53Encoder::Workgroup => &self.cdf53_encode_wg,
            };
            if zero_used {
                self.device.cmd_fill_buffer(cmd, out.used.buffer, 0, 4, 0);
                let zeroed = buf_barrier(
                    out.used.buffer,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                    vk::WHOLE_SIZE,
                );
                self.device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    std::slice::from_ref(&zeroed),
                    &[],
                );
            }
            let guard = self.record_stage(
                cmd,
                stage,
                &[
                    StageBinding::Image(current_view),
                    StageBinding::Buffer(list_buffer),
                    StageBinding::Buffer(out.payload.buffer),
                    StageBinding::Buffer(out.records.buffer),
                    StageBinding::Buffer(out.used.buffer),
                ],
                &[cols, rows, out.cap_bytes()],
                dispatch,
            )?;
            let to_host = [out.payload.buffer, out.records.buffer, out.used.buffer].map(|b| {
                buf_barrier(
                    b,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::HOST_READ,
                    vk::WHOLE_SIZE,
                )
            });
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[],
                &to_host,
                &[],
            );
            Ok(guard)
        }
    }

    /// Snapshot copy: `current_image` (GENERAL) -> `dst_image`, then restore
    /// both to GENERAL: `dst_image` for the next frame's SAD pass, and
    /// `current_image` because it may outlive the frame as the screen of an
    /// unchanged tick, which takes it in GENERAL. Must be recorded
    /// after every shader dispatch that reads `current_image`.
    ///
    /// Only the first-frame path (and only when it commits) uses this: it
    /// seeds the whole reference from the freshly allocated snapshot
    /// (UNDEFINED, empty access: no prior access to wait on). Steady state does
    /// not copy: the SAD shader advances the reference tile by tile.
    ///
    /// # Safety
    ///
    /// `cmd` is recording and both images are valid for this device.
    unsafe fn record_snapshot_copy(
        &self,
        cmd: vk::CommandBuffer,
        current_image: vk::Image,
        dst_image: vk::Image,
        width: u32,
        height: u32,
    ) {
        // SAFETY: `cmd` is recording and both images are valid for this device (this fn's
        // contract); every Vulkan handle used here belongs to this processor and was created
        // from `self.device`, which is destroyed only in `Drop` after `device_wait_idle`; the
        // copy and its barriers are recorded, not executed, and the processor holds `Cell`s, so
        // it is `!Sync` and its queue, command buffer and fence are used by one thread at a
        // time, which is Vulkan's external-synchronisation rule.
        unsafe {
            let subresource_range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let copy_barriers = [
                // current: SHADER_READ → TRANSFER_READ
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(current_image)
                    .subresource_range(subresource_range)
                    .src_access_mask(vk::AccessFlags::SHADER_READ)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ),
                // dst: UNDEFINED, no prior access → TRANSFER_WRITE
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(dst_image)
                    .subresource_range(subresource_range)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE),
            ];
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &copy_barriers,
            );

            let copy_region = [vk::ImageCopy::default()
                .src_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .src_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                .dst_subresource(vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                })
                .dst_offset(vk::Offset3D { x: 0, y: 0, z: 0 })
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })];
            self.device.cmd_copy_image(
                cmd,
                current_image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                dst_image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &copy_region,
            );

            // Restore the destination to GENERAL for the next frame's SAD pass,
            // and the source for the unchanged ticks that may read it.
            let post_copy_barrier = [
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(dst_image)
                    .subresource_range(subresource_range)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE),
                vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(current_image)
                    .subresource_range(subresource_range)
                    .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ),
            ];
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &post_copy_barrier,
            );
        }
    }

    /// Final barriers making every output buffer visible to the host:
    /// SAD, NV12, analysis, palrle compact list + count, Stage 2a outputs,
    /// Stage 2b output and Stage 3 output -> HOST_READ.
    ///
    /// `sad_src_access` is how the paths differ: the steady-state path's SAD
    /// shader wrote the buffer (SHADER_WRITE); the first-frame path
    /// pre-filled it with `cmd_fill_buffer` (TRANSFER_WRITE).
    ///
    /// # Safety
    ///
    /// `cmd` is recording.
    unsafe fn record_host_readback_barriers(
        &self,
        cmd: vk::CommandBuffer,
        nv12_buffer: vk::Buffer,
        sad_src_access: vk::AccessFlags,
        pal_id_bytes: vk::DeviceSize,
    ) {
        // SAFETY: `cmd` is recording (this fn's contract); the barriers name buffers owned by
        // `self` or passed from it, and are only recorded, not executed; every Vulkan handle
        // used here belongs to this processor and was created from `self.device`, which is
        // destroyed only in `Drop` after `device_wait_idle`; and the processor holds `Cell`s,
        // so it is `!Sync` and its queue, command buffer and fence are used by one thread at a
        // time, which is Vulkan's external-synchronisation rule.
        unsafe {
            let buf_barriers = [
                buf_barrier(
                    self.sad_buf.buffer,
                    sad_src_access,
                    vk::AccessFlags::HOST_READ,
                    vk::WHOLE_SIZE,
                ),
                buf_barrier(
                    nv12_buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::HOST_READ,
                    vk::WHOLE_SIZE,
                ),
                buf_barrier(
                    self.analysis_buf.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::HOST_READ,
                    vk::WHOLE_SIZE,
                ),
                buf_barrier(
                    self.palrle_compact_list.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::HOST_READ,
                    vk::WHOLE_SIZE,
                ),
                buf_barrier(
                    self.palrle_compact_count.buffer,
                    vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::HOST_READ,
                    vk::WHOLE_SIZE,
                ),
                // Stage 2a outputs
                buf_barrier(
                    self.frame_palette_set.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::HOST_READ,
                    vk::WHOLE_SIZE,
                ),
                buf_barrier(
                    self.frame_palette_count.buffer,
                    vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::HOST_READ,
                    4,
                ),
                buf_barrier(
                    self.per_tile_frame_palette_id.buffer,
                    vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::HOST_READ,
                    pal_id_bytes,
                ),
                // Stage 2b output
                buf_barrier(
                    self.folded_into.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::HOST_READ,
                    PALETTE_SLOT_U32_BYTES,
                ),
                // Stage 3 output
                buf_barrier(
                    self.index.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::HOST_READ,
                    vk::WHOLE_SIZE,
                ),
            ];
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[],
                &buf_barriers,
                &[],
            );
        }
    }

    /// The stages both frame paths record identically, from the palrle_compact
    /// count fill through `pal_rle_index`: Stage 1.5a/b, 4a/b, 4c L1-L3, 4d
    /// escalation, 2a, 2b init, 2b and 3, with their internal barriers and
    /// fills. The caller records everything before (image transition, SAD /
    /// NV12 / analysis, the path-specific `inputs` buffer barrier) and after
    /// (snapshot copy, HOST_READ barrier, submit).
    ///
    /// Each descriptor-set guard is a local until the final struct is built,
    /// so an early `?` unwinds them in reverse declaration order.
    ///
    /// # Safety
    ///
    /// Same contract as the `run_*_stage` helpers: `cmd` is recording,
    /// `current_view` is in GENERAL layout, and the returned guards must stay
    /// alive until `wait_for_fences` returns.
    unsafe fn record_shared_stages<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        current_view: vk::ImageView,
        cols: u32,
        rows: u32,
        escalation_count: u32,
    ) -> Result<SharedStageGuards<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it is that of
        // `record_shared_stages`: `cmd` recording, the inputs' layouts and barriers in place,
        // the returned guards kept alive until `wait_for_fences`); the callees are the
        // `run_*_stage` helpers under that contract; every Vulkan handle used here belongs to
        // this processor and was created from `self.device`, which is destroyed only in `Drop`
        // after `device_wait_idle`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            let (palrle_compact_ds_guard, palrle_indirect_args_ds_guard) =
                self.record_compact_scan(cmd, cols, rows)?;
            let (cdf53_compact_ds_guard, cdf53_indirect_args_ds_guard) =
                self.record_cdf53_compact(cmd, cols, rows)?;
            #[cfg(not(feature = "cdf53-diag"))]
            let (cdf53_encode_ds_guard, cdf53_escalation_ds_guard) =
                self.record_cdf53_encode(cmd, current_view, cols, rows, escalation_count)?;
            #[cfg(feature = "cdf53-diag")]
            let (cdf53_encode_ds_guard, cdf53_escalation_ds_guard, cdf53_diag_forward_ds_guard) =
                self.record_cdf53_encode(cmd, current_view, cols, rows, escalation_count)?;
            let (
                palette_fold_ds_guard,
                palette_subset_fold_init_ds_guard,
                palette_subset_fold_ds_guard,
                pal_id_bytes,
            ) = self.record_palette_fold(cmd)?;
            let pal_rle_index_ds_guard = self.record_palrle_index(cmd, current_view, cols)?;

            Ok(SharedStageGuards {
                palrle_compact_ds_guard,
                palrle_indirect_args_ds_guard,
                cdf53_compact_ds_guard,
                cdf53_indirect_args_ds_guard,
                cdf53_encode_ds_guard,
                #[cfg(feature = "cdf53-diag")]
                cdf53_diag_forward_ds_guard,
                cdf53_escalation_ds_guard,
                palette_fold_ds_guard,
                palette_subset_fold_init_ds_guard,
                palette_subset_fold_ds_guard,
                pal_rle_index_ds_guard,
                pal_id_bytes,
            })
        }
    }

    /// Stage 1.5a/b: zero the palrle_compact count, scan the tiles, and
    /// write the indirect arguments.
    ///
    /// # Safety
    ///
    /// As [`Self::record_shared_stages`].
    unsafe fn record_compact_scan<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        cols: u32,
        rows: u32,
    ) -> Result<(ScopedDescriptorSets<'a>, ScopedDescriptorSets<'a>), GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it is that of
        // `record_shared_stages`: `cmd` recording, the inputs' layouts and barriers in place,
        // the returned guards kept alive until `wait_for_fences`); the callees are the
        // `run_*_stage` helpers under that contract; every Vulkan handle used here belongs to
        // this processor and was created from `self.device`, which is destroyed only in `Drop`
        // after `device_wait_idle`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            // Stage 1.5: zero compact_count, dispatch compact scan, dispatch indirect-args writer.
            self.device
                .cmd_fill_buffer(cmd, self.palrle_compact_count.buffer, 0, 4, 0);

            // Barrier: transfer-write → shader-read/write
            let buf_barrier_fill = buf_barrier(
                self.palrle_compact_count.buffer,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                4,
            );
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                std::slice::from_ref(&buf_barrier_fill),
                &[],
            );

            // Stage 1.5a: palrle_compact dispatch.
            // tile_idx = gl_WorkGroupID.x; bound check `tile_idx < cols * rows` is in the shader.
            let palrle_compact_push: [u32; 3] = [cols, rows, DIRTY_ABOVE];
            let palrle_compact_ds_guard =
                self.run_palrle_compact_stage(cmd, &palrle_compact_push, (cols * rows, 1, 1))?;

            // Barrier between Stage 1.5a and 1.5b: shader write → shader read on count.
            let buf_barrier_count = buf_barrier(
                self.palrle_compact_count.buffer,
                vk::AccessFlags::SHADER_WRITE,
                vk::AccessFlags::SHADER_READ,
                4,
            );
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                std::slice::from_ref(&buf_barrier_count),
                &[],
            );

            // Stage 1.5b: indirect-args writer.
            let palrle_indirect_args_ds_guard = self.run_palrle_indirect_args_stage(cmd)?;

            // Barrier for the later stages that consume the indirect args.
            let buf_barrier_args = buf_barrier(
                self.palrle_indirect_args_buf.buffer,
                vk::AccessFlags::SHADER_WRITE,
                vk::AccessFlags::INDIRECT_COMMAND_READ | vk::AccessFlags::SHADER_READ,
                12,
            );
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::DRAW_INDIRECT | vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                std::slice::from_ref(&buf_barrier_args),
                &[],
            );

            Ok((palrle_compact_ds_guard, palrle_indirect_args_ds_guard))
        }
    }

    /// Stage 4a/4b: the cdf53 compact scan and its indirect-args writer.
    ///
    /// # Safety
    ///
    /// As [`Self::record_shared_stages`].
    unsafe fn record_cdf53_compact<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        cols: u32,
        rows: u32,
    ) -> Result<(ScopedDescriptorSets<'a>, ScopedDescriptorSets<'a>), GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it is that of
        // `record_shared_stages`: `cmd` recording, the inputs' layouts and barriers in place,
        // the returned guards kept alive until `wait_for_fences`); the callees are the
        // `run_*_stage` helpers under that contract; every Vulkan handle used here belongs to
        // this processor and was created from `self.device`, which is destroyed only in `Drop`
        // after `device_wait_idle`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            // Stage 4a: cdf53_compact dispatch.
            // Zero the atomic count, then dispatch one workgroup per tile.
            // Reads sad_buffer + analysis_buffer (both already visible via the
            // buf_barrier_inputs above); writes cdf53_compact_list + count.
            self.device
                .cmd_fill_buffer(cmd, self.cdf53_compact_count_buffer, 0, 4, 0);
            // The dirty encode's byte counter is zeroed here, in the same fill and barrier,
            // so the encode stage that follows (Stage 4c) records neither of its own: this
            // stage runs on every frame, idle ones included.
            self.device
                .cmd_fill_buffer(cmd, self.cdf53_dirty_out.used.buffer, 0, 4, 0);
            let buf_barrier_cdf53_fill = [
                self.cdf53_compact_count_buffer,
                self.cdf53_dirty_out.used.buffer,
            ]
            .map(|b| {
                buf_barrier(
                    b,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                    4,
                )
            });
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &buf_barrier_cdf53_fill,
                &[],
            );
            let cdf53_compact_push: [u32; 4] =
                [cols, rows, DIRTY_ABOVE, UNIQUE_COLORS_UNKNOWN_SENTINEL];
            let cdf53_compact_ds_guard =
                self.run_cdf53_compact_stage(cmd, &cdf53_compact_push, (cols * rows, 1, 1))?;
            // Barrier between Stage 4a and 4b: shader write → shader read on count.
            let buf_barrier_cdf53_count = buf_barrier(
                self.cdf53_compact_count_buffer,
                vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::SHADER_READ,
                4,
            );
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER | vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                std::slice::from_ref(&buf_barrier_cdf53_count),
                &[],
            );

            // Stage 4b: cdf53_indirect_args writer.
            let cdf53_indirect_args_ds_guard = self.run_cdf53_indirect_args_stage(cmd)?;

            // Barrier: dispatch_args SHADER_WRITE → INDIRECT_COMMAND_READ | SHADER_READ
            // for Stage 4c (cdf53_forward) via vkCmdDispatchIndirect.
            let buf_barrier_cdf53_args = buf_barrier(
                self.cdf53_dispatch_args.buffer,
                vk::AccessFlags::SHADER_WRITE,
                vk::AccessFlags::INDIRECT_COMMAND_READ | vk::AccessFlags::SHADER_READ,
                12,
            );
            // Barrier: compact_list + compact_count → HOST_READ (CPU readback after
            // fence); the list also → SHADER_READ for Stage 4c.
            // HOST_READ for the CPU readback, and SHADER_READ for Stage 4c, which reads
            // the list (the dst stage mask below includes COMPUTE_SHADER).
            let buf_barrier_cdf53_list_host = buf_barrier(
                self.cdf53_compact_list_buffer,
                vk::AccessFlags::SHADER_WRITE,
                vk::AccessFlags::HOST_READ | vk::AccessFlags::SHADER_READ,
                vk::WHOLE_SIZE,
            );
            let buf_barrier_cdf53_count_host = buf_barrier(
                self.cdf53_compact_count_buffer,
                vk::AccessFlags::SHADER_WRITE | vk::AccessFlags::SHADER_READ,
                vk::AccessFlags::HOST_READ,
                4,
            );
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::DRAW_INDIRECT
                    | vk::PipelineStageFlags::COMPUTE_SHADER
                    | vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[],
                &[
                    buf_barrier_cdf53_args,
                    buf_barrier_cdf53_list_host,
                    buf_barrier_cdf53_count_host,
                ],
                &[],
            );

            Ok((cdf53_compact_ds_guard, cdf53_indirect_args_ds_guard))
        }
    }

    /// Stage 4c/4d: the CDF 5/3 encode of the frame's compact list and, when
    /// there are idle-escalation candidates, of the escalation list. Each
    /// lands in its own `Cdf53Out`. With `cdf53-diag` the dirty list is also run
    /// through the forward-only stage into the coefficient buffer, which the
    /// diff log reads.
    ///
    /// # Safety
    ///
    /// As [`Self::record_shared_stages`].
    #[cfg(not(feature = "cdf53-diag"))]
    unsafe fn record_cdf53_encode<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        current_view: vk::ImageView,
        cols: u32,
        rows: u32,
        escalation_count: u32,
    ) -> Result<(ScopedDescriptorSets<'a>, Option<ScopedDescriptorSets<'a>>), GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it is that of
        // `record_shared_stages`: `cmd` recording, the inputs' layouts and barriers in place,
        // the returned guards kept alive until `wait_for_fences`); the callees are the
        // `run_*_stage` helpers under that contract; every Vulkan handle used here belongs to
        // this processor and was created from `self.device`, which is destroyed only in `Drop`
        // after `device_wait_idle`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe { self.record_cdf53_encode_stages(cmd, current_view, cols, rows, escalation_count) }
    }

    /// As the non-diag build's, plus the diag forward over the dirty list.
    ///
    /// # Safety
    ///
    /// As [`Self::record_shared_stages`].
    #[cfg(feature = "cdf53-diag")]
    unsafe fn record_cdf53_encode<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        current_view: vk::ImageView,
        cols: u32,
        rows: u32,
        escalation_count: u32,
    ) -> Result<
        (
            ScopedDescriptorSets<'a>,
            Option<ScopedDescriptorSets<'a>>,
            ScopedDescriptorSets<'a>,
        ),
        GpuError,
    > {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it is that of
        // `record_shared_stages`: `cmd` recording, the inputs' layouts and barriers in place,
        // the returned guards kept alive until `wait_for_fences`); the callees are the
        // `run_*_stage` helpers under that contract; every Vulkan handle used here belongs to
        // this processor and was created from `self.device`, which is destroyed only in `Drop`
        // after `device_wait_idle`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            let (encode, escalation) =
                self.record_cdf53_encode_stages(cmd, current_view, cols, rows, escalation_count)?;
            let diag = self.run_cdf53_forward_stage(
                cmd,
                current_view,
                cols,
                rows,
                self.cdf53_compact_list_buffer,
                self.cdf53_coefficients_buffer,
                StageDispatch::Indirect(self.cdf53_dispatch_args.buffer),
            )?;
            let to_host = buf_barrier(
                self.cdf53_coefficients_buffer,
                vk::AccessFlags::SHADER_WRITE,
                vk::AccessFlags::HOST_READ,
                vk::WHOLE_SIZE,
            );
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[],
                std::slice::from_ref(&to_host),
                &[],
            );
            Ok((encode, escalation, diag))
        }
    }

    /// Stages 4c and 4d proper, shared by both builds of
    /// [`Self::record_cdf53_encode`].
    ///
    /// # Safety
    ///
    /// As [`Self::record_shared_stages`].
    unsafe fn record_cdf53_encode_stages<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        current_view: vk::ImageView,
        cols: u32,
        rows: u32,
        escalation_count: u32,
    ) -> Result<(ScopedDescriptorSets<'a>, Option<ScopedDescriptorSets<'a>>), GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it is that of
        // `record_shared_stages`); the callees are `run_cdf53_encode_stage` under that
        // contract, with the compact list barriered for `SHADER_READ` and the dispatch
        // arguments for `INDIRECT_COMMAND_READ` by `record_cdf53_compact`, and the escalation
        // list written by the host before the submission; every Vulkan handle used here
        // belongs to this processor and was created from `self.device`; the processor holds
        // `Cell`s, so it is `!Sync` and its queue, command buffer and fence are used by one
        // thread at a time, which is Vulkan's external-synchronisation rule.
        unsafe {
            // Stage 4c: the dirty list, indirect.
            let dirty = self.run_cdf53_encode_stage(
                cmd,
                self.cdf53_encoder,
                current_view,
                cols,
                rows,
                self.cdf53_compact_list_buffer,
                &self.cdf53_dirty_out,
                false,
                StageDispatch::Indirect(self.cdf53_dispatch_args.buffer),
            )?;
            // Stage 4d: the idle-escalation candidates.
            let escalation = if escalation_count > 0 {
                Some(self.run_cdf53_encode_stage(
                    cmd,
                    self.cdf53_encoder,
                    current_view,
                    cols,
                    rows,
                    self.cdf53_escalation_list.buffer,
                    &self.cdf53_escalation_out,
                    true,
                    StageDispatch::Direct(escalation_count, 1, 1),
                )?)
            } else {
                None
            };
            Ok((dirty, escalation))
        }
    }

    /// Stage 2a/2b: palette fold, then the subset fold. Returns the guards
    /// and the per-tile palette-id buffer size the final barrier reuses.
    ///
    /// # Safety
    ///
    /// As [`Self::record_shared_stages`].
    unsafe fn record_palette_fold<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
    ) -> Result<
        (
            ScopedDescriptorSets<'a>,
            ScopedDescriptorSets<'a>,
            ScopedDescriptorSets<'a>,
            vk::DeviceSize,
        ),
        GpuError,
    > {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it is that of
        // `record_shared_stages`: `cmd` recording, the inputs' layouts and barriers in place,
        // the returned guards kept alive until `wait_for_fences`); the callees are the
        // `run_*_stage` helpers under that contract; every Vulkan handle used here belongs to
        // this processor and was created from `self.device`, which is destroyed only in `Drop`
        // after `device_wait_idle`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            // ============================================================
            // Stage 2a: palette_fold (intra-frame palette dedup)
            // ============================================================

            // Zero the four buffers that Stage 2a uses as state/output, plus
            // frame_palette_set_buffer which Stage 2b reads (count==0 per slot check):
            //   frame_palette_set (Stage 2b checks count==0 to detect empty slots)
            //   frame_palette_count (atomic write target)
            //   hash_table (atomic CAS state, must start empty)
            //   per_tile_frame_palette_id (output, must start zero for atomicAnd/Or pattern)
            let pal_id_bytes = ((self.max_tiles + 3) & !3u32) as vk::DeviceSize;
            self.device.cmd_fill_buffer(
                cmd,
                self.frame_palette_set.buffer,
                0,
                FRAME_PALETTE_SET_BYTES,
                0,
            );
            self.device
                .cmd_fill_buffer(cmd, self.frame_palette_count.buffer, 0, 4, 0);
            self.device
                .cmd_fill_buffer(cmd, self.hash_table.buffer, 0, PALETTE_SLOT_U32_BYTES, 0);
            self.device.cmd_fill_buffer(
                cmd,
                self.per_tile_frame_palette_id.buffer,
                0,
                pal_id_bytes,
                0,
            );

            // Barrier: zero-fills + compact_list write must be visible to Stage 2a.
            // srcStageMask covers TRANSFER (zero-fills) and COMPUTE_SHADER (compact_list write).
            let stage_2a_input_barriers = [
                buf_barrier(
                    self.frame_palette_set.buffer,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                    FRAME_PALETTE_SET_BYTES,
                ),
                buf_barrier(
                    self.frame_palette_count.buffer,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                    4,
                ),
                buf_barrier(
                    self.hash_table.buffer,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                    PALETTE_SLOT_U32_BYTES,
                ),
                buf_barrier(
                    self.per_tile_frame_palette_id.buffer,
                    vk::AccessFlags::TRANSFER_WRITE,
                    vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                    pal_id_bytes,
                ),
                buf_barrier(
                    self.palrle_compact_list.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                    vk::WHOLE_SIZE,
                ),
            ];
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER | vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &stage_2a_input_barriers,
                &[],
            );

            // Stage 2a: palette fold (indirect dispatch via helper).
            let palette_fold_ds_guard = self.run_palette_fold_stage(cmd)?;

            // Barrier: Stage 2a outputs available to downstream stages and HOST readback.
            let stage_2a_output_barriers = [
                buf_barrier(
                    self.frame_palette_set.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                    vk::WHOLE_SIZE,
                ),
                buf_barrier(
                    self.frame_palette_count.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                    4,
                ),
                buf_barrier(
                    self.per_tile_frame_palette_id.buffer,
                    vk::AccessFlags::SHADER_WRITE,
                    vk::AccessFlags::SHADER_READ,
                    pal_id_bytes,
                ),
            ];
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &stage_2a_output_barriers,
                &[],
            );

            // ============================================================
            // Stage 2b init: write default-self sentinel to folded_into
            // ============================================================
            let palette_subset_fold_init_ds_guard =
                self.run_palette_subset_fold_init_stage(cmd, (1, 1, 1))?;

            // Barrier between init and fold: folded_into writes must be visible.
            let stage_2b_init_to_fold_barrier = buf_barrier(
                self.folded_into.buffer,
                vk::AccessFlags::SHADER_WRITE,
                vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE,
                PALETTE_SLOT_U32_BYTES,
            );
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                std::slice::from_ref(&stage_2b_init_to_fold_barrier),
                &[],
            );

            // ============================================================
            // Stage 2b fold: atomicMin-based subset detection
            // ============================================================
            let palette_subset_fold_ds_guard = self.run_palette_subset_fold_stage(cmd)?;

            // Barrier for Stage 3 consumers and HOST readback.
            let stage_2b_output_barrier = buf_barrier(
                self.folded_into.buffer,
                vk::AccessFlags::SHADER_WRITE,
                vk::AccessFlags::SHADER_READ,
                PALETTE_SLOT_U32_BYTES,
            );
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                std::slice::from_ref(&stage_2b_output_barrier),
                &[],
            );

            Ok((
                palette_fold_ds_guard,
                palette_subset_fold_init_ds_guard,
                palette_subset_fold_ds_guard,
                pal_id_bytes,
            ))
        }
    }

    /// Stage 3: pal_rle_index.
    ///
    /// # Safety
    ///
    /// As [`Self::record_shared_stages`].
    unsafe fn record_palrle_index<'a>(
        &'a self,
        cmd: vk::CommandBuffer,
        current_view: vk::ImageView,
        cols: u32,
    ) -> Result<ScopedDescriptorSets<'a>, GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds (it is that of
        // `record_shared_stages`: `cmd` recording, the inputs' layouts and barriers in place,
        // the returned guards kept alive until `wait_for_fences`); the callees are the
        // `run_*_stage` helpers under that contract; every Vulkan handle used here belongs to
        // this processor and was created from `self.device`, which is destroyed only in `Drop`
        // after `device_wait_idle`; and the processor holds `Cell`s, so it is `!Sync` and its
        // queue, command buffer and fence are used by one thread at a time, which is Vulkan's
        // external-synchronisation rule.
        unsafe {
            // ============================================================
            // Stage 3: pal_rle_index — per-pixel binary search → 4-bit index stream
            // ============================================================
            //
            // Barrier chain visibility for Stage 3 inputs:
            //   - current_frame image: layout GENERAL (set at top of frame, valid
            //     through end of compute section).
            //   - palrle_compact_list: written by Stage 1.5a, barriered for
            //     SHADER_READ in stage_2a_input_barriers; visibility propagates
            //     transitively because no intervening writer touches it.
            //   - frame_palette_set & per_tile_frame_palette_id: written by Stage 2a,
            //     barriered for SHADER_READ in stage_2a_output_barriers. Visibility
            //     remains valid for Stage 3 because Stage 2b (which executes
            //     between Stage 2a's barrier and this dispatch) does NOT write
            //     these buffers — only folded_into.
            //   - folded_into: written by Stage 2b fold, barriered for SHADER_READ
            //     in stage_2b_output_barrier directly above.
            //
            // All five inputs are correctly visible at COMPUTE_SHADER stage by
            // Vulkan execution-dependency rules.
            let pal_rle_index_push: [u32; 1] = [cols];
            let pal_rle_index_ds_guard =
                self.run_pal_rle_index_stage(cmd, current_view, &pal_rle_index_push)?;

            Ok(pal_rle_index_ds_guard)
        }
    }
}

/// What `record_frame` recorded: the command buffer and the descriptor-set
/// guards that must stay alive until `wait_for_fences` returns. Fields are
/// declared in REVERSE creation order, so dropping the struct whole frees the
/// sets newest first, as the locals did. `process_frame_with_imported`
/// destructures it at once, in creation order, so each local then unwinds
/// newest first.
struct RecordedFrame<'a> {
    guards: SharedStageGuards<'a>,
    analysis_ds_guard: ScopedDescriptorSets<'a>,
    nv12_ds_guard: ScopedDescriptorSets<'a>,
    sad_ds_guard: ScopedDescriptorSets<'a>,
    cmd: vk::CommandBuffer,
}

/// Descriptor-set guards of the stages recorded by `record_shared_stages`,
/// fields declared in REVERSE creation order, so that the implicit drop (an
/// error after `record_shared_stages` returned) frees them in the reverse
/// order the pre-refactor locals unwound in. Deliberately has no `Drop`
/// logic of its own on the success path: callers release it explicitly with
/// `release_forward` or `release_reverse` after `wait_for_fences`, matching
/// the free order each path had before the stages were shared.
struct SharedStageGuards<'a> {
    pal_rle_index_ds_guard: ScopedDescriptorSets<'a>,
    palette_subset_fold_ds_guard: ScopedDescriptorSets<'a>,
    palette_subset_fold_init_ds_guard: ScopedDescriptorSets<'a>,
    palette_fold_ds_guard: ScopedDescriptorSets<'a>,
    cdf53_escalation_ds_guard: Option<ScopedDescriptorSets<'a>>,
    #[cfg(feature = "cdf53-diag")]
    cdf53_diag_forward_ds_guard: ScopedDescriptorSets<'a>,
    cdf53_encode_ds_guard: ScopedDescriptorSets<'a>,
    cdf53_indirect_args_ds_guard: ScopedDescriptorSets<'a>,
    cdf53_compact_ds_guard: ScopedDescriptorSets<'a>,
    palrle_indirect_args_ds_guard: ScopedDescriptorSets<'a>,
    palrle_compact_ds_guard: ScopedDescriptorSets<'a>,
    /// Not a guard: the Stage 2a per-tile palette-id buffer size, which the
    /// callers' final HOST_READ barrier reuses.
    pal_id_bytes: vk::DeviceSize,
}

impl SharedStageGuards<'_> {
    /// Free in creation order (the steady-state path's explicit drops).
    fn release_forward(self) {
        let Self {
            palrle_compact_ds_guard,
            palrle_indirect_args_ds_guard,
            cdf53_compact_ds_guard,
            cdf53_indirect_args_ds_guard,
            cdf53_encode_ds_guard,
            #[cfg(feature = "cdf53-diag")]
            cdf53_diag_forward_ds_guard,
            cdf53_escalation_ds_guard,
            palette_fold_ds_guard,
            palette_subset_fold_init_ds_guard,
            palette_subset_fold_ds_guard,
            pal_rle_index_ds_guard,
            pal_id_bytes: _,
        } = self;
        drop(palrle_compact_ds_guard);
        drop(palrle_indirect_args_ds_guard);
        drop(cdf53_compact_ds_guard);
        drop(cdf53_indirect_args_ds_guard);
        drop(cdf53_encode_ds_guard);
        #[cfg(feature = "cdf53-diag")]
        drop(cdf53_diag_forward_ds_guard);
        drop(cdf53_escalation_ds_guard);
        drop(palette_fold_ds_guard);
        drop(palette_subset_fold_init_ds_guard);
        drop(palette_subset_fold_ds_guard);
        drop(pal_rle_index_ds_guard);
    }

    /// Free in reverse creation order (the first-frame path's scope-end
    /// order).
    fn release_reverse(self) {
        let Self {
            palrle_compact_ds_guard,
            palrle_indirect_args_ds_guard,
            cdf53_compact_ds_guard,
            cdf53_indirect_args_ds_guard,
            cdf53_encode_ds_guard,
            #[cfg(feature = "cdf53-diag")]
            cdf53_diag_forward_ds_guard,
            cdf53_escalation_ds_guard,
            palette_fold_ds_guard,
            palette_subset_fold_init_ds_guard,
            palette_subset_fold_ds_guard,
            pal_rle_index_ds_guard,
            pal_id_bytes: _,
        } = self;
        drop(pal_rle_index_ds_guard);
        drop(palette_subset_fold_ds_guard);
        drop(palette_subset_fold_init_ds_guard);
        drop(palette_fold_ds_guard);
        drop(cdf53_escalation_ds_guard);
        #[cfg(feature = "cdf53-diag")]
        drop(cdf53_diag_forward_ds_guard);
        drop(cdf53_encode_ds_guard);
        drop(cdf53_indirect_args_ds_guard);
        drop(cdf53_compact_ds_guard);
        drop(palrle_indirect_args_ds_guard);
        drop(palrle_compact_ds_guard);
    }
}

/// Read a dma-buf through the CPU, bracketed by `DMA_BUF_IOCTL_SYNC`, and
/// return tightly packed rows (`width * 4` bytes each). Validates geometry and
/// the fd's size first: mapping past the end of a dma-buf is a SIGBUS, not an
/// error.
fn read_dmabuf_tight(
    fd: std::os::fd::BorrowedFd<'_>,
    width: u32,
    height: u32,
    stride: u32,
) -> Result<Vec<u8>, GpuError> {
    let row = u64::from(width) * 4;
    if width == 0 || height == 0 || u64::from(stride) < row {
        return Err(GpuError::Geometry(format!(
            "dma-buf mmap: bad geometry {width}x{height} stride {stride}"
        )));
    }
    let need = u64::from(height - 1) * u64::from(stride) + row;
    if row * u64::from(height) > u64::from(u32::MAX) {
        return Err(GpuError::Geometry(format!(
            "dma-buf mmap: {width}x{height} is too large"
        )));
    }
    // `fd` is borrowed for the whole call, so the number below names an fd that
    // stays open for it.
    let borrowed = fd;
    let fd = std::os::fd::AsRawFd::as_raw_fd(&borrowed);
    // SAFETY: plain libc calls on an fd the caller keeps open; the mapping is
    // read only within `need` bytes, which is checked against the fd size first.
    unsafe {
        let fd_size = libc::lseek(fd, 0, libc::SEEK_END);
        libc::lseek(fd, 0, libc::SEEK_SET);
        if fd_size < 0 || need > fd_size as u64 {
            return Err(GpuError::Import(format!(
                "dma-buf mmap: frame needs {need} bytes, fd has {fd_size}"
            )));
        }
        let len = need as usize;
        let ptr = libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            0,
        );
        if ptr == libc::MAP_FAILED {
            return Err(GpuError::Import(format!(
                "dma-buf mmap: {}",
                io::Error::last_os_error()
            )));
        }
        // _IOW('b', 0, struct dma_buf_sync{u64 flags}); READ = 1, END = 4.
        // Ignored on failure: memfds (ENOTTY) and some exporters have no sync.
        let sync = |end: bool| super::super::dmabuf::dmabuf_sync_read(borrowed, end);
        // No END after a failed START (memfds and some exporters have no sync).
        let started = sync(false);
        let mut out = vec![0u8; (row as usize) * height as usize];
        for y in 0..height as usize {
            let src = (ptr as *const u8).add(y * stride as usize);
            std::ptr::copy_nonoverlapping(
                src,
                out.as_mut_ptr().add(y * row as usize),
                row as usize,
            );
        }
        if started {
            sync(true);
        }
        libc::munmap(ptr, len);
        Ok(out)
    }
}

/// Bytes a `width` x `height` BGRA frame occupies at `stride`: the last row
/// need not be padded. Computed in u64 (`stride * height` wraps u32 at 4 GiB).
fn dmabuf_frame_bytes(width: u32, height: u32, stride: u32) -> Result<u64, GpuError> {
    if width == 0 || height == 0 {
        return Err(GpuError::Geometry(format!(
            "dma-buf: empty frame {width}x{height}"
        )));
    }
    let row = u64::from(width) * 4;
    if u64::from(stride) < row {
        return Err(GpuError::Geometry(format!(
            "dma-buf: stride {stride} < width*4 {row}"
        )));
    }
    Ok(u64::from(height - 1) * u64::from(stride) + row)
}

impl GpuFrameProcessor {
    /// Encode `tiles` (32x32 BGRA, 4096 bytes each) entirely on the GPU, as
    /// `cdf53::encode_passes_sparse` of `cdf53::forward` would, with the variant
    /// the start-up self-test chose. One GPU round trip per chunk of
    /// `MAX_ESCALATION_PER_FRAME` tiles. Must not be called while a frame is in
    /// flight; the fallback outputs are separate from the frame's, so its
    /// escalation readback is unaffected.
    pub fn encode_cdf53_tiles(&mut self, tiles: &[&[u8]]) -> Result<Vec<Cdf53Encoded>, GpuError> {
        self.encode_cdf53_tiles_with(self.cdf53_encoder, tiles)
    }

    /// [`Self::encode_cdf53_tiles`] with the variant named (the self-test and the
    /// gate tests run each).
    pub(crate) fn encode_cdf53_tiles_with(
        &mut self,
        encoder: Cdf53Encoder,
        tiles: &[&[u8]],
    ) -> Result<Vec<Cdf53Encoded>, GpuError> {
        const TILE_BYTES: usize = 32 * 32 * 4;
        if let Some(i) = tiles.iter().position(|t| t.len() != TILE_BYTES) {
            return Err(GpuError::Geometry(format!(
                "encode_cdf53_tiles: tile {i} is not {TILE_BYTES} bytes"
            )));
        }
        let mut out = Vec::with_capacity(tiles.len());
        for chunk in tiles.chunks(MAX_ESCALATION_PER_FRAME) {
            // SAFETY: the chunk is validated above; the unsafe block records and submits one
            // command buffer and waits for its fence before reading the mapped outputs, then
            // frees every object it made.
            unsafe { self.encode_cdf53_chunk(encoder, chunk, &mut out)? };
        }
        Ok(out)
    }

    unsafe fn encode_cdf53_chunk(
        &mut self,
        encoder: Cdf53Encoder,
        chunk: &[&[u8]],
        out: &mut Vec<Cdf53Encoded>,
    ) -> Result<(), GpuError> {
        // SAFETY: every callee is an `unsafe fn` of this processor whose contract this fn's own
        // caller already upholds: the processor holds `Cell`s, so it is `!Sync` and its queue,
        // command buffer and fence are used by one thread at a time, which is Vulkan's external-
        // synchronisation rule, `&mut self` gives exclusive access, and every Vulkan handle used
        // here belongs to this processor and was created from `self.device`, which is destroyed
        // only in `Drop` after `device_wait_idle`. The fallback list and outputs are the
        // processor's persistent `HOST_VISIBLE` mappings, sized for `MAX_ESCALATION_PER_FRAME`
        // tiles, and `encode_cdf53_tiles_with` passes at most that many per chunk, so the
        // `ptr.add(i)` writes stay inside them. The host reads the outputs only after the
        // host-read barrier was recorded and `submit_frame_cmd_and_wait` returned `Ok` (the
        // fence wait), and the transient `current` image is destroyed on every path
        // (failed-wait exception as in `process_frame_with_imported`).
        unsafe {
            #[cfg(test)]
            let _gpu = crate::gpu_test_lock::lock();
            let n = chunk.len();
            let cols = (n as u32).min(32);
            let rows = (n as u32).div_ceil(cols.max(1));
            let (w, h) = (cols * 32, rows * 32);
            let stride = w * 4;
            let mut pixels = vec![0u8; (stride * h) as usize];
            for (i, t) in chunk.iter().enumerate() {
                let (tx, ty) = (i as u32 % cols, i as u32 / cols);
                for row in 0..32usize {
                    let dst = ((ty * 32 + row as u32) * stride + tx * 128) as usize;
                    pixels[dst..dst + 128].copy_from_slice(&t[row * 128..row * 128 + 128]);
                }
            }
            for i in 0..n {
                *self.cdf53_fallback_list.ptr.add(i) = i as u32;
            }
            let current = self.import_pixels(&pixels, w, h, stride)?;
            let result = (|| -> Result<(), GpuError> {
                let cmd = self.begin_frame_cmd()?;
                self.device.begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )?;
                let barrier = vk::ImageMemoryBarrier::default()
                    .old_layout(vk::ImageLayout::PREINITIALIZED)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(current.image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .src_access_mask(vk::AccessFlags::HOST_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ);
                self.device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::HOST,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    std::slice::from_ref(&barrier),
                );
                self.submit_cdf53_fallback_list(
                    cmd,
                    encoder,
                    current.view,
                    (cols, rows),
                    n,
                    |i| i as u32,
                    out,
                )
            })();
            self.destroy_prev_frame(current);
            result
        }
    }

    /// Record the encode of the first `n` tiles of the fallback list, read
    /// from `view` (an image of `grid` tiles, in GENERAL), into `cmd`, submit
    /// it, wait, and push the `n` encodings onto `out`. Slot `i`'s record must
    /// name tile `tile_of(i)`, which is what the list holds for it.
    ///
    /// # Safety
    ///
    /// `cmd` is recording (`begin_frame_cmd`, begun) with every barrier `view`
    /// needs recorded, `view` is a live image view of this processor's device
    /// that no frame is using, the first `n` entries of the fallback list are
    /// written and lie on `grid`, and `n` is at most `MAX_ESCALATION_PER_FRAME`.
    #[allow(
        clippy::too_many_arguments,
        reason = "one call site per source image; a struct would only rename the arguments"
    )]
    unsafe fn submit_cdf53_fallback_list(
        &self,
        cmd: vk::CommandBuffer,
        encoder: Cdf53Encoder,
        view: vk::ImageView,
        (cols, rows): (u32, u32),
        n: usize,
        tile_of: impl Fn(usize) -> u32,
        out: &mut Vec<Cdf53Encoded>,
    ) -> Result<(), GpuError> {
        // SAFETY: the caller's contract in this fn's `# Safety` section holds; the fallback
        // list and outputs are the processor's persistent `HOST_VISIBLE` mappings, sized for
        // `MAX_ESCALATION_PER_FRAME` tiles; the host reads the outputs only after the
        // host-read barrier was recorded and `submit_frame_cmd_and_wait` returned `Ok` (the
        // fence wait), and the descriptor-set guard outlives that wait; every Vulkan handle
        // used here belongs to this processor and was created from `self.device`; the
        // processor holds `Cell`s, so it is `!Sync` and its queue, command buffer and fence
        // are used by one thread at a time, which is Vulkan's external-synchronisation rule.
        unsafe {
            let guard = self.run_cdf53_encode_stage(
                cmd,
                encoder,
                view,
                cols,
                rows,
                self.cdf53_fallback_list.buffer,
                &self.cdf53_fallback_out,
                true,
                StageDispatch::Direct(n as u32, 1, 1),
            )?;
            self.device.end_command_buffer(cmd)?;
            self.submit_frame_cmd_and_wait(cmd)?;
            // The fence wait returned: the GPU's writes are done.
            let decoded = self.cdf53_fallback_out.decode(n, &tile_of);
            // The descriptor sets were in use until the wait above.
            drop(guard);
            if decoded.len() != n {
                return Err(GpuError::Cdf53Encode(format!(
                    "the encode returned {} records for {n} tiles",
                    decoded.len()
                )));
            }
            for (i, r) in decoded.into_iter().enumerate() {
                match r {
                    Ok(e) => out.push(e),
                    Err(e) => {
                        return Err(GpuError::Cdf53Encode(format!("tile {}: {e}", tile_of(i))));
                    }
                }
            }
            Ok(())
        }
    }

    /// Encode tiles of the screen kept from the last dma-buf frame
    /// (`DmabufScreen::Kept`), named by their flat index in that frame's grid, as
    /// [`Self::encode_cdf53_tiles`] encodes tiles it is given, without their
    /// pixels leaving the GPU: the same stage reads the image the frame's own
    /// dirty and escalation encodes read. One GPU round trip per chunk of
    /// `MAX_ESCALATION_PER_FRAME` tiles. Must not be called while a frame is
    /// in flight.
    ///
    /// Fails, encoding nothing, when no such screen is kept (see
    /// [`Self::dmabuf_screen_size`]) or a tile is off its grid.
    pub fn encode_cdf53_screen_tiles(
        &mut self,
        tiles: &[u32],
    ) -> Result<Vec<Cdf53Encoded>, GpuError> {
        let Some(screen) = self.kept_dmabuf_screen() else {
            return Err(GpuError::Cdf53Encode(
                "no image of the last dma-buf frame is kept".into(),
            ));
        };
        let view = screen.view;
        let geom = FrameGeometry::from_dims(screen.width, screen.height);
        if let Some(&t) = tiles.iter().find(|&&t| t >= geom.tile_count()) {
            return Err(GpuError::Geometry(format!(
                "encode_cdf53_screen_tiles: tile {t} is off the {}x{} grid",
                geom.cols, geom.rows
            )));
        }
        let mut out = Vec::with_capacity(tiles.len());
        for chunk in tiles.chunks(MAX_ESCALATION_PER_FRAME) {
            // SAFETY: `&mut self` gives exclusive access to the processor's queue, command
            // buffer and fence; the fallback list is a persistent `HOST_VISIBLE` mapping of
            // `MAX_ESCALATION_PER_FRAME` entries and the chunk is at most that long; the
            // screen is this processor's own image, kept in GENERAL by every frame that
            // leaves it in place, and idle (every frame waits on its fence before it
            // returns), so the stage needs no barrier for it; the tiles were checked
            // against its grid above.
            unsafe {
                #[cfg(test)]
                let _gpu = crate::gpu_test_lock::lock();
                for (i, &t) in chunk.iter().enumerate() {
                    *self.cdf53_fallback_list.ptr.add(i) = t;
                }
                let cmd = self.begin_frame_cmd()?;
                self.device.begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )?;
                self.submit_cdf53_fallback_list(
                    cmd,
                    self.cdf53_encoder,
                    view,
                    (geom.cols, geom.rows),
                    chunk.len(),
                    |i| chunk[i],
                    &mut out,
                )?;
            }
        }
        Ok(out)
    }

    /// The pixels of `tiles` (flat indices) of the image kept from the last
    /// dma-buf frame, each a whole tile of tight BGRA rows, an edge tile padded
    /// with zeroes as `TileGrid::extract_tile` pads it. This is a read back
    /// from the GPU: it is for the few tiles the CPU must see (a refused
    /// record), not for a frame. Errors when no such image is kept or a tile
    /// is off its grid.
    pub fn read_screen_tiles(&mut self, tiles: &[u32]) -> Result<Vec<Vec<u8>>, GpuError> {
        const TILE_BYTES: usize = (TILE_SIZE * TILE_SIZE * 4) as usize;
        let Some(screen) = self.kept_dmabuf_screen() else {
            return Err(GpuError::Geometry(
                "read_screen_tiles: no image of the last dma-buf frame is kept".into(),
            ));
        };
        let (image, width, height) = (screen.image, screen.width, screen.height);
        let geom = FrameGeometry::from_dims(width, height);
        if let Some(&t) = tiles.iter().find(|&&t| t >= geom.tile_count()) {
            return Err(GpuError::Geometry(format!(
                "read_screen_tiles: tile {t} is off the {}x{} grid",
                geom.cols, geom.rows
            )));
        }
        if tiles.is_empty() {
            return Ok(Vec::new());
        }
        let size = tiles.len() * TILE_BYTES;
        let regions: Vec<vk::BufferImageCopy> = tiles
            .iter()
            .enumerate()
            .map(|(i, &t)| {
                let (x, y) = ((t % geom.cols) * TILE_SIZE, (t / geom.cols) * TILE_SIZE);
                vk::BufferImageCopy::default()
                    .buffer_offset((i * TILE_BYTES) as vk::DeviceSize)
                    .buffer_row_length(TILE_SIZE)
                    .buffer_image_height(TILE_SIZE)
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .layer_count(1),
                    )
                    .image_offset(vk::Offset3D {
                        x: x as i32,
                        y: y as i32,
                        z: 0,
                    })
                    .image_extent(vk::Extent3D {
                        width: (width - x).min(TILE_SIZE),
                        height: (height - y).min(TILE_SIZE),
                        depth: 1,
                    })
            })
            .collect();
        // SAFETY: `&mut self` gives exclusive access to the processor's queue, command
        // buffer and fence. The buffer is created here from `self.device` with memory
        // properties of its physical device, `HOST_VISIBLE`, mapped over `0..size`, and
        // destroyed by the guard on every path, after the fence wait (a failed wait is a
        // lost device, where destroying is allowed). The screen is this processor's own
        // image, created with `TRANSFER_SRC`, kept in GENERAL and idle, as in
        // `encode_cdf53_screen_tiles`. Each region is inside the image (the tiles were
        // checked against its grid and the extent is clamped to it) and writes inside its
        // own `TILE_BYTES` of the buffer, so no two overlap. The bytes are read after the
        // wait, through the mapping, within `size`.
        unsafe {
            #[cfg(test)]
            let _gpu = crate::gpu_test_lock::lock();
            let mem_props = self
                .instance
                .get_physical_device_memory_properties(self.physical_device);
            let (buffer, memory, ptr) = alloc_host_readback_buffer_mapped::<u8>(
                &self.device,
                &mem_props,
                size as vk::DeviceSize,
                vk::BufferUsageFlags::TRANSFER_DST,
                "screen tile readback buffer",
            )?;
            let _buffer_guard = Defer::new(|| {
                self.device.destroy_buffer(buffer, None);
                self.device.free_memory(memory, None);
            });
            // The rows and columns an edge tile does not cover stay zero.
            std::ptr::write_bytes(ptr, 0, size);
            let cmd = self.begin_frame_cmd()?;
            self.device.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            self.device.cmd_copy_image_to_buffer(
                cmd,
                image,
                vk::ImageLayout::GENERAL,
                buffer,
                &regions,
            );
            let to_host = vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .buffer(buffer)
                .size(vk::WHOLE_SIZE);
            self.device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[],
                &[to_host],
                &[],
            );
            self.device.end_command_buffer(cmd)?;
            self.submit_frame_cmd_and_wait(cmd)?;
            let bytes = std::slice::from_raw_parts(ptr, size);
            Ok(bytes.chunks(TILE_BYTES).map(<[u8]>::to_vec).collect())
        }
    }
}

/// The GPU-time measurement `cdf53_encode_gpu_time` reads: per repetition, the
/// microseconds the GPU spent in each stage over the same tiles.
#[cfg(all(test, feature = "cdf53-diag"))]
#[derive(Debug, Clone, Copy)]
pub(crate) struct Cdf53GpuSample {
    /// The forward-only stage (the diag forward shader).
    pub(crate) forward_us: f64,
    /// The whole encode stage, workgroup variant: counter fill, barrier, dispatch.
    pub(crate) encode_wg_us: f64,
    /// The same, subgroup variant; `None` when the device has no such pipeline.
    pub(crate) encode_sg_us: Option<f64>,
    /// The encode stage over an empty list (zero workgroups): the fixed cost of
    /// the counter fill and the barriers alone.
    pub(crate) empty_us: f64,
}

#[cfg(all(test, feature = "cdf53-diag"))]
impl GpuFrameProcessor {
    /// Time the forward stage and each encode variant over `tiles` (at most
    /// `MAX_ESCALATION_PER_FRAME`) with GPU timestamps, `reps` times. `Ok(None)`
    /// when the queue family has no valid timestamp bits.
    pub(crate) fn measure_cdf53_gpu_us(
        &mut self,
        tiles: &[Vec<u8>],
        reps: usize,
    ) -> Result<Option<Vec<Cdf53GpuSample>>, GpuError> {
        assert!(tiles.len() <= MAX_ESCALATION_PER_FRAME && !tiles.is_empty());
        // SAFETY: the processor's own handles, used by one thread (`&mut self`); the pixels
        // image is imported before and destroyed after the recording, every command buffer is
        // submitted and waited on (`submit_frame_cmd_and_wait`) before its query results are
        // read, the descriptor-set guards outlive that wait, and the query pool is destroyed on
        // every path once no submission uses it.
        unsafe {
            let _gpu = crate::gpu_test_lock::lock();
            let family = self
                .instance
                .get_physical_device_queue_family_properties(self.physical_device)
                [self.queue_family_index as usize];
            if family.timestamp_valid_bits == 0 {
                return Ok(None);
            }
            let mask = if family.timestamp_valid_bits >= 64 {
                u64::MAX
            } else {
                (1u64 << family.timestamp_valid_bits) - 1
            };
            let period = f64::from(
                self.instance
                    .get_physical_device_properties(self.physical_device)
                    .limits
                    .timestamp_period,
            );
            let n = tiles.len();
            let cols = (n as u32).min(32);
            let rows = (n as u32).div_ceil(cols);
            let (w, h) = (cols * 32, rows * 32);
            let stride = w * 4;
            let mut pixels = vec![0u8; (stride * h) as usize];
            for (i, t) in tiles.iter().enumerate() {
                let (tx, ty) = (i as u32 % cols, i as u32 / cols);
                for row in 0..32usize {
                    let dst = ((ty * 32 + row as u32) * stride + tx * 128) as usize;
                    pixels[dst..dst + 128].copy_from_slice(&t[row * 128..row * 128 + 128]);
                }
            }
            for i in 0..n {
                *self.cdf53_fallback_list.ptr.add(i) = i as u32;
            }
            let current = self.import_pixels(&pixels, w, h, stride)?;
            let pool = self.device.create_query_pool(
                &vk::QueryPoolCreateInfo::default()
                    .query_type(vk::QueryType::TIMESTAMP)
                    .query_count(5),
                None,
            );
            let pool = match pool {
                Ok(p) => p,
                Err(e) => {
                    self.destroy_prev_frame(current);
                    return Err(e.into());
                }
            };
            let result = (|| -> Result<Vec<Cdf53GpuSample>, GpuError> {
                let mut samples = Vec::with_capacity(reps);
                let have_sg = self.cdf53_encode_sg.is_some();
                for _ in 0..reps {
                    let cmd = self.begin_frame_cmd()?;
                    self.device.begin_command_buffer(
                        cmd,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )?;
                    self.device.cmd_reset_query_pool(cmd, pool, 0, 5);
                    let to_general = vk::ImageMemoryBarrier::default()
                        .old_layout(vk::ImageLayout::PREINITIALIZED)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(current.image)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: 1,
                        })
                        .src_access_mask(vk::AccessFlags::HOST_WRITE)
                        .dst_access_mask(vk::AccessFlags::SHADER_READ);
                    self.device.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::HOST,
                        vk::PipelineStageFlags::COMPUTE_SHADER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        std::slice::from_ref(&to_general),
                    );
                    // Each stamp waits for every earlier dispatch; the barrier after it keeps
                    // the next stage from starting before the stamp.
                    let stamp = |i: u32| {
                        self.device.cmd_write_timestamp(
                            cmd,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            pool,
                            i,
                        );
                        let order = vk::MemoryBarrier::default()
                            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                            .dst_access_mask(vk::AccessFlags::SHADER_READ);
                        self.device.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::PipelineStageFlags::COMPUTE_SHADER,
                            vk::DependencyFlags::empty(),
                            std::slice::from_ref(&order),
                            &[],
                            &[],
                        );
                    };
                    let direct = |k: u32| StageDispatch::Direct(k, 1, 1);
                    let list = self.cdf53_fallback_list.buffer;
                    stamp(0);
                    let g_fwd = self.run_cdf53_forward_stage(
                        cmd,
                        current.view,
                        cols,
                        rows,
                        list,
                        self.cdf53_coefficients_buffer,
                        direct(n as u32),
                    )?;
                    stamp(1);
                    let g_wg = self.run_cdf53_encode_stage(
                        cmd,
                        Cdf53Encoder::Workgroup,
                        current.view,
                        cols,
                        rows,
                        list,
                        &self.cdf53_fallback_out,
                        true,
                        direct(n as u32),
                    )?;
                    stamp(2);
                    let g_sg = if have_sg {
                        Some(self.run_cdf53_encode_stage(
                            cmd,
                            Cdf53Encoder::Subgroup,
                            current.view,
                            cols,
                            rows,
                            list,
                            &self.cdf53_fallback_out,
                            true,
                            direct(n as u32),
                        )?)
                    } else {
                        None
                    };
                    stamp(3);
                    let g_empty = self.run_cdf53_encode_stage(
                        cmd,
                        Cdf53Encoder::Workgroup,
                        current.view,
                        cols,
                        rows,
                        list,
                        &self.cdf53_fallback_out,
                        true,
                        direct(0),
                    )?;
                    stamp(4);
                    self.device.end_command_buffer(cmd)?;
                    self.submit_frame_cmd_and_wait(cmd)?;
                    let mut t = [0u64; 5];
                    self.device.get_query_pool_results(
                        pool,
                        0,
                        &mut t,
                        vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                    )?;
                    drop((g_fwd, g_wg, g_sg, g_empty));
                    let us = |a: usize, b: usize| {
                        ((t[b] & mask).wrapping_sub(t[a] & mask) & mask) as f64 * period / 1000.0
                    };
                    samples.push(Cdf53GpuSample {
                        forward_us: us(0, 1),
                        encode_wg_us: us(1, 2),
                        encode_sg_us: have_sg.then(|| us(2, 3)),
                        empty_us: us(3, 4),
                    });
                }
                Ok(samples)
            })();
            self.device.destroy_query_pool(pool, None);
            self.destroy_prev_frame(current);
            result.map(Some)
        }
    }
}

#[cfg(test)]
mod merge_tests {
    use super::merge_runs;

    #[test]
    fn few_runs_are_left_alone() {
        let runs = [(0, 2), (5, 1), (9, 3)];
        assert_eq!(merge_runs(&runs, 3), runs.to_vec());
        assert_eq!(merge_runs(&[], 3), vec![]);
    }

    #[test]
    fn the_smallest_gap_is_joined_first_and_every_row_stays_covered() {
        // Gaps: 1 (rows 2), 5, 1 (row 12).
        let runs = [(0, 2), (3, 1), (9, 2), (12, 1)];
        let m = merge_runs(&runs, 3);
        assert_eq!(m, vec![(0, 4), (9, 2), (12, 1)]);
        let m = merge_runs(&runs, 2);
        assert_eq!(m, vec![(0, 4), (9, 4)]);
        let m = merge_runs(&runs, 1);
        assert_eq!(m, vec![(0, 13)]);
        for out in [merge_runs(&runs, 3), merge_runs(&runs, 2), m] {
            for &(f, n) in &runs {
                for r in f..f + n {
                    assert!(out.iter().any(|&(of, on)| r >= of && r < of + on));
                }
            }
        }
    }
}
