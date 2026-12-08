//! GPU tests for game capture (ignored by default; they need GPUs):
//!   cargo test -p pellicle-recorder vk_ -- --ignored --nocapture --test-threads=1
//!
//! - `vk_export_through_each_encoder`: a Vulkan image made the way the layer
//!   makes it, filled with colour bars, signalled with an exported sync-fd
//!   semaphore and fed to its GPU's encoder.
//! - `vk_fake_game_over_the_socket`: a producer thread plays the layer's part
//!   over the real socket protocol (Hello/Config/Swapchain/Frame/Release/
//!   Retire) into a real capture pipeline, after desktop frames of the same
//!   and of a different size; the saved clip must decode without errors.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use ash::vk;

use crate::backend::tests::{H, W, bars_bgrx, encode_and_check};
use crate::backend::{self, Choice, Pixels};
use crate::egl;

const FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;

pub struct VkGpu {
    _entry: ash::Entry,
    instance: ash::Instance,
    pd: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    qf: u32,
    pool: vk::CommandPool,
    staging: (vk::Buffer, vk::DeviceMemory),
    mem_fd: ash::khr::external_memory_fd::Device,
    sem_fd: ash::khr::external_semaphore_fd::Device,
    drm_mod: ash::ext::image_drm_format_modifier::Device,
    pub render: (u32, u32),
}

pub struct Exported {
    image: vk::Image,
    mem: vk::DeviceMemory,
    /// The memory fd (DMA-BUF or opaque).
    pub fd: OwnedFd,
    pub size: u64,
    pub modifier: u64,
    /// (offset, stride) per plane (DMA-BUF only).
    pub planes: Vec<(u32, u32)>,
}

/// Every GPU with a DRM render node, as (index, name, node).
pub fn list_gpus() -> Vec<(usize, String, String)> {
    let entry = unsafe { ash::Entry::load() }.expect("Vulkan loader");
    let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
    let instance = unsafe {
        entry
            .create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )
            .unwrap()
    };
    let out = unsafe { instance.enumerate_physical_devices() }
        .unwrap()
        .into_iter()
        .enumerate()
        .filter_map(|(i, pd)| {
            let (name, node, _) = drm_info(&instance, pd)?;
            Some((i, name, node))
        })
        .collect();
    unsafe { instance.destroy_instance(None) };
    out
}

fn drm_info(
    instance: &ash::Instance,
    pd: vk::PhysicalDevice,
) -> Option<(String, String, (u32, u32))> {
    let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
    let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
    unsafe { instance.get_physical_device_properties2(pd, &mut props) };
    let name = props
        .properties
        .device_name_as_c_str()
        .ok()?
        .to_string_lossy()
        .into_owned();
    (drm.has_render != 0).then(|| {
        (
            name,
            format!("/dev/dri/renderD{}", drm.render_minor),
            (drm.render_major as u32, drm.render_minor as u32),
        )
    })
}

fn memory_type(
    instance: &ash::Instance,
    pd: vk::PhysicalDevice,
    bits: u32,
    want: vk::MemoryPropertyFlags,
) -> u32 {
    let mp = unsafe { instance.get_physical_device_memory_properties(pd) };
    (0..mp.memory_type_count)
        .find(|i| {
            bits & (1 << i) != 0 && mp.memory_types[*i as usize].property_flags.contains(want)
        })
        .expect("memory type")
}

