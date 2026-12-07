// SPDX-License-Identifier: AGPL-3.0-or-later
//! Construction of [`GpuFrameProcessor`].
//!
//! `new_inner` assembles the processor from four stages: `create_context`
//! (the Vulkan device and its command pool), `create_pipelines` (every shader
//! module and compute pipeline), `create_descriptor_pool` and `create_buffers`
//! (the persistent buffers used across frames). Helpers for individual buffers
//! and pipelines live in [`super::super::pipeline_builder`].

use ash::vk;
use std::ffi::CStr;

use super::super::pipeline_builder::{
    self, BindingSpec, alloc_host_buffer, alloc_host_buffer_mapped,
    alloc_host_readback_buffer_mapped,
};
use super::cdf53_encode::{
    Cdf53Encoder, MAX_TILE_PAYLOAD, RECORD_WORDS, SHARED_BYTES_WG, SizeControl, SubgroupCaps,
    SubgroupPlan, device_can_run_encode, plan_subgroups,
};
use super::*;

const SAD_BINDINGS: [BindingSpec; 3] = [
    BindingSpec::storage_image(0),
    BindingSpec::storage_image(1),
    BindingSpec::storage_buffer(2),
];
/// The SAD buffer is written by the SAD shader and `cmd_fill_buffer`ed with
/// 0xFFFFFFFF on a first frame (no previous image to diff against), so it
/// needs TRANSFER_DST (VUID-vkCmdFillBuffer-dstBuffer-00029).
pub(super) const SAD_BUFFER_USAGE: vk::BufferUsageFlags = vk::BufferUsageFlags::from_raw(
    vk::BufferUsageFlags::STORAGE_BUFFER.as_raw() | vk::BufferUsageFlags::TRANSFER_DST.as_raw(),
);

const NV12_BINDINGS: [BindingSpec; 2] = [
    BindingSpec::storage_image(0),
    BindingSpec::storage_buffer(1),
];
const ANALYSIS_BINDINGS: [BindingSpec; 2] = [
    BindingSpec::storage_image(0),
    BindingSpec::storage_buffer(1),
];
const PALRLE_COMPACT_BINDINGS: [BindingSpec; 4] = [
    BindingSpec::storage_buffer(0),
    BindingSpec::storage_buffer(1),
    BindingSpec::storage_buffer(2),
    BindingSpec::storage_buffer(3),
];
const CDF53_COMPACT_BINDINGS: [BindingSpec; 4] = [
    BindingSpec::storage_buffer(0),
    BindingSpec::storage_buffer(1),
    BindingSpec::storage_buffer(2),
    BindingSpec::storage_buffer(3),
];
const PALRLE_INDIRECT_ARGS_BINDINGS: [BindingSpec; 2] = [
    BindingSpec::storage_buffer(0),
    BindingSpec::storage_buffer(1),
];
const PAL_RLE_INDEX_BINDINGS: [BindingSpec; 6] = [
    BindingSpec::storage_image(0),
    BindingSpec::storage_buffer(1),
    BindingSpec::storage_buffer(2),
    BindingSpec::storage_buffer(3),
    BindingSpec::storage_buffer(4),
    BindingSpec::storage_buffer(5),
];
const CDF53_FORWARD_BINDINGS: [BindingSpec; 3] = [
    BindingSpec::storage_image(0),
    BindingSpec::storage_buffer(1),
    BindingSpec::storage_buffer(2),
];
/// `cdf53_encode.comp`'s encode variants: the frame, the tile list, the
/// payload, the records and the byte counter.
const CDF53_ENCODE_BINDINGS: [BindingSpec; 5] = [
    BindingSpec::storage_image(0),
    BindingSpec::storage_buffer(1),
    BindingSpec::storage_buffer(2),
    BindingSpec::storage_buffer(3),
    BindingSpec::storage_buffer(4),
];
const CDF53_INDIRECT_ARGS_BINDINGS: [BindingSpec; 2] = [
    BindingSpec::storage_buffer(0),
    BindingSpec::storage_buffer(1),
];
const PALETTE_FOLD_BINDINGS: [BindingSpec; 6] = [
    BindingSpec::storage_buffer(0),
    BindingSpec::storage_buffer(1),
    BindingSpec::storage_buffer(2),
    BindingSpec::storage_buffer(3),
    BindingSpec::storage_buffer(4),
    BindingSpec::storage_buffer(5),
];
const PALETTE_SUBSET_FOLD_INIT_BINDINGS: [BindingSpec; 1] = [BindingSpec::storage_buffer(0)];
const PALETTE_SUBSET_FOLD_BINDINGS: [BindingSpec; 2] = [
    BindingSpec::storage_buffer(0),
    BindingSpec::storage_buffer(1),
];

/// Number of `record_stage` descriptor sets each stage holds at once, i.e.
/// how many times a stage's layout is allocated from the shared pool per
/// frame. The encode stage runs twice (the dirty list and escalation); the
/// fallback chunk's set is allocated and freed within its own submit.
const STAGE_POOL_USES: [(&[BindingSpec], u32); 13] = [
    (&SAD_BINDINGS, 1),
    (&NV12_BINDINGS, 1),
    (&ANALYSIS_BINDINGS, 1),
    (&PALRLE_COMPACT_BINDINGS, 1),
    (&CDF53_COMPACT_BINDINGS, 1),
    (&PALRLE_INDIRECT_ARGS_BINDINGS, 1),
    (&PAL_RLE_INDEX_BINDINGS, 1),
    // Dispatched only under `cdf53-diag`; always counted so pool sizes do not
    // depend on features.
    (&CDF53_FORWARD_BINDINGS, 1),
    (&CDF53_ENCODE_BINDINGS, 2),
    (&CDF53_INDIRECT_ARGS_BINDINGS, 1),
    (&PALETTE_FOLD_BINDINGS, 1),
    (&PALETTE_SUBSET_FOLD_INIT_BINDINGS, 1),
    (&PALETTE_SUBSET_FOLD_BINDINGS, 1),
];

/// Descriptor totals `(storage_images, storage_buffers, sets)` derived from
/// [`STAGE_POOL_USES`].
const fn derive_pool_need() -> (u32, u32, u32) {
    let (mut images, mut buffers, mut sets) = (0u32, 0u32, 0u32);
    let mut s = 0;
    while s < STAGE_POOL_USES.len() {
        let (specs, uses) = STAGE_POOL_USES[s];
        let mut b = 0;
        while b < specs.len() {
            let ty = specs[b].descriptor_type.as_raw();
            if ty == vk::DescriptorType::STORAGE_IMAGE.as_raw() {
                images += uses;
            } else if ty == vk::DescriptorType::STORAGE_BUFFER.as_raw() {
                buffers += uses;
            } else {
                panic!("descriptor pool: unhandled descriptor type");
            }
            b += 1;
        }
        sets += uses;
        s += 1;
    }
    (images, buffers, sets)
}

const POOL_NEED: (u32, u32, u32) = derive_pool_need();
/// Slack kept on top of the derived need: one image and three sets, room for
/// a stage or two without touching the pool.
const POOL_IMAGE_HEADROOM: u32 = 1;
const POOL_SET_HEADROOM: u32 = 3;
const POOL_STORAGE_IMAGES: u32 = POOL_NEED.0 + POOL_IMAGE_HEADROOM;
const POOL_STORAGE_BUFFERS: u32 = POOL_NEED.1;
const POOL_MAX_SETS: u32 = POOL_NEED.2 + POOL_SET_HEADROOM;

/// The Vulkan objects every later stage builds on.
struct VkContext {
    entry: ash::Entry,
    instance: ash::Instance,
    physical_device: vk::PhysicalDevice,
    queue_family_index: u32,
    device: ash::Device,
    queue: vk::Queue,
    command_pool: vk::CommandPool,
    /// How the subgroup encode variant can run on this device, if it can
    /// (`None` also when the operator chose the workgroup variant).
    subgroup_plan: Option<SubgroupPlan>,
}

/// What the encode needs to know about `physical_device`'s subgroups.
///
/// # Safety
/// `physical_device` was enumerated from `instance`.
unsafe fn probe_subgroups(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
) -> Result<SubgroupCaps, vk::Result> {
    // SAFETY: the caller's contract; every struct below outlives the calls that fill it.
    unsafe {
        let has_ext = instance
            .enumerate_device_extension_properties(physical_device)?
            .iter()
            .any(|e| {
                CStr::from_ptr(e.extension_name.as_ptr()) == ash::ext::subgroup_size_control::NAME
            });
        let mut sg = vk::PhysicalDeviceSubgroupProperties::default();
        let mut sz = vk::PhysicalDeviceSubgroupSizeControlProperties::default();
        {
            let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut sg);
            if has_ext {
                props = props.push_next(&mut sz);
            }
            instance.get_physical_device_properties2(physical_device, &mut props);
        }
        let mut feat = vk::PhysicalDeviceSubgroupSizeControlFeatures::default();
        if has_ext {
            let mut f2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut feat);
            instance.get_physical_device_features2(physical_device, &mut f2);
        }
        let needed = vk::SubgroupFeatureFlags::BASIC
            | vk::SubgroupFeatureFlags::BALLOT
            | vk::SubgroupFeatureFlags::SHUFFLE
            | vk::SubgroupFeatureFlags::SHUFFLE_RELATIVE;
        Ok(SubgroupCaps {
            size: sg.subgroup_size,
            compute_ops: sg.supported_stages.contains(vk::ShaderStageFlags::COMPUTE)
                && sg.supported_operations.contains(needed),
            size_control: (has_ext && feat.subgroup_size_control == vk::TRUE).then(|| {
                SizeControl {
                    min: sz.min_subgroup_size,
                    max: sz.max_subgroup_size,
                    compute: sz
                        .required_subgroup_size_stages
                        .contains(vk::ShaderStageFlags::COMPUTE),
                    full_subgroups: feat.compute_full_subgroups == vk::TRUE,
                    max_compute_workgroup_subgroups: sz.max_compute_workgroup_subgroups,
                }
            }),
        })
    }
}

