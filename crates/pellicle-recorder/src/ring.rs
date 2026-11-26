//! Replay ring buffer of encoded packets: video tracks (one per monitor)
//! plus audio tracks.
//!
//! Presentation times are microseconds on one clock. The first video track
//! decides what is kept: trimming drops whole GOPs so the oldest retained
//! video packet is a keyframe, and audio older than that is dropped with it.
//! Other video tracks keep their GOPs back to the first track's oldest
//! picture. Windows start on a video keyframe and carry the audio from that
//! time on; other video tracks start on their keyframe at (or just after)
//! the same time.

use std::collections::VecDeque;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct Packet {
    /// 0 is the first video track; 1.. are audio tracks; `EXTRA_VIDEO` and
    /// up are further video tracks (other monitors).
    pub stream: u8,
    pub pts_us: i64,
    pub key: bool,
    /// The encoded data (empty once spilled to disk).
    pub data: Arc<[u8]>,
    /// Where the data went when the buffer spilled it to disk.
    pub disk: Option<crate::spill::DiskRef>,
}

/// Stream id of the second video track (the third is one more, and so on).
/// Audio takes 1.. upwards, so they never meet.
pub const EXTRA_VIDEO: u8 = 0x80;

/// Whether `stream` is a video track.
pub fn is_video(stream: u8) -> bool {
    stream == 0 || stream >= EXTRA_VIDEO
}

/// The stream id of video track `index` (0 = the first).
pub fn video_stream(index: usize) -> u8 {
    if index == 0 {
        0
    } else {
        EXTRA_VIDEO + (index - 1) as u8
    }
}

/// The video track index of `stream`, if it is video.
pub fn video_index(stream: u8) -> Option<usize> {
    match stream {
        0 => Some(0),
        s if s >= EXTRA_VIDEO => Some((s - EXTRA_VIDEO) as usize + 1),
        _ => None,
    }
}

/// What a tap (a full-session writer) receives.
pub enum Tap {
    Packet(Packet),
    /// The video restarted (new picture size): close the file, start another.
    Restart,
}

/// How far after the first track's starting keyframe another track's may be
/// and still count as the same moment (keyframes are forced on the same
/// second for every track, so they land within a frame of each other).
const KEY_SLACK_US: i64 = 100_000;
/// Another track's keyframe this much before the start is stale (an idle
/// track that stopped producing): the track starts at its next keyframe.
const STALE_KEY_US: i64 = 1_500_000;

#[derive(Default)]
pub struct Ring {
    /// Video tracks by index; [0] decides what is kept.
    video: Vec<VecDeque<Packet>>,
    audio: VecDeque<Packet>,
    bytes: usize,
    max_us: i64,
    /// Newest timestamp pushed on any track: "now" on the shared clock, so
    /// video that stopped (a game closed) ages out and audio stays bounded.
    newest_us: i64,
    /// The video source is gone (a game closed): its pictures age out once
    /// older than the buffer length. A still screen (no frames) keeps them.
    video_gone: bool,
    /// Bumped whenever the video is cleared, so every encoder starts a GOP.
    generation: u64,
    /// Every packet pushed is also sent here (full-session recording).
    tap: Option<std::sync::mpsc::SyncSender<Tap>>,
    /// The tap fell behind: video is skipped until the first track's next
    /// keyframe finds room (whole GOPs go, so the file stays decodable).
    tap_behind: bool,
    /// The oldest GOPs, moved to disk past `ram_cap` bytes in RAM.
    spill: Option<crate::spill::Spill>,
    /// Bytes of packet data kept in RAM before spilling (0: no limit).
    ram_cap: usize,
}

/// Messages the session writer may fall behind by (a few seconds of 4K
/// video and audio) before whole GOPs are skipped.
pub const TAP_BACKLOG: usize = 1024;

