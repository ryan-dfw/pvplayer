//! `annotate`: links songs to their music videos, interactively.
//!
//! Walks you through **Artist → Album → Song** with fuzzy-search pickers,
//! finds each song's video in the artist's `[pv]` folder by title, and
//! writes the `pv` and `pv_in_ms` stickers to MPD once you enter the sync
//! offset. See [Sticker schema](../pvplay/index.html#sticker-schema).
//!
//! # Usage
//!
//! ```sh
//! cargo run --release --bin annotate
//! ```
//!
//! Pick an artist, then an album, then songs one at a time; press Esc in
//! the song list to quit. For a matching video, accept the offset estimated
//! from its audio with `ffmpeg`, or enter milliseconds (`4210`, `-350`) or
//! timecode (`[hh:]mm:ss:ff`, read at the video's frame rate via `ffprobe`).
//! Confirm the sticker values to save the link.
//!
//! To link a whole artist at once, pick **Accept all** at the top of the
//! album list. Every orange song with a clear audio match is saved without
//! asking. The rest are collected and asked about at the end: no clear
//! match, a failed estimate, an unsupported frame rate, a negative offset
//! (see [Limitations](../pvplay/index.html#limitations)), or several videos.
//! Songs that are already linked are left alone.
//!
//! **Find exits** does the same for the exits of songs already linked.
//! Accept all and single songs look for an exit as they link.
//!
//! # Offset estimate
//!
//! [`sync::propose`] finds where the two soundtracks line up, then
//! [`snap_to_frame`] moves that to a whole video frame.
//!
//! # Exits
//!
//! [`exit::find`] looks for loud audio after the song that isn't the song,
//! e.g. a commercial, and saves where to stop as `pv_out_ms`. Quiet scenes,
//! sound effects, silent logos and black play on.
//!
//! # Colors
//!
//! | Color  | Song list                                   | Album list                   |
//! |--------|---------------------------------------------|------------------------------|
//! | Orange | One matching video found, not yet linked    | Has at least one orange song |
//! | Blue   | Already linked (offset shown)               | Has linked songs, no orange  |
//! | Red    | Several videos match; nothing will be done  | (not shown)                  |
//! | Plain  | No matching video                           | Nothing to do or done        |
//!
//! # Matching
//!
//! A video matches a song when their titles are equal after lowercasing
//! and dropping everything but letters and digits. The song's title is its
//! ID3 title (or file name); the video's is its file name, minus any
//! leading track number (`03 Song.mp4` → `Song`). Only `.mp3` audio and
//! `.mp4` video are considered; hidden files are skipped.
//!
//! # Notes
//!
//! - Every song shown must be in MPD's database (`mpc update`), or the
//!   sticker lookup fails and `annotate` exits.
//! - A song that is already linked can't be relinked here; change its
//!   stickers with an MPD client instead.

#[path = "annotate/exit.rs"]
mod exit;
#[path = "annotate/sync.rs"]
mod sync;
#[path = "annotate/waveform.rs"]
mod waveform;

use anyhow::{Context, bail};
use dialoguer::{
    Confirm, FuzzySelect, Input,
    console::{Key, Style, Term, measure_text_width},
};
use id3::{Tag, TagLike};
use pvplay::{mpd::MpdClient, pv_link::PvLink};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The music library root, with a trailing slash so stripping it leaves an
/// MPD-style relative URI.
///
/// > **Note:** machine-specific. Must match `music_directory` in `mpd.conf`.
const MUSIC_ROOT: &str = "/Volumes/Elm_SSD/0/iTunes Media/Music/";
/// Where MPD listens.
const MPD_ADDRESS: &str = "localhost:6600";

/// An artist's videos, keyed by [`match_key`] of their title. A key with
/// more than one path is ambiguous.
type PvCandidates = HashMap<String, Vec<PathBuf>>;

/// How a song relates to the artist's videos.
#[derive(Debug)]
enum PvMatch {
    /// Already linked by stickers (shown blue).
    Associated(PvLink),
    /// Exactly one video matches and it isn't linked yet (shown orange).
    Ready(PathBuf),
    /// No video matches (shown plain).
    Unavailable,
    /// Several videos match; the song is left alone (shown red).
    Ambiguous(Vec<PathBuf>),
}

/// One song in the song picker.
#[derive(Debug)]
struct SongChoice {
    /// Full path to the `.mp3`.
    audio_path: PathBuf,
    /// Path relative to [`MUSIC_ROOT`]: the MPD URI used for stickers.
    uri: String,
    /// ID3 title, or the file name if untagged.
    title: String,
    /// ID3 track number, if tagged.
    track: Option<u32>,
    /// Its video status.
    pv_match: PvMatch,
}

/// What was picked in the album picker.
enum AlbumChoice {
    /// One album's folder.
    Album(PathBuf),
    /// Accept all: every song by the artist, in album order.
    All(Vec<SongChoice>),
    /// Find exits: every song by the artist, in album order.
    Exits(Vec<SongChoice>),
}

/// Something [`accept_all`] or [`find_exits`] couldn't settle by itself.
enum Question<'a> {
    /// Which video, or what offset. Holds the matching videos.
    Link(&'a SongChoice, Vec<PathBuf>),
    /// Whether a linked video needs an exit.
    Exit(&'a SongChoice, &'a Path),
}

