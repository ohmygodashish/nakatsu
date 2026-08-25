//! Integration level, spec section 6.1: sink-to-consumer handoff under simulated load,
//! Null Pacer to Voice Reader transitions, and `Drop` restoration across termination paths.
//!
//! The doubles are the ones section 6.3 calls for: a fake producer generating PCM at a
//! controllable rate, and a fake consumer draining at one. The consumer is either the real
//! `VoiceReader`, or a `drain_into` loop where an exact sample accounting is what matters.
//! Neither the Spotify Connect protocol nor the Discord voice gateway is mocked; both stay
//! in manual acceptance testing.

use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use librespot_playback::audio_backend::Sink;
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use proptest::prelude::*;

use nakatsu::audio::{null_pacer, AudioHub, Ring, VoiceReader, CHANNELS, FRAME_SAMPLES};
use nakatsu::sink::DiscordSink;

const SPOTIFY_RATE: usize = 44_100;

fn never() -> bool {
    false
}

/// One resampler chunk, in milliseconds of 44.1 kHz input. `FftFixedIn` is overlap-add,
/// so its *first* chunk emits nothing at all while the overlap buffer fills; audio only
/// starts arriving in the ring after roughly twice this. Any test that expects to hear
/// something has to feed at least that much.
const WARMUP_MS: usize = 24;

/// Section 6.3 fake producer, sink path: generated PCM pushed through the *real*
/// `DiscordSink`, so the resampler and the epoch discard are both under test.
///
/// Sine, not a constant: spec 6.4 asks for generated sine waves, and it matters here
/// because an FFT resampler annihilates DC, so a constant-valued double would read as
/// silence and prove nothing.
struct SinkProducer {
    sink: DiscordSink,
    conv: Converter,
    phase: f64,
}

impl SinkProducer {
    fn new(ring: Arc<Ring>) -> Self {
        Self {
            sink: DiscordSink::new(ring, Arc::new(AtomicBool::new(false))).unwrap(),
            conv: Converter::new(None),
            phase: 0.0,
        }
    }

    /// Writes `ms` of 440 Hz stereo at `amplitude`, so drained samples can be attributed
    /// to the stream that produced them. Phase carries across calls: a discontinuity
    /// would ring through the resampler and muddy the amplitude assertions.
    fn write_ms(&mut self, ms: usize, amplitude: f64) {
        let frames = SPOTIFY_RATE * ms / 1000;
        let step = 2.0 * std::f64::consts::PI * 440.0 / SPOTIFY_RATE as f64;
        let mut samples = Vec::with_capacity(frames * CHANNELS as usize);
        for _ in 0..frames {
            let s = amplitude * self.phase.sin();
            self.phase += step;
            for _ in 0..CHANNELS {
                samples.push(s);
            }
        }
        self.sink
            .write(AudioPacket::Samples(samples), &mut self.conv)
            .unwrap();
    }
}

#[test]
fn a_starved_consumer_never_sees_end_of_stream() {
    // CSM-001 and CSM-002. Songbird reads `Ok(0)` as end of stream and would tear down the
    // permanent track, so an underfed reader must still hand back a full, silent buffer.
    let (hub, _pacer_rx) = AudioHub::new(300);
    let mut producer = SinkProducer::new(hub.ring.clone());
    // Past warm-up but well under the ten 20 ms frames read below. Anything shorter never
    // leaves the sink's accumulator at all, which is by design rather than starvation.
    producer.write_ms(WARMUP_MS * 4, 0.5);

    hub.voice_tx.send(true).unwrap();
    let mut reader = VoiceReader::new(&hub);

    let mut reads = Vec::new();
    for _ in 0..10 {
        let mut buf = vec![0xAAu8; FRAME_SAMPLES * 4];
        let n = reader.read(&mut buf).unwrap();
        assert_eq!(n, buf.len(), "a short read is an end-of-stream signal");
        reads.push(buf.iter().any(|&b| b != 0));
    }
    assert!(
        reads[0],
        "the audio that did exist should have been delivered"
    );
    assert!(
        !reads[9],
        "a starved reader must fall through to silence, not repeat or stall"
    );

    // Starvation must not have cost anything permanent: the reader keeps working.
    producer.write_ms(WARMUP_MS * 4, 0.5);
    let mut buf = vec![0u8; FRAME_SAMPLES * 4];
    assert_eq!(reader.read(&mut buf).unwrap(), buf.len());
    assert!(buf.iter().any(|&b| b != 0), "recovery after starvation");
}

