//! Smoke test for the AudioFlinger output path: open a track, write a 440 Hz tone
//! for ~3 s (start after the first write), close. Run on-device under the live
//! audio stack. Crate logs go to logcat (tag `audioclient`); the probe's own
//! progress prints to stderr.
//!
//!   cargo build --example af_probe --target aarch64-linux-android --release
//!   adb push target/.../examples/af_probe /data/local/tmp/
//!   adb shell 'su root /data/local/tmp/af_probe'   # with the stack up

fn main() {
    #[cfg(target_os = "android")]
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Debug),
    );

    eprintln!("af-probe: open_output(MEDIA/MUSIC, 48k stereo)…");
    let h = audioclient::open_output(audioclient::OutputConfig {
        sample_rate: 48_000,
        channels: 2,
        usage: 1,        // AUDIO_USAGE_MEDIA
        content_type: 2, // AUDIO_CONTENT_TYPE_MUSIC
        flags: 0,
        frame_count: 0,
    });
    if h == 0 {
        eprintln!("af-probe: open_output FAILED (see logcat tag 'audioclient')");
        std::process::exit(1);
    }
    eprintln!("af-probe: handle={h} — writing tone…");

    let sr = 48_000.0_f32;
    let mut phase = 0.0_f32;
    let mut started = false;
    let mut total = 0usize;
    let mut zero_ticks = 0u32;
    let t0 = std::time::Instant::now();
    while t0.elapsed().as_secs() < 3 {
        let mut buf: Vec<f32> = Vec::with_capacity(480 * 2);
        for _ in 0..480 {
            let s = phase.sin() * 0.3;
            phase += 2.0 * std::f32::consts::PI * 440.0 / sr;
            if phase > 2.0 * std::f32::consts::PI {
                phase -= 2.0 * std::f32::consts::PI;
            }
            buf.push(s);
            buf.push(s);
        }
        let n = audioclient::write(h, &buf);
        total += n;
        if n == 0 {
            zero_ticks += 1;
        }
        if !started && n > 0 {
            let ok = audioclient::start(h);
            started = true;
            eprintln!("af-probe: started (IAudioTrack.start ok={ok})");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    eprintln!("af-probe: wrote {total} frames (zero-ticks={zero_ticks}); closing");
    audioclient::stop(h);
    audioclient::close(h);
    eprintln!("af-probe: done");
}
