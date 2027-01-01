//! Tactile UI sound effects (macOS CoreAudio `AudioQueue` + pure-Rust acoustic DSP).
//!
//! Synthesizes four ultra-short, warm, Apple-style tactile micro-clicks in RAM at 48 kHz
//! (zero external crates, zero temp files, routes directly to the default audio output,
//! auto-pauses when idle, and stays completely silent in tests unless live audio is enabled).

use std::time::{Duration, Instant};

const SAMPLE_RATE: f32 = 48_000.0;
const TICK_MIN_INTERVAL: Duration = Duration::from_millis(30);

/// Four cohesive tactile micro-sounds in the same warm wood/ceramic acoustic family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundKind {
    /// Delicate iOS picker-wheel micro-detent (arrow navigation, folding, stepping cells/options).
    Tick = 0,
    /// Warm iOS/macOS keycap tap (opening edit/dropdown, switching tabs/views, toggling popups).
    Tap = 1,
    /// Subtle two-tap wooden/glass confirmation (saving edits, completing tasks, focus ★, adding items).
    Confirm = 2,
    /// Soft muted downward detent (Esc cancel/revert, errors).
    Back = 3,
}

impl SoundKind {
    const COUNT: usize = 4;

    fn idx(self) -> usize {
        self as usize
    }
}

/// Pre-synthesized 48 kHz mono float32 waveforms for all 4 tactile sounds.
struct SoundBank {
    clips: [Vec<f32>; SoundKind::COUNT],
}

impl SoundBank {
    fn synthesize() -> Self {
        Self {
            clips: [
                synth_tick(),
                synth_tap(),
                synth_confirm(),
                synth_back(),
            ],
        }
    }

    fn clip(&self, kind: SoundKind) -> &[f32] {
        &self.clips[kind.idx()]
    }
}

/// Raised-cosine attack ramp (`attack_ms`) + smooth cosine tail fade (`release_ms`)
/// to eliminate any DC step or cutoff click.
fn envelope_ends(samples: &mut [f32], attack_ms: f32, release_ms: f32) {
    let n = samples.len();
    if n == 0 {
        return;
    }
    let att = ((attack_ms * 0.001 * SAMPLE_RATE) as usize).min(n / 2);
    for (i, s) in samples.iter_mut().take(att).enumerate() {
        let p = i as f32 / att.max(1) as f32;
        let w = 0.5 - 0.5 * (std::f32::consts::PI * p).cos();
        *s *= w;
    }
    let rel = ((release_ms * 0.001 * SAMPLE_RATE) as usize).min(n / 2);
    for i in 0..rel {
        let p = i as f32 / rel.max(1) as f32;
        let w = 0.5 + 0.5 * (std::f32::consts::PI * p).cos();
        samples[n - rel + i] *= w;
    }
}

/// Deterministic xorshift32 noise in `[-1.0, 1.0]` for tactile surface snap.
struct MicroNoise(u32);

impl MicroNoise {
    fn new(seed: u32) -> Self {
        Self(seed.max(1))
    }

    fn next(&mut self) -> f32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        ((x as f32) / (u32::MAX as f32)) * 2.0 - 1.0
    }
}

