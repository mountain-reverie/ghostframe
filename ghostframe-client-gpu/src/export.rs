// SPDX-License-Identifier: MIT OR Apache-2.0
//! A `VkImage` whose memory is exported as a dmabuf file descriptor.
//!
//! ## Two export paths
//!
//! Which path runs is decided entirely by [`WgpuContext::explicit_modifiers`]
//! (see that type's doc comment for why the flag exists):
//!
//! - **LINEAR** (`explicit_modifiers == false`): there is no
//!   `VK_EXT_image_drm_format_modifier`, so there is no modifier
//!   negotiation at all. The image is created with plain
//!   `vk::ImageTiling::LINEAR`, and its one plane is read back with the
//!   ordinary `vk::ImageAspectFlags::COLOR` aspect -- the aspect Vulkan
//!   defines for non-modifier images. The reported modifier is always
//!   `DRM_FORMAT_MOD_LINEAR` (0), because that is the only tiling this path
//!   can produce.
//! - **Explicit modifier** (`explicit_modifiers == true`): the image is
//!   created with `vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT`, chained with
//!   `VkImageDrmFormatModifierListCreateInfoEXT` narrowed to exactly the
//!   modifier [`ExportedImage::choose_modifier`] picked (a driver given
//!   several candidates is free to choose among them; narrowing to one
//!   removes that ambiguity). Plane layouts on this path use
//!   `vk::ImageAspectFlags::MEMORY_PLANE_0_EXT`, *not* `COLOR` --
//!   `COLOR` on a `DRM_FORMAT_MODIFIER_EXT` image returns a zero stride,
//!   the classic symptom of reading the layout off the wrong aspect. The
//!   driver's actual choice is then confirmed with
//!   `vkGetImageDrmFormatModifierPropertiesEXT`, since narrowing the create
//!   list to one modifier is a request, not a guarantee.
//!
//! This machine (AMD RX 480 / RADV / Mesa 26.1.7) ships
//! `VK_EXT_external_memory_dma_buf` but not `VK_EXT_image_drm_format_modifier`,
//! so only the LINEAR path is exercised by `tests/gpu_export.rs` here. The
//! explicit-modifier path is written from the spec and the sibling LINEAR
//! path but has not run against real hardware; treat a report of trouble
//! there as plausible, not surprising.

use crate::dmabuf::{
    choose_modifier, dma_buf_sync, DMA_BUF_SYNC_END, DMA_BUF_SYNC_READ, DMA_BUF_SYNC_START,
    DRM_FORMAT_MOD_LINEAR,
};
use crate::wgpu_ctx::WgpuContext;
use crate::GpuError;
use ash::vk;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};

/// Re-exported so `ring.rs` and external consumers keep reaching it through
/// `export::PlaneLayout` after the type moved to `crate::dmabuf`. Both
/// backends expose it at the same path, so nothing downstream has to know
/// which one it was built against.
pub use crate::dmabuf::PlaneLayout;

/// Format every exported image uses. Single-plane, so the explicit-modifier
/// path's plane-count handling never has more than one plane to deal with.
// BGRA for the same reason as the GLES backend: X11/DRI3 reads a dmabuf
// as XRGB8888 at depth 24 / bpp 32, and there is no depth meaning RGBA.
const FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;

/// The fourcc of [`FORMAT`]: `DRM_FORMAT_ARGB8888`, `fourcc_code('A','R','2','4')`,
/// a 32-bit word of 0xAARRGGBB (bytes B,G,R,A in memory). Published to hosts as
/// `PublishedFrame::drm_format`; it must name the same layout as `FORMAT`. The
/// alpha channel is meaningless: the pixels are an opaque desktop.
pub(crate) const EXPORT_DRM_FORMAT: u32 = 0x3432_5241;

