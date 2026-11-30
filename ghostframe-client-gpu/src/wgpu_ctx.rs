// SPDX-License-Identifier: MIT OR Apache-2.0
use crate::config::PublishConfig;
use crate::GpuError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
// Both backends cache call-invariant lookups here: `ash` function tables and
// memory properties on Vulkan, EGL/GL entry points on GLES.
#[cfg(any(feature = "vulkan", feature = "gles"))]
use std::sync::OnceLock;

/// The EGL instance type `wgpu_hal::gles::AdapterContext::egl_instance` hands
/// back. wgpu-hal keeps its own alias private, so it is spelled out here —
/// which is exactly why `khronos-egl` must be pinned to the version wgpu-hal
/// resolves (see the workspace `Cargo.toml`). A mismatch makes this a
/// different type and the escape hatch unreachable.
#[cfg(feature = "gles")]
pub type EglInstance = khronos_egl::DynamicInstance<khronos_egl::EGL1_4>;

/// Everything an EGL extension call needs: the instance to load function
/// pointers from, the display, and the raw `EGLContext` that
/// `eglCreateImageKHR` wants when its target is a GL texture.
///
/// Handed to `export_gles.rs`/`import_gles.rs` by
/// [`WgpuContext::with_raw_egl`], which holds wgpu-hal's own context lock for
/// the duration — so the GL context is current and no wgpu-internal GL call
/// can interleave.
#[cfg(feature = "gles")]
pub struct EglCtx<'a> {
    pub egl: &'a EglInstance,
    pub display: khronos_egl::Display,
    /// `EGL_NO_CONTEXT` is null; a real context is non-null. Passed straight
    /// through to `eglCreateImageKHR`.
    pub context: *mut std::ffi::c_void,
}

/// What the device has reported about itself, from callbacks wgpu runs on
/// whatever thread polls it.
///
/// wgpu's default uncaptured-error handler panics, and a lost device fails every
/// later poll and submit, so without this one validation error in a diagnostic
/// path ends the render thread and a lost device surfaces only as a `poll`
/// error somewhere deep in a publish. Here both are recorded instead: the render
/// thread reads them once a frame (`lost`) and once a second (the error count).
/// Only a lost device is terminal; a validation error is reported and the
/// session carries on.
#[derive(Default)]
pub struct DeviceHealth {
    uncaptured: AtomicU64,
    first: Mutex<Vec<String>>,
    lost: Mutex<Option<String>>,
}

impl DeviceHealth {
    /// How many uncaptured-error messages are kept; the count goes on past it.
    pub const KEPT_MESSAGES: usize = 16;

    /// An error wgpu could not hand to a scope. Logged, counted, and the first
    /// [`Self::KEPT_MESSAGES`] kept. Never panics.
    pub fn record_uncaptured(&self, message: String) {
        self.uncaptured.fetch_add(1, Ordering::Relaxed);
        let mut first = self.first.lock().unwrap_or_else(|e| e.into_inner());
        if first.len() < Self::KEPT_MESSAGES {
            // Only the first few are logged at `error`: an error that repeats
            // every frame would otherwise log at the frame rate. The rest are
            // counted, and `debug` shows them.
            tracing::error!(%message, "wgpu uncaptured error");
            first.push(message);
        } else {
            tracing::debug!(%message, "wgpu uncaptured error (not kept)");
        }
    }

    /// The device was lost. `Destroyed` is our own teardown, not a failure, and
    /// is ignored. The first loss is the one kept.
    pub fn record_lost(&self, reason: wgpu::DeviceLostReason, message: &str) {
        if reason == wgpu::DeviceLostReason::Destroyed {
            return;
        }
        self.record_loss(&format!("device lost ({reason:?}): {message}"));
    }

    /// Record that the device is lost, for whatever `why`. The first loss is
    /// the one kept.
    pub fn record_loss(&self, why: &str) {
        tracing::error!(%why, "wgpu device lost");
        let mut lost = self.lost.lock().unwrap_or_else(|e| e.into_inner());
        if lost.is_none() {
            *lost = Some(why.to_string());
        }
    }

    /// How many uncaptured errors there have been.
    pub fn uncaptured_count(&self) -> u64 {
        self.uncaptured.load(Ordering::Relaxed)
    }

    /// The first uncaptured error's message, if there has been one.
    pub fn first_uncaptured(&self) -> Option<String> {
        self.first
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .first()
            .cloned()
    }