/// A song's estimated offset, in milliseconds. See [`estimate_offset`].
#[derive(Debug, PartialEq)]
enum Estimate {
    /// `matched` is where the audio lines up; `offset` is that after
    /// [`snap_to_frame`].
    Snapped { matched: i64, offset: i64 },
    /// The audio lines up, but [`snap_to_frame`] has no rule for this rate.
    UnsupportedRate { matched: i64, frame_rate: f64 },
    /// No clear audio match.
    NoMatch,
}

/// An album's color in the album picker, from its songs' [`PvMatch`]es.
#[derive(Debug)]
enum AlbumPvStatus {
    /// At least one song is [`PvMatch::Ready`] (shown orange).
    Ready,
    /// No ready songs, but at least one is linked (shown blue).
    Associated,
    /// Nothing to link and nothing linked (shown plain).
    Unavailable,
}

impl SongChoice {
    /// The song's base label: `NN- Title` when it has a track number.
    fn label(&self) -> String {
        match self.track {
            Some(number) => format!("{number:02}- {}", self.title),
            None => self.title.clone(),
        }
    }

    /// The label as shown in the picker: colored by [`PvMatch`], with linked
    /// songs' offsets aligned in a column `label_width` wide.
    fn display_name(&self, label_width: usize) -> String {
        let label = self.label();

        match &self.pv_match {
            PvMatch::Associated(link) => {
                let padding = " ".repeat(label_width.saturating_sub(measure_text_width(&label)));
                let mut offset = format_start_offset(link.start_offset_ms);
                if let Some(exit) = link.video_cutoff_ms {
                    offset.push_str(&format!("  out: {exit}ms"));
                }

                Style::new()
                    .for_stderr()
                    .blue()
                    .apply_to(format!(" {label}{padding}  {offset}"))
                    .to_string()
            }

            PvMatch::Ready(_) => Style::new()
                .for_stderr()
                .color256(208)
                .apply_to(format!(" {label}"))
                .to_string(),

            PvMatch::Unavailable => format!("  {label}"),

            PvMatch::Ambiguous(_) => Style::new()
                .for_stderr()
                .red()
                .apply_to(format!(" {label}"))
                .to_string(),
        }
    }
}

/// Parses offset input as milliseconds, or as timecode if it contains `:`.
///
/// # Errors
///
/// Returns an error if a millisecond value isn't a whole number, or for
/// timecode, if the frame rate can't be probed (see [`probe_frame_rate`])
/// or the timecode is invalid (see [`timecode_to_milliseconds`]).
fn parse_start_offset(input: &str, video_path: &Path) -> anyhow::Result<i64> {
    let input = input.trim();

    if !input.contains(':') {
        return input
            .parse::<i64>()
            .with_context(|| format!("Invalid millisecond value: {input}"));
    }

    let frame_rate = probe_frame_rate(video_path)?;
    timecode_to_milliseconds(input, frame_rate)
}

/// The average frame rate of the video's first video stream, via `ffprobe`.
///
/// # Errors
///
/// Returns an error if `ffprobe` can't be run (e.g. not installed) or
/// fails, or its output isn't a positive `num/den` rate.
fn probe_frame_rate(video_path: &Path) -> anyhow::Result<f64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=avg_frame_rate",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(video_path)
        .output()
        .with_context(|| format!("Could not run ffprobe for {}", video_path.display()))?;

    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);

        bail!(
            "ffprobe failed for {}: {}",
            video_path.display(),
            error.trim()
        );
    }

    let frame_rate = std::str::from_utf8(&output.stdout)?.trim();

    let (numerator, denominator) = frame_rate
        .split_once('/')
        .ok_or_else(|| anyhow::anyhow!("Unexpected ffprobe frame rate: {frame_rate}"))?;

    let numerator: f64 = numerator.parse()?;
    let denominator: f64 = denominator.parse()?;

    if numerator <= 0.0 || denominator <= 0.0 {
        bail!("Invalid frame rate: {frame_rate}");
    }

    Ok(numerator / denominator)
}

/// Moves an audio match to a whole video frame: the next one at 23.976 and
/// 24 fps, the previous one at 29.97, 30, 59.94 and 60 fps. `None` at any
/// other rate.
///
/// The directions are empirical. At 23.976 and 29.97 they reproduce offsets
/// set by eye in an NLE (see the `snapping_reproduces_offsets_set_by_eye`
/// test); why they differ is not known. The other rates have no such data
/// and follow the nearer of the two.
fn snap_to_frame(matched_ms: i64, frame_rate: f64) -> Option<i64> {
    const NEXT: [f64; 2] = [24_000.0 / 1001.0, 24.0];
    const PREVIOUS: [f64; 4] = [30_000.0 / 1001.0, 30.0, 60_000.0 / 1001.0, 60.0];
    // The probed average can be slightly off; use the exact rate it means.
    let exact = |rates: &[f64]| {
        rates
            .iter()
            .copied()
            .find(|rate| (frame_rate - rate).abs() < 0.01)
    };

    // Offsets are whole milliseconds, so one already on a frame can sit up
    // to half a millisecond to either side of it. Slightly over half, so
    // floating-point error can't tip an exact tie.
    const ROUNDING_MS: f64 = 0.51;
    let ms = matched_ms as f64;

    let (frame, rate) = if let Some(rate) = exact(&NEXT) {
        (((ms - ROUNDING_MS) * rate / 1000.0).ceil(), rate)
    } else {
        let rate = exact(&PREVIOUS)?;
        (((ms + ROUNDING_MS) * rate / 1000.0).floor(), rate)
    };

    Some((frame * 1000.0 / rate).round() as i64)
}

