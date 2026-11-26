//! Write a window of ring-buffer packets to a Matroska file.

use std::ffi::CString;
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, bail};
use ffmpeg_sys_next as ff;

use crate::encoder::{StreamParams, TIME_BASE};
use crate::ring::{Packet, is_video};

/// One video track of a file: a monitor (or the game), with its encoder's
/// parameters.
#[derive(Clone)]
pub struct VideoTrack {
    pub stream: u8,
    /// The monitor's name; `None` when there's only one video track.
    pub title: Option<String>,
    pub params: std::sync::Arc<StreamParams>,
}

impl VideoTrack {
    /// The only video track of a one-monitor (or game) file.
    #[cfg(test)]
    pub fn only(params: std::sync::Arc<StreamParams>) -> [VideoTrack; 1] {
        [VideoTrack {
            stream: 0,
            title: None,
            params,
        }]
    }
}

/// Add the video tracks to `oc`, in order, and record their output indexes.
///
/// # Safety
/// `oc` must be a valid output context without a header written yet.
unsafe fn add_video(
    oc: *mut ff::AVFormatContext,
    video: &[VideoTrack],
    fps: Option<i32>,
    map: &mut [Option<i32>; 256],
) -> Result<()> {
    unsafe {
        for v in video {
            let st = ff::avformat_new_stream(oc, ptr::null());
            if st.is_null() {
                bail!("new stream");
            }
            check(
                ff::avcodec_parameters_copy((*st).codecpar, v.params.as_ptr()),
                "stream parameters",
            )?;
            (*st).time_base = TIME_BASE;
            if let Some(fps) = fps {
                (*st).avg_frame_rate = ff::AVRational { num: fps, den: 1 };
            }
            if let Some(title) = &v.title {
                let t = CString::new(title.as_str())?;
                ff::av_dict_set(&mut (*st).metadata, c"title".as_ptr(), t.as_ptr(), 0);
            }
            map[v.stream as usize] = Some((*st).index);
        }
    }
    Ok(())
}

fn check(r: i32, what: &str) -> Result<()> {
    if r < 0 {
        bail!("{what}: FFmpeg error {r}");
    }
    Ok(())
}

/// Write `packets` (each video track starting on a keyframe) to `path`.
/// Timestamps are shifted so the earliest video picture is at zero. Writes
/// to a temporary name and renames on success. (Tests; the recorder gives
/// its frame rate to [`write_mkv_at`].)
#[cfg(test)]
pub fn write_mkv(
    path: &Path,
    video: &[VideoTrack],
    audio: &[(u8, String, std::sync::Arc<StreamParams>)],
    packets: &[Packet],
) -> Result<()> {
    write_mkv_at(path, video, audio, packets, None)
}

