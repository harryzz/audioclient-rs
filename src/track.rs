//! Control plane: `IAudioFlingerService.createTrack` → `IAudioTrack.getCblk()` →
//! mmap the shared control block + buffer → drive it with [`crate::cblk::ClientProxy`].
//! Mirrors the field values native `AudioTrack::createTrack_l` sends
//! (frameworks/av/media/libaudioclient/AudioTrack.cpp).
//!
//! Status: device-verified under wart `--no-art`. Output (`createTrack` →
//! `IAudioTrack`) is audible; input (`createRecord` → `IAudioRecord`, 16-bit mic →
//! f32) reads live PCM. The capture response hands back the cblk + buffers regions
//! directly (no `getCblk` round-trip).

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::{Mutex, OnceLock};

use crate::cblk::{ClientProxy, CBLK_DISABLED, CBLK_INVALID};
use crate::{Handle, InputConfig, OutputConfig};

use crate::aidl::android::media::{
    AudioClient::AudioClient,
    AudioTimestampInternal::AudioTimestampInternal,
    CreateRecordRequest::CreateRecordRequest,
    CreateTrackRequest::CreateTrackRequest,
    IAudioFlingerService::IAudioFlingerService,
    IAudioRecord::IAudioRecord,
    IAudioTrack::IAudioTrack,
    IAudioTrackCallback::{BnAudioTrackCallback, IAudioTrackCallbackAsyncService},
    SharedFileRegion::SharedFileRegion,
};
use crate::aidl::android::media::audio::common::{
    AudioAttributes::AudioAttributes,
    AudioChannelLayout::AudioChannelLayout as ChannelLayout,
    AudioConfig::AudioConfig,
    AudioConfigBase::AudioConfigBase,
    AudioContentType::AudioContentType,
    AudioEncapsulationMode::AudioEncapsulationMode,
    AudioFormatDescription::AudioFormatDescription,
    AudioFormatType::AudioFormatType,
    AudioOffloadInfo::AudioOffloadInfo,
    AudioSource::AudioSource,
    AudioStreamType::AudioStreamType,
    AudioUsage::AudioUsage,
    PcmType::PcmType,
};

const AUDIO_SESSION_ALLOCATE: i32 = 0; // AUDIO_SESSION_ALLOCATE — server allocates a new session
                                       // (system/media/audio: == 0, NOT -1; -1 is a real
                                       // session id the server rejects with BAD_VALUE)

// ── Track registry ───────────────────────────────────────────────────────────

/// The per-stream binder — an output track or an input record (distinct AIDL ifaces
/// with different `start` signatures).
enum Endpoint {
    Out(rsbinder::Strong<dyn IAudioTrack>),
    In(rsbinder::Strong<dyn IAudioRecord>),
}

/// The stream's open params, retained so the track can be transparently re-created if
/// the server invalidates it (`CBLK_INVALID` — e.g. an output device/route change).
#[derive(Clone, Copy)]
enum Cfg {
    Out(OutputConfig),
    In(InputConfig),
}

/// One mmap'd shared region, kept alive (with its fd) for the stream's lifetime and
/// unmapped on drop. Output = one region (cblk + buffer contiguous). Capture = the
/// cblk region plus, when the server hands one back, a separate buffers region.
struct Mapping {
    addr: *mut libc::c_void,
    len: usize,
    _fd: OwnedFd,
}
impl Drop for Mapping {
    fn drop(&mut self) {
        if !self.addr.is_null() {
            unsafe { libc::munmap(self.addr, self.len) };
        }
    }
}

struct Track {
    _binder: Endpoint,
    _maps: Vec<Mapping>,
    proxy: ClientProxy,
    /// Capture wire format is 16-bit PCM (the mic input profile); `read` converts it
    /// to f32. Output tracks are f32 (`false`).
    read_i16: bool,
    /// Open params, for re-creating on server invalidation.
    cfg: Cfg,
    /// Whether `start` has been called (so a re-created track resumes).
    started: bool,
}
// SAFETY: the mmap pointers are stable for the Track's lifetime; access is serialized
// through the registry mutex + a single client thread (the AudioFlinger ring contract).
unsafe impl Send for Track {}

