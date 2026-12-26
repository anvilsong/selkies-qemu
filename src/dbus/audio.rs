//! Guest audio ingestion for `BACKEND=dbus`.
//!
//! Supports BOTH:
//! 1. Native QEMU `-audiodev dbus` (`org.qemu.Display1.Audio` ->
//!    `org.qemu.Display1.AudioOutListener.Write`), eliminating `/run/audio.py`
//!    and `WEB=Y` dependency when configured, and
//! 2. Legacy raw 48 kHz `s16le` stereo PCM Unix socket (`AUDIO_SOCKET`, e.g.
//!    `/run/shm/audio.sock`).
//!
//! Both paths enforce strict 4-byte stereo `s16le` frame alignment
//! (`PCM_FRAME_BYTES = 4`) and feed a byte- and chunk-bounded drop-oldest queue
//! (`PCM_QUEUE_CAPACITY = 16`, `PCM_QUEUE_MAX_BYTES = 7680` = 40 ms) into
//! `pacat` (`sq_audio` PulseAudio null-sink) with an 8 KiB Linux pipe buffer
//! so slow downstream playback never backpressures QEMU or accumulates
//! standing latency.

use std::collections::{HashMap, VecDeque};
use std::os::fd::AsFd;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use crate::dbus::wire::{
    DBUS_FLAG_NO_REPLY_EXPECTED, DBUS_TYPE_METHOD_CALL, DBusConn, DBusMessage, DBusVal, DBusWriter,
    enc_byte_array, encode_get_all_interfaces_reply, unix_socketpair_handover,
};
use crate::selkies::{PULSE_SINK_NAME, PULSE_SOCK};

pub const DBUS_AUDIO_OBJ: &str = "/org/qemu/Display1/Audio";
pub const DBUS_AUDIO_IFACE: &str = "org.qemu.Display1.Audio";
pub const VIRTUAL_MIC_SOURCE: &str = "SelkiesVirtualMic";

pub const PCM_SAMPLE_RATE: u32 = 48_000;
pub const PCM_CHANNELS: u32 = 2;
/// One 16-bit little-endian stereo PCM frame (2 bytes * 2 channels).
pub const PCM_FRAME_BYTES: usize = 4;
/// Bounded chunk-count depth between audio producer and `pacat`; drops oldest on overflow.
pub const PCM_QUEUE_CAPACITY: usize = 16;
/// Maximum total queued playback bytes (`40 ms` @ 48 kHz stereo `s16le` = 7,680 B).
/// Bounding by bytes absorbs bursty small chunks with 0 drops while strictly
/// capping standing audio latency.
pub const PCM_QUEUE_MAX_BYTES: usize = 7_680;
/// Target Linux pipe buffer size for `pacat` stdin (`4 KiB` = 21.3 ms of
/// 48 kHz stereo `s16le` PCM, the 1-page Linux minimum — 16x smaller than the
/// 64 KiB / 341.3 ms default and half the prior 8 KiB blind reservoir).
pub const PACAT_PIPE_BYTES: usize = 4_096;
/// Maximum buffered microphone bytes (~500 ms @ 48 kHz s16le stereo) in the
/// non-blocking `AudioInListener` ring buffer.
pub const MIC_RING_CAPACITY: usize = 48_000 * PCM_FRAME_BYTES / 2;
/// Maximum simultaneous guest audio streams permitted in each direction
/// (`AudioOutListener` and `AudioInListener`), matching upstream `STREAMS = 16`.
pub const MAX_AUDIO_STREAMS: usize = 16;

/// PCM stream format negotiated via `org.qemu.Display1.AudioOutListener.Init`
/// (defaults to 48 kHz stereo `s16le` for `AUDIO_SOCKET` and initial boot prime).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub rate: u32,
    pub channels: u32,
    pub pacat_format: &'static str,
    pub frame_bytes: usize,
}

impl Default for PcmFormat {
    fn default() -> Self {
        Self {
            rate: PCM_SAMPLE_RATE,
            channels: PCM_CHANNELS,
            pacat_format: "s16le",
            frame_bytes: PCM_FRAME_BYTES,
        }
    }
}

/// Normal ASRC target residual queue residence in milliseconds (`144` frames =
/// `576 B` @ 48 kHz stereo `s16le`).
pub const ASRC_TARGET_MS: f64 = 3.0;
/// Total deadband width around [`ASRC_TARGET_MS`] (`1.0 ms` = `±0.5 ms`, i.e. `[2.5, 3.5] ms`).
pub const ASRC_DEADBAND_MS: f64 = 1.0;
/// Idle inter-chunk gap threshold in milliseconds that resets ASRC to `Idle`.
pub const ASRC_IDLE_RESET_MS: f64 = 250.0;
/// Exponential bleed time constant in seconds while in `Unobservable` state.
pub const ASRC_BLEED_TAU_S: f64 = 2.0;
/// Continuous empty-queue duration in seconds required to transition from
/// `Tracking` back to `Unobservable` (prevents single-chunk sawtooth troughs
/// from aborting active clock tracking while `Idle -> Unobservable` is instant).
pub const ASRC_UNOBSERVABLE_HOLD_S: f64 = 0.25;
/// Emergency high-water queue residence in milliseconds (`960` frames = `3,840 B`
/// @ 48 kHz stereo `s16le`). Triggers an emergency trim ONLY if the PI rate
/// controller is positively saturated.
pub const ASRC_EMERGENCY_HIGH_MS: f64 = 20.0;
/// Post-trim low-water target in milliseconds (`384` frames = `1,536 B`
/// @ 48 kHz stereo `s16le`) when the emergency high-water guard fires.
pub const ASRC_EMERGENCY_LOW_MS: f64 = 8.0;
/// PI controller update cadence in milliseconds.
pub const ASRC_UPDATE_CADENCE_MS: f64 = 20.0;
/// Exponential moving average smoothing factor (`tau ~= 250 ms` at 20 ms cadence).
pub const ASRC_EMA_ALPHA: f64 = 0.0769;
/// Proportional gain (`ppm` per millisecond of deadbanded queue error).
/// Paired with [`ASRC_KI_PPM_PER_MS_S`] for exact critical damping (`zeta = 1.0`,
/// `omega_n = 0.15 rad/s`) around the tightened `3.0 ms` residual queue target.
pub const ASRC_KP_PPM_PER_MS: f64 = 300.0;
/// Integral gain (`ppm` per millisecond-second of deadbanded queue error).
pub const ASRC_KI_PPM_PER_MS_S: f64 = 22.5;
/// Symmetric rate-adjustment clamp (`+-3,000 ppm`, i.e. ratio `1.0 +- 0.003`).
pub const ASRC_MAX_PPM: f64 = 3_000.0;
/// Maximum rate slew (`500 ppm/s`, i.e. `<= 10 ppm` per 20 ms update).
pub const ASRC_MAX_SLEW_PPM_PER_S: f64 = 500.0;

impl PcmFormat {
    /// Returns a 10 ms silence buffer size aligned to `frame_bytes`.
    pub fn prime_silence_bytes(self) -> usize {
        let frames = (self.rate as usize / 100).max(1);
        frames.saturating_mul(self.frame_bytes.max(1))
    }

    /// Returns whole frames of silence (at most `bytes` long): `0x80` for
    /// unsigned 8-bit PCM (`u8`), `0x00` for signed/float formats.
    pub fn silence(self, bytes: usize) -> Vec<u8> {
        let frame = self.frame_bytes.max(1);
        let level = if self.pacat_format == "u8" {
            0x80
        } else {
            0x00
        };
        vec![level; (bytes / frame) * frame]
    }

    /// Bytes per millisecond of PCM audio for this format.
    pub fn bytes_per_ms(self) -> f64 {
        (f64::from(self.rate) * self.frame_bytes.max(1) as f64) / 1_000.0
    }

    /// Converts a duration in milliseconds to a frame-aligned byte count.
    pub fn ms_to_aligned_bytes(self, ms: f64) -> usize {
        let fb = self.frame_bytes.max(1);
        let frames = ((f64::from(self.rate) * ms) / 1_000.0).round().max(1.0) as usize;
        frames.saturating_mul(fb)
    }

    /// Converts a byte count into milliseconds of PCM audio for this format.
    pub fn bytes_to_ms(self, bytes: usize) -> f64 {
        let bpm = self.bytes_per_ms();
        if bpm > 0.0 { bytes as f64 / bpm } else { 0.0 }
    }

    /// Returns `true` when this format is 16-bit little-endian signed PCM
    /// supported by [`LinearS16leResampler`].
    pub fn is_s16le_resamplable(self) -> bool {
        self.pacat_format == "s16le"
            && (1..=8).contains(&self.channels)
            && self.frame_bytes == (self.channels as usize) * 2
    }
}

#[forbid(unsafe_code)]
mod asrc {
    use super::{
        ASRC_BLEED_TAU_S, ASRC_DEADBAND_MS, ASRC_EMA_ALPHA, ASRC_KI_PPM_PER_MS_S,
        ASRC_KP_PPM_PER_MS, ASRC_MAX_PPM, ASRC_MAX_SLEW_PPM_PER_S, ASRC_TARGET_MS,
        ASRC_UNOBSERVABLE_HOLD_S, ASRC_UPDATE_CADENCE_MS, PcmFormat,
    };

    const MAX_ASRC_CHANNELS: usize = 8;