#[test]
fn a_saturated_ring_throttles_the_writer_without_losing_samples() {
    // AUD-001 and AUD-003: the bound is the clock. A writer that outruns the consumer must
    // block, not overflow and not silently drop.
    let ring = Arc::new(Ring::new(40)); // two frames of headroom
    let capacity = ring.capacity();
    let total = capacity * 8;

    let writer = {
        let ring = ring.clone();
        std::thread::spawn(move || {
            // Sequence values, so the consumer can prove FIFO order and completeness.
            for i in 0..total {
                ring.write_blocking(&[i as f32], &never);
            }
        })
    };

    let mut seen = 0usize;
    let mut buf = vec![0f32; 64];
    while seen < total {
        let n = ring.drain_into(&mut buf);
        for &s in &buf[..n] {
            assert_eq!(
                s as usize, seen,
                "AUD-001: samples must arrive in order, unduplicated"
            );
            seen += 1;
        }
        assert!(
            ring.occupancy() <= capacity,
            "occupancy {} exceeded the bound {capacity}",
            ring.occupancy()
        );
        if n == 0 {
            std::thread::yield_now();
        }
    }
    writer.join().unwrap();
    assert_eq!(
        seen, total,
        "every sample written must be readable exactly once"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_drain_role_survives_repeated_handoffs_without_stalling_the_writer() {
    // D-1: exactly one consumer holds the drain role at all times. Zero consumers stalls
    // Spotify and presents as a crash, so this cycles the handoff while a writer runs.
    let (hub, pacer_rx) = AudioHub::new(60);
    tokio::spawn(null_pacer(hub.clone(), pacer_rx));

    let written = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (ring, written, stop) = (hub.ring.clone(), written.clone(), stop.clone());
        std::thread::spawn(move || {
            let frame = vec![0.25f32; FRAME_SAMPLES];
            while !stop.load(Ordering::Relaxed) {
                ring.write_blocking(&frame, &|| stop.load(Ordering::Relaxed));
                written.fetch_add(FRAME_SAMPLES, Ordering::Relaxed);
            }
        })
    };

    for cycle in 0..3 {
        let before = written.load(Ordering::Relaxed);

        // Pacer holds the role.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let with_pacer = written.load(Ordering::Relaxed);
        assert!(
            with_pacer > before,
            "cycle {cycle}: pacer must keep the writer moving"
        );

        // Hand over to the reader, then drain as songbird would.
        hub.voice_tx.send(true).unwrap();
        let mut reader = VoiceReader::new(&hub);
        for _ in 0..4 {
            let mut buf = vec![0u8; FRAME_SAMPLES * 4];
            // CSM-001 again: songbird reads a short result as end of stream.
            assert_eq!(reader.read(&mut buf).unwrap(), buf.len());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let with_reader = written.load(Ordering::Relaxed);
        assert!(
            with_reader > with_pacer,
            "cycle {cycle}: reader must keep the writer moving"
        );

        // Drop restores the role to the pacer with no explicit call anywhere (CSM-004).
        drop(reader);
        assert!(
            !hub.voice_bound(),
            "cycle {cycle}: Drop must release the role"
        );
    }

    stop.store(true, Ordering::Relaxed);
    hub.ring.wake_writer();
    writer.join().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_the_reader_wakes_a_writer_already_blocked_on_a_full_ring() {
    // The termination path the unit tests cannot reach: the reader disappears while the
    // writer is parked inside `write_blocking`. Without the `wake_writer` in `Drop` the
    // writer sits out its condvar timeout while the pacer has already resumed.
    let (hub, pacer_rx) = AudioHub::new(20); // one frame: fills immediately
    hub.voice_tx.send(true).unwrap();
    let reader = VoiceReader::new(&hub);
    tokio::spawn(null_pacer(hub.clone(), pacer_rx));

    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let (ring, done) = (hub.ring.clone(), done.clone());
        std::thread::spawn(move || {
            // Four frames into a one-frame ring: this cannot complete without a consumer.
            ring.write_blocking(&vec![0.5f32; FRAME_SAMPLES * 4], &never);
            done.store(true, Ordering::Relaxed);
        })
    };

    // The reader is holding the role but never reads, so the writer is stuck.
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !done.load(Ordering::Relaxed),
        "writer should be blocked on a full ring"
    );

    drop(reader);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        done.load(Ordering::Relaxed),
        "CSM-004: Drop must restore the pacer and unblock the writer"
    );
    writer.join().unwrap();
}