/// mmap a `SharedFileRegion` (fd + offset + size) read/write. Returns the base pointer
/// and the owning [`Mapping`] (munmaps + closes the fd on drop).
fn mmap_region(region: SharedFileRegion) -> Option<(*mut u8, Mapping)> {
    let size = region.r#size as usize;
    let offset = region.r#offset as i64;
    let fd: OwnedFd = region.r#fd?.into();
    // SAFETY: shared region from the server; mapped the same way AudioFlinger maps it.
    let addr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            offset,
        )
    };
    if addr == libc::MAP_FAILED {
        log::warn!("audioclient: mmap failed (size={size} off={offset})");
        return None;
    }
    Some((addr as *mut u8, Mapping { addr, len: size, _fd: fd }))
}

type Registry = Mutex<(u32, HashMap<u32, Track>)>;
fn registry() -> &'static Registry {
    static R: OnceLock<Registry> = OnceLock::new();
    R.get_or_init(|| Mutex::new((1, HashMap::new())))
}
fn insert(t: Track) -> Handle {
    let mut g = registry().lock().unwrap();
    let id = g.0;
    g.0 = g.0.wrapping_add(1).max(1);
    g.1.insert(id, t);
    id
}
fn with_proxy<R>(h: Handle, f: impl FnOnce(&mut ClientProxy) -> R) -> Option<R> {
    let mut g = registry().lock().ok()?;
    g.1.get_mut(&h).map(|t| f(&mut t.proxy))
}
fn with_endpoint<R>(h: Handle, f: impl FnOnce(&Endpoint) -> R) -> Option<R> {
    let g = registry().lock().ok()?;
    g.1.get(&h).map(|t| f(&t._binder))
}

// ── AudioFlinger service ───────────────────────────────────────────────────────

/// Ensure the binder ProcessState is initialized (idempotent). A host that already
/// manages binder will have done this; calling again is harmless.
fn ensure_binder() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if let Err(e) = rsbinder::ProcessState::init_default() {
            log::warn!("audioclient: ProcessState::init_default: {e:?}");
        }
        rsbinder::ProcessState::start_thread_pool();
    });
}

fn flinger() -> Option<rsbinder::Strong<dyn IAudioFlingerService>> {
    match rsbinder::hub::get_interface::<dyn IAudioFlingerService>("media.audio_flinger") {
        Ok(s) => Some(s),
        Err(e) => {
            log::warn!("audioclient: media.audio_flinger unavailable: {e:?}");
            None
        }
    }
}

// No-op IAudioTrackCallback (required, non-null in CreateTrackRequest; the server only
// calls it on codec-format changes, which we ignore).
struct NoopCallback;
impl rsbinder::Interface for NoopCallback {}
#[async_trait::async_trait]
impl IAudioTrackCallbackAsyncService for NoopCallback {
    async fn r#onCodecFormatChanged(&self, _audio_metadata: &[u8]) -> rsbinder::status::Result<()> {
        Ok(())
    }
}

// The Bn server (generated with async support) needs a BinderAsyncRuntime even though
// our callback never awaits. A shared current-thread tokio runtime, like the host's.
struct CbRuntime;
impl rsbinder::BinderAsyncRuntime for CbRuntime {
    fn block_on<F: std::future::Future>(&self, f: F) -> F::Output {
        static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        let rt = RT.get_or_init(|| {
            tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio rt")
        });
        rt.block_on(f)
    }
}

