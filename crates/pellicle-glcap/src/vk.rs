//! The Vulkan half of capture: a small device of the shim's own on the game's
//! GPU (matched by UUID), which allocates the images GL and the recorder
//! share and converts between them.
//!
//! Per captured window:
//! - a staging image (RGBA8, opaque fd) that GL imports and blits into;
//! - a few export images (BGRA8, made like the Vulkan layer's: opaque memory
//!   for NVENC, DRM-modifier DMA-BUFs for VA-API) that go to the recorder.
//!
//! Per frame: wait for GL's semaphore, blit staging into a free export image
//! (the blit swaps RGBA to BGRA), then signal a sync file for the recorder and
//! a semaphore GL waits on before it writes the staging image again. Nothing
//! here waits on the CPU except teardown.

use std::ffi::CStr;
use std::os::fd::{FromRawFd, OwnedFd};

use ash::vk;
use pellicle_gamecap::{Config, MemoryKind, PlaneLayout};

use crate::log;

pub const SLOTS: usize = 3;
const STAGING_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
const EXPORT_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

const REQUIRED: [&CStr; 2] = [
    ash::khr::external_memory_fd::NAME,
    ash::khr::external_semaphore_fd::NAME,
];
const DMABUF: [&CStr; 3] = [
    ash::ext::external_memory_dma_buf::NAME,
    ash::ext::image_drm_format_modifier::NAME,
    ash::khr::image_format_list::NAME,
];

pub struct Gpu {
    _entry: ash::Entry,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    family: u32,
    pool: vk::CommandPool,
    mem_fd: ash::khr::external_memory_fd::Device,
    sem_fd: ash::khr::external_semaphore_fd::Device,
    drm_mod: Option<ash::ext::image_drm_format_modifier::Device>,
    foreign: bool,
    /// The GPU's render node (major, minor), (0, 0) if unknown.
    pub render: (u32, u32),
    pub name: String,
}

fn extensions(instance: &ash::Instance, pd: vk::PhysicalDevice) -> Vec<String> {
    unsafe { instance.enumerate_device_extension_properties(pd) }
        .unwrap_or_default()
        .iter()
        .filter_map(|e| {
            e.extension_name_as_c_str()
                .ok()
                .map(|s| s.to_string_lossy().into_owned())
        })
        .collect()
}

