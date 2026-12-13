# Soundrift

Soundrift is a terminal player for local MP3 files.

## Features

- Shuffles the tracks at startup, starts at a random point in the library, and plays continuously in a loop.
- Jumps to a random unplayed point. If the entire library has been heard, the next jump starts a new coverage cycle.
- Pauses, resumes, and seeks in 10-second steps across track boundaries.
- Shows the current track, playback progress, listening coverage, and session statistics.

## Run

Build with Rust 1.87 or later. Playback requires an audio output device. On Debian or Ubuntu, install `pkg-config` and `libasound2-dev` before building.

```sh
cargo build --release
./target/release/soundrift ~/audio/comedy
```

If Soundrift is installed, run `soundrift ~/audio/comedy`. Use a folder containing MP3 files directly.

| Key | Action |
| --- | --- |
| `Space` | Pause or resume |
| `s` | Jump to a random unplayed point |
| `←` / `→` | Seek backward or forward 10 seconds |
| `q` / `Ctrl+C` | Quit |

Seeking and random jumps preserve the paused state.
