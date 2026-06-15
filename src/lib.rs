//! `audioclient` — a Rust client for Android's native AudioFlinger
//! (`libaudioclient`), without the JVM and without AAudioService.
//!
//! It talks to AudioFlinger directly over binder
//! (`IAudioFlingerService.createTrack`/`createRecord` → `IAudioTrack`/`IAudioRecord`)
//! and drives the shared `audio_track_cblk_t` ring buffer in pure Rust. This is the
//! same wire path native `android::AudioTrack`/`AudioRecord` use — one level below the
//! Java `android.media.AudioTrack` (which needs the Java runtime) and beside AAudio's
//! `AAudioStream` (which adds an AAudioService control-plane hop).
//!
//! ## Reuse constraints (this is a platform-ABI crate, not a stable-API one)
//! - **Android-native only** — links rsbinder; off-android every call is a no-op.
//! - **Version-pinned ABI** — the AAudio AIDL transaction layout and the private
//!   `audio_track_cblk_t` struct are tied to the Android version. Valid across the API
//!   range the vendored AIDLs/struct match (target: API 33–35 / Android 13–15).
//! - **Privileged context** — AudioFlinger permission checks require a system uid /
//!   sepolicy domain the caller must already have.
//!
//! ## Status — device-verified (Android 15, wart `--no-art`)
//! Both planes work on real hardware:
//! - **Output** — `open_output` → `IAudioFlingerService.createTrack` → `getCblk` → mmap →
//!   [`cblk::ClientProxy`] → `start`/`write`; audible.
//! - **Capture** — `open_input` → `createRecord` → `IAudioRecord` (16-bit mic → f32) →
//!   the cblk ring; reads live PCM.
//! - **Data plane** — the `audio_track_cblk_t` ring proxy ([`cblk`]) at the real ABI
//!   offsets; unit-tested on desktop.
//!
//! Follow-ups: `pause`/`flush`, `get_timestamp` (clock model), per-track `set_volume`,
//! `set_output_device`, track-invalidation restore.

/// The `audio_track_cblk_t` shared-ring client proxy (AudioFlinger data plane).
pub mod cblk;

/// Output stream intent. The consumer maps its own notion of stream class
/// (media / voice-call / notification / alarm / game) to the Android audio
/// attributes here; this crate stays policy-free.
#[derive(Clone, Copy, Debug)]
pub struct OutputConfig {
    pub sample_rate: u32,
    pub channels: u32,
    /// `AUDIO_USAGE_*` (e.g. MEDIA=1, VOICE_COMMUNICATION=2).
    pub usage: i32,
    /// `AUDIO_CONTENT_TYPE_*` (e.g. MUSIC=2, SPEECH=1).
    pub content_type: i32,
    /// `AUDIO_OUTPUT_FLAG_*` bitmask. 0 = NONE (normal mixer); 0x8 = DEEP_BUFFER
    /// (POWER_SAVING — a mixer that wakes less often, so the client can write
    /// seconds ahead and sleep between refills); 0x4 = FAST.
    pub flags: i32,
    /// Requested ring size in frames (0 = server default, ~80 ms). A large value
    /// pairs with DEEP_BUFFER for low-power background playback.
    pub frame_count: u32,
}

/// Capture stream intent.
#[derive(Clone, Copy, Debug)]
pub struct InputConfig {
    pub sample_rate: u32,
    pub channels: u32,
    /// `AUDIO_SOURCE_*` (e.g. MIC=1, VOICE_COMMUNICATION=7).
    pub source: i32,
}

/// Opaque stream handle. `0` = invalid / failed.
pub type Handle = u32;

// ── Public API (Android = real backend; elsewhere = no-op) ───────────────────