/// Estimates a song's `pv_in_ms` from the audio and the video's frame rate.
///
/// # Errors
///
/// Returns an error if `ffmpeg` or `ffprobe` can't be run or can't read a file.
fn estimate_offset(song_path: &Path, video_path: &Path) -> anyhow::Result<Estimate> {
    let Some(matched) = sync::propose(song_path, video_path)? else {
        return Ok(Estimate::NoMatch);
    };
    let frame_rate = probe_frame_rate(video_path)?;

    Ok(match snap_to_frame(matched, frame_rate) {
        Some(offset) => Estimate::Snapped { matched, offset },
        None => Estimate::UnsupportedRate {
            matched,
            frame_rate,
        },
    })
}

/// Converts `ss:ff`, `mm:ss:ff` or `hh:mm:ss:ff` timecode (optionally
/// negative) to milliseconds.
///
/// Frames are counted at the rounded ("nominal") rate, e.g. 30 for
/// 29.97 fps, then converted using the real rate. That matches
/// non-drop-frame timecode; drop-frame timecode will be slightly off.
///
/// # Errors
///
/// Returns an error if a field isn't a number, there are too few or too
/// many fields, seconds or minutes are 60 or more where a larger unit
/// follows, or the frame number is too high for the rate.
fn timecode_to_milliseconds(input: &str, frame_rate: f64) -> anyhow::Result<i64> {
    let (negative, input) = match input.strip_prefix('-') {
        Some(input) => (true, input),
        None => (false, input),
    };

    let fields: Vec<u64> = input
        .split(':')
        .map(|field| {
            field
                .parse::<u64>()
                .with_context(|| format!("Invalid timecode: {input}"))
        })
        .collect::<anyhow::Result<_>>()?;

    let (hours, minutes, seconds, frames) = match fields.as_slice() {
        [seconds, frames] => (0, 0, *seconds, *frames),
        [minutes, seconds, frames] => (0, *minutes, *seconds, *frames),
        [hours, minutes, seconds, frames] => (*hours, *minutes, *seconds, *frames),

        _ => bail!(
            "Use milliseconds or timecode formatted as \
            ss:ff, mm:ss:ff, or hh:mm:ss:ff"
        ),
    };

    if seconds >= 60 && fields.len() >= 3 {
        bail!("Timecode seconds must be less than 60");
    }

    if minutes >= 60 && fields.len() >= 4 {
        bail!("Timecode minutes must be less than 60");
    }

    let nominal_frame_rate = frame_rate.round() as u64;

    if frames >= nominal_frame_rate {
        bail!(
            "Frame number {frames} is invalid for approximately \
            {nominal_frame_rate} fps"
        );
    }

    let whole_seconds = hours * 3600 + minutes * 60 + seconds;
    let total_frames = whole_seconds * nominal_frame_rate + frames;

    let milliseconds = ((total_frames as f64 / frame_rate) * 1000.0).round() as i64;

    Ok(if negative {
        -milliseconds
    } else {
        milliseconds
    })
}

/// Formats an offset for the song picker, e.g. `in: 0420ms` or `in:-0350ms`.
fn format_start_offset(milliseconds: i64) -> String {
    let sign = if milliseconds < 0 { '-' } else { ' ' };
    let magnitude = milliseconds.unsigned_abs();
    format!("in:{sign}{magnitude:04}ms")
}

/// A title reduced for matching: lowercase letters and digits only.
fn match_key(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|character| character.is_alphanumeric())
        .collect()
}

/// A video's title from its file stem, without a leading track number
/// (`03 Song` → `Song`).
fn title_from_pv_stem(stem: &str) -> &str {
    match stem.split_once(' ') {
        Some((prefix, title))
            if !prefix.is_empty() && prefix.chars().all(|character| character.is_ascii_digit()) =>
        {
            title
        }
        _ => stem,
    }
}

/// Collects the `.mp4` files in `artist`'s `[pv]` folder, keyed by title.
/// An artist with no `[pv]` folder has no candidates.
///
/// # Errors
///
/// Returns an error if the `[pv]` folder or an entry in it can't be read.
fn load_pv_candidates(artist: &Path) -> anyhow::Result<PvCandidates> {
    let artist_name = artist
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("Artist path has no directory name"))?;

    let pv_directory = artist.join(format!("{} [pv]", artist_name.to_string_lossy()));

    if !pv_directory.is_dir() {
        return Ok(HashMap::new());
    }

    let mut candidates: PvCandidates = HashMap::new();

    for entry in fs::read_dir(pv_directory)? {
        let path = entry?.path();

        if !path.is_file()
            || !path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
            || path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'))
        {
            continue;
        }

        let Some(stem) = path.file_stem() else {
            continue;
        };

        let stem = stem.to_string_lossy();
        let title = title_from_pv_stem(stem.as_ref());
        let key = match_key(title);

        if !key.is_empty() {
            candidates.entry(key).or_default().push(path);
        }
    }

    Ok(candidates)
}

