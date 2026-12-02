//! Минималистичный PCM/Float WAV I/O без внешних зависимостей + загрузка MP3/FLAC через `ffmpeg`.

use anyhow::{anyhow, bail, Context, Result};
use std::io::Write;
use std::path::Path;
use std::process::Command;

/// Записать моно `f32` (`-1.0..=1.0`) как 16-битный стерео WAV (L == R — универсально для плееров и XR18).
pub fn write_wav_16bit_stereo_from_mono(path: &Path, mono: &[f32], sample_rate: u32) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let num_channels: u16 = 2;
    let bits_per_sample: u16 = 16;
    let block_align = num_channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * block_align as u32;
    let data_bytes = (mono.len() as u64)
        .checked_mul(block_align as u64)
        .ok_or_else(|| anyhow!("слишком большой WAV"))?;
    if data_bytes > (u32::MAX as u64 - 44) {
        bail!("размер WAV превышает 4 ГБ");
    }
    let data_size = data_bytes as u32;
    let riff_size = 36 + data_size;

    let mut f = std::io::BufWriter::new(
        std::fs::File::create(path).with_context(|| format!("создание {}", path.display()))?,
    );
    f.write_all(b"RIFF")?;
    f.write_all(&riff_size.to_le_bytes())?;
    f.write_all(b"WAVE")?;

    // fmt chunk
    f.write_all(b"fmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?; // PCM
    f.write_all(&num_channels.to_le_bytes())?;
    f.write_all(&sample_rate.to_le_bytes())?;
    f.write_all(&byte_rate.to_le_bytes())?;
    f.write_all(&block_align.to_le_bytes())?;
    f.write_all(&bits_per_sample.to_le_bytes())?;

    // data chunk
    f.write_all(b"data")?;
    f.write_all(&data_size.to_le_bytes())?;

    let mut frame_buf = [0u8; 4];
    for &s in mono {
        let clamped = s.clamp(-1.0, 1.0);
        let q = (clamped * 32767.0).round() as i16;
        let bytes = q.to_le_bytes();
        frame_buf[0] = bytes[0];
        frame_buf[1] = bytes[1];
        frame_buf[2] = bytes[0];
        frame_buf[3] = bytes[1];
        f.write_all(&frame_buf)?;
    }
    f.flush()?;
    Ok(())
}

/// Записать моно `f32` как 16-битный моно WAV (удобно для отладки и сохранения записей).
#[allow(dead_code)]
pub fn write_wav_16bit_mono(path: &Path, mono: &[f32], sample_rate: u32) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let num_channels: u16 = 1;
    let bits_per_sample: u16 = 16;
    let block_align = num_channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * block_align as u32;
    let data_size = (mono.len() * 2) as u32;
    let riff_size = 36 + data_size;

    let mut f = std::io::BufWriter::new(
        std::fs::File::create(path).with_context(|| format!("создание {}", path.display()))?,
    );
    f.write_all(b"RIFF")?;
    f.write_all(&riff_size.to_le_bytes())?;
    f.write_all(b"WAVE")?;
    f.write_all(b"fmt ")?;
    f.write_all(&16u32.to_le_bytes())?;
    f.write_all(&1u16.to_le_bytes())?;
    f.write_all(&num_channels.to_le_bytes())?;
    f.write_all(&sample_rate.to_le_bytes())?;
    f.write_all(&byte_rate.to_le_bytes())?;
    f.write_all(&block_align.to_le_bytes())?;
    f.write_all(&bits_per_sample.to_le_bytes())?;
    f.write_all(b"data")?;
    f.write_all(&data_size.to_le_bytes())?;

    for &s in mono {
        let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        f.write_all(&q.to_le_bytes())?;
    }
    f.flush()?;
    Ok(())
}

/// Прочитать WAV-файл (PCM 8/16/24/32 или IEEE Float 32, моно/многоканальный) и свести в моно `f32`.
pub fn read_wav_mono(path: &Path) -> Result<(Vec<f32>, u32)> {
    let data = std::fs::read(path).with_context(|| format!("чтение WAV {}", path.display()))?;
    parse_wav_bytes_mono(&data)
}