impl Ring {
    pub fn new(max_secs: u32) -> Self {
        Self {
            max_us: max_secs as i64 * 1_000_000,
            video: vec![VecDeque::new()],
            ..Default::default()
        }
    }

    /// Change the buffer length; trimming follows with the next packets.
    pub fn set_max_secs(&mut self, secs: u32) {
        self.max_us = secs as i64 * 1_000_000;
    }

    /// Bytes of packet data held in RAM.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Bytes of packet data spilled to disk.
    pub fn disk_bytes(&self) -> u64 {
        self.spill.as_ref().map_or(0, |s| s.bytes())
    }

    /// Spill the oldest GOPs to `spill` once RAM holds more than `cap`
    /// bytes. A ring that already has a spill keeps it.
    pub fn set_spill(&mut self, spill: crate::spill::Spill, cap: usize) {
        if self.spill.is_none() {
            self.spill = Some(spill);
        }
        self.ram_cap = cap;
    }

    /// Change the RAM limit; spilling follows with the next packets.
    pub fn set_ram_cap(&mut self, cap: usize) {
        self.ram_cap = cap;
    }

    /// Time of the oldest picture held on the first track (RAM or disk).
    fn oldest_video(&self) -> Option<i64> {
        self.spill
            .as_ref()
            .and_then(|s| s.packets.iter().find(|p| p.stream == 0))
            .or_else(|| self.video[0].front())
            .map(|p| p.pts_us)
    }

    fn first(&self) -> Option<&VecDeque<Packet>> {
        self.video.first()
    }