/// `FORMAT` expressed as the wgpu-facing type, for [`ExportedImage::as_wgpu_texture`].
/// Must name the same format as `FORMAT` -- there is deliberately only one
/// `const` for the Vulkan side and one for the wgpu side rather than a
/// runtime conversion, since a mismatch here would silently reinterpret
/// bytes.
const FORMAT_WGPU: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// A `VkImage` whose memory is exported as a dmabuf.
///
/// `Drop` waits (up to 10 s) for the GPU to finish writing the buffer. Once
/// it is confirmed idle, `Drop` destroys the image, then frees the memory, in
/// that order (freeing memory while still bound to a live image would be the
/// invalid sequence). If the wait times out or fails, it leaks both instead
/// (see [`exports_leaked_busy`]).
/// The dmabuf fd is owned exactly once, by the `OwnedFd`, which closes it on
/// drop.
pub struct ExportedImage {
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub width: u32,
    pub height: u32,
    pub modifier: u64,
    pub planes: Vec<PlaneLayout>,
    /// Whether the image was created with `STORAGE` usage, which is what lets
    /// the compute export copy write it. Needs the device's
    /// `BGRA8UNORM_STORAGE` feature and `STORAGE_IMAGE` in the format features
    /// of the tiling or modifier the image got; either missing leaves it off
    /// and the ring on the render-pass blit.
    storage: bool,
    fd: OwnedFd,
    // Kept only so `Drop` can call `destroy_image`/`free_memory`. Not
    // exposed: callers reach the device through `WgpuContext` for
    // everything else.
    device: ash::Device,
    /// A reference to the wgpu device `device` was taken from. `ash::Device` is
    /// a table of function pointers and owns nothing, so without this an image
    /// that outlived its `WgpuContext` (the ring and the host's published frames
    /// can) would call `vkDestroyImage` on a `VkDevice` wgpu had already
    /// destroyed. Declared last: `Drop::drop` runs before any field drops, so
    /// the device outlives the destroy calls. `None` only between creation and
    /// the end of [`ExportedImage::new`].
    keepalive: Option<wgpu::Device>,
}

impl std::fmt::Debug for ExportedImage {
    // `ash::Device` has no `Debug` impl, so it is omitted here rather than
    // deriving.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportedImage")
            .field("image", &self.image)
            .field("memory", &self.memory)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("modifier", &self.modifier)
            .field("planes", &self.planes)
            .field("storage", &self.storage)
            .field("fd", &self.fd.as_raw_fd())
            .finish()
    }
}

impl ExportedImage {
    /// `preferred` is the consumer's modifier list, most-preferred first.
    /// Empty means "library picks", which prefers `DRM_FORMAT_MOD_LINEAR`
    /// because it is the one every consumer can import.
    /// `host_visible` asks for memory the CPU can `mmap`, which
    /// [`ExportedImage::map_read`] needs.
    ///
    /// **Production should pass `false`.** A consumer imports the dmabuf
    /// into its own GPU and never touches it with the CPU, and demanding
    /// host visibility can cost real memory: on this hardware the
    /// host-visible VRAM heap is the 256 MiB PCI BAR aperture, against 7.75
    /// GiB of CPU-invisible VRAM. Constraining every export to the small
    /// heap so that a test-only readback works is the wrong trade for a
    /// library, and it also risks tests and production landing in different
    /// memory types -- the kind of divergence that makes a bug
    /// unreproducible.
    pub fn new(
        ctx: &WgpuContext,
        width: u32,
        height: u32,
        preferred: &[u64],
        host_visible: bool,
    ) -> Result<Self, GpuError> {
        // The device feature is the one half of storage support that is the
        // same for every image; the format-feature half depends on the tiling
        // and is checked where that is known.
        let bgra_storage = ctx
            .device
            .features()
            .contains(wgpu::Features::BGRA8UNORM_STORAGE);
        ctx.with_raw(|instance, device, phys| {
            let make = |bgra_storage: bool| {
                if ctx.explicit_modifiers {
                    Self::create_explicit(
                        host_visible,
                        bgra_storage,
                        instance,
                        device,
                        phys,
                        width,
                        height,
                        preferred,
                    )
                } else {
                    Self::create_linear(
                        host_visible,
                        bgra_storage,
                        instance,
                        device,
                        phys,
                        width,
                        height,
                        preferred,
                    )
                }
            };
            let made = match make(bgra_storage) {
                Ok(image) => Ok(image),
                // A driver that passed every query and still refuses the image
                // with STORAGE must not cost a machine that ran on the blit its
                // exports: try once more without it. A failure of any other
                // kind fails the same way again, and that one is returned.
                Err(why) if bgra_storage => {
                    tracing::warn!(
                        %why,
                        "creating the export image with STORAGE usage failed; \
                         retrying without it (exports will use the render-pass blit)"
                    );
                    make(false)
                }
                Err(why) => Err(why),
            };
            made.map(|mut image| {
                image.keepalive = Some(ctx.device.clone());
                image
            })
        })
        .ok_or_else(|| GpuError::Vulkan("wgpu is not running on the Vulkan backend".to_string()))?
    }

    pub fn raw_fd(&self) -> i32 {
        self.fd.as_raw_fd()
    }

    /// The usages the hal descriptor declares; the image was created with the
    /// matching Vulkan flags by [`ExportedImage::choose_usage`] (`COLOR_TARGET`
    /// is `COLOR_ATTACHMENT`, which that asks for wherever the driver allows).
    fn hal_usage(&self) -> wgpu::TextureUses {
        let base = wgpu::TextureUses::COPY_SRC | wgpu::TextureUses::COLOR_TARGET;
        if self.storage {
            base | wgpu::TextureUses::STORAGE_WRITE_ONLY | wgpu::TextureUses::STORAGE_READ_WRITE
        } else {
            base
        }
    }