impl VkGpu {
    pub fn open(index: usize) -> Self {
        unsafe {
            let entry = ash::Entry::load().expect("Vulkan loader");
            let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
            let instance = entry
                .create_instance(
                    &vk::InstanceCreateInfo::default().application_info(&app),
                    None,
                )
                .unwrap();
            let pd = instance.enumerate_physical_devices().unwrap()[index];
            let (_, _, render) = drm_info(&instance, pd).expect("render node");
            let qf = instance
                .get_physical_device_queue_family_properties(pd)
                .iter()
                .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                .unwrap() as u32;
            let exts = [
                ash::khr::external_memory_fd::NAME.as_ptr(),
                ash::ext::external_memory_dma_buf::NAME.as_ptr(),
                ash::ext::image_drm_format_modifier::NAME.as_ptr(),
                ash::khr::external_semaphore_fd::NAME.as_ptr(),
                ash::ext::queue_family_foreign::NAME.as_ptr(),
            ];
            let prio = [1.0];
            let qci = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(qf)
                .queue_priorities(&prio)];
            let device = instance
                .create_device(
                    pd,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&qci)
                        .enabled_extension_names(&exts),
                    None,
                )
                .unwrap();
            let queue = device.get_device_queue(qf, 0);
            let pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .queue_family_index(qf)
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .unwrap();
            // Staging buffer with the bars.
            let px = bars_bgrx();
            let buf = device
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(px.len() as u64)
                        .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                    None,
                )
                .unwrap();
            let req = device.get_buffer_memory_requirements(buf);
            let bmem = device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(memory_type(
                            &instance,
                            pd,
                            req.memory_type_bits,
                            vk::MemoryPropertyFlags::HOST_VISIBLE
                                | vk::MemoryPropertyFlags::HOST_COHERENT,
                        )),
                    None,
                )
                .unwrap();
            device.bind_buffer_memory(buf, bmem, 0).unwrap();
            let ptr = device
                .map_memory(bmem, 0, px.len() as u64, vk::MemoryMapFlags::empty())
                .unwrap();
            std::ptr::copy_nonoverlapping(px.as_ptr(), ptr as *mut u8, px.len());
            device.unmap_memory(bmem);
            Self {
                mem_fd: ash::khr::external_memory_fd::Device::new(&instance, &device),
                sem_fd: ash::khr::external_semaphore_fd::Device::new(&instance, &device),
                drm_mod: ash::ext::image_drm_format_modifier::Device::new(&instance, &device),
                _entry: entry,
                instance,
                pd,
                device,
                queue,
                qf,
                pool,
                staging: (buf, bmem),
                render,
            }
        }
    }

    pub fn sync_fd_supported(&self) -> bool {
        let mut p = vk::ExternalSemaphoreProperties::default();
        unsafe {
            self.instance
                .get_physical_device_external_semaphore_properties(
                    self.pd,
                    &vk::PhysicalDeviceExternalSemaphoreInfo::default()
                        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
                    &mut p,
                )
        };
        p.external_semaphore_features
            .contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE)
    }

    /// Modifiers Vulkan can create, copy into and export as DMA-BUF: (modifier, planes).
    pub fn exportable_modifiers(&self) -> Vec<(u64, u32)> {
        let (instance, pd) = (&self.instance, self.pd);
        unsafe {
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
            let mut fp = vk::FormatProperties2::default().push_next(&mut list);
            instance.get_physical_device_format_properties2(pd, FORMAT, &mut fp);
            let n = list.drm_format_modifier_count as usize;
            let mut props = vec![vk::DrmFormatModifierPropertiesEXT::default(); n];
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
                .drm_format_modifier_properties(&mut props);
            let mut fp = vk::FormatProperties2::default().push_next(&mut list);
            instance.get_physical_device_format_properties2(pd, FORMAT, &mut fp);
            props
                .iter()
                .filter(|p| {
                    p.drm_format_modifier_tiling_features
                        .contains(vk::FormatFeatureFlags::TRANSFER_DST)
                })
                .filter(|p| {
                    let mut ext_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
                        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
                    let mut mod_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                        .drm_format_modifier(p.drm_format_modifier)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE);
                    let info = vk::PhysicalDeviceImageFormatInfo2::default()
                        .format(FORMAT)
                        .ty(vk::ImageType::TYPE_2D)
                        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                        .usage(vk::ImageUsageFlags::TRANSFER_DST)
                        .push_next(&mut ext_info)
                        .push_next(&mut mod_info);
                    let mut ext_props = vk::ExternalImageFormatProperties::default();
                    let mut out = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
                    instance
                        .get_physical_device_image_format_properties2(pd, &info, &mut out)
                        .is_ok()
                        && ext_props
                            .external_memory_properties
                            .external_memory_features
                            .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
                })
                .map(|p| (p.drm_format_modifier, p.drm_format_modifier_plane_count))
                .collect()
        }
    }

    /// An exportable W x H image (DMA-BUF with `modifier`, or opaque when
    /// `None`), filled with the colour bars and released to the external side.
    pub fn export_bars(&self, modifier: Option<(u64, u32)>) -> Exported {
        let d = &self.device;
        let handle = if modifier.is_some() {
            vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT
        } else {
            vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD
        };
        unsafe {
            let mods = [modifier.map(|m| m.0).unwrap_or(0)];
            let mut mod_list =
                vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(&mods);
            let mut ext = vk::ExternalMemoryImageCreateInfo::default().handle_types(handle);
            let mut ici = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(FORMAT)
                .extent(vk::Extent3D {
                    width: W,
                    height: H,
                    depth: 1,
                })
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
            let image = d.create_image(&ici, None).unwrap();
            let req = d.get_image_memory_requirements(image);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(handle);
            let mem = d
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(memory_type(
                            &self.instance,
                            self.pd,
                            req.memory_type_bits,
                            vk::MemoryPropertyFlags::DEVICE_LOCAL,
                        ))
                        .push_next(&mut dedicated)
                        .push_next(&mut export),
                    None,
                )
                .unwrap();
            d.bind_image_memory(image, mem, 0).unwrap();
            let mut got_mod = egl::DRM_FORMAT_MOD_INVALID;
            let mut planes = Vec::new();
            if let Some((_, n)) = modifier {
                let mut mp = vk::ImageDrmFormatModifierPropertiesEXT::default();
                self.drm_mod
                    .get_image_drm_format_modifier_properties(image, &mut mp)
                    .unwrap();
                got_mod = mp.drm_format_modifier;
                let aspects = [
                    vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                    vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
                    vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
                    vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
                ];
                for a in aspects.iter().take(n as usize) {
                    let l = d.get_image_subresource_layout(
                        image,
                        vk::ImageSubresource {
                            aspect_mask: *a,
                            mip_level: 0,
                            array_layer: 0,
                        },
                    );
                    planes.push((l.offset as u32, l.row_pitch as u32));
                }
            }
            let fd = self
                .mem_fd
                .get_memory_fd(
                    &vk::MemoryGetFdInfoKHR::default()
                        .memory(mem)
                        .handle_type(handle),
                )
                .unwrap();

            // Fill it on the GPU and release it to the external side.
            let cb = self.begin();
            let range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            d.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[vk::ImageMemoryBarrier::default()
                    .image(image)
                    .subresource_range(range)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)],
            );
            d.cmd_copy_buffer_to_image(
                cb,
                self.staging.0,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    })
                    .image_extent(vk::Extent3D {
                        width: W,
                        height: H,
                        depth: 1,
                    })],
            );
            d.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[vk::ImageMemoryBarrier::default()
                    .image(image)
                    .subresource_range(range)
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .src_queue_family_index(self.qf)
                    .dst_queue_family_index(if modifier.is_some() {
                        vk::QUEUE_FAMILY_FOREIGN_EXT
                    } else {
                        vk::QUEUE_FAMILY_EXTERNAL
                    })],
            );
            let sync = self.submit(cb);
            assert!(wait(&sync, 2000), "fill never signalled");
            Exported {
                image,
                mem,
                fd: OwnedFd::from_raw_fd(fd),
                size: req.size,
                modifier: got_mod,
                planes,
            }
        }
    }

    unsafe fn begin(&self) -> vk::CommandBuffer {
        unsafe {
            let cb = self
                .device
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(self.pool)
                        .command_buffer_count(1),
                )
                .unwrap()[0];
            self.device
                .begin_command_buffer(cb, &vk::CommandBufferBeginInfo::default())
                .unwrap();
            cb
        }
    }

    /// Submit `cb` signalling an exported sync-fd semaphore; returns the sync file.
    unsafe fn submit(&self, cb: vk::CommandBuffer) -> OwnedFd {
        unsafe {
            let d = &self.device;
            d.end_command_buffer(cb).unwrap();
            let mut export = vk::ExportSemaphoreCreateInfo::default()
                .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
            let sem = d
                .create_semaphore(
                    &vk::SemaphoreCreateInfo::default().push_next(&mut export),
                    None,
                )
                .unwrap();
            let cbs = [cb];
            let sems = [sem];
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default()
                    .command_buffers(&cbs)
                    .signal_semaphores(&sems)],
                vk::Fence::null(),
            )
            .unwrap();
            let fd = self
                .sem_fd
                .get_semaphore_fd(
                    &vk::SemaphoreGetFdInfoKHR::default()
                        .semaphore(sem)
                        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
                )
                .unwrap();
            // The sync file holds the fence; the semaphore itself can go once idle.
            d.queue_wait_idle(self.queue).unwrap();
            d.destroy_semaphore(sem, None);
            d.free_command_buffers(self.pool, &cbs);
            OwnedFd::from_raw_fd(fd)
        }
    }

    /// A "frame ready" sync file, as the layer sends after its copy.
    pub fn frame_signal(&self) -> OwnedFd {
        unsafe {
            let cb = self.begin();
            self.submit(cb)
        }
    }

    pub fn destroy(&self, e: Exported) {
        unsafe {
            self.device.destroy_image(e.image, None);
            self.device.free_memory(e.mem, None);
        }
    }
}

