# audioclient-rs

Rust client for Android's **native AudioFlinger** (`libaudioclient`) — `AudioTrack` /
`AudioRecord` over binder, **no AAudioService, no JVM**. Library name: `audioclient`.

It calls `IAudioFlingerService.createTrack`/`createRecord` → `IAudioTrack`/`IAudioRecord`
and drives the shared `audio_track_cblk_t` ring directly — the same wire path native
`android::AudioTrack` uses, one level below Java `android.media.AudioTrack` (which needs the
Java runtime) and beside AAudio's `AAudioStream` (which adds an AAudioService control-plane hop).

> **Status: SCAFFOLD.** Public API + binder/codegen wiring are in place; the AudioFlinger
> client and the `audio_track_cblk_t` proxy are `TODO`. On Android the calls warn + no-op for now.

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