    /// Operating state of the 3-state safe-Rust ASRC PI controller.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum AsrcState {
        /// Stream inactive, reset via `Init`/`Fini`, or after a `>= 250 ms` gap.
        Idle,
        /// Stream active but residual queue is empty (`q_res == 0`), so actual
        /// downstream pipe/PulseAudio occupancy is unobservable; rate is clamped
        /// non-negative (`>= 0 ppm`) and gently bled toward `0 ppm` over `2 s`.
        Unobservable,
        /// Meaningful residual queue occupancy (`q_res > 0`); active PI tracking
        /// with symmetric deadband, clamp anti-windup, and slew-saturation freeze.
        Tracking,
    }

    /// Bounded 3-state PI clock-drift controller regulating residual playback
    /// queue residence around [`ASRC_TARGET_MS`] (`3.0 ms`) with `±1.0 ms`
    /// symmetric deadband, 250 ms EMA smoothing, `+-3,000 ppm` clamping,
    /// `<= 500 ppm/s` slew limiting, and clamp + slew-saturation anti-windup.
    #[derive(Debug, Clone)]
    pub struct AsrcPiController {
        state: AsrcState,
        q_ema_ms: f64,
        integral_ppm: f64,
        ratio_ppm: f64,
        saturated: bool,
        accum_s: f64,
        q_accum_ms_s: f64,
        empty_s: f64,
    }

    impl Default for AsrcPiController {
        fn default() -> Self {
            Self::new()
        }
    }

    impl AsrcPiController {
        pub fn new() -> Self {
            Self {
                state: AsrcState::Idle,
                q_ema_ms: 0.0,
                integral_ppm: 0.0,
                ratio_ppm: 0.0,
                saturated: false,
                accum_s: 0.0,
                q_accum_ms_s: 0.0,
                empty_s: 0.0,
            }
        }

        pub fn reset(&mut self) {
            *self = Self::new();
        }

        /// Transitions to [`AsrcState::Idle`], zeroing rate and integral state.
        pub fn note_idle_reset(&mut self) {
            self.reset();
        }

        /// Current 3-state controller mode.
        pub fn state(&self) -> AsrcState {
            self.state
        }

        /// Current slew-limited rate adjustment in ppm (`> 0` consumes guest
        /// input faster to drain excess backlog; `< 0` stretches input).
        pub fn ratio_ppm(&self) -> f64 {
            self.ratio_ppm
        }

        /// Output-to-input frame ratio `r = 1 / (1 + u * 1e-6)`.
        pub fn ratio(&self) -> f64 {
            1.0 / (1.0 + self.ratio_ppm * 1e-6)
        }

        /// Smoothed residual queue occupancy estimate in milliseconds.
        pub fn q_ema_ms(&self) -> f64 {
            self.q_ema_ms
        }

        /// Returns `true` when the PI controller is positively saturated at
        /// `+ASRC_MAX_PPM`, permitting the emergency `> 20 ms -> 8 ms` trim.
        pub fn is_saturated(&self) -> bool {
            self.saturated
        }

        fn deadband_error(q_ms: f64) -> f64 {
            let half_band = ASRC_DEADBAND_MS * 0.5;
            let raw = q_ms - ASRC_TARGET_MS;
            if raw.abs() <= half_band {
                0.0
            } else {
                raw.signum() * (raw.abs() - half_band)
            }
        }

        /// Synchronizes the EMA estimate immediately after an emergency trim so
        /// the controller resumes cleanly at the post-trim occupancy without
        /// double-trimming.
        pub fn note_emergency_trim(&mut self, post_trim_q_ms: f64) {
            self.q_ema_ms = post_trim_q_ms;
            self.accum_s = 0.0;
            self.q_accum_ms_s = 0.0;
            self.empty_s = 0.0;
            self.state = if post_trim_q_ms > 1e-6 {
                AsrcState::Tracking
            } else {
                AsrcState::Unobservable
            };
            let error_ms = Self::deadband_error(self.q_ema_ms);
            let unclamped = ASRC_KP_PPM_PER_MS * error_ms + self.integral_ppm;
            self.saturated = self.ratio_ppm >= ASRC_MAX_PPM - 1e-6 && unclamped >= ASRC_MAX_PPM;
        }

        /// Runs one PI update step for observed residual queue depth `q_res_ms`
        /// over elapsed audio duration `dt_s`.
        pub fn update_step(&mut self, q_res_ms: f64, dt_s: f64) -> f64 {
            if dt_s <= 0.0 || !q_res_ms.is_finite() || !dt_s.is_finite() {
                return self.ratio_ppm;
            }
            let cadence_s = ASRC_UPDATE_CADENCE_MS / 1_000.0;
            let alpha = if (dt_s - cadence_s).abs() < 1e-9 {
                ASRC_EMA_ALPHA
            } else {
                1.0 - (1.0 - ASRC_EMA_ALPHA).powf(dt_s / cadence_s)
            };
            let max_step = ASRC_MAX_SLEW_PPM_PER_S * dt_s;

            // `UNOBSERVABLE`: empty residual queue cannot distinguish starvation
            // from an unblocked downstream 4 KiB pipe; NEVER wind negative!
            // From `Idle`/`Unobservable`, stay `Unobservable` immediately.
            // From `Tracking`, require sustained emptiness (`>= 250 ms`) so a
            // single-chunk sawtooth trough never aborts active clock tracking.
            if q_res_ms <= 1e-6 {
                self.empty_s += dt_s;
                let enter_unobservable = self.state != AsrcState::Tracking
                    || self.empty_s + 1e-9 >= ASRC_UNOBSERVABLE_HOLD_S;
                if enter_unobservable {
                    self.state = AsrcState::Unobservable;
                    self.q_ema_ms += alpha * (0.0 - self.q_ema_ms);
                    let bleed = (-dt_s / ASRC_BLEED_TAU_S).exp();
                    self.integral_ppm = (self.integral_ppm * bleed).clamp(0.0, ASRC_MAX_PPM);
                    let next = if self.ratio_ppm < 0.0 {
                        (self.ratio_ppm + max_step).min(0.0)
                    } else {
                        let target = (self.ratio_ppm * bleed).clamp(0.0, ASRC_MAX_PPM);
                        let delta = (target - self.ratio_ppm).clamp(-max_step, max_step);
                        (self.ratio_ppm + delta).clamp(0.0, ASRC_MAX_PPM)
                    };
                    self.ratio_ppm = if next.abs() < 1e-6 { 0.0 } else { next };
                    self.saturated = false;
                    return self.ratio_ppm;
                }
            } else {
                self.empty_s = 0.0;
            }

            // `TRACKING`: seed EMA cleanly on transition out of Idle/Unobservable
            // so stale 0.0 ms history never triggers a false negative startup dip.
            if self.state != AsrcState::Tracking {
                self.q_ema_ms = q_res_ms;
                self.state = AsrcState::Tracking;
            } else {
                self.q_ema_ms += alpha * (q_res_ms - self.q_ema_ms);
            }

            let error_ms = Self::deadband_error(self.q_ema_ms);
            let p_term = ASRC_KP_PPM_PER_MS * error_ms;
            let candidate_i = self.integral_ppm + ASRC_KI_PPM_PER_MS_S * error_ms * dt_s;
            let unclamped = p_term + candidate_i;
            let clamped = unclamped.clamp(-ASRC_MAX_PPM, ASRC_MAX_PPM);
            let desired_delta = clamped - self.ratio_ppm;

            // Anti-windup: freeze integrator on both output clamp saturation
            // AND slew-rate saturation when error pushes further away.
            let clamp_winding_up = (unclamped > ASRC_MAX_PPM && error_ms > 0.0)
                || (unclamped < -ASRC_MAX_PPM && error_ms < 0.0);
            let slew_limited = (desired_delta > max_step && error_ms > 0.0)
                || (desired_delta < -max_step && error_ms < 0.0);
            if !clamp_winding_up && !slew_limited {
                self.integral_ppm = candidate_i.clamp(-ASRC_MAX_PPM, ASRC_MAX_PPM);
            }

            let delta = desired_delta.clamp(-max_step, max_step);
            self.ratio_ppm = (self.ratio_ppm + delta).clamp(-ASRC_MAX_PPM, ASRC_MAX_PPM);
            self.saturated = self.ratio_ppm >= ASRC_MAX_PPM - 1e-6;
            self.ratio_ppm
        }

        /// Accumulates audio time and time-weighted residual queue depth
        /// (preventing chunk-size aliasing with the 20 ms cadence) and triggers
        /// a PI step whenever the 20 ms update cadence elapses.
        pub fn advance_audio_time(&mut self, q_res_ms: f64, chunk_dt_s: f64) -> f64 {
            if chunk_dt_s <= 0.0 || !chunk_dt_s.is_finite() || !q_res_ms.is_finite() {
                return self.ratio_ppm;
            }
            self.accum_s += chunk_dt_s;
            self.q_accum_ms_s += q_res_ms.max(0.0) * chunk_dt_s;
            let cadence_s = ASRC_UPDATE_CADENCE_MS / 1_000.0;
            if self.accum_s + 1e-9 >= cadence_s {
                let dt = self.accum_s;
                let q_mean_ms = self.q_accum_ms_s / dt;
                self.accum_s = 0.0;
                self.q_accum_ms_s = 0.0;
                self.update_step(q_mean_ms, dt);
            }
            self.ratio_ppm
        }
    }

    /// Continuous variable-ratio linear resampler for interleaved `s16le` PCM
    /// (`1..=8` channels) using an `f64` phase accumulator with carried
    /// previous-chunk final frame for click-free chunk boundaries and bit-exact
    /// unity passthrough at `0 ppm`.
    #[derive(Debug, Clone)]
    pub struct LinearS16leResampler {
        channels: usize,
        prev_frame: [i16; MAX_ASRC_CHANNELS],
        has_prev: bool,
        phase: f64,
    }

    impl LinearS16leResampler {
        pub fn new(channels: u32) -> Self {
            Self {
                channels: (channels as usize).clamp(1, MAX_ASRC_CHANNELS),
                prev_frame: [0; MAX_ASRC_CHANNELS],
                has_prev: false,
                phase: 0.0,
            }
        }

        pub fn reset(&mut self, channels: u32) {
            *self = Self::new(channels);
        }

        /// Resamples a frame-aligned `s16le` byte slice into `out` (reusing its
        /// allocation) using rate adjustment `ratio_ppm` (clamped to `+-ASRC_MAX_PPM`).
        ///
        /// Returns `false` on the bit-exact unity fast path (`ratio_ppm == 0` and
        /// `phase == 0.0`), signalling that the caller may write
        /// `&input[..in_frames * frame_bytes]` directly with ZERO allocation or copy.
        /// Returns `true` when resampled bytes were written into `out`.
        pub fn process_into(&mut self, input: &[u8], ratio_ppm: f64, out: &mut Vec<u8>) -> bool {
            out.clear();
            let channels = self.channels;
            let frame_bytes = channels * 2;
            let in_frames = input.len() / frame_bytes;
            if in_frames == 0 {
                return true;
            }

            let clamped_ppm = if ratio_ppm.is_finite() {
                ratio_ppm.clamp(-ASRC_MAX_PPM, ASRC_MAX_PPM)
            } else {
                0.0
            };
            let step = 1.0 + clamped_ppm * 1e-6;

            // Bit-exact unity fast path when phase is aligned and ratio is 1.0.
            if step == 1.0 && self.phase == 0.0 {
                let last_off = (in_frames - 1) * frame_bytes;
                for (ch, slot) in self.prev_frame.iter_mut().enumerate().take(channels) {
                    let off = last_off + ch * 2;
                    *slot = i16::from_le_bytes([input[off], input[off + 1]]);
                }
                self.has_prev = true;
                return false;
            }

            let read_sample = |frame_idx: usize, ch: usize| -> i16 {
                let off = frame_idx * frame_bytes + ch * 2;
                i16::from_le_bytes([input[off], input[off + 1]])
            };

            let est_out = ((in_frames as f64) / step).ceil() as usize + 2;
            let est_bytes = est_out.saturating_mul(frame_bytes);
            if out.capacity() < est_bytes {
                out.reserve(est_bytes - out.len());
            }
            let max_pos = (in_frames - 1) as f64;

            while self.phase <= max_pos {
                if self.phase < 0.0 {
                    let frac = (self.phase + 1.0).clamp(0.0, 1.0);
                    for ch in 0..channels {
                        let a = if self.has_prev {
                            f64::from(self.prev_frame[ch])
                        } else {
                            f64::from(read_sample(0, ch))
                        };
                        let b = f64::from(read_sample(0, ch));
                        let sample = (a + (b - a) * frac)
                            .round()
                            .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
                            as i16;
                        out.extend_from_slice(&sample.to_le_bytes());
                    }
                } else {
                    let idx = self.phase.floor() as usize;
                    let frac = self.phase - idx as f64;
                    if idx + 1 < in_frames {
                        for ch in 0..channels {
                            let a = f64::from(read_sample(idx, ch));
                            let b = f64::from(read_sample(idx + 1, ch));
                            let sample = (a + (b - a) * frac)
                                .round()
                                .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
                                as i16;
                            out.extend_from_slice(&sample.to_le_bytes());
                        }
                    } else {
                        for ch in 0..channels {
                            let sample = read_sample(in_frames - 1, ch);
                            out.extend_from_slice(&sample.to_le_bytes());
                        }
                    }
                }
                self.phase += step;
            }

            for (ch, slot) in self.prev_frame.iter_mut().enumerate().take(channels) {
                *slot = read_sample(in_frames - 1, ch);
            }
            self.has_prev = true;
            self.phase -= in_frames as f64;
            true
        }

        /// Resamples a frame-aligned `s16le` byte slice using rate adjustment
        /// `ratio_ppm` (clamped to `+-ASRC_MAX_PPM`).
        pub fn process(&mut self, input: &[u8], ratio_ppm: f64) -> Vec<u8> {
            let mut out = Vec::new();
            if self.process_into(input, ratio_ppm, &mut out) {
                out
            } else {
                let frame_bytes = self.channels * 2;
                let in_frames = input.len() / frame_bytes;
                input[..in_frames * frame_bytes].to_vec()
            }
        }
    }

    /// Combines [`AsrcPiController`] and [`LinearS16leResampler`] into a single
    /// consumer-side rate matcher for `pacat` playback.
    #[derive(Debug, Clone)]
    pub struct AudioRateMatcher {
        fmt: PcmFormat,
        controller: AsrcPiController,
        resampler: LinearS16leResampler,
    }

    impl AudioRateMatcher {
        pub fn new(fmt: PcmFormat) -> Self {
            Self {
                fmt,
                controller: AsrcPiController::new(),
                resampler: LinearS16leResampler::new(fmt.channels),
            }
        }

        pub fn reset(&mut self, fmt: PcmFormat) {
            self.fmt = fmt;
            self.controller.reset();
            self.resampler.reset(fmt.channels);
        }

        pub fn note_idle_reset(&mut self) {
            self.controller.note_idle_reset();
            self.resampler.reset(self.fmt.channels);
        }

        pub fn state(&self) -> AsrcState {
            self.controller.state()
        }

        pub fn ratio_ppm(&self) -> f64 {
            self.controller.ratio_ppm()
        }

        pub fn ratio(&self) -> f64 {
            self.controller.ratio()
        }

        pub fn q_ema_ms(&self) -> f64 {
            self.controller.q_ema_ms()
        }

        pub fn is_saturated(&self) -> bool {
            self.controller.is_saturated()
        }

        pub fn note_emergency_trim(&mut self, post_trim_bytes: usize) {
            let post_trim_ms = self.fmt.bytes_to_ms(post_trim_bytes);
            self.controller.note_emergency_trim(post_trim_ms);
        }

        /// Updates the 3-state PI controller using pre-pop queue occupancy
        /// (`q_res = max(0, q_pre - T_chunk)`) and resamples `input` into `out`
        /// when needed, returning a slice directly into `input` on the unity
        /// fast path (zero allocation, zero copy).
        pub fn process_chunk_pre_pop_into<'a>(
            &mut self,
            input: &'a [u8],
            pre_pop_bytes: usize,
            out: &'a mut Vec<u8>,
        ) -> &'a [u8] {
            let residual_bytes = pre_pop_bytes.saturating_sub(input.len());
            self.process_chunk_into(input, residual_bytes, out)
        }

        /// Updates the 3-state PI controller using the residual queue occupancy
        /// after pop (`q_res`) and resamples `input` into `out` when needed.
        pub fn process_chunk_into<'a>(
            &mut self,
            input: &'a [u8],
            queued_bytes_after_pop: usize,
            out: &'a mut Vec<u8>,
        ) -> &'a [u8] {
            let fb = self.fmt.frame_bytes.max(1);
            let in_frames = input.len() / fb;
            if in_frames == 0 {
                out.clear();
                return &[];
            }
            let q_res_ms = self.fmt.bytes_to_ms(queued_bytes_after_pop);
            let chunk_dt_s = in_frames as f64 / f64::from(self.fmt.rate.max(1));
            let ppm = self.controller.advance_audio_time(q_res_ms, chunk_dt_s);
            if self.fmt.is_s16le_resamplable() {
                if self.resampler.process_into(input, ppm, out) {
                    out.as_slice()
                } else {
                    &input[..in_frames * fb]
                }
            } else {
                out.clear();
                &input[..in_frames * fb]
            }
        }

        /// Updates the 3-state PI controller using pre-pop queue occupancy
        /// (`q_res = max(0, q_pre - T_chunk)`) and resamples `input`.
        pub fn process_chunk_pre_pop(&mut self, input: &[u8], pre_pop_bytes: usize) -> Vec<u8> {
            let residual_bytes = pre_pop_bytes.saturating_sub(input.len());
            self.process_chunk(input, residual_bytes)
        }

        /// Updates the 3-state PI controller using the residual queue occupancy
        /// after pop (`q_res`) and resamples `input` continuously for `pacat`.
        pub fn process_chunk(&mut self, input: &[u8], queued_bytes_after_pop: usize) -> Vec<u8> {
            let mut out = Vec::new();
            let len = self
                .process_chunk_into(input, queued_bytes_after_pop, &mut out)
                .len();
            if len == 0 {
                Vec::new()
            } else if out.is_empty() {
                input[..len].to_vec()
            } else {
                out
            }
        }
    }
}

pub use asrc::{AsrcPiController, AsrcState, AudioRateMatcher, LinearS16leResampler};

/// Parses `org.qemu.Display1.AudioOutListener.Init(id: t, bits: y, is_signed: b,
/// is_float: b, freq: u, nchannels: y, bytes_per_frame: u, bytes_per_second: u,
/// be: b)` (40-byte aligned D-Bus body) into a validated [`PcmFormat`].
pub fn parse_audio_init_format(body: &[u8]) -> Option<PcmFormat> {
    if body.len() < 40 {
        return None;
    }
    let bits = body[8];
    let is_signed = u32::from_le_bytes(body[12..16].try_into().ok()?) != 0;
    let is_float = u32::from_le_bytes(body[16..20].try_into().ok()?) != 0;
    let freq = u32::from_le_bytes(body[20..24].try_into().ok()?);
    let nchannels = u32::from(body[24]);
    let bytes_per_frame = u32::from_le_bytes(body[28..32].try_into().ok()?) as usize;
    let be = u32::from_le_bytes(body[36..40].try_into().ok()?) != 0;

    if !(8_000..=192_000).contains(&freq) || !(1..=8).contains(&nchannels) {
        return None;
    }

    let pacat_format = match (bits, is_signed, is_float, be) {
        (32, _, true, false) => "float32le",
        (32, _, true, true) => "float32be",
        (16, true, false, false) => "s16le",
        (16, true, false, true) => "s16be",
        (32, true, false, false) => "s32le",
        (32, true, false, true) => "s32be",
        (24, true, false, false) => "s24le",
        (24, true, false, true) => "s24be",
        (8, false, false, _) => "u8",
        _ => return None,
    };

    let expected_frame = (usize::from(bits) / 8).saturating_mul(nchannels as usize);
    let frame_bytes = if bytes_per_frame > 0 && bytes_per_frame <= 64 {
        bytes_per_frame
    } else {
        expected_frame.max(1)
    };

    Some(PcmFormat {
        rate: freq,
        channels: nchannels,
        pacat_format,
        frame_bytes,
    })
}

/// Accumulates arbitrary PCM byte chunks and emits strictly frame-aligned chunks.
pub struct FrameAligner {
    frame_bytes: usize,
    rem: Vec<u8>,
}

impl Default for FrameAligner {
    fn default() -> Self {
        Self {
            frame_bytes: PCM_FRAME_BYTES,
            rem: Vec::new(),
        }
    }
}

impl FrameAligner {
    pub fn set_frame_bytes(&mut self, frame_bytes: usize) {
        let fb = frame_bytes.max(1);
        if self.frame_bytes != fb {
            self.frame_bytes = fb;
            self.rem.clear();
        }
    }

    pub fn push(&mut self, incoming: &[u8]) -> Option<Vec<u8>> {
        if incoming.is_empty() {
            return None;
        }
        if self.rem.is_empty() {
            // Fast path (steady state): no carried partial frame, so copy only
            // the whole frames once and stash the (usually empty) tail.
            let whole = (incoming.len() / self.frame_bytes) * self.frame_bytes;
            self.rem.extend_from_slice(&incoming[whole..]);
            return (whole > 0).then(|| incoming[..whole].to_vec());
        }
        let mut combined = Vec::with_capacity(self.rem.len() + incoming.len());
        combined.extend_from_slice(&self.rem);
        combined.extend_from_slice(incoming);
        let whole = (combined.len() / self.frame_bytes) * self.frame_bytes;
        self.rem.clear();
        self.rem.extend_from_slice(&combined[whole..]);
        if whole == 0 {
            return None;
        }
        combined.truncate(whole);
        Some(combined)
    }

    /// Owned variant of [`Self::push`]: when no partial frame is carried over
    /// (the steady state for QEMU's frame-aligned `AudioOutListener.Write`),
    /// returns `incoming` itself with ZERO allocation or copy.
    pub fn push_owned(&mut self, mut incoming: Vec<u8>) -> Option<Vec<u8>> {
        if !self.rem.is_empty() {
            return self.push(&incoming);
        }
        let whole = (incoming.len() / self.frame_bytes) * self.frame_bytes;
        self.rem.extend_from_slice(&incoming[whole..]);
        incoming.truncate(whole);
        (whole > 0).then_some(incoming)
    }

    pub fn clear(&mut self) {
        self.rem.clear();
    }
}

/// Extracts the leading QEMU audio stream `id: t` (`u64`) from an
/// `AudioOutListener` or `AudioInListener` D-Bus method call body.
fn parse_audio_stream_id(body: &[u8]) -> Option<u64> {
    if body.len() < 8 {
        return None;
    }
    Some(u64::from_le_bytes(body[0..8].try_into().ok()?))
}

/// Extracts `(id, pcm)` from `AudioOutListener.Write(t id, ay data)` by
/// shifting the payload in place inside the owned message body (no allocation).
fn take_write_pcm(msg: &mut DBusMessage) -> Option<(u64, Vec<u8>)> {
    if msg.body.len() < 12 {
        return None;
    }
    let id = u64::from_le_bytes(msg.body[0..8].try_into().ok()?);
    let len = u32::from_le_bytes(msg.body[8..12].try_into().ok()?) as usize;
    let end = 12usize.checked_add(len)?;
    if end > msg.body.len() {
        return None;
    }
    let mut body = std::mem::take(&mut msg.body);
    body.truncate(end);
    body.drain(..12);
    Some((id, body))
}

/// Bounded drop-oldest async queue for aligned PCM chunks, plus an optional
/// negotiated [`PcmFormat`] watch channel for dynamic `AudioOutListener.Init`
/// sample-rate/format changes (e.g. `hda-duplex` 44.1 kHz vs 48 kHz).
pub struct PcmDropOldestQueue {
    cap: usize,
    max_bytes: usize,
    epoch: Instant,
    inner: Mutex<QueueState>,
    notify: Notify,
    format_tx: watch::Sender<PcmFormat>,
    dbus_active_tx: watch::Sender<bool>,
    queued_bytes_atomic: AtomicUsize,
    last_queue_age_us: AtomicU64,
    max_queue_age_us: AtomicU64,
    asrc_ratio_ppm_bits: AtomicU64,
    asrc_saturated: AtomicBool,
    clear_gen: AtomicU64,
    emergency_trim_gen: AtomicU64,
}

struct QueueState {
    buf: VecDeque<(Vec<u8>, u64)>,
    queued_bytes: usize,
    closed: bool,
    dropped: u64,
}

/// Lock-free snapshot of playback queue occupancy, dwell-time, and ASRC telemetry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioQueueTelemetry {
    pub queued_bytes: usize,
    pub last_age_us: u64,
    pub max_age_us: u64,
    pub dropped: u64,
    pub asrc_ratio_ppm: f64,
}

impl AudioQueueTelemetry {
    /// Peak queue dwell time during the telemetry window in milliseconds.
    pub fn max_queue_age_ms(self) -> f64 {
        self.max_age_us as f64 / 1_000.0
    }

    /// Cumulative evicted/trimmed playback chunk count.
    pub fn dropped_chunks(self) -> u64 {
        self.dropped
    }
}

/// Emergency high-water trim (`> high_water -> <= low_water`), preserving
/// frame alignment and retaining the newest `low_water` bytes so playback
/// never underruns immediately after a burst.
fn trim_queue_to_low_water(
    g: &mut QueueState,
    frame_bytes: usize,
    high_water: usize,
    low_water: usize,
) -> bool {
    if g.queued_bytes <= high_water || g.buf.is_empty() {
        return false;
    }
    let fb = frame_bytes.max(1);
    let mut trimmed = false;
    while g.queued_bytes > low_water {
        let Some(front_len) = g.buf.front().map(|(c, _)| c.len()) else {
            break;
        };
        if g.queued_bytes.saturating_sub(front_len) >= low_water {
            if let Some((evicted, _)) = g.buf.pop_front() {
                g.queued_bytes = g.queued_bytes.saturating_sub(evicted.len());
                g.dropped = g.dropped.saturating_add(1);
                trimmed = true;
            }
        } else {
            let excess = g.queued_bytes - low_water;
            let aligned_drop = excess.div_ceil(fb).saturating_mul(fb).min(front_len);
            if aligned_drop == 0 {
                break;
            }
            if aligned_drop >= front_len {
                if let Some((evicted, _)) = g.buf.pop_front() {
                    g.queued_bytes = g.queued_bytes.saturating_sub(evicted.len());
                    g.dropped = g.dropped.saturating_add(1);
                    trimmed = true;
                }
            } else if let Some((front, _)) = g.buf.front_mut() {
                front.drain(..aligned_drop);
                g.queued_bytes = g.queued_bytes.saturating_sub(aligned_drop);
                g.dropped = g.dropped.saturating_add(1);
                trimmed = true;
            }
            break;
        }
    }
    trimmed
}

impl PcmDropOldestQueue {
    pub fn new(cap: usize) -> Arc<Self> {
        Self::new_bounded(cap, PCM_QUEUE_MAX_BYTES)
    }