    fn wgpu_usage(&self) -> wgpu::TextureUsages {
        let base = wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT;
        if self.storage {
            base | wgpu::TextureUsages::STORAGE_BINDING
        } else {
            base
        }
    }

    /// The texture the compute export copy writes: `primary`, the one
    /// [`ExportedImage::as_wgpu_texture`] made, when the image has `STORAGE`
    /// usage; `None` otherwise.
    ///
    /// The same wgpu texture rather than a second over the one `VkImage`:
    /// wgpu tracks an image's layout per texture, and two trackers over one
    /// image would each assume a layout the other had moved it out of.
    pub fn storage_texture(
        &self,
        _device: &wgpu::Device,
        primary: &wgpu::Texture,
    ) -> Option<wgpu::Texture> {
        self.storage.then(|| primary.clone())
    }

    /// Wrap this image as a wgpu texture so blits are ordinary wgpu.
    ///
    /// The texture BORROWS the image: the no-op drop callback keeps image
    /// ownership with `self`, and `TextureMemory::External` tells wgpu-hal
    /// the backing memory is not its to free. `ExportedImage::drop` remains
    /// the single owner of both.
    pub fn as_wgpu_texture(&self, device: &wgpu::Device) -> Result<wgpu::Texture, GpuError> {
        // SAFETY: `self.image` is a live `VkImage` bound to memory this
        // struct owns exclusively. The `Some(Box::new(|| {}))` drop
        // callback is a deliberate no-op -- letting wgpu-hal run its
        // default (destroy the VkImage) would double-free against
        // `ExportedImage::drop`, which is what actually owns `image`.
        // `TextureMemory::External` likewise tells wgpu-hal the memory is
        // not its to free; `ExportedImage::drop` frees it. `initial_state`
        // is `UNINITIALIZED` because the image was just created and is
        // still `VK_IMAGE_LAYOUT_UNDEFINED` -- wgpu's usage tracker must be
        // told that rather than assuming some other prior state.
        let hal_texture = unsafe {
            device.as_hal::<wgpu_hal::api::Vulkan>().map(|hal_device| {
                hal_device.texture_from_raw(
                    self.image,
                    &wgpu_hal::TextureDescriptor {
                        label: Some("ghostframe-exported-image"),
                        size: wgpu::Extent3d {
                            width: self.width,
                            height: self.height,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: FORMAT_WGPU,
                        usage: self.hal_usage(),
                        memory_flags: wgpu_hal::MemoryFlags::empty(),
                        view_formats: Vec::new(),
                    },
                    Some(Box::new(|| {})),
                    wgpu_hal::vulkan::TextureMemory::External,
                )
            })
        }
        .ok_or_else(|| GpuError::Vulkan("wgpu is not running on the Vulkan backend".to_string()))?;

        // SAFETY: `hal_texture` was just created above from a valid VkImage
        // matching `desc`; `initial_state` reflects the image's true
        // current layout (UNDEFINED, i.e. uninitialized).
        let texture = unsafe {
            device.create_texture_from_hal::<wgpu_hal::api::Vulkan>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some("ghostframe-exported-image"),
                    size: wgpu::Extent3d {
                        width: self.width,
                        height: self.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: FORMAT_WGPU,
                    usage: self.wgpu_usage(),
                    view_formats: &[],
                },
                wgpu::TextureUses::UNINITIALIZED,
            )
        };

        Ok(texture)
    }

