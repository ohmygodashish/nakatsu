//! The audio core: the bounded ring buffer, the drain-role handoff, and the two consumers.
//!
//! The ring buffer is the only shared mutable state between the librespot player thread
//! and the consumer (ARC-004), and its bounded nature is the sole real-time clocking
//! mechanism for the entire pipeline (AUD-001). Nothing here is async and nothing here
//! uses Tokio synchronisation primitives on the writer side (ARC-005).

use std::collections::VecDeque;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use songbird::input::core::io::MediaSource;
use tokio::sync::watch;
use tokio::time::{interval, MissedTickBehavior};

/// 48 kHz stereo: 960 samples per channel, interleaved.
pub const FRAME_SAMPLES: usize = 1920;
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;

/// Shared between the librespot player thread (writer) and exactly one consumer,
/// either the Null Pacer or the Voice Reader (AUD-009). Section 4.3.
pub struct Ring {
    /// Incremented by the Spirc event loop to signal a flush (FLS-005).
    /// Never read or written by the consumer. Acted on by the writer (FLS-006, PAT-004).
    epoch: AtomicU64,
    inner: Mutex<VecDeque<f32>>,
    /// Signalled when space becomes available. Awaited by a blocked writer.
    space_available: Condvar,
    capacity: usize,
}

impl Ring {
    /// `buffer_depth_ms` of interleaved stereo f32 at 48 kHz (AUD-002, AUD-005).
    pub fn new(buffer_depth_ms: u32) -> Self {
        let capacity = (buffer_depth_ms as usize * SAMPLE_RATE as usize / 1000) * CHANNELS as usize;
        Self {
            epoch: AtomicU64::new(0),
            inner: Mutex::new(VecDeque::with_capacity(capacity)),
            space_available: Condvar::new(),
            capacity,
        }
    }

    /// Observers of the AUD-002 sizing and the FLS-005 epoch counter, for `/status` and
    /// for the section 6.3 integration harness.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Signal a flush. The discard itself happens on the writing thread (FLS-006).
    /// This is the only buffer interaction permitted from the Spirc event loop.
    pub fn flush(&self) {
        self.epoch.fetch_add(1, Ordering::Release);
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Occupancy in samples. Used by `/status` (AC-032).
    pub fn occupancy(&self) -> usize {
        self.inner.lock().unwrap().len()
    }

    /// Occupancy expressed as milliseconds of playback.
    pub fn occupancy_ms(&self) -> u32 {
        (self.occupancy() as u32 * 1000) / (SAMPLE_RATE * CHANNELS)
    }

    /// Writer side, step one. Compares the shared epoch against the caller's local copy;
    /// on mismatch clears the buffer, updates the copy, and returns `true` (FLS-006, PAT-004).
    ///
    /// Split out from [`Ring::write_blocking`] because the sink holds a resampler with its
    /// own accumulator, which is just as stale as the ring and must be reset in the same
    /// step. Executing the discard here, on the writing thread, is what eliminates the race
    /// with a flush signalled on the Spirc event loop.
    pub fn begin_write(&self, seen_epoch: &mut u64) -> bool {
        let current = self.epoch.load(Ordering::Acquire);
        if current == *seen_epoch {
            return false;
        }
        self.inner.lock().unwrap().clear();
        *seen_epoch = current;
        true
    }

    /// Writer side, step two. Appends `samples`, blocking while full so that librespot is
    /// throttled to real-time decode rate (AUD-003). Never blocks indefinitely:
    /// returns `false` if `cancelled` fires, permitting clean shutdown (AUD-004, LIF-008).
    pub fn write_blocking(&self, samples: &[f32], cancelled: &dyn Fn() -> bool) -> bool {
        let mut buf = self.inner.lock().unwrap();
        let mut written = 0;
        while written < samples.len() {
            while buf.len() >= self.capacity {
                if cancelled() {
                    return false;
                }
                let (guard, _) = self
                    .space_available
                    .wait_timeout(buf, Duration::from_millis(100))
                    .unwrap();
                buf = guard;
            }
            // Fill whatever room exists in one go rather than one sample per lock check.
            let room = self.capacity - buf.len();
            let take = room.min(samples.len() - written);
            buf.extend(samples[written..written + take].iter().copied());
            written += take;
        }
        true
    }

    /// Consumer side. Removes up to `out.len()` samples, returns how many were taken.
    /// Notifies the writer that space exists.
    pub fn drain_into(&self, out: &mut [f32]) -> usize {
        let mut buf = self.inner.lock().unwrap();
        let n = out.len().min(buf.len());
        for slot in out.iter_mut().take(n) {
            *slot = buf.pop_front().unwrap();
        }
        drop(buf);
        self.space_available.notify_all();
        n
    }

    /// Consumer side, byte-oriented. Writes interleaved f32 little-endian, the format
    /// songbird's `RawAdapter` expects (VER-003). Returns bytes written.
    ///
    /// A partial trailing f32 is impossible because songbird always asks in whole frames,
    /// but the `chunks_exact_mut` below tolerates it regardless by leaving the tail alone
    /// for the caller to zero.
    pub fn read_into(&self, out: &mut [u8]) -> usize {
        let mut buf = self.inner.lock().unwrap();
        let n = (out.len() / 4).min(buf.len());
        for slot in out.chunks_exact_mut(4).take(n) {
            slot.copy_from_slice(&buf.pop_front().unwrap().to_le_bytes());
        }
        drop(buf);
        self.space_available.notify_all();
        n * 4
    }

    /// Wake any blocked writer. Called during shutdown so `write_blocking` can observe
    /// the cancellation token rather than sitting out its 100 ms timeout (LIF-008).
    pub fn wake_writer(&self) {
        self.space_available.notify_all();
    }
}

/// Section 4.4. Owns the ring and the drain-role flag.
pub struct AudioHub {
    pub ring: Arc<Ring>,
    /// `true` = Voice Reader holds the drain role, `false` = Null Pacer holds it (PAT-001).
    pub voice_tx: watch::Sender<bool>,
}

impl AudioHub {
    pub fn new(buffer_depth_ms: u32) -> (Arc<Self>, watch::Receiver<bool>) {
        let (voice_tx, voice_rx) = watch::channel(false);
        let hub = Arc::new(Self {
            ring: Arc::new(Ring::new(buffer_depth_ms)),
            voice_tx,
        });
        (hub, voice_rx)
    }