    pub fn new_bounded(cap: usize, max_bytes: usize) -> Arc<Self> {
        let (format_tx, _) = watch::channel(PcmFormat::default());
        let (dbus_active_tx, _) = watch::channel(false);
        Arc::new(Self {
            cap: cap.max(1),
            max_bytes: max_bytes.max(1),
            epoch: Instant::now(),
            inner: Mutex::new(QueueState {
                buf: VecDeque::with_capacity(cap.max(1)),
                queued_bytes: 0,
                closed: false,
                dropped: 0,
            }),
            notify: Notify::new(),
            format_tx,
            dbus_active_tx,
            queued_bytes_atomic: AtomicUsize::new(0),
            last_queue_age_us: AtomicU64::new(0),
            max_queue_age_us: AtomicU64::new(0),
            asrc_ratio_ppm_bits: AtomicU64::new(0.0f64.to_bits()),
            asrc_saturated: AtomicBool::new(false),
            clear_gen: AtomicU64::new(0),
            emergency_trim_gen: AtomicU64::new(0),
        })
    }

    fn now_us(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    /// Marks whether QEMU D-Bus audio is actively registered on this queue.
    /// Used by `QemuAudioMode::Auto` to gate `AUDIO_SOCKET` off while D-Bus
    /// audio owns the stream, preventing dual-feeder double-rate corruption.
    pub fn set_dbus_active(&self, active: bool) {
        let _ = self.dbus_active_tx.send_replace(active);
    }

    /// Returns `true` when QEMU D-Bus audio is currently active.
    pub fn is_dbus_active(&self) -> bool {
        *self.dbus_active_tx.borrow()
    }

    /// Subscribes to D-Bus audio active/inactive transitions.
    pub fn subscribe_dbus_active(&self) -> watch::Receiver<bool> {
        self.dbus_active_tx.subscribe()
    }

    /// Updates the negotiated playback PCM format and resets the ASRC
    /// controller to `Idle` (clearing any stale chunks from the prior stream
    /// even when the newly initialized format matches the previous format).
    pub fn set_format(&self, fmt: PcmFormat) {
        let mut g = self.inner.lock().unwrap();
        let changed = *self.format_tx.borrow() != fmt;
        g.buf.clear();
        g.queued_bytes = 0;
        self.queued_bytes_atomic.store(0, Ordering::Relaxed);
        self.clear_gen.fetch_add(1, Ordering::Release);
        self.set_asrc_state(0.0, false);
        if changed {
            // `send_replace` updates the stored format even before `pacat`
            // subscribes, whereas `send` is a no-op with zero receivers.
            let _ = self.format_tx.send_replace(fmt);
        }
        drop(g);
    }

    /// Subscribes to playback PCM format updates.
    pub fn subscribe_format(&self) -> watch::Receiver<PcmFormat> {
        self.format_tx.subscribe()
    }

    /// Returns the currently queued playback byte count without locking.
    pub fn queued_bytes(&self) -> usize {
        self.queued_bytes_atomic.load(Ordering::Relaxed)
    }

    /// Publishes the active ASRC rate adjustment (`ppm`) and saturation flag.
    pub fn set_asrc_state(&self, ratio_ppm: f64, saturated: bool) {
        self.asrc_ratio_ppm_bits
            .store(ratio_ppm.to_bits(), Ordering::Relaxed);
        self.asrc_saturated.store(saturated, Ordering::Release);
    }

    /// Returns the latest published ASRC rate adjustment in ppm.
    pub fn asrc_ratio_ppm(&self) -> f64 {
        f64::from_bits(self.asrc_ratio_ppm_bits.load(Ordering::Relaxed))
    }

    /// Returns whether the ASRC PI controller is currently positively saturated.
    pub fn is_asrc_saturated(&self) -> bool {
        self.asrc_saturated.load(Ordering::Acquire)
    }

    /// Monotonic generation bumped on [`Self::clear`] and format changes.
    pub fn clear_generation(&self) -> u64 {
        self.clear_gen.load(Ordering::Acquire)
    }

    /// Monotonic generation bumped whenever an emergency `> 20 ms -> 8 ms` trim runs.
    pub fn emergency_trim_generation(&self) -> u64 {
        self.emergency_trim_gen.load(Ordering::Acquire)
    }

    fn emergency_watermarks(&self, fmt: PcmFormat) -> (usize, usize) {
        let high_water = fmt
            .ms_to_aligned_bytes(ASRC_EMERGENCY_HIGH_MS)
            .min(self.max_bytes);
        let low_water = fmt
            .ms_to_aligned_bytes(ASRC_EMERGENCY_LOW_MS)
            .min(high_water);
        (high_water, low_water)
    }

    /// Trims the oldest queued PCM down to [`ASRC_EMERGENCY_LOW_MS`] (`8 ms`)
    /// if and ONLY if the PI controller is positively saturated AND queue
    /// occupancy exceeds [`ASRC_EMERGENCY_HIGH_MS`] (`20 ms`).
    ///
    /// Returns `Some(post_trim_bytes)` when a trim occurred.
    pub fn maybe_emergency_trim(&self) -> Option<usize> {
        if !self.asrc_saturated.load(Ordering::Acquire) {
            return None;
        }
        let mut g = self.inner.lock().unwrap();
        if !self.asrc_saturated.load(Ordering::Acquire) {
            return None;
        }
        let fmt = *self.format_tx.borrow();
        let (high_water, low_water) = self.emergency_watermarks(fmt);
        if trim_queue_to_low_water(&mut g, fmt.frame_bytes, high_water, low_water) {
            let remaining = g.queued_bytes;
            self.queued_bytes_atomic.store(remaining, Ordering::Relaxed);
            self.emergency_trim_gen.fetch_add(1, Ordering::Release);
            Some(remaining)
        } else {
            None
        }
    }

    /// Enqueues `chunk`, dropping the oldest queued chunks if chunk-count or
    /// total queued-byte bounds would be exceeded. Oversized singletons
    /// (`chunk.len() > max_bytes`) are trimmed to their newest frame-aligned
    /// `<= max_bytes` suffix so standing latency never exceeds the byte cap.
    ///
    /// If the ASRC PI controller is positively saturated and total queued bytes
    /// exceed `20 ms`, trims the oldest PCM down to `8 ms`.
    pub fn push(&self, mut chunk: Vec<u8>) {
        if chunk.is_empty() {
            return;
        }
        let enqueued_us = self.now_us();
        let mut g = self.inner.lock().unwrap();
        if g.closed {
            return;
        }
        let fmt = *self.format_tx.borrow();
        if chunk.len() > self.max_bytes {
            let frame_bytes = fmt.frame_bytes.max(1);
            let keep = if self.max_bytes >= frame_bytes {
                (self.max_bytes / frame_bytes) * frame_bytes
            } else {
                self.max_bytes
            };
            let raw_drop = chunk.len() - keep;
            let aligned_drop = if self.max_bytes >= frame_bytes {
                raw_drop.div_ceil(frame_bytes) * frame_bytes
            } else {
                raw_drop
            };
            let start = aligned_drop.min(chunk.len());
            chunk.drain(..start);
            g.dropped += 1;
            if chunk.is_empty() {
                return;
            }
        }
        while g.buf.len() >= self.cap
            || (!g.buf.is_empty() && g.queued_bytes.saturating_add(chunk.len()) > self.max_bytes)
        {
            if let Some((evicted, _)) = g.buf.pop_front() {
                g.queued_bytes = g.queued_bytes.saturating_sub(evicted.len());
                g.dropped += 1;
            }
        }
        g.queued_bytes = g.queued_bytes.saturating_add(chunk.len());
        g.buf.push_back((chunk, enqueued_us));
        if self.asrc_saturated.load(Ordering::Acquire) {
            let (high_water, low_water) = self.emergency_watermarks(fmt);
            if trim_queue_to_low_water(&mut g, fmt.frame_bytes, high_water, low_water) {
                self.emergency_trim_gen.fetch_add(1, Ordering::Release);
            }
        }
        self.queued_bytes_atomic
            .store(g.queued_bytes, Ordering::Relaxed);
        drop(g);
        self.notify.notify_one();
    }

    /// Pops the next queued chunk, awaiting until available or closed.
    pub async fn pop(&self) -> Option<Vec<u8>> {
        self.pop_with_pre_bytes().await.map(|(chunk, _)| chunk)
    }

    /// Pops the next queued chunk alongside the pre-pop queued byte count
    /// captured atomically under the queue lock (eliminating TOCTOU races for
    /// ASRC residual occupancy sampling).
    pub async fn pop_with_pre_bytes(&self) -> Option<(Vec<u8>, usize)> {
        loop {
            let notified = self.notify.notified();
            {
                let mut g = self.inner.lock().unwrap();
                if let Some((chunk, enqueued_us)) = g.buf.pop_front() {
                    let pre_pop_bytes = g.queued_bytes;
                    g.queued_bytes = g.queued_bytes.saturating_sub(chunk.len());
                    self.queued_bytes_atomic
                        .store(g.queued_bytes, Ordering::Relaxed);
                    let age_us = self.now_us().saturating_sub(enqueued_us);
                    self.last_queue_age_us.store(age_us, Ordering::Relaxed);
                    self.max_queue_age_us.fetch_max(age_us, Ordering::Relaxed);
                    return Some((chunk, pre_pop_bytes));
                }
                if g.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    pub fn close(&self) {
        let mut g = self.inner.lock().unwrap();
        g.closed = true;
        drop(g);
        self.notify.notify_waiters();
    }

    /// Discards any buffered PCM chunks (e.g. on `AudioOutListener.Fini` during
    /// guest reboot) without closing the queue or disturbing `pacat`'s active
    /// PulseAudio sink prime.
    pub fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        g.buf.clear();
        g.queued_bytes = 0;
        self.queued_bytes_atomic.store(0, Ordering::Relaxed);
        self.clear_gen.fetch_add(1, Ordering::Release);
        self.set_asrc_state(0.0, false);
    }

    pub fn dropped_count(&self) -> u64 {
        self.inner.lock().unwrap().dropped
    }

    /// Returns lock-free occupancy, ASRC ratio, and resets the interval peak
    /// queue-age watermark.
    pub fn take_telemetry_snapshot(&self) -> AudioQueueTelemetry {
        AudioQueueTelemetry {
            queued_bytes: self.queued_bytes_atomic.load(Ordering::Relaxed),
            last_age_us: self.last_queue_age_us.load(Ordering::Relaxed),
            max_age_us: self.max_queue_age_us.swap(0, Ordering::Relaxed),
            dropped: self.dropped_count(),
            asrc_ratio_ppm: self.asrc_ratio_ppm(),
        }
    }
}

/// Strictly non-blocking bounded byte ring buffer for `org.qemu.Display1.AudioInListener.Read`.
///
/// QEMU invokes `AudioInListener.Read(id, size)` synchronously inside its audio
/// timer (`call_read_sync` in `audio/dbusaudio.c`). `drain_up_to` NEVER blocks:
/// it immediately returns up to `max_bytes` currently queued PCM bytes (or an
/// empty `Vec` on underrun). Tracks the negotiated [`PcmFormat`] via a watch
/// channel so `run_parec_mic_source` dynamically adapts `parec --rate/--channels/--format`
/// when `hda-duplex` opens at `44100` vs `48000` Hz.
pub struct MicRingBuffer {
    cap: usize,
    inner: Mutex<MicRingState>,
    format_tx: watch::Sender<PcmFormat>,
    capture_active: AtomicBool,
}

struct MicRingState {
    buf: VecDeque<u8>,
    frame_bytes: usize,
    overrun: u64,
    underrun: u64,
}

impl MicRingBuffer {
    pub fn new(cap: usize) -> Arc<Self> {
        let aligned_cap = (cap.max(PCM_FRAME_BYTES) / PCM_FRAME_BYTES) * PCM_FRAME_BYTES;
        let (format_tx, _) = watch::channel(PcmFormat::default());
        Arc::new(Self {
            cap: aligned_cap,
            inner: Mutex::new(MicRingState {
                buf: VecDeque::with_capacity(aligned_cap),
                frame_bytes: PCM_FRAME_BYTES,
                overrun: 0,
                underrun: 0,
            }),
            format_tx,
            capture_active: AtomicBool::new(true),
        })
    }

    /// Marks whether the guest audio frontend is actively capturing microphone
    /// audio. While `false`, incoming `parec` chunks are discarded silently
    /// without incrementing `overrun`.
    pub fn set_capture_active(&self, active: bool) {
        self.capture_active.store(active, Ordering::Release);
        if !active {
            self.clear();
        }
    }

    /// Updates the negotiated capture PCM format, clearing any queued bytes
    /// from the prior format and updating the dynamic frame alignment.
    pub fn set_format(&self, fmt: PcmFormat) {
        if *self.format_tx.borrow() != fmt {
            let mut g = self.inner.lock().unwrap();
            g.buf.clear();
            g.frame_bytes = fmt.frame_bytes.max(1);
            drop(g);
            self.format_tx.send_replace(fmt);
        }
    }

    /// Subscribes to capture PCM format updates from `AudioInListener.Init`.
    pub fn subscribe_format(&self) -> watch::Receiver<PcmFormat> {
        self.format_tx.subscribe()
    }

    /// Returns the currently active capture PCM format.
    pub fn format(&self) -> PcmFormat {
        *self.format_tx.borrow()
    }

    /// Appends aligned PCM bytes, dropping the oldest bytes on overflow while
    /// preserving the active `frame_bytes` alignment.
    pub fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() || !self.capture_active.load(Ordering::Acquire) {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let fb = g.frame_bytes.max(1);
        let eff_cap = (self.cap / fb).max(1) * fb;
        if bytes.len() >= eff_cap {
            g.overrun = g.overrun.saturating_add(1);
            g.buf.clear();
            let keep_from = bytes.len() - eff_cap;
            let aligned_from = keep_from + ((fb - (keep_from % fb)) % fb);
            g.buf.extend(&bytes[aligned_from..]);
            return;
        }
        let overflow = (g.buf.len() + bytes.len()).saturating_sub(eff_cap);
        if overflow > 0 {
            g.overrun = g.overrun.saturating_add(1);
            let drop_bytes = overflow.div_ceil(fb) * fb;
            let drop_bytes = drop_bytes.min(g.buf.len());
            g.buf.drain(..drop_bytes);
        }
        g.buf.extend(bytes);
    }

    /// Immediately drains up to `max_bytes` (aligned to `frame_bytes`) from
    /// the ring buffer without blocking.
    pub fn drain_up_to(&self, max_bytes: usize) -> Vec<u8> {
        if max_bytes == 0 {
            return Vec::new();
        }
        let mut g = self.inner.lock().unwrap();
        let fb = g.frame_bytes.max(1);
        let raw_take = g.buf.len().min(max_bytes);
        let take = (raw_take / fb) * fb;
        let wanted = (max_bytes / fb) * fb;
        if take < wanted {
            g.underrun = g.underrun.saturating_add(1);
        }
        g.buf.drain(..take).collect()
    }

    pub fn overrun_count(&self) -> u64 {
        self.inner.lock().unwrap().overrun
    }

    pub fn underrun_count(&self) -> u64 {
        self.inner.lock().unwrap().underrun
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().buf.clear();
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().buf.is_empty()
    }
}

pub const AUDIO_TELEMETRY_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct AudioTelemetryState {
    playback_dropped: u64,
    mic_overrun: u64,
    mic_underrun: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct AudioTelemetryDelta {
    playback_dropped: u64,
    mic_overrun: u64,
    mic_underrun: u64,
}

fn audio_telemetry_delta(
    queue: Option<&PcmDropOldestQueue>,
    ring: Option<&MicRingBuffer>,
    previous: &mut AudioTelemetryState,
) -> Option<AudioTelemetryDelta> {
    let current = AudioTelemetryState {
        playback_dropped: queue.map_or(0, PcmDropOldestQueue::dropped_count),
        mic_overrun: ring.map_or(0, MicRingBuffer::overrun_count),
        mic_underrun: ring.map_or(0, MicRingBuffer::underrun_count),
    };
    let delta = AudioTelemetryDelta {
        playback_dropped: current
            .playback_dropped
            .saturating_sub(previous.playback_dropped),
        mic_overrun: current.mic_overrun.saturating_sub(previous.mic_overrun),
        mic_underrun: current.mic_underrun.saturating_sub(previous.mic_underrun),
    };
    *previous = current;
    let dropped_delta = delta.playback_dropped.saturating_add(delta.mic_overrun);
    (dropped_delta > 0 || delta.mic_underrun > 0).then_some(delta)
}

/// Returns `true` when an audio telemetry delta represents an actionable
/// playback drop or mic underrun that should be logged at `WARN` level.
/// Pure `mic_overrun` deltas with zero playback drops and zero mic underruns
/// occur routinely when a guest HDA capture stream sits open idle and are
/// logged at `DEBUG` instead of spamming `WARN` every 60 s.
fn should_warn_audio_drop(delta: &AudioTelemetryDelta, dropped_chunks: u64) -> bool {
    delta.playback_dropped > 0 || dropped_chunks > 0 || delta.mic_underrun > 0
}

/// Reports production audio loss, drift, and active ASRC rate-matching
/// telemetry at a bounded cadence, staying silent while idle.
pub async fn run_audio_telemetry(
    queue: Option<Arc<PcmDropOldestQueue>>,
    ring: Option<Arc<MicRingBuffer>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tick = tokio::time::interval(AUDIO_TELEMETRY_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    let mut previous = AudioTelemetryState::default();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if let Some(delta) = audio_telemetry_delta(
                    queue.as_deref(),
                    ring.as_deref(),
                    &mut previous,
                ) {
                    let snap = queue.as_deref().map(PcmDropOldestQueue::take_telemetry_snapshot);
                    let dropped_chunks = snap.map_or(0, AudioQueueTelemetry::dropped_chunks);
                    if should_warn_audio_drop(&delta, dropped_chunks) {
                        warn!(
                            playback_dropped = delta.playback_dropped,
                            dropped_chunks,
                            mic_overruns = delta.mic_overrun,
                            mic_underruns = delta.mic_underrun,
                            queued_bytes = snap.map_or(0, |s| s.queued_bytes),
                            max_queue_age_ms = snap.map_or(0.0, AudioQueueTelemetry::max_queue_age_ms),
                            asrc_ratio_ppm = snap.map_or(0.0, |s| s.asrc_ratio_ppm),
                            "audio drop/drift detected"
                        );
                    } else {
                        debug!(
                            mic_overruns = delta.mic_overrun,
                            queued_bytes = snap.map_or(0, |s| s.queued_bytes),
                            "idle mic ring buffer overruns"
                        );
                    }
                } else if let Some(snap) =
                    queue.as_deref().map(PcmDropOldestQueue::take_telemetry_snapshot)
                    && (snap.max_age_us > 0
                        || snap.queued_bytes > 0
                        || snap.asrc_ratio_ppm.abs() > 0.0)
                {
                    info!(
                        queued_bytes = snap.queued_bytes,
                        max_queue_age_ms = snap.max_queue_age_ms(),
                        asrc_ratio_ppm = snap.asrc_ratio_ppm,
                        dropped_chunks = snap.dropped_chunks(),
                        "audio asrc telemetry"
                    );
                }
            }
            _ = shutdown.wait_for(|v| *v) => return,
        }
    }
}

struct OutStreamEntry {
    aligner: FrameAligner,
    enabled: bool,
    muted: bool,
    queue: Arc<PcmDropOldestQueue>,
    is_primary: bool,
    stop_tx: Option<watch::Sender<bool>>,
    sink_task: Option<JoinHandle<()>>,
}

impl Drop for OutStreamEntry {
    fn drop(&mut self) {
        if !self.is_primary {
            self.queue.close();
            if let Some(tx) = self.stop_tx.take() {
                let _ = tx.send(true);
            }
            if let Some(task) = self.sink_task.take() {
                task.abort();
            }
        }
    }
}

/// Multi-stream playback router keyed by QEMU `AudioOutListener` stream `id`.
///
/// The first active stream reuses the eagerly-primed primary `PcmDropOldestQueue`
/// (preserving 4 ms startup priming + ASRC + telemetry); any additional
/// simultaneous guest playback streams (up to [`MAX_AUDIO_STREAMS`]) each get
/// their own bounded `PcmDropOldestQueue` and dedicated `pacat` output task so
/// PulseAudio's `sq_audio` sink mixes every stream cleanly.
struct AudioOutStreams {
    primary_queue: Arc<PcmDropOldestQueue>,
    primary_id: Option<u64>,
    open: HashMap<u64, OutStreamEntry>,
    spawn_secondary_sinks: bool,
    tuning: PulseAudioTuning,
}

impl AudioOutStreams {
    fn new(
        primary_queue: Arc<PcmDropOldestQueue>,
        spawn_secondary_sinks: bool,
        tuning: PulseAudioTuning,
    ) -> Self {
        Self {
            primary_queue,
            primary_id: None,
            open: HashMap::new(),
            spawn_secondary_sinks,
            tuning,
        }
    }

    fn init(&mut self, id: u64, fmt: Option<PcmFormat>) -> Result<(), String> {
        if !self.open.contains_key(&id) {
            if self.open.len() >= MAX_AUDIO_STREAMS {
                return Err(format!("{MAX_AUDIO_STREAMS} playback streams already open"));
            }
            let (queue, is_primary, stop_tx, sink_task) = if self.primary_id.is_none() {
                self.primary_id = Some(id);
                (Arc::clone(&self.primary_queue), true, None, None)
            } else {
                let q = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
                if let Some(f) = fmt {
                    q.set_format(f);
                }
                let (stop_tx, sink_task) = if self.spawn_secondary_sinks {
                    let (tx, rx) = watch::channel(false);
                    let q_run = Arc::clone(&q);
                    let tuning = self.tuning;
                    let handle = tokio::spawn(async move {
                        run_pacat_sink_with_tuning(q_run, tuning, rx).await;
                    });
                    (Some(tx), Some(handle))
                } else {
                    (None, None)
                };
                (q, false, stop_tx, sink_task)
            };
            self.open.insert(
                id,
                OutStreamEntry {
                    aligner: FrameAligner::default(),
                    enabled: true,
                    muted: false,
                    queue,
                    is_primary,
                    stop_tx,
                    sink_task,
                },
            );
        }
        if let Some(entry) = self.open.get_mut(&id) {
            entry.enabled = true;
            entry.muted = false;
            if let Some(f) = fmt {
                entry.aligner.set_frame_bytes(f.frame_bytes);
                entry.queue.set_format(f);
            } else {
                entry.aligner.clear();
                entry.queue.clear();
            }
        }
        Ok(())
    }

    fn write(&mut self, id: u64, pcm: Vec<u8>) {
        if !self.open.contains_key(&id) && self.open.is_empty() {
            let _ = self.init(id, None);
        }
        let Some(entry) = self.open.get_mut(&id).filter(|e| e.enabled && !e.muted) else {
            return;
        };
        if let Some(chunk) = entry.aligner.push_owned(pcm) {
            entry.queue.push(chunk);
        }
    }

    fn set_enabled(&mut self, id: u64, enabled: bool) {
        if let Some(entry) = self.open.get_mut(&id) {
            entry.enabled = enabled;
            if !enabled {
                entry.queue.clear();
            }
        }
    }

    fn set_volume(&mut self, id: u64, mute: bool) {
        if let Some(entry) = self.open.get_mut(&id) {
            entry.muted = mute;
            if mute {
                entry.queue.clear();
            }
        }
    }

    fn fini(&mut self, id: u64) {
        if let Some(entry) = self.open.remove(&id)
            && entry.is_primary
        {
            entry.queue.clear();
            if self.primary_id == Some(id) {
                self.primary_id = None;
            }
        }
        // Dropping a non-primary `OutStreamEntry` closes its queue & stops its pacat task.
    }
}

struct InStreamEntry {
    format: PcmFormat,
    enabled: bool,
    muted: bool,
}

/// Multi-stream capture router keyed by QEMU `AudioInListener` stream `id`.
///
/// Hands the shared [`MicRingBuffer`] to the most recently enabled recording
/// stream, returning aligned silence (`PcmFormat::silence`) to other enabled
/// or muted streams so QEMU's audio device timer never stalls.
struct AudioInStreams {
    ring: Arc<MicRingBuffer>,
    open: HashMap<u64, InStreamEntry>,
    recording: Option<u64>,
}

impl AudioInStreams {
    fn new(ring: Arc<MicRingBuffer>) -> Self {
        Self {
            ring,
            open: HashMap::new(),
            recording: None,
        }
    }

    fn hand_over(&mut self, preferred_id: u64) {
        let records = |id: &u64| self.open.get(id).is_some_and(|s| s.enabled);
        self.recording = Some(preferred_id)
            .filter(records)
            .or_else(|| self.open.keys().copied().find(records));
        self.ring.set_capture_active(self.recording.is_some());
        if let Some(stream) = self.recording.and_then(|id| self.open.get(&id)) {
            self.ring.set_format(stream.format);
        }
    }

    fn init(&mut self, id: u64, fmt: PcmFormat) -> Result<(), String> {
        if self.open.len() >= MAX_AUDIO_STREAMS && !self.open.contains_key(&id) {
            return Err(format!("{MAX_AUDIO_STREAMS} capture streams already open"));
        }
        self.open.insert(
            id,
            InStreamEntry {
                format: fmt,
                enabled: true,
                muted: false,
            },
        );
        let holder = self.recording.unwrap_or(id);
        self.hand_over(holder);
        Ok(())
    }

    fn set_enabled(&mut self, id: u64, enabled: bool) {
        if !self.open.contains_key(&id) && self.open.is_empty() {
            let _ = self.init(id, PcmFormat::default());
        }
        let Some(entry) = self.open.get_mut(&id) else {
            return;
        };
        entry.enabled = enabled;
        if enabled || self.recording == Some(id) {
            self.hand_over(id);
        }
    }

    fn set_volume(&mut self, id: u64, mute: bool) {
        if let Some(entry) = self.open.get_mut(&id) {
            entry.muted = mute;
        }
    }

    fn fini(&mut self, id: u64) {
        self.open.remove(&id);
        if self.recording == Some(id) {
            self.hand_over(id);
        }
    }

    fn read(&mut self, id: u64, req_size: usize) -> Vec<u8> {
        if self.open.is_empty() {
            // Preserve compatibility with callers that issue Read before Init.
            return self.ring.drain_up_to(req_size);
        }
        let Some(entry) = self.open.get(&id).filter(|s| s.enabled) else {
            return Vec::new();
        };
        if self.recording != Some(id) || entry.muted {
            return entry.format.silence(req_size);
        }
        self.ring.drain_up_to(req_size)
    }
}

/// Registers an `org.qemu.Display1.AudioOutListener` over the active QEMU D-Bus
/// client connection and spawns its reader task feeding `queue` (plus dedicated
/// `pacat` streams for any simultaneous secondary guest playback streams).
///
/// `auth_timeout` bounds how long we wait for QEMU to open and authenticate the
/// handed-over audio listener socket (use a short probe timeout like 500 ms in
/// `QemuAudioMode::Auto` so VMs without `-audiodev dbus` fail fast).
pub async fn try_register_dbus_audio(
    client: Arc<AsyncMutex<DBusWriter>>,
    keyring_dir: String,
    queue: Arc<PcmDropOldestQueue>,
    auth_timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<JoinHandle<()>, String> {
    let (our_audio, qemu_audio) = unix_socketpair_handover()?;
    {
        let mut c = client.lock().await;
        c.call(
            DBUS_AUDIO_OBJ,
            DBUS_AUDIO_IFACE,
            "RegisterOutListener",
            "h",
            &[DBusVal::UnixFd(0)],
            Some(qemu_audio.as_fd()),
        )
        .await?;
    }

    // Keep `qemu_audio` alive until the peer completes the SASL handshake
    // (proving it has already called `recvmsg`), then close our local copy
    // immediately so EOF propagates cleanly on peer disconnect.
    let mut listener = DBusConn::connect_with_timeouts(
        our_audio,
        false,
        &keyring_dir,
        auth_timeout,
        crate::dbus::wire::DEFAULT_KEYRING_WAIT.min(auth_timeout),
        crate::dbus::wire::DEFAULT_KEYRING_POLL,
    )
    .await?;
    drop(qemu_audio);
    info!("audio feeder: connected (org.qemu.Display1.Audio)");

    struct DbusAudioActiveGuard {
        queue: Arc<PcmDropOldestQueue>,
    }

    impl Drop for DbusAudioActiveGuard {
        fn drop(&mut self) {
            self.queue.set_dbus_active(false);
        }
    }

    queue.set_dbus_active(true);
    let handle = tokio::spawn(async move {
        let _active_guard = DbusAudioActiveGuard {
            queue: Arc::clone(&queue),
        };
        let mut streams = AudioOutStreams::new(queue, true, PulseAudioTuning::default());
        loop {
            tokio::select! {
                msg_res = listener.read_message() => {
                    match msg_res {
                        Ok(mut msg) => {
                            if msg.msg_type != DBUS_TYPE_METHOD_CALL {
                                continue;
                            }
                            match msg.member.as_str() {
                                "GetAll" => {
                                    if listener
                                        .reply_method_return(
                                            msg.serial,
                                            "a{sv}",
                                            &encode_get_all_interfaces_reply(&[]),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                "Write" => {
                                    // Write(id: t [8 bytes], data: ay [u32 len + bytes])
                                    if let Some((id, pcm)) = take_write_pcm(&mut msg) {
                                        streams.write(id, pcm);
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "Init" => {
                                    let id = parse_audio_stream_id(&msg.body).unwrap_or(0);
                                    let fmt = parse_audio_init_format(&msg.body);
                                    if let Some(f) = fmt {
                                        info!(
                                            id,
                                            rate = f.rate,
                                            channels = f.channels,
                                            format = f.pacat_format,
                                            frame_bytes = f.frame_bytes,
                                            "dbus audio out Init"
                                        );
                                    } else {
                                        debug!(
                                            id,
                                            body_len = msg.body.len(),
                                            "dbus audio out Init (using default 48kHz s16le)"
                                        );
                                    }
                                    if let Err(err) = streams.init(id, fmt) {
                                        warn!(id, err = %err, "dbus audio out Init rejected");
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "SetEnabled" => {
                                    if let Some(id) = parse_audio_stream_id(&msg.body)
                                        && msg.body.len() >= 12
                                    {
                                        let enabled = u32::from_le_bytes(
                                            msg.body[8..12].try_into().unwrap(),
                                        ) != 0;
                                        streams.set_enabled(id, enabled);
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "SetVolume" => {
                                    if let Some(id) = parse_audio_stream_id(&msg.body)
                                        && msg.body.len() >= 12
                                    {
                                        let mute = u32::from_le_bytes(
                                            msg.body[8..12].try_into().unwrap(),
                                        ) != 0;
                                        streams.set_volume(id, mute);
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "Fini" => {
                                    if let Some(id) = parse_audio_stream_id(&msg.body) {
                                        debug!(id, "dbus audio out Fini");
                                        streams.fini(id);
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                _ => {
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            debug!(err = %err, "dbus audio listener closed");
                            return;
                        }
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
        }
    });

    Ok(handle)
}

/// Registers an `org.qemu.Display1.AudioInListener` over the active QEMU D-Bus
/// client connection and spawns its non-blocking `Read(id, size) -> ay` server.
pub async fn try_register_dbus_audio_in(
    client: Arc<AsyncMutex<DBusWriter>>,
    keyring_dir: String,
    ring: Arc<MicRingBuffer>,
    auth_timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<JoinHandle<()>, String> {
    let (our_audio_in, qemu_audio_in) = unix_socketpair_handover()?;
    {
        let mut c = client.lock().await;
        c.call(
            DBUS_AUDIO_OBJ,
            DBUS_AUDIO_IFACE,
            "RegisterInListener",
            "h",
            &[DBusVal::UnixFd(0)],
            Some(qemu_audio_in.as_fd()),
        )
        .await?;
    }

    let mut listener = DBusConn::connect_with_timeouts(
        our_audio_in,
        false,
        &keyring_dir,
        auth_timeout,
        crate::dbus::wire::DEFAULT_KEYRING_WAIT.min(auth_timeout),
        crate::dbus::wire::DEFAULT_KEYRING_POLL,
    )
    .await?;
    drop(qemu_audio_in);
    info!("mic feeder: connected (org.qemu.Display1.AudioInListener)");

    let handle = tokio::spawn(async move {
        let mut streams = AudioInStreams::new(ring);
        loop {
            tokio::select! {
                msg_res = listener.read_message() => {
                    match msg_res {
                        Ok(msg) => {
                            if msg.msg_type != DBUS_TYPE_METHOD_CALL {
                                continue;
                            }
                            match msg.member.as_str() {
                                "GetAll" => {
                                    if listener
                                        .reply_method_return(
                                            msg.serial,
                                            "a{sv}",
                                            &encode_get_all_interfaces_reply(&[]),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                "Read" => {
                                    // Read(id: t [0..8], size: t [8..16]) -> (data: ay)
                                    // MUST NEVER BLOCK (QEMU calls call_read_sync on its audio timer).
                                    let id = parse_audio_stream_id(&msg.body).unwrap_or(0);
                                    let req_size = if msg.body.len() >= 16 {
                                        u64::from_le_bytes(msg.body[8..16].try_into().unwrap())
                                            .min(65_536) as usize
                                    } else {
                                        0
                                    };
                                    let pcm = streams.read(id, req_size);
                                    let mut reply_body = Vec::with_capacity(4 + pcm.len());
                                    enc_byte_array(&mut reply_body, &pcm, 0);
                                    if listener
                                        .reply_method_return(msg.serial, "ay", &reply_body)
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                "SetEnabled" => {
                                    if let Some(id) = parse_audio_stream_id(&msg.body)
                                        && msg.body.len() >= 12
                                    {
                                        let enabled = u32::from_le_bytes(
                                            msg.body[8..12].try_into().unwrap(),
                                        ) != 0;
                                        streams.set_enabled(id, enabled);
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "Init" => {
                                    let id = parse_audio_stream_id(&msg.body).unwrap_or(0);
                                    let fmt = parse_audio_init_format(&msg.body)
                                        .unwrap_or_default();
                                    info!(
                                        id,
                                        rate = fmt.rate,
                                        channels = fmt.channels,
                                        format = fmt.pacat_format,
                                        frame_bytes = fmt.frame_bytes,
                                        "dbus audio in Init"
                                    );
                                    if let Err(err) = streams.init(id, fmt) {
                                        warn!(id, err = %err, "dbus audio in Init rejected");
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "SetVolume" => {
                                    if let Some(id) = parse_audio_stream_id(&msg.body)
                                        && msg.body.len() >= 12
                                    {
                                        let mute = u32::from_le_bytes(
                                            msg.body[8..12].try_into().unwrap(),
                                        ) != 0;
                                        streams.set_volume(id, mute);
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "Fini" => {
                                    if let Some(id) = parse_audio_stream_id(&msg.body) {
                                        streams.fini(id);
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                _ => {
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            debug!(err = %err, "dbus audio-in listener closed");
                            return;
                        }
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
        }
    });

    Ok(handle)
}

/// Target PulseAudio stream latency in milliseconds (`--latency-msec`).
///
/// Paired with `PULSE_PROCESS_TIME_MSEC = 2`, this tightens D-Bus audio
/// standing latency to 4 ms (server `tlength = 4.5 ms`, `block_usec = 0.5 ms`)
/// while keeping `PcmDropOldestQueue` glitch-free.
pub const PULSE_LATENCY_MSEC: u32 = 4;
/// PulseAudio request/fragment period in milliseconds (`--process-time-msec`).
pub const PULSE_PROCESS_TIME_MSEC: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PulseAudioTuning {
    pub latency_msec: u32,
    pub process_time_msec: u32,
}

impl Default for PulseAudioTuning {
    fn default() -> Self {
        Self {
            latency_msec: PULSE_LATENCY_MSEC,
            process_time_msec: PULSE_PROCESS_TIME_MSEC,
        }
    }
}
/// One 10 ms stereo `s16le` 48 kHz silence prime (480 frames * 4 bytes = 1,920 bytes)
/// written once after spawning `pacat` so `sq_audio` transitions `IDLE -> RUNNING`
/// immediately at startup and drains `module-null-sink`'s initial 2 s virtual clock
/// before any viewer connects.
pub const PULSE_PRIME_SILENCE_BYTES: usize = (PCM_SAMPLE_RATE as usize / 100) * PCM_FRAME_BYTES;

/// Builds the `parec` argv capturing raw PCM in `fmt` from
/// `SelkiesVirtualMic` for `org.qemu.Display1.AudioInListener`.
pub fn parec_mic_args_for_format_with_tuning(
    fmt: PcmFormat,
    tuning: PulseAudioTuning,
) -> Vec<String> {
    vec![
        "--raw".to_string(),
        format!("--format={}", fmt.pacat_format),
        format!("--rate={}", fmt.rate),
        format!("--channels={}", fmt.channels),
        format!("--device={VIRTUAL_MIC_SOURCE}"),
        format!("--latency-msec={}", tuning.latency_msec),
        format!("--process-time-msec={}", tuning.process_time_msec),
        "--client-name=sq-mic".to_string(),
        "--stream-name=browser-mic".to_string(),
    ]
}

pub fn parec_mic_args_for_format(fmt: PcmFormat) -> Vec<String> {
    parec_mic_args_for_format_with_tuning(fmt, PulseAudioTuning::default())
}

/// Builds the `parec` argv capturing default 48 kHz `s16le` stereo PCM from
/// `SelkiesVirtualMic` for `org.qemu.Display1.AudioInListener`.
pub fn parec_mic_args() -> Vec<String> {
    parec_mic_args_for_format(PcmFormat::default())
}

/// Captures microphone PCM from PulseAudio's `SelkiesVirtualMic` into `ring`
/// for QEMU `AudioInListener.Read`, automatically respawning `parec` whenever
/// `AudioInListener.Init` negotiates a new sample rate, channel count, or sample format.
pub async fn run_parec_mic_source(ring: Arc<MicRingBuffer>, shutdown: watch::Receiver<bool>) {
    run_parec_mic_source_with_tuning(ring, PulseAudioTuning::default(), shutdown).await;
}

pub async fn run_parec_mic_source_with_tuning(
    ring: Arc<MicRingBuffer>,
    tuning: PulseAudioTuning,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut buf = vec![0u8; 4096];
    let mut format_rx = ring.subscribe_format();

    while !*shutdown.borrow() {
        if !Path::new(PULSE_SOCK).exists() {
            tokio::select! {
                _ = sleep(Duration::from_millis(500)) => {}
                _ = shutdown.changed() => return,
            }
            continue;
        }

        let fmt = *format_rx.borrow_and_update();
        let mut child = match Command::new("parec")
            .args(parec_mic_args_for_format_with_tuning(fmt, tuning))
            .env("PULSE_SERVER", format!("unix:{PULSE_SOCK}"))
            .env("MALLOC_ARENA_MAX", "2")
            .env("MALLOC_TRIM_THRESHOLD_", "131072")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(err) => {
                warn!(err = %err, "parec spawn failed — retrying");
                tokio::select! {
                    _ = sleep(Duration::from_secs(2)) => {}
                    _ = shutdown.changed() => return,
                }
                continue;
            }
        };

        let Some(mut stdout) = child.stdout.take() else {
            continue;
        };

        let mut aligner = FrameAligner::default();
        aligner.set_frame_bytes(fmt.frame_bytes);
        let mut respawn_immediately = false;
        loop {
            tokio::select! {
                res = stdout.read(&mut buf) => {
                    match res {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Some(aligned) = aligner.push(&buf[..n]) {
                                ring.push(&aligned);
                            }
                        }
                        Err(err) => {
                            warn!(err = %err, "parec read error — restarting");
                            break;
                        }
                    }
                }
                Ok(()) = format_rx.changed() => {
                    let next_fmt = *format_rx.borrow();
                    if next_fmt != fmt {
                        info!(
                            rate = next_fmt.rate,
                            channels = next_fmt.channels,
                            format = next_fmt.pacat_format,
                            "parec respawning for negotiated guest mic format"
                        );
                        respawn_immediately = true;
                        break;
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        let _ = child.kill().await;
                        return;
                    }
                }
            }
        }

        let _ = child.kill().await;
        let _ = child.wait().await;
        if !respawn_immediately {
            tokio::select! {
                _ = sleep(Duration::from_secs(1)) => {}
                _ = shutdown.changed() => return,
            }
        }
    }
}

/// Reads raw 48 kHz `s16le` stereo PCM from `audio_socket` (e.g.
/// `/run/shm/audio.sock`) into `queue`, reconnecting with exponential backoff.
pub async fn run_socket_audio_feeder(
    audio_socket: String,
    queue: Arc<PcmDropOldestQueue>,
    shutdown: watch::Receiver<bool>,
) {
    run_socket_audio_feeder_gated(audio_socket, queue, false, shutdown).await;
}

/// Like [`run_socket_audio_feeder`], optionally gating off the socket feeder
/// whenever QEMU D-Bus audio (`org.qemu.Display1.Audio`) is active on `queue`
/// (`QemuAudioMode::Auto` dual-feeder protection).
pub async fn run_socket_audio_feeder_gated(
    audio_socket: String,
    queue: Arc<PcmDropOldestQueue>,
    gate_on_dbus: bool,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_secs(1);
    let mut connected = false;
    let mut buf = vec![0u8; 16 * 1024];
    let mut dbus_active_rx = queue.subscribe_dbus_active();

    while !*shutdown.borrow() {
        if gate_on_dbus && *dbus_active_rx.borrow_and_update() {
            connected = false;
            backoff = Duration::from_secs(1);
            tokio::select! {
                res = dbus_active_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
            continue;
        }

        let stream = match UnixStream::connect(&audio_socket).await {
            Ok(s) => s,
            Err(err) => {
                if connected || backoff == Duration::from_secs(1) {
                    info!(
                        socket = %audio_socket,
                        err = %err,
                        "audio feeder: socket not available — retrying"
                    );
                }
                connected = false;
                tokio::select! {
                    _ = sleep(backoff) => {}
                    res = dbus_active_rx.changed(), if gate_on_dbus => {
                        if res.is_err() {
                            return;
                        }
                    }
                    _ = shutdown.changed() => return,
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };

        if gate_on_dbus && *dbus_active_rx.borrow_and_update() {
            drop(stream);
            continue;
        }

        backoff = Duration::from_secs(1);
        if !connected {
            info!(socket = %audio_socket, "audio feeder: connected");
            connected = true;
        }

        let mut stream = stream;
        let mut aligner = FrameAligner::default();
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
                res = dbus_active_rx.changed(), if gate_on_dbus => {
                    if res.is_err() {
                        return;
                    }
                    if *dbus_active_rx.borrow() {
                        info!(
                            socket = %audio_socket,
                            "audio feeder: D-Bus audio active — suspending socket feeder"
                        );
                        connected = false;
                        break;
                    }
                }
                res = stream.read(&mut buf) => {
                    match res {
                        Ok(0) => {
                            warn!(socket = %audio_socket, "audio feeder: stream ended — reconnecting");
                            break;
                        }
                        Ok(n) => {
                            if gate_on_dbus && queue.is_dbus_active() {
                                connected = false;
                                break;
                            }
                            if let Some(chunk) = aligner.push(&buf[..n]) {
                                queue.push(chunk);
                            }
                        }
                        Err(err) => {
                            warn!(socket = %audio_socket, err = %err, "audio feeder: read error — reconnecting");
                            break;
                        }
                    }
                }
            }
        }

        if gate_on_dbus && queue.is_dbus_active() {
            continue;
        }

        tokio::select! {
            _ = sleep(Duration::from_secs(1)) => {}
            _ = shutdown.changed() => return,
        }
    }
}

/// Builds the exact `pacat` argv for raw playback into `sq_audio` using `fmt`.
pub fn pacat_args_for_format_with_tuning(fmt: PcmFormat, tuning: PulseAudioTuning) -> Vec<String> {
    vec![
        "--playback".to_string(),
        "--raw".to_string(),
        format!("--format={}", fmt.pacat_format),
        format!("--rate={}", fmt.rate),
        format!("--channels={}", fmt.channels),
        format!("--device={PULSE_SINK_NAME}"),
        format!("--latency-msec={}", tuning.latency_msec),
        format!("--process-time-msec={}", tuning.process_time_msec),
        "--client-name=sq-audio".to_string(),
        "--stream-name=guest".to_string(),
    ]
}

pub fn pacat_args_for_format(fmt: PcmFormat) -> Vec<String> {
    pacat_args_for_format_with_tuning(fmt, PulseAudioTuning::default())
}

/// Builds the exact `pacat` argv for default 48 kHz `s16le` stereo playback into `sq_audio`.
pub fn pacat_args() -> Vec<String> {
    pacat_args_for_format(PcmFormat::default())
}

/// Shrinks a Linux pipe FD's kernel buffer to `size_bytes` via `F_SETPIPE_SZ`
/// so bursty audio producers cannot accumulate ~341 ms of standing latency
/// inside the default 64 KiB pipe before `pacat` drains it.
///
/// Returns the resulting pipe capacity on Linux, or `Err` if unsupported or
/// denied (e.g. non-pipe FD or `EPERM`). On non-Linux targets, returns
/// `Ok(size_bytes)` as a no-op.
pub fn shrink_pipe_buffer<Fd: AsFd>(fd: &Fd, size_bytes: usize) -> std::io::Result<usize> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // Linux ABI constant `F_LINUX_SPECIFIC_BASE (1024) + 7` on all architectures.
        const F_SETPIPE_SZ: core::ffi::c_int = 1031;
        unsafe extern "C" {
            fn fcntl(fd: core::ffi::c_int, cmd: core::ffi::c_int, ...) -> core::ffi::c_int;
        }
        let raw_fd = fd.as_fd().as_raw_fd();
        let target = core::ffi::c_int::try_from(size_bytes).unwrap_or(core::ffi::c_int::MAX);
        // SAFETY: `raw_fd` is an open descriptor borrowed from `fd`, and
        // `F_SETPIPE_SZ` takes a single `c_int` argument with no pointer aliasing.
        let rc = unsafe { fcntl(raw_fd, F_SETPIPE_SZ, target) };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(rc as usize)
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = fd;
        Ok(size_bytes)
    }
}

/// Drains aligned PCM chunks from `queue` into `pacat` connected to PulseAudio's
/// `sq_audio` null-sink, respawning `pacat` cleanly on transient exit or when
/// `AudioOutListener.Init` negotiates a new sample rate / channel format.
///
async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

/// Writes `buf` to a child pipe, cancelling immediately if `shutdown` fires
/// while the downstream sound server is stalled with a full pipe buffer.
async fn write_pipe_or_shutdown<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    buf: &[u8],
    shutdown: &mut watch::Receiver<bool>,
) -> Option<std::io::Result<()>> {
    tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown) => None,
        res = writer.write_all(buf) => Some(res),
    }
}

/// Spawns `pacat` eagerly as soon as `PULSE_SOCK` is ready and writes a 10 ms
/// zero-PCM prime so PulseAudio's `module-null-sink` transitions `IDLE -> RUNNING`
/// immediately at startup, draining its 2-second idle virtual-clock lookahead and
/// keeping `sq_audio` pinned to `configured 4 ms` (`0%` idle `pacat` CPU, silence
/// gate closed on zeros).
pub async fn run_pacat_sink(queue: Arc<PcmDropOldestQueue>, shutdown: watch::Receiver<bool>) {
    run_pacat_sink_with_tuning(queue, PulseAudioTuning::default(), shutdown).await;
}

/// Reads up to 4 KiB from a failed `pacat` child's piped stderr and returns
/// its last non-empty trimmed line (diagnosing why guest sound is not played).
async fn read_last_stderr_line(stderr: Option<tokio::process::ChildStderr>) -> Option<String> {
    use tokio::io::AsyncReadExt as _;
    let err = stderr?;
    let mut buf = Vec::with_capacity(256);
    let _ = tokio::time::timeout(
        Duration::from_millis(100),
        err.take(4096).read_to_end(&mut buf),
    )
    .await;
    String::from_utf8_lossy(&buf)
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// Minimum interval between consecutive `pacat` respawns (including guest
/// audio format switches) so a malicious guest toggling format at high rate
/// cannot trigger a fork/exec storm.
pub const PACAT_MIN_RESPAWN_INTERVAL: Duration = Duration::from_millis(250);

pub async fn run_pacat_sink_with_tuning(
    queue: Arc<PcmDropOldestQueue>,
    tuning: PulseAudioTuning,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut format_rx = queue.subscribe_format();
    let mut last_spawn: Option<Instant> = None;

    while !*shutdown.borrow() {
        // Wait until PulseAudio Unix socket exists before spawning pacat.
        if !Path::new(PULSE_SOCK).exists() {
            tokio::select! {
                _ = sleep(Duration::from_millis(200)) => {}
                _ = shutdown.changed() => return,
            }
            continue;
        }

        if let Some(prev) = last_spawn {
            let elapsed = prev.elapsed();
            if elapsed < PACAT_MIN_RESPAWN_INTERVAL {
                let wait = PACAT_MIN_RESPAWN_INTERVAL - elapsed;
                tokio::select! {
                    _ = sleep(wait) => {}
                    _ = shutdown.changed() => return,
                }
                if *shutdown.borrow() {
                    return;
                }
            }
        }
        last_spawn = Some(Instant::now());

        let fmt = *format_rx.borrow_and_update();
        let prime_silence = vec![0u8; fmt.prime_silence_bytes()];

        let mut child = match Command::new("pacat")
            .args(pacat_args_for_format_with_tuning(fmt, tuning))
            .env("PULSE_SERVER", format!("unix:{PULSE_SOCK}"))
            .env("MALLOC_ARENA_MAX", "2")
            .env("MALLOC_TRIM_THRESHOLD_", "131072")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(err) => {
                warn!(err = %err, "pacat spawn failed — retrying");
                tokio::select! {
                    _ = sleep(Duration::from_secs(2)) => {}
                    _ = shutdown.changed() => return,
                }
                continue;
            }
        };

        let Some(mut stdin) = child.stdin.take() else {
            continue;
        };

        match shrink_pipe_buffer(&stdin, PACAT_PIPE_BYTES) {
            Ok(actual) => debug!(bytes = actual, "shrunk pacat stdin pipe buffer"),
            Err(err) => debug!(err = %err, "pacat stdin F_SETPIPE_SZ skipped"),
        }

        // Prime sq_audio immediately with 10 ms of silence so module-null-sink
        // leaves IDLE (2,000 ms virtual lookahead) and locks to 4 ms latency.
        match write_pipe_or_shutdown(&mut stdin, &prime_silence, &mut shutdown).await {
            None => {
                drop(stdin);
                let _ = child.kill().await;
                let _ = child.wait().await;
                return;
            }
            Some(Err(err)) => {
                drop(stdin);
                let _ = child.kill().await;
                let _ = child.wait().await;
                let why = read_last_stderr_line(child.stderr.take())
                    .await
                    .unwrap_or_default();
                warn!(err = %err, stderr = %why, "pacat prime write failed — retrying");
                tokio::select! {
                    _ = sleep(Duration::from_millis(500)) => {}
                    _ = wait_for_shutdown(&mut shutdown) => return,
                }
                continue;
            }
            Some(Ok(())) => {}
        }

        let mut rate_matcher = AudioRateMatcher::new(fmt);
        let mut resample_scratch = Vec::with_capacity(PACAT_PIPE_BYTES);
        let mut last_clear_gen = queue.clear_generation();
        let mut last_trim_gen = queue.emergency_trim_generation();
        let mut last_chunk_at: Option<Instant> = None;
        let idle_reset_gap = Duration::from_millis(ASRC_IDLE_RESET_MS as u64);
        queue.set_asrc_state(0.0, false);

        let mut respawn_immediately = false;
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        let _ = stdin.shutdown().await;
                        let _ = child.kill().await;
                        return;
                    }
                }
                Ok(()) = format_rx.changed() => {
                    let next_fmt = *format_rx.borrow();
                    if next_fmt != fmt {
                        info!(
                            rate = next_fmt.rate,
                            channels = next_fmt.channels,
                            format = next_fmt.pacat_format,
                            "pacat respawning for negotiated guest audio format"
                        );
                        respawn_immediately = true;
                        break;
                    }
                }
                status = child.wait() => {
                    let why = read_last_stderr_line(child.stderr.take())
                        .await
                        .unwrap_or_default();
                    warn!(result = ?status, stderr = %why, "pacat exited unexpectedly — restarting");
                    break;
                }
                maybe = queue.pop_with_pre_bytes() => {
                    match maybe {
                        Some((chunk, pre_pop_bytes)) => {
                            let now = Instant::now();
                            let clear_gen = queue.clear_generation();
                            if clear_gen != last_clear_gen {
                                last_clear_gen = clear_gen;
                                last_trim_gen = queue.emergency_trim_generation();
                                rate_matcher.reset(fmt);
                                queue.set_asrc_state(0.0, false);
                            } else if last_chunk_at
                                .is_some_and(|prev| now.saturating_duration_since(prev) >= idle_reset_gap)
                            {
                                rate_matcher.note_idle_reset();
                                queue.set_asrc_state(0.0, false);
                            }
                            last_chunk_at = Some(now);

                            let trim_gen = queue.emergency_trim_generation();
                            if trim_gen != last_trim_gen {
                                last_trim_gen = trim_gen;
                                rate_matcher.note_emergency_trim(queue.queued_bytes());
                            }
                            let resampled = rate_matcher.process_chunk_pre_pop_into(
                                &chunk,
                                pre_pop_bytes,
                                &mut resample_scratch,
                            );
                            queue.set_asrc_state(
                                rate_matcher.ratio_ppm(),
                                rate_matcher.is_saturated(),
                            );
                            if rate_matcher.is_saturated()
                                && let Some(post_trim_bytes) = queue.maybe_emergency_trim()
                            {
                                last_trim_gen = queue.emergency_trim_generation();
                                rate_matcher.note_emergency_trim(post_trim_bytes);
                                queue.set_asrc_state(
                                    rate_matcher.ratio_ppm(),
                                    rate_matcher.is_saturated(),
                                );
                            }
                            if !resampled.is_empty() {
                                match write_pipe_or_shutdown(&mut stdin, resampled, &mut shutdown)
                                    .await
                                {
                                    None => {
                                        drop(stdin);
                                        let _ = child.kill().await;
                                        let _ = child.wait().await;
                                        return;
                                    }
                                    Some(Err(err)) => {
                                        let why = read_last_stderr_line(child.stderr.take())
                                            .await
                                            .unwrap_or_default();
                                        warn!(err = %err, stderr = %why, "pacat write failed — restarting");
                                        break;
                                    }
                                    Some(Ok(())) => {}
                                }
                            }
                        }
                        None => {
                            let _ = stdin.shutdown().await;
                            let _ = child.kill().await;
                            return;
                        }
                    }
                }
            }
        }

        drop(stdin);
        let _ = child.kill().await;
        let _ = child.wait().await;
        if !respawn_immediately {
            tokio::select! {
                _ = sleep(Duration::from_millis(500)) => {}
                _ = shutdown.changed() => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_aligner_enforces_4_byte_stereo_s16le_boundaries() {
        let mut aligner = FrameAligner::default();
        assert_eq!(aligner.push(&[1, 2, 3]), None);
        assert_eq!(aligner.push(&[4, 5, 6]), Some(vec![1, 2, 3, 4]));
        assert_eq!(aligner.push(&[7, 8, 9, 10]), Some(vec![5, 6, 7, 8]));
        assert_eq!(aligner.push(&[11, 12]), Some(vec![9, 10, 11, 12]));
    }

    #[test]
    fn frame_aligner_fast_paths_avoid_extra_copies_and_preserve_alignment() {
        // Owned, already-aligned chunk with no carry: returned as-is (same allocation).
        let mut a = FrameAligner::default();
        let chunk = vec![1u8; 1920];
        let ptr = chunk.as_ptr();
        let out = a.push_owned(chunk).unwrap();
        assert_eq!(out.len(), 1920);
        assert_eq!(out.as_ptr(), ptr);

        // Misaligned owned chunk: whole frames emitted in place, tail carried.
        let out = a.push_owned(vec![1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(out, vec![1, 2, 3, 4]);
        // Carry present: falls back to the combining path.
        assert_eq!(a.push_owned(vec![7, 8, 9, 10]), Some(vec![5, 6, 7, 8]));
        assert_eq!(a.push_owned(vec![11, 12]), Some(vec![9, 10, 11, 12]));
        assert_eq!(a.push_owned(vec![1]), None);
        assert_eq!(a.push(&[2, 3, 4, 5]), Some(vec![1, 2, 3, 4]));

        // Slice fast path keeps exact parity with the combining path.
        let mut fast = FrameAligner::default();
        let mut reference = Vec::new();
        let mut emitted = Vec::new();
        for n in [4usize, 7, 1, 8, 3, 2, 16, 5] {
            let data: Vec<u8> = (0..n as u8).collect();
            reference.extend_from_slice(&data);
            if let Some(c) = fast.push(&data) {
                assert_eq!(c.len() % PCM_FRAME_BYTES, 0);
                emitted.extend(c);
            }
        }
        let whole = (reference.len() / PCM_FRAME_BYTES) * PCM_FRAME_BYTES;
        assert_eq!(emitted, reference[..whole]);

        // `Write(t, ay)` payload extraction reuses the message body allocation.
        let mut body = vec![0u8; 8];
        body.extend_from_slice(&4u32.to_le_bytes());
        body.extend_from_slice(&[9, 8, 7, 6, 0xEE]);
        let ptr = body.as_ptr();
        let mut msg = DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 1,
            reply_serial: 0,
            unix_fds: 0,
            path: "".into(),
            iface: "".into(),
            member: "Write".into(),
            error_name: "".into(),
            signature: "tay".into(),
            body,
            fds: Vec::new(),
        };
        let (_id, pcm) = take_write_pcm(&mut msg).unwrap();
        assert_eq!(pcm, vec![9, 8, 7, 6]);
        assert_eq!(pcm.as_ptr(), ptr);
        let mut short = DBusMessage {
            body: vec![0u8; 8]
                .into_iter()
                .chain(100u32.to_le_bytes())
                .collect(),
            ..msg
        };
        assert!(take_write_pcm(&mut short).is_none());
    }

    #[tokio::test]
    async fn drop_oldest_queue_preserves_newest_chunks() {
        assert_eq!(PCM_QUEUE_CAPACITY, 16);
        assert_eq!(PCM_QUEUE_MAX_BYTES, 7_680);
        assert_eq!(PACAT_PIPE_BYTES, 4_096);
        let q = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        for i in 0..20u8 {
            q.push(vec![i, i, i, i]);
        }
        assert_eq!(q.dropped_count(), 4);
        for expected in 4..20u8 {
            let got = q.pop().await.unwrap();
            assert_eq!(got, vec![expected; 4]);
        }
    }

    #[tokio::test]
    async fn byte_bounded_queue_absorbs_small_burst_without_drops_and_caps_bytes() {
        let q = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        // 8 x 240 B = 1,920 B (10 ms) fits well under 7,680 B with zero drops.
        for i in 0..8u8 {
            q.push(vec![i; 240]);
        }
        assert_eq!(q.dropped_count(), 0);

        // Drain all 8 chunks cleanly.
        for expected in 0..8u8 {
            let got = q.pop().await.unwrap();
            assert_eq!(got.len(), 240);
            assert_eq!(got[0], expected);
        }

        // Pushing 5 x 1,920 B = 9,600 B (> 7,680 B) drops oldest chunk (0) and retains 1..=4 (7,680 B).
        for i in 0..5u8 {
            q.push(vec![i; 1_920]);
        }
        assert_eq!(q.dropped_count(), 1);
        for expected in 1..5u8 {
            let got = q.pop().await.unwrap();
            assert_eq!(got.len(), 1_920);
            assert_eq!(got[0], expected);
        }
    }

    #[test]
    fn shrink_pipe_buffer_handles_fds_safely() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let res = shrink_pipe_buffer(&a, PACAT_PIPE_BYTES);
        #[cfg(target_os = "linux")]
        assert!(res.is_err(), "non-pipe socketpair must return Err on Linux");
        #[cfg(not(target_os = "linux"))]
        assert_eq!(res.expect("non-linux no-op"), PACAT_PIPE_BYTES);
    }

    #[test]
    fn pacat_args_and_pulse_sock_match_selkies_contract() {
        assert_eq!(PULSE_SOCK, crate::selkies::PULSE_SOCK);
        assert_eq!(PULSE_SOCK, "/tmp/pulse-native");
        assert_eq!(PULSE_SINK_NAME, crate::selkies::PULSE_SINK_NAME);
        assert_eq!(PULSE_PRIME_SILENCE_BYTES, 1920);
        assert_eq!(PULSE_LATENCY_MSEC, 4);
        assert_eq!(PULSE_PROCESS_TIME_MSEC, 2);
        let args = pacat_args();
        assert!(args.contains(&"--raw".to_string()));
        assert!(args.contains(&"--format=s16le".to_string()));
        assert!(args.contains(&"--rate=48000".to_string()));
        assert!(args.contains(&"--channels=2".to_string()));
        assert!(args.contains(&"--device=sq_audio".to_string()));
        assert!(args.contains(&format!("--latency-msec={PULSE_LATENCY_MSEC}")));
        assert!(args.contains(&format!("--process-time-msec={PULSE_PROCESS_TIME_MSEC}")));
        let mic_args = parec_mic_args();
        assert!(mic_args.contains(&format!("--latency-msec={PULSE_LATENCY_MSEC}")));
        assert!(mic_args.contains(&format!("--process-time-msec={PULSE_PROCESS_TIME_MSEC}")));
        assert!(args.contains(&"--latency-msec=4".to_string()));
        assert!(args.contains(&"--process-time-msec=2".to_string()));

        let tuned = pacat_args_for_format_with_tuning(
            PcmFormat::default(),
            PulseAudioTuning {
                latency_msec: 20,
                process_time_msec: 5,
            },
        );
        assert!(tuned.contains(&"--latency-msec=20".to_string()));
        assert!(tuned.contains(&"--process-time-msec=5".to_string()));
        let tuned_mic = parec_mic_args_for_format_with_tuning(
            PcmFormat::default(),
            PulseAudioTuning {
                latency_msec: 16,
                process_time_msec: 2,
            },
        );
        assert!(tuned_mic.contains(&"--latency-msec=16".to_string()));
        assert!(tuned_mic.contains(&"--process-time-msec=2".to_string()));
    }

    #[test]
    fn parses_qemu_audio_out_init_format_for_44100_and_float32() {
        use crate::dbus::wire::enc_basic;

        // QEMU AudioOutListener.Init(t, y, b, b, u, y, u, u, b) for 44.1 kHz stereo s16le (hda-duplex default).
        let mut body = Vec::new();
        for v in [
            DBusVal::Uint64(1),
            DBusVal::Byte(16),
            DBusVal::Bool(true),
            DBusVal::Bool(false),
            DBusVal::Uint32(44_100),
            DBusVal::Byte(2),
            DBusVal::Uint32(4),
            DBusVal::Uint32(176_400),
            DBusVal::Bool(false),
        ] {
            enc_basic(&mut body, &v, 0);
        }
        assert_eq!(body.len(), 40);
        let fmt = parse_audio_init_format(&body).expect("valid 44.1kHz s16le Init");
        assert_eq!(
            fmt,
            PcmFormat {
                rate: 44_100,
                channels: 2,
                pacat_format: "s16le",
                frame_bytes: 4,
            }
        );
        let args = pacat_args_for_format(fmt);
        assert!(args.contains(&"--rate=44100".to_string()));
        assert!(args.contains(&"--format=s16le".to_string()));
        assert!(args.contains(&"--channels=2".to_string()));

        // Float32le stereo 48 kHz (frame_bytes = 8).
        let mut f32_body = Vec::new();
        for v in [
            DBusVal::Uint64(2),
            DBusVal::Byte(32),
            DBusVal::Bool(true),
            DBusVal::Bool(true),
            DBusVal::Uint32(48_000),
            DBusVal::Byte(2),
            DBusVal::Uint32(8),
            DBusVal::Uint32(384_000),
            DBusVal::Bool(false),
        ] {
            enc_basic(&mut f32_body, &v, 0);
        }
        let f32_fmt = parse_audio_init_format(&f32_body).expect("valid f32le Init");
        assert_eq!(f32_fmt.pacat_format, "float32le");
        assert_eq!(f32_fmt.frame_bytes, 8);
    }

    #[test]
    fn mic_ring_buffer_updates_format_and_parec_args_dynamically() {
        let ring = MicRingBuffer::new(32);
        let mut rx = ring.subscribe_format();
        ring.push(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(ring.len(), 8);

        let mono_44100 = PcmFormat {
            rate: 44_100,
            channels: 1,
            pacat_format: "s16le",
            frame_bytes: 2,
        };
        ring.set_format(mono_44100);
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update(), mono_44100);
        assert!(ring.is_empty(), "format change must clear stale PCM bytes");

        // Dynamic 2-byte frame alignment preserved on push & drain.
        ring.push(&[10, 11, 12, 13, 14, 15]);
        assert_eq!(ring.drain_up_to(5), vec![10, 11, 12, 13]);
        assert_eq!(ring.drain_up_to(4), vec![14, 15]);

        let args = parec_mic_args_for_format(mono_44100);
        assert!(args.contains(&"--rate=44100".to_string()));
        assert!(args.contains(&"--channels=1".to_string()));
        assert!(args.contains(&"--format=s16le".to_string()));
        assert!(args.contains(&format!("--device={VIRTUAL_MIC_SOURCE}")));
    }

    #[tokio::test]
    async fn dbus_audio_out_listener_streams_aligned_pcm() {
        use crate::dbus::wire::{DBUS_TYPE_METHOD_RETURN, enc_basic, unix_socketpair};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_end, server_end) = unix_socketpair().unwrap();
        let (_client_reader, client_writer) =
            DBusConn::from_authenticated_stream(client_end).into_split();
        let client = Arc::new(AsyncMutex::new(client_writer));
        let mut qemu_display = DBusConn::from_authenticated_stream(server_end);

        let queue = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        let (stop_tx, stop_rx) = watch::channel(false);

        let q_clone = Arc::clone(&queue);
        let reg_task = tokio::spawn(async move {
            try_register_dbus_audio(
                client,
                String::new(),
                q_clone,
                Duration::from_secs(5),
                stop_rx,
            )
            .await
        });

        // Receive RegisterOutListener + SCM_RIGHTS fd on QEMU display peer.
        let reg_msg = qemu_display.read_message().await.unwrap();
        assert_eq!(reg_msg.path, DBUS_AUDIO_OBJ);
        assert_eq!(reg_msg.iface, DBUS_AUDIO_IFACE);
        assert_eq!(reg_msg.member, "RegisterOutListener");
        assert_eq!(reg_msg.fds.len(), 1);

        let std_audio =
            std::os::unix::net::UnixStream::from(reg_msg.fds.into_iter().next().unwrap());
        std_audio.set_nonblocking(true).unwrap();
        let mut qemu_audio_raw = UnixStream::from_std(std_audio).unwrap();

        // Complete minimal EXTERNAL auth on the listener socket.
        let mut buf = vec![0u8; 128];
        let n1 = qemu_audio_raw.read(&mut buf).await.unwrap();
        assert!(n1 > 0 && buf[..n1].ends_with(b"\r\n"));
        qemu_audio_raw
            .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
            .await
            .unwrap();
        let n2 = qemu_audio_raw.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n2], b"BEGIN\r\n");

        let audio_handle = reg_task.await.unwrap().expect("audio listener registered");
        let mut qemu_audio = DBusConn::from_authenticated_stream(qemu_audio_raw);

        // Send AudioOutListener.Write(id=1, data=[8 PCM bytes]).
        let pcm: [u8; 8] = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
        let mut body = Vec::new();
        enc_basic(&mut body, &DBusVal::Uint64(1), 0);
        enc_basic(&mut body, &DBusVal::Uint32(pcm.len() as u32), 0);
        body.extend_from_slice(&pcm);
        qemu_audio
            .call_no_reply_raw(
                "/org/qemu/Display1/AudioOutListener",
                "org.qemu.Display1.AudioOutListener",
                "Write",
                "tay",
                &body,
            )
            .await
            .unwrap();

        let got = queue.pop().await.unwrap();
        assert_eq!(got, pcm);

        // Verify GetAll returns empty a{sv}.
        qemu_audio
            .call(
                "/org/qemu/Display1/AudioOutListener",
                "org.freedesktop.DBus.Properties",
                "GetAll",
                "s",
                &[DBusVal::Str("org.qemu.Display1.AudioOutListener")],
                None,
            )
            .await
            .unwrap();
        let reply = qemu_audio.read_message().await.unwrap();
        assert_eq!(reply.msg_type, DBUS_TYPE_METHOD_RETURN);

        let _ = stop_tx.send(true);
        audio_handle.abort();
    }

    #[test]
    fn mic_ring_buffer_is_non_blocking_and_preserves_alignment() {
        let ring = MicRingBuffer::new(16);
        assert_eq!(ring.drain_up_to(8), Vec::<u8>::new());
        ring.push(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(ring.len(), 8);
        assert_eq!(ring.drain_up_to(4), vec![1, 2, 3, 4]);
        // Overflow drops oldest aligned frames so newest audio survives.
        ring.push(&[
            10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
        ]);
        assert_eq!(ring.len(), 16);
        assert_eq!(
            ring.drain_up_to(64),
            vec![
                10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25
            ]
        );
        assert!(ring.is_empty());
        assert_eq!(ring.overrun_count(), 1);
        assert_eq!(ring.underrun_count(), 2);
    }

    #[test]
    fn audio_telemetry_reports_only_new_drop_or_underrun_deltas() {
        let queue = PcmDropOldestQueue::new(1);
        let ring = MicRingBuffer::new(4);
        let mut previous = AudioTelemetryState::default();
        assert_eq!(
            audio_telemetry_delta(Some(&queue), Some(&ring), &mut previous),
            None
        );

        queue.push(vec![1; 4]);
        queue.push(vec![2; 4]);
        ring.push(&[1; 8]);
        assert_eq!(
            audio_telemetry_delta(Some(&queue), Some(&ring), &mut previous),
            Some(AudioTelemetryDelta {
                playback_dropped: 1,
                mic_overrun: 1,
                mic_underrun: 0,
            })
        );
        assert_eq!(
            audio_telemetry_delta(Some(&queue), Some(&ring), &mut previous),
            None
        );

        assert_eq!(ring.drain_up_to(4), vec![1; 4]);
        assert_eq!(ring.drain_up_to(4), Vec::<u8>::new());
        assert_eq!(
            audio_telemetry_delta(Some(&queue), Some(&ring), &mut previous),
            Some(AudioTelemetryDelta {
                playback_dropped: 0,
                mic_overrun: 0,
                mic_underrun: 1,
            })
        );
    }

    #[tokio::test]
    async fn dbus_audio_in_listener_answers_read_synchronously_without_blocking() {
        use crate::dbus::wire::{
            DBUS_TYPE_METHOD_RETURN, enc_basic, parse_dbus_byte_array, unix_socketpair,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_end, server_end) = unix_socketpair().unwrap();
        let (_client_reader, client_writer) =
            DBusConn::from_authenticated_stream(client_end).into_split();
        let client = Arc::new(AsyncMutex::new(client_writer));
        let mut qemu_display = DBusConn::from_authenticated_stream(server_end);

        let ring = MicRingBuffer::new(MIC_RING_CAPACITY);
        let (stop_tx, stop_rx) = watch::channel(false);

        let ring_c = Arc::clone(&ring);
        let reg_task = tokio::spawn(async move {
            try_register_dbus_audio_in(
                client,
                String::new(),
                ring_c,
                Duration::from_secs(5),
                stop_rx,
            )
            .await
        });

        let reg_msg = qemu_display.read_message().await.unwrap();
        assert_eq!(reg_msg.path, DBUS_AUDIO_OBJ);
        assert_eq!(reg_msg.iface, DBUS_AUDIO_IFACE);
        assert_eq!(reg_msg.member, "RegisterInListener");
        assert_eq!(reg_msg.fds.len(), 1);

        let std_audio =
            std::os::unix::net::UnixStream::from(reg_msg.fds.into_iter().next().unwrap());
        std_audio.set_nonblocking(true).unwrap();
        let mut qemu_audio_raw = UnixStream::from_std(std_audio).unwrap();
        let mut buf = vec![0u8; 128];
        let n1 = qemu_audio_raw.read(&mut buf).await.unwrap();
        assert!(n1 > 0 && buf[..n1].ends_with(b"\r\n"));
        qemu_audio_raw
            .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
            .await
            .unwrap();
        let n2 = qemu_audio_raw.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n2], b"BEGIN\r\n");

        let audio_in_handle = reg_task.await.unwrap().expect("audio-in registered");
        let mut qemu_in = DBusConn::from_authenticated_stream(qemu_audio_raw);

        // 1. Underrun Read(id=1, size=64) MUST return immediately with empty ay (never block!).
        let mut body = Vec::new();
        enc_basic(&mut body, &DBusVal::Uint64(1), 0);
        enc_basic(&mut body, &DBusVal::Uint64(64), 0);
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "Read",
                "tt",
                &body,
                None,
            )
            .await
            .unwrap();
        let empty_reply = qemu_in.read_message().await.unwrap();
        assert_eq!(empty_reply.msg_type, DBUS_TYPE_METHOD_RETURN);
        assert_eq!(empty_reply.signature, "ay");
        let (bytes, _) = parse_dbus_byte_array(&empty_reply.body, 0).unwrap();
        assert!(bytes.is_empty());

        // 2. Push 8 bytes into ring -> Read(id=1, size=64) returns exact 8 PCM bytes.
        let sample = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        ring.push(&sample);
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "Read",
                "tt",
                &body,
                None,
            )
            .await
            .unwrap();
        let pcm_reply = qemu_in.read_message().await.unwrap();
        let (got, _) = parse_dbus_byte_array(&pcm_reply.body, 0).unwrap();
        assert_eq!(got, &sample);

        // 3. Simulate guest reboot: SetEnabled(false) -> Fini -> fresh Init -> Read MUST resume!
        let mut disable_body = Vec::new();
        enc_basic(&mut disable_body, &DBusVal::Uint64(1), 0);
        enc_basic(&mut disable_body, &DBusVal::Bool(false), 0);
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "SetEnabled",
                "tb",
                &disable_body,
                None,
            )
            .await
            .unwrap();
        let _ = qemu_in.read_message().await.unwrap();

        let mut fini_body = Vec::new();
        enc_basic(&mut fini_body, &DBusVal::Uint64(1), 0);
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "Fini",
                "t",
                &fini_body,
                None,
            )
            .await
            .unwrap();
        let _ = qemu_in.read_message().await.unwrap();

        let mut init_body = Vec::new();
        for v in [
            DBusVal::Uint64(1),
            DBusVal::Byte(16),
            DBusVal::Bool(true),
            DBusVal::Bool(false),
            DBusVal::Uint32(48_000),
            DBusVal::Byte(2),
            DBusVal::Uint32(4),
            DBusVal::Uint32(192_000),
            DBusVal::Bool(false),
        ] {
            enc_basic(&mut init_body, &v, 0);
        }
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "Init",
                "tybbuyuub",
                &init_body,
                None,
            )
            .await
            .unwrap();
        let _ = qemu_in.read_message().await.unwrap();

        let post_reboot = [0x11, 0x22, 0x33, 0x44];
        ring.push(&post_reboot);
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "Read",
                "tt",
                &body,
                None,
            )
            .await
            .unwrap();
        let resumed_reply = qemu_in.read_message().await.unwrap();
        let (got2, _) = parse_dbus_byte_array(&resumed_reply.body, 0).unwrap();
        assert_eq!(got2, &post_reboot);

        let _ = stop_tx.send(true);
        audio_in_handle.abort();
    }

    #[tokio::test]
    async fn pcm_queue_trims_oversized_singleton_and_preserves_early_format() {
        let q = PcmDropOldestQueue::new_bounded(16, 16);
        let custom_fmt = PcmFormat {
            rate: 44_100,
            channels: 2,
            pacat_format: "s16le",
            frame_bytes: 4,
        };
        // Calling set_format BEFORE subscribe_format must still persist via send_replace.
        q.set_format(custom_fmt);
        let rx = q.subscribe_format();
        assert_eq!(*rx.borrow(), custom_fmt);

        // Oversized 24-byte singleton (6 stereo frames) pushed into a 16-byte cap
        // keeps the newest 16 bytes (4 frames) and increments dropped.
        let chunk: Vec<u8> = (0u8..24).collect();
        q.push(chunk);
        assert_eq!(q.dropped_count(), 1);
        let popped = q.pop().await.unwrap();
        assert_eq!(popped.len(), 16);
        assert_eq!(popped, (8u8..24).collect::<Vec<u8>>());

        // Atomic queue-age / occupancy telemetry tracks dwell time and resets watermark on take.
        q.push(vec![0xAB; 8]);
        assert_eq!(q.take_telemetry_snapshot().queued_bytes, 8);
        tokio::time::sleep(Duration::from_millis(5)).await;
        let _ = q.pop().await.unwrap();
        let snap = q.take_telemetry_snapshot();
        assert_eq!(snap.queued_bytes, 0);
        assert!(
            snap.max_age_us >= 4_000,
            "expected >=4ms dwell, got {}",
            snap.max_age_us
        );
        assert_eq!(snap.dropped, 1);
        // Second snapshot sees reset peak watermark.
        assert_eq!(q.take_telemetry_snapshot().max_age_us, 0);
    }

    #[test]
    fn mic_ring_buffer_discards_idle_pushes_without_overrun_when_inactive() {
        let ring = MicRingBuffer::new(16);
        ring.set_capture_active(false);
        for _ in 0..10 {
            ring.push(&[0x11; 32]);
        }
        assert_eq!(ring.overrun_count(), 0);
        assert!(ring.drain_up_to(16).is_empty());

        ring.set_capture_active(true);
        ring.push(&[0x22; 12]);
        assert_eq!(ring.overrun_count(), 0);
        assert_eq!(ring.drain_up_to(16), vec![0x22; 12]);

        // Idle mic-overrun-only deltas do not trigger WARN; playback drops & mic underruns do.
        assert!(!should_warn_audio_drop(
            &AudioTelemetryDelta {
                playback_dropped: 0,
                mic_overrun: 120,
                mic_underrun: 0,
            },
            0
        ));
        assert!(should_warn_audio_drop(
            &AudioTelemetryDelta {
                playback_dropped: 1,
                mic_overrun: 0,
                mic_underrun: 0,
            },
            0
        ));
        assert!(should_warn_audio_drop(
            &AudioTelemetryDelta {
                playback_dropped: 0,
                mic_overrun: 0,
                mic_underrun: 1,
            },
            0
        ));
        assert!(should_warn_audio_drop(
            &AudioTelemetryDelta {
                playback_dropped: 0,
                mic_overrun: 5,
                mic_underrun: 0,
            },
            1
        ));
    }

    fn make_stereo_sine_chunk(start_frame: u64, frames: usize, freq_hz: f64, amp: f64) -> Vec<u8> {
        let mut out = Vec::with_capacity(frames * PCM_FRAME_BYTES);
        let omega = 2.0 * std::f64::consts::PI * freq_hz / f64::from(PCM_SAMPLE_RATE);
        for i in 0..frames {
            let phase = omega * (start_frame + i as u64) as f64;
            let left = (phase.sin() * amp).round() as i16;
            let right = (phase.cos() * amp).round() as i16;
            out.extend_from_slice(&left.to_le_bytes());
            out.extend_from_slice(&right.to_le_bytes());
        }
        out
    }

    #[test]
    fn asrc_zero_ppm_is_bit_exact_unity_passthrough() {
        // Direct multi-channel unity passthrough across arbitrary chunk splits.
        for channels in [1u32, 2, 6] {
            let mut resampler = LinearS16leResampler::new(channels);
            let frame_bytes = (channels as usize) * 2;
            let mut full = Vec::new();
            for f in 0..512u32 {
                for ch in 0..channels {
                    let s = ((f as i32 * 97 + ch as i32 * 3_113) % 60_000 - 30_000) as i16;
                    full.extend_from_slice(&s.to_le_bytes());
                }
            }
            let mut reconstructed = Vec::new();
            let mut pos = 0;
            for chunk_frames in [1usize, 7, 13, 64, 127, 300] {
                let end = (pos + chunk_frames * frame_bytes).min(full.len());
                if pos < end {
                    let out = resampler.process(&full[pos..end], 0.0);
                    assert_eq!(out, &full[pos..end]);
                    reconstructed.extend_from_slice(&out);
                    pos = end;
                }
            }
            assert_eq!(reconstructed, full);
        }

        // Full AudioRateMatcher at exact 3.0 ms (576 B) target stays at 0 ppm bit-exact.
        let fmt = PcmFormat::default();
        assert_eq!(fmt.ms_to_aligned_bytes(ASRC_TARGET_MS), 576);
        assert_eq!(fmt.ms_to_aligned_bytes(ASRC_EMERGENCY_LOW_MS), 1_536);
        assert_eq!(fmt.ms_to_aligned_bytes(ASRC_EMERGENCY_HIGH_MS), 3_840);
        let mut matcher = AudioRateMatcher::new(fmt);
        assert_eq!(matcher.state(), AsrcState::Idle);
        let target_bytes = fmt.ms_to_aligned_bytes(ASRC_TARGET_MS);
        for chunk_idx in 0..50u64 {
            let input = make_stereo_sine_chunk(chunk_idx * 240, 240, 440.0, 20_000.0);
            let out = matcher.process_chunk(&input, target_bytes);
            assert_eq!(matcher.ratio_ppm(), 0.0);
            assert_eq!(matcher.ratio(), 1.0);
            assert!(!matcher.is_saturated());
            assert_eq!(out, input);
        }
        assert_eq!(matcher.state(), AsrcState::Tracking);
    }

    #[tokio::test]
    async fn asrc_positive_1500_ppm_converges_to_target_zero_evictions_click_free() {
        let fmt = PcmFormat::default();
        let queue = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        let mut matcher = AudioRateMatcher::new(fmt);

        // Prefill queue as 2 x 2 ms chunks (`4 ms` total -> `2 ms` residual) so
        // discrete chunk quantization can settle smoothly inside `[2.5, 3.5] ms`
        // without aliasing into `0 ms`.
        let mut prod_frame: u64 = 0;
        let chunk_frames = 96usize; // 2 ms chunks
        for _ in 0..2 {
            queue.push(make_stereo_sine_chunk(
                prod_frame,
                chunk_frames,
                440.0,
                20_000.0,
            ));
            prod_frame += chunk_frames as u64;
        }

        let drift_ppm = 1_500.0;
        let guest_rate = f64::from(PCM_SAMPLE_RATE) * (1.0 + drift_ppm * 1e-6);
        let host_rate = f64::from(PCM_SAMPLE_RATE);

        let mut host_time_s = 0.0f64;
        let mut guest_frame_accum = 0.0f64;
        let mut out_samples_l: Vec<i16> = Vec::new();
        let mut out_samples_r: Vec<i16> = Vec::new();
        let mut steady_q_ms_sum = 0.0f64;
        let mut steady_ratio_sum = 0.0f64;
        let mut steady_q_samples = 0u64;
        let mut max_q_ms = 0.0f64;
        let mut prev_ppm = 0.0f64;

        // Simulate 60 seconds of continuous +1,500 ppm guest drift.
        while host_time_s < 60.0 {
            let (chunk, pre_pop_bytes) = queue
                .pop_with_pre_bytes()
                .await
                .expect("queue must not underrun on +1500 ppm");
            let remaining_bytes = pre_pop_bytes.saturating_sub(chunk.len());
            let q_ms = fmt.bytes_to_ms(remaining_bytes);
            max_q_ms = max_q_ms.max(q_ms);

            let resampled = matcher.process_chunk_pre_pop(&chunk, pre_pop_bytes);
            assert_eq!(resampled.len() % PCM_FRAME_BYTES, 0);
            let ppm = matcher.ratio_ppm();
            if host_time_s >= 45.0 {
                steady_q_ms_sum += q_ms;
                steady_ratio_sum += ppm;
                steady_q_samples += 1;
            }
            // Verify slew rate <= 500 ppm/s (at 20 ms cadence, <= 10 ppm per step).
            assert!(
                (ppm - prev_ppm).abs() <= ASRC_MAX_SLEW_PPM_PER_S * 0.025 + 1e-6,
                "slew violation: prev={prev_ppm}, next={ppm}"
            );
            prev_ppm = ppm;
            queue.set_asrc_state(ppm, matcher.is_saturated());

            // Collect first 5 seconds of output waveform for click/discontinuity audit.
            if host_time_s < 5.0 {
                for frame in resampled.as_chunks::<PCM_FRAME_BYTES>().0 {
                    out_samples_l.push(i16::from_le_bytes([frame[0], frame[1]]));
                    out_samples_r.push(i16::from_le_bytes([frame[2], frame[3]]));
                }
            }

            let out_frames = resampled.len() / PCM_FRAME_BYTES;
            let dt_s = out_frames as f64 / host_rate;
            host_time_s += dt_s;

            // Advance guest audio producer by dt_s at +1500 ppm faster clock.
            guest_frame_accum += guest_rate * dt_s;
            while guest_frame_accum >= chunk_frames as f64 {
                queue.push(make_stereo_sine_chunk(
                    prod_frame,
                    chunk_frames,
                    440.0,
                    20_000.0,
                ));
                prod_frame += chunk_frames as u64;
                guest_frame_accum -= chunk_frames as f64;
            }
        }

        assert_eq!(
            queue.dropped_count(),
            0,
            "ASRC must absorb +1500 ppm with zero evictions"
        );
        assert!(!matcher.is_saturated());
        assert!(
            max_q_ms < ASRC_EMERGENCY_HIGH_MS,
            "peak queue {max_q_ms:.2} ms must stay well below 20 ms emergency threshold"
        );
        let steady_mean_ms = steady_q_ms_sum / steady_q_samples as f64;
        let steady_mean_ratio = steady_ratio_sum / steady_q_samples as f64;
        assert!(
            (steady_mean_ms - ASRC_TARGET_MS).abs() < 2.5,
            "steady-state queue mean {steady_mean_ms:.2} ms should settle within half a 5 ms chunk of 3.0 ms target"
        );
        assert!(
            (steady_mean_ratio - drift_ppm).abs() < 120.0,
            "steady ratio_ppm mean {steady_mean_ratio:.1} should track +1500 ppm"
        );
        let snap = queue.take_telemetry_snapshot();
        assert_eq!(snap.dropped_chunks(), 0);
        assert!((snap.asrc_ratio_ppm - matcher.ratio_ppm()).abs() < 1e-9);

        // Verify continuous sine waveform across all chunk boundaries (zero clicks).
        assert!(out_samples_l.len() > 200_000);
        for channel in [&out_samples_l, &out_samples_r] {
            let max_d1 = channel
                .windows(2)
                .map(|w| (i32::from(w[1]) - i32::from(w[0])).abs())
                .max()
                .unwrap_or(0);
            let max_d2 = channel
                .windows(3)
                .map(|w| (i32::from(w[2]) - 2 * i32::from(w[1]) + i32::from(w[0])).abs())
                .max()
                .unwrap_or(0);
            assert!(
                max_d1 <= 1_220,
                "first-difference spike {max_d1} indicates waveform discontinuity"
            );
            assert!(
                max_d2 <= 120,
                "second-difference spike {max_d2} indicates chunk-boundary click"
            );
        }
    }

    #[tokio::test]
    async fn asrc_30s_idle_then_1407_ppm_starts_at_zero_with_zero_drops() {
        let fmt = PcmFormat::default();
        let queue = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        let mut matcher = AudioRateMatcher::new(fmt);
        let chunk_frames = 240usize; // 5 ms chunks

        // Phase 1: 30 seconds of active silence / unblocked pipe (q_res == 0 B).
        // Must NEVER wind negative!
        let silence = vec![0u8; chunk_frames * PCM_FRAME_BYTES];
        for idx in 0..6_000 {
            let out = matcher.process_chunk_pre_pop(&silence, silence.len());
            assert_eq!(out, silence);
            assert_eq!(
                matcher.ratio_ppm(),
                0.0,
                "UNOBSERVABLE empty residual queue must stay at 0.0 ppm, never wind negative"
            );
            if idx >= 4 {
                assert_eq!(matcher.state(), AsrcState::Unobservable);
            }
        }
        assert_eq!(matcher.state(), AsrcState::Unobservable);

        // Phase 2: +1,407 ppm active stream begins once downstream pipe fills
        // (prefilled with 2 x 5 ms chunks = 5 ms initial residual occupancy).
        assert_eq!(matcher.ratio_ppm(), 0.0);
        queue.push(vec![1u8; chunk_frames * PCM_FRAME_BYTES]);
        queue.push(vec![1u8; chunk_frames * PCM_FRAME_BYTES]);

        let drift_ppm = 1_407.0;
        let guest_rate = f64::from(PCM_SAMPLE_RATE) * (1.0 + drift_ppm * 1e-6);
        let host_rate = f64::from(PCM_SAMPLE_RATE);
        let mut host_time_s = 0.0f64;
        let mut guest_frame_accum = 0.0f64;
        let mut max_queue_ms = 0.0f64;
        let mut ratio_sum = 0.0f64;
        let mut ratio_samples = 0u64;

        while host_time_s < 30.0 {
            let (chunk, pre_pop_bytes) = queue.pop_with_pre_bytes().await.unwrap();
            let res_bytes = pre_pop_bytes.saturating_sub(chunk.len());
            max_queue_ms = max_queue_ms.max(fmt.bytes_to_ms(res_bytes));

            let resampled = matcher.process_chunk_pre_pop(&chunk, pre_pop_bytes);
            assert!(
                matcher.ratio_ppm() >= 0.0,
                "ratio_ppm {:.1} must never dip negative on +1407 ppm startup",
                matcher.ratio_ppm()
            );
            if host_time_s >= 15.0 {
                ratio_sum += matcher.ratio_ppm();
                ratio_samples += 1;
            }
            queue.set_asrc_state(matcher.ratio_ppm(), matcher.is_saturated());

            let out_frames = resampled.len() / PCM_FRAME_BYTES;
            let dt_s = out_frames as f64 / host_rate;
            host_time_s += dt_s;

            guest_frame_accum += guest_rate * dt_s;
            while guest_frame_accum >= chunk_frames as f64 {
                queue.push(vec![1u8; chunk_frames * PCM_FRAME_BYTES]);
                guest_frame_accum -= chunk_frames as f64;
            }
        }

        assert_eq!(
            queue.dropped_count(),
            0,
            "idle -> +1407 ppm start must incur 0 drops"
        );
        assert!(
            max_queue_ms < 12.0,
            "peak queue {max_queue_ms:.2} ms must stay < 12 ms"
        );
        let mean_ratio = ratio_sum / ratio_samples as f64;
        assert!(
            (mean_ratio - drift_ppm).abs() < 350.0,
            "mean ratio_ppm {mean_ratio:.1} should absorb +1407 ppm drift with 5 ms chunks"
        );

        // Phase 3: Returning to UNOBSERVABLE gently bleeds positive ratio back toward 0 ppm
        // over 2 s without ever crossing negative.
        let before_bleed = matcher.ratio_ppm();
        assert!(before_bleed > 1_000.0);
        for _ in 0..800 {
            let _ = matcher.process_chunk_pre_pop(&silence, silence.len());
            assert!(matcher.ratio_ppm() >= 0.0);
        }
        assert!(
            matcher.ratio_ppm() < before_bleed * 0.25,
            "UNOBSERVABLE bleed should relax ratio toward 0 (got {:.1} from {:.1})",
            matcher.ratio_ppm(),
            before_bleed
        );

        // Phase 4: Idle reset (e.g. Init/Fini or >= 250 ms gap) zeroes ratio immediately.
        matcher.note_idle_reset();
        assert_eq!(matcher.state(), AsrcState::Idle);
        assert_eq!(matcher.ratio_ppm(), 0.0);
    }

    #[tokio::test]
    async fn asrc_negative_drift_converges_underrun_free() {
        let fmt = PcmFormat::default();
        let queue = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        let mut matcher = AudioRateMatcher::new(fmt);

        // Prefill queue near the 3.0 ms target (`3 x 1.5 ms = 4.5 ms`, so
        // initial residual occupancy is 3.0 ms without artificial positive overshoot).
        let chunk_frames = 72usize; // 1.5 ms chunks
        for _ in 0..3 {
            queue.push(vec![0u8; chunk_frames * PCM_FRAME_BYTES]);
        }

        // -500 ppm genuine negative crystal drift stays comfortably within the
        // tightened `3.0 ms` residual queue cushion and converges underrun-free.
        let drift_ppm = -500.0;
        let guest_rate = f64::from(PCM_SAMPLE_RATE) * (1.0 + drift_ppm * 1e-6);
        let host_rate = f64::from(PCM_SAMPLE_RATE);

        let mut host_time_s = 0.0f64;
        let mut guest_frame_accum = 0.0f64;
        let mut underruns = 0u64;
        let mut min_before_pop_ms = f64::MAX;
        let mut steady_q_ms_sum = 0.0f64;
        let mut steady_q_samples = 0u64;

        while host_time_s < 60.0 {
            let before_bytes = queue.queued_bytes();
            if before_bytes == 0 {
                underruns += 1;
                break;
            }
            min_before_pop_ms = min_before_pop_ms.min(fmt.bytes_to_ms(before_bytes));
            let (chunk, pre_pop_bytes) = queue.pop_with_pre_bytes().await.unwrap();
            let remaining_bytes = pre_pop_bytes.saturating_sub(chunk.len());
            let q_ms = fmt.bytes_to_ms(remaining_bytes);
            if host_time_s >= 45.0 {
                steady_q_ms_sum += q_ms;
                steady_q_samples += 1;
            }

            let resampled = matcher.process_chunk_pre_pop(&chunk, pre_pop_bytes);
            assert_eq!(resampled.len() % PCM_FRAME_BYTES, 0);
            let out_frames = resampled.len() / PCM_FRAME_BYTES;
            let dt_s = out_frames as f64 / host_rate;
            host_time_s += dt_s;

            guest_frame_accum += guest_rate * dt_s;
            while guest_frame_accum >= chunk_frames as f64 {
                queue.push(vec![0u8; chunk_frames * PCM_FRAME_BYTES]);
                guest_frame_accum -= chunk_frames as f64;
            }
        }

        assert_eq!(underruns, 0, "ASRC must remain underrun-free on -500 ppm");
        assert_eq!(queue.dropped_count(), 0);
        assert!(
            min_before_pop_ms >= 1.5,
            "consumer always had a full chunk available (min_before_pop={min_before_pop_ms:.2} ms)"
        );
        let steady_mean_ms = steady_q_ms_sum / steady_q_samples as f64;
        assert!(
            (steady_mean_ms - ASRC_TARGET_MS).abs() < 1.5,
            "steady-state queue mean {steady_mean_ms:.2} ms should settle near 3.0 ms target"
        );
        assert!(
            (matcher.ratio_ppm() - drift_ppm).abs() < 120.0,
            "ratio_ppm {:.1} should track -500 ppm",
            matcher.ratio_ppm()
        );
    }

    #[tokio::test]
    async fn auto_audio_dual_feeder_guard_gates_socket_when_dbus_active() {
        let dir = std::env::temp_dir().join(format!(
            "selkies-audio-gate-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("audio.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();

        let q = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        q.set_dbus_active(true);
        let (sd_tx, sd_rx) = watch::channel(false);

        let feeder_q = Arc::clone(&q);
        let sock_str = sock_path.to_string_lossy().to_string();
        let feeder = tokio::spawn(async move {
            run_socket_audio_feeder_gated(sock_str, feeder_q, true, sd_rx).await;
        });

        // While D-Bus audio is active, socket feeder must NOT connect or push.
        let accept_while_active =
            tokio::time::timeout(Duration::from_millis(80), listener.accept()).await;
        assert!(
            accept_while_active.is_err(),
            "socket feeder must stay suspended while D-Bus audio is active"
        );
        assert_eq!(q.queued_bytes(), 0);

        // Once D-Bus audio goes inactive, socket feeder connects and delivers PCM.
        q.set_dbus_active(false);
        let (mut peer, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("socket feeder should connect once D-Bus is inactive")
            .unwrap();
        peer.write_all(&[0x55u8; 64]).await.unwrap();
        let chunk = tokio::time::timeout(Duration::from_secs(2), q.pop())
            .await
            .expect("socket chunk should arrive")
            .unwrap();
        assert_eq!(chunk, vec![0x55u8; 64]);

        // Re-activating D-Bus audio suspends the socket feeder cleanly.
        q.set_dbus_active(true);
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = peer.write_all(&[0xAAu8; 64]).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            q.queued_bytes(),
            0,
            "socket PCM must not push into queue after D-Bus resumes"
        );

        let _ = sd_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), feeder).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn asrc_emergency_trim_fires_only_when_pi_saturated_and_above_20ms() {
        let fmt = PcmFormat::default();
        let queue = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        let mut matcher = AudioRateMatcher::new(fmt);
        let high_water = fmt.ms_to_aligned_bytes(ASRC_EMERGENCY_HIGH_MS); // 3,840 B (20 ms)
        let low_water = fmt.ms_to_aligned_bytes(ASRC_EMERGENCY_LOW_MS); // 1,536 B (8 ms)

        // 1. Burst to 25 ms (4,800 B) while PI is NOT saturated -> 0 drops (40 ms cap absorbs jitter).
        for i in 0..5u8 {
            queue.push(vec![i; 960]); // 5 x 5 ms = 25 ms
        }
        assert_eq!(queue.queued_bytes(), 4_800);
        assert_eq!(queue.dropped_count(), 0);
        assert_eq!(queue.maybe_emergency_trim(), None);

        // 2. Sustained >20 ms backlog must NOT report saturated while still
        //    slewing up (2.0 s @ 500 ppm/s <= 1,000 ppm), and ONLY saturates
        //    once the applied slew-limited rate reaches +3,000 ppm (>= 6.0 s).
        let mut step_input = vec![0u8; 960];
        for _ in 0..400 {
            let _ = matcher.process_chunk(&step_input, 5_760); // 2.0 s at 30 ms
        }
        assert!(
            !matcher.is_saturated(),
            "must not trigger emergency trim while applied ratio_ppm ({:.1}) is still slewing",
            matcher.ratio_ppm()
        );
        for _ in 0..1_000 {
            let _ = matcher.process_chunk(&step_input, 5_760); // +5.0 s -> 7.0 s total
            assert!(matcher.ratio_ppm() <= ASRC_MAX_PPM);
            assert!(matcher.ratio_ppm() >= -ASRC_MAX_PPM);
        }
        assert!(
            matcher.is_saturated(),
            "sustained 30 ms backlog must saturate PI"
        );
        assert!((matcher.ratio_ppm() - ASRC_MAX_PPM).abs() < 1e-6);

        // Publish saturation -> emergency trim drops >20 ms backlog down to 8 ms (1,536 B).
        queue.set_asrc_state(matcher.ratio_ppm(), matcher.is_saturated());
        assert!(queue.queued_bytes() > high_water);
        let post_trim = queue
            .maybe_emergency_trim()
            .expect("saturated >20 ms queue must emergency-trim");
        assert_eq!(post_trim, low_water);
        assert_eq!(queue.queued_bytes(), low_water);
        assert_eq!(post_trim % PCM_FRAME_BYTES, 0);
        assert!(queue.dropped_count() > 0);

        // Synchronizing EMA after trim prevents double-trimming and lets PI recover.
        matcher.note_emergency_trim(post_trim);
        assert!((matcher.q_ema_ms() - ASRC_EMERGENCY_LOW_MS).abs() < 1e-6);
        assert_eq!(queue.maybe_emergency_trim(), None);

        // Anti-windup check: once queue returns to 7 ms, ratio_ppm starts backing off promptly.
        let before_recovery = matcher.ratio_ppm();
        step_input.fill(1);
        for _ in 0..20 {
            let _ = matcher.process_chunk(&step_input, fmt.ms_to_aligned_bytes(ASRC_TARGET_MS));
        }
        assert!(
            matcher.ratio_ppm() < before_recovery,
            "anti-windup must let PI recover smoothly once backlog clears"
        );
    }

    #[test]
    fn linear_resampler_process_into_unity_zero_alloc_and_resampled_parity() {
        let mut pcm = Vec::with_capacity(960);
        for i in 0..240i16 {
            let l = i.wrapping_mul(120);
            let r = (-i).wrapping_mul(95);
            pcm.extend_from_slice(&l.to_le_bytes());
            pcm.extend_from_slice(&r.to_le_bytes());
        }

        // 1. Unity (0 ppm) fast path returns false and leaves scratch untouched (zero alloc).
        let mut r_into = LinearS16leResampler::new(2);
        let mut scratch = Vec::new();
        assert!(!r_into.process_into(&pcm, 0.0, &mut scratch));
        assert_eq!(scratch.capacity(), 0);
        assert!(scratch.is_empty());

        // 2. Non-zero ppm produces bit-identical output to `process()` and reuses capacity.
        let mut r_ref = LinearS16leResampler::new(2);
        let mut r_opt = LinearS16leResampler::new(2);
        let mut buf = Vec::with_capacity(2048);
        let init_ptr = buf.as_ptr();
        let init_cap = buf.capacity();
        for ppm in [250.0, -400.0, 1500.0, -1200.0] {
            let expected = r_ref.process(&pcm, ppm);
            assert!(r_opt.process_into(&pcm, ppm, &mut buf));
            assert_eq!(buf, expected, "process_into mismatch at {ppm} ppm");
            assert_eq!(buf.as_ptr(), init_ptr, "scratch buffer must not reallocate");
            assert_eq!(buf.capacity(), init_cap);
        }

        // 3. AudioRateMatcher::process_chunk_pre_pop_into matches process_chunk_pre_pop.
        let fmt = PcmFormat::default();
        let mut m_ref = AudioRateMatcher::new(fmt);
        let mut m_opt = AudioRateMatcher::new(fmt);
        let mut m_buf = Vec::with_capacity(2048);
        for pre_pop in [960usize, 1_920, 4_800, 1_920, 960] {
            let expected = m_ref.process_chunk_pre_pop(&pcm, pre_pop);
            let got = m_opt.process_chunk_pre_pop_into(&pcm, pre_pop, &mut m_buf);
            assert_eq!(got, expected.as_slice());
        }
    }

    #[tokio::test]
    async fn write_pipe_or_shutdown_cancels_immediately_on_stalled_pipe() {
        let (mut writer, _stalled_reader) = tokio::net::UnixStream::pair().unwrap();
        let (tx, mut rx) = watch::channel(false);
        // Oversized payload guarantees `write_all` blocks on the full socket buffer.
        let payload = vec![0x5Au8; 4 * 1024 * 1024];
        let trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let _ = tx.send(true);
        });
        let started = Instant::now();
        let res = write_pipe_or_shutdown(&mut writer, &payload, &mut rx).await;
        trigger.await.unwrap();
        assert!(
            res.is_none(),
            "shutdown must cancel blocked pipe write without hanging"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "shutdown cancellation took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn pcm_format_silence_uses_u8_midpoint_and_frame_alignment() {
        let s16 = PcmFormat::default();
        assert_eq!(s16.silence(10), vec![0x00; 8]);
        assert_eq!(s16.silence(3), Vec::<u8>::new());

        let u8_mono = PcmFormat {
            rate: 22_050,
            channels: 1,
            pacat_format: "u8",
            frame_bytes: 1,
        };
        assert_eq!(u8_mono.silence(5), vec![0x80; 5]);

        let u8_stereo = PcmFormat {
            rate: 44_100,
            channels: 2,
            pacat_format: "u8",
            frame_bytes: 2,
        };
        assert_eq!(u8_stereo.silence(5), vec![0x80; 4]);
    }

    #[tokio::test]
    async fn multi_stream_playback_isolates_queues_and_caps_at_max_streams() {
        let primary = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        let mut router =
            AudioOutStreams::new(Arc::clone(&primary), false, PulseAudioTuning::default());

        let fmt_48k = PcmFormat::default();
        let fmt_44k = PcmFormat {
            rate: 44_100,
            channels: 2,
            pacat_format: "s16le",
            frame_bytes: 4,
        };

        // Stream 1 binds to primary queue; Stream 2 gets an isolated secondary queue.
        router.init(1, Some(fmt_48k)).unwrap();
        router.init(2, Some(fmt_44k)).unwrap();
        assert_eq!(router.open.len(), 2);

        router.write(1, vec![1, 2, 3, 4]);
        router.write(2, vec![9, 8, 7, 6]);
        assert_eq!(primary.pop().await.unwrap(), vec![1, 2, 3, 4]);
        let sec_q = Arc::clone(&router.open.get(&2).unwrap().queue);
        assert_eq!(*sec_q.subscribe_format().borrow(), fmt_44k);
        assert_eq!(sec_q.pop().await.unwrap(), vec![9, 8, 7, 6]);

        // Muting / disabling stream 1 does not silence stream 2.
        router.set_volume(1, true);
        router.write(1, vec![5, 5, 5, 5]);
        router.write(2, vec![7, 7, 7, 7]);
        assert_eq!(primary.queued_bytes(), 0);
        assert_eq!(sec_q.pop().await.unwrap(), vec![7, 7, 7, 7]);

        // Closing stream 2 leaves stream 1 intact and closes stream 2's queue.
        router.fini(2);
        assert_eq!(router.open.len(), 1);
        assert!(sec_q.pop().await.is_none());

        // Bounded at MAX_AUDIO_STREAMS (16); re-init of an open stream still succeeds.
        for id in 10..(10 + (MAX_AUDIO_STREAMS as u64) - 1) {
            router.init(id, Some(fmt_48k)).unwrap();
        }
        assert_eq!(router.open.len(), MAX_AUDIO_STREAMS);
        assert!(router.init(999, Some(fmt_48k)).is_err());
        assert!(router.init(1, Some(fmt_44k)).is_ok());
    }

    #[test]
    fn multi_stream_capture_hands_over_mic_and_serves_silence_to_secondary() {
        let ring = MicRingBuffer::new(64);
        let mut streams = AudioInStreams::new(Arc::clone(&ring));
        let f48 = PcmFormat {
            rate: 48_000,
            channels: 1,
            pacat_format: "s16le",
            frame_bytes: 2,
        };
        let f16 = PcmFormat {
            rate: 16_000,
            channels: 1,
            pacat_format: "u8",
            frame_bytes: 1,
        };
        streams.init(1, f48).unwrap();
        streams.init(2, f16).unwrap();
        streams.set_enabled(1, true);
        streams.set_enabled(2, false);
        assert_eq!(ring.format(), f48);

        ring.push(&[1, 2]);
        assert!(streams.read(2, 4).is_empty());
        assert_eq!(streams.read(1, 2), vec![1, 2]);

        // Enabling stream 2 hands over the mic; stream 1 gets aligned silence.
        streams.set_enabled(2, true);
        assert_eq!(ring.format(), f16);
        assert_eq!(streams.read(1, 5), vec![0x00; 4]);
        ring.push(&[0x42]);
        assert_eq!(streams.read(2, 1), vec![0x42]);

        // Muting stream 2 returns u8 silence (0x80).
        streams.set_volume(2, true);
        assert_eq!(streams.read(2, 3), vec![0x80; 3]);

        // Closing stream 2 returns the mic to stream 1.
        streams.fini(2);
        assert_eq!(ring.format(), f48);
        ring.push(&[3, 4]);
        assert_eq!(streams.read(1, 2), vec![3, 4]);
    }

    #[tokio::test]
    async fn pacat_last_stderr_line_extracts_failure_reason() {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "echo 'first line' >&2; echo 'Stream error: No such entity' >&2; exit 1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.wait().await;
        let line = read_last_stderr_line(child.stderr.take()).await;
        assert_eq!(line.as_deref(), Some("Stream error: No such entity"));
    }
}