/// Decides a song's [`PvMatch`]: existing stickers win; otherwise its
/// title is looked up among the candidates.
fn match_pv(
    song_uri: &str,
    title: &str,
    stickers: &[String],
    pv_candidates: &PvCandidates,
) -> PvMatch {
    if let Some(link) = PvLink::from_stickers(song_uri, stickers) {
        return PvMatch::Associated(link);
    }

    let Some(candidates) = pv_candidates.get(&match_key(title)) else {
        return PvMatch::Unavailable;
    };

    match candidates.as_slice() {
        [] => PvMatch::Unavailable,
        [candidate] => PvMatch::Ready(candidate.clone()),
        candidates => PvMatch::Ambiguous(candidates.to_vec()),
    }
}

/// Runs the Artist → Album → Song pickers, annotating songs until the
/// song picker is dismissed.
///
/// # Errors
///
/// Returns an error if a folder can't be read, MPD is unreachable or
/// rejects a command, a prompt fails (e.g. no terminal), or writing
/// stickers fails.
fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1);
    if let Some(flag) = args.next() {
        let usage = "Usage: annotate --waveform SONG PV [OFFSET_MS]";
        anyhow::ensure!(flag == "--waveform", "{usage}");
        let song = PathBuf::from(args.next().context(usage)?);
        let video = PathBuf::from(args.next().context(usage)?);
        let supplied = args
            .next()
            .map(|s| s.to_string_lossy().parse::<i64>())
            .transpose()?;
        anyhow::ensure!(args.next().is_none(), "{usage}");
        return inspect_waveforms(&song, &video, supplied, "input");
    }

    let root = Path::new(MUSIC_ROOT);
    let artist = choose_directory(root, "Artist")?;
    let pv_candidates = load_pv_candidates(&artist)?;

    let album = match choose_album(
        &artist,
        &mut MpdClient::connect(MPD_ADDRESS)?,
        &pv_candidates,
    )? {
        AlbumChoice::Album(album) => album,
        AlbumChoice::All(songs) => return accept_all(&songs),
        AlbumChoice::Exits(songs) => return find_exits(&songs),
    };

    loop {
        // The user may spend longer than MPD's idle timeout in the viewer.
        let song = choose_song(
            &album,
            &mut MpdClient::connect(MPD_ADDRESS)?,
            &pv_candidates,
        )?;
        let Some(song) = song else {
            break;
        };
        annotate_song(&song)?;
    }

    Ok(())
}

/// Fuzzy-picks one of `parent`'s visible subfolders, sorted by name.
///
/// # Errors
///
/// Returns an error if `parent` can't be read or the prompt fails.
fn choose_directory(parent: &Path, prompt: &str) -> anyhow::Result<PathBuf> {
    let mut directories: Vec<PathBuf> = fs::read_dir(parent)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && !path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('.'))
        })
        .collect();

    directories.sort();

    let names: Vec<String> = directories
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();

    let selection = FuzzySelect::new()
        .with_prompt(prompt)
        .items(&names)
        .interact()?;

    Ok(directories[selection].clone())
}

/// Fuzzy-picks one of `artist`'s albums, colored by [`AlbumPvStatus`], or
/// one of the whole-artist actions, listed first when they have any songs
/// to act on.
///
/// Albums are sorted by the album sort tag (`TSOA`/`TSA`) of their first
/// readable `.mp3`, falling back to the folder name. Coloring loads every
/// album's songs and stickers up front.
///
/// # Errors
///
/// Returns an error if a folder can't be read, any album's songs fail to
/// load (see [`load_song_choices`]), or the prompt fails.
fn choose_album(
    artist: &Path,
    mpd_client: &mut MpdClient,
    pv_candidates: &PvCandidates,
) -> anyhow::Result<AlbumChoice> {
    let mut pv_directory_name = artist.file_name().unwrap_or_default().to_os_string();
    pv_directory_name.push(" [pv]");

    let mut albums: Vec<PathBuf> = fs::read_dir(artist)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path.file_name() != Some(pv_directory_name.as_os_str())
                && !path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('.'))
        })
        .collect();

    albums.sort_by_cached_key(|album| {
        let sort_album = fs::read_dir(album)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find_map(|path| {
                if !path.is_file()
                    || !path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp3"))
                    // `._` files are macOS metadata twins on non-Apple volumes.
                    || path
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("._"))
                {
                    return None;
                }

                let tag = match Tag::read_from_path(&path) {
                    Ok(tag) => tag,
                    Err(error) => {
                        eprintln!("could not read {}: {error}", path.display());
                        return None;
                    }
                };

                tag.get("TSOA")
                    .or_else(|| tag.get("TSA"))
                    .and_then(|frame| frame.content().text())
                    .map(str::to_owned)
            });
        sort_album
            .unwrap_or_else(|| {
                album
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .to_lowercase()
    });

    let mut all_songs = Vec::new();

    let mut names: Vec<String> = albums
        .iter()
        .map(|album| -> anyhow::Result<String> {
            let name = album
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();

            let songs = load_song_choices(album, mpd_client, pv_candidates)?;

            let display_name = match album_pv_status(&songs) {
                AlbumPvStatus::Ready => Style::new()
                    .for_stderr()
                    .color256(208)
                    .apply_to(name)
                    .to_string(),

                AlbumPvStatus::Associated => {
                    Style::new().for_stderr().blue().apply_to(name).to_string()
                }

                AlbumPvStatus::Unavailable => name,
            };

            all_songs.extend(songs);

            Ok(display_name)
        })
        .collect::<anyhow::Result<_>>()?;

    let ready = all_songs
        .iter()
        .filter(|song| matches!(&song.pv_match, PvMatch::Ready(_)))
        .count();

    let without_exit = all_songs.iter().filter(|song| needs_exit(song)).count();

    let mut actions: Vec<fn(Vec<SongChoice>) -> AlbumChoice> = Vec::new();
    if ready > 0 {
        names.insert(actions.len(), format!("Accept all ({ready} unlinked)"));
        actions.push(AlbumChoice::All);
    }
    if without_exit > 0 {
        names.insert(
            actions.len(),
            format!("Find exits ({without_exit} linked without one)"),
        );
        actions.push(AlbumChoice::Exits);
    }

    let selection = FuzzySelect::new()
        .with_prompt("Album")
        .items(&names)
        .highlight_matches(false)
        .interact()?;

    Ok(match actions.get(selection) {
        Some(action) => action(all_songs),
        None => AlbumChoice::Album(albums[selection - actions.len()].clone()),
    })
}