    /// Every kept uncaptured-error message (at most [`Self::KEPT_MESSAGES`]).
    pub fn uncaptured_messages(&self) -> Vec<String> {
        self.first.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Why the device is lost, if it is.
    pub fn lost(&self) -> Option<String> {
        self.lost.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Install the handlers on `device`. The closures hold only this record,
    /// never the device, so they make no cycle.
    fn install(device: &wgpu::Device) -> Arc<Self> {
        let health = Arc::new(Self::default());
        let sink = Arc::clone(&health);
        device.on_uncaptured_error(Arc::new(move |e: wgpu::Error| {
            sink.record_uncaptured(e.to_string());
        }));
        let sink = Arc::clone(&health);
        device.set_device_lost_callback(move |reason, message| {
            sink.record_lost(reason, &message);
        });
        health
    }
}

/// What a `poll` that may have panicked says. A panic is the device gone (see
/// [`WgpuContext::poll`]); a timeout or a wrong submission index is an error to
/// report, not a loss.
pub(crate) fn poll_outcome(
    polled: std::thread::Result<Result<wgpu::PollStatus, wgpu::PollError>>,
) -> Result<wgpu::PollStatus, GpuError> {
    match polled {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(e)) => Err(GpuError::Device(format!("poll: {e}"))),
        Err(payload) => {
            let why = payload
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "poll panicked".into());
            Err(GpuError::DeviceLost(why))
        }
    }
}

/// A wgpu device that can export its images as dmabufs.
///
/// ## Two tiers of capability, and why we only require the lower one
///
/// Exporting a `VkImage` as a dmabuf needs `VK_KHR_external_memory_fd` and
/// `VK_EXT_external_memory_dma_buf`. Negotiating an *explicit DRM format
/// modifier* — i.e. handing a consumer a tiled buffer and telling it which
/// tiling — additionally needs `VK_EXT_image_drm_format_modifier`.
///
/// wgpu surfaces these as two features. `VULKAN_EXTERNAL_MEMORY_FD` tracks the
/// first extension; `VULKAN_EXTERNAL_MEMORY_DMA_BUF` is set only when all
/// *three* are present (`wgpu-hal-30.0.1/src/vulkan/adapter.rs:1062-1065`).
///
/// Crucially, that second flag is only a *report*. wgpu-hal enables
/// `VK_KHR_external_memory_fd` and `VK_EXT_external_memory_dma_buf` on the
/// device whenever the driver supports them, with no feature gate at all
/// (`adapter.rs:1344-1352`). So a device can export dmabufs while wgpu
/// declines to advertise `VULKAN_EXTERNAL_MEMORY_DMA_BUF`.
///
/// That is not hypothetical: RADV on Polaris (Mesa 26.1.7, RX 480) ships
/// `VK_EXT_external_memory_dma_buf` but not `VK_EXT_image_drm_format_modifier`.
/// Requiring the combined flag would refuse to start on hardware that can
/// export perfectly well in linear tiling.
///
/// So we require only `VULKAN_EXTERNAL_MEMORY_FD` and record explicit-modifier
/// support separately. Without it the export path is limited to
/// `DRM_FORMAT_MOD_LINEAR`, which every consumer can import and which the
/// design already names as the universal fallback.
///
/// ## The escape hatch
///
/// wgpu-hal 30 can *import* a dmabuf (`vulkan::Device::texture_from_dmabuf_fd`)
/// but has no export counterpart, and wgpu itself exposes neither. So
/// `with_raw_device` hands out the underlying `VkDevice` for `export.rs`. That
/// is this crate's only unsafe surface.
pub struct WgpuContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    /// What the device has reported: uncaptured errors and its loss. Installed
    /// when the device is opened, so wgpu's panicking default handler never
    /// runs.
    health: Arc<DeviceHealth>,
    /// The embedder's publish knobs this context was opened with, for the
    /// export rings built on it ([`WgpuContext::publish_config`]).
    publish: PublishConfig,
    /// Exported images may use an explicitly negotiated tiling rather than
    /// being forced to `DRM_FORMAT_MOD_LINEAR`.
    ///
    /// Sourced per backend, because the capability is spelled differently:
    /// `VK_EXT_image_drm_format_modifier` on Vulkan (reported by wgpu as
    /// `VULKAN_EXTERNAL_MEMORY_DMA_BUF`, which also requires the other two
    /// extensions -- see the type doc above), and
    /// `EGL_EXT_image_dma_buf_import_modifiers` on GLES.
    pub explicit_modifiers: bool,
    /// Lazily-built caches for `import.rs`, which calls
    /// [`WgpuContext::ext_memory_fd`] and [`WgpuContext::memory_properties`]
    /// once per decoded frame (Task 9 imports a fresh dmabuf every frame).
    /// Both underlying calls are call-invariant for this device's lifetime
    /// but not free: `ash::khr::external_memory_fd::Device::new` walks
    /// `vkGetDeviceProcAddr` to build its whole function table, and
    /// `vkGetPhysicalDeviceMemoryProperties` copies a ~520-byte struct.
    /// Built once, on first use, and reused for every import after that.
    ///
    #[cfg(feature = "vulkan")]
    ext_memory_fd: OnceLock<ash::khr::external_memory_fd::Device>,
    #[cfg(feature = "vulkan")]
    mem_properties: OnceLock<ash::vk::PhysicalDeviceMemoryProperties>,
    /// The same thing for GLES, and for the same reason.
    ///
    /// `import_gles` resolves five EGL/GL entry points per imported plane, so
    /// ten per decoded frame if they are loaded per call. `get_proc_address` is
    /// not free, and per-call costs on this hardware have already been measured
    /// hurting this client once -- 178us per `write_texture` turned into an
    /// 11.7x speedup when batched. Loading these once is the cheap version of
    /// that lesson.
    ///
    /// An earlier draft of this comment said the GLES path imports each pool
    /// frame once at setup and so needed no cache. That was the plan in the
    /// design's §6.4; the implementation imports per decoded frame like the
    /// Vulkan path does, because caching textures by fd needs invalidation when
    /// the decoder's pool is rebuilt and fds are recycled -- the defect class
    /// that has already cost this project two debugging sessions. Caching the
    /// function pointers is the part that is safe to do without that.
    #[cfg(feature = "gles")]
    egl_image_fns: OnceLock<crate::egl_ffi::EglImageFns>,
    #[cfg(feature = "gles")]
    gl_tex_fns: OnceLock<crate::egl_ffi::GlTexFns>,
    /// The thread `new` ran on. GL contexts are current per-thread, so every
    /// entry point that touches the device must run here. See
    /// [`WgpuContext::assert_render_thread`].
    #[cfg(feature = "gles")]
    created_on: std::thread::ThreadId,
}

