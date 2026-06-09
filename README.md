# audioclient-rs

Rust client for Android's **native AudioFlinger** (`libaudioclient`) — `AudioTrack` /
`AudioRecord` over binder, **no AAudioService, no JVM**. Library name: `audioclient`.

It calls `IAudioFlingerService.createTrack`/`createRecord` → `IAudioTrack`/`IAudioRecord`
and drives the shared `audio_track_cblk_t` ring directly — the same wire path native
`android::AudioTrack` uses, one level below Java `android.media.AudioTrack` (which needs the
Java runtime) and beside AAudio's `AAudioStream` (which adds an AAudioService control-plane hop).

> **Status: WORKING — device-verified (Android 15, wart `--no-art`, Pixel 2 XL).**
> Both planes run on real hardware: output (`createTrack` → cblk ring → `write`, audible)
> and capture (`createRecord` → `IAudioRecord`, live mic). It is the default audio backend
> in wart-host and has been validated end-to-end on a live Signal call (playback + mic +
> routing + mute + proximity). See the tiered roadmap below for what's done vs open.

## Reuse constraints (platform-ABI crate, not a stable-API one)
- **Android-native only** (links rsbinder); off-android every call is a no-op.
- **Version-pinned ABI** — the AAudio AIDL layout + the private `audio_track_cblk_t` struct
  are Android-version-specific. Target: API 33–35 (Android 13–15).
- **Privileged context** — AudioFlinger permission checks need a system uid / sepolicy domain.

