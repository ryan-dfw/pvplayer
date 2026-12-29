//! Terminal inspection of synchronized mono PCM, with a common horizontal axis.
use super::sync::decode_mono;
use anyhow::{Result, ensure};
use dialoguer::console::{Key, Term, truncate_str};
use std::path::Path;

const RATE: usize = 48_000;
const SAMPLES_PER_MS: usize = RATE / 1000;
const ZOOMS: [usize; 11] = [960, 480, 240, 120, 60, 30, 15, 8, 4, 2, 1];
const DOTS: [[u8; 2]; 4] = [[1, 8], [2, 16], [4, 32], [64, 128]];

struct Screen(Term);

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.0.write_str("\x1b[0m\x1b[?25h\x1b[?1049l");
    }
}

// Choose an audible transient near the start so the first 20 ms are informative.
fn initial_center(song: &[f32]) -> usize {
    let mut previous = 0.0;
    let mut best = 0.0;
    let mut center = 0;
    for (i, block) in song[..song.len().min(8 * RATE)].chunks(240).enumerate() {
        let energy = block.iter().map(|x| x * x).sum::<f32>() / block.len() as f32;
        if energy - previous > best {
            best = energy - previous;
            center = i * 240;
        }
        previous = energy;
    }
    center
}

// One horizontal cell holds two columns of dots and four vertical levels.
// At high zoom each dot is an actual sample. At lower zoom keep the peaks
// in each column so short transients remain visible.
fn trace(samples: &[f32], width: usize, height: usize, peak: f32, color: &str) -> String {
    let mut cells = vec![0u8; width * height];
    let dots = width * 2;
    let bottom = height * 4 - 1;
    let level = |v: f32| ((1.0 - v / peak) * 0.5 * bottom as f32).round() as usize;
    let mut mark = |x: usize, y: usize| {
        cells[(y / 4) * width + x / 2] |= DOTS[y % 4][x % 2];
    };
    if samples.len() <= dots {
        for (i, &sample) in samples.iter().enumerate() {
            mark(i * (dots - 1) / (samples.len() - 1), level(sample));
        }
    } else {
        let mut previous = level(samples[0]);
        for x in 0..dots {
            let group = &samples[x * samples.len() / dots..(x + 1) * samples.len() / dots];
            let (mut top, mut low) = (previous, previous);
            for &sample in group {
                previous = level(sample);
                top = top.min(previous);
                low = low.max(previous);
            }
            for y in top..=low {
                mark(x, y);
            }
        }
    }

    let mut text = String::new();
    for (y, row) in cells.chunks_exact(width).enumerate() {
        text.push_str(color);
        for (x, &mask) in row.iter().enumerate() {
            let c = match mask {
                0 if x == width / 2 => '┊',
                0 if y == height / 2 => '─',
                0 => ' ',
                _ => char::from_u32(0x2800 + u32::from(mask)).unwrap(),
            };
            text.push(c);
        }
        text.push_str("\x1b[0m\x1b[K\r\n");
    }
    text
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

pub(super) struct Waveforms {
    song: Vec<f32>,
    video: Vec<f32>,
    song_name: String,
    video_name: String,
    base: i64,
    song_ms: u64,
    pv_ms: u64,
    peak: f32,
    center: isize,
}

impl Waveforms {
    pub(super) fn load(song_path: &Path, video_path: &Path, base: i64) -> Result<Self> {
        let song_ms = if base < 0 { base.unsigned_abs() } else { 0 };
        let pv_ms = base.max(0) as u64;
        let song = decode_mono(song_path, RATE, song_ms, 60)?;
        let video = decode_mono(video_path, RATE, pv_ms, 60)?;
        let shared = song.len().min(video.len());
        ensure!(shared >= 2, "No shared audio at {base:+} ms");
        let center = initial_center(&song[..shared]) as isize;
        let peak = song
            .iter()
            .chain(&video)
            .fold(1e-6_f32, |p, x| p.max(x.abs()));
        Ok(Self {
            song,
            video,
            song_name: name(song_path),
            video_name: name(video_path),
            base,
            song_ms,
            pv_ms,
            peak,
            center,
        })
    }

    pub(super) fn preview(&self, term: &Term) -> Result<()> {
        let (rows, cols) = term.size();
        let width = usize::from(cols.saturating_sub(1)).clamp(1, 120);
        let height = usize::from(rows / 8).clamp(1, 3);
        let shared = self.song.len().min(self.video.len());
        let span = ZOOMS[0].min(shared - 1);
        let start = (self.center as usize)
            .saturating_sub(span / 2)
            .min(shared - span - 1);
        let range = start..=start + span;
        let song = &self.song[range.clone()];
        let video = &self.video[range];
        // Use one gain for the displayed excerpt so quiet passages remain legible.
        let peak = song
            .iter()
            .chain(video)
            .fold(1e-6_f32, |p, x| p.max(x.abs()));
        term.write_line(&format!(
            "REF   {:.2} ms window",
            span as f64 / SAMPLES_PER_MS as f64
        ))?;
        term.write_str(&trace(song, width, height, peak, "\x1b[36m"))?;
        term.write_line("PV")?;
        term.write_str(&trace(video, width, height, peak, "\x1b[35m"))?;
        Ok(())
    }

    pub(super) fn inspect(&self, term: Term, label: &str, matched: Option<i64>) -> Result<()> {
        let Self {
            song,
            video,
            song_name,
            video_name,
            base,
            song_ms,
            pv_ms,
            peak,
            center,
        } = self;
        let (base, peak, mut center) = (*base, *peak, *center);
        let alternate = matched.and_then(|ms| {
            let delta = (i128::from(ms) - i128::from(base)) * SAMPLES_PER_MS as i128;
            (delta >= 2 - song.len() as i128 && delta <= video.len() as i128 - 2)
                .then_some((ms, delta as isize))
        });
        let mut zoom = 0;
        let mut use_match = false;
        let screen = Screen(term);
        let term = &screen.0;
        term.write_str("\x1b[?1049h\x1b[?25l\x1b[2J")?;

        loop {
            let (offset, delta, kind) = match alternate.filter(|_| use_match) {
                Some((ms, d)) => (ms, d, "match"),
                None => (base, 0, label),
            };
            let lo = 0.max(-delta);
            let hi = (song.len() as isize).min(video.len() as isize - delta) - 1;
            let span = (ZOOMS[zoom] as isize).min(hi - lo);
            let left = (center - span / 2).clamp(lo, hi - span);
            center = left + span / 2;
            let i = left as usize;
            let j = (left + delta) as usize;
            let n = span as usize + 1;
            let (rows, cols) = term.size();
            let width = usize::from(cols.saturating_sub(1));
            let height = usize::from(rows.saturating_sub(8) / 2).min(24);
            if width < 40 || height < 2 {
                term.write_str("\x1b[HEnlarge terminal (41 × 12) or press Q.\x1b[J")?;
            } else {
                let mut frame = String::from("\x1b[H");
                let line = |s: &str| format!("{}\x1b[K\r\n", truncate_str(s, width, "…"));
                frame.push_str(&line(&format!(
                    "Waveforms   {kind} {offset:+} ms   ·   48 kHz mono"
                )));
                frame.push_str(&line(&format!(
                    "Window {:.4} ms   ·   {} sample interval{}   ·   shared gain",
                    span as f64 / SAMPLES_PER_MS as f64,
                    span,
                    if span == 1 { "" } else { "s" }
                )));
                let song_time =
                    *song_ms as f64 / 1000.0 + (i as f64 + span as f64 / 2.0) / RATE as f64;
                let video_time =
                    *pv_ms as f64 / 1000.0 + (j as f64 + span as f64 / 2.0) / RATE as f64;
                frame.push_str(&line(&format!("REF   {song_time:.6} s   {song_name}")));
                frame.push_str(&trace(&song[i..i + n], width, height, peak, "\x1b[36m"));
                frame.push_str(&line(&format!("PV    {video_time:.6} s   {video_name}")));
                frame.push_str(&trace(&video[j..j + n], width, height, peak, "\x1b[35m"));
                let half_ms = span as f64 / (2 * SAMPLES_PER_MS) as f64;
                let edge = if half_ms < 0.1 {
                    format!("{:.1} µs", half_ms * 1000.0)
                } else {
                    format!("{half_ms:.2} ms")
                };
                let side = width / 2;
                frame.push_str(&line(&format!(
                    "{:<side$}0{:>right$}",
                    format!("-{edge}"),
                    format!("+{edge}"),
                    right = width - side - 1
                )));
                frame.push_str(&line("+/- zoom   ←/→ pan   ↑/↓ jump 1 s"));
                let toggle = alternate
                    .map(|(ms, _)| format!("   T compare {label} {base:+} / match {ms:+} ms"))
                    .unwrap_or_default();
                frame.push_str(&line(&format!("Q back{toggle}")));
                frame.push_str("\x1b[J");
                term.write_str(&frame)?;
            }
            match term.read_key_raw()? {
                Key::Char('q' | 'Q') | Key::Escape | Key::CtrlC | Key::Enter => break,
                Key::Char('+' | '=') => zoom = (zoom + 1).min(ZOOMS.len() - 1),
                Key::Char('-') => zoom = zoom.saturating_sub(1),
                Key::ArrowLeft => center -= (span / 2).max(1),
                Key::ArrowRight => center += (span / 2).max(1),
                Key::ArrowUp => center += RATE as isize,
                Key::ArrowDown => center -= RATE as isize,
                Key::Char('t' | 'T') if alternate.is_some() => use_match = !use_match,
                _ => {}
            }
        }
        Ok(())
    }
}
