use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rodio::source::{Source, UniformSourceIterator};
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink};

pub const TARGET_SR: u32 = 44_100;
pub const WAVEFORM_BINS: usize = 180;

#[derive(Clone, Default)]
pub struct DeckBuffer {
    pub samples: Vec<f32>,
    pub waveform_l: Vec<f32>,
    pub waveform_r: Vec<f32>,
}

impl DeckBuffer {
    pub fn from_interleaved(samples: Vec<f32>) -> Self {
        let (waveform_l, waveform_r) = compute_stereo_waveform(&samples, WAVEFORM_BINS);
        Self {
            samples,
            waveform_l,
            waveform_r,
        }
    }

    pub fn load_from_file(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("Failed to open audio: {e}"))?;
        let decoder =
            Decoder::new(BufReader::new(file)).map_err(|e| format!("Failed to decode audio: {e}"))?;
        let resampled: UniformSourceIterator<Decoder<BufReader<File>>, f32> =
            UniformSourceIterator::new(decoder, 2, TARGET_SR);

        let samples: Vec<f32> = resampled.collect();
        if samples.is_empty() {
            return Err("Audio file is empty.".to_string());
        }
        let (waveform_l, waveform_r) = compute_stereo_waveform(&samples, WAVEFORM_BINS);

        Ok(Self {
            samples,
            waveform_l,
            waveform_r,
        })
    }
}

fn compute_stereo_waveform(samples: &[f32], bins: usize) -> (Vec<f32>, Vec<f32>) {
    let frames = samples.len() / 2;
    if frames == 0 || bins == 0 {
        return (vec![0.0; bins], vec![0.0; bins]);
    }
    let step = (frames / bins).max(1);
    let mut out_l = Vec::with_capacity(bins);
    let mut out_r = Vec::with_capacity(bins);
    for b in 0..bins {
        let start = b * step;
        let end = ((b + 1) * step).min(frames);
        let mut pl = 0.0_f32;
        let mut pr = 0.0_f32;
        for f in start..end {
            pl = pl.max(samples[f * 2].abs());
            pr = pr.max(samples[f * 2 + 1].abs());
        }
        out_l.push((pl.clamp(0.0, 1.0) * 1000.0).round() / 1000.0);
        out_r.push((pr.clamp(0.0, 1.0) * 1000.0).round() / 1000.0);
    }
    (out_l, out_r)
}

pub struct SharedAudioState {
    pub deck_a: RwLock<Option<Arc<DeckBuffer>>>,
    pub deck_b: RwLock<Option<Arc<DeckBuffer>>>,
    pub playing: AtomicBool,
    pub loop_enabled: AtomicBool,
    pub crossfader_bits: AtomicU32,
    pub frame_pos: AtomicUsize,
    pub vu_a_l_bits: AtomicU32,
    pub vu_a_r_bits: AtomicU32,
    pub vu_b_l_bits: AtomicU32,
    pub vu_b_r_bits: AtomicU32,
}

impl SharedAudioState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            deck_a: RwLock::new(None),
            deck_b: RwLock::new(None),
            playing: AtomicBool::new(false),
            loop_enabled: AtomicBool::new(false),
            crossfader_bits: AtomicU32::new(0.0_f32.to_bits()),
            frame_pos: AtomicUsize::new(0),
            vu_a_l_bits: AtomicU32::new(0.0_f32.to_bits()),
            vu_a_r_bits: AtomicU32::new(0.0_f32.to_bits()),
            vu_b_l_bits: AtomicU32::new(0.0_f32.to_bits()),
            vu_b_r_bits: AtomicU32::new(0.0_f32.to_bits()),
        })
    }

    pub fn crossfader(&self) -> f32 {
        f32::from_bits(self.crossfader_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
    }

    pub fn set_crossfader(&self, v: f32) {
        self.crossfader_bits
            .store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn vu_levels(&self) -> (f32, f32, f32, f32) {
        (
            f32::from_bits(self.vu_a_l_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.vu_a_r_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.vu_b_l_bits.load(Ordering::Relaxed)),
            f32::from_bits(self.vu_b_r_bits.load(Ordering::Relaxed)),
        )
    }

    pub fn max_frames(&self) -> usize {
        let a = self
            .deck_a
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|b| b.samples.len() / 2))
            .unwrap_or(0);
        let b = self
            .deck_b
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|b| b.samples.len() / 2))
            .unwrap_or(0);
        a.max(b)
    }

    pub fn position_sec(&self) -> f32 {
        self.frame_pos.load(Ordering::Relaxed) as f32 / TARGET_SR as f32
    }

    pub fn duration_sec(&self) -> f32 {
        self.max_frames() as f32 / TARGET_SR as f32
    }

    pub fn seek_fraction(&self, frac: f32) {
        let total = self.max_frames();
        if total > 0 {
            let target = ((total as f32) * frac.clamp(0.0, 0.999)).round() as usize;
            self.frame_pos.store(target, Ordering::Relaxed);
        }
    }
}

struct DualDeckSource {
    shared: Arc<SharedAudioState>,
    channel_idx: u8,
    pending_r: f32,
    env_a_l: f32,
    env_a_r: f32,
    env_b_l: f32,
    env_b_r: f32,
    vu_tick: u32,
}

