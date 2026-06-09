//! The `audio_track_cblk_t` shared-memory ring proxy — the client side of
//! AudioFlinger's data plane (what native `AudioTrack`/`AudioRecord` drive),
//! ported from AOSP `frameworks/av`:
//!   - `include/private/media/AudioTrackShared.h` (the `audio_track_cblk_t` layout)
//!   - `media/libaudioclient/AudioTrackShared.cpp` (`ClientProxy::obtain/releaseBuffer`)
//!
//! ## Layout robustness
//! The real `audio_track_cblk_t` embeds version-specific C++ types
//! (`SingleStateQueue<...>::Shared`, `std::atomic`, minifloat), so its field offsets
//! aren't stable to hand-mirror. We avoid that: we only touch the fields we need and
//! anchor them to *stable* positions —
//!   - **head** (fixed): `mServer` @ 0, `mFutex` @ 8;
//!   - **tail** (anchored to the END of the block): `mBufferSizeInFrames`,
//!     `mStartThresholdInFrames`, `mFlags`, `mState`, then the 32-byte `u` union —
//!     which is always the last member.
//! The control-block size is computed by the caller at runtime
//! (`getCblk` region size − `frameCount·frameSize`, since `buffers = cblk + 1`),
//! sidestepping the queue layout. Pinned to API 33–35 (the tail field order).

use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

// ── audio_track_cblk_t::mFlags bits (AudioTrackShared.h) ─────────────────────
pub const CBLK_UNDERRUN: i32 = 0x01; // server: output underrun
pub const CBLK_INVALID: i32 = 0x04; // server invalidated the track → re-create
pub const CBLK_DISABLED: i32 = 0x08; // server disabled the track after underrun → re-start
pub const CBLK_OVERRUN: i32 = 0x100; // server: input overrun
// mFutex event flag: the server (or binderDied/interrupt) ORs this bit in and wakes
// a client blocked in FUTEX_WAIT; the client clears it before waiting (AudioTrackShared.h).
pub const CBLK_FUTEX_WAKE: i32 = 1;

// ── `audio_track_cblk_t` field offsets (API 33–35 ABI) ───────────────────────
// These are the *real* `offsetof()` values of the device's `audio_track_cblk_t`
// (the union `u` is NOT 32 bytes — `AudioTrackSharedStatic` makes it 48 — so the
// fields can't be anchored to the block end). The struct is fixed for the API
// range this crate targets; treat these as the single ABI source of truth. The
// data buffer immediately follows the struct at `cblk + CBLK_SIZE` (`buffers =
// cblk + 1`), independent of how the kernel sized the shared region.
pub(crate) const CBLK_SIZE: usize = 232; // sizeof(audio_track_cblk_t)
const OFF_SERVER: usize = 0; // mServer (u32)
const OFF_VOLUME_LR: usize = 16; // mVolumeLR (gain_minifloat_packed_t, u32; (right<<16)|left)
const OFF_FUTEX: usize = 8; // mFutex (i32) — event flag for blocking obtain (FUTEX_WAIT)
const OFF_BUFFER_SIZE: usize = 168; // mBufferSizeInFrames (u32)
const OFF_FLAGS: usize = 176; // mFlags (i32)
#[allow(dead_code)]
const OFF_STATE: usize = 180; // mState (atomic i32)
const OFF_FRONT: usize = 184; // u.mStreaming.mFront (i32) — consumer cursor
const OFF_REAR: usize = 188; // u.mStreaming.mRear (i32)  — producer cursor
// u.mStreaming continues with mFlush(192), mStop(196), then the XRUN counters the
// server (mixer) bumps — both consecutive u32 (AudioTrackShared.h, ABI-confirmed).
const OFF_UNDERRUN_FRAMES: usize = 200; // u.mStreaming.mUnderrunFrames — frames the server wanted but the client hadn't provided
const OFF_UNDERRUN_COUNT: usize = 204; // u.mStreaming.mUnderrunCount — distinct underrun occurrences