/// Every shader module and compute pipeline, with the layouts they were built from.
struct Pipelines {
    shader_module: vk::ShaderModule,
    nv12_shader_module: vk::ShaderModule,
    analysis_shader_module: vk::ShaderModule,
    descriptor_set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    nv12_descriptor_set_layout: vk::DescriptorSetLayout,
    nv12_pipeline_layout: vk::PipelineLayout,
    nv12_pipeline: vk::Pipeline,
    analysis_descriptor_set_layout: vk::DescriptorSetLayout,
    analysis_pipeline_layout: vk::PipelineLayout,
    analysis_pipeline: vk::Pipeline,
    palrle_compact_shader_module: vk::ShaderModule,
    palrle_compact_descriptor_set_layout: vk::DescriptorSetLayout,
    palrle_compact_pipeline_layout: vk::PipelineLayout,
    palrle_compact_pipeline: vk::Pipeline,
    cdf53_compact_shader_module: vk::ShaderModule,
    cdf53_compact_descriptor_set_layout: vk::DescriptorSetLayout,
    cdf53_compact_pipeline_layout: vk::PipelineLayout,
    cdf53_compact_pipeline: vk::Pipeline,
    palrle_indirect_args_shader_module: vk::ShaderModule,
    palrle_indirect_args_descriptor_set_layout: vk::DescriptorSetLayout,
    palrle_indirect_args_pipeline_layout: vk::PipelineLayout,
    palrle_indirect_args_pipeline: vk::Pipeline,
    pal_rle_index_shader_module: vk::ShaderModule,
    pal_rle_index_descriptor_set_layout: vk::DescriptorSetLayout,
    pal_rle_index_pipeline_layout: vk::PipelineLayout,
    pal_rle_index_pipeline: vk::Pipeline,
    cdf53_forward_shader_module: vk::ShaderModule,
    cdf53_forward_descriptor_set_layout: vk::DescriptorSetLayout,
    cdf53_forward_pipeline_layout: vk::PipelineLayout,
    cdf53_forward_pipeline: vk::Pipeline,
    /// The workgroup-memory encode variant: every device that gets this far can run it.
    cdf53_encode_wg: ComputeStage,
    /// The subgroup variant, when the device supports it and its pipeline built.
    cdf53_encode_sg: Option<ComputeStage>,
    cdf53_indirect_args_shader_module: vk::ShaderModule,
    cdf53_indirect_args_descriptor_set_layout: vk::DescriptorSetLayout,
    cdf53_indirect_args_pipeline_layout: vk::PipelineLayout,
    cdf53_indirect_args_pipeline: vk::Pipeline,
    palette_fold_shader_module: vk::ShaderModule,
    palette_fold_descriptor_set_layout: vk::DescriptorSetLayout,
    palette_fold_pipeline_layout: vk::PipelineLayout,
    palette_fold_pipeline: vk::Pipeline,
    palette_subset_fold_init_shader_module: vk::ShaderModule,
    palette_subset_fold_init_descriptor_set_layout: vk::DescriptorSetLayout,
    palette_subset_fold_init_pipeline_layout: vk::PipelineLayout,
    palette_subset_fold_init_pipeline: vk::Pipeline,
    palette_subset_fold_shader_module: vk::ShaderModule,
    palette_subset_fold_descriptor_set_layout: vk::DescriptorSetLayout,
    palette_subset_fold_pipeline_layout: vk::PipelineLayout,
    palette_subset_fold_pipeline: vk::Pipeline,
}

/// Every host-visible buffer, its memory and its mapping.
struct Buffers {
    sad_buffer: vk::Buffer,
    sad_memory: vk::DeviceMemory,
    sad_ptr: *mut u32,
    caps: OutputCaps,
    analysis_buffer: vk::Buffer,
    analysis_memory: vk::DeviceMemory,
    analysis_ptr: *mut TileAnalysis,
    palrle_compact_list_buffer: vk::Buffer,
    palrle_compact_list_memory: vk::DeviceMemory,
    palrle_compact_list_ptr: *mut u32,
    palrle_compact_count_buffer: vk::Buffer,
    palrle_compact_count_memory: vk::DeviceMemory,
    palrle_compact_count_ptr: *mut u32,
    cdf53_compact_list_buffer: vk::Buffer,
    cdf53_compact_list_memory: vk::DeviceMemory,
    cdf53_compact_list_ptr: *mut u32,
    cdf53_compact_count_buffer: vk::Buffer,
    cdf53_compact_count_memory: vk::DeviceMemory,
    cdf53_compact_count_ptr: *mut u32,
    palrle_indirect_args_buffer: vk::Buffer,
    palrle_indirect_args_memory: vk::DeviceMemory,
    cdf53_dispatch_args_buffer: vk::Buffer,
    cdf53_dispatch_args_memory: vk::DeviceMemory,
    frame_palette_set_buffer: vk::Buffer,
    frame_palette_set_memory: vk::DeviceMemory,
    frame_palette_set_ptr: *mut FramePaletteEntryRaw,
    frame_palette_count_buffer: vk::Buffer,
    frame_palette_count_memory: vk::DeviceMemory,
    frame_palette_count_ptr: *mut u32,
    hash_table_buffer: vk::Buffer,
    hash_table_memory: vk::DeviceMemory,
    per_tile_frame_palette_id_buffer: vk::Buffer,
    per_tile_frame_palette_id_memory: vk::DeviceMemory,
    per_tile_frame_palette_id_ptr: *mut u8,
    folded_into_buffer: vk::Buffer,
    folded_into_memory: vk::DeviceMemory,
    folded_into_ptr: *mut u32,
    index_buffer: vk::Buffer,
    index_buffer_memory: vk::DeviceMemory,
    index_buffer_ptr: *mut u8,
    cdf53_coefficients_buffer: vk::Buffer,
    cdf53_coefficients_memory: vk::DeviceMemory,
    cdf53_coefficients_ptr: *const i32,
    cdf53_escalation_list_buffer: vk::Buffer,
    cdf53_escalation_list_memory: vk::DeviceMemory,
    cdf53_escalation_list_ptr: *mut u32,
    cdf53_escalation_coefficients_buffer: vk::Buffer,
    cdf53_escalation_coefficients_memory: vk::DeviceMemory,
    cdf53_escalation_coefficients_ptr: *const i32,
    fb_list_buffer: vk::Buffer,
    fb_list_memory: vk::DeviceMemory,
    fb_list_ptr: *mut u32,
    fb_coeff_buffer: vk::Buffer,
    fb_coeff_memory: vk::DeviceMemory,
    fb_coeff_ptr: *mut i32,
    cdf53_dirty_out: Cdf53Out,
    cdf53_escalation_out: Cdf53Out,
    cdf53_fallback_out: Cdf53Out,
}

/// One Vulkan object `new_inner` made, in the order it was made.
enum Owned {
    CommandPool(vk::CommandPool),
    ShaderModule(vk::ShaderModule),
    DescriptorSetLayout(vk::DescriptorSetLayout),
    PipelineLayout(vk::PipelineLayout),
    Pipeline(vk::Pipeline),
    DescriptorPool(vk::DescriptorPool),
    Buffer(vk::Buffer),
    Memory {
        memory: vk::DeviceMemory,
        mapped: bool,
    },
    Fence(vk::Fence),
}

/// What [`GpuFrameProcessor::new_inner`] has built so far. Each stage
/// registers an object the moment it exists; dropping the guard releases them
/// newest first (the order the dependencies need: a pipeline before its
/// layout, a buffer before its memory, everything before the device, the
/// device before the instance). [`SetupGuard::disarm`] hands them over once
/// the processor owns them and its own `Drop` takes charge.
///
/// Nothing has been submitted to the device while this lives, so the release
/// needs no `device_wait_idle`.
#[derive(Default)]
struct SetupGuard {
    owned: Vec<Owned>,
    /// Set once the logical device exists; every device-level object needs it.
    /// Destroyed after everything `owned` holds.
    device: Option<ash::Device>,
    /// Destroyed last of the Vulkan objects.
    instance: Option<ash::Instance>,
    /// Keeps the loader library mapped until the instance is destroyed, even
    /// when a stage returns early and drops its own `Entry`.
    entry: Option<ash::Entry>,
}

impl SetupGuard {
    fn entry(&mut self, entry: ash::Entry) {
        self.entry = Some(entry);
    }
    fn instance(&mut self, instance: &ash::Instance) {
        self.instance = Some(instance.clone());
    }
    fn device(&mut self, device: &ash::Device) {
        self.device = Some(device.clone());
    }
    fn command_pool(&mut self, pool: vk::CommandPool) {
        self.owned.push(Owned::CommandPool(pool));
    }
    fn module(&mut self, module: vk::ShaderModule) {
        self.owned.push(Owned::ShaderModule(module));
    }
    fn pipeline(
        &mut self,
        dsl: vk::DescriptorSetLayout,
        layout: vk::PipelineLayout,
        pipeline: vk::Pipeline,
    ) {
        self.owned.push(Owned::DescriptorSetLayout(dsl));
        self.owned.push(Owned::PipelineLayout(layout));
        self.owned.push(Owned::Pipeline(pipeline));
    }
    fn descriptor_pool(&mut self, pool: vk::DescriptorPool) {
        self.owned.push(Owned::DescriptorPool(pool));
    }
    fn buffer(&mut self, buffer: vk::Buffer, memory: vk::DeviceMemory, mapped: bool) {
        // Memory first, so the buffer is destroyed before it is freed.
        self.owned.push(Owned::Memory { memory, mapped });
        self.owned.push(Owned::Buffer(buffer));
    }
    fn fence(&mut self, fence: vk::Fence) {
        self.owned.push(Owned::Fence(fence));
    }
    /// The processor owns everything now; release nothing.
    fn disarm(mut self) {
        self.owned.clear();
        self.device = None;
        self.instance = None;
    }
}

impl Drop for SetupGuard {
    fn drop(&mut self) {
        while let Some(o) = self.owned.pop() {
            // Only the instance precedes the device, and it is not in `owned`.
            let Some(d) = self.device.as_ref() else {
                debug_assert!(false, "an object was registered before the device");
                continue;
            };
            pipeline_builder::note_released();
            // SAFETY: each object was created from `d`, is still live because
            // `disarm` was not called, and was never handed to the GPU: setup
            // submits no work.
            unsafe {
                match o {
                    Owned::CommandPool(p) => d.destroy_command_pool(p, None),
                    Owned::ShaderModule(m) => d.destroy_shader_module(m, None),
                    Owned::DescriptorSetLayout(l) => d.destroy_descriptor_set_layout(l, None),
                    Owned::PipelineLayout(l) => d.destroy_pipeline_layout(l, None),
                    Owned::Pipeline(p) => d.destroy_pipeline(p, None),
                    Owned::DescriptorPool(p) => d.destroy_descriptor_pool(p, None),
                    Owned::Buffer(b) => d.destroy_buffer(b, None),
                    Owned::Memory { memory, mapped } => {
                        if mapped {
                            d.unmap_memory(memory);
                        }
                        d.free_memory(memory, None);
                    }
                    Owned::Fence(f) => d.destroy_fence(f, None),
                }
            }
        }
        // SAFETY: as above; the device is destroyed after every object made
        // from it, and the instance after the device.
        unsafe {
            if let Some(d) = self.device.take() {
                pipeline_builder::note_released();
                d.destroy_device(None);
            }
            if let Some(i) = self.instance.take() {
                pipeline_builder::note_released();
                i.destroy_instance(None);
            }
        }
        // `self.entry` drops after the instance is gone.
    }
}