/// An album's color: orange beats blue beats plain.
fn album_pv_status(songs: &[SongChoice]) -> AlbumPvStatus {
    if songs
        .iter()
        .any(|song| matches!(&song.pv_match, PvMatch::Ready(_)))
    {
        AlbumPvStatus::Ready
    } else if songs
        .iter()
        .any(|song| matches!(&song.pv_match, PvMatch::Associated(_)))
    {
        AlbumPvStatus::Associated
    } else {
        AlbumPvStatus::Unavailable
    }
}

/// The album's `.mp3` files, sorted by file name, each with its title,
/// track number, MPD URI and [`PvMatch`].
///
/// # Errors
///
/// Returns an error if the album can't be read, a file is outside
/// [`MUSIC_ROOT`], or MPD's sticker lookup fails (e.g. the file isn't in
/// MPD's database).
fn load_song_choices(
    album: &Path,
    client: &mut MpdClient,
    pv_candidates: &PvCandidates,
) -> anyhow::Result<Vec<SongChoice>> {
    let mut songs: Vec<PathBuf> = fs::read_dir(album)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && !path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('.'))
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("mp3"))
        })
        .collect();

    songs.sort();

    songs
        .into_iter()
        .map(|audio_path| -> anyhow::Result<SongChoice> {
            let tag = Tag::read_from_path(&audio_path).ok();

            let title = tag
                .as_ref()
                .and_then(TagLike::title)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    audio_path
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                });

            let track = tag.as_ref().and_then(TagLike::track);

            let uri = audio_path
                .strip_prefix(Path::new(MUSIC_ROOT))?
                .to_string_lossy()
                .into_owned();

            let stickers = client.get_stickers(&uri)?;
            let pv_match = match_pv(&uri, &title, &stickers, pv_candidates);

            Ok(SongChoice {
                audio_path,
                uri,
                title,
                track,
                pv_match,
            })
        })
        .collect()
}

/// Fuzzy-picks a song from `album`. Returns `None` when the picker is
/// dismissed (Esc), which ends the session.
///
/// # Errors
///
/// Returns an error if the songs can't be loaded or the prompt fails.
fn choose_song(
    album: &Path,
    client: &mut MpdClient,
    pv_candidates: &PvCandidates,
) -> anyhow::Result<Option<SongChoice>> {
    let mut choices = load_song_choices(album, client, pv_candidates)?;

    let label_width = choices
        .iter()
        .map(|choice| measure_text_width(&choice.label()))
        .max()
        .unwrap_or(0);

    let names: Vec<String> = choices
        .iter()
        .map(|choice| choice.display_name(label_width))
        .collect();

    let selection = FuzzySelect::new()
        .with_prompt("Song")
        .items(&names)
        .highlight_matches(false)
        .report(false)
        .interact_opt()?;

    let Some(selection) = selection else {
        return Ok(None);
    };

    Ok(Some(choices.remove(selection)))
}

/// Acts on a picked song: links it if [`PvMatch::Ready`], otherwise just
/// reports its status.
///
/// # Errors
///
/// Returns an error if linking fails (see [`annotate_ready_song`]).
fn annotate_song(song: &SongChoice) -> anyhow::Result<()> {
    match &song.pv_match {
        PvMatch::Associated(link) => {
            println!(
                "Already associated with {} at {} ms",
                link.path.display(),
                link.start_offset_ms
            );
            if let Some(exit) = link.video_cutoff_ms {
                println!("Exits at {exit} ms");
            }
            if Confirm::new()
                .with_prompt("Inspect waveforms?")
                .default(false)
                .interact()?
            {
                if let Err(error) = inspect_waveforms(
                    &song.audio_path,
                    &link.path,
                    Some(link.start_offset_ms),
                    "saved",
                ) {
                    eprintln!("Could not inspect waveforms: {error:#}");
                }
            }
        }

        PvMatch::Ready(video_path) => {
            annotate_ready_song(song, video_path)?;
        }

        PvMatch::Unavailable => {
            println!("No matching PV was found for {}", song.audio_path.display());
        }

        PvMatch::Ambiguous(candidates) => {
            println!(
                "Found multiple possible PVs for {}:",
                song.audio_path.display()
            );

            for candidate in candidates {
                println!("  {}", candidate.display());
            }

            println!("No changes made.");
        }
    }

    Ok(())
}

