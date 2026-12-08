//! Capture inside the game: on each present (no faster than the recorder's
//! fps), copy the swapchain image into one of a few exportable images on the
//! present queue and tell the recorder, with a sync file that signals when the
//! copy is done. The recorder hands images back with Release.
//!
//! - NVIDIA (recorder says Opaque): optimal-tiling images in opaque memory,
//!   imported by CUDA.
//! - Others (DmaBuf): DRM-modifier images the recorder's EGL can import.
//!
//! Nothing here waits on the GPU or the socket during present: a busy image or
//! a full socket just drops that frame.

use std::collections::HashMap;
use std::ffi::{CStr, c_char};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ash::vk;
use pellicle_gamecap::{self as proto, Config, Hello, MemoryKind, Msg, PlaneLayout};

use crate::{DeviceData, InstanceData, log};

const SLOTS: usize = 3;
const EXPORT_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
const RETRY: Duration = Duration::from_secs(2);
const REJECT_BACKOFF: Duration = Duration::from_secs(30);

const REQUIRED: [&CStr; 2] = [
    ash::khr::external_memory_fd::NAME,
    ash::khr::external_semaphore_fd::NAME,
];
const DMABUF: [&CStr; 3] = [
    ash::ext::external_memory_dma_buf::NAME,
    ash::ext::image_drm_format_modifier::NAME,
    ash::khr::image_format_list::NAME,
];
const OPTIONAL: [&CStr; 1] = [ash::ext::queue_family_foreign::NAME];

pub struct ExtensionPlan {
    pub names: Vec<*const c_char>,
}

fn device_extensions(inst: &InstanceData, pd: vk::PhysicalDevice) -> Vec<String> {
    unsafe { inst.fns.enumerate_device_extension_properties(pd) }
        .unwrap_or_default()
        .iter()
        .filter_map(|e| {
            e.extension_name_as_c_str()
                .ok()
                .map(|s| s.to_string_lossy().into_owned())
        })
        .collect()
}

/// Extensions to add to the app's for capture, or `None` (capture off) when
/// the instance is older than Vulkan 1.1 or the GPU lacks what's required.
pub fn plan_extensions(
    inst: &InstanceData,
    pd: vk::PhysicalDevice,
    info: &vk::DeviceCreateInfo<'_>,
) -> Option<ExtensionPlan> {
    if inst.api_version < vk::API_VERSION_1_1 {
        log("capture off: the app uses Vulkan 1.0");
        return None;
    }
    let props = unsafe { inst.fns.get_physical_device_properties(pd) };
    if props.api_version < vk::API_VERSION_1_1 {
        return None;
    }
    let have = device_extensions(inst, pd);
    let has = |n: &CStr| have.iter().any(|h| h.as_bytes() == n.to_bytes());
    if !REQUIRED.iter().all(|n| has(n)) {
        log("capture off: no external memory/semaphore fd support");
        return None;
    }
    let mut names: Vec<*const c_char> = if info.enabled_extension_count == 0 {
        Vec::new()
    } else {
        unsafe {
            std::slice::from_raw_parts(
                info.pp_enabled_extension_names,
                info.enabled_extension_count as usize,
            )
        }
        .to_vec()
    };
    let enabled = |names: &[*const c_char], n: &CStr| {
        names.iter().any(|p| unsafe { CStr::from_ptr(*p) } == n)
    };
    let mut add: Vec<&'static CStr> = REQUIRED.to_vec();
    if DMABUF.iter().all(|n| has(n)) {
        add.extend(DMABUF);
    }
    add.extend(OPTIONAL.iter().filter(|n| has(n)));
    for n in add {
        // image_format_list is core in 1.2; enabling it again is allowed.
        if !enabled(&names, n) {
            names.push(n.as_ptr());
        }
    }
    Some(ExtensionPlan { names })
}

// ------------------------------------------------------------ per device

