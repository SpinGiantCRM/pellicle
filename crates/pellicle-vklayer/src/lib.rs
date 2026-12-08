//! Vulkan capture layer, loaded into games by the Vulkan loader. Its names
//! (log prefix, environment variables) are the app's, chosen at build time:
//! see [`pellicle_gamecap::brand`].
//!
//! Written from the Vulkan specification and the loader's layer-interface
//! documentation. It hooks only what capture needs (instance/device creation
//! to chain and enable extensions, swapchain creation, present) and forwards
//! everything else untouched.
//!
//! Rules, because this runs inside someone else's game:
//! - never fail or change the app's own calls when capture can't run;
//! - never block (no fence waits, non-blocking sockets) and never raise SIGPIPE;
//! - never let a panic cross an `extern "C"` boundary (it would abort the game).

#![allow(clippy::missing_safety_doc, non_snake_case)]

mod capture;
mod tonemap;

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::sync::{Arc, Mutex, OnceLock};

use ash::vk;

// ------------------------------------------------------------ loader ABI

const LAYER_NEGOTIATE_INTERFACE_STRUCT: u32 = 1;
const LOADER_INSTANCE_CREATE_INFO: i32 = 47;
const LOADER_DEVICE_CREATE_INFO: i32 = 48;
const VK_LAYER_LINK_INFO: u32 = 0;
const VK_LOADER_DATA_CALLBACK: u32 = 1;

#[repr(C)]
pub struct NegotiateLayerInterface {
    s_type: u32,
    p_next: *mut c_void,
    loader_layer_interface_version: u32,
    pfn_get_instance_proc_addr: Option<vk::PFN_vkGetInstanceProcAddr>,
    pfn_get_device_proc_addr: Option<vk::PFN_vkGetDeviceProcAddr>,
    pfn_get_physical_device_proc_addr: *const c_void,
}

#[repr(C)]
struct LayerInstanceLink {
    p_next: *mut LayerInstanceLink,
    next_gipa: vk::PFN_vkGetInstanceProcAddr,
    next_gpdpa: *const c_void,
}

#[repr(C)]
struct LayerInstanceCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    function: u32,
    layer_info: *mut LayerInstanceLink,
}

#[repr(C)]
struct LayerDeviceLink {
    p_next: *mut LayerDeviceLink,
    next_gipa: vk::PFN_vkGetInstanceProcAddr,
    next_gdpa: vk::PFN_vkGetDeviceProcAddr,
}

#[repr(C)]
struct LayerDeviceCreateInfo {
    s_type: i32,
    p_next: *const c_void,
    function: u32,
    layer_info: *mut LayerDeviceLink,
}

/// Dispatchable handles start with the loader's dispatch-table pointer; it
/// identifies the instance or device (queues share their device's).
fn key<T: vk::Handle>(h: T) -> usize {
    let raw = h.as_raw() as usize;
    if raw == 0 {
        return 0;
    }
    unsafe { *(raw as *const usize) }
}

// ------------------------------------------------------------ state

pub(crate) struct InstanceData {
    pub handle: vk::Instance,
    pub next_gipa: vk::PFN_vkGetInstanceProcAddr,
    pub fns: ash::Instance,
    pub api_version: u32,
}

pub(crate) struct DeviceData {
    pub handle: vk::Device,
    pub physical: vk::PhysicalDevice,
    pub instance: Arc<InstanceData>,
    pub next_gdpa: vk::PFN_vkGetDeviceProcAddr,
    pub fns: ash::Device,
    /// Instance functions whose GetDeviceProcAddr is the next layer's
    /// (for loading device extensions with ash).
    pub inst_fns: ash::Instance,
    pub swapchain_fns: ash::khr::swapchain::Device,
    pub capture: Mutex<Option<capture::DeviceCapture>>,
}

static INSTANCES: Mutex<Option<HashMap<usize, Arc<InstanceData>>>> = Mutex::new(None);
static DEVICES: Mutex<Option<HashMap<usize, Arc<DeviceData>>>> = Mutex::new(None);

fn instance_data(k: usize) -> Option<Arc<InstanceData>> {
    let g = INSTANCES.lock().ok()?;
    let m = g.as_ref()?;
    m.get(&k).cloned().or_else(|| {
        // Physical devices may carry a different dispatch key; with one
        // instance (the usual case for games) it's that one.
        (m.len() == 1).then(|| m.values().next().cloned()).flatten()
    })
}