/// Synthesize a pitch-gliding, exponentially damped physical tap (wooden/ceramic micro-impulse).
fn synth_wood_tap(
    dur_ms: f32,
    f_start: f32,
    f_end: f32,
    tau_freq_ms: f32,
    tau_amp_ms: f32,
    harmonic2_gain: f32,
    body_hz: f32,
    body_gain: f32,
    snap_gain: f32,
    gain: f32,
    seed: u32,
) -> Vec<f32> {
    let len = (dur_ms * 0.001 * SAMPLE_RATE).round() as usize;
    let mut out = Vec::with_capacity(len);
    let mut phase1 = 0.0f32;
    let mut phase2 = 0.0f32;
    let mut phase_body = 0.0f32;
    let mut noise = MicroNoise::new(seed);
    let mut lp_prev = 0.0f32;
    let mut hp_prev_in = 0.0f32;
    let mut hp_prev_out = 0.0f32;

    let tau_f = tau_freq_ms * 0.001;
    let tau_a = tau_amp_ms * 0.001;
    let tau_h2 = tau_a * 0.45;
    let tau_snap = 0.00075f32;
    let tau_body = tau_a * 1.2;

    for i in 0..len {
        let t = i as f32 / SAMPLE_RATE;
        let f_inst = f_end + (f_start - f_end) * (-t / tau_f).exp();
        phase1 += std::f32::consts::TAU * f_inst / SAMPLE_RATE;
        phase2 += std::f32::consts::TAU * (f_inst * 2.04) / SAMPLE_RATE;
        phase_body += std::f32::consts::TAU * body_hz / SAMPLE_RATE;

        // Bandpass-shaped micro-noise burst (crisp anodized/ceramic transient)
        let raw_n = noise.next();
        // Gentle high-pass (~1.5 kHz) then low-pass (~5.5 kHz)
        let hp = 0.82 * (hp_prev_out + raw_n - hp_prev_in);
        hp_prev_in = raw_n;
        hp_prev_out = hp;
        lp_prev = lp_prev + 0.42 * (hp - lp_prev);
        let snap = lp_prev * (-t / tau_snap).exp() * snap_gain;

        let primary = phase1.sin() * (-t / tau_a).exp();
        let overtone = phase2.sin() * (-t / tau_h2).exp() * harmonic2_gain;
        let body = if body_gain > 0.0 {
            phase_body.sin() * (-t / tau_body).exp() * body_gain
        } else {
            0.0
        };

        out.push((primary + overtone + body + snap) * gain);
    }

    envelope_ends(&mut out, 0.35, 2.0);
    out
}

fn synth_tick() -> Vec<f32> {
    synth_wood_tap(
        11.0,
        2050.0,
        1080.0,
        2.0,
        1.9,
        0.16,
        0.0,
        0.0,
        0.24,
        0.22,
        0xA11CE501,
    )
}

fn synth_tap() -> Vec<f32> {
    synth_wood_tap(
        16.0,
        1420.0,
        660.0,
        2.8,
        2.8,
        0.18,
        310.0,
        0.20,
        0.20,
        0.27,
        0xB22DF602,
    )
}

fn synth_confirm() -> Vec<f32> {
    let tap1 = synth_wood_tap(
        24.0,
        1080.0,
        930.0,
        3.5,
        5.2,
        0.14,
        465.0,
        0.10,
        0.14,
        0.17,
        0xC33EA703,
    );
    let tap2 = synth_wood_tap(
        38.0,
        1580.0,
        1440.0,
        4.0,
        8.5,
        0.16,
        720.0,
        0.12,
        0.14,
        0.22,
        0xD44FB804,
    );
    let offset = (0.034 * SAMPLE_RATE).round() as usize;
    let total = (offset + tap2.len()).max(tap1.len());
    let mut out = vec![0.0f32; total];
    for (i, &s) in tap1.iter().enumerate() {
        out[i] += s;
    }
    for (i, &s) in tap2.iter().enumerate() {
        out[offset + i] += s;
    }
    envelope_ends(&mut out, 0.35, 3.0);
    out
}

fn synth_back() -> Vec<f32> {
    synth_wood_tap(
        15.0,
        740.0,
        360.0,
        3.0,
        3.1,
        0.12,
        240.0,
        0.18,
        0.12,
        0.22,
        0xE550C905,
    )
}

/// Non-blocking tactile sound engine.
///
/// Uses CoreAudio `AudioQueue` on macOS when initialized via [`SoundEngine::live`] (spawned
/// lazily on the first actual sound playback while enabled, so `BN_SOUND=0` never wakes
/// audio hardware), and stays completely silent (state-only) when created via
/// [`SoundEngine::silent`] (tests).
pub struct SoundEngine {
    enabled: bool,
    live: bool,
    last_tick: Option<Instant>,
    #[cfg(target_os = "macos")]
    backend: Option<macos::AudioBackend>,
    #[cfg(target_os = "macos")]
    backend_attempted: bool,
}

impl Default for SoundEngine {
    fn default() -> Self {
        Self::silent()
    }
}

impl SoundEngine {
    /// Silent engine (used by default in `App::new` so unit/integration tests never emit audio).
    pub fn silent() -> Self {
        Self {
            enabled: false,
            live: false,
            last_tick: None,
            #[cfg(target_os = "macos")]
            backend: None,
            #[cfg(target_os = "macos")]
            backend_attempted: false,
        }
    }

