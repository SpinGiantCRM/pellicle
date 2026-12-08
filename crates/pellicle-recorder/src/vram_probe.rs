//! VRAM measurement for the NVENC path (run by hand on an NVIDIA machine):
//!   cargo test -p pellicle-recorder --release vram_probe -- --ignored --nocapture
use crate::backend::{self, Choice, Frame, Pixels};

fn vram_mib() -> u64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "--query-compute-apps=pid,used_memory",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (p, m) = l.split_once(',')?;
            (p.trim() == pid)
                .then(|| m.trim().parse::<u64>().ok())
                .flatten()
        })
        .sum()
}

#[test]
#[ignore]
fn vram_probe() {
    let (w, h) = (3840u32, 2160u32);
    let priority = std::env::var("PROBE_PRIORITY").unwrap_or_else(|_| "balanced".into());
    let codec = std::env::var("PROBE_CODEC").unwrap_or_else(|_| "av1".into());
    println!("probe: {priority} {codec} {w}x{h}");
    println!("start: {} MiB", vram_mib());
    let tunings: Vec<_> = crate::encoder::tunings_for(&priority, &codec)
        .into_iter()
        .map(|t| (codec.clone(), t))
        .collect();
    let mut be =
        backend::open_tuned(&Choice::Nvenc, &codec, "very_high", Some(&tunings), 60).unwrap();
    println!("backend (EGL+CUDA lib): {} MiB", vram_mib());
    let px = vec![0x40u8; (w * h * 4) as usize];
    let mut n = 0usize;
    for i in 0..40i64 {
        let f = Frame {
            size: (w, h),
            fourcc: crate::egl::DRM_FORMAT_XRGB8888,
            modifier: 0,
            pixels: Pixels::Shm {
                data: &px,
                stride: w * 4,
            },
        };
        be.encode(&f, i * 16_666, i % 120 == 0, &mut |_| n += 1)
            .unwrap();
        if i == 0 {
            println!("after first frame: {} MiB", vram_mib());
        }
    }
    println!("after 40 frames ({n} packets): {} MiB", vram_mib());
    println!("{}", be.describe());
    be.reset(&mut |_| ());
    println!("after reset: {} MiB", vram_mib());
}

#[test]
#[ignore]
fn vram_probe_ctx() {
    use ffmpeg_sys_next as ff;
    unsafe {
        let mut device = std::ptr::null_mut();
        let mut opts = std::ptr::null_mut();
        ff::av_dict_set(&mut opts, c"primary_ctx".as_ptr(), c"1".as_ptr(), 0);
        let r = ff::av_hwdevice_ctx_create(
            &mut device,
            ff::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            c"0".as_ptr(),
            opts,
            0,
        );
        assert!(r >= 0);
        println!("CUDA primary context: {} MiB", vram_mib());
    }
    let _egl = crate::egl::Egl::nvidia().unwrap();
    println!("+ NVIDIA EGL: {} MiB", vram_mib());
}