    /// Map the dmabuf and copy its bytes out. Test and diagnostic use only.
    ///
    /// Deliberately a CPU mmap rather than importing into a second Vulkan
    /// device: cross-device PRIME import yields stale or scrambled bytes on
    /// this hardware, which previously read as a decode bug.
    pub fn map_read(&self) -> Result<Vec<u8>, GpuError> {
        let plane = self
            .planes
            .first()
            .ok_or_else(|| GpuError::Vulkan("no plane layout to read".to_string()))?;
        let len = plane.offset as usize + plane.stride as usize * self.height as usize;
        if len == 0 {
            return Ok(Vec::new());
        }

        let fd = self.fd.as_raw_fd();

        // SAFETY: `fd` is a valid, live dmabuf fd owned by `self.fd` for the
        // duration of this call. `DMA_BUF_IOCTL_SYNC` with
        // `START | READ` tells the exporter (and, on a non-coherent
        // architecture, the CPU cache) that a CPU read is about to begin;
        // skipping it is documented to return stale bytes on this hardware,
        // which previously presented as a decode bug (see module docs on
        // `WgpuContext`/dmabuf cross-device import for the sibling failure
        // mode).
        unsafe {
            dma_buf_sync(fd, DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ)?;
        }

        let mut bytes = vec![0u8; len];
        // SAFETY: `fd` is a valid dmabuf fd; `len` matches the plane layout
        // Vulkan reported for this exact image. `PROT_READ | MAP_SHARED`
        // maps the exporter's memory read-only; the mapping is unmapped
        // before returning.
        unsafe {
            let ptr = libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            );
            if ptr == libc::MAP_FAILED {
                let err = std::io::Error::last_os_error();
                // Best-effort: still tell the exporter the (failed) read is
                // over, then report the mmap failure.
                let _ = dma_buf_sync(fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
                return Err(GpuError::Io(err));
            }
            std::ptr::copy_nonoverlapping(ptr as *const u8, bytes.as_mut_ptr(), len);
            if libc::munmap(ptr, len) != 0 {
                let err = std::io::Error::last_os_error();
                let _ = dma_buf_sync(fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
                return Err(GpuError::Io(err));
            }
        }

        // SAFETY: as above; this is the matching END to the START issued
        // before the mmap.
        unsafe {
            dma_buf_sync(fd, DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ)?;
        }

        Ok(bytes)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "threads the raw Vulkan handles and the image geometry through the export steps"
    )]
    fn create_linear(
        host_visible: bool,
        bgra_storage: bool,
        instance: &ash::Instance,
        device: &ash::Device,
        phys: vk::PhysicalDevice,
        width: u32,
        height: u32,
        preferred: &[u64],
    ) -> Result<Self, GpuError> {
        let supported = [DRM_FORMAT_MOD_LINEAR];
        let modifier =
            choose_modifier(&supported, preferred).ok_or_else(|| GpuError::NoCommonModifier {
                device: supported.to_vec(),
                requested: preferred.to_vec(),
            })?;

        tracing::info!(
            width,
            height,
            modifier,
            "exporting dmabuf image via LINEAR tiling \
             (VK_EXT_image_drm_format_modifier unavailable)"
        );

        let (usage, storage) = Self::choose_usage(instance, phys, None, bgra_storage);
        let mut ext_image_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let image_info = vk::ImageCreateInfo::default()
            .push_next(&mut ext_image_info)
            .image_type(vk::ImageType::TYPE_2D)
            .format(FORMAT)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::LINEAR)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        // SAFETY: `image_info` describes a valid 2D image; `device` is the
        // live raw device handed out by `WgpuContext::with_raw`.
        let image = unsafe { device.create_image(&image_info, None) }
            .map_err(|e| GpuError::Vulkan(format!("create_image (linear): {e}")))?;

        Self::finish_export(
            host_visible,
            instance,
            device,
            phys,
            image,
            width,
            height,
            modifier,
            vk::ImageAspectFlags::COLOR,
        )
        .map(|mut exported| {
            exported.storage = storage;
            exported
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "threads the raw Vulkan handles and the image geometry through the export steps"
    )]
    fn create_explicit(
        host_visible: bool,
        bgra_storage: bool,
        instance: &ash::Instance,
        device: &ash::Device,
        phys: vk::PhysicalDevice,
        width: u32,
        height: u32,
        preferred: &[u64],
    ) -> Result<Self, GpuError> {
        let supported = Self::enumerate_supported_modifiers(instance, phys);
        let modifier =
            choose_modifier(&supported, preferred).ok_or_else(|| GpuError::NoCommonModifier {
                device: supported.clone(),
                requested: preferred.to_vec(),
            })?;

        tracing::info!(
            width,
            height,
            modifier,
            supported = ?supported,
            "exporting dmabuf image via explicit DRM format modifier \
             (untested on real hardware as of this writing -- this project's \
             only Vulkan device so far lacks VK_EXT_image_drm_format_modifier)"
        );

        let (usage, storage) = Self::choose_usage(instance, phys, Some(modifier), bgra_storage);
        let chosen = [modifier];
        let mut modifier_list_info =
            vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&chosen);
        let mut ext_image_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let image_info = vk::ImageCreateInfo::default()
            .push_next(&mut ext_image_info)
            .push_next(&mut modifier_list_info)
            .image_type(vk::ImageType::TYPE_2D)
            .format(FORMAT)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        // SAFETY: `image_info` describes a valid 2D image restricted to the
        // one modifier we already confirmed the device supports.
        let image = unsafe { device.create_image(&image_info, None) }
            .map_err(|e| GpuError::Vulkan(format!("create_image (explicit modifier): {e}")))?;

