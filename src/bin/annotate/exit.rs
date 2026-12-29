//! Find where a video should stop: the start of loud audio that isn't the
//! song, such as a commercial appended after it.
//!
//! Quiet scenes, sound effects, silent logos and black are left alone.
use super::sync::decode_mono;
use anyhow::{Context, Result, bail};
use rustfft::{Fft, FftPlanner, num_complex::Complex32};
use std::{path::Path, process::Command, sync::Arc};

const RATE: usize = 8000;
/// Levels and matches are measured on steps this long.
const STEP: usize = RATE / 4;
const STEPS_PER_SECOND: usize = RATE / STEP;
/// The song is looked for from this long before its end onwards.
const TAIL_SECONDS: usize = 30;
/// New audio must last this long to count, so sound effects don't.
const LOUD_STEPS: usize = 2 * STEPS_PER_SECOND;
/// Loud means within this many dB of the song's typical level.
const LOUD_DB: f32 = 9.0;
/// A step this far below the song's typical level is a pause.
const PAUSE_DB: f32 = 18.0;
/// What [`Matcher::score`] gives for unrelated audio, about.
const NO_MATCH: f32 = 6.2;
/// The song counts as recognized if it typically scores at least this.
/// Measured on 25 linked songs: 58 to 120 at the right offset, except one
/// with a different mix at 8.7; 5.8 to 7.3 at a wrong offset.
const RECOGNIZED: f32 = 8.0;
/// A single second scoring this much is the song, however well the rest
/// matches. Fades and sparse passages score well below the typical second.
const CERTAIN: f32 = 15.0;
/// New audio starting longer than this before the song file ends is more
/// likely a different edit of the song than something after it.
const EARLIEST_SECONDS: usize = 10;
/// Longer than any song or video; `ffmpeg` stops at the end of the file.
const WHOLE_FILE_SECONDS: u32 = 3 * 3600;

/// What follows the song in its video.
#[derive(Debug, PartialEq)]
pub(super) enum Ending {
    /// Nothing that needs cutting.
    Clean,
    /// Loud new audio follows. Stop at this position in the video, in ms.
    Cut(i64),
    /// The song wasn't recognized near its end, so nothing after it can be
    /// told apart from it.
    Unclear,
}

/// Looks past the end of `song` in `video`, given the video's `pv_in_ms`.
///
/// If a black gap leads into the new audio, the cut is in the middle of it,
/// so the frame mpv holds is black. Otherwise it is just before the audio.
///
/// # Errors
///
/// Returns an error if `ffmpeg` can't be run or can't read a file.
pub(super) fn find(song: &Path, video: &Path, start_offset_ms: i64) -> Result<Ending> {
    let song = decode_mono(song, RATE, 0, WHOLE_FILE_SECONDS)?;
    let audio = decode_mono(video, RATE, 0, WHOLE_FILE_SECONDS)?;
    let offset = start_offset_ms as isize * (RATE / 1000) as isize;

    let onset = match new_audio(&song, &audio, offset) {
        NewAudio::None => return Ok(Ending::Clean),
        NewAudio::Unclear => return Ok(Ending::Unclear),
        NewAudio::At(sample) => sample as f64 / RATE as f64,
    };

    // The picture may change a little before or after the sound does.
    let cut = black_gaps(video, onset - 6.0, onset + 2.0)?
        .into_iter()
        .rfind(|&(_, end)| end >= onset - 3.0)
        .map_or(onset - 0.05, |(start, end)| (start + end) / 2.0);

    Ok(Ending::Cut((cut * 1000.0).round() as i64))
}

#[derive(Debug, PartialEq)]
enum NewAudio {
    None,
    /// Sample in the video where it starts.
    At(usize),
    Unclear,
}

