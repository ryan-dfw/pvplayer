# pvplayer

Plays music videos in sync with [MPD](https://www.musicpd.org), so an album flows from song into video and back without a gap. Written in Rust.

**Docs:** [ryan-dfw.github.io/pvplayer](https://ryan-dfw.github.io/pvplayer/) – every module, type and function, internals included.

![pvplayer architecture: MPD and mpv, kept in sync by the pvplay process](docs/architecture.png)

## What it does

Play albums in any MPD client, as usual. When a song with a linked music video comes up, pvplayer starts the video in mpv at the right moment: its intro plays over the end of the previous track, and the song lands in sync. MPD stays the only audio source, and the video plays muted.

## What's worth a look

- **Two independent programs, kept in sync.** MPD and mpv know nothing about each other. pvplayer schedules each video against MPD's timeline and re-reads MPD right before every seek. → [`run`](https://ryan-dfw.github.io/pvplayer/pvplay/playback/fn.run.html)
- **Pure decisions, tested without I/O.** `PlaybackController` takes a status snapshot and returns an action. 15 unit tests run with no MPD or mpv. → [`PlaybackController`](https://ryan-dfw.github.io/pvplayer/pvplay/playback/struct.PlaybackController.html)
- **Event-driven, not polling.** MPD's `idle` blocks its connection, so a dedicated thread holds a second one and wakes the loop on every change. → [`start_mpd_event_listener`](https://ryan-dfw.github.io/pvplayer/pvplay/playback/fn.start_mpd_event_listener.html)
- **Adaptive timing.** It waits half the remaining time, clamped to 20 ms–15 s: idle for most of a song, checking every 20 ms at the handoff. The floor comes from broadcast AV-sync guidance. → [`START_TIMING_RESOLUTION`](https://ryan-dfw.github.io/pvplayer/pvplay/playback/constant.START_TIMING_RESOLUTION.html)
- **Two protocols, implemented by hand.** MPD's text protocol over TCP and mpv's JSON IPC over a Unix socket, on the standard library. → [`mpd::client`](https://ryan-dfw.github.io/pvplayer/pvplay/mpd/client/index.html), [`mpv`](https://ryan-dfw.github.io/pvplayer/pvplay/mpv/index.html)
- **No extra database.** Video links live in MPD's own sticker database, written once by a companion CLI. → [`annotate`](https://ryan-dfw.github.io/pvplayer/annotate/index.html)
- **A redesign with a test behind it.** Back-to-back videos broke the first single-phase model, so the state was split into *active* and *upcoming* slots; a unit test locks that case in. → [`UpcomingPv`](https://ryan-dfw.github.io/pvplayer/pvplay/playback/struct.UpcomingPv.html)

## How to use it

**Requirements:** macOS (tested) or Linux (builds), Rust 1.85+, MPD, mpv, and FFmpeg tools (`ffmpeg` and `ffprobe`, for timing proposals and timecode input).

**1. Install the tools and enable MPD stickers.**

```sh
brew install mpd mpv ffmpeg
```

Add this line to your `mpd.conf`, then restart MPD (`brew services restart mpd`):

```text
sticker_file "~/.mpd/sticker.sql"
```

**2. Point pvplayer at your library.** Set `MUSIC_ROOT` in `src/pv_link/paths.rs` and `src/bin/annotate.rs` to MPD's `music_directory`. Put each artist's videos in a `[pv]` folder beside their albums, named to match the song titles:

```text
Artist/
├── Album/01 Song.mp3
└── Artist [pv]/Song.mp4
```

**3. Build.**

```sh
git clone https://github.com/ryan-dfw/pvplayer && cd pvplayer
cargo build --release
```

**4. Link songs to their videos.**

```sh
cargo run --release --bin annotate
```

Pick an artist, an album, then a song. Orange songs have a matching video that isn't linked yet. To link the whole artist, pick **Accept all** at the top of the album list: every clear audio match is saved, and anything unclear is asked about at the end. **Find exits** checks songs that are already linked for loud audio after the song, such as a commercial, and saves where the video should stop. New links get this check as they are saved. For a single song, press Enter to accept the proposed offset, or decline to enter the video position where the song starts in milliseconds (`4210`) or timecode (`00:04:06`, read as `mm:ss:ff`). If audio matching is unavailable or inconclusive, the manual prompt opens directly. Confirm the sticker values to save. Press Esc to quit.

A proposal is the audio match moved to a whole video frame: up at 23.976 and 24 fps, down at 29.97, 30, 59.94 and 60 fps. Other rates are proposed unsnapped. Each one shows a compact 20 ms comparison of the reference and PV waveforms at the audio match. Press **Enter** to accept, **N** for manual entry, or **V** for full-screen inspection. Selecting an already-linked song also offers the viewer, with **T** to switch between saved and proposed offsets when they differ. Use **+ / -** to zoom from 20 ms down to one 48 kHz sample interval, **← / →** to pan, **↑ / ↓** to jump one second, and **Q** to return. The viewer covers the first minute of shared audio. To inspect two files directly:

```sh
cargo run --release --bin annotate -- --waveform "song.mp3" "video.mp4"
```

An optional final argument supplies a signed offset in milliseconds for comparison.

**5. Play.**

```sh
cargo run --release
```

Then play albums in any MPD client. A muted mpv window shows each video as its song comes up.

## Status

`0.0.0-alpha.1`. Built for my own listening and tested on one Mac. Known limitations are listed in [the docs](https://ryan-dfw.github.io/pvplayer/pvplay/index.html#limitations).

Documentation drafted with AI assistance; code written by me.

## License

Licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