## AIDL vendoring
`build.rs` codegens the `IAudioFlingerService` closure from the AIDLs committed under `./aidl/`,
so the crate builds self-contained out of the box. To refresh that closure against a different
AOSP version, run `./vendor-aidl.sh <aosp-root>` (the AOSP version **must match the target
device's audioserver**) and commit the updated `./aidl/`. The minimal stand-in stubs under
`./aidl/aidl-stubs/` (for framework types not shipped in the AOSP AIDL trees) are crate-owned
and not refreshed by the script.

## Tiered roadmap

The feature ladder, grounded in the real `libaudioclient` surface (the binder interfaces +
the `audio_track_cblk_t` data plane). The crate is a **per-track/record data-plane client**;
audio *policy* (volume indices, mode, routing, ports) is deliberately kept out — in wart it
lives in the host's `IAudioPolicyService` path (`audio_policy_impl.rs`). Status as of
2026-06-09.

### Tier 1 — core per-track/record data plane ✅ COMPLETE
- **Capture** — `createRecord` → `IAudioRecord` + cblk(`is_out=false`); `open_input`/`read`
  (16-bit mic → f32). ✅ device-verified. *Open:* `getActiveMicrophones`,
  `setPreferredMicrophoneDirection`/`FieldDimension` (beam/zoom), `shareAudioHistory`.
- **Transport** — `pause`/`flush` (`IAudioTrack`). ✅
- **Clock** — `get_timestamp`. ✅ via cblk `mServer` + `CLOCK_MONOTONIC` (`IAudioTrack.getTimestamp`
  is offload-only — returns `-38 INVALID_OPERATION` for normal mixed tracks).
- **Per-track volume** — `set_volume` via cblk `mVolumeLR` (`gain_from_float`, unity `0xE000`,
  no binder). ✅ *Open:* `applyVolumeShaper` (ramps/fades/ducking).

### Tier 2 — media-framework features ⏸ POSTPONED (stays on the roadmap)
> Deferred by decision: these serve a media-player app (Spotify-like) that doesn't exist
> yet. The cblk telemetry below is done; the rest is picked up when a media consumer
> actually needs it — not built speculatively. (VoIP, the other driver, is complete.)

- `setPlaybackRateParameters` (speed + pitch/time-stretch) — playback speed/podcasts. ⏳
- **cblk telemetry** — `pending_frames` (rear−front) ✅, `frame_count` (ring capacity) ✅,
  **`underruns()` → `(mUnderrunFrames, mUnderrunCount)` ✅** (XRUN metrics; quantifies playback
  glitches without grepping HAL `out_write underrun`. wart's output pump logs them per track —
  device-verified `xrun_frames=0` while the jitter buffer keeps the ring full).
- Dynamic sample rate (cblk `mSampleRate`) — resampling. ⏳
- `getDualMonoMode`/`setDualMonoMode`, `setAudioDescriptionMixLevel` — accessibility. ⏳
- `selectPresentation` — MPEG-H/AC-4 presentation selection. ⏳

### Tier 3 — robustness (long-lived streams) ✅ COMPLETE
- **Track-invalidation restore** — `CBLK_INVALID` → re-`createTrack` + re-mmap + swap into the
  same handle; `CBLK_DISABLED` → re-start. ✅
- **Host-side jitter buffer** — frameCount-sized pump that keeps the call-output ring full
  (sizing the fill target to the *real* `frameCount`, not a fixed count, is what avoids the
  `BUFFER TIMEOUT` track-removal that froze the ring). ✅ *Lives in wart-host `audio_impl.rs`,
  not this crate — but it's the call-output robustness layer on top of this data plane.*
- **Blocking I/O via cblk `mFutex`** ✅ — `obtain_buffer_blocking` + `write_blocking`/
  `read_blocking`: when the ring is full (output) or empty (input) the client `FUTEX_WAIT`s
  on `mFutex` (the shared, cross-process futex — `mClientInServer` is false for
  AudioTrack/AudioRecord) and the server wakes it on drain/fill, instead of busy-polling.
  Device-verified: 4.00 s of audio blocking-written in 3.87 s wall-clock (futex-paced, not
  instant). The wart pumps deliberately stay non-blocking (they pace themselves); this is the
  classic-AudioTrack synchronous path for other consumers.
- `IAudioTrackCallback.onCodecFormatChanged` — **N/A by design**: it only fires for
  offload/direct tracks (the codec runs in the DSP and can change format mid-stream). This
  crate opens normal *mixed PCM* tracks, which the AudioFlinger mixer decodes — the server
  never raises the callback, so there is nothing to handle. Revisit only if offload playback
  is ever added.

### Tier 4 — effects (VoIP quality) ✅ AEC/NS done (call quality)
- **AEC + NS for calls** ✅ — opening capture with `AUDIO_SOURCE_VOICE_COMMUNICATION` (the
  consumer's call/voice source) makes the device's `audio_effects.xml` `<preprocess>` map
  auto-attach + enable the platform Acoustic Echo Canceler + Noise Suppression on the record
  session — no manual `createEffect` needed. Device-verified (dumpsys shows both effects
  enabled; echo-reference wired). The consumer just picks the voice source; the crate's
  `open_input` already passes it through. *(In wart, the capture-drain pump in `audio_impl.rs`
  keeps the small voip ring from overflowing — the input-side robustness layer.)*
- `createEffect`/`queryEffect`/`getEffectDescriptor`/`attachAuxEffect` — explicit effect
  attach (AGC, or reverb/EQ aux for media; manual AEC where the source preset isn't enough). ⏳
- Related: capture `VOICE_COMMUNICATION`/AEC **source** (needs a WIT signal from the guest). ⏳

### Deliberately OUT — policy (host `IAudioPolicyService` path)
- `setStreamVolume`/`setMasterVolume`/`setMode`/`setVoiceVolume`, routing/ports — stay policy.
- `set_output_device` — **stub** (returns `false`); per-track routing is done host-side via
  `setDevicesRoleForStrategy`. Consistent with "policy is out."
- ⚠️ **Avoid `setMode`/`setPhoneState`** — crashes audioserver under wart `--no-art` (task 97).
- **Deviation:** `set_mic_mute` (`IAudioFlingerService.setMicMute`) *is* in the crate — a global
  HAL-level knob kept as the capture-mute primitive (the analog to the routing strategy). The
  one boundary exception.
- Cross-cutting: `attribution_source()` should derive uid/package from the calling guest, not
  the `"android"`/`geteuid()` default. ⏳

**Net:** Tiers 1 & 3 complete; Tier 4 AEC/NS done (calls). Tier 2 (media-player polish:
playback rate, resample, dual-mono, presentation) is **postponed** — kept on the roadmap,
picked up when a media app needs it — along with the explicit-effect leftovers (AGC / EQ aux).
Nothing open blocks calls or basic media playback.