/// [`write_mkv`] with the recording's frame rate given (`None`: inferred from
/// the first track's typical gap). Players that time AV1 by frame count use
/// the declared rate, so a recorder that knows it says it.
pub fn write_mkv_at(
    path: &Path,
    video: &[VideoTrack],
    audio: &[(u8, String, std::sync::Arc<StreamParams>)],
    packets: &[Packet],
    fps: Option<u32>,
) -> Result<()> {
    if !packets.iter().any(|p| p.stream == 0) {
        bail!("nothing buffered yet")
    }
    let base = packets
        .iter()
        .filter(|p| is_video(p.stream) && video.iter().any(|v| v.stream == p.stream))
        .map(|p| p.pts_us)
        .min()
        .expect("a video packet");
    let tmp = path.with_extension("mkv.part");
    let c_tmp = CString::new(tmp.to_string_lossy().as_bytes())?;
    unsafe {
        let mut oc: *mut ff::AVFormatContext = ptr::null_mut();
        check(
            ff::avformat_alloc_output_context2(
                &mut oc,
                ptr::null(),
                c"matroska".as_ptr(),
                c_tmp.as_ptr(),
            ),
            "output context",
        )?;
        let result = (|| -> Result<()> {
            // Output stream index for each source stream: video first, then audio in order.
            let mut map: [Option<i32>; 256] = [None; 256];
            let fps = fps.map(|f| f as i32).or_else(|| nominal_fps(packets));
            add_video(oc, video, fps, &mut map)?;
            for (src, title, par) in audio {
                let ast = ff::avformat_new_stream(oc, ptr::null());
                if ast.is_null() {
                    bail!("new audio stream");
                }
                check(
                    ff::avcodec_parameters_copy((*ast).codecpar, par.as_ptr()),
                    "audio parameters",
                )?;
                (*ast).time_base = TIME_BASE;
                let t = CString::new(title.as_str())?;
                ff::av_dict_set(&mut (*ast).metadata, c"title".as_ptr(), t.as_ptr(), 0);
                map[*src as usize] = Some((*ast).index);
            }
            check(
                ff::avio_open(&mut (*oc).pb, c_tmp.as_ptr(), ff::AVIO_FLAG_WRITE),
                "open file",
            )?;
            check(
                ff::avformat_write_header(oc, ptr::null_mut()),
                "write header",
            )?;
            let pkt = ff::av_packet_alloc();
            let (times, durations) = timing(packets, base);
            // Spilled packets are read back from disk one at a time.
            let mut from_disk = Vec::new();
            for (i, p) in packets.iter().enumerate() {
                let Some(idx) = map[p.stream as usize] else {
                    continue;
                };
                let out_st = *(*oc).streams.add(idx as usize);
                let ts = times[i];
                let data: &[u8] = match &p.disk {
                    Some(d) => {
                        if let Err(e) = d.read(&mut from_disk) {
                            let mut pkt = pkt;
                            ff::av_packet_free(&mut pkt);
                            bail!("reading the buffer from disk: {e}");
                        }
                        &from_disk
                    }
                    None => &p.data,
                };
                (*pkt).data = data.as_ptr() as *mut u8;
                (*pkt).size = data.len() as i32;
                (*pkt).stream_index = idx;
                (*pkt).flags = if p.key { ff::AV_PKT_FLAG_KEY } else { 0 };
                (*pkt).pts = ff::av_rescale_q(ts, TIME_BASE, (*out_st).time_base);
                (*pkt).dts = (*pkt).pts;
                // Players (GStreamer's AV1 decoders among them) drop timestamps
                // of frames that have neither a duration nor a frame rate.
                (*pkt).duration = ff::av_rescale_q(durations[i], TIME_BASE, (*out_st).time_base);
                let r = ff::av_write_frame(oc, pkt);
                // av_write_frame doesn't take ownership of non-refcounted data.
                (*pkt).data = ptr::null_mut();
                (*pkt).size = 0;
                if r < 0 {
                    let mut pkt = pkt;
                    ff::av_packet_free(&mut pkt);
                    bail!("write packet: FFmpeg error {r}");
                }
            }
            let mut pkt = pkt;
            ff::av_packet_free(&mut pkt);
            check(ff::av_write_trailer(oc), "write trailer")?;
            Ok(())
        })();
        if !(*oc).pb.is_null() {
            ff::avio_closep(&mut (*oc).pb);
        }
        ff::avformat_free_context(oc);
        if let Err(e) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    }
    std::fs::rename(&tmp, path).with_context(|| format!("rename to {}", path.display()))?;
    Ok(())
}

/// A packet waiting for the next one of its stream: (time, keyframe, data).
type Held = (i64, bool, std::sync::Arc<[u8]>);

/// A Matroska file written as packets arrive (a full-session recording).
/// It starts at the first video keyframe; each packet is held until the next
/// one of its stream gives its duration. Writes to `<path>.part` and renames
/// on `finish`.
pub struct MkvWriter {
    oc: *mut ff::AVFormatContext,
    map: [Option<i32>; 256],
    held: [Option<Held>; 256],
    last: [i64; 256],
    last_dur: [i64; 256],
    /// Video tracks after the first wait for their own keyframe.
    started: [bool; 256],
    base: Option<i64>,
    tmp: std::path::PathBuf,
    path: std::path::PathBuf,
}

// SAFETY: the context is only used by the thread that owns the writer.
unsafe impl Send for MkvWriter {}