    pub fn voice_bound(&self) -> bool {
        *self.voice_tx.borrow()
    }
}

/// The `std::io::Read` implementation supplying PCM to songbird.
///
/// Construct only *after* `voice_tx.send(true)` (PAT-003). The reverse order permits a
/// stuck-`true` flag with no live reader, which stalls the pipeline.
pub struct VoiceReader {
    ring: Arc<Ring>,
    voice_tx: watch::Sender<bool>,
}

impl VoiceReader {
    pub fn new(hub: &Arc<AudioHub>) -> Self {
        debug_assert!(
            hub.voice_bound(),
            "PAT-003 violated: drain role must be transferred before the reader is built"
        );
        Self {
            ring: hub.ring.clone(),
            voice_tx: hub.voice_tx.clone(),
        }
    }
}

impl Read for VoiceReader {
    /// NEVER returns `Ok(0)`. Songbird reads a zero-length result as end-of-stream and
    /// would terminate the permanent track (CSM-001, CSM-003). Shortfall is zero-padded
    /// and the full requested length is returned (CSM-002).
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.ring.read_into(buf);
        buf[n..].fill(0);
        Ok(buf.len())
    }
}

impl Seek for VoiceReader {
    fn seek(&mut self, _pos: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "nakatsu's voice stream is live and not seekable",
        ))
    }
}

