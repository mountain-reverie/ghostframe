// SPDX-License-Identifier: MIT OR Apache-2.0
//! PalRle compute decode.
//!
//! Dispatch is `(num_tiles, 2, 2)` with `@workgroup_size(16, 16, 1)` -- four
//! workgroups per tile, arranged 2x2, each covering a 16x16 sub-region of
//! the 32x32 tile. This is NOT arbitrary: WebGPU's portable
//! `maxComputeInvocationsPerWorkgroup` is 256, and one workgroup per 32x32
//! tile would need 1024 invocations, which fails pipeline validation on
//! common adapters (including the `downlevel_defaults` limits this crate's
//! `WgpuContext` requests) and silently writes no pixels at all.
//!
//! Mirrors the retired TypeScript renderer's `palrle.ts`, the reference
//! implementation this was ported from.

#[cfg(not(target_arch = "wasm32"))]
use crate::GpuError;
use crate::framebuffer::Framebuffer;

const SHADER_SRC: &str = include_str!("../../../shaders/client/palrle_decode.wgsl");

/// Bytes per `TileWork` entry: 8 x u32 (tile_x, tile_y, palette_id, count,
/// payload_off, and three padding words). The padding is load-bearing: the
/// shader's `array<TileWork>` stride depends on it being exactly 32 bytes.
const TILE_WORK_STRIDE: u64 = 32;

/// Bytes of packed 4-bit indices per tile (32x32 pixels, two per byte).
const INDICES_STRIDE: u64 = 512;

/// Bytes per tile's error slot.
const ERROR_STRIDE: u64 = 4;

/// Bytes per palette slot in the atlas: 16 colours x 4 bytes (BGRA) each.
const PALETTE_SLOT_STRIDE: u64 = 64;

/// Total palette atlas size: 256 possible palette ids x 64 bytes each.
const PALETTE_ATLAS_SIZE: u64 = 256 * PALETTE_SLOT_STRIDE;

/// The per-batch buffers of one chunk of a batch (see [`super::dispatch`]): a
/// batch longer than one dispatch may carry is split, and every chunk has its
/// own buffers, so the queue writes of all chunks, which run ahead of the
/// submit's commands, do not overwrite each other.
#[derive(Default)]
struct Chunk {
    tile_work_buffer: Option<wgpu::Buffer>,
    indices_buffer: Option<wgpu::Buffer>,
    errors_buffer: Option<wgpu::Buffer>,
    /// Tile capacity of the buffers above (not bytes).
    tile_capacity: usize,
    /// The bind group over the atlas, the chunk's buffers and the framebuffer
    /// view, with the [`Framebuffer::epoch`] it was built for. Dropped when the
    /// buffers grow; rebuilt when the framebuffer's texture is replaced.
    bind_group: Option<(u64, wgpu::BindGroup)>,
}

impl Chunk {
    /// Ensure the buffers can hold at least `capacity` tiles, growing (never
    /// shrinking) as needed, and drop the bind group over them.
    fn ensure_capacity(&mut self, device: &wgpu::Device, capacity: usize) {
        if capacity <= self.tile_capacity {
            return;
        }
        self.tile_work_buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ghostframe-palrle-tile-work"),
            size: capacity as u64 * TILE_WORK_STRIDE,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        self.indices_buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ghostframe-palrle-indices"),
            size: capacity as u64 * INDICES_STRIDE,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        self.errors_buffer = Some(device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ghostframe-palrle-errors"),
            size: capacity as u64 * ERROR_STRIDE,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        self.tile_capacity = capacity;
        self.bind_group = None;
    }
}

pub struct PalRlePipeline {
    pipeline: wgpu::ComputePipeline,
    palette_atlas: wgpu::Buffer,
    /// Chunk 0 holds any batch of up to [`max_tiles_per_dispatch`] tiles (every
    /// batch, short of an 8192x8192 repaint); more are made on demand.
    chunks: Vec<Chunk>,
    /// One slot per tile of the whole batch: every chunk's error slots are
    /// copied here, in batch order, for the readback.
    errors_staging: Option<wgpu::Buffer>,
    /// Tile capacity of `errors_staging` (not bytes).
    staging_capacity: usize,
    /// Number of tiles dispatched in the most recent `decode` call, i.e.
    /// how many error slots are valid to read back.
    last_batch_size: usize,
    /// How many of those tiles each chunk of the most recent `decode` held.
    last_chunk_lens: Vec<usize>,
    /// Tests only: a smaller chunk than the device's, to split a short batch.
    #[cfg(any(test, feature = "test-support"))]
    max_tiles_override: Option<usize>,
}

impl PalRlePipeline {
    /// Drop the cached bind group that holds the framebuffer's view, so a
    /// replaced framebuffer texture is not kept alive by it.
    pub fn drop_framebuffer_cache(&mut self) {
        for chunk in &mut self.chunks {
            chunk.bind_group = None;
        }
    }