impl MkvWriter {
    pub fn create(
        path: &Path,
        video: &[VideoTrack],
        audio: &[(u8, String, std::sync::Arc<StreamParams>)],
        fps: u32,
    ) -> Result<Self> {
        let tmp = path.with_extension("mkv.part");
        let c_tmp = CString::new(tmp.to_string_lossy().as_bytes())?;
        let mut w = Self {
            oc: ptr::null_mut(),
            map: [None; 256],
            held: [const { None }; 256],
            last: [i64::MIN; 256],
            last_dur: [0; 256],
            started: [false; 256],
            base: None,
            tmp: tmp.clone(),
            path: path.to_path_buf(),
        };
        unsafe {
            check(
                ff::avformat_alloc_output_context2(
                    &mut w.oc,
                    ptr::null(),
                    c"matroska".as_ptr(),
                    c_tmp.as_ptr(),
                ),
                "output context",
            )?;
            add_video(w.oc, video, Some(fps.max(1) as i32), &mut w.map)?;
            for (src, title, par) in audio {
                let ast = ff::avformat_new_stream(w.oc, ptr::null());
                if ast.is_null() {
                    bail!("new audio stream");
                }
                check(
                    ff::avcodec_parameters_copy((*ast).codecpar, par.as_ptr()),
                    "audio parameters",
                )?;
                (*ast).time_base = TIME_BASE;
                let t = CString::new(title.as_str())?;
                ff::av_dict_set(&mut (*ast).metadata, c"title".as_ptr(), t.as_ptr(), 0);
                w.map[*src as usize] = Some((*ast).index);
            }
            check(
                ff::avio_open(&mut (*w.oc).pb, c_tmp.as_ptr(), ff::AVIO_FLAG_WRITE),
                "open file",
            )?;
            check(
                ff::avformat_write_header(w.oc, ptr::null_mut()),
                "write header",
            )?;
        }
        Ok(w)
    }

    pub fn push(&mut self, p: &Packet) -> Result<()> {
        if self.base.is_none() {
            if p.stream != 0 || !p.key {
                return Ok(());
            }
            self.base = Some(p.pts_us);
        }
        let base = self.base.expect("base");
        // Audio from before the first frame isn't kept.
        if p.pts_us < base || self.map[p.stream as usize].is_none() {
            return Ok(());
        }
        let s = p.stream as usize;
        if is_video(p.stream) && !self.started[s] {
            if !p.key {
                return Ok(());
            }
            self.started[s] = true;
        }
        let mut ts = p.pts_us - base;
        if ts <= self.last[s] {
            ts = self.last[s] + 1;
        }
        self.last[s] = ts;
        if let Some((t0, key, data)) = self.held[s].take() {
            let d = ts - t0;
            self.last_dur[s] = d;
            self.write(s, t0, d, key, data)?;
        }
        self.held[s] = Some((ts, p.key, p.data.clone()));
        Ok(())
    }

    fn write(
        &mut self,
        s: usize,
        ts: i64,
        dur: i64,
        key: bool,
        data: std::sync::Arc<[u8]>,
    ) -> Result<()> {
        let idx = self.map[s].expect("mapped");
        unsafe {
            let out_st = *(*self.oc).streams.add(idx as usize);
            let pkt = ff::av_packet_alloc();
            // The interleaver keeps packets: hand it a reference-counted
            // buffer that owns a reference to the ring's data (no copy).
            let (ptr_, len) = (data.as_ptr() as *mut u8, data.len());
            let owner = Box::into_raw(Box::new(data)) as *mut std::ffi::c_void;
            let buf = ff::av_buffer_create(
                ptr_,
                len,
                Some(free_arc),
                owner,
                ff::AV_BUFFER_FLAG_READONLY,
            );
            if buf.is_null() {
                free_arc(owner, ptr_);
                let mut pkt = pkt;
                ff::av_packet_free(&mut pkt);
                bail!("packet buffer");
            }
            (*pkt).buf = buf;
            (*pkt).data = ptr_;
            (*pkt).size = len as i32;
            (*pkt).stream_index = idx;
            (*pkt).flags = if key { ff::AV_PKT_FLAG_KEY } else { 0 };
            (*pkt).pts = ff::av_rescale_q(ts, TIME_BASE, (*out_st).time_base);
            (*pkt).dts = (*pkt).pts;
            (*pkt).duration = ff::av_rescale_q(dur.max(1), TIME_BASE, (*out_st).time_base);
            let r = ff::av_interleaved_write_frame(self.oc, pkt);
            let mut pkt = pkt;
            ff::av_packet_free(&mut pkt);
            check(r, "write packet")
        }
    }