    /// Live interactive engine (used by `run_tui`). Respects `BN_SOUND=0|off|false`.
    /// Defers CoreAudio initialization until the first `play()` call while enabled.
    pub fn live() -> Self {
        let enabled = !matches!(
            std::env::var("BN_SOUND")
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "0" | "false" | "off" | "no" | "mute"
        );
        Self {
            enabled,
            live: true,
            last_tick: None,
            #[cfg(target_os = "macos")]
            backend: None,
            #[cfg(target_os = "macos")]
            backend_attempted: false,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn toggle(&mut self) -> bool {
        self.enabled = !self.enabled;
        self.enabled
    }

    /// Play a tactile click if sound is enabled (non-blocking; rate-limits rapid `Tick`s).
    pub fn play(&mut self, kind: SoundKind) {
        if !self.enabled {
            return;
        }
        if kind == SoundKind::Tick {
            let now = Instant::now();
            if self
                .last_tick
                .is_some_and(|prev| now.duration_since(prev) < TICK_MIN_INTERVAL)
            {
                return;
            }
            self.last_tick = Some(now);
        }

        #[cfg(target_os = "macos")]
        if self.live {
            if !self.backend_attempted {
                self.backend_attempted = true;
                self.backend = macos::AudioBackend::spawn();
            }
            if let Some(ref backend) = self.backend {
                backend.play(kind);
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::mpsc::{self, RecvTimeoutError, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use super::{SAMPLE_RATE, SoundBank, SoundKind};

    type OSStatus = i32;
    type AudioQueueRef = *mut c_void;
    type AudioQueueBufferRef = *mut AudioQueueBuffer;
    type AudioQueueOutputCallback =
        unsafe extern "C" fn(in_user_data: *mut c_void, in_aq: AudioQueueRef, in_buf: AudioQueueBufferRef);

    const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
    const K_LINEAR_PCM_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
    const K_LINEAR_PCM_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;
    const FRAMES_PER_BUF: usize = 256; // 5.33 ms @ 48 kHz
    const NUM_BUFFERS: usize = 3;
    const MAX_VOICES: usize = 8;
    const IDLE_PAUSE_TIMEOUT: Duration = Duration::from_millis(1800);

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioStreamBasicDescription {
        m_sample_rate: f64,
        m_format_id: u32,
        m_format_flags: u32,
        m_bytes_per_packet: u32,
        m_frames_per_packet: u32,
        m_bytes_per_frame: u32,
        m_channels_per_frame: u32,
        m_bits_per_channel: u32,
        m_reserved: u32,
    }

    #[repr(C)]
    struct AudioQueueBuffer {
        m_audio_data_bytes_capacity: u32,
        m_audio_data: *mut c_void,
        m_audio_data_byte_size: u32,
        m_user_data: *mut c_void,
        m_packet_description_capacity: u32,
        m_packet_descriptions: *mut c_void,
        m_packet_description_count: u32,
    }

    #[link(name = "AudioToolbox", kind = "framework")]
    unsafe extern "C" {
        fn AudioQueueNewOutput(
            in_format: *const AudioStreamBasicDescription,
            in_callback_proc: AudioQueueOutputCallback,
            in_user_data: *mut c_void,
            in_callback_run_loop: *const c_void,
            in_callback_run_loop_mode: *const c_void,
            in_flags: u32,
            out_aq: *mut AudioQueueRef,
        ) -> OSStatus;

        fn AudioQueueAllocateBuffer(
            in_aq: AudioQueueRef,
            in_buffer_byte_size: u32,
            out_buffer: *mut AudioQueueBufferRef,
        ) -> OSStatus;

        fn AudioQueueEnqueueBuffer(
            in_aq: AudioQueueRef,
            in_buffer: AudioQueueBufferRef,
            in_num_packet_descs: u32,
            in_packet_descs: *const c_void,
        ) -> OSStatus;

        fn AudioQueueStart(in_aq: AudioQueueRef, in_start_time: *const c_void) -> OSStatus;
        fn AudioQueuePause(in_aq: AudioQueueRef) -> OSStatus;
        fn AudioQueueDispose(in_aq: AudioQueueRef, in_immediate: bool) -> OSStatus;
    }

    #[derive(Clone, Copy)]
    struct Voice {
        kind: SoundKind,
        pos: usize,
    }

    struct MixerState {
        bank: SoundBank,
        voices: [Option<Voice>; MAX_VOICES],
    }

    impl MixerState {
        fn new() -> Self {
            Self {
                bank: SoundBank::synthesize(),
                voices: [None; MAX_VOICES],
            }
        }

        fn trigger(&mut self, kind: SoundKind) {
            for slot in &mut self.voices {
                if slot.is_none() {
                    *slot = Some(Voice { kind, pos: 0 });
                    return;
                }
            }
            // All slots active: steal the voice furthest along.
            let mut best_idx = 0usize;
            let mut best_pos = 0usize;
            for (i, slot) in self.voices.iter().enumerate() {
                if let Some(v) = slot {
                    if v.pos >= best_pos {
                        best_pos = v.pos;
                        best_idx = i;
                    }
                }
            }
            self.voices[best_idx] = Some(Voice { kind, pos: 0 });
        }

        fn is_idle(&self) -> bool {
            self.voices.iter().all(Option::is_none)
        }

        fn render_into(&mut self, out: &mut [f32]) {
            out.fill(0.0);
            for slot in &mut self.voices {
                let Some(mut v) = *slot else {
                    continue;
                };
                let clip = self.bank.clip(v.kind);
                let rem = clip.len().saturating_sub(v.pos);
                let take = rem.min(out.len());
                for i in 0..take {
                    out[i] += clip[v.pos + i];
                }
                v.pos += take;
                if v.pos >= clip.len() {
                    *slot = None;
                } else {
                    *slot = Some(v);
                }
            }
            // Gentle soft limiter so overlapping rapid clicks never clip.
            for s in out.iter_mut() {
                if s.abs() > 0.75 {
                    *s = s.tanh() * 0.85;
                }
            }
        }
    }

    unsafe extern "C" fn audio_queue_cb(
        in_user_data: *mut c_void,
        in_aq: AudioQueueRef,
        in_buf: AudioQueueBufferRef,
    ) {
        if in_user_data.is_null() || in_aq.is_null() || in_buf.is_null() {
            return;
        }
        unsafe {
            let mixer = &*(in_user_data as *const Arc<Mutex<MixerState>>);
            let buf_ref = &mut *in_buf;
            let sample_count = (buf_ref.m_audio_data_bytes_capacity as usize) / std::mem::size_of::<f32>();
            let samples =
                std::slice::from_raw_parts_mut(buf_ref.m_audio_data as *mut f32, sample_count);

            if let Ok(mut guard) = mixer.try_lock() {
                guard.render_into(samples);
            } else {
                samples.fill(0.0);
            }
            buf_ref.m_audio_data_byte_size = (sample_count * std::mem::size_of::<f32>()) as u32;
            let _ = AudioQueueEnqueueBuffer(in_aq, in_buf, 0, ptr::null());
        }
    }

    enum AudioCmd {
        Play(SoundKind),
        Shutdown,
    }

    pub struct AudioBackend {
        tx: Sender<AudioCmd>,
        worker: Option<JoinHandle<()>>,
    }

    impl AudioBackend {
        pub fn spawn() -> Option<Self> {
            let (tx, rx) = mpsc::channel::<AudioCmd>();
            let handle = thread::Builder::new()
                .name("bn-audio".into())
                .spawn(move || {
                    let mixer = Arc::new(Mutex::new(MixerState::new()));
                    let user_box = Box::new(Arc::clone(&mixer));
                    let user_ptr = Box::into_raw(user_box) as *mut c_void;

                    let fmt = AudioStreamBasicDescription {
                        m_sample_rate: f64::from(SAMPLE_RATE),
                        m_format_id: K_AUDIO_FORMAT_LINEAR_PCM,
                        m_format_flags: K_LINEAR_PCM_FORMAT_FLAG_IS_FLOAT
                            | K_LINEAR_PCM_FORMAT_FLAG_IS_PACKED,
                        m_bytes_per_packet: 4,
                        m_frames_per_packet: 1,
                        m_bytes_per_frame: 4,
                        m_channels_per_frame: 1,
                        m_bits_per_channel: 32,
                        m_reserved: 0,
                    };

                    let mut queue: AudioQueueRef = ptr::null_mut();
                    let status = unsafe {
                        AudioQueueNewOutput(
                            &fmt,
                            audio_queue_cb,
                            user_ptr,
                            ptr::null(),
                            ptr::null(),
                            0,
                            &mut queue,
                        )
                    };
                    if status != 0 || queue.is_null() {
                        unsafe {
                            drop(Box::from_raw(user_ptr as *mut Arc<Mutex<MixerState>>));
                        }
                        return;
                    }

                    let byte_size = (FRAMES_PER_BUF * std::mem::size_of::<f32>()) as u32;
                    for _ in 0..NUM_BUFFERS {
                        let mut buf: AudioQueueBufferRef = ptr::null_mut();
                        let alloc_ok = unsafe { AudioQueueAllocateBuffer(queue, byte_size, &mut buf) };
                        if alloc_ok == 0 && !buf.is_null() {
                            unsafe {
                                let b = &mut *buf;
                                std::ptr::write_bytes(b.m_audio_data as *mut u8, 0, byte_size as usize);
                                b.m_audio_data_byte_size = byte_size;
                                let _ = AudioQueueEnqueueBuffer(queue, buf, 0, ptr::null());
                            }
                        }
                    }

                    let mut running = false;
                    loop {
                        match rx.recv_timeout(IDLE_PAUSE_TIMEOUT) {
                            Ok(AudioCmd::Play(kind)) => {
                                if let Ok(mut guard) = mixer.lock() {
                                    guard.trigger(kind);
                                }
                                if !running {
                                    let _ = unsafe { AudioQueueStart(queue, ptr::null()) };
                                    running = true;
                                }
                            }
                            Ok(AudioCmd::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
                            Err(RecvTimeoutError::Timeout) => {
                                if running {
                                    let idle = mixer
                                        .lock()
                                        .map(|g| g.is_idle())
                                        .unwrap_or(true);
                                    if idle {
                                        let _ = unsafe { AudioQueuePause(queue) };
                                        running = false;
                                    }
                                }
                            }
                        }
                    }

                    // Dispose synchronously BEFORE freeing user_ptr so CoreAudio's callback
                    // thread has completely exited.
                    let _ = unsafe { AudioQueueDispose(queue, true) };
                    unsafe {
                        drop(Box::from_raw(user_ptr as *mut Arc<Mutex<MixerState>>));
                    }
                })
                .ok()?;

            Some(Self {
                tx,
                worker: Some(handle),
            })
        }

        pub fn play(&self, kind: SoundKind) {
            let _ = self.tx.send(AudioCmd::Play(kind));
        }
    }

    impl Drop for AudioBackend {
        fn drop(&mut self) {
            let _ = self.tx.send(AudioCmd::Shutdown);
            if let Some(handle) = self.worker.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthesized_tactile_clicks_are_clean_bounded_and_click_free() {
        let bank = SoundBank::synthesize();
        for kind in [
            SoundKind::Tick,
            SoundKind::Tap,
            SoundKind::Confirm,
            SoundKind::Back,
        ] {
            let clip = bank.clip(kind);
            assert!(!clip.is_empty(), "{kind:?} clip should not be empty");
            assert!(
                clip.iter().all(|s| s.is_finite()),
                "{kind:?} contains NaN/Inf"
            );
            let peak = clip.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            assert!(
                peak > 0.04 && peak <= 0.45,
                "{kind:?} peak {peak} out of gentle tactile range"
            );
            // Smooth zero-crossing edges prevent digital DC pops.
            assert!(clip[0].abs() < 1e-4, "{kind:?} non-zero start: {}", clip[0]);
            assert!(
                clip[clip.len() - 1].abs() < 1e-3,
                "{kind:?} non-zero end: {}",
                clip[clip.len() - 1]
            );
            let mean: f32 = clip.iter().sum::<f32>() / clip.len() as f32;
            assert!(mean.abs() < 0.01, "{kind:?} DC offset too large: {mean}");
        }
    }

    #[test]
    fn silent_engine_toggles_cleanly_without_touching_audio() {
        let mut engine = SoundEngine::silent();
        assert!(!engine.is_enabled());
        assert!(engine.toggle());
        assert!(engine.is_enabled());
        engine.play(SoundKind::Tick);
        engine.play(SoundKind::Confirm);
        assert!(!engine.toggle());
        assert!(!engine.is_enabled());
    }

    #[test]
    fn live_engine_defers_backend_spawn_until_enabled_play() {
        let mut engine = SoundEngine::live();
        #[cfg(target_os = "macos")]
        {
            assert!(engine.backend.is_none());
            assert!(!engine.backend_attempted);
        }
        engine.set_enabled(false);
        engine.play(SoundKind::Confirm);
        #[cfg(target_os = "macos")]
        {
            assert!(engine.backend.is_none());
            assert!(!engine.backend_attempted);
        }
    }
}
