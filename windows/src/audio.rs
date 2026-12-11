use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use parking_lot::Mutex;
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use tracing::{info, warn};

const TARGET_BUFFER_MS: usize = 35;
const MAX_BUFFER_MS: usize = 95;
const RING_CAPACITY_MS: usize = 250;

#[derive(Debug, Clone)]
pub struct AudioStats {
    pub device_name: String,
    pub sample_rate: u32,
    pub buffered_ms: u32,
    pub underruns: u64,
}

struct ResampleProd {
    prod: HeapProd<f32>,
    resample_phase: f64,
    prev_frame: [f32; 2],
}

/// Thread-safe (`Send + Sync`) handle for pushing PCM audio and reading/adjusting volume & stats.
#[derive(Clone)]
pub struct AudioHandle {
    inner: Arc<AudioHandleInner>,
}

struct AudioHandleInner {
    writer: Mutex<ResampleProd>,
    out_sample_rate: u32,
    out_channels: u16,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    underruns: Arc<AtomicU64>,
    device_name: String,
}

/// Owns the WASAPI `cpal::Stream` on the thread that created it; drop stops audio playback.
pub struct AudioPlayer {
    _stream: Option<Stream>,
    handle: AudioHandle,
}

impl AudioPlayer {
    pub fn new() -> Result<Self> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow!("找不到可用的 Windows 音訊輸出裝置"))?;
        let device_name = device.name().unwrap_or_else(|_| "Default Audio".to_string());
        let supported = device
            .default_output_config()
            .context("無法讀取預設音訊裝置設定")?;

        let out_sample_rate = supported.sample_rate().0;
        let out_channels = supported.channels().max(1);
        let sample_format = supported.sample_format();
        let config: StreamConfig = supported.into();

        let cap_samples =
            (out_sample_rate as usize * out_channels as usize * RING_CAPACITY_MS) / 1000;
        let rb = HeapRb::<f32>::new(cap_samples.max(4096));
        let (prod, mut cons) = rb.split();

        let volume_bits = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let muted = Arc::new(AtomicBool::new(false));
        let underruns = Arc::new(AtomicU64::new(0));

        let vol_c = Arc::clone(&volume_bits);
        let mute_c = Arc::clone(&muted);
        let under_c = Arc::clone(&underruns);

        let err_fn = |err| warn!("WASAPI audio stream error: {err}");

        let stream = match sample_format {
            SampleFormat::F32 => device.build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    fill_f32_output(&mut cons, data, &vol_c, &mute_c, &under_c);
                },
                err_fn,
                None,
            )?,
            SampleFormat::I16 => device.build_output_stream(
                &config,
                move |data: &mut [i16], _| {
                    let mut tmp = vec![0.0f32; data.len()];
                    fill_f32_output(&mut cons, &mut tmp, &vol_c, &mute_c, &under_c);
                    for (dst, src) in data.iter_mut().zip(tmp.iter()) {
                        *dst = (src.clamp(-1.0, 1.0) * 32767.0) as i16;
                    }
                },
                err_fn,
                None,
            )?,
            other => {
                return Err(anyhow!("不支援的音訊輸出格式: {other:?}"));
            }
        };

        stream.play().context("無法啟動 WASAPI 音訊播放")?;
        info!(
            device = %device_name,
            out_sample_rate,
            out_channels,
            ?sample_format,
            "WASAPI audio player started"
        );

        let handle = AudioHandle {
            inner: Arc::new(AudioHandleInner {
                writer: Mutex::new(ResampleProd {
                    prod,
                    resample_phase: 0.0,
                    prev_frame: [0.0, 0.0],
                }),
                out_sample_rate,
                out_channels,
                volume_bits,
                muted,
                underruns,
                device_name,
            }),
        };

        Ok(Self {
            _stream: Some(stream),
            handle,
        })
    }

    pub fn handle(&self) -> AudioHandle {
        self.handle.clone()
    }

    #[cfg(test)]
    pub fn new_headless(out_sample_rate: u32, out_channels: u16) -> (Self, HeapCons<f32>) {
        let cap_samples =
            (out_sample_rate as usize * out_channels as usize * RING_CAPACITY_MS) / 1000;
        let rb = HeapRb::<f32>::new(cap_samples.max(4096));
        let (prod, cons) = rb.split();
        let handle = AudioHandle {
            inner: Arc::new(AudioHandleInner {
                writer: Mutex::new(ResampleProd {
                    prod,
                    resample_phase: 0.0,
                    prev_frame: [0.0, 0.0],
                }),
                out_sample_rate,
                out_channels,
                volume_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
                muted: Arc::new(AtomicBool::new(false)),
                underruns: Arc::new(AtomicU64::new(0)),
                device_name: "Headless".to_string(),
            }),
        };
        (
            Self {
                _stream: None,
                handle,
            },
            cons,
        )
    }
}