impl Drop for VkGpu {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_buffer(self.staging.0, None);
            self.device.free_memory(self.staging.1, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

pub fn wait(fd: &OwnedFd, ms: i32) -> bool {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut p, 1, ms) == 1 && p.revents & libc::POLLIN != 0 }
}

/// The encoder backend for a GPU's render node.
pub fn backend_for(node: &str) -> Option<Choice> {
    match egl::Egl::for_node(node) {
        Ok(e) if e.vendor.contains("NVIDIA") => Some(Choice::Nvenc),
        Ok(_) => Some(Choice::Vaapi(node.into())),
        Err(_) => None,
    }
}

#[test]
#[ignore]
fn vk_export_through_each_encoder() {
    let mut tested = 0;
    let mut passed = 0;
    for (index, name, node) in list_gpus() {
        let Some(choice) = backend_for(&node) else {
            eprintln!("{name}: no EGL device, skipped");
            continue;
        };
        let mut be = match backend::open(&choice, "hevc", "quality", 30) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{name}: no encoder ({e:#}), skipped");
                continue;
            }
        };
        let gpu = VkGpu::open(index);
        assert!(gpu.sync_fd_supported(), "{name}: no sync-fd export");
        let importable = be.modifiers(egl::DRM_FORMAT_XRGB8888);
        let both: Vec<(u64, u32)> = gpu
            .exportable_modifiers()
            .into_iter()
            .filter(|(m, _)| importable.contains(m))
            .collect();
        // NVIDIA: CUDA won't register a Vulkan-exported DMA-BUF through EGL
        // (cuGraphicsEGLRegisterImage: CUDA error 1 for every modifier, Nov
        // 2026, driver 620), so NVENC takes opaque memory through CUDA's
        // external-memory interop instead. Other GPUs: DMA-BUF.
        let cases: Vec<Option<(u64, u32)>> = if choice == Choice::Nvenc {
            vec![None]
        } else {
            both.iter().copied().map(Some).collect()
        };
        for case in cases {
            let e = gpu.export_bars(case);
            let label = match case {
                Some((m, n)) => format!("{name} modifier {m:#x} ({n} plane(s))"),
                None => format!("{name} opaque fd (CUDA)"),
            };
            let planes: &'static [egl::Plane] = Box::leak(
                e.planes
                    .iter()
                    .map(|(o, s)| egl::Plane {
                        fd: e.fd.as_raw_fd(),
                        offset: *o,
                        stride: *s,
                    })
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            );
            let (fd, size, modifier) = (e.fd.as_raw_fd(), e.size, e.modifier);
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                encode_and_check(
                    be.as_mut(),
                    || match case {
                        Some(_) => Pixels::DmaBuf(planes),
                        None => Pixels::Opaque { key: 1, fd, size },
                    },
                    egl::DRM_FORMAT_XRGB8888,
                    modifier,
                    &label,
                )
            }))
            .is_ok();
            be.reset(&mut |_| {});
            eprintln!("RESULT {label}: {}", if ok { "ok" } else { "FAILED" });
            tested += 1;
            passed += ok as u32;
            gpu.destroy(e);
        }
    }
    eprintln!("{passed}/{tested} passed");
    assert!(tested > 0 && passed == tested, "{passed}/{tested} passed");
}

#[test]
#[ignore]
fn vk_fake_game_over_the_socket() {
    for (index, name, node) in list_gpus() {
        let Some(choice) = backend_for(&node) else {
            continue;
        };
        for desktop in [(W, H), (W / 2, H / 2)] {
            crate::capture::tests::fake_game_run(index, &name, &choice, desktop);
        }
    }
}