fn device_data(k: usize) -> Option<Arc<DeviceData>> {
    DEVICES.lock().ok()?.as_ref()?.get(&k).cloned()
}

/// Debug log, only when `<ENV>_LAYER_LOG` names a file.
pub(crate) fn log(msg: &str) {
    static PATH: OnceLock<Option<String>> = OnceLock::new();
    let Some(p) = PATH.get_or_init(|| {
        pellicle_gamecap::brand::var_os("LAYER_LOG").and_then(|v| v.into_string().ok())
    }) else {
        return;
    };
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
    {
        let _ = writeln!(
            f,
            "[{}-layer {}] {msg}",
            pellicle_gamecap::brand::NAME,
            std::process::id()
        );
    }
}

/// Run `f`, turning a panic into `None` (and a log line) instead of an abort.
pub(crate) fn guard<R>(what: &str, f: impl FnOnce() -> R) -> Option<R> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => Some(r),
        Err(_) => {
            log(&format!("panic in {what}; capture disabled for it"));
            None
        }
    }
}

/// Why this process shouldn't have the layer, if it shouldn't.
fn skip_reason() -> Option<String> {
    use pellicle_gamecap::policy::{self, Decision};
    let who = policy::Who::current();
    match policy::decide(&who, &policy::Local::load(), policy::forced_by_env()) {
        Decision::Record => None,
        Decision::Skip(r) => Some(r),
    }
}

// ------------------------------------------------------------ entry points

#[unsafe(no_mangle)]
pub unsafe extern "system" fn pellicle_vkNegotiateLoaderLayerInterfaceVersion(
    p: *mut NegotiateLayerInterface,
) -> vk::Result {
    let Some(n) = (unsafe { p.as_mut() }) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    // Decline to load (the loader then skips this layer entirely) in games
    // the app mustn't touch: anti-cheat, switched off, or not a known game.
    if let Some(reason) = guard("policy", skip_reason).flatten() {
        log(&format!("not loading: {reason}"));
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    }
    if n.s_type != LAYER_NEGOTIATE_INTERFACE_STRUCT {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    }
    if n.loader_layer_interface_version > 2 {
        n.loader_layer_interface_version = 2;
    }
    n.pfn_get_instance_proc_addr = Some(get_instance_proc_addr);
    n.pfn_get_device_proc_addr = Some(get_device_proc_addr);
    n.pfn_get_physical_device_proc_addr = std::ptr::null();
    vk::Result::SUCCESS
}

macro_rules! hook {
    ($name:expr, $f:expr) => {
        if $name == $f.0 {
            return Some(unsafe {
                std::mem::transmute::<*const (), unsafe extern "system" fn()>($f.1 as *const ())
            });
        }
    };
}

fn device_hook(name: &CStr) -> vk::PFN_vkVoidFunction {
    hook!(
        name,
        (c"vkGetDeviceProcAddr", get_device_proc_addr as *const ())
    );
    hook!(name, (c"vkDestroyDevice", destroy_device as *const ()));
    hook!(
        name,
        (c"vkCreateSwapchainKHR", create_swapchain as *const ())
    );
    hook!(
        name,
        (c"vkDestroySwapchainKHR", destroy_swapchain as *const ())
    );
    hook!(name, (c"vkQueuePresentKHR", queue_present as *const ()));
    hook!(name, (c"vkGetDeviceQueue", get_device_queue as *const ()));
    hook!(name, (c"vkGetDeviceQueue2", get_device_queue2 as *const ()));
    None
}

unsafe extern "system" fn get_instance_proc_addr(
    instance: vk::Instance,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    let n = unsafe { CStr::from_ptr(name) };
    hook!(
        n,
        (
            c"vkGetInstanceProcAddr",
            get_instance_proc_addr as *const ()
        )
    );
    hook!(n, (c"vkCreateInstance", create_instance as *const ()));
    hook!(n, (c"vkDestroyInstance", destroy_instance as *const ()));
    hook!(n, (c"vkCreateDevice", create_device as *const ()));
    if let Some(f) = device_hook(n) {
        return Some(f);
    }
    let d = instance_data(key(instance))?;
    unsafe { (d.next_gipa)(instance, name) }
}

