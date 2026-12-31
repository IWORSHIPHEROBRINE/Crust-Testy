use crate::drive::Place;
use std::collections::VecDeque;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};

/// All times are in 100 ns units on the Windows performance counter clock.
pub const SECOND: i64 = 10_000_000;

/// Maximum queued recording events. A full queue drops data rather than delaying capture
/// or retaining an unbounded amount of encoded video in RAM.
pub const RECORD_QUEUE_CAPACITY: usize = 64;

#[derive(Clone)]
pub struct Packet {
    pub pts: i64,
    pub key: bool,
    pub data: Arc<[u8]>,
}

/// What the PC plays, and the microphone if it is kept apart. Both cover the same time.
pub type Sound = (Packet, Option<Packet>);

/// A frame of the replay.
#[derive(Clone)]
pub struct Frame {
    pub pts: i64,
    pub key: bool,
    data: Data,
}

#[derive(Clone)]
enum Data {
    Memory(Arc<[u8]>),
    Drive(Place),
}

impl Frame {
    pub fn load(&self) -> std::io::Result<Packet> {
        let data = match &self.data {
            Data::Memory(d) => d.clone(),
            Data::Drive(place) => place.read()?,
        };
        Ok(Packet { pts: self.pts, key: self.key, data })
    }
}

#[derive(Debug, PartialEq)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub hevc: bool,
    /// SPS and PPS (and VPS for HEVC), which the MP4 file needs up front.
    pub header: Vec<u8>,
}

pub enum Event {
    /// The second one tells whether the microphone is kept apart.
    Format(Arc<VideoFormat>, bool),
    Video(Packet),
    Audio(Sound),
}

#[derive(Default)]
pub struct Buffer {
    keep: i64,
    format: Option<Arc<VideoFormat>>,
    video: VecDeque<Frame>,
    audio: VecDeque<Sound>,
    /// Whether the microphone is kept apart.
    apart: bool,
    recorder: Option<SyncSender<Event>>,
}

pub type Shared = Arc<Mutex<Buffer>>;

pub struct Snapshot {
    pub format: Arc<VideoFormat>,
    pub video: Vec<Frame>,
    pub audio: Vec<Sound>,
    pub apart: bool,
}

impl Buffer {
    pub fn new(seconds: u32, apart: bool) -> Self {
        let seconds = seconds as usize;
        Buffer {
            keep: seconds as i64 * SECOND,
            video: VecDeque::with_capacity(seconds.saturating_mul(60)),
            audio: VecDeque::with_capacity(seconds.saturating_mul(50)),
            apart,
            ..Default::default()
        }
    }

    /// A new encoder session started. Old frames cannot share a file with the new ones.
    pub fn set_format(&mut self, format: VideoFormat) {
        let format = Arc::new(format);
        self.video.clear();
        // Audio from the previous capture session cannot belong to the new video timeline.
        // Keep the initial audio collected before the first video format arrives.
        if self.format.is_some() {
            self.audio.clear();
        }
        self.send(|| Event::Format(format.clone(), self.apart));
        self.format = Some(format);
    }

    pub fn push_video(&mut self, p: Packet) {
        self.send(|| Event::Video(p.clone()));
        let (key, oldest_wanted) = (p.key, p.pts - self.keep);
        self.video.push_back(Frame { pts: p.pts, key, data: Data::Memory(p.data) });
        if !key {
            return;
        }
        // Playback must start on a keyframe, so drop only whole groups of frames.
        while let Some(next) = self.video.iter().skip(1).position(|p| p.key) {
            if self.video[next + 1].pts > oldest_wanted {
                break;
            }
            self.video.drain(..=next);
        }
    }

    /// Copies the newest frames not yet on disk into reusable scratch storage.
    pub fn in_memory_into(&self, list: &mut Vec<Packet>) {
        list.clear();
        list.extend(self.video.iter().rev().map_while(|f| match &f.data {
            Data::Memory(d) => Some(Packet { pts: f.pts, key: f.key, data: d.clone() }),
            Data::Drive(_) => None,
        }));
        list.reverse();
    }

    /// Lets go of the memory of frames that are on the drive now.
    pub fn moved(&mut self, places: &mut Vec<(i64, Place)>) {
        let mut places = places.iter().rev().peekable();
        for f in self.video.iter_mut().rev() {
            // Newer frames came in meanwhile, and some of the written ones may be gone already.
            while places.next_if(|p| p.0 > f.pts).is_some() {}
            match places.peek() {
                None => break,
                Some(p) if p.0 == f.pts => f.data = Data::Drive(places.next().unwrap().1.clone()),
                Some(_) => {}
            }
        }
    }