impl GpuFrameProcessor {
    /// The loader, the instance, the chosen device, its queue and
    /// the command pool.
    unsafe fn create_context(
        g: &mut SetupGuard,
        choice: crate::config::Cdf53RleChoice,
    ) -> Result<VkContext, GpuError> {
        // SAFETY: this stage takes no handle from the caller; it loads the Vulkan loader
        // (`Entry::load`, kept in the returned context for the processor's life, so the library
        // outlives every call made through it) and then creates instance, device, queue and
        // command pool in that order, each from a `CreateInfo` built here whose borrowed arrays
        // live to the end of the call, and each from a live parent. Every object is registered
        // in `g` the moment it exists, so a `?` releases them all, newest first.
        unsafe {
            // --- Entry ---
            let entry = ash::Entry::load()?;

            // --- Instance ---
            let app_info = vk::ApplicationInfo::default()
                .application_name(c"ghostframe")
                .application_version(vk::make_api_version(0, 0, 1, 0))
                .engine_name(c"ghostframe")
                .api_version(vk::make_api_version(0, 1, 1, 0));

            let instance_ci = vk::InstanceCreateInfo::default().application_info(&app_info);
            g.entry(entry.clone());
            let instance = entry.create_instance(&instance_ci, None)?;
            g.instance(&instance);
            pipeline_builder::fail_point("setup.context.instance")?;

            // --- Physical device ---
            let phys_devices = instance.enumerate_physical_devices()?;
            if phys_devices.is_empty() {
                return Err(GpuError::NoDevice(
                    "no Vulkan physical devices found".into(),
                ));
            }

            let required_device_exts: [&CStr; 2] = [
                ash::khr::external_memory_fd::NAME,
                ash::ext::external_memory_dma_buf::NAME,
            ];

            // Describe each device, then choose with `choose_device`, which holds
            // the policy: DMA-BUF import is required, and a software rasteriser
            // (llvmpipe, SwiftShader: `PhysicalDeviceType::CPU`) is not a GPU.
            let mut candidates = Vec::with_capacity(phys_devices.len());
            for &pdev in &phys_devices {
                let supported = instance.enumerate_device_extension_properties(pdev)?;
                let has_all = required_device_exts.iter().all(|req| {
                    supported
                        .iter()
                        .any(|ext| CStr::from_ptr(ext.extension_name.as_ptr()) == *req)
                });
                let props = instance.get_physical_device_properties(pdev);
                candidates.push(DeviceCandidate {
                    name: CStr::from_ptr(props.device_name.as_ptr())
                        .to_string_lossy()
                        .into_owned(),
                    device_type: props.device_type,
                    // `DISPATCH_BASE` pipelines and `vkCmdDispatchBase` are Vulkan
                    // 1.1 core, so an older device is as unusable as one without
                    // the import extensions.
                    has_dmabuf_import: has_all
                        && props.api_version >= vk::make_api_version(0, 1, 1, 0),
                });
            }
            let chosen_idx = choose_device(&candidates)?;
            let physical_device = phys_devices[chosen_idx];
            // `tile_sad` loads and stores the B8G8R8A8 reference image (it commits
            // dirty tiles into it), so storage-image support is required, not
            // just sampled reads. Not mandatory for this format; fail clearly.
            let bgra_props = instance
                .get_physical_device_format_properties(physical_device, vk::Format::B8G8R8A8_UNORM);
            if !bgra_props
                .optimal_tiling_features
                .contains(vk::FormatFeatureFlags::STORAGE_IMAGE)
            {
                return Err(GpuError::NoDevice(
                    "Vulkan device lacks STORAGE_IMAGE support for B8G8R8A8_UNORM \
                        (needed by the tile_sad reference commit)"
                        .into(),
                ));
            }
            tracing::info!(
                device = %candidates[chosen_idx].name,
                device_type = ?candidates[chosen_idx].device_type,
                "selected Vulkan device"
            );

            // The CDF 5/3 encode's workgroup variant is the one every device must
            // run: 96 invocations and SHARED_BYTES_WG of workgroup memory. Vulkan
            // guarantees only 16 KB of the latter, so this is a real check.
            let limits = instance
                .get_physical_device_properties(physical_device)
                .limits;
            if !device_can_run_encode(
                limits.max_compute_shared_memory_size,
                limits.max_compute_work_group_invocations,
                limits.max_compute_work_group_size[0],
            ) {
                return Err(GpuError::NoDevice(format!(
                    "Vulkan device offers {} bytes of workgroup memory, {} invocations per \
                     workgroup and {} in x; the CDF 5/3 GPU encode needs {SHARED_BYTES_WG} bytes \
                     and 96 invocations",
                    limits.max_compute_shared_memory_size,
                    limits.max_compute_work_group_invocations,
                    limits.max_compute_work_group_size[0],
                )));
            }
            let subgroup_plan = if choice == crate::config::Cdf53RleChoice::Workgroup {
                None
            } else {
                let caps = probe_subgroups(&instance, physical_device)?;
                let plan = plan_subgroups(&caps);
                tracing::debug!(?caps, ?plan, "CDF 5/3 encode: subgroup capabilities");
                plan
            };

            // --- Queue family: prefer COMPUTE-only, fall back to GRAPHICS|COMPUTE ---
            let queue_families =
                instance.get_physical_device_queue_family_properties(physical_device);

            let queue_family_index = queue_families
                .iter()
                .position(|qf| {
                    qf.queue_flags.contains(vk::QueueFlags::COMPUTE)
                        && !qf.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                })
                .or_else(|| {
                    queue_families
                        .iter()
                        .position(|qf| qf.queue_flags.contains(vk::QueueFlags::COMPUTE))
                })
                .ok_or_else(|| GpuError::NoDevice("no compute-capable queue family".into()))?
                as u32;

            // --- Logical device ---
            let queue_priorities = [1.0_f32];
            let queue_ci = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(queue_family_index)
                .queue_priorities(&queue_priorities)];

            let pin_subgroups = subgroup_plan == Some(SubgroupPlan::Pinned32);
            let mut names: Vec<*const std::ffi::c_char> =
                required_device_exts.iter().map(|e| e.as_ptr()).collect();
            if pin_subgroups {
                names.push(ash::ext::subgroup_size_control::NAME.as_ptr());
            }
            let mut enable_size_control = vk::PhysicalDeviceSubgroupSizeControlFeatures::default()
                .subgroup_size_control(true)
                .compute_full_subgroups(true);
            let mut device_ci = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queue_ci)
                .enabled_extension_names(&names);
            if pin_subgroups {
                device_ci = device_ci.push_next(&mut enable_size_control);
            }

            let device = instance.create_device(physical_device, &device_ci, None)?;
            g.device(&device);
            let queue = device.get_device_queue(queue_family_index, 0);

            // --- Command pool ---
            let pool_ci = vk::CommandPoolCreateInfo::default()
                .queue_family_index(queue_family_index)
                .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
            let command_pool = device.create_command_pool(&pool_ci, None)?;
            g.command_pool(command_pool);