impl AudioHandle {
    pub fn set_volume(&self, vol: f32) {
        self.inner
            .volume_bits
            .store(vol.clamp(0.0, 1.5).to_bits(), Ordering::Relaxed);
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.inner.volume_bits.load(Ordering::Relaxed))
    }

    pub fn set_muted(&self, muted: bool) {
        self.inner.muted.store(muted, Ordering::Relaxed);
    }

    pub fn is_muted(&self) -> bool {
        self.inner.muted.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> AudioStats {
        let samples_per_ms =
            (self.inner.out_sample_rate as usize * self.inner.out_channels as usize) / 1000;
        let occupied = self.inner.writer.lock().prod.occupied_len();
        let buffered_ms = if samples_per_ms > 0 {
            (occupied / samples_per_ms) as u32
        } else {
            0
        };
        AudioStats {
            device_name: self.inner.device_name.clone(),
            sample_rate: self.inner.out_sample_rate,
            buffered_ms,
            underruns: self.inner.underruns.load(Ordering::Relaxed),
        }
    }

    /// Push interleaved signed 16-bit PCM frames into the low-latency ring buffer.
    pub fn push_pcm_i16(&self, samples: &[i16], src_rate: u32, src_channels: u16) {
        if samples.is_empty() || src_rate == 0 || src_channels == 0 {
            return;
        }

        let src_ch = src_channels as usize;
        let out_ch = self.inner.out_channels as usize;
        let out_rate = self.inner.out_sample_rate;
        let src_frames = samples.len() / src_ch;
        if src_frames == 0 {
            return;
        }

        let mut stereo_in: Vec<[f32; 2]> = Vec::with_capacity(src_frames);
        for frame in samples.chunks_exact(src_ch) {
            let l = frame[0] as f32 / 32768.0;
            let r = if src_ch >= 2 {
                frame[1] as f32 / 32768.0
            } else {
                l
            };
            stereo_in.push([l, r]);
        }

        let mut writer = self.inner.writer.lock();
        let mut out_samples = Vec::with_capacity(src_frames * out_ch + 16);
        if src_rate == out_rate {
            for [l, r] in &stereo_in {
                push_channels(&mut out_samples, *l, *r, out_ch);
            }
        } else {
            let step = src_rate as f64 / out_rate as f64;
            let mut pos = writer.resample_phase;
            let len = stereo_in.len() as f64;
            while pos < len {
                let idx = pos.floor() as isize;
                let frac = (pos - idx as f64) as f32;
                let s0 = if idx < 0 {
                    writer.prev_frame
                } else {
                    stereo_in[idx as usize]
                };
                let s1 = if (idx + 1) as usize >= stereo_in.len() {
                    stereo_in[stereo_in.len() - 1]
                } else {
                    stereo_in[(idx + 1) as usize]
                };
                let l = s0[0] + (s1[0] - s0[0]) * frac;
                let r = s0[1] + (s1[1] - s0[1]) * frac;
                push_channels(&mut out_samples, l, r, out_ch);
                pos += step;
            }
            writer.resample_phase = pos - len;
        }
        if let Some(last) = stereo_in.last() {
            writer.prev_frame = *last;
        }

        let max_samples = (out_rate as usize * out_ch * MAX_BUFFER_MS) / 1000;
        let target_samples = (out_rate as usize * out_ch * TARGET_BUFFER_MS) / 1000;
        if writer.prod.occupied_len() + out_samples.len() > max_samples {
            if out_samples.len() >= target_samples {
                let start = out_samples.len() - target_samples;
                writer.prod.push_slice(&out_samples[start..]);
            }
            // Otherwise skip excess burst so buffer naturally drains down toward TARGET_BUFFER_MS
            return;
        }

        let _ = writer.prod.push_slice(&out_samples);
    }
}

#[inline]
fn push_channels(dst: &mut Vec<f32>, l: f32, r: f32, out_ch: usize) {
    match out_ch {
        1 => dst.push((l + r) * 0.5),
        2 => {
            dst.push(l);
            dst.push(r);
        }
        n => {
            dst.push(l);
            dst.push(r);
            for _ in 2..n {
                dst.push(0.0);
            }
        }
    }
}

fn fill_f32_output(
    cons: &mut HeapCons<f32>,
    data: &mut [f32],
    volume_bits: &AtomicU32,
    muted: &AtomicBool,
    underruns: &AtomicU64,
) {
    let read = cons.pop_slice(data);
    if read < data.len() {
        underruns.fetch_add(1, Ordering::Relaxed);
        if read > 0 {
            let fade_len = read.min(32);
            let start = read - fade_len;
            for (i, sample) in data[start..read].iter_mut().enumerate() {
                let gain = 1.0 - (i as f32 / fade_len as f32);
                *sample *= gain;
            }
        }
        data[read..].fill(0.0);
    }

    if muted.load(Ordering::Relaxed) {
        data.fill(0.0);
    } else {
        let vol = f32::from_bits(volume_bits.load(Ordering::Relaxed));
        if (vol - 1.0).abs() > f32::EPSILON {
            for s in data.iter_mut() {
                *s = (*s * vol).clamp(-1.0, 1.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_and_pull_48khz_stereo_pcm() {
        let (player, mut cons) = AudioPlayer::new_headless(48_000, 2);
        let handle = player.handle();
        let input: Vec<i16> = (0..960)
            .flat_map(|i| {
                let v = ((i as f32 * 0.1).sin() * 16000.0) as i16;
                [v, -v]
            })
            .collect();
        handle.push_pcm_i16(&input, 48_000, 2);
        assert_eq!(handle.stats().buffered_ms, 20);

        let mut out = vec![0.0f32; 1920];
        let underruns = AtomicU64::new(0);
        fill_f32_output(
            &mut cons,
            &mut out,
            &AtomicU32::new(1.0f32.to_bits()),
            &AtomicBool::new(false),
            &underruns,
        );
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        assert!(out[0].abs() < 0.001);
        assert!((out[2] + out[3]).abs() < 0.0001);
    }

    #[test]
    fn resamples_44100_to_48000() {
        let (player, _cons) = AudioPlayer::new_headless(48_000, 2);
        let handle = player.handle();
        let input = vec![1000i16; 441 * 2];
        handle.push_pcm_i16(&input, 44_100, 2);
        assert!((9..=11).contains(&handle.stats().buffered_ms));
    }
}