/// Links every [`PvMatch::Ready`] song whose offset can be estimated, then
/// asks about the ones that couldn't be, plus any [`PvMatch::Ambiguous`].
/// Exits are found and saved along the way.
///
/// # Errors
///
/// Returns an error if a prompt fails, or MPD can't be reached or rejects a
/// write. Links saved before the error are kept.
fn accept_all(songs: &[SongChoice]) -> anyhow::Result<()> {
    let ready: Vec<(&SongChoice, &Path)> = songs
        .iter()
        .filter_map(|song| match &song.pv_match {
            PvMatch::Ready(video_path) => Some((song, video_path.as_path())),
            _ => None,
        })
        .collect();

    let mut linked = 0;
    let mut questions = Vec::new();

    for (index, &(song, video_path)) in ready.iter().enumerate() {
        let progress = format!("[{}/{}]", index + 1, ready.len());

        let reason = match estimate_offset(&song.audio_path, video_path) {
            Ok(Estimate::Snapped { offset, .. }) if offset < 0 => {
                format!("{offset} ms: pvplay won't start a negative offset on its own")
            }
            Ok(Estimate::Snapped { offset, .. }) => {
                let ending = exit::find(&song.audio_path, video_path, offset);
                write_link(song, video_path, offset, cut_of(&ending))?;
                linked += 1;
                println!(
                    "{progress} {offset:>+7} ms  {}{}",
                    song.uri,
                    describe_ending(&ending)
                );
                if !is_settled(&ending) {
                    questions.push(Question::Exit(song, video_path));
                }
                continue;
            }
            Ok(Estimate::UnsupportedRate { frame_rate, .. }) => {
                format!("unsupported frame rate ({frame_rate:.3} fps)")
            }
            Ok(Estimate::NoMatch) => "no clear audio match".to_owned(),
            Err(error) => format!("{error:#}"),
        };

        println!("{progress}   ask later  {} ({reason})", song.uri);
        questions.push(Question::Link(song, vec![video_path.to_path_buf()]));
    }

    for song in songs {
        if let PvMatch::Ambiguous(candidates) = &song.pv_match {
            println!(
                "ask later  {} ({} videos match)",
                song.uri,
                candidates.len()
            );
            questions.push(Question::Link(song, candidates.clone()));
        }
    }

    let mut skipped = 0;

    for (index, question) in questions.iter().enumerate() {
        println!();
        println!("Question {} of {}", index + 1, questions.len());

        let (song, candidates) = match question {
            Question::Link(song, candidates) => (song, candidates),
            Question::Exit(song, video_path) => {
                ask_and_write_exit(song, video_path)?;
                continue;
            }
        };

        let video_path = match candidates.as_slice() {
            [only] => Some(only),
            several => choose_video(song, several)?,
        };

        let saved = match video_path {
            Some(video_path) => annotate_ready_song(song, video_path)?,
            None => false,
        };

        if saved {
            linked += 1;
        } else {
            skipped += 1;
        }
    }

    println!();
    println!("{linked} linked, {skipped} skipped");

    Ok(())
}

/// Whether `song` is linked but has no exit. That includes songs already
/// checked and found not to need one.
fn needs_exit(song: &SongChoice) -> bool {
    matches!(&song.pv_match, PvMatch::Associated(link) if link.video_cutoff_ms.is_none())
}

/// Finds and saves exits for every linked song without one, then asks about
/// the ones that couldn't be worked out.
///
/// # Errors
///
/// Returns an error if a prompt fails, or MPD can't be reached or rejects a
/// write. Exits saved before the error are kept.
fn find_exits(songs: &[SongChoice]) -> anyhow::Result<()> {
    let linked: Vec<(&SongChoice, &PvLink)> = songs
        .iter()
        .filter(|song| needs_exit(song))
        .filter_map(|song| match &song.pv_match {
            PvMatch::Associated(link) => Some((song, link)),
            _ => None,
        })
        .collect();

    let mut questions = Vec::new();

    for (index, &(song, link)) in linked.iter().enumerate() {
        let ending = exit::find(&song.audio_path, &link.path, link.start_offset_ms);
        if let Some(exit) = cut_of(&ending) {
            write_exit(song, exit)?;
        }
        if !is_settled(&ending) {
            questions.push(Question::Exit(song, &link.path));
        }
        println!(
            "[{}/{}] {}{}",
            index + 1,
            linked.len(),
            song.uri,
            describe_ending(&ending)
        );
    }

    for (index, question) in questions.iter().enumerate() {
        if let Question::Exit(song, video_path) = question {
            println!();
            println!("Question {} of {}", index + 1, questions.len());
            ask_and_write_exit(song, video_path)?;
        }
    }

    Ok(())
}

/// The exit to save, if one was found.
fn cut_of(ending: &anyhow::Result<exit::Ending>) -> Option<i64> {
    match ending {
        Ok(exit::Ending::Cut(ms)) => Some(*ms),
        _ => None,
    }
}

/// Whether the search gave an answer, so there is nothing to ask.
fn is_settled(ending: &anyhow::Result<exit::Ending>) -> bool {
    matches!(ending, Ok(exit::Ending::Cut(_) | exit::Ending::Clean))
}

/// The end of a progress line: the exit, or why it will be asked about.
fn describe_ending(ending: &anyhow::Result<exit::Ending>) -> String {
    match ending {
        Ok(exit::Ending::Cut(ms)) => format!("  exit {ms} ms"),
        Ok(exit::Ending::Clean) => String::new(),
        Ok(exit::Ending::Unclear) => {
            "  ask about exit later (song not recognized near its end)".to_owned()
        }
        Err(error) => format!("  ask about exit later ({error:#})"),
    }
}

