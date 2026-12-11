use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::fs::File;
use std::io::Write;
use std::path::Path;

use ebur128::{EbuR128, Mode};
use hound::{SampleFormat, WavSpec, WavWriter};
use mp3lame_encoder::{Bitrate, Builder, DualPcm, FlushNoGap, Quality};
use rustfft::{num_complex::Complex, FftPlanner};
use serde::{Deserialize, Serialize};

use crate::audio_engine::{DeckBuffer, TARGET_SR};

#[derive(Debug, Clone, Deserialize)]
pub struct MasterParams {
    pub target_lufs: f32,
    pub true_peak_db: f32,
    pub highpass_hz: f32,
    pub low_shelf_db: f32,
    pub mud_cut_db: f32,
    pub harsh_cut_db: f32,
    pub air_shelf_db: f32,
    pub comp_ratio: f32,
    pub use_loudmax: bool,
    pub output_format: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrackMetrics {
    pub duration_sec: f64,
    pub sample_rate: u32,
    pub channels: u16,
    pub integrated_lufs: f64,
    pub sample_peak_dbfs: f64,
    pub true_peak_dbtp: f64,
    pub rms_dbfs: f64,
    pub crest_factor_db: f64,
    pub stereo_correlation: f64,
    pub spectral_bands_db: BTreeMap<String, f64>,
}

pub struct NativeMasterOutput {
    pub output_files: Vec<String>,
    pub before: TrackMetrics,
    pub after: TrackMetrics,
    pub mastered_buffer: DeckBuffer,
}

/// 64-bit precision RBJ Audio EQ Cookbook stereo biquad filter.
#[derive(Clone, Copy)]
struct StereoBiquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1_l: f64,
    z2_l: f64,
    z1_r: f64,
    z2_r: f64,
}