/// Why `obtain_buffer` returned no buffer. Mirrors the relevant `ClientProxy`
/// status codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObtainError {
    /// No space (output) / no data (input) right now. Try again later.
    WouldBlock,
    /// Server invalidated the track (`CBLK_INVALID`) or died — re-create it.
    DeadObject,
    /// Server disabled the track after sustained underrun (`CBLK_DISABLED`) — re-start it.
    NotEnoughData,
    /// Shared-memory control block is corrupt — proxy is now shut down.
    NoInit,
}

/// A contiguous run of frames obtained from the ring (writable for output,
/// readable for input). `raw` points into the shared buffer.
#[derive(Debug)]
pub struct Buffer {
    pub frames: usize,
    pub raw: *mut u8,
    /// Additional non-contiguous frames available after the wrap.
    pub non_contig: usize,
}

/// Client-side proxy over one `audio_track_cblk_t` + its data buffer.
/// Not multi-thread safe within a side (matches the C++ `ClientProxy`).
pub struct ClientProxy {
    cblk: *mut u8,
    cblk_size: usize,
    buffers: *mut u8,
    frame_count: usize,
    frame_size: usize,
    frame_count_p2: usize, // roundup(frame_count) — the ring's power-of-2 modulus
    is_out: bool,
    unreleased: usize,
    shutdown: bool,
}

// SAFETY: the raw pointers reference an mmap owned elsewhere and stable for the
// proxy's lifetime; cross-process access to the counters is the AAudio/AudioFlinger
// shared-ring contract. The caller serializes access (one proxy, one client thread).
unsafe impl Send for ClientProxy {}

impl ClientProxy {
    /// `cblk` = mapped control block; `cblk_size` = its byte size
    /// (`getCblk` region size − `frame_count·frame_size`); `buffers` = `cblk + cblk_size`.
    pub fn new(
        cblk: *mut u8,
        cblk_size: usize,
        buffers: *mut u8,
        frame_count: usize,
        frame_size: usize,
        is_out: bool,
    ) -> Self {
        debug_assert!(cblk_size >= CBLK_SIZE, "control block smaller than the ABI struct");
        // The server initializes mBufferSizeInFrames; the C++ ClientProxy ctor does
        // NOT write it. We read it in obtain_buffer (with a frameCount fallback).
        ClientProxy {
            cblk,
            cblk_size,
            buffers,
            frame_count,
            frame_size,
            frame_count_p2: roundup(frame_count),
            is_out,
            unreleased: 0,
            shutdown: false,
        }
    }

    pub fn frame_count(&self) -> usize { self.frame_count }
    pub fn frame_size(&self) -> usize { self.frame_size }
    pub fn is_out(&self) -> bool { self.is_out }
    pub fn is_shutdown(&self) -> bool { self.shutdown }

    fn at_i32(&self, off: usize) -> &AtomicI32 {
        unsafe { &*(self.cblk.add(off) as *const AtomicI32) }
    }
    fn at_u32(&self, off: usize) -> &AtomicU32 {
        unsafe { &*(self.cblk.add(off) as *const AtomicU32) }
    }
    fn front(&self) -> &AtomicI32 { self.at_i32(OFF_FRONT) }
    fn rear(&self) -> &AtomicI32 { self.at_i32(OFF_REAR) }
    fn flags(&self) -> &AtomicI32 { self.at_i32(OFF_FLAGS) }
    fn buffer_size(&self) -> &AtomicU32 { self.at_u32(OFF_BUFFER_SIZE) }

    /// `mServer` — the server's progress counter ("for entertainment only").
    pub fn server_frames(&self) -> u32 { self.at_u32(OFF_SERVER).load(Ordering::Acquire) }

    /// Current control-block flags (`CBLK_*`).
    pub fn flags_now(&self) -> i32 { self.flags().load(Ordering::Acquire) }

