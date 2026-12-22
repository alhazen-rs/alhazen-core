//! The audio-driven master clock.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::output::{CONTENT_ONE, OutputShared, now_ns};
use crate::clock::{Clock, SystemClock};

struct Base {
    time: Duration,
    /// Seek epoch started by the last `set`; device reports from older epochs are ignored.
    epoch: u64,
    /// Running on wall time (audio failed or ran out).
    wall: bool,
    /// Content heard so far in this epoch, as last reported (`CONTENT_ONE` units): time never
    /// goes back.
    heard: u128,
}

/// Time = base + content heard since `set` / rate, interpolated through the device buffer that is
/// playing (from the callback's anchor), so it moves smoothly rather than in buffer-sized steps.
/// Sound handed to the device but still on its way to the speaker (a phone's mixer, Bluetooth:
/// 100 ms and more) has not been heard yet.
/// Freezes while paused and during underruns; reports from callbacks that started before a
/// seek are ignored. Content, not frames: at a playback speed other than 1 each frame carries the
/// content it was time-stretched from, counted at the speed it was made at (see `Anchor`), so
/// a speed change keeps audio and video in sync even for the audio queued before it.
/// When audio can no longer advance time — the device
/// failed, or the audio stream ended before the video — it continues on a wall clock from where
/// audio stopped. A seek returns it to audio time unless the device failed.
pub struct AudioClock {
    out: Arc<OutputShared>,
    base: Mutex<Base>,
    fallback: SystemClock,
}

impl AudioClock {
    pub(crate) fn new(out: Arc<OutputShared>) -> Self {
        let epoch = out.epoch();
        Self {
            out,
            base: Mutex::new(Base { time: Duration::ZERO, epoch, wall: false, heard: 0 }),
            fallback: SystemClock::new(),
        }
    }

    fn audio_now(&self, base: &mut Base) -> Duration {
        let a = self.out.anchor();
        if a.epoch != base.epoch {
            return base.time;
        }
        let rate = self.out.rate.max(1) as u128;
        let heard = if a.len == 0 {
            a.content_before as u128
        } else {
            let content = |ns: u64| a.content_len as u128 * (ns as u128 * rate / 1_000_000_000) / a.len as u128;
            let now = now_ns();
            if now >= a.at_ns {
                a.content_before as u128 + content(now - a.at_ns).min(a.content_len as u128)
            } else {
                // This buffer isn't at the speaker yet; the ones before it are playing, unless
                // there was a pause or an underrun between, when `base.heard` holds time.
                (a.content_before as u128).saturating_sub(content(a.at_ns - now))
            }
        };
        base.heard = base.heard.max(heard);
        let heard = base.heard;
        base.time + Duration::from_nanos((heard * 1_000_000_000 / (rate * CONTENT_ONE as u128)) as u64)
    }

    fn audio_gone(&self) -> bool {
        self.out.failed.load(Ordering::Relaxed) || self.out.exhausted.load(Ordering::Relaxed)
    }

    /// `true` while the clock runs on wall time.
    pub fn is_fallback(&self) -> bool {
        let base = self.base.lock().unwrap();
        base.wall || self.audio_gone()
    }
}