/// Open an output (playback) stream. Returns a [`Handle`] (`0` on failure).
pub fn open_output(cfg: OutputConfig) -> Handle { imp::open_output(cfg) }
/// Push interleaved f32 PCM into the output ring; returns frames accepted.
pub fn write(track: Handle, pcm: &[f32]) -> usize { imp::write(track, pcm) }
/// Blocking variant of [`write`]: when the ring is full, wait on the cblk futex
/// (server-woken on drain) up to `timeout` instead of returning short. For a classic
/// synchronous producer; the non-blocking [`write`] + a self-paced pump is the wart path.
pub fn write_blocking(track: Handle, pcm: &[f32], timeout: core::time::Duration) -> usize {
    imp::write_blocking(track, pcm, timeout)
}
/// Open an input (capture) stream. Returns a [`Handle`] (`0` on failure).
pub fn open_input(cfg: InputConfig) -> Handle { imp::open_input(cfg) }
/// Pull up to `max_frames` of interleaved f32 PCM from the capture ring.
pub fn read(capture: Handle, max_frames: u32) -> Vec<f32> { imp::read(capture, max_frames) }
/// Blocking variant of [`read`]: when the ring is empty, wait on the cblk futex
/// (server-woken on capture) up to `timeout` instead of returning empty.
pub fn read_blocking(capture: Handle, max_frames: u32, timeout: core::time::Duration) -> Vec<f32> {
    imp::read_blocking(capture, max_frames, timeout)
}
/// Start the stream (begin pulling/pushing on the AudioFlinger MixerThread).
pub fn start(track: Handle) -> bool { imp::start(track) }
/// Stop the stream.
pub fn stop(track: Handle) -> bool { imp::stop(track) }
/// Output only: pause playback without discarding the ring (resume with [`start`],
/// position preserved). `false` for capture.
pub fn pause(track: Handle) -> bool { imp::pause(track) }
/// Output only: discard buffered data in the ring (seek/restart). `false` for capture.
pub fn flush(track: Handle) -> bool { imp::flush(track) }
/// Close + release the stream.
pub fn close(track: Handle) { imp::close(track) }
/// Per-track gain `0.0..=1.0` (`AudioTrack::setVolume`-equivalent) — bypasses the
/// policy stream-volume index.
pub fn set_volume(track: Handle, level: f32) { imp::set_volume(track, level) }
/// Re-route this track to a specific output device port at runtime
/// (`AudioTrack::setOutputDevice`-equivalent). `0` = unset (policy default).
pub fn set_output_device(track: Handle, port_id: i32) -> bool { imp::set_output_device(track, port_id) }
/// `(framePosition, nanoTime)` from `IAudioTrack.getTimestamp`, for the clock model.
pub fn get_timestamp(track: Handle) -> Option<(i64, i64)> { imp::get_timestamp(track) }
/// Frames currently buffered in the ring (output: written-not-consumed; input:
/// captured-not-read). `0` if invalid.
pub fn pending_frames(track: Handle) -> u32 { imp::pending_frames(track) }
/// The ring's total capacity in frames (the `frameCount` the server granted at
/// `open_output`/`open_input`). A pump must size its ring-fill target to this. `0` if invalid.
pub fn frame_count(track: Handle) -> u32 { imp::frame_count(track) }
/// XRUN telemetry from the cblk: `(underrun_frames, underrun_count)` the server bumps
/// for an output track (cumulative starved frames, distinct underrun events). `(0,0)` if
/// invalid or for capture. Quantifies playback glitches without log-grepping.
pub fn underruns(track: Handle) -> (u32, u32) { imp::underruns(track) }
/// System-level mic mute (`IAudioFlingerService.setMicMute`): the HAL stops capturing
/// (global — all record streams read silence).
pub fn set_mic_mute(muted: bool) { imp::set_mic_mute(muted) }
/// Diagnostic: send several `createTrack` request variants and log which one the
/// server accepts (isolates a rejected field). Temporary tooling; Android-only.
pub fn probe_matrix() { imp::probe_matrix() }

// ── Android backend ──────────────────────────────────────────────────────────
/// Generated AIDL bindings for the `IAudioFlingerService` closure
/// (`IAudioTrack`/`IAudioRecord`/`CreateTrack*`/`SharedFileRegion`).
#[cfg(target_os = "android")]
#[allow(warnings, clippy::all, dead_code)]
mod aidl {
    include!(concat!(env!("OUT_DIR"), "/audioflinger_bindings.rs"));
}

/// Control plane: `IAudioFlingerService.createTrack` → `getCblk` → mmap → [`cblk::ClientProxy`].
#[cfg(target_os = "android")]
mod track;

#[cfg(target_os = "android")]
mod imp {
    pub use super::track::*;
}

// ── Off-Android: no-op stubs so dependents compile cross-platform ────────────
#[cfg(not(target_os = "android"))]
mod imp {
    use super::*;
    pub fn open_output(_cfg: OutputConfig) -> Handle { 0 }
    pub fn write(_track: Handle, _pcm: &[f32]) -> usize { 0 }
    pub fn write_blocking(_track: Handle, _pcm: &[f32], _t: core::time::Duration) -> usize { 0 }
    pub fn open_input(_cfg: InputConfig) -> Handle { 0 }
    pub fn read(_capture: Handle, _max_frames: u32) -> Vec<f32> { Vec::new() }
    pub fn read_blocking(_capture: Handle, _max_frames: u32, _t: core::time::Duration) -> Vec<f32> { Vec::new() }
    pub fn start(_track: Handle) -> bool { false }
    pub fn stop(_track: Handle) -> bool { false }
    pub fn pause(_track: Handle) -> bool { false }
    pub fn flush(_track: Handle) -> bool { false }
    pub fn close(_track: Handle) {}
    pub fn set_volume(_track: Handle, _level: f32) {}
    pub fn set_output_device(_track: Handle, _port_id: i32) -> bool { false }
    pub fn get_timestamp(_track: Handle) -> Option<(i64, i64)> { None }
    pub fn pending_frames(_track: Handle) -> u32 { 0 }
    pub fn frame_count(_track: Handle) -> u32 { 0 }
    pub fn underruns(_track: Handle) -> (u32, u32) { (0, 0) }
    pub fn set_mic_mute(_muted: bool) {}
    pub fn probe_matrix() {}
}