/// Finds the first loud, sustained audio in `video` after the last place it
/// still matches `song`, whose first sample is at `offset` in the video.
fn new_audio(song: &[f32], video: &[f32], offset: isize) -> NewAudio {
    let song_end = song.len() as isize + offset;
    // The part of the video before the tail, where the song is known to play.
    let body_start = offset.max(0) as usize;
    let tail_start = (song_end - (TAIL_SECONDS * RATE) as isize).max(0) as usize;
    if tail_start <= body_start + 10 * RATE {
        return NewAudio::Unclear;
    }
    if video.len() <= tail_start {
        return NewAudio::None;
    }

    let matcher = Matcher::new();
    let typical_match = median(
        (body_start..tail_start)
            .step_by(5 * RATE)
            .filter_map(|at| matcher.score(song, video, offset, at))
            .collect(),
    );
    if typical_match < RECOGNIZED {
        return NewAudio::Unclear;
    }
    let typical_level = median(
        (body_start..tail_start)
            .step_by(RATE)
            .map(|at| level(video, at, RATE))
            .collect(),
    );

    let threshold = ((typical_match + NO_MATCH) / 2.0).min(CERTAIN);
    let last_match = (tail_start..song_end.max(0) as usize)
        .step_by(STEP)
        .rfind(|&at| {
            matcher
                .score(song, video, offset, at)
                .is_some_and(|score| score >= threshold)
        });
    let Some(last_match) = last_match else {
        return NewAudio::Unclear;
    };

    let steps: Vec<f32> = (last_match + RATE..video.len().saturating_sub(STEP - 1))
        .step_by(STEP)
        .map(|at| level(video, at, STEP))
        .collect();

    // A run may start with silence, so step over that to where it gets loud.
    let onset = steps.windows(LOUD_STEPS).position(|run| {
        let mean = run.iter().map(|db| 10_f32.powf(db / 10.0)).sum::<f32>() / run.len() as f32;
        run[0] >= typical_level - PAUSE_DB
            && 10.0 * mean.log10() >= typical_level - LOUD_DB
            && run
                .iter()
                .filter(|&&db| db < typical_level - PAUSE_DB)
                .count()
                <= LOUD_STEPS / 4
    });

    match onset.map(|step| last_match + RATE + step * STEP) {
        Some(at) if (at + EARLIEST_SECONDS * RATE) as isize >= song_end => NewAudio::At(at),
        Some(_) => NewAudio::Unclear,
        None => NewAudio::None,
    }
}

/// Compares song and video a second at a time.
struct Matcher {
    forward: Arc<dyn Fft<f32>>,
    inverse: Arc<dyn Fft<f32>>,
}

impl Matcher {
    /// How far the two may sit from `offset` and still match: 80 ms.
    const SLACK: usize = RATE * 80 / 1000;
    /// Room for a second of each plus the slack, without wraparound.
    const LEN: usize = 1 << 15;

    fn new() -> Self {
        let mut planner = FftPlanner::new();
        Self {
            forward: planner.plan_fft_forward(Self::LEN),
            inverse: planner.plan_fft_inverse(Self::LEN),
        }
    }

    /// How sharply song and video line up over the second of video at `at`:
    /// the correlation peak near `offset`, relative to the correlation's RMS.
    /// About [`NO_MATCH`] if they are unrelated. `None` where either has run
    /// out or is silent.
    ///
    /// Weighted like [`super::sync`]'s matcher, so different masters of the
    /// same recording still match.
    fn score(&self, song: &[f32], video: &[f32], offset: isize, at: usize) -> Option<f32> {
        let song_at = usize::try_from(at as isize - offset).ok()?;
        let song = song.get(song_at..song_at + RATE)?;
        let video = video.get(at.checked_sub(Self::SLACK)?..at + RATE + Self::SLACK)?;
        if level(song, 0, song.len()) < -60.0 || level(video, 0, video.len()) < -60.0 {
            return None;
        }

        let mut cross = self.spectrum(video);
        for (i, (v, s)) in cross.iter_mut().zip(self.spectrum(song)).enumerate() {
            let hz = i.min(Self::LEN - i) * RATE / Self::LEN;
            let product = *v * s.conj();
            *v = if (50..=3600).contains(&hz) {
                product / product.norm().max(1e-12).powf(0.75)
            } else {
                Complex32::default()
            };
        }
        self.inverse.process(&mut cross);

        let power = cross.iter().map(|c| c.re * c.re).sum::<f32>() / Self::LEN as f32;
        let peak = cross[..=2 * Self::SLACK]
            .iter()
            .fold(0.0_f32, |peak, c| peak.max(c.re.abs()));
        Some(peak / power.sqrt().max(1e-12))
    }

    fn spectrum(&self, samples: &[f32]) -> Vec<Complex32> {
        let mut bins = vec![Complex32::default(); Self::LEN];
        for (bin, &sample) in bins.iter_mut().zip(samples) {
            bin.re = sample;
        }
        self.forward.process(&mut bins);
        bins
    }
}

/// RMS level in dB of the `len` samples at `at`.
fn level(samples: &[f32], at: usize, len: usize) -> f32 {
    let samples = &samples[at..(at + len).min(samples.len())];
    let power = samples.iter().map(|x| x * x).sum::<f32>() / samples.len().max(1) as f32;
    10.0 * power.max(1e-12).log10()
}