        // Narrowing the create list to one modifier is a request, not a
        // guarantee -- confirm what the driver actually picked.
        let modifier_ext = ash::ext::image_drm_format_modifier::Device::new(instance, device);
        let mut actual_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
        // SAFETY: `image` was just created successfully above.
        let confirm = unsafe {
            modifier_ext.get_image_drm_format_modifier_properties(image, &mut actual_props)
        };
        if let Err(e) = confirm {
            // SAFETY: `image` is ours and has not been handed to any caller.
            unsafe { device.destroy_image(image, None) };
            return Err(GpuError::Vulkan(format!(
                "get_image_drm_format_modifier_properties: {e}"
            )));
        }
        if actual_props.drm_format_modifier != modifier {
            // SAFETY: as above.
            unsafe { device.destroy_image(image, None) };
            return Err(GpuError::Vulkan(format!(
                "driver reported modifier {} but {modifier} was requested",
                actual_props.drm_format_modifier
            )));
        }

        Self::finish_export(
            host_visible,
            instance,
            device,
            phys,
            image,
            width,
            height,
            modifier,
            vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
        )
        .map(|mut exported| {
            exported.storage = storage;
            exported
        })
    }

    /// The usage to create an export image with, and whether it includes
    /// `STORAGE` (what the compute export copy writes through).
    ///
    /// `COLOR_ATTACHMENT` is always asked for where the driver allows it: the
    /// render-pass blit renders into this image and the hal descriptor declares
    /// `COLOR_TARGET`, so the image has to say so too. `STORAGE` needs more than
    /// the device feature: the driver must accept the whole combination for a
    /// dmabuf-exportable image of this tiling, and list
    /// `STORAGE_WRITE_WITHOUT_FORMAT` for the tiling, because naga declares a
    /// `bgra8unorm` storage texture without a format and wgpu's own
    /// `BGRA8UNORM_STORAGE` check only looks at optimal tiling. Must agree with
    /// [`ExportedImage::hal_usage`] and [`ExportedImage::wgpu_usage`].
    fn choose_usage(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        modifier: Option<u64>,
        bgra_storage: bool,
    ) -> (vk::ImageUsageFlags, bool) {
        let transfer = vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC;
        let with_color = transfer | vk::ImageUsageFlags::COLOR_ATTACHMENT;
        let base = if Self::image_usage_ok(instance, phys, modifier, with_color) {
            with_color
        } else {
            transfer
        };
        let with_storage = base | vk::ImageUsageFlags::STORAGE;
        let storage = bgra_storage
            && Self::storage_write_features_ok(instance, phys, modifier)
            && Self::image_usage_ok(instance, phys, modifier, with_storage);
        (if storage { with_storage } else { base }, storage)
    }

    /// Whether the driver would create a dmabuf-exportable [`FORMAT`] image with
    /// `usage` in this tiling (`modifier` of `None` is LINEAR).
    fn image_usage_ok(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        modifier: Option<u64>,
        usage: vk::ImageUsageFlags,
    ) -> bool {
        let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier.unwrap_or(0))
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(FORMAT)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(if modifier.is_some() {
                vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
            } else {
                vk::ImageTiling::LINEAR
            })
            .usage(usage)
            .push_next(&mut external);
        let info = if modifier.is_some() {
            info.push_next(&mut drm)
        } else {
            info
        };
        let mut external_props = vk::ExternalImageFormatProperties::default();
        let mut props = vk::ImageFormatProperties2::default().push_next(&mut external_props);
        // SAFETY: valid in/out structs on the adapter's own physical device.
        let queried = unsafe {
            instance.get_physical_device_image_format_properties2(phys, &info, &mut props)
        };
        queried.is_ok()
            && external_props
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
    }

    /// Whether the tiling lists `STORAGE_IMAGE` and `STORAGE_WRITE_WITHOUT_FORMAT`
    /// for [`FORMAT`]. Reads the 64-bit feature flags, which a driver without
    /// `VK_KHR_format_feature_flags2` (or Vulkan 1.3) leaves empty: that reads
    /// as unsupported, and the blit is used.
    fn storage_write_features_ok(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        modifier: Option<u64>,
    ) -> bool {
        let wanted = vk::FormatFeatureFlags2::STORAGE_IMAGE
            | vk::FormatFeatureFlags2::STORAGE_WRITE_WITHOUT_FORMAT;
        match modifier {
            None => {
                let mut f3 = vk::FormatProperties3::default();
                let mut props = vk::FormatProperties2::default().push_next(&mut f3);
                // SAFETY: valid out-param on the adapter's own physical device.
                unsafe {
                    instance.get_physical_device_format_properties2(phys, FORMAT, &mut props)
                };
                f3.linear_tiling_features.contains(wanted)
            }
            Some(modifier) => {
                let mut count_query = vk::DrmFormatModifierPropertiesList2EXT::default();
                let mut count_probe = vk::FormatProperties2::default().push_next(&mut count_query);
                // SAFETY: as above.
                unsafe {
                    instance.get_physical_device_format_properties2(phys, FORMAT, &mut count_probe)
                };
                let mut list = vec![
                    vk::DrmFormatModifierProperties2EXT::default();
                    count_query.drm_format_modifier_count as usize
                ];
                let mut fill = vk::DrmFormatModifierPropertiesList2EXT::default()
                    .drm_format_modifier_properties(&mut list);
                let mut fill_probe = vk::FormatProperties2::default().push_next(&mut fill);
                // SAFETY: `list` has the length the first call reported.
                unsafe {
                    instance.get_physical_device_format_properties2(phys, FORMAT, &mut fill_probe)
                };
                list.iter().any(|p| {
                    p.drm_format_modifier == modifier
                        && p.drm_format_modifier_tiling_features.contains(wanted)
                })
            }
        }
    }

    /// Enumerate the DRM format modifiers RADV/the driver reports as
    /// supported for [`FORMAT`], via the two-call pattern: first query the
    /// count, then fill a buffer of that size.
    fn enumerate_supported_modifiers(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
    ) -> Vec<u64> {
        Self::modifier_properties(instance, phys)
            .iter()
            .map(|p| p.drm_format_modifier)
            .collect()
    }

    /// The driver's per-modifier properties for [`FORMAT`], by the two-call
    /// pattern.
    fn modifier_properties(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
    ) -> Vec<vk::DrmFormatModifierPropertiesEXT> {
        let mut count_query = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut count_probe = vk::FormatProperties2::default().push_next(&mut count_query);
        // SAFETY: `count_probe` is a valid out-param; `phys` came from
        // `WgpuContext::with_raw` and is alive for the call's duration.
        unsafe { instance.get_physical_device_format_properties2(phys, FORMAT, &mut count_probe) };

        let count = count_query.drm_format_modifier_count as usize;
        let mut props = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut fill_query = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut props);
        let mut fill_probe = vk::FormatProperties2::default().push_next(&mut fill_query);
        // SAFETY: as above; `props` has exactly `count` elements, matching
        // what the first call reported.
        unsafe { instance.get_physical_device_format_properties2(phys, FORMAT, &mut fill_probe) };

        props
    }

    /// Allocate export-capable memory for `image`, bind it, export its fd,
    /// and read back the plane-0 layout with `aspect_mask` (which differs
    /// between the two tiling paths -- see the module doc).
    ///
    /// On any failure after `image` is created, destroys `image` (and frees
    /// memory, if allocation got that far) before returning, so callers
    /// never leak a partially-constructed export on the error path.
    #[allow(
        clippy::too_many_arguments,
        reason = "threads the raw Vulkan handles and the image geometry through the export steps"
    )]
    fn finish_export(
        host_visible: bool,
        instance: &ash::Instance,
        device: &ash::Device,
        phys: vk::PhysicalDevice,
        image: vk::Image,
        width: u32,
        height: u32,
        modifier: u64,
        aspect_mask: vk::ImageAspectFlags,
    ) -> Result<Self, GpuError> {
        match Self::finish_export_inner(
            host_visible,
            instance,
            device,
            phys,
            image,
            width,
            height,
            modifier,
            aspect_mask,
        ) {
            Ok(exported) => Ok(exported),
            Err(e) => {
                // SAFETY: `image` was created by the caller of `finish_export`
                // and has not been handed to anything else yet.
                unsafe { device.destroy_image(image, None) };
                Err(e)
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "threads the raw Vulkan handles and the image geometry through the export steps"
    )]
    fn finish_export_inner(
        host_visible: bool,
        instance: &ash::Instance,
        device: &ash::Device,
        phys: vk::PhysicalDevice,
        image: vk::Image,
        width: u32,
        height: u32,
        modifier: u64,
        aspect_mask: vk::ImageAspectFlags,
    ) -> Result<Self, GpuError> {
        // SAFETY: `image` is a valid, just-created image on `device`.
        let mem_req = unsafe { device.get_image_memory_requirements(image) };
        // Prefer a memory type that is both DEVICE_LOCAL and HOST_VISIBLE,
        // not DEVICE_LOCAL alone. On this hardware (AMD RX 480 / RADV,
        // Polaris predates Resizable BAR) `vkGetPhysicalDeviceMemoryProperties`
        // reports two disjoint DEVICE_LOCAL memory types: an ~8 GiB
        // CPU-invisible VRAM heap, and a 256 MiB VRAM heap that also carries
        // HOST_VISIBLE|HOST_COHERENT (the classic PCI BAR aperture).
        // `find_memory_type_index`'s `.find` takes the first matching index,
        // and the invisible type sorts first -- so requesting DEVICE_LOCAL
        // alone silently lands every export in memory the CPU cannot map.
        // `ExportedImage::map_read`'s `mmap()` then fails with EPERM (not a
        // more diagnostic errno), which is how this was found: exported
        // pixels could never be read back for verification at all. Export
        // sizes here are small (test/M1 framebuffers), so the 256 MiB
        // visible aperture is not a binding constraint; the fallback below
        // still degrades to CPU-invisible memory if a device has no visible
        // heap; `map_read` is documented test/diagnostic-only, so that
        // degraded path just gives up CPU verification, not correctness.
        let preferred_flags = if host_visible {
            vk::MemoryPropertyFlags::DEVICE_LOCAL | vk::MemoryPropertyFlags::HOST_VISIBLE
        } else {
            vk::MemoryPropertyFlags::DEVICE_LOCAL
        };
        let mem_type_index =
            Self::find_memory_type_index(instance, phys, mem_req.memory_type_bits, preferred_flags)
                .ok_or_else(|| {
                    GpuError::Vulkan("no memory type supports this exportable image".to_string())
                })?;

        let mut export_alloc_info = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut dedicated_alloc_info = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(mem_req.size)
            .memory_type_index(mem_type_index)
            .push_next(&mut dedicated_alloc_info)
            .push_next(&mut export_alloc_info);

        // SAFETY: `alloc_info` requests memory sized for `image`'s exact
        // requirements, dedicated to `image`, exportable as a dmabuf.
        let memory = unsafe { device.allocate_memory(&alloc_info, None) }
            .map_err(|e| GpuError::Vulkan(format!("allocate_memory (export): {e}")))?;

        match Self::bind_and_export(
            instance,
            device,
            image,
            memory,
            width,
            height,
            modifier,
            aspect_mask,
        ) {
            Ok(exported) => Ok(exported),
            Err(e) => {
                // SAFETY: `memory` was just allocated above and is not yet
                // bound to anything this struct's `Drop` would free.
                unsafe { device.free_memory(memory, None) };
                Err(e)
            }
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "threads the raw Vulkan handles and the image geometry through the export steps"
    )]
    fn bind_and_export(
        instance: &ash::Instance,
        device: &ash::Device,
        image: vk::Image,
        memory: vk::DeviceMemory,
        width: u32,
        height: u32,
        modifier: u64,
        aspect_mask: vk::ImageAspectFlags,
    ) -> Result<Self, GpuError> {
        // SAFETY: `image` and `memory` are both live and were sized/allocated
        // for each other by the caller.
        unsafe { device.bind_image_memory(image, memory, 0) }
            .map_err(|e| GpuError::Vulkan(format!("bind_image_memory: {e}")))?;

        let ext_mem_fd = ash::khr::external_memory_fd::Device::new(instance, device);
        let get_fd_info = vk::MemoryGetFdInfoKHR::default()
            .memory(memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        // SAFETY: `memory` was allocated with `ExportMemoryAllocateInfo`
        // requesting exactly `DMA_BUF_EXT`, matching `handle_type` here.
        let raw_fd = unsafe { ext_mem_fd.get_memory_fd(&get_fd_info) }
            .map_err(|e| GpuError::Vulkan(format!("get_memory_fd: {e}")))?;

        // SAFETY: `vkGetMemoryFdKHR` transfers ownership of a new fd to the
        // caller on success (Vulkan spec, "Each call ... must create a new
        // file descriptor"); nothing else in this process holds it, so it is
        // sound to take exclusive ownership here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        let subresource = vk::ImageSubresource {
            aspect_mask,
            mip_level: 0,
            array_layer: 0,
        };
        // SAFETY: `image` is bound and valid; `subresource` names its only
        // plane (both export paths use single-plane R8G8B8A8_UNORM).
        let layout = unsafe { device.get_image_subresource_layout(image, subresource) };

        Ok(ExportedImage {
            image,
            memory,
            width,
            height,
            modifier,
            planes: vec![PlaneLayout {
                offset: layout.offset,
                stride: layout.row_pitch,
            }],
            storage: false,
            fd,
            device: device.clone(),
            keepalive: None,
        })
    }

    fn find_memory_type_index(
        instance: &ash::Instance,
        phys: vk::PhysicalDevice,
        type_bits: u32,
        preferred_flags: vk::MemoryPropertyFlags,
    ) -> Option<u32> {
        // SAFETY: `phys` is a valid physical device handle from `with_raw`.
        let props = unsafe { instance.get_physical_device_memory_properties(phys) };

        let matching = |flags: vk::MemoryPropertyFlags| {
            (0..props.memory_type_count).find(|&i| {
                type_bits & (1 << i) != 0
                    && props.memory_types[i as usize]
                        .property_flags
                        .contains(flags)
            })
        };

        // Three tiers, not two. The last resort used to be "any type at all",
        // which on a device whose BAR aperture is unavailable can land an
        // image the GPU renders into in plain host RAM. Losing CPU readback
        // (a test-only feature) is a far smaller price than losing
        // DEVICE_LOCAL, so try device-local-without-host-visible first.
        matching(preferred_flags)
            .or_else(|| matching(vk::MemoryPropertyFlags::DEVICE_LOCAL))
            .or_else(|| (0..props.memory_type_count).find(|&i| type_bits & (1 << i) != 0))
    }
}