    /// XRUN telemetry the server maintains in the cblk: `(underrun_frames,
    /// underrun_count)` — cumulative frames the mixer wanted but the client hadn't
    /// provided, and the number of distinct underrun occurrences. Output tracks only
    /// (the server is the consumer); meaningless/zero for capture.
    pub fn underruns(&self) -> (u32, u32) {
        (
            self.at_u32(OFF_UNDERRUN_FRAMES).load(Ordering::Acquire),
            self.at_u32(OFF_UNDERRUN_COUNT).load(Ordering::Acquire),
        )
    }

    /// Frames currently buffered in the ring (`rear − front`): for output, written but
    /// not yet consumed by the mixer; for input, captured but not yet read. `0` if the
    /// counters look corrupt.
    pub fn pending_frames(&self) -> u32 {
        let front = self.front().load(Ordering::Acquire);
        let rear = self.rear().load(Ordering::Acquire);
        let filled = rear.wrapping_sub(front);
        if (0..=self.frame_count as i32).contains(&filled) { filled as u32 } else { 0 }
    }

    /// Per-track gain `0.0..=1.0` written straight into the cblk `mVolumeLR`
    /// (`AudioTrackClientProxy::setVolumeLR` — the field the MixerThread reads;
    /// no binder call). Output only; the mixer ignores it for capture.
    pub fn set_volume(&self, level: f32) {
        let g = gain_from_float(level) as u32;
        // gain_minifloat_pack(left, right) == (right << 16) | left; same gain both.
        self.at_u32(OFF_VOLUME_LR).store((g << 16) | g, Ordering::Release);
    }

    /// Obtain up to `want` contiguous frames (writable for output / readable for
    /// input) without blocking. Mirrors `ClientProxy::obtainBuffer` with a zero
    /// timeout (no futex wait — the server's MixerThread runs every cycle).
    pub fn obtain_buffer(&mut self, want: usize) -> Result<Buffer, ObtainError> {
        if self.shutdown {
            return Err(ObtainError::NoInit);
        }
        let flags = self.flags().load(Ordering::Relaxed);
        if flags & CBLK_INVALID != 0 {
            return Err(ObtainError::DeadObject);
        }
        if flags & CBLK_DISABLED != 0 {
            return Err(ObtainError::NotEnoughData);
        }

        // write to rear, read from front; barrier on the producer-written side.
        let (front, rear) = if self.is_out {
            let f = self.front().load(Ordering::Acquire);
            let r = self.rear().load(Ordering::Relaxed);
            (f, r)
        } else {
            let r = self.rear().load(Ordering::Acquire);
            let f = self.front().load(Ordering::Relaxed);
            (f, r)
        };

        let mut filled = rear.wrapping_sub(front) as i64;
        if !(0 <= filled && filled <= self.frame_count as i64) {
            if self.is_out {
                self.shutdown = true;
                return Err(ObtainError::NoInit);
            }
            // input: sync up on overrun.
            filled = 0;
            self.front().store(rear, Ordering::Relaxed);
            self.flags().fetch_or(CBLK_OVERRUN, Ordering::Relaxed);
        }

        // mBufferSizeInFrames is the server's effective fill limit; clamp to the
        // real ring size, and fall back to frameCount if the server left it unset.
        let mut adjustable = self.buffer_size().load(Ordering::Acquire) as i64;
        if adjustable <= 0 || adjustable > self.frame_count as i64 {
            adjustable = self.frame_count as i64;
        }
        let avail = if self.is_out { adjustable - filled } else { filled };
        if avail <= 0 {
            return Err(ObtainError::WouldBlock);
        }

        // contiguous chunk up to the ring wrap
        let mask = (self.frame_count_p2 - 1) as i32;
        let (idx, mut part1) = if self.is_out {
            let r = (rear & mask) as usize;
            (r, self.frame_count_p2 - r)
        } else {
            let f = (front & mask) as usize;
            (f, self.frame_count_p2 - f)
        };
        part1 = part1.min(avail as usize).min(want);
        self.unreleased = part1;
        let raw = unsafe { self.buffers.add(idx * self.frame_size) };
        Ok(Buffer { frames: part1, raw, non_contig: avail as usize - part1 })
    }