    pub fn push_audio(&mut self, s: Sound) {
        self.send(|| Event::Audio(s.clone()));
        let oldest_wanted = self.video.front().map_or(s.0.pts - self.keep, |v| v.pts) - SECOND;
        self.audio.push_back(s);
        while self.audio.front().is_some_and(|a| a.0.pts < oldest_wanted) {
            self.audio.pop_front();
        }
    }

    pub fn snapshot(&self) -> Option<Snapshot> {
        if self.video.is_empty() {
            return None;
        }
        Some(Snapshot {
            format: self.format.clone()?,
            video: self.video.iter().cloned().collect(),
            audio: self.audio.iter().cloned().collect(),
            apart: self.apart,
        })
    }

    pub fn start_recording(&mut self, sender: SyncSender<Event>) {
        self.recorder = Some(sender);
        if let Some(f) = self.format.clone() {
            self.send(|| Event::Format(f, self.apart));
        }
    }

    /// Dropping the sender tells the recording thread to finish its file.
    pub fn stop_recording(&mut self) {
        self.recorder = None;
    }

    fn send(&self, event: impl FnOnce() -> Event) {
        if let Some(r) = &self.recorder {
            // Fails only when the recording thread died, and that thread reports its own error.
            // Never let a slow muxer build an unbounded queue and exhaust RAM. A full
            // recording queue drops this event rather than stalling the capture thread.
            let _ = r.try_send(event());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(pts: i64, key: bool) -> Packet {
        Packet { pts, key, data: Arc::from([0u8].as_slice()) }
    }

    #[test]
    fn replay_queues_reserve_capacity_before_capture_starts() {
        let b = Buffer::new(30, false);
        assert!(b.video.capacity() >= 30 * 60);
        assert!(b.audio.capacity() >= 30 * 50);
    }

    #[test]
    fn spool_transfer_reuses_capacity_and_preserves_frame_order() {
        let mut b = Buffer::new(5, false);
        for i in 0..4 {
            b.push_video(packet(i * SECOND, i == 0));
        }
        let mut scratch = Vec::with_capacity(8);
        let capacity = scratch.capacity();
        b.in_memory_into(&mut scratch);
        assert_eq!(scratch.iter().map(|p| p.pts).collect::<Vec<_>>(), [0, SECOND, 2 * SECOND, 3 * SECOND]);
        b.in_memory_into(&mut scratch);
        assert_eq!(scratch.len(), 4);
        assert_eq!(scratch.capacity(), capacity);
    }

    #[test]
    fn keeps_requested_length_and_starts_on_keyframe() {
        let mut b = Buffer::new(5, false);
        b.set_format(VideoFormat { width: 2, height: 2, fps: 10, bitrate: 1, hevc: false, header: vec![] });
        for i in 0..200 {
            b.push_video(packet(i * SECOND / 10, i % 10 == 0));
            b.push_audio((packet(i * SECOND / 10, false), None));
            let s = b.snapshot().unwrap();
            assert!(s.video[0].key);
            let length = s.video.last().unwrap().pts - s.video[0].pts;
            assert!(length <= 6 * SECOND);
            assert!(i < 50 || length >= 5 * SECOND);
            assert!(s.audio[0].0.pts <= s.video[0].pts, "audio must cover the whole clip");
        }
        assert!(b.audio.len() <= 75);
    }

    #[test]
    fn recording_receives_format_before_video_and_closes_cleanly() {
        let mut b = Buffer::new(5, false);
        let format = VideoFormat {
            width: 2,
            height: 2,
            fps: 10,
            bitrate: 1,
            hevc: false,
            header: vec![1, 2, 3],
        };
        b.set_format(format);
        let (sender, receiver) = std::sync::mpsc::sync_channel(RECORD_QUEUE_CAPACITY);
        b.start_recording(sender);
        b.push_video(packet(0, true));
        assert!(matches!(receiver.recv().unwrap(), Event::Format(_, false)));
        assert!(matches!(receiver.recv().unwrap(), Event::Video(_)));
        b.stop_recording();
        assert!(receiver.recv().is_err(), "stop closes the recording event stream");
    }

    #[test]
    fn full_recording_queue_drops_events_without_blocking_capture() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut b = Buffer::new(5, false);
        b.start_recording(sender);
        b.set_format(VideoFormat {
            width: 2,
            height: 2,
            fps: 10,
            bitrate: 1,
            hevc: false,
            header: vec![],
        });
        b.push_video(packet(0, true));
        assert!(matches!(receiver.try_recv(), Ok(Event::Format(_, false))));
        assert!(matches!(receiver.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn saturated_recording_queue_does_not_retain_audio_events() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut b = Buffer::new(5, false);
        b.start_recording(sender);
        b.set_format(VideoFormat {
            width: 2,
            height: 2,
            fps: 10,
            bitrate: 1,
            hevc: false,
            header: vec![],
        });
        b.push_audio((packet(0, false), None));
        assert!(matches!(receiver.try_recv(), Ok(Event::Format(_, false))));
        assert!(matches!(receiver.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn format_change_drops_audio_from_previous_capture_timeline() {
        let mut b = Buffer::new(5, false);
        let format = |width| VideoFormat {
            width,
            height: 2,
            fps: 10,
            bitrate: 1,
            hevc: false,
            header: vec![],
        };
        b.set_format(format(2));
        b.push_audio((packet(0, false), None));
        b.set_format(format(4));
        assert!(b.audio.is_empty());
        assert!(b.snapshot().is_none());
    }

    #[test]
    fn format_change_drops_old_video() {
        let mut b = Buffer::new(5, false);
        let f = |w| VideoFormat { width: w, height: 2, fps: 10, bitrate: 1, hevc: false, header: vec![] };
        b.set_format(f(2));
        b.push_video(packet(0, true));
        b.set_format(f(4));
        assert!(b.snapshot().is_none());
    }
    #[test]
    fn snapshot_is_empty_before_format() {
        assert!(Buffer::new(5, false).snapshot().is_none());
    }

    #[test]
    fn snapshot_requires_at_least_one_video_frame() {
        let mut b = Buffer::new(5, false);
        b.set_format(VideoFormat { width: 640, height: 360, fps: 20, bitrate: 3_000_000, hevc: false, header: vec![1] });
        assert!(b.snapshot().is_none());
    }

    #[test]
    fn audio_alone_does_not_create_replay() {
        let mut b = Buffer::new(5, false);
        b.push_audio((packet(0, false), None));
        assert!(b.snapshot().is_none());
    }

    #[test]
    fn snapshot_preserves_video_format() {
        let mut b = Buffer::new(5, false);
        let format = VideoFormat { width: 1280, height: 720, fps: 60, bitrate: 8_000_000, hevc: false, header: vec![1, 2] };
        b.set_format(format);
        b.push_video(packet(0, true));
        let s = b.snapshot().unwrap();
        assert_eq!((s.format.width, s.format.height, s.format.fps), (1280, 720, 60));
        assert_eq!(s.format.header, [1, 2]);
    }

    #[test]
    fn snapshot_preserves_audio_track_setting() {
        let mut b = Buffer::new(5, true);
        b.set_format(VideoFormat { width: 640, height: 360, fps: 20, bitrate: 3_000_000, hevc: false, header: vec![] });
        b.push_video(packet(0, true));
        assert!(b.snapshot().unwrap().apart);
    }

    #[test]
    fn non_keyframes_do_not_evict_keyframe_start() {
        let mut b = Buffer::new(5, false);
        b.set_format(VideoFormat { width: 2, height: 2, fps: 10, bitrate: 1, hevc: false, header: vec![] });
        for i in 0..49 { b.push_video(packet(i * SECOND / 10, i == 0)); }
        assert!(b.snapshot().unwrap().video[0].key);
    }

    #[test]
    fn record_queue_capacity_is_bounded() {
        assert_eq!(RECORD_QUEUE_CAPACITY, 64);
        assert!(RECORD_QUEUE_CAPACITY < 256);
    }

    #[test]
    fn new_recording_receives_current_format() {
        let mut b = Buffer::new(5, false);
        b.set_format(VideoFormat { width: 1280, height: 720, fps: 60, bitrate: 8_000_000, hevc: false, header: vec![7] });
        let (tx, rx) = std::sync::mpsc::sync_channel(2);
        b.start_recording(tx);
        match rx.try_recv().unwrap() {
            Event::Format(f, apart) => { assert_eq!((f.width, f.height, f.fps), (1280, 720, 60)); assert!(!apart); }
            _ => panic!("format must be first"),
        }
    }

}