    pub fn new(device: &wgpu::Device) -> Self {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("ghostframe-palrle-shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER_SRC.into()),
        });

        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("ghostframe-palrle-pipeline"),
            layout: None,
            module: &module,
            entry_point: Some("main"),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            cache: None,
        });

        let palette_atlas = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ghostframe-palrle-palette-atlas"),
            size: PALETTE_ATLAS_SIZE,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        PalRlePipeline {
            pipeline,
            palette_atlas,
            chunks: Vec::new(),
            errors_staging: None,
            staging_capacity: 0,
            last_batch_size: 0,
            last_chunk_lens: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            max_tiles_override: None,
        }
    }

    /// Tests only: split batches into chunks of at most `n` tiles, as a device
    /// with a small dispatch limit would.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_max_tiles_per_dispatch(&mut self, n: Option<usize>) {
        self.max_tiles_override = n;
    }

    fn tiles_per_dispatch(&self, device: &wgpu::Device) -> usize {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(n) = self.max_tiles_override {
            return n.max(1);
        }
        super::dispatch::max_tiles_per_dispatch(
            &device.limits(),
            &[TILE_WORK_STRIDE, INDICES_STRIDE, ERROR_STRIDE],
        )
    }

    /// `colors` is BGRA, matching the wire and `Event::PaletteUpdated`.
    /// Written at byte offset `palette_id * 64`, matching the shader's
    /// `palette_atlas[work.palette_id * 16u + color_idx]` indexing (16 u32
    /// words = 64 bytes per palette).
    pub fn upload_palette(&mut self, queue: &wgpu::Queue, palette_id: u8, colors: &[[u8; 4]; 16]) {
        let mut data = Vec::with_capacity(64);
        for c in colors {
            data.extend_from_slice(c);
        }
        queue.write_buffer(
            &self.palette_atlas,
            palette_id as u64 * PALETTE_SLOT_STRIDE,
            &data,
        );
    }

    /// Zero every palette, as a session reset must: the next session's
    /// palettes arrive as `PaletteUpdated` events, and until they do a tile
    /// that names a stale one should draw nothing rather than the old colours.
    pub fn clear_palettes(&mut self, queue: &wgpu::Queue) {
        queue.write_buffer(&self.palette_atlas, 0, &[0u8; PALETTE_ATLAS_SIZE as usize]);
    }

    /// Ensure the staging buffer holds `capacity` error slots (never shrinks).
    fn ensure_staging(&mut self, device: &wgpu::Device, capacity: usize) {
        if capacity <= self.staging_capacity {
            return;
        }
        self.errors_staging = Some(device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("ghostframe-palrle-errors-staging"),
            size: capacity as u64 * ERROR_STRIDE,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        }));
        self.staging_capacity = capacity;
    }

    /// Record copies of the last batch's error slots, every chunk's after the
    /// one before, into `staging`.
    fn copy_errors(&self, encoder: &mut wgpu::CommandEncoder, staging: &wgpu::Buffer) {
        let mut at = 0u64;
        for (chunk, &len) in self.chunks.iter().zip(&self.last_chunk_lens) {
            let bytes = len as u64 * ERROR_STRIDE;
            if let (Some(errors), true) = (chunk.errors_buffer.as_ref(), bytes > 0) {
                encoder.copy_buffer_to_buffer(errors, 0, staging, at, bytes);
            }
            at += bytes;
        }
    }

    /// Decode `tiles` in a submit of its own; see [`PalRlePipeline::encode`]
    /// for the form a frame uses.
    pub fn decode(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        fb: &Framebuffer,
        tiles: &[(u16, u16, u8, u8, Vec<u8>)],
    ) {
        crate::submit::submit_now(device, queue, "ghostframe-palrle-decode", |e| {
            self.encode(device, queue, e, fb, tiles)
        });
    }

    /// Record the decode of `tiles`, (tile_x, tile_y, palette_id, count,
    /// indices) where `indices` is exactly 512 bytes. `count` is the palette
    /// entry count; an index >= count is an out-of-range error the shader
    /// records. Returns whether anything was recorded.
    ///
    /// The per-batch buffers are written through the queue now, which wgpu
    /// runs ahead of the commands of the next submit, so call this at most
    /// once per encoder: a second call would overwrite the first's tiles
    /// before either's dispatch ran. [`PalRlePipeline::take_errors`] reads
    /// the slots after that submit.
    pub fn encode(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        fb: &Framebuffer,
        tiles: &[(u16, u16, u8, u8, Vec<u8>)],
    ) -> bool {
        if tiles.is_empty() {
            self.last_batch_size = 0;
            self.last_chunk_lens.clear();
            return false;
        }

        let per = self.tiles_per_dispatch(device);
        let ranges: Vec<_> = super::dispatch::chunks(tiles.len(), per).collect();
        while self.chunks.len() < ranges.len() {
            self.chunks.push(Chunk::default());
        }
        self.ensure_staging(device, tiles.len());
        let epoch = fb.epoch();

        for (chunk, range) in self.chunks.iter_mut().zip(&ranges) {
            let part = &tiles[range.clone()];
            chunk.ensure_capacity(device, part.len());

            let mut tile_work = Vec::with_capacity(part.len() * TILE_WORK_STRIDE as usize);
            let mut indices = Vec::with_capacity(part.len() * INDICES_STRIDE as usize);
            for (i, (tile_x, tile_y, palette_id, count, tile_indices)) in part.iter().enumerate() {
                debug_assert_eq!(
                    tile_indices.len(),
                    INDICES_STRIDE as usize,
                    "PalRle tile indices must be exactly 512 bytes"
                );
                tile_work.extend_from_slice(&(*tile_x as u32).to_le_bytes());
                tile_work.extend_from_slice(&(*tile_y as u32).to_le_bytes());
                tile_work.extend_from_slice(&(*palette_id as u32).to_le_bytes());
                tile_work.extend_from_slice(&(*count as u32).to_le_bytes());
                // Within the chunk's own indices buffer.
                tile_work.extend_from_slice(&(i as u32 * INDICES_STRIDE as u32).to_le_bytes());
                // Padding: three zero u32 words.
                tile_work.extend_from_slice(&0u32.to_le_bytes());
                tile_work.extend_from_slice(&0u32.to_le_bytes());
                tile_work.extend_from_slice(&0u32.to_le_bytes());

                indices.extend_from_slice(tile_indices);
            }

            let tile_work_buffer = chunk
                .tile_work_buffer
                .as_ref()
                .expect("ensure_capacity set it");
            let indices_buffer = chunk
                .indices_buffer
                .as_ref()
                .expect("ensure_capacity set it");
            let errors_buffer = chunk
                .errors_buffer
                .as_ref()
                .expect("ensure_capacity set it");
            queue.write_buffer(tile_work_buffer, 0, &tile_work);
            queue.write_buffer(indices_buffer, 0, &indices);

            // Zero the error slots for this batch before dispatch, or
            // `take_errors` would report stale failures from a previous frame.
            // A recorded clear, so it runs before the dispatch below and needs no
            // staging write.
            encoder.clear_buffer(errors_buffer, 0, Some(part.len() as u64 * ERROR_STRIDE));

            if chunk.bind_group.as_ref().map(|(e, _)| *e) != Some(epoch) {
                let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("ghostframe-palrle-bind-group"),
                    layout: &self.pipeline.get_bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: self.palette_atlas.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: tile_work_buffer.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: indices_buffer.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::TextureView(fb.view()),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: errors_buffer.as_entire_binding(),
                        },
                    ],
                });
                chunk.bind_group = Some((epoch, bind_group));
            }
        }

        {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("ghostframe-palrle-pass"),
                timestamp_writes: None,
            });
            pass.set_pipeline(&self.pipeline);
            for (chunk, range) in self.chunks.iter().zip(&ranges) {
                let (_, bind_group) = chunk.bind_group.as_ref().expect("just set");
                pass.set_bind_group(0, bind_group, &[]);
                // Four workgroups per tile in a 2x2 arrangement -- see module
                // doc comment for why this can't be a single (num_tiles, 1, 1)
                // dispatch of 32x32 workgroups.
                pass.dispatch_workgroups(range.len() as u32, 2, 2);
            }
        }

        self.last_batch_size = tiles.len();
        self.last_chunk_lens = ranges.iter().map(|r| r.len()).collect();
        true
    }

    /// Read back and clear the per-tile error slots from the last `decode`.
    /// Returns (tile_index_within_batch, code) for each non-zero slot.
    ///
    /// Fails (rather than panics) when the device cannot be polled or the
    /// staging buffer cannot be mapped, e.g. after device loss.
    ///
    /// Native only: it blocks on the device, which a browser cannot do.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn take_errors(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<Vec<(u32, u32)>, GpuError> {
        if self.last_batch_size == 0 {
            return Ok(Vec::new());
        }

        let errors_staging = self
            .errors_staging
            .as_ref()
            .expect("decode ran, buffer exists");
        let read_bytes = self.last_batch_size as u64 * ERROR_STRIDE;

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("ghostframe-palrle-errors-readback"),
        });
        self.copy_errors(&mut encoder, errors_staging);
        crate::submit::submit(queue, encoder);

        let slice = errors_staging.slice(0..read_bytes);
        let (map_tx, map_rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = map_tx.send(r);
        });
        crate::device_poll::poll_catching(device, wgpu::PollType::wait_indefinitely())?;
        map_rx
            .recv()
            .map_err(|_| GpuError::Device("palrle errors map callback never ran".into()))?
            .map_err(|e| GpuError::Device(format!("map palrle errors staging buffer: {e}")))?;

        let mut result = Vec::new();
        {
            let mapped = slice
                .get_mapped_range()
                .map_err(|e| GpuError::Device(format!("palrle errors get_mapped_range: {e}")))?;
            for (i, chunk) in mapped.chunks_exact(ERROR_STRIDE as usize).enumerate() {
                let code = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if code != 0 {
                    result.push((i as u32, code));
                }
            }
        }
        errors_staging.unmap();

        Ok(result)
    }

    /// The non-blocking counterpart of [`PalRlePipeline::take_errors`], for
    /// targets that cannot wait on the device. Copies the first
    /// `tiles.len()` error slots into the staging buffer and starts the map;
    /// the result is published to `rb` when the map completes. Does nothing
    /// when `rb` says a readback still holds the staging buffer.
    pub fn start_errors_readback(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tiles: Vec<(u16, u16)>,
        rb: &crate::errors_readback::ErrorsReadback,
    ) {
        let Some(staging) = self.errors_staging.as_ref() else {
            return;
        };
        let read_bytes = tiles.len() as u64 * ERROR_STRIDE;
        if read_bytes == 0 || !rb.try_begin(tiles) {
            return;
        }
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("ghostframe-palrle-errors-readback"),
        });
        self.copy_errors(&mut encoder, staging);
        crate::submit::submit(queue, encoder);

        let staging = staging.clone();
        let for_map = staging.clone();
        let rb = rb.clone();
        for_map
            .slice(0..read_bytes)
            .map_async(wgpu::MapMode::Read, move |r| {
                let words = match r {
                    Ok(()) => {
                        let words = {
                            let view = staging.slice(0..read_bytes).get_mapped_range();
                            view.map(|v| {
                                v.chunks_exact(ERROR_STRIDE as usize)
                                    .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                                    .collect::<Vec<u32>>()
                            })
                            .map_err(|e| format!("get_mapped_range: {e}"))
                        };
                        // Unmap BEFORE publishing: `complete` is what lets the
                        // next tick copy into this buffer again.
                        staging.unmap();
                        words
                    }
                    Err(e) => Err(format!("map: {e}")),
                };
                rb.complete(words);
            });
    }
}