pub fn parse_wav_bytes_mono(data: &[u8]) -> Result<(Vec<f32>, u32)> {
    if data.len() < 44 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        bail!("некорректный заголовок RIFF/WAVE");
    }

    let mut audio_format: u16 = 0;
    let mut channels: u16 = 0;
    let mut sample_rate: u32 = 0;
    let mut bits_per_sample: u16 = 0;
    let mut raw_audio: Option<&[u8]> = None;

    let mut pos = 12usize;
    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let size = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
            as usize;
        pos += 8;
        let end = pos.saturating_add(size).min(data.len());
        let chunk = &data[pos..end];

        if id == b"fmt " && chunk.len() >= 16 {
            audio_format = u16::from_le_bytes([chunk[0], chunk[1]]);
            channels = u16::from_le_bytes([chunk[2], chunk[3]]);
            sample_rate = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            bits_per_sample = u16::from_le_bytes([chunk[14], chunk[15]]);
            if audio_format == 0xFFFE && chunk.len() >= 40 {
                // WAVE_FORMAT_EXTENSIBLE: subformat GUID first 2 bytes
                audio_format = u16::from_le_bytes([chunk[24], chunk[25]]);
            }
        } else if id == b"data" {
            raw_audio = Some(chunk);
            break;
        }
        pos = end + (size & 1); // выравнивание по 2 байта
    }

    let raw = raw_audio.ok_or_else(|| anyhow!("в WAV отсутствует data-чанк"))?;
    if channels == 0 || sample_rate == 0 {
        bail!("некорректные параметры fmt (ch={channels}, sr={sample_rate})");
    }
    let ch = channels as usize;
    let bytes_per_sample = (bits_per_sample / 8) as usize;
    if bytes_per_sample == 0 {
        bail!("некорректная разрядность WAV: {bits_per_sample}");
    }
    let frame_bytes = ch * bytes_per_sample;
    let n_frames = raw.len() / frame_bytes;
    let mut mono = Vec::with_capacity(n_frames);

    for f_idx in 0..n_frames {
        let base = f_idx * frame_bytes;
        let mut sum = 0.0f32;
        for c in 0..ch {
            let o = base + c * bytes_per_sample;
            let s = match (audio_format, bits_per_sample) {
                (1, 8) => (raw[o] as f32 / 127.5) - 1.0,
                (1, 16) => i16::from_le_bytes([raw[o], raw[o + 1]]) as f32 / 32768.0,
                (1, 24) => {
                    let b0 = raw[o] as i32;
                    let b1 = (raw[o + 1] as i32) << 8;
                    let b2 = ((raw[o + 2] as i8) as i32) << 16;
                    (b0 | b1 | b2) as f32 / 8_388_608.0
                }
                (1, 32) => {
                    i32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]) as f32
                        / 2_147_483_648.0
                }
                (3, 32) => f32::from_le_bytes([raw[o], raw[o + 1], raw[o + 2], raw[o + 3]]),
                _ => bail!("неподдерживаемый формат WAV: fmt={audio_format}, bits={bits_per_sample}"),
            };
            sum += s;
        }
        mono.push(sum / ch as f32);
    }

    Ok((mono, sample_rate))
}

/// Простой линейный ресемплинг (достаточно для синхронизации и анализа с 44.1 ↔ 48 кГц).
pub fn resample_linear(input: &[f32], src_sr: u32, dst_sr: u32) -> Vec<f32> {
    if src_sr == dst_sr || input.is_empty() {
        return input.to_vec();
    }
    let ratio = dst_sr as f64 / src_sr as f64;
    let out_len = ((input.len() as f64) * ratio).round().max(1.0) as usize;
    let mut out = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let src_pos = (i as f64) / ratio;
        let idx = (src_pos.floor() as usize).min(input.len() - 1);
        let next = (idx + 1).min(input.len() - 1);
        let frac = (src_pos - idx as f64) as f32;
        out.push(input[idx] * (1.0 - frac) + input[next] * frac);
    }
    out
}

/// Загрузить любой аудиофайл в моно `48 000 Гц`.
/// Для `.wav` работает нативно без внешних программ; для `.mp3/.flac/.ogg/.m4a` вызывает `ffmpeg`.
pub fn load_audio_mono_48k(path: &Path) -> Result<Vec<f32>> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "wav" {
        let (mono, sr) = read_wav_mono(path)?;
        return Ok(resample_linear(&mono, sr, super::manifest::CALIB_SAMPLE_RATE));
    }

    let output = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-i",
            path.to_str().ok_or_else(|| anyhow!("некорректный UTF-8 путь"))?,
            "-ac",
            "1",
            "-ar",
            &super::manifest::CALIB_SAMPLE_RATE.to_string(),
            "-f",
            "f32le",
            "pipe:1",
        ])
        .output()
        .with_context(|| {
            format!(
                "для чтения .{ext} нужен ffmpeg в PATH (или сконвертируйте файл в .wav)"
            )
        })?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        bail!("ffmpeg не смог декодировать {}: {}", path.display(), err.trim());
    }
    let bytes = &output.stdout;
    let n = bytes.len() / 4;
    let mut mono = Vec::with_capacity(n);
    for chunk in bytes.chunks_exact(4) {
        mono.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
    }
    if mono.is_empty() {
        bail!("ffmpeg вернул пустой аудиопоток для {}", path.display());
    }
    Ok(mono)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_roundtrip_16bit_stereo() {
        let dir = std::env::temp_dir().join("bitbybeat_test_wav");
        let path = dir.join("roundtrip.wav");
        let src: Vec<f32> = (0..480)
            .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48000.0).sin() * 0.5)
            .collect();
        write_wav_16bit_stereo_from_mono(&path, &src, 48000).unwrap();
        let (decoded, sr) = read_wav_mono(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(sr, 48000);
        assert_eq!(decoded.len(), src.len());
        let max_err = src
            .iter()
            .zip(&decoded)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_err < 1e-3, "max_err={max_err}");
    }

    #[test]
    fn resample_44100_to_48000_preserves_duration() {
        let src = vec![0.25f32; 44_100];
        let dst = resample_linear(&src, 44_100, 48_000);
        assert_eq!(dst.len(), 48_000);
        assert!((dst[24_000] - 0.25).abs() < 1e-5);
    }
}