    /// Like [`obtain_buffer`](Self::obtain_buffer) but, when no frames are available
    /// (`WouldBlock`), sleeps on the cblk `mFutex` until the server makes progress
    /// (consumes for output / produces for input) instead of busy-polling, up to
    /// `timeout`. Mirrors `ClientProxy::obtainBuffer` with a finite timeout: clear the
    /// wake bit, and if it wasn't already set `FUTEX_WAIT` on the old value; the server
    /// ORs the bit + wakes on release. A cross-process (shared) futex — the cblk lives
    /// in shared memory, and `mClientInServer` is false for AudioTrack/AudioRecord.
    /// Returns `WouldBlock` only if `timeout` elapses with still nothing; other errors
    /// (`DeadObject`/`NotEnoughData`/`NoInit`) propagate immediately so the caller can
    /// restore/re-start the track.
    pub fn obtain_buffer_blocking(
        &mut self,
        want: usize,
        timeout: std::time::Duration,
    ) -> Result<Buffer, ObtainError> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match self.obtain_buffer(want) {
                Err(ObtainError::WouldBlock) => {} // empty/full — wait on the futex
                other => return other,             // got frames, or a real error
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(ObtainError::WouldBlock); // timed out, still nothing
            }
            // Clear the wake bit and read the prior value; if no wake was already
            // pending, block until the value changes (server wake) or the timeout.
            let old = self.at_i32(OFF_FUTEX).fetch_and(!CBLK_FUTEX_WAKE, Ordering::SeqCst);
            if old & CBLK_FUTEX_WAKE == 0 {
                #[cfg(target_os = "android")]
                {
                    let ts = libc::timespec {
                        tv_sec: remaining.as_secs() as libc::time_t,
                        tv_nsec: remaining.subsec_nanos() as _,
                    };
                    let futex_ptr = unsafe { self.cblk.add(OFF_FUTEX) } as *mut i32;
                    // SAFETY: futex_ptr is the i32 at mFutex in the shared cblk; FUTEX_WAIT
                    // returns on wake, timeout, or EAGAIN (value already changed) — all of
                    // which just re-drive the obtain_buffer re-check above.
                    unsafe {
                        libc::syscall(
                            libc::SYS_futex,
                            futex_ptr,
                            libc::FUTEX_WAIT,
                            old & !CBLK_FUTEX_WAKE,
                            &ts as *const libc::timespec,
                        );
                    }
                }
                // Off-device there is no server/shared cblk to wake us; sleep briefly so
                // the retry loop isn't a busy spin (the real futex path is android-only).
                #[cfg(not(target_os = "android"))]
                std::thread::sleep(remaining.min(std::time::Duration::from_millis(1)));
            }
        }
    }

    /// Commit `frames` of the most recently obtained buffer (advance our cursor +
    /// release barrier). Mirrors `ClientProxy::releaseBuffer`.
    pub fn release_buffer(&mut self, frames: usize) {
        if frames == 0 || self.shutdown {
            return;
        }
        debug_assert!(
            frames <= self.unreleased && self.unreleased <= self.frame_count,
            "release out of range: {frames} <= {} <= {}",
            self.unreleased,
            self.frame_count
        );
        self.unreleased -= frames;
        if self.is_out {
            let rear = self.rear().load(Ordering::Relaxed);
            self.rear().store(rear.wrapping_add(frames as i32), Ordering::Release);
        } else {
            let front = self.front().load(Ordering::Relaxed);
            self.front().store(front.wrapping_add(frames as i32), Ordering::Release);
        }
    }

    /// Output convenience: write interleaved PCM `data` (whole frames) into the
    /// ring, returning frames accepted (non-blocking — writes what fits now).
    pub fn write(&mut self, data: &[u8]) -> usize {
        debug_assert!(self.is_out);
        let total = data.len() / self.frame_size;
        let mut done = 0;
        while done < total {
            let b = match self.obtain_buffer(total - done) {
                Ok(b) if b.frames > 0 => b,
                _ => break,
            };
            let n = b.frames;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    data.as_ptr().add(done * self.frame_size),
                    b.raw,
                    n * self.frame_size,
                );
            }
            self.release_buffer(n);
            done += n;
        }
        done
    }

    /// Blocking output write: like [`write`](Self::write) but waits on the cblk futex
    /// when the ring is full (server hasn't drained yet) instead of returning short,
    /// until all frames are written or `timeout` elapses. Returns frames written.
    pub fn write_blocking(&mut self, data: &[u8], timeout: std::time::Duration) -> usize {
        debug_assert!(self.is_out);
        let total = data.len() / self.frame_size;
        let mut done = 0;
        let deadline = std::time::Instant::now() + timeout;
        while done < total {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() { break; }
            let b = match self.obtain_buffer_blocking(total - done, remaining) {
                Ok(b) if b.frames > 0 => b,
                _ => break, // timeout or a real error (caller checks flags/restores)
            };
            let n = b.frames;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    data.as_ptr().add(done * self.frame_size),
                    b.raw,
                    n * self.frame_size,
                );
            }
            self.release_buffer(n);
            done += n;
        }
        done
    }

    /// Input convenience: read up to `max_frames` interleaved PCM frames out of the
    /// ring into `out` (which must hold `max_frames·frame_size` bytes); returns
    /// frames read.
    pub fn read(&mut self, out: &mut [u8], max_frames: usize) -> usize {
        debug_assert!(!self.is_out);
        let cap = (out.len() / self.frame_size).min(max_frames);
        let mut done = 0;
        while done < cap {
            let b = match self.obtain_buffer(cap - done) {
                Ok(b) if b.frames > 0 => b,
                _ => break,
            };
            let n = b.frames;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    b.raw as *const u8,
                    out.as_mut_ptr().add(done * self.frame_size),
                    n * self.frame_size,
                );
            }
            self.release_buffer(n);
            done += n;
        }
        done
    }

    /// Blocking input read: like [`read`](Self::read) but waits on the cblk futex when
    /// the ring is empty (server hasn't captured yet) instead of returning short, until
    /// `max_frames` are read or `timeout` elapses. Returns frames read.
    pub fn read_blocking(&mut self, out: &mut [u8], max_frames: usize, timeout: std::time::Duration) -> usize {
        debug_assert!(!self.is_out);
        let cap = (out.len() / self.frame_size).min(max_frames);
        let mut done = 0;
        let deadline = std::time::Instant::now() + timeout;
        while done < cap {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() { break; }
            let b = match self.obtain_buffer_blocking(cap - done, remaining) {
                Ok(b) if b.frames > 0 => b,
                _ => break,
            };
            let n = b.frames;
            unsafe {
                std::ptr::copy_nonoverlapping(
                    b.raw as *const u8,
                    out.as_mut_ptr().add(done * self.frame_size),
                    n * self.frame_size,
                );
            }
            self.release_buffer(n);
            done += n;
        }
        done
    }
}

