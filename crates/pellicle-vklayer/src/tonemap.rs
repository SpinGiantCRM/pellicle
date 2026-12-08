//! HDR swapchains (HDR10/PQ, scRGB) are tone-mapped to SDR sRGB by a small
//! compute shader before the export copy, so recordings look right on either
//! encoder. See `shaders/tonemap.comp`.

use ash::vk;

use crate::DeviceData;

const SPIRV: &[u8] = include_bytes!("../shaders/tonemap.spv");
const INTER_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Pq = 0,
    ScRgb = 1,
}

impl Mode {
    /// The tone-mapping a swapchain needs, if it's HDR. `<ENV>_TEST_HDR=pq|scrgb`
    /// forces it (tests run it on SDR swapchains with known values).
    pub fn of(space: vk::ColorSpaceKHR) -> Option<Self> {
        match pellicle_gamecap::brand::var_os("TEST_HDR")
            .and_then(|v| v.into_string().ok())
            .as_deref()
        {
            Some("pq") => return Some(Self::Pq),
            Some("scrgb") => return Some(Self::ScRgb),
            _ => {}
        }
        match space {
            vk::ColorSpaceKHR::HDR10_ST2084_EXT => Some(Self::Pq),
            vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT => Some(Self::ScRgb),
            _ => None,
        }
    }
}

/// Device-wide pieces, made on first use.
pub struct Pipeline {
    sampler: vk::Sampler,
    dsl: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
}

impl Pipeline {
    pub fn new(d: &DeviceData) -> Result<Self, vk::Result> {
        let dev = &d.fns;
        unsafe {
            let words = ash::util::read_spv(&mut std::io::Cursor::new(SPIRV))
                .map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)?;
            let module = dev
                .create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)?;
            let sampler = dev.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::NEAREST)
                    .min_filter(vk::Filter::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;
            let bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ];
            let dsl = dev.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let ranges = [vk::PushConstantRange::default()
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
                .size(4)];
            let layouts = [dsl];
            let layout = dev.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&layouts)
                    .push_constant_ranges(&ranges),
                None,
            )?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"main");
            let pipeline = dev
                .create_compute_pipelines(
                    vk::PipelineCache::null(),
                    &[vk::ComputePipelineCreateInfo::default()
                        .stage(stage)
                        .layout(layout)],
                    None,
                )
                .map_err(|(_, e)| e)?[0];
            dev.destroy_shader_module(module, None);
            Ok(Self {
                sampler,
                dsl,
                layout,
                pipeline,
            })
        }
    }

    pub fn destroy(&self, d: &DeviceData) {
        let dev = &d.fns;
        unsafe {
            dev.destroy_pipeline(self.pipeline, None);
            dev.destroy_pipeline_layout(self.layout, None);
            dev.destroy_descriptor_set_layout(self.dsl, None);
            dev.destroy_sampler(self.sampler, None);
        }
    }
}

/// Per-swapchain pieces: a view of each swapchain image, the SDR image the
/// shader writes, and a descriptor set per swapchain image.
pub struct Chain {
    pub mode: Mode,
    views: Vec<vk::ImageView>,
    pub inter: vk::Image,
    inter_mem: vk::DeviceMemory,
    inter_view: vk::ImageView,
    pool: vk::DescriptorPool,
    sets: Vec<vk::DescriptorSet>,
}

fn color() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    }
}