struct Slot {
    image: vk::Image,
    mem: vk::DeviceMemory,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    /// Signalled by the copy; exported as a sync file per frame.
    ready: vk::Semaphore,
    /// Signalled by the copy; the present waits on it.
    present: vk::Semaphore,
    /// Sent to the recorder and not yet released.
    out: bool,
    /// The last copy signalled `ready` but it couldn't be exported, so it
    /// is still signalled: remade before the slot's next copy.
    ready_stale: bool,
    /// The image has been through a copy (layout no longer UNDEFINED).
    used: bool,
}

struct Chain {
    id: u64,
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
    format: vk::Format,
    usable: bool,
    /// Export images, created once the recorder's needs are known.
    slots: Vec<Slot>,
    /// The recorder has this swapchain's images.
    announced: bool,
    blit: bool,
    /// HDR swapchains are tone-mapped to SDR first.
    hdr: Option<crate::tonemap::Mode>,
    tm: Option<crate::tonemap::Chain>,
}

struct Conn {
    sock: OwnedFd,
    config: Option<Config>,
}

pub struct DeviceCapture {
    set_loader_data: Option<SetLoaderData>,
    queues: HashMap<u64, u32>,
    pools: HashMap<u32, vk::CommandPool>,
    chains: HashMap<u64, Chain>,
    conn: Option<Conn>,
    next_try: Instant,
    last_copy: Option<Instant>,
    mem_fd: ash::khr::external_memory_fd::Device,
    sem_fd: ash::khr::external_semaphore_fd::Device,
    drm_mod: Option<ash::ext::image_drm_format_modifier::Device>,
    foreign: bool,
    render: (u32, u32),
    exe: String,
    tm_pipeline: Option<crate::tonemap::Pipeline>,
    /// `present` semaphores of freed slots, with the present count and time
    /// they were retired. A present queued before the slot was freed may
    /// still be waiting on its semaphore (a hidden window's presents can sit
    /// in the queue), and destroying a semaphore with a pending wait is
    /// invalid: they're destroyed once many presents and some time later,
    /// or with the device.
    retired: Vec<(vk::Semaphore, u64, Instant)>,
}

/// Presents and time after which a retired `present` semaphore is no
/// longer waited on.
const RETIRE_PRESENTS: u64 = 120;
const RETIRE_AFTER: Duration = Duration::from_secs(2);