impl WgpuContext {
    /// `base` with the size limits set to what `adapter` offers: the buffer
    /// sizes (more than the portable defaults on desktop GPUs; asking for more
    /// than the adapter has would fail `request_device`) and the 1D/2D texture
    /// dimensions. `downlevel_defaults` caps the latter at 2048, which would
    /// make every remote picture wider or taller than that (2560x1440, 4K) fail
    /// texture validation. Nothing else changes, so shaders are still checked
    /// against the portable limits: workgroup sizes and per-stage binding
    /// counts are not size limits.
    pub(crate) fn with_adapter_size_limits(
        base: wgpu::Limits,
        adapter: &wgpu::Limits,
    ) -> wgpu::Limits {
        wgpu::Limits {
            max_storage_buffer_binding_size: adapter.max_storage_buffer_binding_size,
            max_buffer_size: adapter.max_buffer_size,
            max_texture_dimension_1d: adapter.max_texture_dimension_1d,
            max_texture_dimension_2d: adapter.max_texture_dimension_2d,
            ..base
        }
    }

    /// `limits` with the 2D texture limit lowered to `cap`, when there is one.
    /// Asking a device for less than the adapter offers is always allowed.
    fn capped(mut limits: wgpu::Limits, cap: Option<u32>) -> wgpu::Limits {
        if let Some(cap) = cap {
            limits.max_texture_dimension_2d = limits.max_texture_dimension_2d.min(cap);
        }
        limits
    }

    /// The largest width or height of a remote picture this device can hold:
    /// the wire bound or the device's 2D texture limit, whichever is smaller.
    pub fn max_frame_dimension(&self) -> u32 {
        ghostframe_client_core::MAX_FRAME_DIMENSION
            .min(self.device.limits().max_texture_dimension_2d)
    }

    /// Why the device is lost, if it is. A lost device is terminal: every later
    /// poll and submit fails.
    pub fn lost(&self) -> Option<String> {
        self.health.lost()
    }

    /// What the device has reported about itself.
    pub fn health(&self) -> &DeviceHealth {
        &self.health
    }