fn pcm_f32() -> AudioFormatDescription {
    AudioFormatDescription { r#type: AudioFormatType::PCM, r#pcm: PcmType::FLOAT_32_BIT, r#encoding: String::new() }
}
fn channel_layout(channels: u32) -> ChannelLayout {
    use crate::aidl::android::media::audio::common::AudioChannelLayout as cl;
    ChannelLayout::LayoutMask(if channels >= 2 { cl::LAYOUT_STEREO } else { cl::LAYOUT_MONO })
}
fn config_base(sample_rate: u32, channels: u32) -> AudioConfigBase {
    AudioConfigBase {
        r#sampleRate: sample_rate as i32,
        r#channelMask: channel_layout(channels),
        r#format: pcm_f32(),
    }
}
/// A *valid* AudioOffloadInfo. `AudioConfig`'s field is non-nullable and the server
/// always converts it; the rsbinder `Default` sets `streamType/usage/encapsulationMode
/// = INVALID`, which `aidl2legacy_AudioOffloadInfo` rejects (BAD_VALUE). We don't
/// offload, so any consistent valid value works.
fn offload_info(sample_rate: u32, channels: u32) -> AudioOffloadInfo {
    AudioOffloadInfo {
        r#base: config_base(sample_rate, channels),
        r#streamType: AudioStreamType::MUSIC,
        r#bitRatePerSecond: 0,
        r#durationUs: 0,
        r#hasVideo: false,
        r#isStreaming: true,
        r#bitWidth: 16,
        r#offloadBufferSize: 0,
        r#usage: AudioUsage::UNKNOWN,
        r#encapsulationMode: AudioEncapsulationMode::NONE,
        r#contentId: 0,
        r#syncId: 0,
    }
}

use crate::aidl::android::content::AttributionSourceState::AttributionSourceState;

/// Build a valid `AttributionSourceState` for the calling process. AudioFlinger's
/// `OpPlayAudioMonitor` mutes any track whose `attributionSource.packageName` is empty
/// (regardless of the app-op check), so a non-empty package is required to be audible.
/// uid/pid come from the running process; the server re-derives them for non-root
/// callers, and the package gates the OP_PLAY_AUDIO check (allowed by the wart shim
/// under --no-art).
fn attribution_source() -> AttributionSourceState {
    AttributionSourceState {
        r#uid: unsafe { libc::geteuid() } as i32,
        r#pid: unsafe { libc::getpid() },
        r#packageName: Some("android".to_string()),
        ..Default::default()
    }
}

// ── Public ops (delegated to from lib.rs `imp`) ────────────────────────────────

pub fn open_output(cfg: OutputConfig) -> Handle {
    ensure_binder();
    let Some(af) = flinger() else { return 0 };
    let channels = cfg.channels.max(1);
    let frame_size = (channels * 4) as usize; // PCM F32

    let req = CreateTrackRequest {
        r#attr: AudioAttributes {
            r#contentType: AudioContentType(cfg.content_type),
            r#usage: AudioUsage(cfg.usage),
            r#source: AudioSource::DEFAULT,
            r#flags: 0,
            r#tags: Vec::new(),
        },
        r#config: AudioConfig {
            r#base: config_base(cfg.sample_rate, channels),
            r#offloadInfo: offload_info(cfg.sample_rate, channels),
            r#frameCount: 0, // let the server pick the buffer size
        },
        r#clientInfo: AudioClient { r#clientTid: -1, r#attributionSource: attribution_source() },
        r#sharedBuffer: None,
        r#notificationsPerBuffer: 0,
        r#speed: 1.0,
        r#audioTrackCallback: Some(BnAudioTrackCallback::new_async_binder(NoopCallback, CbRuntime)),
        r#opPackageName: String::new(),
        r#flags: cfg.flags,                   // AUDIO_OUTPUT_FLAG_* (DEEP_BUFFER for low-power)
        r#frameCount: cfg.frame_count as i64, // requested ring size (0 = server default)
        r#notificationFrameCount: 0,
        r#selectedDeviceId: 0,
        r#sessionId: AUDIO_SESSION_ALLOCATE,
    };

    let resp = match af.r#createTrack(&req) {
        Ok(r) => r,
        Err(e) => { log::warn!("audioclient: createTrack failed: {e:?}"); return 0; }
    };
    let Some(binder) = resp.r#audioTrack else {
        log::warn!("audioclient: createTrack returned no IAudioTrack");
        return 0;
    };
    let frame_count = resp.r#frameCount as usize;
    if frame_count == 0 {
        log::warn!("audioclient: createTrack returned frameCount=0");
        return 0;
    }

    match map_track(binder, frame_count, frame_size, /*is_out=*/ true, Cfg::Out(cfg)) {
        Some(t) => {
            let h = insert(t);
            log::info!(
                "audioclient: output track {h} ready — frameCount={frame_count} rate={} ch={channels}",
                resp.r#sampleRate,
            );
            h
        }
        None => 0,
    }
}