impl StereoBiquad {
    fn from_coeffs(b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) -> Self {
        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            z1_l: 0.0,
            z2_l: 0.0,
            z1_r: 0.0,
            z2_r: 0.0,
        }
    }

    fn highpass(sr: f64, freq: f64, q: f64) -> Self {
        let w0 = 2.0 * PI * freq / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        Self::from_coeffs(
            (1.0 + cos_w0) * 0.5,
            -(1.0 + cos_w0),
            (1.0 + cos_w0) * 0.5,
            1.0 + alpha,
            -2.0 * cos_w0,
            1.0 - alpha,
        )
    }

    fn peak(sr: f64, freq: f64, q: f64, gain_db: f64) -> Self {
        let a = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        Self::from_coeffs(
            1.0 + alpha * a,
            -2.0 * cos_w0,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cos_w0,
            1.0 - alpha / a,
        )
    }

    fn low_shelf(sr: f64, freq: f64, q: f64, gain_db: f64) -> Self {
        let a = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        Self::from_coeffs(
            a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
            2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
            a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
            (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
            -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
            (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
        )
    }

    fn high_shelf(sr: f64, freq: f64, q: f64, gain_db: f64) -> Self {
        let a = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        Self::from_coeffs(
            a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
            a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
            (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
            2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
            (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
        )
    }

    #[inline]
    fn process_stereo(&mut self, l: f64, r: f64) -> (f64, f64) {
        let out_l = self.b0 * l + self.z1_l;
        self.z1_l = self.b1 * l - self.a1 * out_l + self.z2_l;
        self.z2_l = self.b2 * l - self.a2 * out_l;

        let out_r = self.b0 * r + self.z1_r;
        self.z1_r = self.b1 * r - self.a1 * out_r + self.z2_r;
        self.z2_r = self.b2 * r - self.a2 * out_r;

        (out_l, out_r)
    }
}

/// Measure ITU-R BS.1770-4 LUFS, 4x True Peak, RMS, Crest, Stereo Correlation & 7-Band FFT.
pub fn analyze_interleaved(samples: &[f32], sr: u32) -> Result<TrackMetrics, String> {
    let frames = samples.len() / 2;
    if frames == 0 {
        return Err("Empty audio buffer.".to_string());
    }

    let mut ebu = EbuR128::new(2, sr, Mode::I | Mode::TRUE_PEAK)
        .map_err(|e| format!("EBU R128 init error: {e:?}"))?;
    ebu.add_frames_f32(samples)
        .map_err(|e| format!("EBU R128 feed error: {e:?}"))?;

    let lufs = ebu.loudness_global().unwrap_or(-70.0);
    let tp_l = ebu.true_peak(0).unwrap_or(1e-12);
    let tp_r = ebu.true_peak(1).unwrap_or(1e-12);
    let true_peak_lin = tp_l.max(tp_r).max(1e-12);
    let true_peak_dbtp = 20.0 * true_peak_lin.log10();

    let mut sample_peak = 1e-12_f64;
    let mut sum_sq = 0.0_f64;
    let mut sum_l2 = 0.0_f64;
    let mut sum_r2 = 0.0_f64;
    let mut sum_lr = 0.0_f64;

    for i in 0..frames {
        let l = samples[i * 2] as f64;
        let r = samples[i * 2 + 1] as f64;
        sample_peak = sample_peak.max(l.abs()).max(r.abs());
        sum_sq += l * l + r * r;
        sum_l2 += l * l;
        sum_r2 += r * r;
        sum_lr += l * r;
    }

    let sample_peak_dbfs = 20.0 * sample_peak.log10();
    let rms = (sum_sq / (frames as f64 * 2.0)).sqrt().max(1e-12);
    let rms_dbfs = 20.0 * rms.log10();
    let crest_factor_db = sample_peak_dbfs - rms_dbfs;
    let stereo_correlation = sum_lr / (sum_l2 * sum_r2).sqrt().max(1e-12);

    let spectral_bands_db = compute_7band_spectrum(samples, sr);

    Ok(TrackMetrics {
        duration_sec: (frames as f64 / sr as f64 * 100.0).round() / 100.0,
        sample_rate: sr,
        channels: 2,
        integrated_lufs: (lufs * 100.0).round() / 100.0,
        sample_peak_dbfs: (sample_peak_dbfs * 100.0).round() / 100.0,
        true_peak_dbtp: (true_peak_dbtp * 100.0).round() / 100.0,
        rms_dbfs: (rms_dbfs * 100.0).round() / 100.0,
        crest_factor_db: (crest_factor_db * 100.0).round() / 100.0,
        stereo_correlation: (stereo_correlation * 1000.0).round() / 1000.0,
        spectral_bands_db,
    })
}

fn compute_7band_spectrum(samples: &[f32], sr: u32) -> BTreeMap<String, f64> {
    let nfft = 4096usize;
    let frames = samples.len() / 2;
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(nfft);

    // Hann window
    let win: Vec<f32> = (0..nfft)
        .map(|i| 0.5 * (1.0 - (2.0 * std::f32::consts::PI * i as f32 / (nfft - 1) as f32).cos()))
        .collect();
    let win_power: f64 = win.iter().map(|&w| (w as f64) * (w as f64)).sum();

    let mut psd = vec![0.0_f64; nfft / 2];
    let hop = nfft * 2; // sample ~50% evenly across track for fast Welch estimate
    let mut blocks = 0usize;
    let mut pos = 0usize;
    let mut buf = vec![Complex::new(0.0_f32, 0.0_f32); nfft];

    while pos + nfft <= frames && blocks < 64 {
        for i in 0..nfft {
            let mid = 0.5 * (samples[(pos + i) * 2] + samples[(pos + i) * 2 + 1]);
            buf[i] = Complex::new(mid * win[i], 0.0);
        }
        fft.process(&mut buf);
        for k in 0..(nfft / 2) {
            let mag2 = (buf[k].re as f64).powi(2) + (buf[k].im as f64).powi(2);
            psd[k] += mag2 / (sr as f64 * win_power);
        }
        blocks += 1;
        pos += hop;
    }
    if blocks > 0 {
        for v in &mut psd {
            *v /= blocks as f64;
        }
    }

    let bands = [
        ("sub_20_60Hz", 20.0, 60.0),
        ("bass_60_250Hz", 60.0, 250.0),
        ("low_mid_250_500Hz", 250.0, 500.0),
        ("mid_500_2kHz", 500.0, 2000.0),
        ("high_mid_2k_6kHz", 2000.0, 6000.0),
        ("presence_harsh_6k_12kHz", 6000.0, 12000.0),
        ("air_12k_20kHz", 12000.0, 20000.0),
    ];

    let bin_hz = sr as f64 / nfft as f64;
    let mut out = BTreeMap::new();
    for (name, lo, hi) in bands {
        let k0 = ((lo / bin_hz).ceil() as usize).min(nfft / 2 - 1);
        let k1 = ((hi / bin_hz).floor() as usize).min(nfft / 2 - 1);
        let mut sum = 0.0;
        let mut cnt = 0;
        for v in psd.iter().take(k1 + 1).skip(k0) {
            sum += *v;
            cnt += 1;
        }
        let mean = if cnt > 0 { sum / cnt as f64 } else { 1e-18 };
        let db = 10.0 * mean.max(1e-18).log10();
        out.insert(name.to_string(), (db * 100.0).round() / 100.0);
    }
    out
}

/// Transparent lookahead brickwall limiter (LoudMax-inspired envelope + soft saturation knee).
fn apply_lookahead_limiter(input: &[f32], sr: u32, drive_db: f64, ceiling_db: f64, isp_mode: bool) -> Vec<f32> {
    let frames = input.len() / 2;
    let drive = 10.0_f64.powf(drive_db / 20.0);
    // Leave tiny 0.25 dB safety margin in ISP mode before exact EBU true-peak trim
    let ceil_adj = if isp_mode { ceiling_db - 0.2 } else { ceiling_db };
    let ceiling = 10.0_f64.powf(ceil_adj / 20.0);

    let lookahead = ((sr as f64) * 0.005) as usize; // 5 ms lookahead
    let attack_coeff = (-1.0 / ((sr as f64) * 0.0015)).exp();
    let release_coeff = (-1.0 / ((sr as f64) * 0.085)).exp();

    // Compute driven peaks per frame
    let mut peaks = vec![0.0_f64; frames];
    for i in 0..frames {
        let l = (input[i * 2] as f64 * drive).abs();
        let r = (input[i * 2 + 1] as f64 * drive).abs();
        peaks[i] = l.max(r);
    }

    // Lookahead max envelope (sliding window max via monotone deque in O(N))
    let mut win_max = vec![0.0_f64; frames];
    let mut deque: std::collections::VecDeque<usize> = std::collections::VecDeque::with_capacity(lookahead + 2);
    for i in 0..frames {
        let end = (i + lookahead).min(frames - 1);
        while let Some(&back) = deque.back() {
            if peaks[back] <= peaks[end] {
                deque.pop_back();
            } else {
                break;
            }
        }
        deque.push_back(end);
        while let Some(&front) = deque.front() {
            if front < i {
                deque.pop_front();
            } else {
                break;
            }
        }
        win_max[i] = peaks[*deque.front().unwrap_or(&i)];
    }

    let mut out = vec![0.0_f32; input.len()];
    let mut gain = 1.0_f64;
    for i in 0..frames {
        let target_gain = if win_max[i] > ceiling {
            ceiling / win_max[i]
        } else {
            1.0
        };
        if target_gain < gain {
            gain = attack_coeff * gain + (1.0 - attack_coeff) * target_gain;
        } else {
            gain = release_coeff * gain + (1.0 - release_coeff) * target_gain;
        }
        let g = gain.min(target_gain);
        let l = (input[i * 2] as f64 * drive * g).clamp(-ceiling, ceiling);
        let r = (input[i * 2 + 1] as f64 * drive * g).clamp(-ceiling, ceiling);
        out[i * 2] = l as f32;
        out[i * 2 + 1] = r as f32;
    }
    out
}

/// Full pure-Rust mastering pipeline: Decode -> EQ -> Stereo Bus Comp -> Iterative ISP Limiter -> WAV/MP3.
pub fn master_file_native(
    input_path: &Path,
    output_dir: &Path,
    params: &MasterParams,
) -> Result<NativeMasterOutput, String> {
    let deck_in = DeckBuffer::load_from_file(input_path)?;
    let sr = TARGET_SR;
    let sr_f = sr as f64;
    let before = analyze_interleaved(&deck_in.samples, sr)?;

    let frames = deck_in.samples.len() / 2;
    let mut peak_in = 1e-12_f64;
    for &s in &deck_in.samples {
        peak_in = peak_in.max((s as f64).abs());
    }
    let headroom_gain = (10.0_f64.powf(-3.0 / 20.0) / peak_in).min(1.0);

    // Build EQ chain
    let mut filters: Vec<StereoBiquad> = Vec::new();
    if params.highpass_hz > 1.0 {
        filters.push(StereoBiquad::highpass(sr_f, params.highpass_hz as f64, 0.707));
    }
    if params.low_shelf_db.abs() > 0.01 {
        filters.push(StereoBiquad::low_shelf(sr_f, 85.0, 0.707, params.low_shelf_db as f64));
    }
    if params.mud_cut_db.abs() > 0.01 {
        filters.push(StereoBiquad::peak(sr_f, 260.0, 1.2, params.mud_cut_db as f64));
    }
    if params.harsh_cut_db.abs() > 0.01 {
        filters.push(StereoBiquad::peak(sr_f, 9500.0, 1.8, params.harsh_cut_db as f64));
    }
    if params.air_shelf_db.abs() > 0.01 {
        filters.push(StereoBiquad::high_shelf(sr_f, 13500.0, 0.707, params.air_shelf_db as f64));
    }

    // Bus Compressor state (20ms attack, 120ms release, -16dB threshold, soft knee)
    let comp_thresh_db = -16.0_f64;
    let comp_ratio = (params.comp_ratio as f64).max(1.0);
    let comp_att = (-1.0 / (sr_f * 0.020)).exp();
    let comp_rel = (-1.0 / (sr_f * 0.120)).exp();
    let mut comp_env = 0.0_f64;

    let mut shaped = vec![0.0_f32; deck_in.samples.len()];
    for i in 0..frames {
        let mut l = deck_in.samples[i * 2] as f64 * headroom_gain;
        let mut r = deck_in.samples[i * 2 + 1] as f64 * headroom_gain;
        for f in &mut filters {
            (l, r) = f.process_stereo(l, r);
        }

        let det = l.abs().max(r.abs());
        if det > comp_env {
            comp_env = comp_att * comp_env + (1.0 - comp_att) * det;
        } else {
            comp_env = comp_rel * comp_env + (1.0 - comp_rel) * det;
        }
        let env_db = 20.0 * comp_env.max(1e-12).log10();
        let gr_db = if env_db > comp_thresh_db {
            (comp_thresh_db - env_db) * (1.0 - 1.0 / comp_ratio)
        } else {
            0.0
        };
        let comp_gain = 10.0_f64.powf(gr_db / 20.0);
        shaped[i * 2] = (l * comp_gain) as f32;
        shaped[i * 2 + 1] = (r * comp_gain) as f32;
    }

    // Measure shaped loudness and converge on target_lufs through Lookahead ISP Limiter
    let shaped_metrics = analyze_interleaved(&shaped, sr)?;
    let target_lufs = params.target_lufs as f64;
    let ceiling_db = params.true_peak_db as f64;
    let mut drive_db = target_lufs - shaped_metrics.integrated_lufs;

    let mut final_samples = shaped.clone();
    for _ in 0..4 {
        let limited = apply_lookahead_limiter(&shaped, sr, drive_db, ceiling_db, params.use_loudmax);
        let mut ebu = EbuR128::new(2, sr, Mode::I)
            .map_err(|e| format!("EBU R128 error: {e:?}"))?;
        ebu.add_frames_f32(&limited)
            .map_err(|e| format!("EBU R128 error: {e:?}"))?;
        let measured = ebu.loudness_global().unwrap_or(target_lufs);
        final_samples = limited;
        if (measured - target_lufs).abs() < 0.12 {
            break;
        }
        drive_db += (target_lufs - measured) * 0.9;
    }

    // Strict 4x Oversampled True Peak safety trim
    let mut ebu_tp = EbuR128::new(2, sr, Mode::TRUE_PEAK)
        .map_err(|e| format!("EBU TP error: {e:?}"))?;
    ebu_tp
        .add_frames_f32(&final_samples)
        .map_err(|e| format!("EBU TP error: {e:?}"))?;
    let tp_lin = ebu_tp
        .true_peak(0)
        .unwrap_or(1e-12)
        .max(ebu_tp.true_peak(1).unwrap_or(1e-12))
        .max(1e-12);
    let tp_db = 20.0 * tp_lin.log10();
    if tp_db > ceiling_db {
        let trim = 10.0_f32.powf(((ceiling_db - tp_db) as f32) / 20.0);
        for s in &mut final_samples {
            *s *= trim;
        }
    }

    let after = analyze_interleaved(&final_samples, sr)?;

    // Export files
    std::fs::create_dir_all(output_dir)
        .map_err(|e| format!("Failed to create output dir: {e}"))?;
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("track");
    let base_name = format!("{stem}_master");
    let fmt = params.output_format.to_lowercase();
    let mut output_files = Vec::new();

    if fmt == "wav" || fmt == "both" {
        let wav_path = output_dir.join(format!("{base_name}.wav"));
        write_wav_24bit(&wav_path, &final_samples, sr)?;
        output_files.push(wav_path.to_string_lossy().to_string());
    }
    if fmt == "mp3" || fmt == "both" {
        let mp3_path = output_dir.join(format!("{base_name}.mp3"));
        write_mp3_320k(&mp3_path, &final_samples, sr)?;
        output_files.push(mp3_path.to_string_lossy().to_string());
    }

    let mastered_buffer = DeckBuffer::from_interleaved(final_samples);

    Ok(NativeMasterOutput {
        output_files,
        before,
        after,
        mastered_buffer,
    })
}

fn write_wav_24bit(path: &Path, samples: &[f32], sr: u32) -> Result<(), String> {
    let spec = WavSpec {
        channels: 2,
        sample_rate: sr,
        bits_per_sample: 24,
        sample_format: SampleFormat::Int,
    };
    let mut writer =
        WavWriter::create(path, spec).map_err(|e| format!("WAV create error: {e}"))?;
    let scale = 8_388_607.0_f32;
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * scale).round() as i32;
        writer
            .write_sample(v)
            .map_err(|e| format!("WAV write error: {e}"))?;
    }
    writer
        .finalize()
        .map_err(|e| format!("WAV finalize error: {e}"))
}

fn write_mp3_320k(path: &Path, samples: &[f32], sr: u32) -> Result<(), String> {
    let frames = samples.len() / 2;
    let mut left = Vec::with_capacity(frames);
    let mut right = Vec::with_capacity(frames);
    for i in 0..frames {
        left.push((samples[i * 2].clamp(-1.0, 1.0) * 32767.0).round() as i16);
        right.push((samples[i * 2 + 1].clamp(-1.0, 1.0) * 32767.0).round() as i16);
    }

    let mut mp3_encoder = Builder::new().ok_or("Failed to create MP3 encoder")?;
    mp3_encoder
        .set_num_channels(2)
        .map_err(|e| format!("MP3 channels error: {e:?}"))?;
    mp3_encoder
        .set_sample_rate(sr)
        .map_err(|e| format!("MP3 sr error: {e:?}"))?;
    mp3_encoder
        .set_brate(Bitrate::Kbps320)
        .map_err(|e| format!("MP3 bitrate error: {e:?}"))?;
    mp3_encoder
        .set_quality(Quality::Best)
        .map_err(|e| format!("MP3 quality error: {e:?}"))?;
    let mut mp3_encoder = mp3_encoder
        .build()
        .map_err(|e| format!("MP3 build error: {e:?}"))?;

    let mut mp3_out = Vec::with_capacity(mp3lame_encoder::max_required_buffer_size(frames));
    let input = DualPcm {
        left: &left,
        right: &right,
    };
    mp3_out.reserve(mp3lame_encoder::max_required_buffer_size(frames));
    let encoded_size = mp3_encoder
        .encode(input, mp3_out.spare_capacity_mut())
        .map_err(|e| format!("MP3 encode error: {e:?}"))?;
    unsafe {
        mp3_out.set_len(mp3_out.len() + encoded_size);
    }

    let flush_size = mp3_encoder
        .flush::<FlushNoGap>(mp3_out.spare_capacity_mut())
        .map_err(|e| format!("MP3 flush error: {e:?}"))?;
    unsafe {
        mp3_out.set_len(mp3_out.len() + flush_size);
    }

    let mut file = File::create(path).map_err(|e| format!("MP3 create error: {e}"))?;
    file.write_all(&mp3_out)
        .map_err(|e| format!("MP3 write error: {e}"))?;
    Ok(())
}

pub fn analyze_file_native(input_path: &Path) -> Result<TrackMetrics, String> {
    let deck = DeckBuffer::load_from_file(input_path)?;
    analyze_interleaved(&deck.samples, TARGET_SR)
}