            Ok(VkContext {
                entry,
                instance,
                physical_device,
                queue_family_index,
                device,
                queue,
                command_pool,
                subgroup_plan,
            })
        }
    }

    /// Every shader module and compute pipeline.
    unsafe fn create_pipelines(
        device: ash::Device,
        g: &mut SetupGuard,
        subgroup_plan: Option<SubgroupPlan>,
    ) -> Result<Pipelines, GpuError> {
        // SAFETY: `device` is the live device `create_context` returned and `g` tracks it. Each
        // shader module is created from SPIR-V words `read_spv` has aligned and length-checked,
        // each pipeline by `build_compute_pipeline`, whose contract (a valid device and a
        // shader module created from it) holds because the module was made two lines above on
        // this same `device`. Every object is registered in `g` as soon as it exists, so a `?`
        // releases them all.
        unsafe {
            // --- SAD Shader module ---
            let sad_spv = include_bytes!("../shaders/tile_sad.spv");
            let sad_spv_words = ash::util::read_spv(&mut std::io::Cursor::new(sad_spv.as_slice()))?;
            let shader_module_ci = vk::ShaderModuleCreateInfo::default().code(&sad_spv_words);
            let shader_module = device.create_shader_module(&shader_module_ci, None)?;
            g.module(shader_module);

            // --- NV12 Shader module ---
            let nv12_spv = include_bytes!("../shaders/bgra_to_nv12.spv");
            let nv12_spv_words =
                ash::util::read_spv(&mut std::io::Cursor::new(nv12_spv.as_slice()))?;
            let nv12_shader_ci = vk::ShaderModuleCreateInfo::default().code(&nv12_spv_words);
            let nv12_shader_module = device.create_shader_module(&nv12_shader_ci, None)?;
            g.module(nv12_shader_module);

            // --- Analysis Shader module ---
            let analysis_spv = include_bytes!("../shaders/tile_analysis.spv");
            let analysis_spv_words =
                ash::util::read_spv(&mut std::io::Cursor::new(analysis_spv.as_slice()))?;
            let analysis_shader_ci =
                vk::ShaderModuleCreateInfo::default().code(&analysis_spv_words);
            let analysis_shader_module = device.create_shader_module(&analysis_shader_ci, None)?;
            g.module(analysis_shader_module);

            // --- SAD compute pipeline ---
            // Bindings:
            //   0: STORAGE_IMAGE (current frame)
            //   1: STORAGE_IMAGE (prev frame)
            //   2: STORAGE_BUFFER (SAD output)
            // Push constants: 4 × u32 = 16 bytes (frame_width, frame_height, cols, threshold).
            let (descriptor_set_layout, pipeline_layout, pipeline) =
                pipeline_builder::build_compute_pipeline(
                    &device,
                    &SAD_BINDINGS,
                    16,
                    shader_module,
                )?;
            g.pipeline(descriptor_set_layout, pipeline_layout, pipeline);

            // --- NV12 compute pipeline ---
            // Bindings:
            //   0: STORAGE_IMAGE (BGRA input)
            //   1: STORAGE_BUFFER (NV12 output)
            // Push constants: 5 × u32 = 20 bytes (width, height, y_stride, uv_offset, uv_stride).
            let (nv12_descriptor_set_layout, nv12_pipeline_layout, nv12_pipeline) =
                pipeline_builder::build_compute_pipeline(
                    &device,
                    &NV12_BINDINGS,
                    20,
                    nv12_shader_module,
                )?;
            g.pipeline(
                nv12_descriptor_set_layout,
                nv12_pipeline_layout,
                nv12_pipeline,
            );

            // --- Analysis compute pipeline ---
            // Bindings:
            //   0: STORAGE_IMAGE (current frame, read-only in shader)
            //   1: STORAGE_BUFFER (analysis output)
            // Push constants: 3 × u32 = 12 bytes (frame_width, frame_height, cols) — same
            // shape as SAD's, but a distinct pipeline-layout object is required because
            // descriptor sets differ.
            let (analysis_descriptor_set_layout, analysis_pipeline_layout, analysis_pipeline) =
                pipeline_builder::build_compute_pipeline(
                    &device,
                    &ANALYSIS_BINDINGS,
                    12,
                    analysis_shader_module,
                )?;
            g.pipeline(
                analysis_descriptor_set_layout,
                analysis_pipeline_layout,
                analysis_pipeline,
            );
            pipeline_builder::fail_point("setup.pipelines.mid")?;

            // --- PalRLE compact shader module ---
            let palrle_compact_spv = include_bytes!("../shaders/palrle_compact.spv");
            let palrle_compact_spv_words =
                ash::util::read_spv(&mut std::io::Cursor::new(palrle_compact_spv.as_slice()))?;
            let palrle_compact_shader_ci =
                vk::ShaderModuleCreateInfo::default().code(&palrle_compact_spv_words);
            let palrle_compact_shader_module =
                device.create_shader_module(&palrle_compact_shader_ci, None)?;
            g.module(palrle_compact_shader_module);

            // --- PalRLE compact compute pipeline ---
            // Bindings:
            //   0: STORAGE_BUFFER (SAD output, read-only)
            //   1: STORAGE_BUFFER (tile analysis, read-only)
            //   2: STORAGE_BUFFER (compact list output)
            //   3: STORAGE_BUFFER (compact count output)
            // Push constants: 3 × u32 = 12 bytes (cols, rows, dirty_threshold).
            let (
                palrle_compact_descriptor_set_layout,
                palrle_compact_pipeline_layout,
                palrle_compact_pipeline,
            ) = pipeline_builder::build_compute_pipeline(
                &device,
                &PALRLE_COMPACT_BINDINGS,
                12,
                palrle_compact_shader_module,
            )?;
            g.pipeline(
                palrle_compact_descriptor_set_layout,
                palrle_compact_pipeline_layout,
                palrle_compact_pipeline,
            );

            // --- Cdf53 compact shader module (Stage 4a) ---
            let cdf53_compact_spv = include_bytes!("../shaders/cdf53_compact.spv");
            let cdf53_compact_spv_words =
                ash::util::read_spv(&mut std::io::Cursor::new(cdf53_compact_spv.as_slice()))?;
            let cdf53_compact_shader_ci =
                vk::ShaderModuleCreateInfo::default().code(&cdf53_compact_spv_words);
            let cdf53_compact_shader_module =
                device.create_shader_module(&cdf53_compact_shader_ci, None)?;
            g.module(cdf53_compact_shader_module);

            // --- Cdf53 compact compute pipeline ---
            // Bindings:
            //   0: STORAGE_BUFFER (SAD output, read-only)
            //   1: STORAGE_BUFFER (tile analysis, read-only)
            //   2: STORAGE_BUFFER (cdf53 compact list output)
            //   3: STORAGE_BUFFER (cdf53 compact count output)
            // Push constants: 4 × u32 = 16 bytes
            //   (cols, rows, dirty_threshold, unique_colors_unknown_sentinel).
            let (
                cdf53_compact_descriptor_set_layout,
                cdf53_compact_pipeline_layout,
                cdf53_compact_pipeline,
            ) = pipeline_builder::build_compute_pipeline(
                &device,
                &CDF53_COMPACT_BINDINGS,
                16,
                cdf53_compact_shader_module,
            )?;
            g.pipeline(
                cdf53_compact_descriptor_set_layout,
                cdf53_compact_pipeline_layout,
                cdf53_compact_pipeline,
            );

            // --- PalRLE indirect-args shader module ---
            let palrle_indirect_args_spv = include_bytes!("../shaders/palrle_indirect_args.spv");
            let palrle_indirect_args_spv_words = ash::util::read_spv(&mut std::io::Cursor::new(
                palrle_indirect_args_spv.as_slice(),
            ))?;
            let palrle_indirect_args_shader_ci =
                vk::ShaderModuleCreateInfo::default().code(&palrle_indirect_args_spv_words);
            let palrle_indirect_args_shader_module =
                device.create_shader_module(&palrle_indirect_args_shader_ci, None)?;
            g.module(palrle_indirect_args_shader_module);

            // --- PalRLE indirect-args compute pipeline (no push constants) ---
            // Bindings:
            //   0: STORAGE_BUFFER (compact count, read-only)
            //   1: STORAGE_BUFFER (indirect args output)
            let (
                palrle_indirect_args_descriptor_set_layout,
                palrle_indirect_args_pipeline_layout,
                palrle_indirect_args_pipeline,
            ) = pipeline_builder::build_compute_pipeline(
                &device,
                &PALRLE_INDIRECT_ARGS_BINDINGS,
                0,
                palrle_indirect_args_shader_module,
            )?;
            g.pipeline(
                palrle_indirect_args_descriptor_set_layout,
                palrle_indirect_args_pipeline_layout,
                palrle_indirect_args_pipeline,
            );

            // --- pal_rle_index shader module (Stage 3) ---
            let pal_rle_index_spv = include_bytes!("../shaders/pal_rle_index.spv");
            let pal_rle_index_spv_words =
                ash::util::read_spv(&mut std::io::Cursor::new(pal_rle_index_spv.as_slice()))?;
            let pal_rle_index_shader_ci =
                vk::ShaderModuleCreateInfo::default().code(&pal_rle_index_spv_words);
            let pal_rle_index_shader_module =
                device.create_shader_module(&pal_rle_index_shader_ci, None)?;
            g.module(pal_rle_index_shader_module);

            // --- pal_rle_index compute pipeline ---
            // Bindings:
            //   0: STORAGE_IMAGE (current_frame, read-only)
            //   1: STORAGE_BUFFER (compact_list, read-only)
            //   2: STORAGE_BUFFER (frame_palette_set, read-only)
            //   3: STORAGE_BUFFER (per_tile_frame_palette_id, read-only)
            //   4: STORAGE_BUFFER (folded_into, read-only)
            //   5: STORAGE_BUFFER (index_buffer output)
            // Push constants: 1 × u32 = 4 bytes (cols).
            let (
                pal_rle_index_descriptor_set_layout,
                pal_rle_index_pipeline_layout,
                pal_rle_index_pipeline,
            ) = pipeline_builder::build_compute_pipeline(
                &device,
                &PAL_RLE_INDEX_BINDINGS,
                4,
                pal_rle_index_shader_module,
            )?;
            g.pipeline(
                pal_rle_index_descriptor_set_layout,
                pal_rle_index_pipeline_layout,
                pal_rle_index_pipeline,
            );

            // --- Cdf53 forward (Stage 4c): all three levels, one dispatch ---
            // `cdf53_encode.comp` built with CDF53_FORWARD_ONLY=1 (`just shaders-cdf53`).
            let cdf53_forward_spv = include_bytes!("../shaders/cdf53_forward.spv");
            let cdf53_forward_spv_words =
                ash::util::read_spv(&mut std::io::Cursor::new(cdf53_forward_spv.as_slice()))?;
            let cdf53_forward_shader_ci =
                vk::ShaderModuleCreateInfo::default().code(&cdf53_forward_spv_words);
            let cdf53_forward_shader_module =
                device.create_shader_module(&cdf53_forward_shader_ci, None)?;
            g.module(cdf53_forward_shader_module);

            // Bindings:
            //   0: STORAGE_IMAGE  (current_frame, read-only)
            //   1: STORAGE_BUFFER (tile list, read-only)
            //   2: STORAGE_BUFFER (coefficients, write-only)
            // Push constants: 2 x u32 = 8 bytes (cols, rows).
            let (
                cdf53_forward_descriptor_set_layout,
                cdf53_forward_pipeline_layout,
                cdf53_forward_pipeline,
            ) = pipeline_builder::build_compute_pipeline(
                &device,
                &CDF53_FORWARD_BINDINGS,
                8,
                cdf53_forward_shader_module,
            )?;
            g.pipeline(
                cdf53_forward_descriptor_set_layout,
                cdf53_forward_pipeline_layout,
                cdf53_forward_pipeline,
            );

            // --- CDF 5/3 encode, workgroup variant (every device that got here) ---
            // Bindings: CDF53_ENCODE_BINDINGS. Push constants: 3 x u32 = 12 bytes
            // (cols, rows, cap_bytes).
            let wg_spv = include_bytes!("../shaders/cdf53_encode_wg.spv");
            let wg_words = ash::util::read_spv(&mut std::io::Cursor::new(wg_spv.as_slice()))?;
            let wg_module = device.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(&wg_words),
                None,
            )?;
            g.module(wg_module);
            let (wg_dsl, wg_layout, wg_pipeline) = pipeline_builder::build_compute_pipeline_sized(
                &device,
                &CDF53_ENCODE_BINDINGS,
                12,
                wg_module,
                None,
            )?;
            g.pipeline(wg_dsl, wg_layout, wg_pipeline);
            let cdf53_encode_wg = ComputeStage {
                module: wg_module,
                dsl: wg_dsl,
                layout: wg_layout,
                pipeline: wg_pipeline,
            };

            // --- CDF 5/3 encode, subgroup variant (where the device has 32-lane subgroups) ---
            // A subgroup pipeline that fails to build is not a setup error: the workgroup
            // variant serves. Its module is not registered in `g` until its pipeline exists,
            // so nothing is orphaned when the build fails.
            let cdf53_encode_sg = match subgroup_plan {
                None => None,
                Some(plan) => {
                    let sg_spv = include_bytes!("../shaders/cdf53_encode_sg.spv");
                    let sg_words =
                        ash::util::read_spv(&mut std::io::Cursor::new(sg_spv.as_slice()))?;
                    let sg_module = device.create_shader_module(
                        &vk::ShaderModuleCreateInfo::default().code(&sg_words),
                        None,
                    )?;
                    let required = (plan == SubgroupPlan::Pinned32).then_some(32);
                    match pipeline_builder::build_compute_pipeline_sized(
                        &device,
                        &CDF53_ENCODE_BINDINGS,
                        12,
                        sg_module,
                        required,
                    ) {
                        Ok((dsl, layout, pipeline)) => {
                            g.module(sg_module);
                            g.pipeline(dsl, layout, pipeline);
                            Some(ComputeStage {
                                module: sg_module,
                                dsl,
                                layout,
                                pipeline,
                            })
                        }
                        Err(e) => {
                            device.destroy_shader_module(sg_module, None);
                            tracing::warn!(
                                error = %e,
                                "CDF 5/3 subgroup encode pipeline failed to build: using the workgroup variant"
                            );
                            None
                        }
                    }
                }
            };

            // --- Cdf53 indirect-args shader module (Stage 4b) ---
            let cdf53_indirect_args_spv = include_bytes!("../shaders/cdf53_indirect_args.spv");
            let cdf53_indirect_args_spv_words = ash::util::read_spv(&mut std::io::Cursor::new(
                cdf53_indirect_args_spv.as_slice(),
            ))?;
            let cdf53_indirect_args_shader_ci =
                vk::ShaderModuleCreateInfo::default().code(&cdf53_indirect_args_spv_words);
            let cdf53_indirect_args_shader_module =
                device.create_shader_module(&cdf53_indirect_args_shader_ci, None)?;
            g.module(cdf53_indirect_args_shader_module);

            // --- Cdf53 indirect-args compute pipeline (no push constants) ---
            // Bindings:
            //   0: STORAGE_BUFFER (cdf53_compact_count, read-only)
            //   1: STORAGE_BUFFER (cdf53_dispatch_args output)
            let (
                cdf53_indirect_args_descriptor_set_layout,
                cdf53_indirect_args_pipeline_layout,
                cdf53_indirect_args_pipeline,
            ) = pipeline_builder::build_compute_pipeline(
                &device,
                &CDF53_INDIRECT_ARGS_BINDINGS,
                0,
                cdf53_indirect_args_shader_module,
            )?;
            g.pipeline(
                cdf53_indirect_args_descriptor_set_layout,
                cdf53_indirect_args_pipeline_layout,
                cdf53_indirect_args_pipeline,
            );

            // --- palette_fold shader module ---
            let palette_fold_spv = include_bytes!("../shaders/palette_fold.spv");
            let palette_fold_spv_words =
                ash::util::read_spv(&mut std::io::Cursor::new(palette_fold_spv.as_slice()))?;
            let palette_fold_shader_ci =
                vk::ShaderModuleCreateInfo::default().code(&palette_fold_spv_words);
            let palette_fold_shader_module =
                device.create_shader_module(&palette_fold_shader_ci, None)?;
            g.module(palette_fold_shader_module);

            // --- palette_fold compute pipeline (no push constants) ---
            // Bindings:
            //   0: STORAGE_BUFFER (tile analysis input, read-only)
            //   1: STORAGE_BUFFER (compact list input, read-only)
            //   2: STORAGE_BUFFER (frame_palette_set output)
            //   3: STORAGE_BUFFER (frame_palette_count output)
            //   4: STORAGE_BUFFER (hash_table, per-frame scratch)
            //   5: STORAGE_BUFFER (per_tile_frame_palette_id output)
            let (
                palette_fold_descriptor_set_layout,
                palette_fold_pipeline_layout,
                palette_fold_pipeline,
            ) = pipeline_builder::build_compute_pipeline(
                &device,
                &PALETTE_FOLD_BINDINGS,
                0,
                palette_fold_shader_module,
            )?;
            g.pipeline(
                palette_fold_descriptor_set_layout,
                palette_fold_pipeline_layout,
                palette_fold_pipeline,
            );

            // --- palette_subset_fold_init shader module ---
            let palette_subset_fold_init_spv =
                include_bytes!("../shaders/palette_subset_fold_init.spv");
            let palette_subset_fold_init_spv_words = ash::util::read_spv(
                &mut std::io::Cursor::new(palette_subset_fold_init_spv.as_slice()),
            )?;
            let palette_subset_fold_init_shader_ci =
                vk::ShaderModuleCreateInfo::default().code(&palette_subset_fold_init_spv_words);
            let palette_subset_fold_init_shader_module =
                device.create_shader_module(&palette_subset_fold_init_shader_ci, None)?;
            g.module(palette_subset_fold_init_shader_module);

            // --- palette_subset_fold_init compute pipeline (no push constants) ---
            // Bindings:
            //   0: STORAGE_BUFFER (FoldedInto)
            let (
                palette_subset_fold_init_descriptor_set_layout,
                palette_subset_fold_init_pipeline_layout,
                palette_subset_fold_init_pipeline,
            ) = pipeline_builder::build_compute_pipeline(
                &device,
                &PALETTE_SUBSET_FOLD_INIT_BINDINGS,
                0,
                palette_subset_fold_init_shader_module,
            )?;
            g.pipeline(
                palette_subset_fold_init_descriptor_set_layout,
                palette_subset_fold_init_pipeline_layout,
                palette_subset_fold_init_pipeline,
            );

            // --- palette_subset_fold shader module ---
            let palette_subset_fold_spv = include_bytes!("../shaders/palette_subset_fold.spv");
            let palette_subset_fold_spv_words = ash::util::read_spv(&mut std::io::Cursor::new(
                palette_subset_fold_spv.as_slice(),
            ))?;
            let palette_subset_fold_shader_ci =
                vk::ShaderModuleCreateInfo::default().code(&palette_subset_fold_spv_words);
            let palette_subset_fold_shader_module =
                device.create_shader_module(&palette_subset_fold_shader_ci, None)?;
            g.module(palette_subset_fold_shader_module);

            // --- palette_subset_fold compute pipeline (no push constants) ---
            // Bindings:
            //   0: STORAGE_BUFFER (FramePaletteSet, read-only)
            //   1: STORAGE_BUFFER (FoldedInto, read-write)
            let (
                palette_subset_fold_descriptor_set_layout,
                palette_subset_fold_pipeline_layout,
                palette_subset_fold_pipeline,
            ) = pipeline_builder::build_compute_pipeline(
                &device,
                &PALETTE_SUBSET_FOLD_BINDINGS,
                0,
                palette_subset_fold_shader_module,
            )?;
            g.pipeline(
                palette_subset_fold_descriptor_set_layout,
                palette_subset_fold_pipeline_layout,
                palette_subset_fold_pipeline,
            );

            Ok(Pipelines {
                shader_module,
                nv12_shader_module,
                analysis_shader_module,
                descriptor_set_layout,
                pipeline_layout,
                pipeline,
                nv12_descriptor_set_layout,
                nv12_pipeline_layout,
                nv12_pipeline,
                analysis_descriptor_set_layout,
                analysis_pipeline_layout,
                analysis_pipeline,
                palrle_compact_shader_module,
                palrle_compact_descriptor_set_layout,
                palrle_compact_pipeline_layout,
                palrle_compact_pipeline,
                cdf53_compact_shader_module,
                cdf53_compact_descriptor_set_layout,
                cdf53_compact_pipeline_layout,
                cdf53_compact_pipeline,
                palrle_indirect_args_shader_module,
                palrle_indirect_args_descriptor_set_layout,
                palrle_indirect_args_pipeline_layout,
                palrle_indirect_args_pipeline,
                pal_rle_index_shader_module,
                pal_rle_index_descriptor_set_layout,
                pal_rle_index_pipeline_layout,
                pal_rle_index_pipeline,
                cdf53_forward_shader_module,
                cdf53_forward_descriptor_set_layout,
                cdf53_forward_pipeline_layout,
                cdf53_forward_pipeline,
                cdf53_indirect_args_shader_module,
                cdf53_indirect_args_descriptor_set_layout,
                cdf53_indirect_args_pipeline_layout,
                cdf53_indirect_args_pipeline,
                palette_fold_shader_module,
                palette_fold_descriptor_set_layout,
                palette_fold_pipeline_layout,
                palette_fold_pipeline,
                palette_subset_fold_init_shader_module,
                palette_subset_fold_init_descriptor_set_layout,
                palette_subset_fold_init_pipeline_layout,
                palette_subset_fold_init_pipeline,
                palette_subset_fold_shader_module,
                palette_subset_fold_descriptor_set_layout,
                palette_subset_fold_pipeline_layout,
                palette_subset_fold_pipeline,
                cdf53_encode_wg,
                cdf53_encode_sg,
            })
        }
    }

    /// The descriptor pool, sized from the stage binding tables.
    unsafe fn create_descriptor_pool(
        device: ash::Device,
        g: &mut SetupGuard,
    ) -> Result<vk::DescriptorPool, GpuError> {
        // SAFETY: `device` is the live device `create_context` returned; the `CreateInfo`
        // borrows `pool_sizes`, which lives to the end of the call, and the pool is registered
        // in `g` the moment it exists.
        unsafe {
            // --- Descriptor pool ---
            // Sized from the per-stage binding tables (STAGE_POOL_USES): the same
            // specs that build each stage's layout. See POOL_*_HEADROOM for the
            // deliberate slack.
            let pool_sizes = [
                vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::STORAGE_IMAGE,
                    descriptor_count: POOL_STORAGE_IMAGES,
                },
                vk::DescriptorPoolSize {
                    ty: vk::DescriptorType::STORAGE_BUFFER,
                    descriptor_count: POOL_STORAGE_BUFFERS,
                },
            ];
            let dp_ci = vk::DescriptorPoolCreateInfo::default()
                .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                .max_sets(POOL_MAX_SETS)
                .pool_sizes(&pool_sizes);
            let descriptor_pool = device.create_descriptor_pool(&dp_ci, None)?;
            g.descriptor_pool(descriptor_pool);

            Ok(descriptor_pool)
        }
    }

    /// Every host buffer, sized from `max_tiles`.
    unsafe fn create_buffers(
        g: &mut SetupGuard,
        device: ash::Device,
        instance: ash::Instance,
        physical_device: vk::PhysicalDevice,
        max_tiles: u32,
    ) -> Result<Buffers, GpuError> {
        // SAFETY: `device`, `instance` and `physical_device` come from the same
        // `create_context` call, so the allocators' contract (`mem_props` from the same
        // physical device as `device`) holds. Every buffer is made through the `alloc_host_*`
        // helpers, which free their own partial work on failure, and is registered in `g` the
        // moment it exists; the mapped pointers returned stay valid until the memory is
        // unmapped or freed, which only `Drop` does.
        unsafe {
            // --- SAD output buffer ---
            let sad_buf_size = (max_tiles * 4) as vk::DeviceSize;
            let mem_props = instance.get_physical_device_memory_properties(physical_device);
            let (sad_buffer, sad_memory, sad_ptr) = alloc_host_readback_buffer_mapped::<u32>(
                &device,
                &mem_props,
                sad_buf_size,
                SAD_BUFFER_USAGE,
                "SAD buffer",
            )?;
            g.buffer(sad_buffer, sad_memory, true);

            // --- Analysis output buffer ---
            // Every output buffer below is sized from `caps`, which `outputs` also
            // bounds its slices by: the one place the two agree.
            let caps = OutputCaps::for_max_tiles(max_tiles);
            let analysis_entry_bytes = size_of::<TileAnalysis>() as vk::DeviceSize;
            let analysis_buf_size = (caps.tile_analysis as vk::DeviceSize) * analysis_entry_bytes;
            let (analysis_buffer, analysis_memory, analysis_ptr) =
                alloc_host_readback_buffer_mapped::<TileAnalysis>(
                    &device,
                    &mem_props,
                    analysis_buf_size,
                    vk::BufferUsageFlags::STORAGE_BUFFER,
                    "analysis buffer",
                )?;
            g.buffer(analysis_buffer, analysis_memory, true);

            // --- PalRLE compact list buffer ---
            // One u32 per tile slot. HOST_VISIBLE | HOST_COHERENT, STORAGE_BUFFER.
            let palrle_compact_list_size = (caps.palrle_compact_list * 4) as vk::DeviceSize;
            let (palrle_compact_list_buffer, palrle_compact_list_memory, palrle_compact_list_ptr) =
                alloc_host_readback_buffer_mapped::<u32>(
                    &device,
                    &mem_props,
                    palrle_compact_list_size,
                    vk::BufferUsageFlags::STORAGE_BUFFER,
                    "palrle compact list buffer",
                )?;
            g.buffer(palrle_compact_list_buffer, palrle_compact_list_memory, true);

            // --- PalRLE compact count buffer ---
            // 4 bytes (one u32). HOST_VISIBLE | HOST_COHERENT, STORAGE_BUFFER | TRANSFER_DST.
            let palrle_compact_count_size = 4_u64;
            let (
                palrle_compact_count_buffer,
                palrle_compact_count_memory,
                palrle_compact_count_ptr,
            ) = alloc_host_readback_buffer_mapped::<u32>(
                &device,
                &mem_props,
                palrle_compact_count_size,
                vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                "palrle compact count buffer",
            )?;
            g.buffer(
                palrle_compact_count_buffer,
                palrle_compact_count_memory,
                true,
            );

            // --- Cdf53 compact list buffer (Stage 4a) ---
            // One u32 per tile slot. HOST_VISIBLE | HOST_COHERENT, STORAGE_BUFFER.
            let cdf53_compact_list_size = (caps.cdf53_compact_list * 4) as vk::DeviceSize;
            let (cdf53_compact_list_buffer, cdf53_compact_list_memory, cdf53_compact_list_ptr) =
                alloc_host_readback_buffer_mapped::<u32>(
                    &device,
                    &mem_props,
                    cdf53_compact_list_size,
                    vk::BufferUsageFlags::STORAGE_BUFFER,
                    "cdf53 compact list buffer",
                )?;
            g.buffer(cdf53_compact_list_buffer, cdf53_compact_list_memory, true);
            pipeline_builder::fail_point("setup.buffers.mid")?;

            // --- Cdf53 compact count buffer (Stage 4a) ---
            // 4 bytes (one u32). HOST_VISIBLE | HOST_COHERENT, STORAGE_BUFFER | TRANSFER_DST.
            let cdf53_compact_count_size = 4_u64;
            let (cdf53_compact_count_buffer, cdf53_compact_count_memory, cdf53_compact_count_ptr) =
                alloc_host_readback_buffer_mapped::<u32>(
                    &device,
                    &mem_props,
                    cdf53_compact_count_size,
                    vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                    "cdf53 compact count buffer",
                )?;
            g.buffer(cdf53_compact_count_buffer, cdf53_compact_count_memory, true);

            // --- PalRLE indirect args buffer ---
            // 12 bytes (3 u32s: group_count_x/y/z). Written by shader, read as
            // INDIRECT_BUFFER. HOST_VISIBLE | HOST_COHERENT for simple initialization
            // (no staging buffer needed, and avoids DEVICE_LOCAL complication in Drop).
            // HOST_VISIBLE rather than DEVICE_LOCAL, for simpler init:
            // vkCmdDispatchIndirect reads correctly from HOST_VISIBLE memory.
            // PCIe-bar read cost is acceptable for 12 B per frame.
            let palrle_indirect_args_size = 12_u64;
            let (palrle_indirect_args_buffer, palrle_indirect_args_memory, init_ptr) =
                alloc_host_buffer_mapped::<u32>(
                    &device,
                    &mem_props,
                    palrle_indirect_args_size,
                    vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::INDIRECT_BUFFER,
                    "palrle indirect args buffer",
                )?;
            g.buffer(
                palrle_indirect_args_buffer,
                palrle_indirect_args_memory,
                true,
            );
            // Initialize to (0, 1, 1) so a stale dispatch is a safe no-op.
            init_ptr.write(0);
            init_ptr.add(1).write(1);
            init_ptr.add(2).write(1);
            device.unmap_memory(palrle_indirect_args_memory);

            // --- Cdf53 indirect-args buffer (Stage 4b) ---
            // 12 bytes: (group_count_x, group_count_y, group_count_z).
            // Usage: STORAGE_BUFFER (written by cdf53_indirect_args shader) |
            //        INDIRECT_BUFFER (read by vkCmdDispatchIndirect for Stage 4c).
            // HOST_VISIBLE (as for palrle_indirect_args) for simpler allocation:
            // no staging buffer needed.
            let cdf53_dispatch_args_size = 12_u64;
            let (cdf53_dispatch_args_buffer, cdf53_dispatch_args_memory, cdf53_init_ptr) =
                alloc_host_buffer_mapped::<u32>(
                    &device,
                    &mem_props,
                    cdf53_dispatch_args_size,
                    vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::INDIRECT_BUFFER,
                    "cdf53 dispatch args buffer",
                )?;
            g.buffer(cdf53_dispatch_args_buffer, cdf53_dispatch_args_memory, true);
            // Initialize to (0, 1, 1) so a stale dispatch is a safe no-op.
            cdf53_init_ptr.write(0);
            cdf53_init_ptr.add(1).write(1);
            cdf53_init_ptr.add(2).write(1);
            device.unmap_memory(cdf53_dispatch_args_memory);

            // --- frame_palette_set buffer ---
            // FRAME_PALETTE_SET_BYTES (256 PaletteEntry slots × 80 bytes).
            // HOST_VISIBLE | HOST_COHERENT, STORAGE_BUFFER | TRANSFER_DST.
            // TRANSFER_DST allows cmd_fill_buffer to zero-fill between frames, so
            // Stage 2b can safely check count == 0 per slot.
            let (frame_palette_set_buffer, frame_palette_set_memory, frame_palette_set_ptr) =
                alloc_host_readback_buffer_mapped::<FramePaletteEntryRaw>(
                    &device,
                    &mem_props,
                    (caps.frame_palette_set * size_of::<FramePaletteEntryRaw>()) as vk::DeviceSize,
                    vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                    "frame_palette_set buffer",
                )?;
            g.buffer(frame_palette_set_buffer, frame_palette_set_memory, true);

            // --- frame_palette_count buffer ---
            // 4 bytes. HOST_VISIBLE | HOST_COHERENT | TRANSFER_DST (for cmd_fill_buffer zero between frames).
            let frame_palette_count_size = 4_u64;
            let (frame_palette_count_buffer, frame_palette_count_memory, frame_palette_count_ptr) =
                alloc_host_readback_buffer_mapped::<u32>(
                    &device,
                    &mem_props,
                    frame_palette_count_size,
                    vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                    "frame_palette_count buffer",
                )?;
            g.buffer(frame_palette_count_buffer, frame_palette_count_memory, true);

            // --- hash_table buffer ---
            // 256 slots × 4 bytes = 1024 bytes. HOST_VISIBLE | HOST_COHERENT | TRANSFER_DST.
            // No persistent CPU mapping needed.
            let (hash_table_buffer, hash_table_memory) = alloc_host_buffer(
                &device,
                &mem_props,
                PALETTE_SLOT_U32_BYTES,
                vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                "hash_table buffer",
            )?;
            g.buffer(hash_table_buffer, hash_table_memory, false);

            // --- per_tile_frame_palette_id buffer ---
            // (max_tiles + 3) / 4 * 4 bytes (round up to u32 alignment).
            // HOST_VISIBLE | HOST_COHERENT | TRANSFER_DST, STORAGE_BUFFER.
            let per_tile_id_size = caps.per_tile_frame_palette_id as vk::DeviceSize;
            let (
                per_tile_frame_palette_id_buffer,
                per_tile_frame_palette_id_memory,
                per_tile_frame_palette_id_ptr,
            ) = alloc_host_readback_buffer_mapped::<u8>(
                &device,
                &mem_props,
                per_tile_id_size,
                vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                "per_tile_frame_palette_id buffer",
            )?;
            g.buffer(
                per_tile_frame_palette_id_buffer,
                per_tile_frame_palette_id_memory,
                true,
            );

            // --- folded_into buffer ---
            // folded_into_buffer: each frame is reset by palette_subset_fold_init.comp
            // (the init shader writes the default-self sentinel). TRANSFER_DST is kept
            // for symmetry with other Stage 2 buffers and to permit a future fallback
            // to vkCmdFillBuffer if the init dispatch is ever replaced.
            // 256 slots × 4 bytes = 1024 bytes. HOST_VISIBLE | HOST_COHERENT,
            // persistently mapped for CPU readback.
            let (folded_into_buffer, folded_into_memory, folded_into_ptr) =
                alloc_host_readback_buffer_mapped::<u32>(
                    &device,
                    &mem_props,
                    (caps.folded_into * 4) as vk::DeviceSize,
                    vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                    "folded_into buffer",
                )?;
            g.buffer(folded_into_buffer, folded_into_memory, true);

            // --- index_buffer (Stage 3 output) ---
            // max_tiles * 512 bytes: each tile has 128 u32 entries of packed 4-bit indices.
            // HOST_VISIBLE | HOST_COHERENT, STORAGE_BUFFER, persistently mapped.
            let index_buffer_size = caps.index_bytes as vk::DeviceSize;
            let (index_buffer, index_buffer_memory, index_buffer_ptr) =
                alloc_host_readback_buffer_mapped::<u8>(
                    &device,
                    &mem_props,
                    index_buffer_size,
                    vk::BufferUsageFlags::STORAGE_BUFFER,
                    "index buffer",
                )?;
            g.buffer(index_buffer, index_buffer_memory, true);

            // --- Cdf53 coefficient buffer (Stage 4c) ---
            // max_tiles * 3 channels * 1024 i32 = max_tiles * 12 KiB.
            // Using i32 (4 bytes) storage for GPU shader compatibility — GLSL
            // `int coefficients[]` writes full 32-bit words. The CPU readback reads and
            // casts to i16 via `v as i16` (truncates high 16 bits, which are
            // always sign-extension of a 16-bit wavelet coefficient).
            // Minimum size: 1 slot * 3 * 1024 * 4 = 12288 bytes.
            let cdf53_coefficients_size = (caps.cdf53_coefficients * 4) as vk::DeviceSize;
            let (cdf53_coefficients_buffer, cdf53_coefficients_memory, cdf53_coefficients_ptr_mut) =
                alloc_host_readback_buffer_mapped::<i32>(
                    &device,
                    &mem_props,
                    cdf53_coefficients_size,
                    vk::BufferUsageFlags::STORAGE_BUFFER,
                    "cdf53 coefficients buffer",
                )?;
            g.buffer(cdf53_coefficients_buffer, cdf53_coefficients_memory, true);
            let cdf53_coefficients_ptr = cdf53_coefficients_ptr_mut as *const i32;

            // --- Idle-escalation list buffer ---
            // K = MAX_ESCALATION_PER_FRAME u32 values. HOST_VISIBLE | HOST_COHERENT.
            // CPU writes tile-idx candidates each frame before escalation dispatch.
            let cdf53_escalation_list_size = (MAX_ESCALATION_PER_FRAME as vk::DeviceSize) * 4;
            let (
                cdf53_escalation_list_buffer,
                cdf53_escalation_list_memory,
                cdf53_escalation_list_ptr,
            ) = alloc_host_buffer_mapped::<u32>(
                &device,
                &mem_props,
                cdf53_escalation_list_size,
                vk::BufferUsageFlags::STORAGE_BUFFER,
                "cdf53 escalation list buffer",
            )?;
            g.buffer(
                cdf53_escalation_list_buffer,
                cdf53_escalation_list_memory,
                true,
            );

            // --- Idle-escalation coefficients buffer ---
            // K * CDF53_TOTAL_COEFFS * size_of::<i32>() = 512 * 3072 * 4 = 6 MiB.
            // HOST_VISIBLE | HOST_COHERENT, persistently mapped for post-fence readback.
            // CPU reads escalation forward output after fence via *const i32 ptr.
            let cdf53_escalation_coefficients_size =
                (caps.escalation_coefficients * 4) as vk::DeviceSize;
            let (
                cdf53_escalation_coefficients_buffer,
                cdf53_escalation_coefficients_memory,
                cdf53_escalation_coefficients_ptr_mut,
            ) = alloc_host_readback_buffer_mapped::<i32>(
                &device,
                &mem_props,
                cdf53_escalation_coefficients_size,
                vk::BufferUsageFlags::STORAGE_BUFFER,
                "cdf53 escalation coefficients buffer",
            )?;
            g.buffer(
                cdf53_escalation_coefficients_buffer,
                cdf53_escalation_coefficients_memory,
                true,
            );
            let cdf53_escalation_coefficients_ptr =
                cdf53_escalation_coefficients_ptr_mut as *const i32;

            // --- CDF 5/3 fallback buffers (see `forward_cdf53_tiles`): same sizes
            // as the escalation pair, MAX_ESCALATION_PER_FRAME tiles per chunk.
            let (fb_list_buffer, fb_list_memory, fb_list_ptr) = alloc_host_buffer_mapped::<u32>(
                &device,
                &mem_props,
                cdf53_escalation_list_size,
                vk::BufferUsageFlags::STORAGE_BUFFER,
                "cdf53 fallback list buffer",
            )?;
            g.buffer(fb_list_buffer, fb_list_memory, true);
            let (fb_coeff_buffer, fb_coeff_memory, fb_coeff_ptr) =
                alloc_host_readback_buffer_mapped::<i32>(
                    &device,
                    &mem_props,
                    cdf53_escalation_coefficients_size,
                    vk::BufferUsageFlags::STORAGE_BUFFER,
                    "cdf53 fallback coefficients buffer",
                )?;
            g.buffer(fb_coeff_buffer, fb_coeff_memory, true);

            // --- CDF 5/3 encode outputs: payload, records and byte counter per list ---
            // The dirty list has a slot per tile of the frame, escalation and the
            // fallback chunk MAX_ESCALATION_PER_FRAME. `max_tiles = 0` still gets one slot.
            let cdf53_dirty_out = Cdf53Out::alloc(
                g,
                &device,
                &mem_props,
                (max_tiles as usize).max(1),
                "cdf53 dirty",
            )?;
            let cdf53_escalation_out = Cdf53Out::alloc(
                g,
                &device,
                &mem_props,
                MAX_ESCALATION_PER_FRAME,
                "cdf53 escalation",
            )?;
            let cdf53_fallback_out = Cdf53Out::alloc(
                g,
                &device,
                &mem_props,
                MAX_ESCALATION_PER_FRAME,
                "cdf53 fallback",
            )?;

            Ok(Buffers {
                sad_buffer,
                sad_memory,
                sad_ptr,
                caps,
                analysis_buffer,
                analysis_memory,
                analysis_ptr,
                palrle_compact_list_buffer,
                palrle_compact_list_memory,
                palrle_compact_list_ptr,
                palrle_compact_count_buffer,
                palrle_compact_count_memory,
                palrle_compact_count_ptr,
                cdf53_compact_list_buffer,
                cdf53_compact_list_memory,
                cdf53_compact_list_ptr,
                cdf53_compact_count_buffer,
                cdf53_compact_count_memory,
                cdf53_compact_count_ptr,
                palrle_indirect_args_buffer,
                palrle_indirect_args_memory,
                cdf53_dispatch_args_buffer,
                cdf53_dispatch_args_memory,
                frame_palette_set_buffer,
                frame_palette_set_memory,
                frame_palette_set_ptr,
                frame_palette_count_buffer,
                frame_palette_count_memory,
                frame_palette_count_ptr,
                hash_table_buffer,
                hash_table_memory,
                per_tile_frame_palette_id_buffer,
                per_tile_frame_palette_id_memory,
                per_tile_frame_palette_id_ptr,
                folded_into_buffer,
                folded_into_memory,
                folded_into_ptr,
                index_buffer,
                index_buffer_memory,
                index_buffer_ptr,
                cdf53_coefficients_buffer,
                cdf53_coefficients_memory,
                cdf53_coefficients_ptr,
                cdf53_escalation_list_buffer,
                cdf53_escalation_list_memory,
                cdf53_escalation_list_ptr,
                cdf53_escalation_coefficients_buffer,
                cdf53_escalation_coefficients_memory,
                cdf53_escalation_coefficients_ptr,
                fb_list_buffer,
                fb_list_memory,
                fb_list_ptr,
                fb_coeff_buffer,
                fb_coeff_memory,
                fb_coeff_ptr,
                cdf53_dirty_out,
                cdf53_escalation_out,
                cdf53_fallback_out,
            })
        }
    }

    pub(super) unsafe fn new_inner(
        max_tiles: u32,
        choice: crate::config::Cdf53RleChoice,
    ) -> Result<Self, GpuError> {
        // SAFETY: this fn takes no handle or pointer, only the tile count. It builds the
        // context, pipelines, pool and buffers through the stage fns above (each of which
        // registers what it makes in `g`, so a `?` anywhere releases everything), creates the
        // command buffer and fence from that device, and moves every object into `Self` only
        // after the last stage succeeded, at which point `g` is disarmed. The device then lives
        // until `Drop`, which waits for idle and destroys each object once.
        unsafe {
            // Every Vulkan object made below is registered here the moment it
            // exists, so a `?` anywhere releases them all, newest first.
            let mut g = SetupGuard::default();
            let VkContext {
                entry,
                instance,
                physical_device,
                queue_family_index,
                device,
                queue,
                command_pool,
                subgroup_plan,
            } = Self::create_context(&mut g, choice)?;
            pipeline_builder::fail_point("setup.pipelines")?;
            let Pipelines {
                shader_module,
                nv12_shader_module,
                analysis_shader_module,
                descriptor_set_layout,
                pipeline_layout,
                pipeline,
                nv12_descriptor_set_layout,
                nv12_pipeline_layout,
                nv12_pipeline,
                analysis_descriptor_set_layout,
                analysis_pipeline_layout,
                analysis_pipeline,
                palrle_compact_shader_module,
                palrle_compact_descriptor_set_layout,
                palrle_compact_pipeline_layout,
                palrle_compact_pipeline,
                cdf53_compact_shader_module,
                cdf53_compact_descriptor_set_layout,
                cdf53_compact_pipeline_layout,
                cdf53_compact_pipeline,
                palrle_indirect_args_shader_module,
                palrle_indirect_args_descriptor_set_layout,
                palrle_indirect_args_pipeline_layout,
                palrle_indirect_args_pipeline,
                pal_rle_index_shader_module,
                pal_rle_index_descriptor_set_layout,
                pal_rle_index_pipeline_layout,
                pal_rle_index_pipeline,
                cdf53_forward_shader_module,
                cdf53_forward_descriptor_set_layout,
                cdf53_forward_pipeline_layout,
                cdf53_forward_pipeline,
                cdf53_indirect_args_shader_module,
                cdf53_indirect_args_descriptor_set_layout,
                cdf53_indirect_args_pipeline_layout,
                cdf53_indirect_args_pipeline,
                palette_fold_shader_module,
                palette_fold_descriptor_set_layout,
                palette_fold_pipeline_layout,
                palette_fold_pipeline,
                palette_subset_fold_init_shader_module,
                palette_subset_fold_init_descriptor_set_layout,
                palette_subset_fold_init_pipeline_layout,
                palette_subset_fold_init_pipeline,
                palette_subset_fold_shader_module,
                palette_subset_fold_descriptor_set_layout,
                palette_subset_fold_pipeline_layout,
                palette_subset_fold_pipeline,
                cdf53_encode_wg,
                cdf53_encode_sg,
            } = Self::create_pipelines(device.clone(), &mut g, subgroup_plan)?;
            pipeline_builder::fail_point("setup.pool")?;
            let descriptor_pool = Self::create_descriptor_pool(device.clone(), &mut g)?;
            pipeline_builder::fail_point("setup.buffers")?;
            let Buffers {
                sad_buffer,
                sad_memory,
                sad_ptr,
                caps,
                analysis_buffer,
                analysis_memory,
                analysis_ptr,
                palrle_compact_list_buffer,
                palrle_compact_list_memory,
                palrle_compact_list_ptr,
                palrle_compact_count_buffer,
                palrle_compact_count_memory,
                palrle_compact_count_ptr,
                cdf53_compact_list_buffer,
                cdf53_compact_list_memory,
                cdf53_compact_list_ptr,
                cdf53_compact_count_buffer,
                cdf53_compact_count_memory,
                cdf53_compact_count_ptr,
                palrle_indirect_args_buffer,
                palrle_indirect_args_memory,
                cdf53_dispatch_args_buffer,
                cdf53_dispatch_args_memory,
                frame_palette_set_buffer,
                frame_palette_set_memory,
                frame_palette_set_ptr,
                frame_palette_count_buffer,
                frame_palette_count_memory,
                frame_palette_count_ptr,
                hash_table_buffer,
                hash_table_memory,
                per_tile_frame_palette_id_buffer,
                per_tile_frame_palette_id_memory,
                per_tile_frame_palette_id_ptr,
                folded_into_buffer,
                folded_into_memory,
                folded_into_ptr,
                index_buffer,
                index_buffer_memory,
                index_buffer_ptr,
                cdf53_coefficients_buffer,
                cdf53_coefficients_memory,
                cdf53_coefficients_ptr,
                cdf53_escalation_list_buffer,
                cdf53_escalation_list_memory,
                cdf53_escalation_list_ptr,
                cdf53_escalation_coefficients_buffer,
                cdf53_escalation_coefficients_memory,
                cdf53_escalation_coefficients_ptr,
                fb_list_buffer,
                fb_list_memory,
                fb_list_ptr,
                fb_coeff_buffer,
                fb_coeff_memory,
                fb_coeff_ptr,
                cdf53_dirty_out,
                cdf53_escalation_out,
                cdf53_fallback_out,
            } = Self::create_buffers(
                &mut g,
                device.clone(),
                instance.clone(),
                physical_device,
                max_tiles,
            )?;
            pipeline_builder::fail_point("setup.frame_sync")?;

            // Persistent per-frame command buffer + fence (see begin_frame_cmd).
            let frame_cmd = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(command_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            let frame_fence = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            g.fence(frame_fence);
            pipeline_builder::fail_point("setup.done")?;

            let this = Self {
                id: NEXT_PROCESSOR_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                generation: 0,
                caps,
                _entry: entry,
                instance,
                physical_device,
                device,
                queue,
                queue_family_index,
                command_pool,
                frame_cmd,
                frame_fence,
                frame_fence_pending: std::cell::Cell::new(false),
                sad: ComputeStage {
                    module: shader_module,
                    pipeline,
                    layout: pipeline_layout,
                    dsl: descriptor_set_layout,
                },
                nv12: ComputeStage {
                    module: nv12_shader_module,
                    pipeline: nv12_pipeline,
                    layout: nv12_pipeline_layout,
                    dsl: nv12_descriptor_set_layout,
                },
                analysis: ComputeStage {
                    module: analysis_shader_module,
                    pipeline: analysis_pipeline,
                    layout: analysis_pipeline_layout,
                    dsl: analysis_descriptor_set_layout,
                },
                analysis_buf: HostBuffer {
                    buffer: analysis_buffer,
                    memory: analysis_memory,
                    ptr: analysis_ptr,
                },
                palrle_compact: ComputeStage {
                    module: palrle_compact_shader_module,
                    pipeline: palrle_compact_pipeline,
                    layout: palrle_compact_pipeline_layout,
                    dsl: palrle_compact_descriptor_set_layout,
                },
                palrle_compact_list: HostBuffer {
                    buffer: palrle_compact_list_buffer,
                    memory: palrle_compact_list_memory,
                    ptr: palrle_compact_list_ptr,
                },
                palrle_compact_count: HostBuffer {
                    buffer: palrle_compact_count_buffer,
                    memory: palrle_compact_count_memory,
                    ptr: palrle_compact_count_ptr,
                },
                cdf53_compact: ComputeStage {
                    module: cdf53_compact_shader_module,
                    pipeline: cdf53_compact_pipeline,
                    layout: cdf53_compact_pipeline_layout,
                    dsl: cdf53_compact_descriptor_set_layout,
                },
                cdf53_compact_list_buffer,
                cdf53_compact_list_memory,
                cdf53_compact_list_ptr: cdf53_compact_list_ptr as *const u32,
                cdf53_compact_count_buffer,
                cdf53_compact_count_memory,
                cdf53_compact_count_ptr: cdf53_compact_count_ptr as *const u32,
                cdf53_dispatch_args: HostBuffer {
                    buffer: cdf53_dispatch_args_buffer,
                    memory: cdf53_dispatch_args_memory,
                    ptr: std::ptr::null_mut(),
                },
                cdf53_indirect_args: ComputeStage {
                    module: cdf53_indirect_args_shader_module,
                    pipeline: cdf53_indirect_args_pipeline,
                    layout: cdf53_indirect_args_pipeline_layout,
                    dsl: cdf53_indirect_args_descriptor_set_layout,
                },
                cdf53_coefficients_buffer,
                cdf53_coefficients_memory,
                cdf53_coefficients_ptr,
                cdf53_escalation_list: HostBuffer {
                    buffer: cdf53_escalation_list_buffer,
                    memory: cdf53_escalation_list_memory,
                    ptr: cdf53_escalation_list_ptr,
                },
                cdf53_escalation_coefficients_buffer,
                cdf53_escalation_coefficients_memory,
                cdf53_escalation_coefficients_ptr,
                cdf53_fallback_list: HostBuffer {
                    buffer: fb_list_buffer,
                    memory: fb_list_memory,
                    ptr: fb_list_ptr,
                },
                cdf53_fallback_coefficients: HostBuffer {
                    buffer: fb_coeff_buffer,
                    memory: fb_coeff_memory,
                    ptr: fb_coeff_ptr,
                },
                cdf53_forward: ComputeStage {
                    module: cdf53_forward_shader_module,
                    pipeline: cdf53_forward_pipeline,
                    layout: cdf53_forward_pipeline_layout,
                    dsl: cdf53_forward_descriptor_set_layout,
                },
                cdf53_dirty_out,
                cdf53_escalation_out,
                cdf53_fallback_out,
                cdf53_encode_wg,
                cdf53_encode_sg,
                cdf53_subgroup_plan: subgroup_plan,
                // Chosen by the self-test in `with_cdf53_rle`; until then the variant every
                // device that got this far can run.
                cdf53_encoder: Cdf53Encoder::Workgroup,
                palrle_indirect_args: ComputeStage {
                    module: palrle_indirect_args_shader_module,
                    pipeline: palrle_indirect_args_pipeline,
                    layout: palrle_indirect_args_pipeline_layout,
                    dsl: palrle_indirect_args_descriptor_set_layout,
                },
                palrle_indirect_args_buf: HostBuffer {
                    buffer: palrle_indirect_args_buffer,
                    memory: palrle_indirect_args_memory,
                    ptr: std::ptr::null_mut(),
                },
                palette_fold: ComputeStage {
                    module: palette_fold_shader_module,
                    pipeline: palette_fold_pipeline,
                    layout: palette_fold_pipeline_layout,
                    dsl: palette_fold_descriptor_set_layout,
                },
                frame_palette_set: HostBuffer {
                    buffer: frame_palette_set_buffer,
                    memory: frame_palette_set_memory,
                    ptr: frame_palette_set_ptr,
                },
                frame_palette_count: HostBuffer {
                    buffer: frame_palette_count_buffer,
                    memory: frame_palette_count_memory,
                    ptr: frame_palette_count_ptr,
                },
                hash_table: HostBuffer {
                    buffer: hash_table_buffer,
                    memory: hash_table_memory,
                    ptr: std::ptr::null_mut(),
                },
                per_tile_frame_palette_id: HostBuffer {
                    buffer: per_tile_frame_palette_id_buffer,
                    memory: per_tile_frame_palette_id_memory,
                    ptr: per_tile_frame_palette_id_ptr,
                },
                palette_subset_fold_init: ComputeStage {
                    module: palette_subset_fold_init_shader_module,
                    pipeline: palette_subset_fold_init_pipeline,
                    layout: palette_subset_fold_init_pipeline_layout,
                    dsl: palette_subset_fold_init_descriptor_set_layout,
                },
                palette_subset_fold: ComputeStage {
                    module: palette_subset_fold_shader_module,
                    pipeline: palette_subset_fold_pipeline,
                    layout: palette_subset_fold_pipeline_layout,
                    dsl: palette_subset_fold_descriptor_set_layout,
                },
                folded_into: HostBuffer {
                    buffer: folded_into_buffer,
                    memory: folded_into_memory,
                    ptr: folded_into_ptr,
                },
                pal_rle_index: ComputeStage {
                    module: pal_rle_index_shader_module,
                    pipeline: pal_rle_index_pipeline,
                    layout: pal_rle_index_pipeline_layout,
                    dsl: pal_rle_index_descriptor_set_layout,
                },
                index: HostBuffer {
                    buffer: index_buffer,
                    memory: index_buffer_memory,
                    ptr: index_buffer_ptr,
                },
                descriptor_pool,
                prev_image: None,
                upload: None,
                damage_baseline: false,
                #[cfg(test)]
                probe: Default::default(),
                sad_buf: HostBuffer {
                    buffer: sad_buffer,
                    memory: sad_memory,
                    ptr: sad_ptr,
                },
                max_tiles,
                nv12_buffer: None,
                last_width: 0,
                last_height: 0,
                force_all_dirty_remaining: 0,
                last_ingest: None,
                staged_escalation_count: 0,
            };
            // Ownership of every object above has moved into `this`.
            g.disarm();
            Ok(this)
        }
    }
}