impl DualDeckSource {
    fn new(shared: Arc<SharedAudioState>) -> Self {
        Self {
            shared,
            channel_idx: 0,
            pending_r: 0.0,
            env_a_l: 0.0,
            env_a_r: 0.0,
            env_b_l: 0.0,
            env_b_r: 0.0,
            vu_tick: 0,
        }
    }
}

impl Iterator for DualDeckSource {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.channel_idx == 1 {
            self.channel_idx = 0;
            return Some(self.pending_r);
        }
        self.channel_idx = 1;

        if !self.shared.playing.load(Ordering::Relaxed) {
            self.env_a_l *= 0.994;
            self.env_a_r *= 0.994;
            self.env_b_l *= 0.994;
            self.env_b_r *= 0.994;
            self.vu_tick = (self.vu_tick + 1) % 256;
            if self.vu_tick == 0 {
                self.shared.vu_a_l_bits.store(self.env_a_l.to_bits(), Ordering::Relaxed);
                self.shared.vu_a_r_bits.store(self.env_a_r.to_bits(), Ordering::Relaxed);
                self.shared.vu_b_l_bits.store(self.env_b_l.to_bits(), Ordering::Relaxed);
                self.shared.vu_b_r_bits.store(self.env_b_r.to_bits(), Ordering::Relaxed);
            }
            self.pending_r = 0.0;
            return Some(0.0);
        }

        let pos = self.shared.frame_pos.load(Ordering::Relaxed);

        let (a_l, a_r, a_len) = if let Ok(guard) = self.shared.deck_a.try_read() {
            if let Some(buf) = guard.as_ref() {
                let len = buf.samples.len() / 2;
                if pos < len {
                    (buf.samples[pos * 2], buf.samples[pos * 2 + 1], len)
                } else {
                    (0.0, 0.0, len)
                }
            } else {
                (0.0, 0.0, 0)
            }
        } else {
            (0.0, 0.0, 0)
        };

        let (b_l, b_r, b_len) = if let Ok(guard) = self.shared.deck_b.try_read() {
            if let Some(buf) = guard.as_ref() {
                let len = buf.samples.len() / 2;
                if pos < len {
                    (buf.samples[pos * 2], buf.samples[pos * 2 + 1], len)
                } else {
                    (0.0, 0.0, len)
                }
            } else {
                (0.0, 0.0, 0)
            }
        } else {
            (0.0, 0.0, 0)
        };

        let max_len = a_len.max(b_len);
        if max_len == 0 || pos >= max_len {
            if self.shared.loop_enabled.load(Ordering::Relaxed) && max_len > 0 {
                self.shared.frame_pos.store(0, Ordering::Relaxed);
            } else {
                self.shared.playing.store(false, Ordering::Relaxed);
                self.shared.frame_pos.store(0, Ordering::Relaxed);
            }
            self.pending_r = 0.0;
            return Some(0.0);
        }

        self.shared.frame_pos.store(pos + 1, Ordering::Relaxed);

        let decay = 0.9992_f32;
        self.env_a_l = self.env_a_l.max(a_l.abs()) * decay;
        self.env_a_r = self.env_a_r.max(a_r.abs()) * decay;
        self.env_b_l = self.env_b_l.max(b_l.abs()) * decay;
        self.env_b_r = self.env_b_r.max(b_r.abs()) * decay;

        self.vu_tick = (self.vu_tick + 1) % 256;
        if self.vu_tick == 0 {
            self.shared.vu_a_l_bits.store(self.env_a_l.to_bits(), Ordering::Relaxed);
            self.shared.vu_a_r_bits.store(self.env_a_r.to_bits(), Ordering::Relaxed);
            self.shared.vu_b_l_bits.store(self.env_b_l.to_bits(), Ordering::Relaxed);
            self.shared.vu_b_r_bits.store(self.env_b_r.to_bits(), Ordering::Relaxed);
        }

        let xf = self.shared.crossfader();
        let gain_a = 1.0 - xf;
        let gain_b = xf;

        let out_l = (a_l * gain_a + b_l * gain_b).clamp(-1.0, 1.0);
        let out_r = (a_r * gain_a + b_r * gain_b).clamp(-1.0, 1.0);

        self.pending_r = out_r;
        Some(out_l)
    }
}

impl Source for DualDeckSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> u16 {
        2
    }
    fn sample_rate(&self) -> u32 {
        TARGET_SR
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

pub struct AudioEngine {
    pub shared: Arc<SharedAudioState>,
    _stream: Option<OutputStream>,
    _handle: Option<OutputStreamHandle>,
    _sink: Option<Sink>,
}

impl AudioEngine {
    pub fn new() -> Self {
        let shared = SharedAudioState::new();
        if let Ok((stream, handle)) = OutputStream::try_default() {
            if let Ok(sink) = Sink::try_new(&handle) {
                sink.append(DualDeckSource::new(shared.clone()));
                sink.play();
                return Self {
                    shared,
                    _stream: Some(stream),
                    _handle: Some(handle),
                    _sink: Some(sink),
                };
            }
        }
        Self {
            shared,
            _stream: None,
            _handle: None,
            _sink: None,
        }
    }
}