    /// Write what's held, close the file and give it its final name. Returns
    /// `None` (and deletes it) when no video was written.
    pub fn finish(mut self) -> Result<Option<std::path::PathBuf>> {
        let started = self.base.is_some();
        let mut result = Ok(());
        for s in 0..256 {
            if let Some((t, key, data)) = self.held[s].take() {
                let d = self.last_dur[s].max(1);
                if result.is_ok() {
                    result = self.write(s, t, d, key, data);
                }
            }
        }
        unsafe {
            if result.is_ok() {
                result = check(ff::av_write_trailer(self.oc), "write trailer");
            }
            self.close();
        }
        if !started || result.is_err() {
            let _ = std::fs::remove_file(&self.tmp);
            return result.map(|()| None);
        }
        std::fs::rename(&self.tmp, &self.path)
            .with_context(|| format!("rename to {}", self.path.display()))?;
        Ok(Some(self.path.clone()))
    }

    unsafe fn close(&mut self) {
        unsafe {
            if !self.oc.is_null() {
                if !(*self.oc).pb.is_null() {
                    ff::avio_closep(&mut (*self.oc).pb);
                }
                ff::avformat_free_context(self.oc);
                self.oc = ptr::null_mut();
            }
        }
    }
}

impl Drop for MkvWriter {
    fn drop(&mut self) {
        // Not finished (creating it failed part-way): don't leave a `.part`.
        if !self.oc.is_null() {
            unsafe { self.close() };
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

/// Frees what `MkvWriter::write` gave FFmpeg: the boxed reference.
unsafe extern "C" fn free_arc(owner: *mut std::ffi::c_void, _data: *mut u8) {
    drop(unsafe { Box::from_raw(owner as *mut std::sync::Arc<[u8]>) });
}

/// Per-packet output time and duration (microseconds, file starting at
/// `base`). Each stream's times are kept strictly increasing; a packet lasts
/// until the next one of its stream, and the last one as long as the one before.
fn timing(packets: &[Packet], base: i64) -> (Vec<i64>, Vec<i64>) {
    let mut times = Vec::with_capacity(packets.len());
    let mut last = [i64::MIN; 256];
    for p in packets {
        let mut ts = (p.pts_us - base).max(0);
        let l = &mut last[p.stream as usize];
        if ts <= *l {
            ts = *l + 1;
        }
        *l = ts;
        times.push(ts);
    }
    // A packet lasts until the next one of its stream.
    let mut durations = vec![0i64; packets.len()];
    let mut prev: [Option<usize>; 256] = [None; 256];
    for (i, p) in packets.iter().enumerate() {
        let s = p.stream as usize;
        if let Some(j) = prev[s] {
            durations[j] = times[i] - times[j];
        }
        prev[s] = Some(i);
    }
    // Each stream's last packet lasts as long as the one before it.
    let mut before: [Option<usize>; 256] = [None; 256];
    for (i, p) in packets.iter().enumerate() {
        let s = p.stream as usize;
        if prev[s] == Some(i) {
            durations[i] = before[s].map_or(1, |j| durations[j]).max(1);
        }
        before[s] = Some(i);
    }
    (times, durations)
}

/// The video's typical frame rate (median frame gap), for the file header.
fn nominal_fps(packets: &[Packet]) -> Option<i32> {
    let v: Vec<i64> = packets
        .iter()
        .filter(|p| p.stream == 0)
        .map(|p| p.pts_us)
        .collect();
    let mut gaps: Vec<i64> = v
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|g| *g > 0)
        .collect();
    if gaps.is_empty() {
        return None;
    }
    gaps.sort_unstable();
    let fps = (1_000_000.0 / gaps[gaps.len() / 2] as f64).round() as i32;
    (1..=500).contains(&fps).then_some(fps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn pk(stream: u8, ms: i64) -> Packet {
        Packet {
            stream,
            pts_us: ms * 1000,
            key: false,
            data: Arc::from(&b"x"[..]),
            disk: None,
        }
    }

    #[test]
    fn every_packet_gets_a_duration() {
        let p = [
            pk(0, 100),
            pk(1, 105),
            pk(0, 117),
            pk(1, 125),
            pk(0, 133),
            pk(0, 133),
        ];
        let (t, d) = timing(&p, 100_000);
        assert_eq!(t, vec![0, 5_000, 17_000, 25_000, 33_000, 33_001]);
        // Video: gaps to the next video frame; last copies the one before.
        assert_eq!((d[0], d[2], d[4], d[5]), (17_000, 16_000, 1, 1));
        // Audio: 20 ms apart, last one copies it.
        assert_eq!((d[1], d[3]), (20_000, 20_000));
        assert!(d.iter().all(|x| *x > 0));
    }

    #[test]
    fn frame_rate_from_median_gap() {
        let p: Vec<Packet> = (0..10).map(|i| pk(0, i * 16 + i / 3)).collect();
        assert_eq!(nominal_fps(&p), Some(63));
        assert_eq!(nominal_fps(&[pk(0, 0)]), None);
    }

    /// Demux the first stream of `path`: its parameters and packets, times
    /// in microseconds shifted by `offset_us`.
    fn demux(path: &Path, stream: u8, offset_us: i64) -> (Arc<StreamParams>, Vec<Packet>) {
        let c = CString::new(path.to_string_lossy().as_bytes()).unwrap();
        unsafe {
            let mut ic: *mut ff::AVFormatContext = ptr::null_mut();
            assert!(
                ff::avformat_open_input(&mut ic, c.as_ptr(), ptr::null(), ptr::null_mut()) >= 0
            );
            assert!(ff::avformat_find_stream_info(ic, ptr::null_mut()) >= 0);
            let st = *(*ic).streams;
            let params = Arc::new(StreamParams::from_par((*st).codecpar).unwrap());
            let tb = (*st).time_base;
            let pkt = ff::av_packet_alloc();
            let mut out = Vec::new();
            while ff::av_read_frame(ic, pkt) >= 0 {
                if (*pkt).stream_index == 0 {
                    let pts = if (*pkt).pts == ff::AV_NOPTS_VALUE {
                        (*pkt).dts
                    } else {
                        (*pkt).pts
                    };
                    out.push(Packet {
                        stream,
                        pts_us: ff::av_rescale_q(pts, tb, TIME_BASE) + offset_us,
                        key: (*pkt).flags & ff::AV_PKT_FLAG_KEY != 0,
                        data: Arc::from(std::slice::from_raw_parts(
                            (*pkt).data,
                            (*pkt).size as usize,
                        )),
                        disk: None,
                    });
                }
                ff::av_packet_unref(pkt);
            }
            let mut pkt = pkt;
            ff::av_packet_free(&mut pkt);
            ff::avformat_close_input(&mut ic);
            (params, out)
        }
    }

    fn ffmpeg(args: &[&str]) -> bool {
        std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Per stream: (type, width, title, start time, first packet is key).
    fn probe(path: &Path) -> Vec<(String, u32, String, f64)> {
        let out = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_entries"])
            .arg("stream=codec_type,width,start_time:stream_tags=title")
            .args(["-of", "compact=p=0:nk=0"])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| {
                let f: std::collections::HashMap<&str, &str> =
                    l.split('|').filter_map(|kv| kv.split_once('=')).collect();
                (
                    f.get("codec_type").unwrap_or(&"").to_string(),
                    f.get("width").and_then(|w| w.parse().ok()).unwrap_or(0),
                    f.get("tag:title").unwrap_or(&"").to_string(),
                    f.get("start_time")
                        .and_then(|t| t.parse().ok())
                        .unwrap_or(-1.0),
                )
            })
            .collect()
    }

    /// Decode errors for video track `i` (empty when it decodes cleanly).
    fn decode_errors(path: &Path, i: usize) -> String {
        let out = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(path)
            .args(["-map", &format!("0:v:{i}"), "-f", "null", "-"])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// Two monitors (different sizes, clocks a few ms apart) and an audio
    /// track, encoded by FFmpeg, go through the ring and both writers: the
    /// file has one titled video track per monitor, each starting on a
    /// keyframe at the same moment and decoding cleanly.
    #[test]
    fn two_monitor_files() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b, s) = (
            dir.path().join("a.mkv"),
            dir.path().join("b.mkv"),
            dir.path().join("s.mka"),
        );
        let x264 = [
            "-c:v",
            "libx264",
            "-g",
            "30",
            "-keyint_min",
            "30",
            "-sc_threshold",
            "0",
            "-bf",
            "0",
            "-pix_fmt",
            "yuv420p",
        ];
        let mut ok = ffmpeg(
            &[
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc=size=320x180:rate=30:duration=4",
                ][..],
                &x264,
                &[a.to_str().unwrap()],
            ]
            .concat(),
        );
        ok &= ffmpeg(
            &[
                &[
                    "-f",
                    "lavfi",
                    "-i",
                    "testsrc2=size=256x144:rate=30:duration=4",
                ][..],
                &x264,
                &[b.to_str().unwrap()],
            ]
            .concat(),
        );
        ok &= ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=4",
            "-c:a",
            "libopus",
            s.to_str().unwrap(),
        ]);
        if !ok {
            eprintln!("skipping: FFmpeg can't make the test streams (libx264, libopus)");
            return;
        }
        let (pa, va) = demux(&a, 0, 1_000_000);
        let (pb, vb) = demux(&b, crate::ring::EXTRA_VIDEO, 1_004_000);
        let (ps, au) = demux(&s, 1, 1_000_000);
        let mut all: Vec<Packet> = va.iter().chain(&vb).chain(&au).cloned().collect();
        all.sort_by_key(|p| p.pts_us);
        let mut ring = crate::ring::Ring::new(60);
        let (tx, rx) = std::sync::mpsc::sync_channel(crate::ring::TAP_BACKLOG);
        ring.set_tap(Some(tx));
        for p in &all {
            ring.push(p.clone());
        }
        ring.set_tap(None);
        let video = [
            VideoTrack {
                stream: 0,
                title: Some("DP-1 · 320×180".into()),
                params: pa.clone(),
            },
            VideoTrack {
                stream: crate::ring::EXTRA_VIDEO,
                title: Some("HDMI-A-1 · 256×144".into()),
                params: pb,
            },
        ];
        let audio = vec![(1u8, "Game".to_string(), ps)];