impl Cdf53Out {
    /// The three buffers of one CDF 5/3 encode list with `slots` tiles, each
    /// registered in `g` as it is made. The payload and the records are read in
    /// bulk, so they take cached memory when there is some; the byte counter is
    /// the allocator and usage `cdf53_compact_count` has (`TRANSFER_DST` for the
    /// fill that zeroes it before each dispatch).
    ///
    /// # Safety
    /// `device` is live and `mem_props` are its physical device's.
    unsafe fn alloc(
        g: &mut SetupGuard,
        device: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        slots: usize,
        label: &str,
    ) -> Result<Self, GpuError> {
        // SAFETY: the caller's contract (`# Safety`) is the allocators'. Each buffer is
        // registered in `g` the moment it exists, so a `?` releases the ones before it.
        unsafe {
            let (payload_buffer, payload_memory, payload_ptr) =
                alloc_host_readback_buffer_mapped::<u8>(
                    device,
                    mem_props,
                    (slots * MAX_TILE_PAYLOAD) as vk::DeviceSize,
                    vk::BufferUsageFlags::STORAGE_BUFFER,
                    &format!("{label} payload buffer"),
                )?;
            g.buffer(payload_buffer, payload_memory, true);
            let (records_buffer, records_memory, records_ptr) =
                alloc_host_readback_buffer_mapped::<u32>(
                    device,
                    mem_props,
                    (slots * RECORD_WORDS * 4) as vk::DeviceSize,
                    vk::BufferUsageFlags::STORAGE_BUFFER,
                    &format!("{label} records buffer"),
                )?;
            g.buffer(records_buffer, records_memory, true);
            let (used_buffer, used_memory, used_ptr) = alloc_host_readback_buffer_mapped::<u32>(
                device,
                mem_props,
                4,
                vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_DST,
                &format!("{label} used buffer"),
            )?;
            g.buffer(used_buffer, used_memory, true);
            Ok(Self {
                payload: HostBuffer {
                    buffer: payload_buffer,
                    memory: payload_memory,
                    ptr: payload_ptr,
                },
                records: HostBuffer {
                    buffer: records_buffer,
                    memory: records_memory,
                    ptr: records_ptr,
                },
                used: HostBuffer {
                    buffer: used_buffer,
                    memory: used_memory,
                    ptr: used_ptr,
                },
                slots,
                #[cfg(test)]
                cap_limit: None,
            })
        }
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    #[test]
    fn pool_sizes_follow_the_stage_binding_table() {
        assert_eq!(POOL_NEED, (8, 39, 14));
        assert_eq!(
            (POOL_STORAGE_IMAGES, POOL_STORAGE_BUFFERS, POOL_MAX_SETS),
            (9, 39, 17)
        );
        assert!(POOL_STORAGE_IMAGES >= POOL_NEED.0);
        assert!(POOL_STORAGE_BUFFERS >= POOL_NEED.1);
        assert!(POOL_MAX_SETS >= POOL_NEED.2);
    }
}

/// What the device-selection policy needs to know about one Vulkan device.
#[derive(Debug, Clone)]
pub(super) struct DeviceCandidate {
    pub name: String,
    pub device_type: vk::PhysicalDeviceType,
    /// Has `VK_KHR_external_memory_fd` and `VK_EXT_external_memory_dma_buf`,
    /// and speaks Vulkan 1.1 or later.
    pub has_dmabuf_import: bool,
}

/// Pick the device to run on, or say why there is none.
///
/// The first device that can import DMA-BUFs and is not a software
/// rasteriser. A `PhysicalDeviceType::CPU` device (llvmpipe, SwiftShader) is
/// refused even if it advertises the extensions: the server has no software
/// path by decision, and a CPU Vulkan device would be one at runtime, silently.
/// The error names what was found, so a host with only llvmpipe says so.
pub(super) fn choose_device(candidates: &[DeviceCandidate]) -> Result<usize, GpuError> {
    if let Some(i) = candidates
        .iter()
        .position(|c| c.has_dmabuf_import && c.device_type != vk::PhysicalDeviceType::CPU)
    {
        return Ok(i);
    }
    // Test builds only: a software device is the last resort when there is no
    // real GPU. The literal below is what ci-local greps the release binary for
    // (it must not be there) and the test-server image build greps for (it must).
    #[cfg(feature = "allow-software-vulkan")]
    if let Some(i) = candidates
        .iter()
        .position(|c| c.has_dmabuf_import && c.device_type == vk::PhysicalDeviceType::CPU)
    {
        tracing::warn!(
            device = %candidates[i].name,
            "software Vulkan permitted (test build)"
        );
        return Ok(i);
    }
    let software: Vec<&str> = candidates
        .iter()
        .filter(|c| c.device_type == vk::PhysicalDeviceType::CPU)
        .map(|c| c.name.as_str())
        .collect();
    if !software.is_empty() {
        return Err(GpuError::NoDevice(format!(
            "only a software Vulkan device was found ({}); a real GPU is required",
            software.join(", ")
        )));
    }
    let found: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
    Err(GpuError::NoDevice(format!(
        "no Vulkan device supports DMA-BUF import (found: {})",
        found.join(", ")
    )))
}

#[cfg(test)]
mod choose_device_tests {
    use super::*;