impl Gpu {
    /// Open the Vulkan device behind GL's `device_uuid` (and the same driver).
    pub fn open(device_uuid: [u8; 16], driver_uuid: [u8; 16]) -> Result<Self, String> {
        let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("no Vulkan: {e}"))?;
        let name = std::ffi::CString::new(format!("{}-gl", pellicle_gamecap::brand::NAME))
            .unwrap_or_default();
        let app = vk::ApplicationInfo::default()
            .application_name(&name)
            .api_version(vk::API_VERSION_1_1);
        let instance = unsafe {
            entry.create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )
        }
        .map_err(|e| format!("Vulkan instance: {e:?}"))?;
        match Self::open_on(entry.clone(), &instance, device_uuid, driver_uuid) {
            Ok(g) => Ok(g),
            Err(e) => {
                unsafe { instance.destroy_instance(None) };
                Err(e)
            }
        }
    }

    fn open_on(
        entry: ash::Entry,
        instance: &ash::Instance,
        device_uuid: [u8; 16],
        driver_uuid: [u8; 16],
    ) -> Result<Self, String> {
        let pds = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| format!("Vulkan devices: {e:?}"))?;
        let mut found = None;
        for pd in pds {
            let mut id = vk::PhysicalDeviceIDProperties::default();
            let mut p = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
            unsafe { instance.get_physical_device_properties2(pd, &mut p) };
            let props = p.properties;
            if props.api_version < vk::API_VERSION_1_1 || id.device_uuid != device_uuid {
                continue;
            }
            let name = props
                .device_name_as_c_str()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if id.driver_uuid != driver_uuid {
                return Err(format!(
                    "{name}: GL and Vulkan drivers differ, so they can't share memory"
                ));
            }
            found = Some((pd, name));
            break;
        }
        let Some((physical, name)) = found else {
            return Err("no Vulkan device matches the GL context's GPU".into());
        };
        let have = extensions(instance, physical);
        let has = |n: &CStr| have.iter().any(|h| h.as_bytes() == n.to_bytes());
        if let Some(m) = REQUIRED.iter().find(|n| !has(n)) {
            return Err(format!("{name} lacks {}", m.to_string_lossy()));
        }
        let mut enable: Vec<&CStr> = REQUIRED.to_vec();
        let dmabuf = DMABUF.iter().all(|n| has(n));
        if dmabuf {
            enable.extend(DMABUF);
        }
        let foreign = has(ash::ext::queue_family_foreign::NAME);
        if foreign {
            enable.push(ash::ext::queue_family_foreign::NAME);
        }
        let family = unsafe { instance.get_physical_device_queue_family_properties(physical) }
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .ok_or("no graphics queue")? as u32;
        let mut render = (0, 0);
        if has(ash::ext::physical_device_drm::NAME) {
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut p = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
            unsafe { instance.get_physical_device_properties2(physical, &mut p) };
            if drm.has_render != 0 {
                render = (drm.render_major as u32, drm.render_minor as u32);
            }
        }
        let names: Vec<*const std::ffi::c_char> = enable.iter().map(|n| n.as_ptr()).collect();
        let prio = [1.0f32];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&prio)];
        let device = unsafe {
            instance.create_device(
                physical,
                &vk::DeviceCreateInfo::default()
                    .queue_create_infos(&queues)
                    .enabled_extension_names(&names),
                None,
            )
        }
        .map_err(|e| format!("Vulkan device: {e:?}"))?;
        let queue = unsafe { device.get_device_queue(family, 0) };
        let pool = match unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        } {
            Ok(p) => p,
            Err(e) => {
                unsafe { device.destroy_device(None) };
                return Err(format!("command pool: {e:?}"));
            }
        };
        Ok(Self {
            mem_fd: ash::khr::external_memory_fd::Device::new(instance, &device),
            sem_fd: ash::khr::external_semaphore_fd::Device::new(instance, &device),
            drm_mod: dmabuf
                .then(|| ash::ext::image_drm_format_modifier::Device::new(instance, &device)),
            _entry: entry,
            instance: instance.clone(),
            physical,
            device,
            queue,
            family,
            pool,
            foreign,
            render,
            name,
        })
    }

    fn memory_type(&self, bits: u32) -> Option<u32> {
        let mp = unsafe {
            self.instance
                .get_physical_device_memory_properties(self.physical)
        };
        (0..mp.memory_type_count).find(|i| {
            bits & (1 << i) != 0
                && mp.memory_types[*i as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        })
    }

    /// DRM modifiers (with plane counts) we can blit into as EXPORT_FORMAT
    /// that the recorder imports, in the recorder's order of preference.
    fn modifiers(&self, wanted: &[u64]) -> Vec<(u64, u32)> {
        let need = vk::FormatFeatureFlags::TRANSFER_DST | vk::FormatFeatureFlags::BLIT_DST;
        unsafe {
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
            let mut fp = vk::FormatProperties2::default().push_next(&mut list);
            self.instance.get_physical_device_format_properties2(
                self.physical,
                EXPORT_FORMAT,
                &mut fp,
            );
            let mut props = vec![
                vk::DrmFormatModifierPropertiesEXT::default();
                list.drm_format_modifier_count as usize
            ];
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
                .drm_format_modifier_properties(&mut props);
            let mut fp = vk::FormatProperties2::default().push_next(&mut list);
            self.instance.get_physical_device_format_properties2(
                self.physical,
                EXPORT_FORMAT,
                &mut fp,
            );
            wanted
                .iter()
                .filter_map(|w| {
                    props
                        .iter()
                        .find(|p| {
                            p.drm_format_modifier == *w
                                && p.drm_format_modifier_tiling_features.contains(need)
                        })
                        .map(|p| (p.drm_format_modifier, p.drm_format_modifier_plane_count))
                })
                .collect()
        }
    }

    /// A dedicated, exportable allocation for `image`, bound.
    fn bind_exportable(
        &self,
        image: vk::Image,
        handle: vk::ExternalMemoryHandleTypeFlags,
    ) -> Result<(vk::DeviceMemory, u64), vk::Result> {
        let dev = &self.device;
        unsafe {
            let req = dev.get_image_memory_requirements(image);
            let mt = self
                .memory_type(req.memory_type_bits)
                .ok_or(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)?;
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(handle);
            let mem = dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(mt)
                    .push_next(&mut dedicated)
                    .push_next(&mut export),
                None,
            )?;
            if let Err(e) = dev.bind_image_memory(image, mem, 0) {
                dev.free_memory(mem, None);
                return Err(e);
            }
            Ok((mem, req.size))
        }
    }

    fn semaphore(
        &self,
        handle: vk::ExternalSemaphoreHandleTypeFlags,
    ) -> Result<vk::Semaphore, vk::Result> {
        let mut es = vk::ExportSemaphoreCreateInfo::default().handle_types(handle);
        unsafe {
            self.device
                .create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut es), None)
        }
    }

    fn memory_fd(
        &self,
        mem: vk::DeviceMemory,
        handle: vk::ExternalMemoryHandleTypeFlags,
    ) -> Result<OwnedFd, vk::Result> {
        let fd = unsafe {
            self.mem_fd.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(mem)
                    .handle_type(handle),
            )
        }?;
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn semaphore_fd(
        &self,
        sem: vk::Semaphore,
        handle: vk::ExternalSemaphoreHandleTypeFlags,
    ) -> Result<OwnedFd, vk::Result> {
        let fd = unsafe {
            self.sem_fd.get_semaphore_fd(
                &vk::SemaphoreGetFdInfoKHR::default()
                    .semaphore(sem)
                    .handle_type(handle),
            )
        }?;
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// Make one window's images for the recorder's `cfg`. Returns the chain,
    /// the fds GL imports and what the recorder is told (its fds included).
    pub fn chain(
        &self,
        width: u32,
        height: u32,
        cfg: &Config,
    ) -> Result<(Chain, crate::gl::Handles, Export), String> {
        let mut c = Chain {
            width,
            height,
            staging: vk::Image::null(),
            staging_mem: vk::DeviceMemory::null(),
            to_vk: vk::Semaphore::null(),
            from_vk: vk::Semaphore::null(),
            slots: Vec::new(),
        };
        match self.fill_chain(&mut c, cfg) {
            Ok((h, e)) => Ok((c, h, e)),
            Err(e) => {
                self.free(c);
                Err(e)
            }
        }
    }

    fn fill_chain(
        &self,
        c: &mut Chain,
        cfg: &Config,
    ) -> Result<(crate::gl::Handles, Export), String> {
        let dev = &self.device;
        let extent = vk::Extent3D {
            width: c.width,
            height: c.height,
            depth: 1,
        };
        let opaque = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
        // Staging: what GL renders into, kept in this process.
        let handles = unsafe {
            let mut ext = vk::ExternalMemoryImageCreateInfo::default().handle_types(opaque);
            c.staging = dev
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(STAGING_FORMAT)
                        .extent(extent)
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(
                            vk::ImageUsageFlags::COLOR_ATTACHMENT
                                | vk::ImageUsageFlags::SAMPLED
                                | vk::ImageUsageFlags::TRANSFER_SRC
                                | vk::ImageUsageFlags::TRANSFER_DST,
                        )
                        .initial_layout(vk::ImageLayout::UNDEFINED)
                        .push_next(&mut ext),
                    None,
                )
                .map_err(|e| format!("staging image: {e:?}"))?;
            let (mem, size) = self
                .bind_exportable(c.staging, opaque)
                .map_err(|e| format!("staging memory: {e:?}"))?;
            c.staging_mem = mem;
            let sem = vk::ExternalSemaphoreHandleTypeFlags::OPAQUE_FD;
            c.to_vk = self
                .semaphore(sem)
                .map_err(|e| format!("semaphore: {e:?}"))?;
            c.from_vk = self
                .semaphore(sem)
                .map_err(|e| format!("semaphore: {e:?}"))?;
            crate::gl::Handles {
                memory: self
                    .memory_fd(mem, opaque)
                    .map_err(|e| format!("staging fd: {e:?}"))?,
                memory_size: size,
                to_vk: self
                    .semaphore_fd(c.to_vk, sem)
                    .map_err(|e| format!("semaphore fd: {e:?}"))?,
                from_vk: self
                    .semaphore_fd(c.from_vk, sem)
                    .map_err(|e| format!("semaphore fd: {e:?}"))?,
            }
        };

        // Export images, as the recorder asked.
        let modifier = match cfg.kind {
            MemoryKind::Opaque => None,
            MemoryKind::DmaBuf => {
                if self.drm_mod.is_none() {
                    return Err("recorder wants DMA-BUF, the GPU can't export it".into());
                }
                Some(
                    *self
                        .modifiers(&cfg.modifiers)
                        .first()
                        .ok_or("no image layout both sides support")?,
                )
            }
        };
        let handle = match cfg.kind {
            MemoryKind::Opaque => opaque,
            MemoryKind::DmaBuf => vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
        };
        let mut fds = Vec::new();
        let mut planes = Vec::new();
        let mut size = 0;
        let mut chosen = DRM_FORMAT_MOD_INVALID;
        for _ in 0..SLOTS {
            let mut slot = Slot {
                image: vk::Image::null(),
                mem: vk::DeviceMemory::null(),
                cmd: vk::CommandBuffer::null(),
                fence: vk::Fence::null(),
                ready: vk::Semaphore::null(),
                out: false,
                used: false,
            };
            let r = (|| -> Result<(), vk::Result> {
                unsafe {
                    let mods = [modifier.map(|m| m.0).unwrap_or(0)];
                    let mut mod_list = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
                        .drm_format_modifiers(&mods);
                    let mut ext = vk::ExternalMemoryImageCreateInfo::default().handle_types(handle);
                    let mut ici = vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(EXPORT_FORMAT)
                        .extent(extent)
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(vk::ImageUsageFlags::TRANSFER_DST)
                        .initial_layout(vk::ImageLayout::UNDEFINED)
                        .push_next(&mut ext);
                    if modifier.is_some() {
                        ici = ici
                            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                            .push_next(&mut mod_list);
                    }
                    slot.image = dev.create_image(&ici, None)?;
                    let (mem, sz) = self.bind_exportable(slot.image, handle)?;
                    slot.mem = mem;
                    size = sz;
                    slot.fence = dev.create_fence(
                        &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                        None,
                    )?;
                    slot.ready = self.semaphore(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)?;
                    slot.cmd = dev.allocate_command_buffers(
                        &vk::CommandBufferAllocateInfo::default()
                            .command_pool(self.pool)
                            .command_buffer_count(1),
                    )?[0];
                    fds.push(self.memory_fd(mem, handle)?);
                    if let (Some((_, n)), Some(dm)) = (modifier, &self.drm_mod) {
                        let mut mp = vk::ImageDrmFormatModifierPropertiesEXT::default();
                        dm.get_image_drm_format_modifier_properties(slot.image, &mut mp)?;
                        chosen = mp.drm_format_modifier;
                        planes.clear();
                        let aspects = [
                            vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                            vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
                            vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
                            vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
                        ];
                        for a in aspects.iter().take(n as usize) {
                            let l = dev.get_image_subresource_layout(
                                slot.image,
                                vk::ImageSubresource {
                                    aspect_mask: *a,
                                    mip_level: 0,
                                    array_layer: 0,
                                },
                            );
                            planes.push(PlaneLayout {
                                offset: l.offset as u32,
                                stride: l.row_pitch as u32,
                            });
                        }
                    }
                    Ok(())
                }
            })();
            c.slots.push(slot);
            r.map_err(|e| format!("export images: {e:?}"))?;
        }
        Ok((
            handles,
            Export {
                fds,
                kind: cfg.kind,
                modifier: chosen,
                size,
                planes,
            },
        ))
    }

    /// Free a chain (a short fence wait: teardown, not a frame).
    pub fn free(&self, c: Chain) {
        let dev = &self.device;
        unsafe {
            let fences: Vec<vk::Fence> = c
                .slots
                .iter()
                .map(|s| s.fence)
                .filter(|f| *f != vk::Fence::null())
                .collect();
            if !fences.is_empty() {
                let _ = dev.wait_for_fences(&fences, true, 1_000_000_000);
            }
            for s in c.slots {
                if s.cmd != vk::CommandBuffer::null() {
                    dev.free_command_buffers(self.pool, &[s.cmd]);
                }
                dev.destroy_fence(s.fence, None);
                dev.destroy_semaphore(s.ready, None);
                dev.destroy_image(s.image, None);
                dev.free_memory(s.mem, None);
            }
            dev.destroy_semaphore(c.to_vk, None);
            dev.destroy_semaphore(c.from_vk, None);
            dev.destroy_image(c.staging, None);
            dev.free_memory(c.staging_mem, None);
        }
    }

    /// A free export image whose last copy has finished (never waits).
    pub fn free_slot(&self, c: &Chain) -> Option<usize> {
        c.slots.iter().position(|s| {
            !s.out && unsafe { self.device.get_fence_status(s.fence) }.unwrap_or(false)
        })
    }

    /// Copy staging into export image `i` once GL's blit is done. Returns the
    /// sync file the recorder waits on. GL must wait on `from_vk` before it
    /// writes the staging image again.
    pub fn copy(&self, c: &mut Chain, i: usize) -> Result<Option<OwnedFd>, vk::Result> {
        let dev = &self.device;
        let s = &c.slots[i];
        let external = if self.foreign {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else {
            vk::QUEUE_FAMILY_EXTERNAL
        };
        let color = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let layers = vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };
        unsafe {
            dev.reset_fences(&[s.fence])?;
            let rec = (|| -> Result<(), vk::Result> {
                dev.reset_command_buffer(s.cmd, vk::CommandBufferResetFlags::empty())?;
                dev.begin_command_buffer(
                    s.cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )?;
                let pre = [
                    // Acquire staging from GL (left in TRANSFER_SRC by its signal).
                    vk::ImageMemoryBarrier::default()
                        .image(c.staging)
                        .subresource_range(color)
                        .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                        .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                        .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                        .dst_queue_family_index(self.family),
                    // Acquire the export image back from the recorder's side.
                    vk::ImageMemoryBarrier::default()
                        .image(s.image)
                        .subresource_range(color)
                        .old_layout(if s.used {
                            vk::ImageLayout::GENERAL
                        } else {
                            vk::ImageLayout::UNDEFINED
                        })
                        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .src_queue_family_index(if s.used {
                            external
                        } else {
                            vk::QUEUE_FAMILY_IGNORED
                        })
                        .dst_queue_family_index(if s.used {
                            self.family
                        } else {
                            vk::QUEUE_FAMILY_IGNORED
                        }),
                ];
                dev.cmd_pipeline_barrier(
                    s.cmd,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &pre,
                );
                let full = vk::Offset3D {
                    x: c.width as i32,
                    y: c.height as i32,
                    z: 1,
                };
                dev.cmd_blit_image(
                    s.cmd,
                    c.staging,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    s.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[vk::ImageBlit::default()
                        .src_subresource(layers)
                        .src_offsets([vk::Offset3D::default(), full])
                        .dst_subresource(layers)
                        .dst_offsets([vk::Offset3D::default(), full])],
                    vk::Filter::NEAREST,
                );
                let post = [
                    // Staging back to GL, still TRANSFER_SRC (GL's wait says so).
                    vk::ImageMemoryBarrier::default()
                        .image(c.staging)
                        .subresource_range(color)
                        .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                        .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                        .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                        .src_queue_family_index(self.family)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL),
                    // The export image to the recorder's side.
                    vk::ImageMemoryBarrier::default()
                        .image(s.image)
                        .subresource_range(color)
                        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .src_queue_family_index(self.family)
                        .dst_queue_family_index(external),
                ];
                dev.cmd_pipeline_barrier(
                    s.cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &post,
                );
                dev.end_command_buffer(s.cmd)
            })();
            if let Err(e) = rec {
                // Signal the fence again so the slot isn't lost.
                let _ = dev.queue_submit(self.queue, &[], s.fence);
                return Err(e);
            }
            let waits = [c.to_vk];
            let stages = [vk::PipelineStageFlags::TRANSFER];
            let cmds = [s.cmd];
            let signals = [s.ready, c.from_vk];
            let submit = vk::SubmitInfo::default()
                .wait_semaphores(&waits)
                .wait_dst_stage_mask(&stages)
                .command_buffers(&cmds)
                .signal_semaphores(&signals);
            if let Err(e) = dev.queue_submit(self.queue, &[submit], s.fence) {
                let _ = dev.queue_submit(self.queue, &[], s.fence);
                return Err(e);
            }
            let ready = s.ready;
            c.slots[i].used = true;
            Ok(self
                .semaphore_fd(ready, vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD)
                .map_err(|e| log(&format!("sync fd: {e:?}")))
                .ok())
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

pub struct Slot {
    image: vk::Image,
    mem: vk::DeviceMemory,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    /// Signalled by the copy; exported as a sync file per frame.
    ready: vk::Semaphore,
    /// Sent to the recorder and not yet released.
    pub out: bool,
    /// Has been through a copy (layout no longer UNDEFINED).
    used: bool,
}

/// One window's images.
pub struct Chain {
    pub width: u32,
    pub height: u32,
    staging: vk::Image,
    staging_mem: vk::DeviceMemory,
    to_vk: vk::Semaphore,
    from_vk: vk::Semaphore,
    pub slots: Vec<Slot>,
}

/// What the recorder is told about a chain's export images.
pub struct Export {
    pub fds: Vec<OwnedFd>,
    pub kind: MemoryKind,
    pub modifier: u64,
    pub size: u64,
    pub planes: Vec<PlaneLayout>,
}