        let check = |path: &Path| {
            let streams = probe(path);
            assert_eq!(streams.len(), 3, "{streams:?}");
            assert_eq!(
                (streams[0].0.as_str(), streams[0].1, streams[0].2.as_str()),
                ("video", 320, "DP-1 · 320×180")
            );
            assert_eq!(
                (streams[1].0.as_str(), streams[1].1, streams[1].2.as_str()),
                ("video", 256, "HDMI-A-1 · 256×144")
            );
            assert_eq!(
                (streams[2].0.as_str(), streams[2].2.as_str()),
                ("audio", "Game")
            );
            assert!(
                (streams[0].3 - streams[1].3).abs() < 0.01,
                "tracks start together: {streams:?}"
            );
            for i in 0..2 {
                let e = decode_errors(path, i);
                assert!(e.is_empty(), "track {i}: {e}");
            }
        };

        // A save of the last 2 s: both tracks start on the keyframe 1 s in.
        let saved = dir.path().join("save.mkv");
        let packets = ring.window(Some(2));
        let first_b = packets
            .iter()
            .find(|p| p.stream == crate::ring::EXTRA_VIDEO)
            .unwrap();
        assert!(
            first_b.key && first_b.pts_us == 2_004_000,
            "{}",
            first_b.pts_us
        );
        write_mkv(&saved, &video, &audio, &packets).unwrap();
        check(&saved);