    /// Number of packets held on the first video track.
    pub fn len(&self) -> usize {
        self.first().map_or(0, |v| v.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Microseconds of video currently held (first track, RAM and disk).
    pub fn span_us(&self) -> i64 {
        match (self.oldest_video(), self.video[0].back()) {
            (Some(a), Some(b)) => b.pts_us - a,
            _ => 0,
        }
    }

    /// Changes each time the video is cleared.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Send every packet pushed from now on to `tap` (or stop, with `None`).
    /// Make it with `sync_channel(TAP_BACKLOG)`.
    pub fn set_tap(&mut self, tap: Option<std::sync::mpsc::SyncSender<Tap>>) {
        self.tap = tap;
        self.tap_behind = false;
    }

    fn send_tap(&mut self, t: Tap) {
        use std::sync::mpsc::TrySendError;
        let Some(tx) = &self.tap else { return };
        if let Tap::Packet(p) = &t
            && self.tap_behind
        {
            if !(p.stream == 0 && p.key) && is_video(p.stream) {
                return;
            }
            if p.stream == 0 && p.key {
                self.tap_behind = false;
                tracing::info!("full-session recording caught up");
            }
        }
        match tx.try_send(t) {
            Ok(()) => {}
            Err(TrySendError::Full(Tap::Packet(_))) => {
                if !self.tap_behind {
                    tracing::warn!(
                        "full-session recording can't keep up (disk too slow?): \
                         skipping video to the next keyframe"
                    );
                }
                self.tap_behind = true;
            }
            Err(TrySendError::Full(Tap::Restart)) => {
                // Must arrive: wait for room (the writer is draining).
                if let Some(tx) = &self.tap
                    && tx.send(Tap::Restart).is_err()
                {
                    self.tap = None;
                }
            }
            Err(TrySendError::Disconnected(_)) => self.tap = None,
        }
    }

    /// Drop all video (and the audio it covered): the next clip starts fresh.
    pub fn clear_video(&mut self) {
        self.send_tap(Tap::Restart);
        self.generation += 1;
        for v in &mut self.video {
            for p in v.drain(..) {
                self.bytes -= p.data.len();
            }
        }
        if let Some(s) = &mut self.spill {
            s.clear();
        }
        self.trim_audio();
    }

    /// Mark the video source gone (or back): see `video_gone`.
    pub fn set_video_gone(&mut self, gone: bool) {
        self.video_gone = gone;
    }

    pub fn push(&mut self, p: Packet) {
        if self.tap.is_some() {
            self.send_tap(Tap::Packet(p.clone()));
        }
        self.newest_us = self.newest_us.max(p.pts_us);
        if let Some(i) = video_index(p.stream) {
            self.video_gone = false;
            if self.video.len() <= i {
                self.video.resize_with(i + 1, VecDeque::new);
            }
            // Nothing useful can be decoded before the first keyframe.
            if self.video[i].is_empty() && !p.key {
                return;
            }
            self.bytes += p.data.len();
            self.video[i].push_back(p);
            if i == 0 {
                self.trim();
                self.spill_excess();
            } else {
                self.trim_other(i);
            }
        } else {
            self.bytes += p.data.len();
            self.audio.push_back(p);
            if self.video[0]
                .back()
                .is_some_and(|v| self.newest_us - v.pts_us >= self.max_us)
            {
                // The video stopped longer ago than the buffer length.
                self.trim();
            } else {
                self.trim_audio();
            }
            self.spill_excess();
        }
    }

    /// Drop whole GOPs while the next GOP still covers the full buffer length.
    fn trim(&mut self) {
        self.trim_spill();
        let spilled = self.spill.as_ref().is_some_and(|s| !s.is_empty());
        let newest = self.newest_us;
        let v = &mut self.video[0];
        let Some(last) = v.back().map(|p| p.pts_us) else {
            return;
        };
        // (Older GOPs on disk go first: see `trim_spill`.)
        while let Some(next_key) = v.iter().skip(1).position(|p| p.key).map(|i| i + 1) {
            if spilled || newest - v[next_key].pts_us < self.max_us {
                break;
            }
            for p in v.drain(..next_key) {
                self.bytes -= p.data.len();
            }
        }
        // The source is gone and every picture held is older than the
        // buffer length: drop them, and have the encoders start a new GOP.
        if self.video_gone && newest - last >= self.max_us {
            for p in v.drain(..) {
                self.bytes -= p.data.len();
            }
            if let Some(s) = &mut self.spill {
                s.clear();
            }
            self.generation += 1;
        }
        for i in 1..self.video.len() {
            self.trim_other(i);
        }
        self.trim_audio();
    }

    /// Spilled GOPs (the oldest): drop each while the next GOP, on disk or
    /// in RAM, still covers the buffer length.
    fn trim_spill(&mut self) {
        let newest = self.newest_us;
        let ram_first = self.video[0].front().map(|p| p.pts_us);
        let Some(spill) = self.spill.as_mut() else {
            return;
        };
        while !spill.is_empty() {
            let second = spill
                .packets
                .iter()
                .skip(1)
                .find(|p| p.stream == 0 && p.key)
                .map(|p| p.pts_us)
                .or(ram_first);
            let Some(second) = second else { break };
            if newest - second < self.max_us {
                break;
            }
            while spill
                .packets
                .front()
                .is_some_and(|p| !(p.stream == 0 && p.key && p.pts_us >= second))
            {
                spill.pop();
            }
        }
    }

    /// Past the RAM limit, move the oldest whole GOPs (with the other
    /// tracks' and the audio's packets from before the next keyframe) to
    /// disk. The newest GOP always stays in RAM.
    fn spill_excess(&mut self) {
        if self.ram_cap == 0 || self.bytes <= self.ram_cap || self.spill.is_none() {
            return;
        }
        while self.bytes > self.ram_cap {
            let v = &mut self.video[0];
            let Some(next_key) = v.iter().skip(1).position(|p| p.key).map(|i| i + 1) else {
                break;
            };
            let cut = v[next_key].pts_us;
            let mut batch: Vec<Packet> = v.drain(..next_key).collect();
            for t in self.video.iter_mut().skip(1) {
                while t.front().is_some_and(|p| p.pts_us < cut) {
                    batch.push(t.pop_front().expect("front"));
                }
            }
            while self.audio.front().is_some_and(|p| p.pts_us < cut) {
                batch.push(self.audio.pop_front().expect("front"));
            }
            sort_packets(&mut batch);
            let spill = self.spill.as_mut().expect("spill");
            let mut failed = None;
            for p in batch {
                self.bytes -= p.data.len();
                if failed.is_none()
                    && let Err(e) = spill.push(p)
                {
                    failed = Some(e);
                }
            }
            if let Some(e) = failed {
                // Disk full or gone: keep what's in RAM (no hole in the
                // middle), drop what was spilled, and stop spilling.
                tracing::warn!("replay buffer: can't spill to disk ({e}); keeping it in RAM only");
                self.spill = None;
                break;
            }
        }
    }

    /// Another video track: drop whole GOPs while its next keyframe is still
    /// no later than the first track's oldest picture (or, without one,
    /// while the next GOP covers the buffer length).
    fn trim_other(&mut self, i: usize) {
        let floor = match self.oldest_video() {
            Some(f) => f,
            None => match self.video[i].back() {
                Some(b) => b.pts_us - self.max_us,
                None => return,
            },
        };
        let v = &mut self.video[i];
        while let Some(next_key) = v.iter().skip(1).position(|p| p.key).map(|k| k + 1) {
            if v[next_key].pts_us > floor {
                break;
            }
            for p in v.drain(..next_key) {
                self.bytes -= p.data.len();
            }
        }
    }

    /// Drop audio older than the oldest video kept (or, before any video, older
    /// than the buffer length).
    fn trim_audio(&mut self) {
        let floor = match self.oldest_video() {
            Some(v) => v,
            None => match self.audio.back() {
                Some(a) => a.pts_us - self.max_us,
                None => return,
            },
        };
        while self.audio.front().is_some_and(|a| a.pts_us < floor) {
            let a = self.audio.pop_front().expect("front");
            self.bytes -= a.data.len();
        }
    }

    /// Video track indexes with packets held.
    pub fn video_tracks(&self) -> Vec<usize> {
        (0..self.video.len())
            .filter(|i| !self.video[*i].is_empty())
            .collect()
    }

    /// Packets covering at least the last `secs` seconds (all for `None`),
    /// video starting at a keyframe, audio from that time on. Sorted by time.
    pub fn window(&self, secs: Option<u32>) -> Vec<Packet> {
        let mut out = self.window_unsorted(secs);
        sort_packets(&mut out);
        out
    }

    /// [`Ring::window`] without the sort, so callers can sort outside the lock.
    /// Spilled packets come with their disk reference and no data.
    pub fn window_unsorted(&self, secs: Option<u32>) -> Vec<Packet> {
        let first = &self.video[0];
        let Some(newest) = first.back().map(|p| p.pts_us) else {
            return vec![];
        };
        let want = secs.map(|s| newest - s as i64 * 1_000_000);
        let in_ram = want.and_then(|w| first.iter().rposition(|p| p.key && p.pts_us <= w));
        if in_ram.is_none()
            && let Some(spill) = self.spill.as_ref().filter(|s| !s.is_empty())
        {
            return self.window_from_disk(spill, want, newest);
        }
        let start = in_ram.unwrap_or(0);
        let t0 = first[start].pts_us;
        let mut out: Vec<Packet> = first.iter().skip(start).cloned().collect();
        for v in &self.video[1..] {
            // This track's keyframe at the same moment, else its next one.
            let at = v
                .iter()
                .rposition(|p| p.key && p.pts_us <= t0 + KEY_SLACK_US)
                .filter(|i| v[*i].pts_us >= t0 - STALE_KEY_US)
                .or_else(|| v.iter().position(|p| p.key && p.pts_us >= t0));
            if let Some(at) = at {
                out.extend(
                    v.iter()
                        .skip(at)
                        .take_while(|p| p.pts_us <= newest + KEY_SLACK_US)
                        .cloned(),
                );
            }
        }
        out.extend(
            self.audio
                .iter()
                .filter(|a| a.pts_us >= t0 && a.pts_us <= newest + 100_000)
                .cloned(),
        );
        out
    }
}

impl Ring {
    /// A window that starts in the spilled part: from the first track's last
    /// spilled keyframe at or before `want` (the oldest for `None`), every
    /// later packet on disk and in RAM. Other video tracks start at their
    /// first keyframe from that moment.
    fn window_from_disk(
        &self,
        spill: &crate::spill::Spill,
        want: Option<i64>,
        newest: i64,
    ) -> Vec<Packet> {
        let keys = spill.packets.iter().filter(|p| p.stream == 0 && p.key);
        let t0 = match want {
            Some(w) => keys
                .clone()
                .rfind(|p| p.pts_us <= w)
                .or_else(|| keys.clone().next()),
            None => keys.clone().next(),
        };
        let Some(t0) = t0.map(|p| p.pts_us) else {
            return vec![];
        };
        let mut started = [false; 256];
        started[0] = true;
        let mut keep = |p: &Packet| {
            if p.pts_us < t0 - KEY_SLACK_US {
                return false;
            }
            if !is_video(p.stream) {
                return p.pts_us >= t0 && p.pts_us <= newest + 100_000;
            }
            if p.stream == 0 {
                return p.pts_us >= t0;
            }
            let s = &mut started[p.stream as usize];
            if !*s && p.key {
                *s = true;
            }
            *s && p.pts_us <= newest + KEY_SLACK_US
        };
        let mut out: Vec<Packet> = spill.packets.iter().filter(|p| keep(p)).cloned().collect();
        let mut ram: Vec<&Packet> = self.video.iter().flatten().collect();
        ram.extend(self.audio.iter());
        ram.sort_by_key(|p| (p.pts_us, p.stream));
        out.extend(ram.into_iter().filter(|p| keep(p)).cloned());
        out
    }
}

/// Order packets by time (then stream), as the muxer wants them.
pub fn sort_packets(p: &mut [Packet]) {
    p.sort_by_key(|p| (p.pts_us, p.stream));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(stream: u8, t_ms: i64, key: bool) -> Packet {
        Packet {
            stream,
            pts_us: t_ms * 1000,
            key,
            data: Arc::from(vec![0u8; 10]),
            disk: None,
        }
    }

    /// 60 fps video for `secs` seconds with a keyframe every second, plus
    /// 20 ms audio packets on track 1.
    fn fill(r: &mut Ring, secs: i64) {
        for i in 0..secs * 60 {
            let t = i * 1000 / 60;
            r.push(pkt(0, t, i % 60 == 0));
        }
        for i in 0..secs * 50 {
            r.push(pkt(1, i * 20, true));
        }
    }

    #[test]
    fn drops_leading_non_keyframes() {
        let mut r = Ring::new(10);
        r.push(pkt(0, 0, false));
        r.push(pkt(0, 16, false));
        assert!(r.is_empty());
        r.push(pkt(0, 33, true));
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn trims_whole_gops_and_audio_with_them() {
        let mut r = Ring::new(5);
        fill(&mut r, 20);
        let w = r.window(None);
        let first_video = w.iter().find(|p| p.stream == 0).unwrap();
        assert!(first_video.key, "starts on a keyframe");
        let span = r.span_us();
        assert!(
            span >= 5_000_000,
            "keeps at least the buffer length: {span}"
        );
        assert!(
            span < 6_100_000,
            "but not much more than one extra GOP: {span}"
        );
        assert!(
            w.iter()
                .filter(|p| p.stream == 1)
                .all(|a| a.pts_us >= first_video.pts_us),
            "no audio from before the first kept keyframe"
        );
    }

    #[test]
    fn window_starts_on_keyframe_and_includes_audio() {
        let mut r = Ring::new(30);
        fill(&mut r, 20);
        let w = r.window(Some(5));
        let v: Vec<_> = w.iter().filter(|p| p.stream == 0).collect();
        let a: Vec<_> = w.iter().filter(|p| p.stream == 1).collect();
        assert!(v[0].key);
        let newest = v.last().unwrap().pts_us;
        assert!(newest - v[0].pts_us >= 5_000_000 && newest - v[0].pts_us < 6_000_000);
        assert!(!a.is_empty() && a[0].pts_us >= v[0].pts_us);
        assert!(
            w.windows(2).all(|p| p[0].pts_us <= p[1].pts_us),
            "sorted by time"
        );
        assert_eq!(
            r.window(Some(600)).iter().filter(|p| p.stream == 0).count(),
            r.len()
        );
    }

    #[test]
    fn empty_window() {
        assert!(Ring::new(5).window(Some(5)).is_empty());
    }

    /// Two video tracks with keyframes on the same seconds, the second
    /// track's frames a few ms behind the first's.
    fn fill_two(r: &mut Ring, secs: i64) {
        for i in 0..secs * 60 {
            let t = i * 1000 / 60;
            r.push(pkt(0, t, i % 60 == 0));
            r.push(pkt(EXTRA_VIDEO, t + 4, i % 60 == 0));
        }
        for i in 0..secs * 50 {
            r.push(pkt(1, i * 20, true));
        }
    }

    #[test]
    fn stream_ids() {
        assert!(is_video(0) && is_video(EXTRA_VIDEO) && is_video(EXTRA_VIDEO + 3));
        assert!(!is_video(1) && !is_video(3));
        assert_eq!(video_index(0), Some(0));
        assert_eq!(video_index(2), None);
        for i in 0..5 {
            assert_eq!(video_index(video_stream(i)), Some(i));
        }
    }

    #[test]
    fn second_track_starts_with_the_first() {
        let mut r = Ring::new(30);
        fill_two(&mut r, 20);
        let w = r.window(Some(5));
        let a: Vec<_> = w.iter().filter(|p| p.stream == 0).collect();
        let b: Vec<_> = w.iter().filter(|p| p.stream == EXTRA_VIDEO).collect();
        assert!(a[0].key && b[0].key, "each track starts on a keyframe");
        assert_eq!(b[0].pts_us - a[0].pts_us, 4_000, "at the same moment");
        assert_eq!(a.len(), b.len());
        assert!(w.windows(2).all(|p| p[0].pts_us <= p[1].pts_us));
        assert_eq!(r.video_tracks(), vec![0, 1]);
    }

    #[test]
    fn second_track_is_trimmed_with_the_first() {
        let mut r = Ring::new(5);
        fill_two(&mut r, 20);
        let w = r.window(None);
        let a = w.iter().find(|p| p.stream == 0).unwrap();
        let b = w.iter().find(|p| p.stream == EXTRA_VIDEO).unwrap();
        // The second track keeps its keyframe at (just after) the first's
        // start; nothing older.
        assert!(b.key && (b.pts_us - a.pts_us).abs() < KEY_SLACK_US);
        let first_held = r.video[1].front().unwrap().pts_us;
        assert!(
            first_held >= a.pts_us - 1_000_000,
            "{first_held} vs {}",
            a.pts_us
        );
    }

    #[test]
    fn a_keyframe_just_before_the_start_counts() {
        // The other track's keyframes land 5 ms before the first's.
        let mut r = Ring::new(30);
        for i in 0..600 {
            let t = i * 1000 / 60;
            r.push(pkt(0, 1000 + t, i % 60 == 0));
            r.push(pkt(EXTRA_VIDEO, 995 + t, i % 60 == 0));
        }
        let w = r.window(Some(3));
        let a = w.iter().find(|p| p.stream == 0).unwrap();
        let b = w.iter().find(|p| p.stream == EXTRA_VIDEO).unwrap();
        assert_eq!(a.pts_us - b.pts_us, 5_000);
    }

    #[test]
    fn an_idle_second_track_never_shortens_a_save() {
        let mut r = Ring::new(30);
        // The second monitor sent one keyframe at the start, then nothing.
        r.push(pkt(EXTRA_VIDEO, 0, true));
        fill(&mut r, 20);
        let w = r.window(Some(5));
        let v: Vec<_> = w.iter().filter(|p| p.stream == 0).collect();
        let newest = v.last().unwrap().pts_us;
        assert!(newest - v[0].pts_us >= 5_000_000);
        // Its stale keyframe isn't pulled in (it would start the file 15 s early).
        assert!(w.iter().all(|p| p.stream != EXTRA_VIDEO));
        assert_eq!(w.iter().map(|p| p.pts_us).min(), Some(v[0].pts_us));
        // The whole buffer still includes it: it's within the kept range.
        assert!(r.window(None).iter().any(|p| p.stream == EXTRA_VIDEO));
    }

    #[test]
    fn a_late_second_track_starts_at_its_first_keyframe() {
        let mut r = Ring::new(30);
        fill(&mut r, 10);
        for i in 300..600 {
            let t = i * 1000 / 60;
            r.push(pkt(EXTRA_VIDEO, t, i % 60 == 0));
        }
        let w = r.window(None);
        let b = w.iter().find(|p| p.stream == EXTRA_VIDEO).unwrap();
        assert!(b.key && b.pts_us == 5_000_000);
    }

    #[test]
    fn audio_stays_bounded_after_the_video_stops() {
        let mut r = Ring::new(5);
        fill(&mut r, 3);
        let g = r.generation();
        r.set_video_gone(true);
        // The game closed: audio keeps coming (padding) for a minute.
        for i in 150..3000 {
            r.push(pkt(1, i * 20, true));
        }
        assert!(r.is_empty(), "the stale video aged out");
        assert_ne!(r.generation(), g, "encoders start a new GOP");
        let audio = r.audio.len() as i64;
        assert!(
            audio <= 5 * 50 + 1,
            "about the buffer length of audio: {audio}"
        );
        // A new picture starts the buffer again.
        r.push(pkt(0, 60_000, true));
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn a_still_screen_keeps_its_last_picture() {
        let mut r = Ring::new(5);
        fill(&mut r, 3);
        // No frames for a minute (nothing changed on screen); audio pads on.
        for i in 150..3000 {
            r.push(pkt(1, i * 20, true));
        }
        let w = r.window(Some(5));
        assert!(w.iter().any(|p| p.stream == 0), "the picture is kept");
        assert!(w.iter().find(|p| p.stream == 0).unwrap().key);
    }

    #[test]
    fn audio_ahead_of_video_trims_nothing_early() {
        let mut r = Ring::new(5);
        fill(&mut r, 10);
        let before = r.span_us();
        // Audio a little ahead of the newest picture keeps every GOP.
        r.push(pkt(1, 10_100, true));
        assert_eq!(r.span_us(), before);
    }

    #[test]
    fn a_slow_session_writer_loses_whole_gops_only() {
        let mut r = Ring::new(30);
        let (tx, rx) = std::sync::mpsc::sync_channel(10);
        r.set_tap(Some(tx));
        // 3 s of video with keyframes every second; nothing drains until the end.
        for i in 0..180 {
            r.push(pkt(0, i * 1000 / 60, i % 60 == 0));
        }
        let got: Vec<Packet> = rx
            .try_iter()
            .filter_map(|t| match t {
                Tap::Packet(p) => Some(p),
                Tap::Restart => None,
            })
            .collect();
        assert_eq!(got.len(), 10, "the backlog is bounded");
        assert!(got[0].key);
        // After draining, the next packet waits for a keyframe.
        r.push(pkt(0, 3010, false));
        assert!(rx.try_recv().is_err(), "no picture without its GOP");
        r.push(pkt(0, 3020, true));
        assert!(matches!(rx.try_recv(), Ok(Tap::Packet(p)) if p.key));
        r.push(pkt(0, 3030, false));
        assert!(rx.try_recv().is_ok(), "caught up");
    }

    /// Like `fill`, with video and audio interleaved by time as they arrive.
    fn fill_live(r: &mut Ring, secs: i64) {
        let mut a = 0;
        for i in 0..secs * 60 {
            let t = i * 1000 / 60;
            while a * 20 <= t {
                r.push(pkt(1, a * 20, true));
                a += 1;
            }
            r.push(pkt(0, t, i % 60 == 0));
        }
        while a < secs * 50 {
            r.push(pkt(1, a * 20, true));
            a += 1;
        }
    }

    /// 10-byte packets: 60 video a second (600 B/s with audio 500 B/s).
    fn spilling(max_secs: u32, cap: usize) -> (Ring, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut r = Ring::new(max_secs);
        r.set_spill(crate::spill::Spill::new(dir.path()).unwrap(), cap);
        (r, dir)
    }

    fn read(p: &Packet) -> usize {
        match &p.disk {
            Some(d) => {
                let mut b = Vec::new();
                d.read(&mut b).unwrap();
                b.len()
            }
            None => p.data.len(),
        }
    }

    #[test]
    fn past_the_ram_limit_old_gops_go_to_disk() {
        let (mut r, _dir) = spilling(10, 2_000);
        fill_live(&mut r, 8);
        assert!(r.bytes() <= 2_000 + 600 + 500, "RAM held: {}", r.bytes());
        assert!(r.disk_bytes() > 0);
        let span = r.span_us();
        assert!(span >= 7_000_000, "the whole 8 s is still held: {span}");
        // The whole buffer starts on the oldest (spilled) keyframe, in order,
        // with every packet's data readable.
        let w = r.window(None);
        assert_eq!(w[0].pts_us, 0);
        assert!(w[0].key && w[0].disk.is_some());
        assert!(w.windows(2).all(|p| p[0].pts_us <= p[1].pts_us));
        assert!(w.iter().all(|p| read(p) == 10));
        let video = w.iter().filter(|p| p.stream == 0).count();
        assert_eq!(video, 8 * 60);
        assert_eq!(w.iter().filter(|p| p.stream == 1).count(), 8 * 50);
        // A short save starts on the keyframe before it, wherever it is.
        let w = r.window(Some(1));
        assert!(w[0].key && w[0].pts_us == 6_000_000);
        // Nothing older than the first track's start.
        assert!(w.iter().all(|p| p.pts_us >= 6_000_000));
        // Five seconds back reaches into the spill, starting on a keyframe.
        let w = r.window(Some(5));
        let v0 = w.iter().find(|p| p.stream == 0).unwrap();
        assert!(v0.key && v0.disk.is_some());
        assert!(r.span_us() - (r.video[0].back().unwrap().pts_us - v0.pts_us) <= 3_000_000);
    }

    #[test]
    fn spilled_gops_age_out_with_the_buffer() {
        let (mut r, dir) = spilling(5, 1_500);
        fill_live(&mut r, 30);
        let span = r.span_us();
        assert!((5_000_000..6_100_000).contains(&span), "{span}");
        assert!(r.disk_bytes() < 6 * 1_100, "disk held: {}", r.disk_bytes());
        // Segments are only for what's held.
        assert!(std::fs::read_dir(dir.path()).unwrap().count() >= 1);
        r.clear_video();
        assert_eq!(r.disk_bytes(), 0);
        assert!(r.window(None).is_empty());
    }

    #[test]
    fn clearing_drops_every_video_track() {
        let mut r = Ring::new(30);
        fill_two(&mut r, 3);
        let g = r.generation();
        r.clear_video();
        assert!(r.is_empty() && r.video_tracks().is_empty());
        assert_ne!(r.generation(), g);
        assert!(r.window(None).is_empty());
    }
}