unsafe extern "system" fn get_device_proc_addr(
    device: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    let n = unsafe { CStr::from_ptr(name) };
    let d = device_data(key(device))?;
    // Only hand out our hooks for functions the next layer has.
    let next = unsafe { (d.next_gdpa)(device, name) };
    next?;
    device_hook(n).or(next)
}

// ------------------------------------------------------------ instance

// Clippy 1.95 wants the loader-chain walk rewritten; it stays as it was first written
// until a real Steam session is confirmed to record (then simplify).
#[allow(clippy::nonminimal_bool)]
unsafe extern "system" fn create_instance(
    info: *const vk::InstanceCreateInfo<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Instance,
) -> vk::Result {
    unsafe {
        // Find our link in the chain and advance it for the next layer.
        let mut p = (*info).p_next as *mut LayerInstanceCreateInfo;
        while !p.is_null()
            && !((*p).s_type == LOADER_INSTANCE_CREATE_INFO && (*p).function == VK_LAYER_LINK_INFO)
        {
            p = (*p).p_next as *mut LayerInstanceCreateInfo;
        }
        if p.is_null() || (*p).layer_info.is_null() {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        }
        let link = (*p).layer_info;
        let next_gipa = (*link).next_gipa;
        (*p).layer_info = (*link).p_next;
        let Some(next_create) = next_gipa(vk::Instance::null(), c"vkCreateInstance".as_ptr())
        else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let next_create: vk::PFN_vkCreateInstance = std::mem::transmute(next_create);
        let r = next_create(info, alloc, out);
        if r != vk::Result::SUCCESS {
            return r;
        }
        let handle = *out;
        let api_version = (*info)
            .p_application_info
            .as_ref()
            .map(|a| a.api_version)
            .filter(|v| *v != 0)
            .unwrap_or(vk::API_VERSION_1_0);
        guard("create_instance", || {
            let fns = ash::Instance::load(
                &ash::StaticFn {
                    get_instance_proc_addr: next_gipa,
                },
                handle,
            );
            let d = Arc::new(InstanceData {
                handle,
                next_gipa,
                fns,
                api_version,
            });
            INSTANCES
                .lock()
                .expect("instances")
                .get_or_insert_with(HashMap::new)
                .insert(key(handle), d);
            log(&format!(
                "instance created (api {}.{})",
                vk::api_version_major(api_version),
                vk::api_version_minor(api_version)
            ));
        });
        r
    }
}

unsafe extern "system" fn destroy_instance(
    instance: vk::Instance,
    alloc: *const vk::AllocationCallbacks<'_>,
) {
    let d = INSTANCES
        .lock()
        .ok()
        .and_then(|mut g| g.as_mut()?.remove(&key(instance)));
    if let Some(d) = d {
        unsafe { (d.fns.fp_v1_0().destroy_instance)(instance, alloc) };
    }
}

// ------------------------------------------------------------ device