        // A full-session file from the tap.
        let session = dir.path().join("session.mkv");
        let mut w = MkvWriter::create(&session, &video, &audio, 30).unwrap();
        while let Ok(crate::ring::Tap::Packet(p)) = rx.try_recv() {
            w.push(&p).unwrap();
        }
        assert_eq!(w.finish().unwrap().as_deref(), Some(session.as_path()));
        check(&session);

        // A writer dropped without finishing leaves no `.part` behind.
        let dropped = dir.path().join("dropped.mkv");
        let mut w = MkvWriter::create(&dropped, &video, &audio, 30).unwrap();
        for p in ring.window(Some(1)) {
            w.push(&p).unwrap();
        }
        assert!(dropped.with_extension("mkv.part").exists());
        drop(w);
        assert!(!dropped.with_extension("mkv.part").exists() && !dropped.exists());

        // One monitor: one untitled video track, as before.
        let single = dir.path().join("single.mkv");
        let one = [VideoTrack {
            stream: 0,
            title: None,
            params: pa,
        }];
        let packets: Vec<Packet> = ring
            .window(Some(2))
            .into_iter()
            .filter(|p| p.stream == 0 || p.stream == 1)
            .collect();
        write_mkv(&single, &one, &audio, &packets).unwrap();
        let streams = probe(&single);
        assert_eq!(streams.len(), 2);
        assert_eq!(
            (streams[0].0.as_str(), streams[0].2.as_str()),
            ("video", "")
        );
        assert!(decode_errors(&single, 0).is_empty());
    }
}