/// Shared: getCblk → mmap → ClientProxy.
fn map_track(
    binder: rsbinder::Strong<dyn IAudioTrack>,
    frame_count: usize,
    frame_size: usize,
    is_out: bool,
    cfg: Cfg,
) -> Option<Track> {
    let region = match binder.r#getCblk() {
        Ok(Some(r)) => r,
        other => { log::warn!("audioclient: getCblk failed: {other:?}"); return None; }
    };
    let size = region.r#size as usize;
    // The buffer immediately follows the control block at a FIXED offset
    // (AudioTrack.cpp: `buffers = cblk + 1` == `cblk + sizeof(audio_track_cblk_t)`).
    // Do NOT derive the cblk size by subtracting frameCount*frameSize — the server's
    // ring may be larger than frameCount frames, which would mis-place every field.
    if size <= crate::cblk::CBLK_SIZE {
        log::warn!("audioclient: getCblk region ({size}) <= cblk ({})", crate::cblk::CBLK_SIZE);
        return None;
    }
    let (base, mapping) = mmap_region(region)?;
    let buffers = unsafe { base.add(crate::cblk::CBLK_SIZE) };
    let proxy = ClientProxy::new(base, crate::cblk::CBLK_SIZE, buffers, frame_count, frame_size, is_out);

    Some(Track { _binder: Endpoint::Out(binder), _maps: vec![mapping], proxy, read_i16: false, cfg, started: false })
}

pub fn write(track: Handle, pcm: &[f32]) -> usize {
    // f32 little-endian == native bytes on aarch64.
    let bytes = unsafe { std::slice::from_raw_parts(pcm.as_ptr() as *const u8, std::mem::size_of_val(pcm)) };
    let mut done = with_proxy(track, |p| p.write(bytes)).unwrap_or(0);

    // If the write stopped short because the server invalidated the track
    // (CBLK_INVALID — output route/device change) or disabled it after a sustained
    // underrun (CBLK_DISABLED), recover once and write the remainder.
    let fs = with_proxy(track, |p| p.frame_size()).unwrap_or(0);
    if fs != 0 && done < bytes.len() / fs {
        let flags = with_proxy(track, |p| p.flags_now()).unwrap_or(0);
        let recovered = if flags & CBLK_INVALID != 0 {
            restore(track)
        } else if flags & CBLK_DISABLED != 0 {
            start(track) // re-enable; the ring is intact
        } else {
            false
        };
        if recovered {
            done += with_proxy(track, |p| p.write(&bytes[done * fs..])).unwrap_or(0);
        }
    }
    done
}

/// Blocking output write: waits on the cblk futex when the ring is full (up to
/// `timeout`) instead of returning short, so a synchronous producer doesn't busy-poll.
/// Same one-shot invalidation/disabled recovery as [`write`]. Returns frames written.
/// (The wart pumps stay non-blocking — they pace themselves; this is for a classic
/// blocking-AudioTrack-style consumer.)
pub fn write_blocking(track: Handle, pcm: &[f32], timeout: std::time::Duration) -> usize {
    let bytes = unsafe { std::slice::from_raw_parts(pcm.as_ptr() as *const u8, std::mem::size_of_val(pcm)) };
    let mut done = with_proxy(track, |p| p.write_blocking(bytes, timeout)).unwrap_or(0);
    let fs = with_proxy(track, |p| p.frame_size()).unwrap_or(0);
    if fs != 0 && done < bytes.len() / fs {
        let flags = with_proxy(track, |p| p.flags_now()).unwrap_or(0);
        let recovered = if flags & CBLK_INVALID != 0 {
            restore(track)
        } else if flags & CBLK_DISABLED != 0 {
            start(track)
        } else {
            false
        };
        if recovered {
            done += with_proxy(track, |p| p.write_blocking(&bytes[done * fs..], timeout)).unwrap_or(0);
        }
    }
    done
}