pub type SetLoaderData = unsafe extern "system" fn(vk::Device, *mut std::ffi::c_void) -> vk::Result;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl DeviceCapture {
    /// `enabled`: the device's enabled extensions (the app's plus ours).
    pub fn new(
        d: &DeviceData,
        enabled: &[*const c_char],
        set_loader_data: Option<SetLoaderData>,
    ) -> Option<Self> {
        let names: Vec<&CStr> = enabled
            .iter()
            .map(|p| unsafe { CStr::from_ptr(*p) })
            .collect();
        let has = |n: &CStr| names.contains(&n);
        let inst = &d.instance;
        let exts = device_extensions(inst, d.physical);
        let drm_props = exts
            .iter()
            .any(|e| e.as_bytes() == ash::ext::physical_device_drm::NAME.to_bytes());
        let mut render = (0, 0);
        if drm_props {
            let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut p = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
            unsafe { inst.fns.get_physical_device_properties2(d.physical, &mut p) };
            if drm.has_render != 0 {
                render = (drm.render_major as u32, drm.render_minor as u32);
            }
        }
        let exe = std::fs::read_to_string("/proc/self/comm")
            .unwrap_or_default()
            .trim()
            .to_string();
        Some(Self {
            set_loader_data,
            queues: HashMap::new(),
            pools: HashMap::new(),
            chains: HashMap::new(),
            conn: None,
            next_try: Instant::now(),
            last_copy: None,
            mem_fd: ash::khr::external_memory_fd::Device::new(&d.inst_fns, &d.fns),
            sem_fd: ash::khr::external_semaphore_fd::Device::new(&d.inst_fns, &d.fns),
            drm_mod: has(ash::ext::image_drm_format_modifier::NAME)
                .then(|| ash::ext::image_drm_format_modifier::Device::new(&d.inst_fns, &d.fns)),
            foreign: has(ash::ext::queue_family_foreign::NAME),
            render,
            exe,
            tm_pipeline: None,
            retired: Vec::new(),
        })
    }

    pub fn queue_created(&mut self, queue: vk::Queue, family: u32) {
        use vk::Handle;
        self.queues.insert(queue.as_raw(), family);
    }

    pub fn supports_usage(&self, _d: &DeviceData, info: &vk::SwapchainCreateInfoKHR<'_>) -> bool {
        // Single-layer colour swapchains only.
        info.image_array_layers == 1
    }

    pub fn swapchain_created(
        &mut self,
        d: &DeviceData,
        sc: vk::SwapchainKHR,
        info: &vk::SwapchainCreateInfoKHR<'_>,
        usable: bool,
    ) {
        use vk::Handle;
        let images = unsafe { d.swapchain_fns.get_swapchain_images(sc) }.unwrap_or_default();
        let hdr = crate::tonemap::Mode::of(info.image_color_space);
        let blit = hdr.is_some()
            || !matches!(
                info.image_format,
                vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB
            );
        self.chains.insert(
            sc.as_raw(),
            Chain {
                id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                images,
                extent: info.image_extent,
                format: info.image_format,
                usable: usable && info.image_extent.width > 0 && info.image_extent.height > 0,
                slots: Vec::new(),
                announced: false,
                blit,
                hdr,
                tm: None,
            },
        );
    }

    pub fn swapchain_destroyed(&mut self, d: &DeviceData, sc: vk::SwapchainKHR) {
        use vk::Handle;
        if let Some(c) = self.chains.remove(&sc.as_raw()) {
            if c.announced
                && let Some(conn) = &self.conn
            {
                let _ = proto::send(conn.sock.as_raw_fd(), &Msg::Retire { swapchain: c.id }, &[]);
            }
            self.free_slots(d, c.slots);
            if let Some(t) = c.tm {
                t.destroy(d);
            }
        }
    }

    fn free_slots(&mut self, d: &DeviceData, slots: Vec<Slot>) {
        let dev = &d.fns;
        let now = PRESENTS.load(Ordering::Relaxed);
        unsafe {
            let fences: Vec<vk::Fence> = slots.iter().map(|s| s.fence).collect();
            if !fences.is_empty() {
                // Swapchain teardown, not a present: a short wait is acceptable.
                let _ = dev.wait_for_fences(&fences, true, 1_000_000_000);
            }
            for s in slots {
                dev.destroy_fence(s.fence, None);
                dev.destroy_semaphore(s.ready, None);
                dev.destroy_image(s.image, None);
                dev.free_memory(s.mem, None);
                // A queued present may still wait on it: later.
                if s.present != vk::Semaphore::null() {
                    self.retired.push((s.present, now, Instant::now()));
                }
            }
        }
    }

    /// Destroy retired `present` semaphores no present can still wait on
    /// (`all`: the device is going, and the app has waited for it).
    fn reap(&mut self, d: &DeviceData, all: bool) {
        if self.retired.is_empty() {
            return;
        }
        let now = PRESENTS.load(Ordering::Relaxed);
        self.retired.retain(|&(sem, at, when)| {
            let done = all || (now >= at + RETIRE_PRESENTS && when.elapsed() >= RETIRE_AFTER);
            if done {
                unsafe { d.fns.destroy_semaphore(sem, None) };
            }
            !done
        });
    }

    pub fn destroy(&mut self, d: &DeviceData) {
        let chains: Vec<Chain> = self.chains.drain().map(|(_, c)| c).collect();
        for c in chains {
            self.free_slots(d, c.slots);
            if let Some(t) = c.tm {
                t.destroy(d);
            }
        }
        if let Some(p) = self.tm_pipeline.take() {
            p.destroy(d);
        }
        self.reap(d, true);
        unsafe {
            for (_, p) in self.pools.drain() {
                d.fns.destroy_command_pool(p, None);
            }
        }
        self.conn = None;
    }

    // ------------------------------------------------------------ connection

    fn disconnect(&mut self, d: &DeviceData, why: &str) {
        if self.conn.take().is_some() {
            log(&format!("recorder connection closed: {why}"));
        }
        // Images go with the connection; they're re-made for the next one.
        let ids: Vec<u64> = self.chains.keys().copied().collect();
        for id in ids {
            let slots = std::mem::take(&mut self.chains.get_mut(&id).expect("chain").slots);
            self.free_slots(d, slots);
            self.chains.get_mut(&id).expect("chain").announced = false;
        }
        self.next_try = Instant::now() + RETRY;
    }

    /// Connect if due, read pending messages. True when streaming is possible.
    fn pump(&mut self, d: &DeviceData) -> bool {
        if self.conn.is_none() {
            if Instant::now() < self.next_try {
                return false;
            }
            self.next_try = Instant::now() + RETRY;
            let mut sock = None;
            for path in proto::socket_paths() {
                match proto::connect(&path) {
                    Ok(s) => {
                        sock = Some(s);
                        break;
                    }
                    Err(e) => crate::log(&format!("no recorder at {}: {e}", path.display())),
                }
            }
            let Some(sock) = sock else {
                return false;
            };
            let who = pellicle_gamecap::policy::Who::current();
            let hello = Msg::Hello(Hello {
                version: proto::VERSION,
                pid: std::process::id(),
                render_major: self.render.0,
                render_minor: self.render.1,
                steam_app_id: who.steam_app_id,
                exe: self.exe.clone(),
                flatpak_id: who.flatpak_id,
                forced: pellicle_gamecap::policy::forced_by_env(),
            });
            if proto::send(sock.as_raw_fd(), &hello, &[]).is_err() {
                return false;
            }
            log("connected to the recorder");
            self.conn = Some(Conn { sock, config: None });
        }
        loop {
            let fd = self.conn.as_ref().expect("conn").sock.as_raw_fd();
            match proto::recv(fd) {
                Ok(Some((msg, _))) => match msg {
                    Msg::Config(c) => {
                        log(&format!(
                            "recorder config: {:?}, {} fps, {} modifiers",
                            c.kind,
                            c.fps,
                            c.modifiers.len()
                        ));
                        self.conn.as_mut().expect("conn").config = Some(c);
                    }
                    Msg::Reject { reason } => {
                        log(&format!("recorder refused capture: {reason}"));
                        self.disconnect(d, "refused");
                        self.next_try = Instant::now() + REJECT_BACKOFF;
                        return false;
                    }
                    Msg::Release { swapchain, index } => {
                        if let Some(c) = self.chains.values_mut().find(|c| c.id == swapchain)
                            && let Some(s) = c.slots.get_mut(index as usize)
                        {
                            s.out = false;
                        }
                    }
                    _ => {}
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Ok(None) | Err(_) => {
                    self.disconnect(d, "recorder went away");
                    return false;
                }
            }
        }
        self.conn.as_ref().is_some_and(|c| c.config.is_some())
    }

    // ------------------------------------------------------------ images

    fn pool(&mut self, d: &DeviceData, family: u32) -> Option<vk::CommandPool> {
        if let Some(p) = self.pools.get(&family) {
            return Some(*p);
        }
        let p = unsafe {
            d.fns.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .ok()?;
        self.pools.insert(family, p);
        Some(p)
    }

    fn memory_type(d: &DeviceData, bits: u32) -> Option<u32> {
        let mp = unsafe {
            d.instance
                .fns
                .get_physical_device_memory_properties(d.physical)
        };
        (0..mp.memory_type_count).find(|i| {
            bits & (1 << i) != 0
                && mp.memory_types[*i as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        })
    }

    /// DRM modifiers we can export for EXPORT_FORMAT that the recorder imports.
    fn modifiers(&self, d: &DeviceData, wanted: &[u64], blit: bool) -> Vec<(u64, u32)> {
        let inst = &d.instance.fns;
        let need = if blit {
            vk::FormatFeatureFlags::TRANSFER_DST | vk::FormatFeatureFlags::BLIT_DST
        } else {
            vk::FormatFeatureFlags::TRANSFER_DST
        };
        unsafe {
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
            let mut fp = vk::FormatProperties2::default().push_next(&mut list);
            inst.get_physical_device_format_properties2(d.physical, EXPORT_FORMAT, &mut fp);
            let mut props = vec![
                vk::DrmFormatModifierPropertiesEXT::default();
                list.drm_format_modifier_count as usize
            ];
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
                .drm_format_modifier_properties(&mut props);
            let mut fp = vk::FormatProperties2::default().push_next(&mut list);
            inst.get_physical_device_format_properties2(d.physical, EXPORT_FORMAT, &mut fp);
            props
                .iter()
                .filter(|p| {
                    p.drm_format_modifier_tiling_features.contains(need)
                        && wanted.contains(&p.drm_format_modifier)
                })
                .map(|p| (p.drm_format_modifier, p.drm_format_modifier_plane_count))
                .collect()
        }
    }

    /// Make the export images for a swapchain and announce them.
    fn prepare(&mut self, d: &DeviceData, sc: u64, family: u32) -> bool {
        let Some(cfg) = self.conn.as_ref().and_then(|c| c.config.clone()) else {
            return false;
        };
        let Some(pool) = self.pool(d, family) else {
            return false;
        };
        // HDR: the tone-mapping pipeline and this swapchain's pieces.
        let chain = self.chains.get(&sc).expect("chain");
        if let (Some(mode), None) = (chain.hdr, &chain.tm) {
            if self.tm_pipeline.is_none() {
                match crate::tonemap::Pipeline::new(d) {
                    Ok(p) => self.tm_pipeline = Some(p),
                    Err(e) => {
                        log(&format!(
                            "capture off: HDR tone-mapping unavailable ({e:?})"
                        ));
                        return false;
                    }
                }
            }
            let chain = self.chains.get(&sc).expect("chain");
            let t = crate::tonemap::Chain::new(
                d,
                self.tm_pipeline.as_ref().expect("pipeline"),
                mode,
                &chain.images,
                chain.format,
                chain.extent,
            );
            match t {
                Ok(t) => {
                    log(&format!("tone-mapping HDR ({mode:?}) to SDR"));
                    self.chains.get_mut(&sc).expect("chain").tm = Some(t);
                }
                Err(e) => {
                    log(&format!("capture off: HDR tone-mapping failed ({e:?})"));
                    return false;
                }
            }
        }
        let chain = self.chains.get(&sc).expect("chain");
        let (extent, blit, id) = (chain.extent, chain.blit, chain.id);
        let modifier = match cfg.kind {
            MemoryKind::Opaque => None,
            MemoryKind::DmaBuf => {
                if self.drm_mod.is_none() {
                    log("capture off: recorder wants DMA-BUF, the GPU can't export it");
                    return false;
                }
                match self.modifiers(d, &cfg.modifiers, blit).first() {
                    Some(m) => Some(*m),
                    None => {
                        log("capture off: no image layout both sides support");
                        return false;
                    }
                }
            }
        };
        let handle = match cfg.kind {
            MemoryKind::Opaque => vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD,
            MemoryKind::DmaBuf => vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
        };
        let usage = vk::ImageUsageFlags::TRANSFER_DST;
        let dev = &d.fns;
        let mut slots = Vec::new();
        let mut fds = Vec::new();
        let mut size = 0;
        let mut planes = Vec::new();
        let mut chosen_mod = u64::MAX >> 8; // DRM_FORMAT_MOD_INVALID
        let ok = (|| -> Result<(), vk::Result> {
            for _ in 0..SLOTS {
                unsafe {
                    let mods = [modifier.map(|m| m.0).unwrap_or(0)];
                    let mut mod_list = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
                        .drm_format_modifiers(&mods);
                    let mut ext = vk::ExternalMemoryImageCreateInfo::default().handle_types(handle);
                    let mut ici = vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(EXPORT_FORMAT)
                        .extent(vk::Extent3D {
                            width: extent.width,
                            height: extent.height,
                            depth: 1,
                        })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(usage)
                        .initial_layout(vk::ImageLayout::UNDEFINED)
                        .push_next(&mut ext);
                    if modifier.is_some() {
                        ici = ici
                            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                            .push_next(&mut mod_list);
                    }
                    let image = dev.create_image(&ici, None)?;
                    let req = dev.get_image_memory_requirements(image);
                    let Some(mt) = Self::memory_type(d, req.memory_type_bits) else {
                        dev.destroy_image(image, None);
                        return Err(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY);
                    };
                    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
                    let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(handle);
                    let mem = match dev.allocate_memory(
                        &vk::MemoryAllocateInfo::default()
                            .allocation_size(req.size)
                            .memory_type_index(mt)
                            .push_next(&mut dedicated)
                            .push_next(&mut export),
                        None,
                    ) {
                        Ok(m) => m,
                        Err(e) => {
                            dev.destroy_image(image, None);
                            return Err(e);
                        }
                    };
                    let mut slot = Slot {
                        image,
                        mem,
                        cmd: vk::CommandBuffer::null(),
                        fence: vk::Fence::null(),
                        ready: vk::Semaphore::null(),
                        present: vk::Semaphore::null(),
                        out: false,
                        used: false,
                        ready_stale: false,
                    };
                    // Track it from here so a failure below frees it.
                    let r = (|| -> Result<(), vk::Result> {
                        dev.bind_image_memory(image, mem, 0)?;
                        slot.fence = dev.create_fence(
                            &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                            None,
                        )?;
                        let mut es = vk::ExportSemaphoreCreateInfo::default()
                            .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
                        slot.ready = dev.create_semaphore(
                            &vk::SemaphoreCreateInfo::default().push_next(&mut es),
                            None,
                        )?;
                        slot.present =
                            dev.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?;
                        slot.cmd = dev.allocate_command_buffers(
                            &vk::CommandBufferAllocateInfo::default()
                                .command_pool(pool)
                                .command_buffer_count(1),
                        )?[0];
                        // Command buffers are dispatchable: give them the loader's table.
                        if let Some(set) = self.set_loader_data {
                            use vk::Handle;
                            let r = set(d.handle, slot.cmd.as_raw() as *mut std::ffi::c_void);
                            if r != vk::Result::SUCCESS {
                                return Err(r);
                            }
                        }
                        let fd = self.mem_fd.get_memory_fd(
                            &vk::MemoryGetFdInfoKHR::default()
                                .memory(mem)
                                .handle_type(handle),
                        )?;
                        fds.push(OwnedFd::from_raw_fd(fd));
                        size = req.size;
                        if let (Some((_, n)), Some(dm)) = (modifier, &self.drm_mod) {
                            let mut mp = vk::ImageDrmFormatModifierPropertiesEXT::default();
                            dm.get_image_drm_format_modifier_properties(image, &mut mp)?;
                            chosen_mod = mp.drm_format_modifier;
                            planes.clear();
                            let aspects = [
                                vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                                vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
                                vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
                                vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
                            ];
                            for a in aspects.iter().take(n as usize) {
                                let l = dev.get_image_subresource_layout(
                                    image,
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
                    })();
                    slots.push(slot);
                    r?;
                }
            }
            Ok(())
        })();
        if let Err(e) = ok {
            log(&format!("capture off: export images failed ({e:?})"));
            self.free_slots(d, slots);
            return false;
        }
        let raw: Vec<i32> = fds.iter().map(|f| f.as_raw_fd()).collect();
        let msg = Msg::Swapchain(proto::Swapchain {
            id,
            width: extent.width,
            height: extent.height,
            fourcc: DRM_FORMAT_XRGB8888,
            kind: cfg.kind,
            modifier: chosen_mod,
            size,
            images: SLOTS as u32,
            planes,
        });
        let sent = self
            .conn
            .as_ref()
            .is_some_and(|c| proto::send(c.sock.as_raw_fd(), &msg, &raw).is_ok());
        drop(fds); // the recorder has its own copies now
        if !sent {
            self.free_slots(d, slots);
            self.disconnect(d, "couldn't send images");
            return false;
        }
        let chain = self.chains.get_mut(&sc).expect("chain");
        chain.slots = slots;
        chain.announced = true;
        log(&format!(
            "capturing {}x{} {:?} via {:?}{}",
            extent.width,
            extent.height,
            chain.format,
            cfg.kind,
            if blit { " (blit)" } else { "" }
        ));
        true
    }

    // ------------------------------------------------------------ present

    /// Called for every present. Returns a semaphore the present must wait on
    /// instead of the app's when a copy was submitted.
    pub fn on_present(
        &mut self,
        d: &DeviceData,
        queue: vk::Queue,
        info: &vk::PresentInfoKHR<'_>,
    ) -> Option<vk::Semaphore> {
        use vk::Handle;
        if info.swapchain_count == 0 {
            return None;
        }
        let present_ns = proto::monotonic_ns();
        self.reap(d, false);
        if !self.pump(d) {
            return None;
        }
        let fps = self.conn.as_ref()?.config.as_ref()?.fps.max(1);
        // Copy no faster than the recorder keeps (with a little slack).
        let period = Duration::from_secs_f64(0.85 / fps as f64);
        if self.last_copy.is_some_and(|t| t.elapsed() < period) {
            return None;
        }
        let sc = unsafe { *info.p_swapchains }.as_raw();
        let index = unsafe { *info.p_image_indices } as usize;
        let family = *self.queues.get(&queue.as_raw())?;
        let chain = self.chains.get(&sc)?;
        if !chain.usable {
            return None;
        }
        if !chain.announced && !self.prepare(d, sc, family) {
            self.chains.get_mut(&sc).expect("chain").usable = false;
            return None;
        }
        let dev = &d.fns;
        let chain = self.chains.get(&sc)?;
        let src = *chain.images.get(index)?;
        // A free slot whose last copy has finished (never waits).
        let slot_i = chain
            .slots
            .iter()
            .position(|s| !s.out && unsafe { dev.get_fence_status(s.fence) }.unwrap_or(false))?;
        if chain.slots[slot_i].ready_stale {
            // Still signalled from a copy whose sync file wasn't exported;
            // signalling it again would be invalid. Its copy has finished
            // (fence above) and nothing waits on it: replace it.
            let mut es = vk::ExportSemaphoreCreateInfo::default()
                .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
            let fresh = unsafe {
                dev.create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut es), None)
            }
            .ok()?;
            let s = &mut self.chains.get_mut(&sc)?.slots[slot_i];
            unsafe { dev.destroy_semaphore(s.ready, None) };
            s.ready = fresh;
            s.ready_stale = false;
        }
        let chain = self.chains.get(&sc)?;
        let (extent, blit, id) = (chain.extent, chain.blit, chain.id);
        let s = &chain.slots[slot_i];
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
        let waits: Vec<vk::Semaphore> = if info.wait_semaphore_count == 0 {
            Vec::new()
        } else {
            unsafe {
                std::slice::from_raw_parts(
                    info.p_wait_semaphores,
                    info.wait_semaphore_count as usize,
                )
            }
            .to_vec()
        };
        unsafe {
            if dev.reset_fences(&[s.fence]).is_err() {
                return None;
            }
            if dev
                .reset_command_buffer(s.cmd, vk::CommandBufferResetFlags::empty())
                .is_err()
                || dev
                    .begin_command_buffer(
                        s.cmd,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                    .is_err()
            {
                // The fence is reset; signal it again with an empty submit so the slot isn't lost.
                let _ = dev.queue_submit(queue, &[], s.fence);
                return None;
            }
            // HDR: tone-map into the SDR image first; it becomes the copy source.
            let tm = chain.tm.as_ref().zip(self.tm_pipeline.as_ref());
            if let Some((t, p)) = tm {
                t.record(d, p, s.cmd, index, src, extent);
            }
            let copy_src = tm.map(|(t, _)| t.inter).unwrap_or(src);
            let mut pre = vec![
                vk::ImageMemoryBarrier::default()
                    .image(src)
                    .subresource_range(color)
                    .old_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED),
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
                        family
                    } else {
                        vk::QUEUE_FAMILY_IGNORED
                    }),
            ];
            if tm.is_some() {
                let _ = pre.remove(0);
            }
            dev.cmd_pipeline_barrier(
                s.cmd,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &pre,
            );
            let full = vk::Offset3D {
                x: extent.width as i32,
                y: extent.height as i32,
                z: 1,
            };
            if blit {
                dev.cmd_blit_image(
                    s.cmd,
                    copy_src,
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
            } else {
                dev.cmd_copy_image(
                    s.cmd,
                    copy_src,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    s.image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[vk::ImageCopy::default()
                        .src_subresource(layers)
                        .dst_subresource(layers)
                        .extent(vk::Extent3D {
                            width: extent.width,
                            height: extent.height,
                            depth: 1,
                        })],
                );
            }
            let mut post = vec![
                vk::ImageMemoryBarrier::default()
                    .image(src)
                    .subresource_range(color)
                    .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED),
                // Release the export image to the recorder's side.
                vk::ImageMemoryBarrier::default()
                    .image(s.image)
                    .subresource_range(color)
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .src_queue_family_index(family)
                    .dst_queue_family_index(external),
            ];
            if tm.is_some() {
                let _ = post.remove(0);
            }
            dev.cmd_pipeline_barrier(
                s.cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &post,
            );
            if dev.end_command_buffer(s.cmd).is_err() {
                let _ = dev.queue_submit(queue, &[], s.fence);
                return None;
            }
            let stages = vec![vk::PipelineStageFlags::ALL_COMMANDS; waits.len()];
            let cmds = [s.cmd];
            let signals = [s.ready, s.present];
            let submit = vk::SubmitInfo::default()
                .wait_semaphores(&waits)
                .wait_dst_stage_mask(&stages)
                .command_buffers(&cmds)
                .signal_semaphores(&signals);
            if dev.queue_submit(queue, &[submit], s.fence).is_err() {
                // Nothing was queued: let the present go ahead as the app asked.
                let _ = dev.queue_submit(queue, &[], s.fence);
                return None;
            }
            let present_sem = s.present;
            let ready = s.ready;
            let sync = self
                .sem_fd
                .get_semaphore_fd(
                    &vk::SemaphoreGetFdInfoKHR::default()
                        .semaphore(ready)
                        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD),
                )
                .ok()
                .map(|fd| OwnedFd::from_raw_fd(fd));
            let msg = Msg::Frame {
                swapchain: id,
                index: slot_i as u32,
                present_ns,
                sync: sync.is_some(),
            };
            let stale = sync.is_none();
            let fds: Vec<i32> = sync.iter().map(|f| f.as_raw_fd()).collect();
            let sent = self
                .conn
                .as_ref()
                .is_some_and(|c| proto::send(c.sock.as_raw_fd(), &msg, &fds).is_ok());
            let chain = self.chains.get_mut(&sc).expect("chain");
            let s = &mut chain.slots[slot_i];
            s.used = true;
            s.out = sent;
            s.ready_stale = stale;
            self.last_copy = Some(Instant::now());
            // The copy waited on the app's semaphores, so present waits on ours.
            Some(present_sem)
        }
    }
}

static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// Counted for every present (capture or not), for the debug log.
pub fn count_present() {
    let n = PRESENTS.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_multiple_of(300) {
        log(&format!("presents {n}"));
    }
}