/// Smallest power of two ≥ `n` (AOSP `audio_utils` `roundup`). `n` is a frame count
/// in `[1, 2^31]`.
fn roundup(n: usize) -> usize {
    if n <= 1 { 1 } else { n.next_power_of_two() }
}

/// `v = mantissa * 2^exp` with `mantissa ∈ [0.5, 1)` (libm `frexpf`), for normal
/// finite `v > 0` (the only inputs `gain_from_float` passes). Pure Rust (no libc, so
/// the desktop unit tests build).
fn frexp(v: f32) -> (f32, i32) {
    let bits = v.to_bits();
    let exp_field = ((bits >> 23) & 0xff) as i32;
    // value = (1+frac)·2^(exp_field-127); frexp wants m∈[0.5,1) → set exp field to 126
    // (2^-1) so m = (1+frac)/2, and exp = exp_field-126.
    let mantissa = f32::from_bits((bits & 0x807f_ffff) | (126 << 23));
    (mantissa, exp_field - 126)
}

/// Port of AOSP `audio_utils` `gain_from_float` (system/media/audio_utils/minifloat.c):
/// a 16-bit gain minifloat (3-bit excess-6 exponent, 13-bit mantissa). Unity → 0xE000.
fn gain_from_float(v: f32) -> u16 {
    const EXPONENT_BITS: i32 = 3;
    const EXPONENT_MAX: i32 = (1 << EXPONENT_BITS) - 1; // 7
    const EXCESS: i32 = (1 << EXPONENT_BITS) - 2; // 6
    const MANTISSA_BITS: i32 = 13;
    const MANTISSA_MAX: i32 = (1 << MANTISSA_BITS) - 1; // 8191
    const HIDDEN_BIT: i32 = 1 << MANTISSA_BITS; // 8192
    const ONE_FLOAT: f32 = (1 << (MANTISSA_BITS + 1)) as f32; // 16384.0
    const MINIFLOAT_MAX: u16 = ((EXPONENT_MAX << MANTISSA_BITS) | MANTISSA_MAX) as u16; // 0xFFFF

    if v <= 0.0 {
        return 0;
    }
    let (r, mut exp) = frexp(v);
    exp += EXCESS;
    if exp > EXPONENT_MAX {
        return MINIFLOAT_MAX;
    }
    if -exp >= MANTISSA_BITS {
        return 0;
    }
    let mantissa = (r * ONE_FLOAT) as i32;
    let val = if exp > 0 {
        (exp << MANTISSA_BITS) | (mantissa & !HIDDEN_BIT)
    } else {
        (mantissa >> (1 - exp)) & MANTISSA_MAX
    };
    val as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    // A synthetic control block + buffer, laid out exactly as the proxy expects:
    // [ cblk (cblk_size bytes) ][ buffer (frame_count * frame_size bytes) ].
    struct Fake {
        mem: Vec<u8>,
        cblk_size: usize,
        frame_count: usize,
        frame_size: usize,
    }
    impl Fake {
        fn new(cblk_size: usize, frame_count: usize, frame_size: usize) -> Self {
            Fake { mem: vec![0u8; cblk_size + frame_count * frame_size], cblk_size, frame_count, frame_size }
        }
        fn proxy(&mut self, is_out: bool) -> ClientProxy {
            let base = self.mem.as_mut_ptr();
            let buffers = unsafe { base.add(self.cblk_size) };
            ClientProxy::new(base, self.cblk_size, buffers, self.frame_count, self.frame_size, is_out)
        }
        // server side helpers (write counters directly into the fake cblk, at the
        // real ABI offsets).
        fn set_front(&mut self, v: i32) {
            self.mem[OFF_FRONT..OFF_FRONT + 4].copy_from_slice(&v.to_ne_bytes());
        }
        fn rear(&self) -> i32 {
            i32::from_ne_bytes(self.mem[OFF_REAR..OFF_REAR + 4].try_into().unwrap())
        }
        fn set_flags(&mut self, v: i32) {
            self.mem[OFF_FLAGS..OFF_FLAGS + 4].copy_from_slice(&v.to_ne_bytes());
        }
    }

    #[test]
    fn output_fill_then_full() {
        let mut f = Fake::new(256, 192, 8); // F32 stereo, p2 = 256
        let mut p = f.proxy(true);
        // empty ring → can obtain up to bufferSize (=frameCount=192) contiguous-to-wrap.
        let b = p.obtain_buffer(1000).unwrap();
        assert_eq!(b.frames, 192); // min(p2-0=256, avail=192, want=1000)
        p.release_buffer(192);
        assert_eq!(f.rear(), 192);
        // now full → WouldBlock
        let mut p = f.proxy(true);
        assert_eq!(p.obtain_buffer(64).unwrap_err(), ObtainError::WouldBlock);
    }

    #[test]
    fn output_wraps_after_server_consumes() {
        let mut f = Fake::new(256, 192, 8);
        { let mut p = f.proxy(true); let b = p.obtain_buffer(1000).unwrap(); p.release_buffer(b.frames); } // rear=192
        f.set_front(100); // server consumed 100
        let mut p = f.proxy(true);
        // filled=92, avail=100; rear&255=192 → contiguous to wrap = 64
        let b = p.obtain_buffer(1000).unwrap();
        assert_eq!(b.frames, 64);
        assert_eq!(b.non_contig, 36); // 100 avail - 64 contiguous
        p.release_buffer(64); // rear=256
        // next obtain wraps to index 0
        let b2 = p.obtain_buffer(1000).unwrap();
        assert_eq!(b2.frames, 36); // avail now 256-156=100, but contiguous from 0 limited by avail=36
    }

    #[test]
    fn write_copies_into_buffer_and_advances() {
        let mut f = Fake::new(256, 8, 4); // 8 frames, 4 bytes/frame, p2=8
        let payload: Vec<u8> = (0..(8 * 4) as u8).collect();
        let mut p = f.proxy(true);
        assert_eq!(p.write(&payload), 8);
        assert_eq!(f.rear(), 8);
        assert_eq!(&f.mem[256..256 + 32], &payload[..]); // landed in the buffer region
    }

    #[test]
    fn flags_map_to_errors() {
        let mut f = Fake::new(256, 192, 8);
        f.set_flags(CBLK_INVALID);
        assert_eq!(f.proxy(true).obtain_buffer(1).unwrap_err(), ObtainError::DeadObject);
        f.set_flags(CBLK_DISABLED);
        assert_eq!(f.proxy(true).obtain_buffer(1).unwrap_err(), ObtainError::NotEnoughData);
    }

    #[test]
    fn corrupt_filled_shuts_down_output() {
        let mut f = Fake::new(256, 192, 8);
        f.set_front(-1000); // rear(0) - front(-1000) = 1000 > frameCount → corrupt
        let mut p = f.proxy(true);
        assert_eq!(p.obtain_buffer(1).unwrap_err(), ObtainError::NoInit);
        assert!(p.is_shutdown());
    }

    #[test]
    fn input_reads_available() {
        let mut f = Fake::new(256, 64, 2); // capture, 2 bytes/frame
        // server (producer for input) wrote 10 frames → rear=10
        f.mem[OFF_REAR..OFF_REAR + 4].copy_from_slice(&10i32.to_ne_bytes());
        let mut p = f.proxy(false);
        let mut out = vec![0u8; 64 * 2];
        assert_eq!(p.read(&mut out, 1000), 10);
    }

    #[test]
    fn gain_minifloat_matches_aosp() {
        assert_eq!(gain_from_float(1.0), 0xE000); // GAIN_MINIFLOAT_UNITY
        assert_eq!(gain_from_float(0.0), 0);
        assert_eq!(gain_from_float(-1.0), 0);
        assert_eq!(gain_from_float(0.5), 0xC000); // exp one below unity
        assert_eq!(gain_from_float(2.0), 0xFFFF); // clamps to MINIFLOAT_MAX
    }

    #[test]
    fn roundup_is_pow2() {
        assert_eq!(roundup(1), 1);
        assert_eq!(roundup(192), 256);
        assert_eq!(roundup(256), 256);
        assert_eq!(roundup(48000), 65536);
    }
}