pub fn open_input(cfg: InputConfig) -> Handle {
    ensure_binder();
    let Some(af) = flinger() else { return 0 };
    let channels = cfg.channels.max(1);
    let frame_size = (channels * 2) as usize; // PCM 16-bit (the mic input profile; F32
                                              // input is rejected — getInputForAttr -38)

    // 16-bit input config (sampleRate + input channel layout + PCM_16_BIT).
    let config = AudioConfigBase {
        r#sampleRate: cfg.sample_rate as i32,
        r#channelMask: channel_layout(channels),
        r#format: AudioFormatDescription {
            r#type: AudioFormatType::PCM,
            r#pcm: PcmType::INT_16_BIT,
            r#encoding: String::new(),
        },
    };

    // CreateRecordRequest mirrors createTrack but carries an `AudioConfigBase` (no
    // offloadInfo) and the *source* in the attributes; the response hands back the
    // cblk + buffers regions directly (no getCblk round-trip).
    let req = CreateRecordRequest {
        r#attr: AudioAttributes {
            r#contentType: AudioContentType::UNKNOWN,
            r#usage: AudioUsage::UNKNOWN,
            r#source: AudioSource(cfg.source), // AUDIO_SOURCE_* (MIC=1, VOICE_COMMUNICATION=7)
            r#flags: 0,
            r#tags: Vec::new(),
        },
        r#config: config,
        r#clientInfo: AudioClient { r#clientTid: -1, r#attributionSource: attribution_source() },
        r#riid: AUDIO_SESSION_ALLOCATE, // AUDIO_UNIQUE_ID_ALLOCATE == 0 (server allocates)
        r#maxSharedAudioHistoryMs: 0,
        r#flags: 0, // AUDIO_INPUT_FLAG_NONE
        r#frameCount: 0,
        r#notificationFrameCount: 0,
        r#selectedDeviceId: 0,
        r#sessionId: AUDIO_SESSION_ALLOCATE,
    };

    let resp = match af.r#createRecord(&req) {
        Ok(r) => r,
        Err(e) => { log::warn!("audioclient: createRecord failed: {e:?}"); return 0; }
    };
    let Some(record) = resp.r#audioRecord else {
        log::warn!("audioclient: createRecord returned no IAudioRecord");
        return 0;
    };
    let frame_count = resp.r#frameCount as usize;
    if frame_count == 0 {
        log::warn!("audioclient: createRecord returned frameCount=0");
        return 0;
    }
    let Some(cblk_region) = resp.r#cblk else {
        log::warn!("audioclient: createRecord returned no cblk region");
        return 0;
    };
    let Some((cblk_base, cblk_map)) = mmap_region(cblk_region) else { return 0 };
    let mut maps = vec![cblk_map];
    // The capture buffer is a *separate* region; when the server omits it, it sits
    // immediately after the control block (AudioRecord.cpp: `buffers = cblk + 1`).
    let buffers = match resp.r#buffers {
        Some(buf_region) => match mmap_region(buf_region) {
            Some((b, m)) => { maps.push(m); b }
            None => return 0,
        },
        None => unsafe { cblk_base.add(crate::cblk::CBLK_SIZE) },
    };
    let proxy = ClientProxy::new(
        cblk_base, crate::cblk::CBLK_SIZE, buffers, frame_count, frame_size, /*is_out=*/ false,
    );
    let h = insert(Track {
        _binder: Endpoint::In(record), _maps: maps, proxy, read_i16: true,
        cfg: Cfg::In(cfg), started: false,
    });
    log::info!(
        "audioclient: input record {h} ready — frameCount={frame_count} rate={} ch={channels} source={}",
        resp.r#sampleRate, cfg.source,
    );
    h
}

pub fn read(capture: Handle, max_frames: u32) -> Vec<f32> {
    let mut g = match registry().lock() {
        Ok(g) => g,
        Err(_) => return Vec::new(),
    };
    let Some(t) = g.1.get_mut(&capture) else { return Vec::new() };
    let read_i16 = t.read_i16;
    let fs = t.proxy.frame_size();
    let mut bytes = vec![0u8; max_frames as usize * fs];
    let frames = t.proxy.read(&mut bytes, max_frames as usize);
    let invalid = t.proxy.flags_now() & CBLK_INVALID != 0;
    drop(g);

    // Server invalidated the record (mic device/route change) — re-create it so the
    // next read uses a fresh ring.
    if invalid {
        restore(capture);
    }

    let n_bytes = frames * fs;
    if read_i16 {
        // 16-bit PCM wire → f32 in [-1, 1].
        let n = n_bytes / 2;
        let mut out = vec![0f32; n];
        for (i, o) in out.iter_mut().enumerate() {
            *o = i16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]) as f32 / 32768.0;
        }
        out
    } else {
        let n = n_bytes / 4;
        let mut out = vec![0f32; n];
        // f32 little-endian == native bytes on aarch64.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.as_mut_ptr() as *mut u8, n * 4);
        }
        out
    }
}