impl Chain {
    pub fn new(
        d: &DeviceData,
        p: &Pipeline,
        mode: Mode,
        images: &[vk::Image],
        format: vk::Format,
        extent: vk::Extent2D,
    ) -> Result<Self, vk::Result> {
        let dev = &d.fns;
        unsafe {
            let mut me = Self {
                mode,
                views: Vec::new(),
                inter: vk::Image::null(),
                inter_mem: vk::DeviceMemory::null(),
                inter_view: vk::ImageView::null(),
                pool: vk::DescriptorPool::null(),
                sets: Vec::new(),
            };
            let r = (|| -> Result<(), vk::Result> {
                for img in images {
                    me.views.push(
                        dev.create_image_view(
                            &vk::ImageViewCreateInfo::default()
                                .image(*img)
                                .view_type(vk::ImageViewType::TYPE_2D)
                                .format(format)
                                .subresource_range(color()),
                            None,
                        )?,
                    );
                }
                me.inter = dev.create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(INTER_FORMAT)
                        .extent(vk::Extent3D {
                            width: extent.width,
                            height: extent.height,
                            depth: 1,
                        })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(vk::ImageUsageFlags::STORAGE | vk::ImageUsageFlags::TRANSFER_SRC)
                        .initial_layout(vk::ImageLayout::UNDEFINED),
                    None,
                )?;
                let req = dev.get_image_memory_requirements(me.inter);
                let mp = d
                    .instance
                    .fns
                    .get_physical_device_memory_properties(d.physical);
                let mt = (0..mp.memory_type_count)
                    .find(|i| {
                        req.memory_type_bits & (1 << i) != 0
                            && mp.memory_types[*i as usize]
                                .property_flags
                                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                    })
                    .ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
                me.inter_mem = dev.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(mt),
                    None,
                )?;
                dev.bind_image_memory(me.inter, me.inter_mem, 0)?;
                me.inter_view = dev.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(me.inter)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(INTER_FORMAT)
                        .subresource_range(color()),
                    None,
                )?;
                let n = images.len() as u32;
                let sizes = [
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                        descriptor_count: n,
                    },
                    vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::STORAGE_IMAGE,
                        descriptor_count: n,
                    },
                ];
                me.pool = dev.create_descriptor_pool(
                    &vk::DescriptorPoolCreateInfo::default()
                        .max_sets(n)
                        .pool_sizes(&sizes),
                    None,
                )?;
                let layouts = vec![p.dsl; images.len()];
                me.sets = dev.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(me.pool)
                        .set_layouts(&layouts),
                )?;
                for (set, view) in me.sets.iter().zip(&me.views) {
                    let src = [vk::DescriptorImageInfo::default()
                        .sampler(p.sampler)
                        .image_view(*view)
                        .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
                    let dst = [vk::DescriptorImageInfo::default()
                        .image_view(me.inter_view)
                        .image_layout(vk::ImageLayout::GENERAL)];
                    dev.update_descriptor_sets(
                        &[
                            vk::WriteDescriptorSet::default()
                                .dst_set(*set)
                                .dst_binding(0)
                                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                                .image_info(&src),
                            vk::WriteDescriptorSet::default()
                                .dst_set(*set)
                                .dst_binding(1)
                                .descriptor_type(vk::DescriptorType::STORAGE_IMAGE)
                                .image_info(&dst),
                        ],
                        &[],
                    );
                }
                Ok(())
            })();
            match r {
                Ok(()) => Ok(me),
                Err(e) => {
                    me.destroy(d);
                    Err(e)
                }
            }
        }
    }

    pub fn destroy(&self, d: &DeviceData) {
        let dev = &d.fns;
        unsafe {
            if self.pool != vk::DescriptorPool::null() {
                dev.destroy_descriptor_pool(self.pool, None);
            }
            dev.destroy_image_view(self.inter_view, None);
            dev.destroy_image(self.inter, None);
            dev.free_memory(self.inter_mem, None);
            for v in &self.views {
                dev.destroy_image_view(*v, None);
            }
        }
    }

    /// Tone-map swapchain image `index` into `self.inter`, leaving the
    /// swapchain image ready to present and `inter` ready to be read by a
    /// transfer.
    pub fn record(
        &self,
        d: &DeviceData,
        p: &Pipeline,
        cmd: vk::CommandBuffer,
        index: usize,
        src: vk::Image,
        extent: vk::Extent2D,
    ) {
        let dev = &d.fns;
        unsafe {
            let pre = [
                vk::ImageMemoryBarrier::default()
                    .image(src)
                    .subresource_range(color())
                    .old_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED),
                vk::ImageMemoryBarrier::default()
                    .image(self.inter)
                    .subresource_range(color())
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .dst_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED),
            ];
            dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &pre,
            );
            dev.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, p.pipeline);
            dev.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                p.layout,
                0,
                &[self.sets[index]],
                &[],
            );
            dev.cmd_push_constants(
                cmd,
                p.layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                &(self.mode as u32).to_ne_bytes(),
            );
            dev.cmd_dispatch(
                cmd,
                extent.width.div_ceil(16),
                extent.height.div_ceil(16),
                1,
            );
            let post = [
                vk::ImageMemoryBarrier::default()
                    .image(src)
                    .subresource_range(color())
                    .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .src_access_mask(vk::AccessFlags::SHADER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED),
                vk::ImageMemoryBarrier::default()
                    .image(self.inter)
                    .subresource_range(color())
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED),
            ];
            dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::TRANSFER | vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &post,
            );
        }
    }
}