impl MediaSource for VoiceReader {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

impl Drop for VoiceReader {
    /// The single restoration point (CSM-004, PAT-002, validation item 11). Placing this
    /// in the `/speaker off` handler instead would require every termination path to
    /// remember: explicit command, three idle timers, forced disconnect, gateway
    /// reconnection, track error, panic unwind. `Drop` runs on all of them.
    fn drop(&mut self) {
        let _ = self.voice_tx.send(false);
        // Release any writer blocked on a full ring so it observes the pacer resuming.
        self.ring.wake_writer();
    }
}

/// Drains and discards at real-time rate whenever no voice connection exists, preserving
/// the clocking invariant (AUD-009). Never terminates (CSM-005). Spec 9.3.
pub async fn null_pacer(hub: Arc<AudioHub>, mut voice: watch::Receiver<bool>) {
    let mut tick = interval(Duration::from_millis(20));
    // Prevents burst catch-up after a scheduler delay, which would drain faster than
    // real time and starve the buffer (CSM-007).
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut scratch = vec![0f32; FRAME_SAMPLES];

    loop {
        if *voice.borrow_and_update() {
            // Park rather than poll: zero CPU while the Voice Reader holds the role (CSM-006).
            if voice.changed().await.is_err() {
                return; // hub dropped, process is shutting down
            }
            continue;
        }
        tokio::select! {
            _ = tick.tick() => { hub.ring.drain_into(&mut scratch); }
            // Yield mid-interval on handoff so two consumers never read in the same
            // 20 ms window (AUD-009).
            r = voice.changed() => { if r.is_err() { return; } }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn never() -> bool {
        false
    }

    #[test]
    fn capacity_matches_spec_default() {
        // Spec 4.3: at 300 ms, 28800 f32 values, 115200 bytes.
        let r = Ring::new(300);
        assert_eq!(r.capacity(), 28_800);
        assert_eq!(r.capacity() * 4, 115_200);
    }

    #[test]
    fn writer_blocks_at_capacity_then_cancels() {
        let r = Ring::new(20); // one frame
        assert!(r.write_blocking(&[1.0; FRAME_SAMPLES], &never));
        assert_eq!(r.occupancy(), FRAME_SAMPLES);

        // Full. With no consumer draining, a cancelling writer must give up, not hang.
        let ok = r.write_blocking(&[2.0; 4], &|| true);
        assert!(!ok, "AUD-004: write must abandon on cancellation");
        assert_eq!(r.occupancy(), FRAME_SAMPLES, "nothing may be overwritten");
    }

    #[test]
    fn epoch_discard_happens_on_the_writer() {
        let r = Ring::new(300);
        let mut seen = r.epoch();
        r.begin_write(&mut seen);
        r.write_blocking(&[1.0; 100], &never);
        assert_eq!(r.occupancy(), 100);

        r.flush(); // FLS-005: signalling must not mutate contents
        assert_eq!(r.occupancy(), 100, "flush must not touch the buffer itself");

        assert!(r.begin_write(&mut seen), "FLS-006: writer sees the flush");
        r.write_blocking(&[2.0; 10], &never);
        assert_eq!(r.occupancy(), 10);
        let mut out = [0f32; 10];
        r.drain_into(&mut out);
        assert!(
            out.iter().all(|&s| s == 2.0),
            "stale audio survived the flush"
        );
    }

    #[test]
    fn repeated_flush_signals_collapse_to_one_discard() {
        let r = Ring::new(300);
        let mut seen = r.epoch();
        r.begin_write(&mut seen);
        r.write_blocking(&[1.0; 100], &never);
        r.flush();
        r.flush();
        r.flush();
        assert!(r.begin_write(&mut seen));
        r.write_blocking(&[2.0; 10], &never);
        assert_eq!(r.occupancy(), 10);
        assert_eq!(seen, r.epoch());
    }

    #[test]
    fn read_into_emits_f32_little_endian() {
        let r = Ring::new(300);
        r.write_blocking(&[1.0f32, -1.0], &never);
        let mut bytes = [0u8; 8];
        assert_eq!(r.read_into(&mut bytes), 8);
        assert_eq!(&bytes[0..4], &1.0f32.to_le_bytes());
        assert_eq!(&bytes[4..8], &(-1.0f32).to_le_bytes());
    }

    #[test]
    fn reader_never_signals_end_of_stream() {
        let (hub, _rx) = AudioHub::new(300);
        hub.voice_tx.send(true).unwrap();
        let mut reader = VoiceReader::new(&hub);

        // CSM-001/CSM-002: empty ring still yields a full, silent buffer.
        let mut buf = vec![0xAAu8; FRAME_SAMPLES * 4];
        assert_eq!(reader.read(&mut buf).unwrap(), buf.len());
        assert!(buf.iter().all(|&b| b == 0), "shortfall must be zero-padded");

        // Partially filled ring: real samples first, silence after.
        hub.ring.write_blocking(&[0.5; 2], &never);
        let mut buf = vec![0xAAu8; 16];
        assert_eq!(reader.read(&mut buf).unwrap(), 16);
        assert_eq!(&buf[0..4], &0.5f32.to_le_bytes());
        assert_eq!(&buf[8..16], &[0u8; 8]);
    }

    #[test]
    fn drop_restores_the_drain_role_on_every_path() {
        let (hub, rx) = AudioHub::new(300);

        hub.voice_tx.send(true).unwrap();
        drop(VoiceReader::new(&hub)); // ordinary drop
        assert!(!*rx.borrow());

        hub.voice_tx.send(true).unwrap();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _reader = VoiceReader::new(&hub);
            panic!("simulated track error");
        }));
        assert!(r.is_err());
        assert!(!*rx.borrow(), "CSM-004: Drop must run on panic unwind too");
    }

    #[tokio::test(start_paused = true)]
    async fn pacer_drains_at_real_time_and_parks_on_handoff() {
        let (hub, rx) = AudioHub::new(300);
        hub.ring.write_blocking(&[1.0; FRAME_SAMPLES * 5], &never);
        tokio::spawn(null_pacer(hub.clone(), rx));

        // `sleep` under a paused clock auto-advances to each next timer, so the pacer is
        // actually polled between ticks. `advance` alone fires only the timers already
        // registered at that instant and would see a single tick.
        tokio::time::sleep(Duration::from_millis(105)).await;
        assert_eq!(hub.ring.occupancy(), 0, "5 frames should drain in ~100 ms");

        // Hand the role over; the pacer must stop consuming.
        hub.voice_tx.send(true).unwrap();
        tokio::task::yield_now().await;
        hub.ring.write_blocking(&[1.0; FRAME_SAMPLES * 2], &never);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            hub.ring.occupancy(),
            FRAME_SAMPLES * 2,
            "CSM-005/AUD-009: parked pacer must not drain"
        );

        // Release it; the pacer must resume on its own, with no restart call.
        hub.voice_tx.send(false).unwrap();
        tokio::time::sleep(Duration::from_millis(105)).await;
        assert_eq!(
            hub.ring.occupancy(),
            0,
            "CSM-005: pacer must resume autonomously"
        );
    }
}