/// Blocking input read: waits on the cblk futex when the ring is empty (up to
/// `timeout`) instead of returning empty, so a synchronous consumer doesn't busy-poll.
/// Same i16→f32 conversion + invalidation recovery as [`read`].
pub fn read_blocking(capture: Handle, max_frames: u32, timeout: std::time::Duration) -> Vec<f32> {
    let mut g = match registry().lock() {
        Ok(g) => g,
        Err(_) => return Vec::new(),
    };
    let Some(t) = g.1.get_mut(&capture) else { return Vec::new() };
    let read_i16 = t.read_i16;
    let fs = t.proxy.frame_size();
    let mut bytes = vec![0u8; max_frames as usize * fs];
    let frames = t.proxy.read_blocking(&mut bytes, max_frames as usize, timeout);
    let invalid = t.proxy.flags_now() & CBLK_INVALID != 0;
    drop(g);

    if invalid {
        restore(capture);
    }

    let n_bytes = frames * fs;
    if read_i16 {
        let n = n_bytes / 2;
        let mut out = vec![0f32; n];
        for (i, o) in out.iter_mut().enumerate() {
            *o = i16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]) as f32 / 32768.0;
        }
        out
    } else {
        let n = n_bytes / 4;
        let mut out = vec![0f32; n];
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.as_mut_ptr() as *mut u8, n * 4);
        }
        out
    }
}

pub fn start(track: Handle) -> bool {
    let Some(mut g) = registry().lock().ok() else { return false };
    let Some(t) = g.1.get_mut(&track) else { return false };
    let ok = match &t._binder {
        Endpoint::Out(b) => match b.r#start() {
            Ok(0) => true,
            other => { log::warn!("audioclient: IAudioTrack.start {other:?}"); false }
        },
        // IAudioRecord.start(syncEvent, triggerSession): SYNC_EVENT_NONE=0,
        // AUDIO_SESSION_NONE=0 — a plain (non-synchronized) capture start.
        Endpoint::In(b) => match b.r#start(0, 0) {
            Ok(()) => true,
            Err(e) => { log::warn!("audioclient: IAudioRecord.start {e:?}"); false }
        },
    };
    if ok {
        t.started = true;
    }
    ok
}

pub fn stop(track: Handle) -> bool {
    with_endpoint(track, |e| match e {
        Endpoint::Out(b) => b.r#stop().is_ok(),
        Endpoint::In(b) => b.r#stop().is_ok(),
    })
    .unwrap_or(false)
}

/// Output only: pause playback without discarding the ring (resume with `start`,
/// position preserved). No-op for capture.
pub fn pause(track: Handle) -> bool {
    with_endpoint(track, |e| match e {
        Endpoint::Out(b) => b.r#pause().is_ok(),
        Endpoint::In(_) => false,
    })
    .unwrap_or(false)
}

/// Output only: discard the buffered data in the ring (seek/restart). No-op for capture.
pub fn flush(track: Handle) -> bool {
    with_endpoint(track, |e| match e {
        Endpoint::Out(b) => b.r#flush().is_ok(),
        Endpoint::In(_) => false,
    })
    .unwrap_or(false)
}

pub fn close(track: Handle) {
    // Drop removes the registry entry (munmap); IAudioTrack binder releases on drop.
    let removed = registry().lock().ok().and_then(|mut g| g.1.remove(&track));
    drop(removed);
}