// Clippy 1.95 wants the loader-chain walk rewritten; it stays as it was first written
// until a real Steam session is confirmed to record (then simplify).
#[allow(clippy::nonminimal_bool)]
unsafe extern "system" fn create_device(
    physical: vk::PhysicalDevice,
    info: *const vk::DeviceCreateInfo<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::Device,
) -> vk::Result {
    unsafe {
        let mut p = (*info).p_next as *mut LayerDeviceCreateInfo;
        while !p.is_null()
            && !((*p).s_type == LOADER_DEVICE_CREATE_INFO && (*p).function == VK_LAYER_LINK_INFO)
        {
            p = (*p).p_next as *mut LayerDeviceCreateInfo;
        }
        if p.is_null() || (*p).layer_info.is_null() {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        }
        let link = (*p).layer_info;
        let (next_gipa, next_gdpa) = ((*link).next_gipa, (*link).next_gdpa);
        (*p).layer_info = (*link).p_next;
        // The loader's callback for dispatchable objects we create (command buffers).
        let mut set_loader_data: Option<capture::SetLoaderData> = None;
        let mut q = (*info).p_next as *const LayerDeviceCreateInfo;
        while !q.is_null() {
            if (*q).s_type == LOADER_DEVICE_CREATE_INFO && (*q).function == VK_LOADER_DATA_CALLBACK
            {
                set_loader_data = Some(std::mem::transmute::<
                    *mut LayerDeviceLink,
                    capture::SetLoaderData,
                >((*q).layer_info));
                break;
            }
            q = (*q).p_next as *const LayerDeviceCreateInfo;
        }
        let Some(inst) = instance_data(key(physical)) else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let Some(next_create) = next_gipa(inst.handle, c"vkCreateDevice".as_ptr()) else {
            return vk::Result::ERROR_INITIALIZATION_FAILED;
        };
        let next_create: vk::PFN_vkCreateDevice = std::mem::transmute(next_create);

        // Ask for the extensions capture needs, if the GPU has them all;
        // otherwise create the device exactly as asked and don't capture.
        let plan = guard("plan extensions", || {
            capture::plan_extensions(&inst, physical, &*info)
        })
        .flatten();
        let mut patched_ok = false;
        let r = match &plan {
            Some(plan) => {
                let mut patched = *info;
                patched.enabled_extension_count = plan.names.len() as u32;
                patched.pp_enabled_extension_names = plan.names.as_ptr();
                let r = next_create(physical, &patched, alloc, out);
                if r == vk::Result::SUCCESS {
                    patched_ok = true;
                    r
                } else {
                    log(&format!(
                        "device with capture extensions failed ({r:?}); creating it as asked"
                    ));
                    next_create(physical, info, alloc, out)
                }
            }
            None => next_create(physical, info, alloc, out),
        };
        if r != vk::Result::SUCCESS {
            return r;
        }
        let handle = *out;
        let capture_ok = patched_ok && set_loader_data.is_some();
        let enabled: Vec<*const c_char> = plan.map(|p| p.names).unwrap_or_default();
        guard("create_device", || {
            let fns = ash::Device::load_with(
                |n| {
                    std::mem::transmute::<vk::PFN_vkVoidFunction, *const c_void>(next_gdpa(
                        handle,
                        n.as_ptr(),
                    ))
                },
                handle,
            );
            let mut ifn = inst.fns.fp_v1_0().clone();
            ifn.get_device_proc_addr = next_gdpa;
            let inst_fns = ash::Instance::from_parts_1_3(
                inst.handle,
                ifn,
                inst.fns.fp_v1_1().clone(),
                inst.fns.fp_v1_3().clone(),
            );
            let swapchain_fns = ash::khr::swapchain::Device::new(&inst_fns, &fns);
            let d = Arc::new(DeviceData {
                handle,
                physical,
                instance: inst.clone(),
                next_gdpa,
                fns,
                inst_fns,
                swapchain_fns,
                capture: Mutex::new(None),
            });
            if capture_ok {
                let c = capture::DeviceCapture::new(&d, &enabled, set_loader_data);
                *d.capture.lock().expect("capture") = c;
            }
            DEVICES
                .lock()
                .expect("devices")
                .get_or_insert_with(HashMap::new)
                .insert(key(handle), d);
            log(&format!(
                "device created (capture {})",
                if capture_ok { "possible" } else { "off" }
            ));
        });
        r
    }
}

unsafe extern "system" fn destroy_device(
    device: vk::Device,
    alloc: *const vk::AllocationCallbacks<'_>,
) {
    let d = DEVICES
        .lock()
        .ok()
        .and_then(|mut g| g.as_mut()?.remove(&key(device)));
    if let Some(d) = d {
        guard("destroy_device", || {
            if let Some(mut c) = d.capture.lock().expect("capture").take() {
                c.destroy(&d);
            }
        });
        unsafe { (d.fns.fp_v1_0().destroy_device)(device, alloc) };
    }
}

// ------------------------------------------------------------ swapchain