impl Clock for AudioClock {
    fn now(&self) -> Duration {
        let mut base = self.base.lock().unwrap();
        if !base.wall && self.audio_gone() {
            self.fallback.set(self.audio_now(&mut base));
            if !self.out.paused.load(Ordering::Relaxed) {
                self.fallback.resume();
            }
            base.wall = true;
        }
        if base.wall { self.fallback.now() } else { self.audio_now(&mut base) }
    }
    fn pause(&self) {
        let _base = self.base.lock().unwrap();
        self.out.paused.store(true, Ordering::Relaxed);
        self.fallback.pause();
    }
    fn resume(&self) {
        let base = self.base.lock().unwrap();
        self.out.paused.store(false, Ordering::Relaxed);
        if base.wall {
            self.fallback.resume();
        }
    }
    fn set(&self, t: Duration) {
        let mut base = self.base.lock().unwrap();
        base.time = t;
        base.epoch = self.out.next_epoch();
        base.heard = 0;
        self.fallback.set(t);
        base.wall = self.audio_gone();
    }
    fn is_paused(&self) -> bool {
        self.out.paused.load(Ordering::Relaxed)
    }
    /// Audio time follows the speed by itself (the audio thread tags the frames it stretches);
    /// only the wall clock used when audio is gone needs it.
    fn set_speed(&self, speed: f64) {
        self.fallback.set_speed(speed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{NullOutput, Volume};
    use crate::audio::output::{Anchor, push_frames};

    #[test]
    fn advances_only_with_played_frames_and_freezes_when_paused() {
        let null = NullOutput::new(1000, 1);
        let mut out = null.attach(Arc::new(Volume::default()));
        let clock = AudioClock::new(out.shared.clone());
        assert!(clock.is_paused());
        push_frames(&mut out.producer, &out.shared, &[0.1; 150], || true);
        null.pull(50);
        assert_eq!(clock.now(), Duration::ZERO, "paused: nothing played");
        clock.resume();
        null.pull(100);
        assert_eq!(clock.now(), Duration::from_millis(100));
        null.pull(100); // only 50 frames left: underrun must not advance time past them
        assert_eq!(clock.now(), Duration::from_millis(150));
        clock.pause();
        null.pull(100);
        assert_eq!(clock.now(), Duration::from_millis(150));
    }

    #[test]
    fn set_rebases_the_clock() {
        let null = NullOutput::new(1000, 1);
        let mut out = null.attach(Arc::new(Volume::default()));
        let clock = AudioClock::new(out.shared.clone());
        clock.resume();
        push_frames(&mut out.producer, &out.shared, &[0.1; 200], || true);
        null.pull(100);
        clock.set(Duration::from_secs(5));
        assert_eq!(clock.now(), Duration::from_secs(5));
        null.pull(50);
        assert_eq!(clock.now(), Duration::from_millis(5_050));
    }

    #[test]
    fn interpolates_within_a_device_buffer_and_honours_latency() {
        // A real device plays a callback's buffer over time, starting `delay` after the callback.
        let null = NullOutput::new(1000, 1);
        let mut out = null.attach(Arc::new(Volume::default()));
        let clock = AudioClock::new(out.shared.clone());
        clock.resume();
        push_frames(&mut out.producer, &out.shared, &[0.1; 200], || true); // the ring holds 200 ms here
        // 100 ms buffer whose first frame reaches the speaker 30 ms from now.
        let rendered = std::time::Instant::now();
        null.render_realtime(100, Duration::from_millis(30));
        let returned = std::time::Instant::now();
        assert!(clock.now() < Duration::from_millis(5), "nothing audible yet: {:?}", clock.now());
        std::thread::sleep(Duration::from_millis(80));
        // Expected: time since the callback minus the 30 ms delay, within the 100 ms buffer.
        // Measured rather than assumed, so a busy machine still checks: the callback happened
        // somewhere between `rendered` and `returned`.
        let (before, mid, after) = (returned.elapsed(), clock.now(), rendered.elapsed());
        let expect = |t: Duration| t.saturating_sub(Duration::from_millis(30)).min(Duration::from_millis(100));
        let slack = Duration::from_millis(10);
        assert!(
            mid + slack >= expect(before) && mid <= expect(after) + slack,
            "mid-buffer: {mid:?}, expected {:?}..{:?}",
            expect(before),
            expect(after)
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(clock.now(), Duration::from_millis(100), "clamped at the end of what was played");
    }

    #[test]
    fn a_callback_that_started_before_a_seek_does_not_move_the_clock() {
        let null = NullOutput::new(1000, 1);
        let out = null.attach(Arc::new(Volume::default()));
        let clock = AudioClock::new(out.shared.clone());
        clock.resume();
        let before_seek = out.shared.epoch();
        clock.set(Duration::from_secs(5));
        // That callback finishes now and reports 100 ms of (pre-seek) audio.
        out.shared.publish(Anchor { epoch: before_seek, content_before: 100 * CONTENT_ONE, len: 0, content_len: 0, at_ns: 0 });
        assert_eq!(clock.now(), Duration::from_secs(5));
    }

    #[test]
    fn sound_on_its_way_to_the_speaker_is_not_heard_yet() {
        let null = NullOutput::new(1000, 1);
        let out = null.attach(Arc::new(Volume::default()));
        let clock = AudioClock::new(out.shared.clone());
        clock.resume();
        let ms = |v: u64| v * 1_000_000;
        let publish = |before: u64, at_ns: u64| {
            out.shared.publish(Anchor { epoch: 0, content_before: before * CONTENT_ONE, len: 20, content_len: 20 * CONTENT_ONE, at_ns })
        };
        // From `from` ms on, by no more than the time that has passed since `since`.
        let runs_from = |from: u64, since: std::time::Instant| {
            let now = clock.now();
            let most = Duration::from_millis(from + 1) + since.elapsed();
            assert!(now >= Duration::from_millis(from) && now <= most, "{now:?}, not {from} ms to {most:?}");
            now
        };
        // The device takes 20 ms buffers and plays them 100 ms later.
        let t = std::time::Instant::now();
        publish(300, now_ns() + ms(100));
        runs_from(200, t);
        // After a pause the same buffers' delay is silence: time waits, it doesn't go back.
        let t = std::time::Instant::now();
        publish(320, now_ns());
        let paused = runs_from(320, t);
        let t = std::time::Instant::now();
        publish(340, now_ns() + ms(100));
        let now = clock.now();
        assert!(now >= paused && now <= paused.max(Duration::from_millis(241) + t.elapsed()), "{now:?} after {paused:?}");
        // And nothing at all is heard before the first buffer arrives.
        clock.set(Duration::from_secs(9));
        out.shared.publish(Anchor { epoch: out.shared.epoch(), content_before: 0, len: 20, content_len: 20 * CONTENT_ONE, at_ns: now_ns() + ms(60_000) });
        assert_eq!(clock.now(), Duration::from_secs(9));
    }

    #[test]
    fn device_failure_falls_back_to_wall_clock_from_current_position() {
        let null = NullOutput::new(1000, 1);
        let mut out = null.attach(Arc::new(Volume::default()));
        let clock = AudioClock::new(out.shared.clone());
        clock.resume();
        push_frames(&mut out.producer, &out.shared, &[0.1; 100], || true);
        null.pull(100);
        out.shared.failed.store(true, Ordering::Relaxed);
        let at_failure = clock.now();
        assert!(clock.is_fallback());
        assert!(at_failure >= Duration::from_millis(100));
        std::thread::sleep(Duration::from_millis(30));
        assert!(clock.now() >= at_failure + Duration::from_millis(25), "keeps running on wall time");
    }
}
