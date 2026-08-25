//! The custom `librespot_playback::audio_backend::Sink`. This is what replaces every
//! operating-system audio backend (ARC-002) and what makes nakatsu OS-agnostic.
//!
//! Runs on the synchronous librespot player thread. Uses `std::sync` only, is not async,
//! and touches no Tokio primitives (ARC-005).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use librespot_playback::audio_backend::{Sink, SinkError, SinkResult};
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use rubato::{FftFixedIn, Resampler};

use crate::audio::{Ring, CHANNELS, SAMPLE_RATE};

/// librespot 0.8.0 hardcodes this and its decoder rejects anything else
/// (`librespot_playback::SAMPLE_RATE`, `symphonia_decoder.rs`), so the 44.1k -> 48k
/// conversion is unconditional. VER-001.
const LIBRESPOT_RATE: u32 = 44_100;

/// Input frames per resampler call: 1024 in, 1120 out, roughly 23 ms.
///
/// `FftFixedIn` is overlap-add, so the *first* chunk after construction or after a reset
/// returns zero output frames while the overlap buffer fills. Audio therefore starts
/// reaching the ring only after about two chunks, and a flush restarts that warm-up. It
/// costs one chunk of silence at a track change, which is within the FLS-007 tolerance and
/// far below what the ring itself buffers, but it does mean a sub-chunk write produces
/// nothing at all and that is not a stall.
const CHUNK_FRAMES: usize = 1024;

pub struct DiscordSink {
    ring: Arc<Ring>,
    /// Sink-local copy of the shared flush epoch (FLS-006).
    seen_epoch: u64,
    cancel: Arc<AtomicBool>,
    resampler: FftFixedIn<f32>,
    /// Deinterleaved accumulator, one Vec per channel. librespot delivers variable-length
    /// packets; rubato wants fixed-size chunks. This bridges the two.
    accum: Vec<Vec<f32>>,
    out: Vec<Vec<f32>>,
    interleaved: Vec<f32>,
}