unsafe extern "system" fn create_swapchain(
    device: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    alloc: *const vk::AllocationCallbacks<'_>,
    out: *mut vk::SwapchainKHR,
) -> vk::Result {
    let Some(d) = device_data(key(device)) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let next = d.swapchain_fns.fp().create_swapchain_khr;
    unsafe {
        // Capture copies from the swapchain images, so they need TRANSFER_SRC.
        // If adding it fails, create the swapchain exactly as asked.
        let want = guard("swapchain usage", || {
            d.capture
                .lock()
                .expect("capture")
                .as_ref()
                .is_some_and(|c| c.supports_usage(&d, &*info))
        })
        .unwrap_or(false);
        let mut r = vk::Result::ERROR_INITIALIZATION_FAILED;
        let mut patched_ok = false;
        // HDR swapchains are also read by the tone-mapping shader.
        let mut need = vk::ImageUsageFlags::TRANSFER_SRC;
        if tonemap::Mode::of((*info).image_color_space).is_some() {
            need |= vk::ImageUsageFlags::SAMPLED;
        }
        if want && !(*info).image_usage.contains(need) {
            let mut patched = *info;
            patched.image_usage |= need;
            r = next(device, &patched, alloc, out);
            patched_ok = r == vk::Result::SUCCESS;
        } else if want {
            r = next(device, info, alloc, out);
            patched_ok = r == vk::Result::SUCCESS;
        }
        if !patched_ok {
            r = next(device, info, alloc, out);
        }
        if r == vk::Result::SUCCESS {
            let sc = *out;
            let old = (*info).old_swapchain;
            guard("swapchain created", || {
                if let Some(c) = d.capture.lock().expect("capture").as_mut() {
                    if old != vk::SwapchainKHR::null() {
                        c.swapchain_destroyed(&d, old);
                    }
                    c.swapchain_created(&d, sc, &*info, patched_ok);
                }
            });
            log(&format!(
                "swapchain {}x{} {:?} {:?} (capture {})",
                (*info).image_extent.width,
                (*info).image_extent.height,
                (*info).image_format,
                (*info).image_color_space,
                if patched_ok { "on" } else { "off" }
            ));
        }
        r
    }
}

unsafe extern "system" fn destroy_swapchain(
    device: vk::Device,
    sc: vk::SwapchainKHR,
    alloc: *const vk::AllocationCallbacks<'_>,
) {
    let Some(d) = device_data(key(device)) else {
        return;
    };
    guard("swapchain destroyed", || {
        if let Some(c) = d.capture.lock().expect("capture").as_mut() {
            c.swapchain_destroyed(&d, sc);
        }
    });
    unsafe { (d.swapchain_fns.fp().destroy_swapchain_khr)(device, sc, alloc) };
}

unsafe extern "system" fn queue_present(
    queue: vk::Queue,
    info: *const vk::PresentInfoKHR<'_>,
) -> vk::Result {
    let Some(d) = device_data(key(queue)) else {
        return vk::Result::ERROR_DEVICE_LOST;
    };
    let next = d.swapchain_fns.fp().queue_present_khr;
    guard("count", capture::count_present);
    unsafe {
        // Capture may record a copy that waits on the app's semaphores and
        // signals its own; the present then waits on that instead.
        let replaced = guard("present", || {
            d.capture
                .lock()
                .expect("capture")
                .as_mut()
                .and_then(|c| c.on_present(&d, queue, &*info))
        })
        .flatten();
        match replaced {
            Some(sem) => {
                let mut patched = *info;
                let waits = [sem];
                patched.wait_semaphore_count = 1;
                patched.p_wait_semaphores = waits.as_ptr();
                next(queue, &patched)
            }
            None => next(queue, info),
        }
    }
}

// ------------------------------------------------------------ queues

unsafe extern "system" fn get_device_queue(
    device: vk::Device,
    family: u32,
    index: u32,
    out: *mut vk::Queue,
) {
    let Some(d) = device_data(key(device)) else {
        return;
    };
    unsafe {
        (d.fns.fp_v1_0().get_device_queue)(device, family, index, out);
        let q = *out;
        guard("queue", || {
            if let Some(c) = d.capture.lock().expect("capture").as_mut() {
                c.queue_created(q, family);
            }
        });
    }
}

unsafe extern "system" fn get_device_queue2(
    device: vk::Device,
    info: *const vk::DeviceQueueInfo2<'_>,
    out: *mut vk::Queue,
) {
    let Some(d) = device_data(key(device)) else {
        return;
    };
    unsafe {
        (d.fns.fp_v1_1().get_device_queue2)(device, info, out);
        let (q, family) = (*out, (*info).queue_family_index);
        guard("queue", || {
            if let Some(c) = d.capture.lock().expect("capture").as_mut() {
                c.queue_created(q, family);
            }
        });
    }
}