    /// [`wgpu::Device::poll`] that reports a lost device instead of unwinding.
    ///
    /// wgpu returns an error from `poll` only for a timeout or a wrong
    /// submission index; any other failure, a lost device included, is a panic
    /// inside wgpu (`handle_error_fatal`). The panic is caught here and becomes
    /// [`GpuError::DeviceLost`], and the loss is recorded in
    /// [`WgpuContext::health`] so [`WgpuContext::lost`] says so too. The panic
    /// hook has already printed the panic message by then; that is the cost of
    /// not being able to ask wgpu whether a poll will fail.
    pub fn poll(&self, poll_type: wgpu::PollType) -> Result<wgpu::PollStatus, GpuError> {
        let polled =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.device.poll(poll_type)));
        let outcome = poll_outcome(polled);
        if let Err(GpuError::DeviceLost(why)) = &outcome {
            self.health.record_loss(why);
        }
        outcome
    }

    /// The publish knobs this context was opened with.
    pub fn publish_config(&self) -> &PublishConfig {
        &self.publish
    }

    /// Whether the device runs on the GL/GLES backend (panfrost and kin),
    /// where a long submit trips the driver's job watchdog.
    pub fn is_gl(&self) -> bool {
        self.adapter.get_info().backend == wgpu::Backend::Gl
    }

    #[cfg(feature = "vulkan")]
    pub fn new() -> Result<Self, GpuError> {
        Self::new_with(&PublishConfig::default())
    }

    /// [`WgpuContext::new`] with the embedder's publish knobs. Only
    /// `plain_device_open` matters to the device; the context does not read
    /// the environment.
    #[cfg(feature = "vulkan")]
    pub fn new_with(publish: &PublishConfig) -> Result<Self, GpuError> {
        Self::open(None, publish)
    }

    /// [`WgpuContext::new`] with the device's 2D texture limit lowered to at
    /// most `max_texture_dimension_2d`, as a small adapter would report. For
    /// tests of the size-refusal paths, which a desktop GPU's 16384 never
    /// reaches (the wire bound is 8192).
    #[cfg(feature = "vulkan")]
    pub fn new_with_texture_limit(max_texture_dimension_2d: u32) -> Result<Self, GpuError> {
        Self::open(Some(max_texture_dimension_2d), &PublishConfig::default())
    }

    #[cfg(feature = "vulkan")]
    fn open(texture_cap: Option<u32>, publish: &PublishConfig) -> Result<Self, GpuError> {
        // NB: wgpu 30 takes the descriptor by value. `InstanceDescriptor`
        // has no `Default` impl (unlike `DeviceDescriptor`); the
        // constructor for "no display handle" is
        // `new_without_display_handle`.
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            ..Default::default()
        }))
        .map_err(|_| GpuError::NoAdapter)?;

        // Require fd export up front. A client that cannot export at all
        // should refuse to start rather than hand its consumer nothing.
        if !adapter
            .features()
            .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_FD)
        {
            return Err(GpuError::AdapterCannotExport {
                adapter: adapter.get_info().name,
            });
        }

        // Explicit modifiers are a bonus, not a requirement. See the type doc.
        let explicit_modifiers = adapter
            .features()
            .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF);
        if !explicit_modifiers {
            tracing::info!(
                adapter = %adapter.get_info().name,
                "VK_EXT_image_drm_format_modifier unavailable; \
                 exported buffers will be DRM_FORMAT_MOD_LINEAR only"
            );
        }

        let device_desc = wgpu::DeviceDescriptor {
            label: Some("ghostframe-client"),
            // Storage writes to the BGRA export let the compute export copy
            // touch only the damaged tiles; without it the ring keeps the
            // render-pass blit. Asked for only where the adapter has it, so it
            // never costs a device that lacks it.
            required_features: wgpu::Features::VULKAN_EXTERNAL_MEMORY_FD
                | (adapter.features() & wgpu::Features::BGRA8UNORM_STORAGE),
            // downlevel_defaults caps maxComputeInvocationsPerWorkgroup at
            // the portable 256 that palrle_decode.wgsl was designed around,
            // so a limit the browser would not have is not silently
            // available here. It also caps maxStorageBuffersPerShaderStage
            // at 4, which is BELOW the WebGPU spec's own default of 8; a
            // few native pipelines bind more than 4 storage buffers, so
            // raise that one limit back up to the spec default. (The web
            // client's multi-pass CDF 5/3 shaders that once needed 7 are
            // gone; the grid, shaders/client/cdf53_reconstruct.wgsl, is
            // shared with the browser through ghostframe-render.)
            //
            // The storage binding size is raised to what this adapter offers
            // (downlevel says 128 MiB, which would send an 8K frame's CDF 5/3
            // plane store -- 174 MB -- to the CPU on a GPU that could hold it).
            required_limits: Self::capped(
                wgpu::Limits {
                    max_storage_buffers_per_shader_stage: 8,
                    ..Self::with_adapter_size_limits(
                        wgpu::Limits::downlevel_defaults(),
                        &adapter.limits(),
                    )
                },
                texture_cap,
            ),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
            ..Default::default()
        };
        // wgpu-hal does not enable `VK_KHR_external_semaphore_fd`, which the
        // export fence (`fence.rs`) needs, so open the device through its hook
        // when the driver has it. Any trouble there is not worth refusing to
        // start over: the plain path is what the client ran on before, and the
        // ring falls back to waiting on the GPU without the extension.
        let custom = if publish.plain_device_open {
            None
        } else {
            Self::open_with_semaphore_fd(&adapter, &device_desc)
        };
        let (device, queue) = match custom {
            Some(pair) => pair,
            None => pollster::block_on(adapter.request_device(&device_desc))
                .map_err(|e| GpuError::Vulkan(format!("request_device: {e}")))?,
        };

        let health = DeviceHealth::install(&device);
        Ok(WgpuContext {
            instance,
            adapter,
            device,
            queue,
            health,
            publish: publish.clone(),
            explicit_modifiers,
            #[cfg(feature = "vulkan")]
            ext_memory_fd: OnceLock::new(),
            #[cfg(feature = "vulkan")]
            mem_properties: OnceLock::new(),
            #[cfg(feature = "gles")]
            egl_image_fns: OnceLock::new(),
            #[cfg(feature = "gles")]
            gl_tex_fns: OnceLock::new(),
        })
    }

    /// Open the device like `Adapter::request_device` would, with
    /// `VK_KHR_external_semaphore_fd` (and its dependency) added. `None` if
    /// anything about that looks doubtful, so the caller can take the plain path.
    ///
    /// `create_device_from_hal` skips the request-time checks `request_device`
    /// makes, so they are repeated here first. The extension list is checked
    /// against the driver before the hal open, because a `vkCreateDevice` that
    /// reports a missing extension is a panic in wgpu-hal, not an error; the
    /// whole attempt is also wrapped in `catch_unwind` so nothing on this
    /// optional path can take the client down.
    #[cfg(feature = "vulkan")]
    fn open_with_semaphore_fd(
        adapter: &wgpu::Adapter,
        desc: &wgpu::DeviceDescriptor<'_>,
    ) -> Option<(wgpu::Device, wgpu::Queue)> {
        if !adapter.features().contains(desc.required_features)
            || !desc.required_limits.check_limits(&adapter.limits())
        {
            return None;
        }
        let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Self::open_with_semaphore_fd_inner(adapter, desc)
        }));
        match attempt {
            Ok(opened) => opened,
            Err(_) => {
                tracing::warn!("opening the device with external-semaphore support panicked");
                None
            }
        }
    }

    #[cfg(feature = "vulkan")]
    fn open_with_semaphore_fd_inner(
        adapter: &wgpu::Adapter,
        desc: &wgpu::DeviceDescriptor<'_>,
    ) -> Option<(wgpu::Device, wgpu::Queue)> {
        let wanted = [
            ash::khr::external_semaphore::NAME,
            ash::khr::external_semaphore_fd::NAME,
        ];
        let open = {
            // SAFETY: the borrowed hal adapter lives to the end of this block; it
            // is only read, and used to open one device.
            let hal_adapter = unsafe { adapter.as_hal::<wgpu_hal::api::Vulkan>() }?;
            let instance = hal_adapter.shared_instance().raw_instance();
            // SAFETY: a read-only query on the adapter's own physical device.
            let supported = unsafe {
                instance.enumerate_device_extension_properties(hal_adapter.raw_physical_device())
            }
            .ok()?;
            let has = |name: &std::ffi::CStr| {
                supported
                    .iter()
                    .any(|p| p.extension_name_as_c_str() == Ok(name))
            };
            if !wanted.iter().all(|name| has(name)) {
                return None;
            }
            // SAFETY: the callback only appends extensions the driver listed
            // as supported, which is all the hal contract permits.
            unsafe {
                hal_adapter.open_with_callback(
                    desc.required_features,
                    &desc.required_limits,
                    &desc.memory_hints,
                    Some(Box::new(
                        move |args: wgpu_hal::vulkan::CreateDeviceCallbackArgs<'_, '_, '_>| {
                            for name in wanted {
                                if !args.extensions.contains(&name) {
                                    args.extensions.push(name);
                                }
                            }
                        },
                    )),
                )
            }
            .ok()?
        };
        // SAFETY: `open` was just opened from this adapter with the features and
        // limits `desc` carries, which the caller checked the adapter supports.
        unsafe { adapter.create_device_from_hal::<wgpu_hal::api::Vulkan>(open, desc) }.ok()
    }

    /// GLES/EGL context, for GPUs with no Vulkan driver at all.
    ///
    /// Must be called on the thread that will own rendering: an EGL context is
    /// current per-thread, and wgpu-hal's gles backend takes an internal lock
    /// around its GL calls that makes a cross-thread violation look like it
    /// works under light load. The thread id is recorded here and checked by
    /// [`WgpuContext::assert_render_thread`].
    #[cfg(feature = "gles")]
    pub fn new() -> Result<Self, GpuError> {
        Self::new_with(&PublishConfig::default())
    }

    /// [`WgpuContext::new`] with the embedder's publish knobs. Only
    /// `plain_device_open` matters to the device; the context does not read
    /// the environment.
    #[cfg(feature = "gles")]
    pub fn new_with(publish: &PublishConfig) -> Result<Self, GpuError> {
        Self::open(None, publish)
    }

    /// [`WgpuContext::new`] with the device's 2D texture limit lowered to at
    /// most `max_texture_dimension_2d`, as a small adapter would report. For
    /// tests of the size-refusal paths, which a desktop GPU's 16384 never
    /// reaches (the wire bound is 8192).
    #[cfg(feature = "gles")]
    pub fn new_with_texture_limit(max_texture_dimension_2d: u32) -> Result<Self, GpuError> {
        Self::open(Some(max_texture_dimension_2d), &PublishConfig::default())
    }

    #[cfg(feature = "gles")]
    fn open(texture_cap: Option<u32>, publish: &PublishConfig) -> Result<Self, GpuError> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::GL,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            ..Default::default()
        }))
        .map_err(|_| GpuError::NoAdapter)?;

        let adapter_name = adapter.get_info().name;
        {
            let info = adapter.get_info();
            tracing::info!(
                adapter = %info.name,
                driver = %info.driver,
                driver_info = %info.driver_info,
                backend = ?info.backend,
                "GPU adapter selected"
            );
        }

        // Ask EGL directly what it can do. wgpu has no feature bit for
        // `EGL_MESA_image_dma_buf_export` -- it is a MESA extension wgpu never
        // calls -- so the capability check has to go around wgpu, not through
        // it.
        let (can_export, explicit_modifiers) = {
            // SAFETY: the borrowed hal adapter does not outlive this block, and
            // nothing here mutates or destroys anything wgpu owns -- both calls
            // are read-only EGL queries.
            let hal_adapter = unsafe { adapter.as_hal::<wgpu_hal::api::Gles>() }
                .ok_or_else(|| GpuError::Egl("adapter is not the GLES backend".into()))?;
            let ctx = hal_adapter.adapter_context();
            let egl = ctx.egl_instance().ok_or_else(|| {
                GpuError::Egl(
                    "no EGL instance on this adapter (externally created context?), \
                     so dmabuf export is unreachable"
                        .into(),
                )
            })?;
            let display = ctx
                .raw_display()
                .copied()
                .ok_or_else(|| GpuError::Egl("no EGLDisplay on this adapter".into()))?;
            let exts = egl
                .query_string(Some(display), khronos_egl::EXTENSIONS)
                .map_err(|e| GpuError::Egl(format!("query EGL_EXTENSIONS: {e}")))?
                .to_string_lossy()
                .into_owned();
            tracing::debug!(%exts, "EGL display extensions");
            (
                exts.split_whitespace()
                    .any(|e| e == "EGL_MESA_image_dma_buf_export"),
                exts.split_whitespace()
                    .any(|e| e == "EGL_EXT_image_dma_buf_import_modifiers"),
            )
        };

        // Same rule as the Vulkan path: a client that cannot export at all
        // should refuse to start rather than hand its consumer nothing.
        if !can_export {
            return Err(GpuError::AdapterCannotExport {
                adapter: adapter_name,
            });
        }
        if !explicit_modifiers {
            tracing::info!(
                adapter = %adapter_name,
                "EGL_EXT_image_dma_buf_import_modifiers unavailable; \
                 exported buffers will be DRM_FORMAT_MOD_LINEAR only"
            );
        }

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("ghostframe-client"),
            // Nothing to require: dmabuf export here is an EGL extension, not
            // a wgpu feature, and it was already checked above.
            required_features: wgpu::Features::empty(),
            // NOT `downlevel_defaults()` unmodified. That asks for 256
            // invocations per workgroup, and GLES 3.1's guaranteed minimum is
            // 128 -- Mali-T860 reports exactly 128, so requesting 256 fails
            // `request_device` outright, before any shader runs, and the error
            // names the limit rather than the shader.
            //
            // 128 here and
            // `shader_validation.rs::MAX_WORKGROUP_INVOCATIONS` must agree:
            // this is what the device is asked for, that is what the shaders
            // are checked against. The storage-buffer bumps are the same as the
            // Vulkan path's and for the same reasons.
            required_limits: Self::capped(
                wgpu::Limits {
                    max_storage_buffers_per_shader_stage: 8,
                    max_compute_invocations_per_workgroup: 128,
                    max_compute_workgroup_size_x: 128,
                    max_compute_workgroup_size_y: 128,
                    ..Self::with_adapter_size_limits(
                        wgpu::Limits::downlevel_defaults(),
                        &adapter.limits(),
                    )
                },
                texture_cap,
            ),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
            ..Default::default()
        }))
        .map_err(|e| GpuError::Egl(format!("request_device: {e}")))?;

        let health = DeviceHealth::install(&device);
        Ok(WgpuContext {
            instance,
            adapter,
            device,
            queue,
            health,
            publish: publish.clone(),
            explicit_modifiers,
            egl_image_fns: OnceLock::new(),
            gl_tex_fns: OnceLock::new(),
            created_on: std::thread::current().id(),
        })
    }

    /// The `EGL_KHR_image_base` entry points, loaded once per context.
    ///
    /// Takes an `&EglCtx` rather than loading from `self` because
    /// `get_proc_address` needs the EGL instance, which only exists inside
    /// [`Self::with_raw_egl`]'s borrow.
    #[cfg(feature = "gles")]
    pub(crate) fn egl_image_fns(
        &self,
        egl_ctx: &EglCtx<'_>,
    ) -> Result<&crate::egl_ffi::EglImageFns, GpuError> {
        if let Some(fns) = self.egl_image_fns.get() {
            return Ok(fns);
        }
        let fns = crate::egl_ffi::EglImageFns::load(egl_ctx)?;
        // `set` losing a race is fine: both values are the same function
        // pointers, and the loser is dropped.
        let _ = self.egl_image_fns.set(fns);
        Ok(self
            .egl_image_fns
            .get()
            .expect("just set, or set by a racing caller"))
    }

    /// The GL entry points for binding an `EGLImage` to a texture, loaded once
    /// per context. See [`Self::egl_image_fns`].
    #[cfg(feature = "gles")]
    pub(crate) fn gl_tex_fns(
        &self,
        egl_ctx: &EglCtx<'_>,
    ) -> Result<&crate::egl_ffi::GlTexFns, GpuError> {
        if let Some(fns) = self.gl_tex_fns.get() {
            return Ok(fns);
        }
        let fns = crate::egl_ffi::GlTexFns::load(egl_ctx)?;
        let _ = self.gl_tex_fns.set(fns);
        Ok(self
            .gl_tex_fns
            .get()
            .expect("just set, or set by a racing caller"))
    }

    /// Panic in debug builds if called off the thread that created the context.
    ///
    /// An EGL context is current per-thread. wgpu-hal's gles backend guards its
    /// own GL calls with a mutex, so touching the device from another thread
    /// may appear to work and then fail under different timing -- the worst
    /// kind of bug to find later. `ghostframe-client-native` already confines
    /// GPU work to its render thread; this makes that an assertion rather than
    /// a convention.
    #[cfg(feature = "gles")]
    pub fn assert_render_thread(&self) {
        debug_assert_eq!(
            std::thread::current().id(),
            self.created_on,
            "WgpuContext used off the thread that created it. EGL contexts are \
             current per-thread; this is undefined behaviour that happens to \
             work sometimes."
        );
    }

    /// Run `f` with the EGL instance, display and context backing this device,
    /// holding wgpu-hal's context lock so the GL context is current.
    ///
    /// The GLES counterpart to [`WgpuContext::with_raw_device`], and for the
    /// same reason: wgpu can import a dmabuf but cannot export one, so
    /// `export_gles.rs` loads `eglExportDMABUFImageMESA` itself.
    ///
    /// The lock matters beyond currency. `eglCreateImageKHR` with a
    /// `EGL_GL_TEXTURE_2D_KHR` target reads GL state, and wgpu-hal serialises
    /// all of its own GL work behind this same lock; taking it here is what
    /// stops an export interleaving with a wgpu command submission on the
    /// same context. The glow handle it yields is deliberately not passed on —
    /// `f` has no business issuing GL commands, only EGL ones.
    ///
    /// Returns `None` if the backend is not GLES or the context was created
    /// externally (`Adapter::new_external`), in which case there is no EGL
    /// display to export through.
    #[cfg(feature = "gles")]
    pub fn with_raw_egl<R>(&self, f: impl FnOnce(&EglCtx<'_>) -> R) -> Option<R> {
        self.assert_render_thread();
        // SAFETY: the borrowed hal device does not outlive this call, and we
        // never destroy anything wgpu owns -- we only create EGLImages (and
        // destroy those same ones) and export fds for resources we allocated.
        let hal_dev = unsafe { self.device.as_hal::<wgpu_hal::api::Gles>() }?;
        let adapter_ctx = hal_dev.context();
        let egl = adapter_ctx.egl_instance()?;
        let display = adapter_ctx.raw_display().copied()?;
        let context = adapter_ctx.raw_context();
        let _gl_lock = adapter_ctx.lock();
        Some(f(&EglCtx {
            egl,
            display,
            context,
        }))
    }

    /// Cached `VK_KHR_external_memory_fd` device-extension function table.
    /// See the field doc on [`WgpuContext::ext_memory_fd`]'s storage for why
    /// this is cached rather than rebuilt on every call.
    #[cfg(feature = "vulkan")]
    pub(crate) fn ext_memory_fd(
        &self,
        instance: &ash::Instance,
        device: &ash::Device,
    ) -> &ash::khr::external_memory_fd::Device {
        self.ext_memory_fd
            .get_or_init(|| ash::khr::external_memory_fd::Device::new(instance, device))
    }

    /// Cached `vkGetPhysicalDeviceMemoryProperties` result.
    #[cfg(feature = "vulkan")]
    pub(crate) fn memory_properties(
        &self,
        instance: &ash::Instance,
        phys: ash::vk::PhysicalDevice,
    ) -> ash::vk::PhysicalDeviceMemoryProperties {
        *self.mem_properties.get_or_init(|| {
            // SAFETY: `instance` and `phys` are live handles borrowed from
            // `with_raw` for the duration of this call; this is a read-only
            // property query with no side effects to sequence against.
            unsafe { instance.get_physical_device_memory_properties(phys) }
        })
    }

    /// Run `f` with the raw Vulkan device and physical device.
    ///
    /// Returns `None` if the backend is not Vulkan. Used only by the
    /// export path, which wgpu does not provide.
    #[cfg(feature = "vulkan")]
    pub fn with_raw_device<R>(
        &self,
        f: impl FnOnce(&ash::Device, ash::vk::PhysicalDevice) -> R,
    ) -> Option<R> {
        // SAFETY: the borrowed device must not outlive `self`, and we must
        // never destroy anything wgpu owns -- we only allocate our own images.
        let hal_dev = unsafe { self.device.as_hal::<wgpu_hal::api::Vulkan>() }?;
        Some(f(hal_dev.raw_device(), hal_dev.raw_physical_device()))
    }

    /// Run `f` with the raw Vulkan instance, device, and physical device.
    ///
    /// `export.rs` needs the `ash::Instance` too, to construct the
    /// `VK_KHR_external_memory_fd` / `VK_EXT_image_drm_format_modifier`
    /// extension function-pointer tables, which `ash`'s device-extension
    /// wrappers require at construction time even though every call after
    /// that goes through the device.
    ///
    /// Returns `None` if the backend is not Vulkan.
    #[cfg(feature = "vulkan")]
    pub fn with_raw<R>(
        &self,
        f: impl FnOnce(&ash::Instance, &ash::Device, ash::vk::PhysicalDevice) -> R,
    ) -> Option<R> {
        // SAFETY: the borrowed instance/device must not outlive `self`, and
        // we must never destroy anything wgpu owns -- we only allocate our
        // own images bound to memory we export. (One deliberate exception to
        // "must not outlive": `upload_slab`'s `VkOwner` keeps an `ash::Device`
        // clone past this call, and a `wgpu::Device` clone alongside it so the
        // VkDevice stays alive for as long as that clone is used.)
        let hal_inst = unsafe { self.instance.as_hal::<wgpu_hal::api::Vulkan>() }?;
        // SAFETY: as above, for the device: we only borrow it and never destroy it.
        let hal_dev = unsafe { self.device.as_hal::<wgpu_hal::api::Vulkan>() }?;
        Some(f(
            hal_inst.shared_instance().raw_instance(),
            hal_dev.raw_device(),
            hal_dev.raw_physical_device(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{poll_outcome, DeviceHealth, WgpuContext};
    use crate::GpuError;

    #[test]
    fn a_poll_that_panics_is_a_lost_device_and_a_timeout_is_not() {
        // The poll that finishes.
        assert!(poll_outcome(Ok(Ok(wgpu::PollStatus::QueueEmpty))).is_ok());
        // What wgpu really does for a lost device: panic, with its message.
        let panicked = std::panic::catch_unwind(|| -> Result<wgpu::PollStatus, wgpu::PollError> {
            panic!("Error in Device::poll: device is lost")
        });
        match poll_outcome(panicked) {
            Err(GpuError::DeviceLost(why)) => assert!(why.contains("Device::poll"), "{why}"),
            other => panic!("expected DeviceLost, got {other:?}"),
        }
        // The errors wgpu does return are not a loss: the caller reports them
        // and the session goes on.
        for e in [
            wgpu::PollError::Timeout,
            wgpu::PollError::WrongSubmissionIndex(2, 1),
        ] {
            match poll_outcome(Ok(Err(e))) {
                Err(GpuError::Device(why)) => assert!(why.contains("poll"), "{why}"),
                other => panic!("expected Device, got {other:?}"),
            }
        }
    }

    #[test]
    fn uncaptured_errors_are_counted_and_only_the_first_few_are_kept() {
        let h = DeviceHealth::default();
        assert_eq!((h.uncaptured_count(), h.first_uncaptured()), (0, None));
        let n = DeviceHealth::KEPT_MESSAGES + 5;
        for i in 0..n {
            h.record_uncaptured(format!("error {i}"));
        }
        // Counted past the cap...
        assert_eq!(h.uncaptured_count(), n as u64);
        // ...but only the first ones are kept, in order.
        let kept = h.uncaptured_messages();
        assert_eq!(kept.len(), DeviceHealth::KEPT_MESSAGES);
        assert_eq!(kept[0], "error 0");
        assert_eq!(kept[DeviceHealth::KEPT_MESSAGES - 1], "error 15");
        assert_eq!(h.first_uncaptured().as_deref(), Some("error 0"));
        // An uncaptured error is not a loss.
        assert_eq!(h.lost(), None);
    }

    #[test]
    fn our_own_teardown_is_not_a_loss_and_the_first_loss_is_kept() {
        let h = DeviceHealth::default();
        h.record_lost(wgpu::DeviceLostReason::Destroyed, "destroyed by us");
        assert_eq!(h.lost(), None, "destroy() is not a failure");
        h.record_lost(wgpu::DeviceLostReason::Unknown, "gpu hang");
        let first = h.lost().expect("a loss");
        assert!(first.contains("gpu hang"), "{first}");
        h.record_lost(wgpu::DeviceLostReason::Unknown, "a later one");
        assert_eq!(h.lost().as_deref(), Some(first.as_str()));
    }

    #[test]
    fn size_limits_follow_the_adapter_and_shader_limits_do_not() {
        let base = wgpu::Limits::downlevel_defaults();
        let adapter = wgpu::Limits {
            max_texture_dimension_1d: 16384,
            max_texture_dimension_2d: 16384,
            max_buffer_size: 1 << 32,
            max_storage_buffer_binding_size: 1 << 30,
            max_compute_invocations_per_workgroup: 1024,
            max_storage_buffers_per_shader_stage: 64,
            ..wgpu::Limits::default()
        };
        let got = WgpuContext::with_adapter_size_limits(base.clone(), &adapter);

        // Premise: the portable defaults really are below what the adapter offers.
        assert_eq!(base.max_texture_dimension_2d, 2048);

        assert_eq!(got.max_texture_dimension_2d, 16384);
        assert_eq!(got.max_texture_dimension_1d, 16384);
        assert_eq!(got.max_buffer_size, 1 << 32);
        assert_eq!(got.max_storage_buffer_binding_size, 1 << 30);
        // Shader-relevant limits stay portable.
        assert_eq!(
            got.max_compute_invocations_per_workgroup,
            base.max_compute_invocations_per_workgroup
        );
        assert_eq!(
            got.max_storage_buffers_per_shader_stage,
            base.max_storage_buffers_per_shader_stage
        );
    }
}
