//! A windowless Vulkan app for testing the capture layer: renders solid
//! colours to a VK_EXT_headless_surface swapchain and presents them, and can
//! recreate the swapchain at a new size (with oldSwapchain) every N frames,
//! as a game does on resize. Builds for 64- and 32-bit.
//!   present [FRAMES] [RESIZE_EVERY]
use ash::vk;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let frames: u32 = a.get(1).and_then(|v| v.parse().ok()).unwrap_or(300);
    let resize_every: u32 = a.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
    unsafe { run(frames, resize_every) }
}

unsafe fn run(frames: u32, resize_every: u32) {
    unsafe {
        let entry = ash::Entry::load().expect("Vulkan loader");
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
        let iexts = [
            ash::khr::surface::NAME.as_ptr(),
            ash::ext::headless_surface::NAME.as_ptr(),
        ];
        let inst = entry
            .create_instance(
                &vk::InstanceCreateInfo::default()
                    .application_info(&app)
                    .enabled_extension_names(&iexts),
                None,
            )
            .expect("instance (needs VK_EXT_headless_surface)");
        let headless = ash::ext::headless_surface::Instance::new(&entry, &inst);
        let surf_fn = ash::khr::surface::Instance::new(&entry, &inst);
        let surface = headless
            .create_headless_surface(&vk::HeadlessSurfaceCreateInfoEXT::default(), None)
            .expect("headless surface");
        let pd = inst.enumerate_physical_devices().expect("devices")[0];
        let qf = inst
            .get_physical_device_queue_family_properties(pd)
            .iter()
            .enumerate()
            .position(|(i, q)| {
                q.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && surf_fn
                        .get_physical_device_surface_support(pd, i as u32, surface)
                        .unwrap_or(false)
            })
            .expect("present queue") as u32;
        let prio = [1.0];
        let qci = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(qf)
            .queue_priorities(&prio)];
        let dexts = [ash::khr::swapchain::NAME.as_ptr()];
        let dev = inst
            .create_device(
                pd,
                &vk::DeviceCreateInfo::default()
                    .queue_create_infos(&qci)
                    .enabled_extension_names(&dexts),
                None,
            )
            .expect("device");
        let queue = dev.get_device_queue(qf, 0);
        let sc_fn = ash::khr::swapchain::Device::new(&inst, &dev);
        let pool = dev
            .create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(qf)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
            .unwrap();
        let cmd = dev
            .allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(1),
            )
            .unwrap()[0];
        let acquired = dev
            .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            .unwrap();
        let rendered = dev
            .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            .unwrap();
        let fence = dev
            .create_fence(&vk::FenceCreateInfo::default(), None)
            .unwrap();

        let sizes = [(640u32, 360u32), (800, 450), (512, 288)];
        let mut size_i = 0;
        let mut old = vk::SwapchainKHR::null();
        let make = |old: vk::SwapchainKHR, (w, h): (u32, u32)| {
            let caps = surf_fn
                .get_physical_device_surface_capabilities(pd, surface)
                .unwrap();
            let fmts = surf_fn
                .get_physical_device_surface_formats(pd, surface)
                .unwrap();
            if std::env::var_os("PRESENT_LIST_FORMATS").is_some() {
                for f in &fmts {
                    println!("format {:?} {:?}", f.format, f.color_space);
                }
            }
            // PRESENT_HDR=1 asks for an HDR10 (PQ) swapchain when offered.
            let want_hdr = std::env::var_os("PRESENT_HDR").is_some();
            let fmt = fmts
                .iter()
                .copied()
                .find(|f| want_hdr && f.color_space == vk::ColorSpaceKHR::HDR10_ST2084_EXT)
                .unwrap_or(fmts[0]);
            let sc = sc_fn
                .create_swapchain(
                    &vk::SwapchainCreateInfoKHR::default()
                        .surface(surface)
                        .min_image_count(caps.min_image_count.max(2))
                        .image_format(fmt.format)
                        .image_color_space(fmt.color_space)
                        .image_extent(vk::Extent2D {
                            width: w,
                            height: h,
                        })
                        .image_array_layers(1)
                        .image_usage(
                            vk::ImageUsageFlags::TRANSFER_DST
                                | vk::ImageUsageFlags::COLOR_ATTACHMENT,
                        )
                        .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                        .pre_transform(caps.current_transform)
                        .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                        .present_mode(vk::PresentModeKHR::FIFO)
                        .old_swapchain(old),
                    None,
                )
                .expect("swapchain");
            println!("swapchain {w}x{h} {:?}", fmt.format);
            (sc, sc_fn.get_swapchain_images(sc).unwrap())
        };
        let (mut sc, mut images) = make(old, sizes[0]);
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        for f in 0..frames {
            if resize_every > 0 && f > 0 && f % resize_every == 0 {
                size_i = (size_i + 1) % sizes.len();
                dev.device_wait_idle().unwrap();
                old = sc;
                let (n, imgs) = make(old, sizes[size_i]);
                sc_fn.destroy_swapchain(old, None);
                sc = n;
                images = imgs;
            }
            let (idx, _) = sc_fn
                .acquire_next_image(sc, u64::MAX, acquired, vk::Fence::null())
                .expect("acquire");
            let img = images[idx as usize];
            dev.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                .unwrap();
            dev.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default())
                .unwrap();
            let b1 = vk::ImageMemoryBarrier::default()
                .image(img)
                .subresource_range(range)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE);
            dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[b1],
            );
            // Red, green, blue thirds of a second each, cycling.
            let fixed: Option<[f32; 4]> = std::env::var("PRESENT_CLEAR").ok().and_then(|v| {
                let n: Vec<f32> = v.split(',').filter_map(|x| x.trim().parse().ok()).collect();
                (n.len() == 3).then(|| [n[0], n[1], n[2], 1.0])
            });
            let c = if let Some(c) = fixed {
                c
            } else {
                match (f / 20) % 3 {
                    0 => [0.9, 0.1, 0.1, 1.0],
                    1 => [0.1, 0.9, 0.1, 1.0],
                    _ => [0.1, 0.1, 0.9, 1.0],
                }
            };
            dev.cmd_clear_color_image(
                cmd,
                img,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &vk::ClearColorValue { float32: c },
                &[range],
            );
            let b2 = vk::ImageMemoryBarrier::default()
                .image(img)
                .subresource_range(range)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE);
            dev.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[b2],
            );
            dev.end_command_buffer(cmd).unwrap();
            let waits = [acquired];
            let stages = [vk::PipelineStageFlags::TRANSFER];
            let cmds = [cmd];
            let sigs = [rendered];
            dev.queue_submit(
                queue,
                &[vk::SubmitInfo::default()
                    .wait_semaphores(&waits)
                    .wait_dst_stage_mask(&stages)
                    .command_buffers(&cmds)
                    .signal_semaphores(&sigs)],
                fence,
            )
            .unwrap();
            let scs = [sc];
            let idxs = [idx];
            sc_fn
                .queue_present(
                    queue,
                    &vk::PresentInfoKHR::default()
                        .wait_semaphores(&sigs)
                        .swapchains(&scs)
                        .image_indices(&idxs),
                )
                .expect("present");
            dev.wait_for_fences(&[fence], true, u64::MAX).unwrap();
            dev.reset_fences(&[fence]).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        dev.device_wait_idle().unwrap();
        println!("presented {frames} frames");
        sc_fn.destroy_swapchain(sc, None);
        dev.destroy_fence(fence, None);
        dev.destroy_semaphore(acquired, None);
        dev.destroy_semaphore(rendered, None);
        dev.destroy_command_pool(pool, None);
        dev.destroy_device(None);
        surf_fn.destroy_surface(surface, None);
        inst.destroy_instance(None);
    }
}