    fn dev(name: &str, ty: vk::PhysicalDeviceType, dmabuf: bool) -> DeviceCandidate {
        DeviceCandidate {
            name: name.into(),
            device_type: ty,
            has_dmabuf_import: dmabuf,
        }
    }
    const GPU: vk::PhysicalDeviceType = vk::PhysicalDeviceType::DISCRETE_GPU;
    const CPU: vk::PhysicalDeviceType = vk::PhysicalDeviceType::CPU;

    #[test]
    fn a_real_gpu_with_dmabuf_import_is_chosen() {
        assert_eq!(choose_device(&[dev("RX 480", GPU, true)]).ok(), Some(0));
    }

    /// The case that mattered: llvmpipe advertises the DMA-BUF extensions, so
    /// without a type check it would be taken as the GPU.
    #[cfg(not(feature = "allow-software-vulkan"))]
    #[test]
    fn llvmpipe_is_refused_even_though_it_has_the_extensions() {
        let err = choose_device(&[dev("llvmpipe (LLVM 20.1.2, 256 bits)", CPU, true)])
            .expect_err("a CPU device must not be chosen");
        assert!(matches!(err, GpuError::NoDevice(_)), "{err:?}");
        let err = err.to_string();
        assert!(err.contains("software"), "{err}");
        assert!(
            err.contains("llvmpipe"),
            "the error names the device: {err}"
        );
    }