/// Re-create a track the server invalidated (`CBLK_INVALID` — e.g. an output
/// device/route change or an audioserver restart). Re-opens with the same config and
/// swaps the fresh binder/mappings/proxy into the existing handle (so the caller's
/// handle stays valid), then resumes if it was playing.
fn restore(handle: Handle) -> bool {
    let (cfg, started) = match registry().lock() {
        Ok(g) => match g.1.get(&handle) {
            Some(t) => (t.cfg, t.started),
            None => return false,
        },
        Err(_) => return false,
    };
    // Re-open (fresh handle) outside the lock, then move its guts into the old handle.
    let new_h = match cfg {
        Cfg::Out(c) => open_output(c),
        Cfg::In(c) => open_input(c),
    };
    if new_h == 0 {
        log::warn!("audioclient: restore({handle}) re-open failed");
        return false;
    }
    {
        let Some(mut g) = registry().lock().ok() else { return false };
        let Some(fresh) = g.1.remove(&new_h) else { return false };
        match g.1.get_mut(&handle) {
            Some(t) => {
                t._binder = fresh._binder;
                t._maps = fresh._maps;
                t.proxy = fresh.proxy;
                t.read_i16 = fresh.read_i16;
            }
            None => return false,
        }
    }
    log::info!("audioclient: restored track {handle} after invalidation");
    if started {
        start(handle);
    }
    true
}

pub fn set_volume(track: Handle, level: f32) {
    with_proxy(track, |p| p.set_volume(level));
}

pub fn pending_frames(track: Handle) -> u32 {
    with_proxy(track, |p| p.pending_frames()).unwrap_or(0)
}

/// The ring's total capacity in frames (`frameCount` the server granted). A host-side
/// jitter buffer/pump must size its fill target to this — the AudioFlinger mixer pulls
/// in ~half-ring (`notificationFrames`) chunks and removes the track on a sustained
/// underrun, so keeping the ring only fractionally full guarantees removal. `0` if invalid.
pub fn frame_count(track: Handle) -> u32 {
    with_proxy(track, |p| p.frame_count() as u32).unwrap_or(0)
}

/// XRUN telemetry the server keeps in the cblk: `(underrun_frames, underrun_count)` —
/// cumulative frames the mixer wanted but the client hadn't supplied, and distinct
/// underrun occurrences. Output tracks only; `(0, 0)` if invalid. Lets a consumer
/// quantify playback glitches (vs grepping `out_write underrun` from logcat).
pub fn underruns(track: Handle) -> (u32, u32) {
    with_proxy(track, |p| p.underruns()).unwrap_or((0, 0))
}

/// System-level microphone mute (`IAudioFlingerService.setMicMute`) — the HAL stops
/// capturing (all record streams read silence). Global, not per-track; the phone-call
/// mute semantic.
pub fn set_mic_mute(muted: bool) {
    ensure_binder();
    if let Some(af) = flinger() {
        if let Err(e) = af.r#setMicMute(muted) {
            log::warn!("audioclient: setMicMute({muted}) failed: {e:?}");
        }
    }
}

pub fn set_output_device(_track: Handle, _port_id: i32) -> bool {
    // TODO: IAudioFlingerService has no per-track setOutputDevice; route via
    // IAudioPolicyService (host policy path) instead.
    false
}

/// CLOCK_MONOTONIC now, in ns (the timebase AudioFlinger timestamps use).
fn monotonic_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: writing a valid timespec; CLOCK_MONOTONIC always succeeds.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64
}