/// Asks for a song's exit and saves it, unless left blank.
///
/// # Errors
///
/// Returns an error if the prompt fails, or MPD can't be reached or rejects
/// the write.
fn ask_and_write_exit(song: &SongChoice, video_path: &Path) -> anyhow::Result<()> {
    println!("Song: {}", song.audio_path.display());
    println!("PV:   {}", video_path.display());

    if let Some(exit) = ask_exit(video_path)? {
        write_exit(song, exit)?;
    }

    Ok(())
}

/// Prompts for an exit. `None` if left blank.
fn ask_exit(video_path: &Path) -> anyhow::Result<Option<i64>> {
    loop {
        match ask_position(
            "Video exit: ms or [hh:]mm:ss:ff (blank for none)",
            video_path,
        )? {
            Some(ms) if ms < 0 => println!("An exit can't be negative"),
            answer => return Ok(answer),
        }
    }
}

/// Picks which of several matching videos belongs to `song`. `None` on Esc.
///
/// # Errors
///
/// Returns an error if the prompt fails.
fn choose_video<'a>(
    song: &SongChoice,
    candidates: &'a [PathBuf],
) -> anyhow::Result<Option<&'a PathBuf>> {
    let names: Vec<_> = candidates
        .iter()
        .map(|path| path.file_name().unwrap_or_default().to_string_lossy())
        .collect();

    let selection = FuzzySelect::new()
        .with_prompt(format!("PV for {} (Esc skips)", song.uri))
        .items(&names)
        .interact_opt()?;

    Ok(selection.map(|index| &candidates[index]))
}

/// Writes the `pv` and `pv_in_ms` stickers for `song`, and `pv_out_ms` if it
/// has an exit.
///
/// Uses its own connection: MPD may have dropped an earlier one (60 s idle
/// timeout) during a prompt or an estimate.
///
/// # Errors
///
/// Returns an error if the video's file name isn't valid UTF-8, or MPD can't
/// be reached or rejects the writes.
fn write_link(
    song: &SongChoice,
    video_path: &Path,
    offset_ms: i64,
    exit_ms: Option<i64>,
) -> anyhow::Result<()> {
    let pv_filename = pv_filename(video_path)?;
    let mut client =
        MpdClient::connect(MPD_ADDRESS).context("Couldn't connect to MPD to write stickers")?;

    client.set_sticker(&song.uri, "pv", pv_filename)?;
    client.set_sticker(&song.uri, "pv_in_ms", &offset_ms.to_string())?;

    match exit_ms {
        Some(exit_ms) => write_exit(song, exit_ms),
        None => Ok(()),
    }
}

/// Writes the `pv_out_ms` sticker for `song`.
///
/// # Errors
///
/// Returns an error if MPD can't be reached or rejects the write.
fn write_exit(song: &SongChoice, exit_ms: i64) -> anyhow::Result<()> {
    MpdClient::connect(MPD_ADDRESS)
        .context("Couldn't connect to MPD to write stickers")?
        .set_sticker(&song.uri, "pv_out_ms", &exit_ms.to_string())
}

/// The video's file name, as stored in the `pv` sticker.
fn pv_filename(video_path: &Path) -> anyhow::Result<&str> {
    video_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("PV filename is not valid UTF-8"))
}

/// Prompts for the song's offset, looks for an exit (asking if unclear),
/// shows the stickers to be written, and writes them after confirmation
/// (default: no). Returns whether they were written.
///
/// # Errors
///
/// Returns an error if the video's file name isn't valid UTF-8, a prompt
/// fails, or MPD can't be reached or rejects the writes.
fn annotate_ready_song(song: &SongChoice, video_path: &Path) -> anyhow::Result<bool> {
    let pv_filename = pv_filename(video_path)?;

    println!("Song: {}", song.audio_path.display());
    println!("PV:   {}", video_path.display());

    println!("Comparing song and video audio…");
    let Some(start_offset_ms) = choose_start_offset(&song.audio_path, video_path)? else {
        println!("No changes made.");
        return Ok(false);
    };

    let ending = exit::find(&song.audio_path, video_path, start_offset_ms);
    let exit_ms = if is_settled(&ending) {
        cut_of(&ending)
    } else {
        match &ending {
            Err(error) => println!("Could not look for an exit: {error:#}"),
            _ => println!("The song wasn't recognized near its end."),
        }
        ask_exit(video_path)?
    };

    println!();
    println!("MPD song: {}", song.uri);
    println!("pv:       {pv_filename}");
    println!("pv_in_ms: {start_offset_ms}");
    if let Some(exit_ms) = exit_ms {
        println!("pv_out_ms: {exit_ms}");
    }

    let confirmed = Confirm::new()
        .with_prompt("Write these stickers?")
        .default(false)
        .interact()?;

    if !confirmed {
        println!("No changes made.");
        return Ok(false);
    }

    write_link(song, video_path, start_offset_ms, exit_ms)?;

    println!("PV association saved.");

    Ok(true)
}

