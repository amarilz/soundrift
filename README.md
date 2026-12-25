# Soundrift

Soundrift is a terminal player for local MP3 files.

## Features

- Shuffles the tracks at startup, starts at a random point in the library, and plays continuously in a loop.
- Jumps to a random unplayed point. If the entire library has been heard, the next jump starts a new coverage cycle.
- Pauses, resumes, and seeks in 10-second steps across track boundaries.
- Adjusts playback speed from 1.00× to 3.00× in steps of 0.10×.
- Shows the current track, playback progress, listening coverage, and session statistics.

## Run

Build with Rust 1.87 or later. Playback requires an audio output device. On Debian or Ubuntu, install `pkg-config`, `libasound2-dev` and `libwayland-dev` before building.

```sh
cargo build --release
./target/release/soundrift
```

If Soundrift is installed, run `soundrift`. At startup, select the folder containing your MP3s in the system folder picker. Soundrift scans the selected folder only. Cancel to exit.

On Linux, the picker requires a desktop session with an XDG file chooser portal or Zenity.

| Key | Action |
| --- | --- |
| `Space` | Pause or resume |
| `s` | Jump to a random unplayed point |
| `←` / `→` | Seek backward or forward 10 seconds |
| `-` / `+` (or `=`) | Decrease or increase playback speed |
| `q` / `Ctrl+C` | Quit |

Seeking and random jumps preserve the paused state.

Playback starts at 1.00×. Changing speed preserves the original pitch.

On macOS, the media keys work when Soundrift is the active Now Playing app.
On Linux, Soundrift registers as an MPRIS player on the D-Bus session bus, so desktop media keys and media widgets (e.g. in GNOME or KDE) control it.

Play/Pause toggles playback. Next and Previous seek forward and backward by 10 seconds.
