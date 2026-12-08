//! Run inside a Flatpak sandbox to check game capture's plumbing there:
//! creates a Vulkan device (where the capture layer decides whether to load),
//! then says Hello to the recorder over the socket a sandboxed layer would use.
//!   flatpak run --command=/path/in/app/data/flatpak_probe APP_ID
use std::os::fd::AsRawFd;

use ash::vk;
use pellicle_gamecap::{self as proto, Hello, Msg, policy};

fn main() {
    let who = policy::Who::current();
    println!("who: {who:?}");
    unsafe {
        let entry = ash::Entry::load().expect("Vulkan loader");
        let app = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
        let inst = entry
            .create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app),
                None,
            )
            .expect("instance");
        let pd = inst.enumerate_physical_devices().expect("devices")[0];
        let prio = [1.0];
        let q = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(0)
            .queue_priorities(&prio)];
        let dev = inst
            .create_device(
                pd,
                &vk::DeviceCreateInfo::default().queue_create_infos(&q),
                None,
            )
            .expect("device");
        println!("vulkan device: ok");
        dev.destroy_device(None);
        inst.destroy_instance(None);
    }
    let Some(path) = proto::socket_path() else {
        println!("socket: no path");
        return;
    };
    println!("socket: {}", path.display());
    let sock = match proto::connect(&path) {
        Ok(s) => s,
        Err(e) => {
            println!("socket: connect failed: {e}");
            return;
        }
    };
    let hello = Msg::Hello(Hello {
        version: proto::VERSION,
        pid: std::process::id(),
        render_major: 0,
        render_minor: 0,
        steam_app_id: who.steam_app_id,
        exe: who.exe.clone(),
        flatpak_id: who.flatpak_id.clone(),
        forced: policy::forced_by_env(),
    });
    proto::send(sock.as_raw_fd(), &hello, &[]).expect("send");
    let mut p = libc::pollfd {
        fd: sock.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    unsafe { libc::poll(&mut p, 1, 5000) };
    match proto::recv(sock.as_raw_fd()) {
        Ok(Some((m, _))) => println!("recorder answered: {m:?}"),
        other => println!("recorder: no answer ({other:?})"),
    }
}