fn median(mut values: Vec<f32>) -> f32 {
    values.sort_by(f32::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

/// Black stretches of at least 0.1 s between `from` and `to`, in seconds.
fn black_gaps(video: &Path, from: f64, to: f64) -> Result<Vec<(f64, f64)>> {
    let from = from.max(0.0);
    let output = Command::new("ffmpeg")
        .args(["-nostdin", "-hide_banner", "-ss", &format!("{from:.3}")])
        .arg("-i")
        .arg(video)
        .args(["-t", &format!("{:.3}", to - from), "-map", "0:v:0"])
        .args(["-vf", "scale=320:-2,blackdetect=d=0.1"])
        .args(["-f", "null", "-"])
        .output()
        .context("Could not run ffmpeg")?;
    let log = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        bail!(
            "ffmpeg could not read {}: {}",
            video.display(),
            log.trim().lines().last().unwrap_or_default()
        );
    }

    let field = |line: &str, name: &str| -> Option<f64> {
        let value = line.split_once(name)?.1;
        value.split_whitespace().next()?.parse().ok()
    };
    Ok(log
        .lines()
        .filter_map(|line| {
            Some((
                from + field(line, "black_start:")?,
                from + field(line, "black_end:")?,
            ))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Noise whose loudness changes four times a second, like music.
    fn audio(mut state: u32, seconds: usize, gain: f32) -> Vec<f32> {
        let mut next = move || {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state >> 8) as f32 / (1 << 23) as f32 - 1.0
        };
        (0..seconds * STEPS_PER_SECOND)
            .flat_map(|_| {
                let beat = gain * (0.6 + 0.4 * next().abs());
                (0..STEP).map(|_| beat * next()).collect::<Vec<_>>()
            })
            .collect()
    }

    /// A 60 s song that fades to a quiet tail for its last 5 s.
    fn song() -> Vec<f32> {
        [audio(17, 55, 0.5), audio(18, 5, 0.002)].concat()
    }

    /// A video with 3 s of lead-in, the song up to `song_seconds`, then `rest`.
    fn video(song_seconds: usize, rest: &[f32]) -> Vec<f32> {
        let song = &song()[..song_seconds * RATE];
        [&audio(5, 3, 0.1), song, rest].concat()
    }

    fn ending(video: &[f32]) -> NewAudio {
        new_audio(&song(), video, 3 * RATE as isize)
    }

    fn cut_seconds(video: &[f32]) -> f64 {
        match ending(video) {
            NewAudio::At(sample) => sample as f64 / RATE as f64,
            other => panic!("expected a cut, got {other:?}"),
        }
    }

    #[test]
    fn loud_new_audio_is_cut_where_it_starts() {
        let video = video(60, &[vec![0.0; 2 * RATE], audio(99, 8, 0.5)].concat());
        assert!((cut_seconds(&video) - 65.0).abs() <= 0.25);
    }

    /// The commercial can start while the song file still has a quiet tail.
    #[test]
    fn new_audio_is_cut_before_the_song_file_ends() {
        let video = video(56, &audio(99, 8, 0.5));
        assert!((cut_seconds(&video) - 59.0).abs() <= 0.25);
    }

    #[test]
    fn harmless_endings_are_kept() {
        let quiet_scene = audio(99, 10, 0.05);
        let effects = [vec![0.0; RATE], audio(99, 1, 0.5), vec![0.0; 4 * RATE]].concat();
        for rest in [vec![], vec![0.0; 10 * RATE], quiet_scene, effects] {
            assert_eq!(ending(&video(60, &rest)), NewAudio::None);
        }
        // Cut short, during the song and before the part that is searched.
        assert_eq!(ending(&video(50, &[])), NewAudio::None);
        assert_eq!(ending(&video(20, &[])), NewAudio::None);
    }

    #[test]
    fn a_wrong_offset_is_unclear() {
        let video = video(60, &audio(99, 8, 0.5));
        assert_eq!(new_audio(&song(), &video, 0), NewAudio::Unclear);
    }

    /// The video has a different recording for the last part of the song.
    #[test]
    fn a_song_that_changes_near_its_end_is_unclear() {
        let mut video = video(60, &audio(99, 8, 0.5));
        let tail = video.len() - 45 * RATE;
        let other = audio(7, 45, 0.5);
        video[tail..].copy_from_slice(&other);
        assert_eq!(ending(&video), NewAudio::Unclear);
    }
}