/// Offers the estimated offset, falling back to manual entry. `None` if the
/// manual prompt is left blank.
///
/// The waveforms are shown at the audio match, where they line up, not at
/// the snapped offset.
fn choose_start_offset(song_path: &Path, video_path: &Path) -> anyhow::Result<Option<i64>> {
    let estimate = estimate_offset(song_path, video_path);
    let proposal = match &estimate {
        Ok(Estimate::Snapped { matched, offset }) => {
            Some((*matched, *offset, format!("audio match {matched:+} ms")))
        }
        Ok(Estimate::UnsupportedRate {
            matched,
            frame_rate,
        }) => Some((
            *matched,
            *matched,
            format!("not snapped: unsupported rate {frame_rate:.3} fps"),
        )),
        Ok(Estimate::NoMatch) | Err(_) => None,
    };

    match (proposal, estimate) {
        (Some((matched, ms, detail)), _) => {
            let term = Term::stderr();
            anyhow::ensure!(
                term.is_term(),
                "Timing selection needs an interactive terminal"
            );
            let preview = match waveform::Waveforms::load(song_path, video_path, matched) {
                Ok(waves) => {
                    waves.preview(&term)?;
                    Some(waves)
                }
                Err(error) => {
                    eprintln!("Waveform preview unavailable: {error:#}");
                    None
                }
            };
            let inspect = if preview.is_some() {
                "  [V] full screen"
            } else {
                ""
            };
            term.write_line(&format!(
                "Use {ms:+} ms? ({detail})  [Enter/Y] accept{inspect}  [N] manual"
            ))?;
            loop {
                match term.read_key()? {
                    Key::Enter | Key::Char('y' | 'Y') => return Ok(Some(ms)),
                    Key::Char('n' | 'N') => break,
                    Key::Char('v' | 'V') => {
                        if let Some(waves) = &preview {
                            waves.inspect(term.clone(), "match", None)?;
                        }
                    }
                    _ => {}
                }
            }
        }
        (None, Err(error)) => println!("Could not estimate timing: {error:#}"),
        (None, Ok(_)) => println!("No clear audio match. Enter an offset manually."),
    }

    ask_position("Song start: ms or [hh:]mm:ss:ff (blank skips)", video_path)
}

/// Prompts for a position until it can be parsed (see
/// [`parse_start_offset`]). `None` if left blank.
fn ask_position(prompt: &str, video_path: &Path) -> anyhow::Result<Option<i64>> {
    loop {
        let input: String = Input::new()
            .with_prompt(prompt)
            .allow_empty(true)
            .interact_text()?;

        if input.trim().is_empty() {
            return Ok(None);
        }

        match parse_start_offset(&input, video_path) {
            Ok(ms) => return Ok(Some(ms)),
            Err(error) => println!("{error:#}"),
        }
    }
}

fn inspect_waveforms(
    song: &Path,
    video: &Path,
    offset: Option<i64>,
    label: &str,
) -> anyhow::Result<()> {
    let term = Term::stderr();
    anyhow::ensure!(term.is_term(), "Waveforms need an interactive terminal");
    let matched = sync::propose(song, video)?;
    let ms = offset
        .or(matched)
        .context("No clear match. Supply an offset in milliseconds to inspect.")?;
    let kind = if offset.is_some() { label } else { "match" };
    waveform::Waveforms::load(song, video, ms)?.inspect(term, kind, matched.filter(|&m| m != ms))
}

#[cfg(test)]
mod tests {
    use super::snap_to_frame;

    const FILM: f64 = 24_000.0 / 1001.0;
    const NTSC: f64 = 30_000.0 / 1001.0;

    /// Audio matches and the offsets set by eye in an NLE for the same songs.
    #[test]
    fn snapping_reproduces_offsets_set_by_eye() {
        for (song, matched, frame_rate, by_eye) in [
            ("Eve_r", 7236, FILM, 7257),
            ("Across World", 14962, FILM, 14973),
            // This file's average rate is not exactly 24000/1001.
            ("King Kunta", 70, 1_420_750.0 / 59_257.0, 83),
            ("Area", 6030, NTSC, 6006),
            ("R.I.P.", 6, NTSC, 0),
            ("Revelation", 15573, NTSC, 15549),
        ] {
            assert_eq!(snap_to_frame(matched, frame_rate), Some(by_eye), "{song}");
        }
    }

    /// The one known miss: set by eye at 12040 ms, which is not on a frame.
    #[test]
    fn snapping_alpha_lands_28_ms_early() {
        assert_eq!(snap_to_frame(12002, FILM), Some(12012));
    }

    #[test]
    fn snapping_keeps_offsets_already_on_a_frame() {
        for frame in -1000..1000 {
            for frame_rate in [FILM, 24.0, NTSC, 30.0, 60_000.0 / 1001.0, 60.0] {
                let ms = (f64::from(frame) * 1000.0 / frame_rate).round() as i64;
                assert_eq!(snap_to_frame(ms, frame_rate), Some(ms));
            }
        }
    }

    /// 1010 ms falls between frames at every rate.
    #[test]
    fn snapping_goes_up_at_24_and_down_at_30_and_60() {
        assert_eq!(snap_to_frame(1010, 24.0), Some(1042));
        assert_eq!(snap_to_frame(1010, 30.0), Some(1000));
        assert_eq!(snap_to_frame(1010, 60_000.0 / 1001.0), Some(1001));
        assert_eq!(snap_to_frame(1010, 60.0), Some(1000));
    }

    #[test]
    fn other_rates_are_not_snapped() {
        for frame_rate in [25.0, 50.0] {
            assert_eq!(snap_to_frame(1000, frame_rate), None);
        }
    }
}
