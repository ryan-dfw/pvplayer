//! Estimate the video time corresponding to song time zero.
use anyhow::{Context, Result, bail};
use rustfft::{FftPlanner, num_complex::Complex32};
use std::{path::Path, process::Command};

// A sample is 0.25 ms, finer than the integer-millisecond sticker.
const RATE: usize = 4000;
const MIN_OVERLAP: usize = 3 * RATE;

pub(super) fn propose(song: &Path, video: &Path) -> Result<Option<i64>> {
    Ok(estimate(
        &decode_mono(song, RATE, 0, 120)?,
        &decode_mono(video, RATE, 0, 120)?,
    ))
}

pub(super) fn decode_mono(
    path: &Path,
    rate: usize,
    start_ms: u64,
    seconds: u32,
) -> Result<Vec<f32>> {
    // first_pts=0 preserves a delayed audio stream's start on the media timeline.
    let output = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-ss"])
        .arg(format!("{}.{:03}", start_ms / 1000, start_ms % 1000))
        .arg("-t")
        .arg(seconds.to_string())
        .arg("-af")
        .arg(format!("aresample={rate}:first_pts=0"))
        .args(["-ac", "1", "-f", "f32le", "pipe:1"])
        .output()
        .context("Could not run ffmpeg")?;
    if !output.status.success() {
        bail!(
            "ffmpeg could not read {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output
        .stdout
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect())
}

fn estimate(song: &[f32], video: &[f32]) -> Option<i64> {
    if song.len().min(video.len()) < MIN_OVERLAP {
        return None;
    }
    let lag = correlation_lag(song, video, MIN_OVERLAP)?;
    // Re-estimate the lag independently in thirds of the first minute of
    // shared audio. Different mixes can have a sharp timing peak even when
    // their raw amplitudes correlate poorly.
    let aligned_song = &song[(-lag).max(0) as usize..];
    let aligned_video = &video[lag.max(0) as usize..];
    let overlap = aligned_song.len().min(aligned_video.len()).min(60 * RATE);
    let span = overlap / 3;
    let agreeing = aligned_song[..3 * span]
        .chunks_exact(span)
        .zip(aligned_video[..3 * span].chunks_exact(span))
        .filter(|(song, video)| {
            correlation_lag(song, video, span / 2)
                .is_some_and(|residual| residual.unsigned_abs() <= 2 * RATE / 1000)
        })
        .take(2)
        .count();
    (agreeing == 2).then(|| (lag as f64 * 1000.0 / RATE as f64).round() as i64)
}

/// Signed shift (video sample minus song sample) for a distinct correlation peak.
fn correlation_lag(song: &[f32], video: &[f32], min_overlap: usize) -> Option<isize> {
    // Zero padding makes the FFT cover positive and negative shifts without wraparound.
    let len = (song.len() + video.len() - 1).next_power_of_two();
    let mut planner = FftPlanner::new();
    let fft = planner.plan_fft_forward(len);
    let spectrum = |samples: &[f32]| {
        let mut bins = vec![Complex32::default(); len];
        for (bin, &sample) in bins.iter_mut().zip(samples) {
            bin.re = sample;
        }
        fft.process(&mut bins);
        bins
    };
    let mut cross = spectrum(video);
    for (i, (v, s)) in cross.iter_mut().zip(spectrum(song)).enumerate() {
        let hz = i.min(len - i) * RATE / len;
        let product = *v * s.conj();
        // Partial PHAT weighting sharpens the peak across different audio masters.
        *v = if (50..=1800).contains(&hz) {
            product / product.norm().max(1e-12).powf(0.75)
        } else {
            Complex32::default()
        };
    }
    planner.plan_fft_inverse(len).process(&mut cross);

    let first = min_overlap as isize - song.len() as isize;
    let last = (video.len() - min_overlap) as isize;
    let score = |lag: isize| cross[lag.rem_euclid(len as isize) as usize].re.abs();
    let lag = (first..=last).max_by(|&a, &b| score(a).total_cmp(&score(b)))?;
    let peak = score(lag);
    let mut rival = 0.0_f32;
    let mut power = 0.0;
    for shift in first..=last {
        let value = score(shift);
        power += f64::from(value).powi(2);
        if shift.abs_diff(lag) > RATE / 20 {
            rival = rival.max(value);
        }
    }
    let rms = (power / (last - first + 1) as f64).sqrt();
    if peak <= 0.0 || f64::from(peak) < 8.0 * rms || peak < 1.5 * rival {
        return None;
    }

    Some(lag)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(mut state: u32) -> Vec<f32> {
        (0..RATE * 6)
            .map(|_| {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                (state >> 8) as f32 / (1 << 23) as f32 - 1.0
            })
            .collect()
    }

    #[test]
    fn signed_offsets_include_zero_and_inverted_polarity() {
        let song = noise(17);
        let mut video = vec![0.0; RATE * 2];
        video.extend(song.iter().map(|x| -0.25 * x));
        assert_eq!(estimate(&song, &video), Some(2000));
        assert_eq!(estimate(&video, &song), Some(-2000));
        assert_eq!(estimate(&song, &song), Some(0));
    }

    #[test]
    fn no_proposal_for_silence_unrelated_or_ambiguous_audio() {
        let song = noise(17);
        assert_eq!(estimate(&song, &vec![0.0; song.len()]), None);
        assert_eq!(estimate(&song, &noise(42)), None);
        assert_eq!(estimate(&song, &song.repeat(2)), None);
    }

    #[test]
    fn weak_shared_audio_must_align_in_separate_windows() {
        let song = noise(17);
        let background = noise(42);
        let mut video: Vec<_> = song
            .iter()
            .zip(&background)
            .map(|(s, n)| 0.12 * s + n)
            .collect();
        assert_eq!(estimate(&song, &video), Some(0));

        let end = song.len() * 2 / 3;
        video[..end].copy_from_slice(&background[..end]);
        assert_eq!(estimate(&song, &video), None);
    }
}