impl DiscordSink {
    pub fn new(
        ring: Arc<Ring>,
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, rubato::ResamplerConstructionError> {
        let ch = CHANNELS as usize;
        // ponytail: fixed-chunk FFT resampler with a leftover accumulator. Adds roughly
        // 23 ms of algorithmic latency on top of buffer_depth_ms. Swap to SincFixedIn if
        // measured quality ever matters more than CPU.
        let resampler = FftFixedIn::<f32>::new(
            LIBRESPOT_RATE as usize,
            SAMPLE_RATE as usize,
            CHUNK_FRAMES,
            1,
            ch,
        )?;
        let out = resampler.output_buffer_allocate(true);
        Ok(Self {
            ring,
            seen_epoch: 0,
            cancel,
            resampler,
            accum: vec![Vec::with_capacity(CHUNK_FRAMES * 2); ch],
            out,
            interleaved: Vec::with_capacity(CHUNK_FRAMES * 2 * ch),
        })
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

impl Sink for DiscordSink {
    fn write(&mut self, packet: AudioPacket, converter: &mut Converter) -> SinkResult<()> {
        // Consumer-side discard, performed by the writing thread. This eliminates the race
        // between a flush signalled on the Spirc event loop and a write in flight here
        // (FLS-006, PAT-004). The resampler's own accumulator is stale for the same reason
        // the ring is, so both are cleared together.
        if self.ring.begin_write(&mut self.seen_epoch) {
            for ch in &mut self.accum {
                ch.clear();
            }
            self.resampler.reset();
        }

        let samples = packet
            .samples()
            .map_err(|e| SinkError::OnWrite(e.to_string()))?;
        let samples = converter.f64_to_f32(samples);

        let ch = CHANNELS as usize;
        for (i, s) in samples.iter().enumerate() {
            self.accum[i % ch].push(*s);
        }

        // Drain the accumulator in whole resampler chunks, leaving the tail for next time.
        loop {
            let need = self.resampler.input_frames_next();
            if self.accum[0].len() < need {
                break;
            }
            let (_, produced) = self
                .resampler
                .process_into_buffer(
                    &[&self.accum[0][..need], &self.accum[1][..need]],
                    &mut self.out,
                    None,
                )
                .map_err(|e| SinkError::OnWrite(e.to_string()))?;
            for c in self.accum.iter_mut() {
                c.drain(..need);
            }

            self.interleaved.clear();
            for f in 0..produced {
                for c in 0..ch {
                    self.interleaved.push(self.out[c][f]);
                }
            }

            // Blocks while the ring is full, which is what throttles librespot to real-time
            // decode rate (AUD-001, AUD-003). Returns false only on cancellation (AUD-004).
            if !self
                .ring
                .write_blocking(&self.interleaved, &|| self.cancelled())
            {
                return Ok(());
            }
        }
        Ok(())
    }

    fn stop(&mut self) -> SinkResult<()> {
        // Not a flush: FLS-004 forbids discarding on pause or stop, and librespot calls
        // stop() on pause. Trailing audio must play out.
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::Ring;

    fn sink(depth_ms: u32) -> (Arc<Ring>, Arc<AtomicBool>, DiscordSink) {
        let ring = Arc::new(Ring::new(depth_ms));
        let cancel = Arc::new(AtomicBool::new(false));
        let s = DiscordSink::new(ring.clone(), cancel.clone()).unwrap();
        (ring, cancel, s)
    }

    /// Interleaved stereo sine at 44.1 kHz, `frames` frames.
    fn sine(frames: usize, hz: f64) -> AudioPacket {
        let mut v = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let s = (2.0 * std::f64::consts::PI * hz * n as f64 / LIBRESPOT_RATE as f64).sin();
            v.push(s);
            v.push(s);
        }
        AudioPacket::Samples(v)
    }

    #[test]
    fn resamples_44100_to_48000_at_the_right_ratio() {
        let (ring, _c, mut s) = sink(10_000);
        let mut conv = Converter::new(None);
        let in_frames = 44_100;
        s.write(sine(in_frames, 440.0), &mut conv).unwrap();

        let out_frames = ring.occupancy() / CHANNELS as usize;
        let expected = in_frames * SAMPLE_RATE as usize / LIBRESPOT_RATE as usize;
        // One chunk of input may still be sitting in the accumulator, plus resampler delay.
        let slack = 2 * CHUNK_FRAMES;
        assert!(
            out_frames + slack >= expected && out_frames <= expected + slack,
            "AUD-007: got {out_frames} frames, expected about {expected}"
        );
    }

    #[test]
    fn variable_packet_sizes_produce_the_same_total() {
        let (ring, _c, mut s) = sink(10_000);
        let mut conv = Converter::new(None);
        // librespot packets are not a nice multiple of the resampler chunk.
        for n in [37usize, 1, 999, 4096, 13, 700] {
            s.write(sine(n, 220.0), &mut conv).unwrap();
        }
        let total_in: usize = [37, 1, 999, 4096, 13, 700].iter().sum();
        let out_frames = ring.occupancy() / CHANNELS as usize;
        let expected = total_in * SAMPLE_RATE as usize / LIBRESPOT_RATE as usize;
        assert!(
            out_frames + 2 * CHUNK_FRAMES >= expected && out_frames <= expected + 2 * CHUNK_FRAMES,
            "got {out_frames}, expected about {expected}"
        );
    }

    #[test]
    fn cancellation_unblocks_a_full_ring() {
        // 20 ms ring, no consumer: the writer must give up rather than deadlock (AUD-004).
        let (ring, cancel, mut s) = sink(20);
        let mut conv = Converter::new(None);
        cancel.store(true, Ordering::Relaxed);
        s.write(sine(44_100, 440.0), &mut conv).unwrap();
        assert!(ring.occupancy() <= ring.capacity());
    }

    #[test]
    fn flush_clears_the_resampler_accumulator_too() {
        let (ring, _c, mut s) = sink(10_000);
        let mut conv = Converter::new(None);
        // Leave a partial chunk sitting in the accumulator.
        s.write(sine(500, 440.0), &mut conv).unwrap();
        assert_eq!(
            ring.occupancy(),
            0,
            "500 frames is under one resampler chunk"
        );
        assert_eq!(s.accum[0].len(), 500);

        ring.flush(); // FLS-001/FLS-002: track change or seek
        s.write(sine(1, 440.0), &mut conv).unwrap();
        assert_eq!(
            s.accum[0].len(),
            1,
            "stale audio must not survive a flush inside the resampler"
        );
    }
}