/// How many exports were leaked rather than freed because the GPU could not
/// be shown idle (see [`ExportedImage`]'s `Drop`). Process-wide.
static EXPORTS_LEAKED_BUSY: AtomicU64 = AtomicU64::new(0);

/// Exports leaked since the process started because the GPU was still writing
/// them (or the wait failed) when they were dropped. Zero on a healthy run.
pub fn exports_leaked_busy() -> u64 {
    EXPORTS_LEAKED_BUSY.load(Ordering::Relaxed)
}

/// What `Drop` does with the image and its memory after waiting for the GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Release {
    Destroy,
    Leak,
}

/// Only a confirmed idle reservation permits freeing: a timeout (`Ok(false)`)
/// or a failed wait means the GPU may still be writing the memory.
fn release_after_wait(r: &Result<bool, GpuError>) -> Release {
    match r {
        Ok(true) => Release::Destroy,
        Ok(false) | Err(_) => Release::Leak,
    }
}

impl Drop for ExportedImage {
    fn drop(&mut self) {
        // A publish no longer waits for its blit, so the GPU may still be
        // writing the image. Freeing the memory under it would write through
        // a dangling mapping; the reservation tells us when it is done.
        let waited = crate::dmabuf::dma_buf_wait_write_idle(self.fd.as_raw_fd(), 10_000);
        match release_after_wait(&waited) {
            Release::Destroy => {
                // SAFETY: `image` and `memory` are owned exclusively by this
                // struct and were created/allocated together in `new`, and
                // the wait above confirmed the GPU is done writing them.
                // Destroying the image before freeing its memory is the order
                // Vulkan requires (memory must not be freed while still bound
                // to a live image). `fd` needs no action here -- `OwnedFd`'s
                // own `Drop` closes it.
                unsafe {
                    self.device.destroy_image(self.image, None);
                    self.device.free_memory(self.memory, None);
                }
            }
            Release::Leak => {
                // Skipping the destroy and free is deliberate. Nothing else
                // owns `image` or `memory`, and a leak cannot make the GPU
                // write through freed memory, which freeing could. It does
                // break the "destroy children before the device" rule at
                // device teardown (a validation layer will say so; drivers
                // reclaim the objects), accepted because a 10 s hang means the
                // device is very likely lost already and the leak is one
                // export buffer. Closing `fd` (its own `Drop`) does not release
                // the memory: the `VkDeviceMemory` keeps its own reference.
                EXPORTS_LEAKED_BUSY.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    wait = ?waited,
                    width = self.width,
                    height = self.height,
                    modifier = self.modifier,
                    "export buffer leaked: the GPU was not idle after 10 s (or the wait failed)"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_confirmed_idle_destroys() {
        let cases: [(Result<bool, GpuError>, Release); 4] = [
            (Ok(true), Release::Destroy),
            (Ok(false), Release::Leak),
            (
                Err(GpuError::Io(std::io::Error::from_raw_os_error(libc::EBADF))),
                Release::Leak,
            ),
            (
                Err(GpuError::Io(std::io::Error::from_raw_os_error(
                    libc::ENOMEM,
                ))),
                Release::Leak,
            ),
        ];
        let mut destroys = 0;
        let mut leaks = 0;
        for (r, want) in &cases {
            let got = release_after_wait(r);
            assert_eq!(got, *want, "{r:?}");
            // The property: Destroy iff Ok(true).
            assert_eq!(got == Release::Destroy, matches!(r, Ok(true)), "{r:?}");
            match got {
                Release::Destroy => destroys += 1,
                Release::Leak => leaks += 1,
            }
        }
        // Both outcomes were reached.
        assert_eq!((destroys, leaks), (1, 3));
    }
}