/// `(framePosition, nanoTime)` for the clock model (A/V sync / latency).
///
/// `IAudioTrack.getTimestamp` only answers for offloaded/direct tracks; normal mixed
/// tracks return `INVALID_OPERATION`, and their position lives in the shared control
/// block (`mServer` = frames the server has consumed/produced). We try the binder
/// timestamp first (offload), then fall back to the cblk position paired with the
/// monotonic clock — the same source the framework reads for normal tracks.
pub fn get_timestamp(track: Handle) -> Option<(i64, i64)> {
    let g = registry().lock().ok()?;
    let t = g.1.get(&track)?;
    if let Endpoint::Out(b) = &t._binder {
        let mut ts = AudioTimestampInternal::default();
        if let Ok(0) = b.r#getTimestamp(&mut ts) {
            return Some((ts.r#position, ts.r#sec * 1_000_000_000 + ts.r#nsec as i64));
        }
    }
    Some((t.proxy.server_frames() as i64, monotonic_ns()))
}

/// Diagnostic: send several `CreateTrackRequest` variants and log which one stops
/// returning the silent server-side `BAD_VALUE`, to isolate the offending field.
/// (audioserver's `createTrack` rejects the request before any of its own logging
/// fires, so the field can't be found from logcat — this binary-searches it.)
pub fn probe_matrix() {
    ensure_binder();
    log::warn!(
        "matrix: rsbinder android_sdk_version={} (sdk_at_least(30)={}) — gates the \
         post-binder stability int32 in writeStrongBinder",
        rsbinder::get_android_sdk_version(),
        rsbinder::sdk_at_least(30),
    );
    let Some(af) = flinger() else { log::warn!("matrix: media.audio_flinger unavailable"); return };
    let sr = 48_000u32;
    let ch = 2u32;
    let uid = unsafe { libc::geteuid() } as i32;
    let pid = unsafe { libc::getpid() } as i32;

    let fmt_f32 = || AudioFormatDescription {
        r#type: AudioFormatType::PCM, r#pcm: PcmType::FLOAT_32_BIT, r#encoding: String::new(),
    };
    let fmt_i16 = || AudioFormatDescription {
        r#type: AudioFormatType::PCM, r#pcm: PcmType::INT_16_BIT, r#encoding: String::new(),
    };

    let mk = |variant: &str| -> CreateTrackRequest {
        let mut r = CreateTrackRequest {
            r#attr: AudioAttributes {
                r#contentType: AudioContentType(2),
                r#usage: AudioUsage(1),
                r#source: AudioSource::DEFAULT,
                r#flags: 0,
                r#tags: Vec::new(),
            },
            r#config: AudioConfig {
                r#base: config_base(sr, ch),
                r#offloadInfo: offload_info(sr, ch),
                r#frameCount: 0,
            },
            r#clientInfo: AudioClient { r#clientTid: -1, r#attributionSource: attribution_source() },
            r#sharedBuffer: None,
            r#notificationsPerBuffer: 0,
            r#speed: 1.0,
            r#audioTrackCallback: Some(BnAudioTrackCallback::new_async_binder(NoopCallback, CbRuntime)),
            r#opPackageName: String::new(),
            r#flags: 0,
            r#frameCount: 0,
            r#notificationFrameCount: 0,
            r#selectedDeviceId: 0,
            r#sessionId: AUDIO_SESSION_ALLOCATE,
        };
        match variant {
            "baseline" => {}
            "clientTid-1" => { r.r#clientInfo.r#clientTid = -1; }
            "attrSource" => {
                r.r#clientInfo.r#clientTid = -1;
                let _ = (uid, pid);
            }
            "opPackage" => { r.r#opPackageName = "android".to_string(); }
            "i16" => {
                r.r#config.r#base.r#format = fmt_i16();
                r.r#config.r#offloadInfo.r#base.r#format = fmt_i16();
            }
            "fast" => { r.r#flags = 4; /* AUDIO_OUTPUT_FLAG_FAST */ }
            "cb-none" => { r.r#audioTrackCallback = None; }
            "tags1" => { r.r#attr.r#tags = vec!["AB".to_string()]; let _ = fmt_f32(); }
            _ => {}
        }
        r
    };

    // Hexdump the serialized request (cb-none = deterministic, no binder pointer
    // noise) so it can be diffed byte-for-byte against the device's own libaudioclient
    // serialization. Logs data_size + object table + hex.
    for dump in ["cb-none", "baseline"] {
        let req = mk(dump);
        let mut p = rsbinder::Parcel::new();
        match p.write(&req) {
            Ok(()) => {
                let n = p.data_size();
                let bytes = unsafe { std::slice::from_raw_parts(p.as_ptr(), n) };
                let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join("");
                log::warn!("hexdump[{dump}]: data_size={n}");
                // chunk the hex so logcat doesn't truncate
                for (i, c) in hex.as_bytes().chunks(160).enumerate() {
                    log::warn!("hex[{dump}]#{i}: {}", std::str::from_utf8(c).unwrap());
                }
            }
            Err(e) => log::warn!("hexdump[{dump}]: serialize ERR {e:?}"),
        }
    }

    for v in ["baseline", "cb-none", "tags1", "clientTid-1", "attrSource", "opPackage", "i16", "fast"] {
        let req = mk(v);
        match af.r#createTrack(&req) {
            Ok(resp) => log::warn!(
                "matrix[{v}]: OK — frameCount={} sampleRate={} hasTrack={}",
                resp.r#frameCount, resp.r#sampleRate, resp.r#audioTrack.is_some(),
            ),
            Err(e) => log::warn!("matrix[{v}]: ERR {e:?}"),
        }
    }
}