    /// With the test-build feature a software device is the last resort, and a
    /// real GPU is still preferred.
    #[cfg(feature = "allow-software-vulkan")]
    #[test]
    fn llvmpipe_is_accepted_only_as_a_last_resort() {
        assert_eq!(
            choose_device(&[dev("llvmpipe (LLVM 20.1.2, 256 bits)", CPU, true)]).ok(),
            Some(0)
        );
        assert_eq!(
            choose_device(&[dev("llvmpipe", CPU, true), dev("RX 480", GPU, true)]).ok(),
            Some(1)
        );
        // Still needs the DMA-BUF extensions.
        assert!(choose_device(&[dev("llvmpipe", CPU, false)]).is_err());
    }

    #[test]
    fn a_real_gpu_is_preferred_over_an_earlier_software_device() {
        let c = [dev("llvmpipe", CPU, true), dev("RX 480", GPU, true)];
        assert_eq!(choose_device(&c).ok(), Some(1));
    }

    #[test]
    fn a_gpu_without_dmabuf_import_is_not_chosen() {
        let err = choose_device(&[dev("old gpu", GPU, false)]).expect_err("no import");
        assert!(matches!(err, GpuError::NoDevice(_)), "{err:?}");
        let err = err.to_string();
        assert!(err.contains("DMA-BUF"), "{err}");
        assert!(err.contains("old gpu"), "{err}");
    }
}