#[test]
fn a_flush_discards_the_previous_track_and_nothing_else() {
    // FLS-001, FLS-002 and FLS-006 end to end. The discard happens on the writing thread,
    // and it must clear the resampler's accumulator as well as the ring (D-6).
    let ring = Arc::new(Ring::new(5_000));
    let mut producer = SinkProducer::new(ring.clone());

    // A loud track, then a quiet one: amplitude is what identifies the source stream.
    producer.write_ms(1_000, 1.0);
    let stale = ring.occupancy();
    assert!(
        stale > 90_000,
        "expected about a second of audio, got {stale} samples"
    );

    ring.flush(); // as the Spirc event loop signals on TrackChanged or Seeked
    producer.write_ms(200, 0.02);

    let fresh = ring.occupancy();
    assert!(
        fresh < stale / 4,
        "FLS-002: {fresh} of {stale} samples remain, so the previous track was not discarded"
    );

    // And what survived belongs to the new track, not the old one. This is the D-6 half:
    // clearing only the ring would leave a chunk of the loud track inside the resampler.
    let mut out = vec![0f32; fresh];
    ring.drain_into(&mut out);
    let loud = out.iter().filter(|s| s.abs() > 0.25).count();
    assert!(
        loud == 0,
        "{loud} of {} drained samples came from the discarded track",
        out.len()
    );
}

proptest! {
    /// Spec 6.2: ring buffer invariants under randomised write and drain interleavings.
    /// Writes are clamped to available room because `write_blocking` parks rather than
    /// truncating, and there is no concurrent consumer here to release it.
    #[test]
    fn ring_preserves_order_and_the_bound_under_any_interleaving(
        ops in prop::collection::vec((0usize..600, 0usize..600), 1..300)
    ) {
        let ring = Ring::new(20);
        let capacity = ring.capacity();
        let (mut written, mut read) = (0usize, 0usize);
        let mut out = vec![0f32; 600 * CHANNELS as usize];

        for (w, r) in ops {
            let room = capacity - ring.occupancy();
            let w = w.min(room);
            let batch: Vec<f32> = (written..written + w).map(|i| i as f32).collect();
            prop_assert!(ring.write_blocking(&batch, &never));
            written += w;
            prop_assert!(ring.occupancy() <= capacity);

            let n = ring.drain_into(&mut out[..r]);
            for &s in &out[..n] {
                prop_assert_eq!(s as usize, read);
                read += 1;
            }
            prop_assert_eq!(written - read, ring.occupancy());
        }
    }
}

/// The one link `handoff.rs` otherwise leaves untested: songbird has to be able to *decode*
/// what `discord::attach` hands it. `RawAdapter` declares `CODEC_TYPE_PCM_F32LE`, and that
/// decoder only exists if some crate in the graph turns on symphonia's `pcm` feature.
/// Nothing does by default here — librespot-playback asks for flac/mp3/ogg/vorbis and
/// songbird takes symphonia with `default-features = false` — so the probe finds the format,
/// the decoder lookup fails, songbird kills the track, `VoiceReader::drop` hands the drain
/// role back to the Null Pacer, and the bot sits silently in the voice channel while
/// `/status` reports it as unbound. A missing Cargo feature, invisible at compile time.
#[tokio::test]
async fn songbird_can_decode_the_voice_reader_stream() {
    use songbird::input::{codecs, Input, RawAdapter};

    let (hub, _pacer_rx) = AudioHub::new(300);
    hub.voice_tx.send(true).unwrap(); // PAT-003
    let input: Input = RawAdapter::new(
        VoiceReader::new(&hub),
        nakatsu::audio::SAMPLE_RATE,
        CHANNELS,
    )
    .into();

    input
        .make_playable(
            codecs::get_codec_registry(),
            codecs::get_probe(),
            &tokio::runtime::Handle::current(),
        )
        .expect("songbird must be able to make the voice stream playable");
}
