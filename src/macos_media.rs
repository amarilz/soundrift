use std::{sync::mpsc::SyncSender, time::Duration};

use macos_now_playing::{
    Command as MediaCommand, HandlerStatus, HandlerToken, NowPlayingInfo,
    PlaybackState as MediaState, add_command_handler, clear_now_playing_info, run_current_run_loop,
    set_now_playing_info, set_playback_state,
};
use objc2::{MainThreadMarker, rc::autoreleasepool};
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

use crate::{
    app::{Command, PlaybackState, View},
    domain::{SECOND, Tick},
};

const COMMANDS: [(MediaCommand, Command); 5] = [
    (MediaCommand::Play, Command::Play),
    (MediaCommand::Pause, Command::Pause),
    (MediaCommand::TogglePlayPause, Command::TogglePause),
    (MediaCommand::NextTrack, Command::SeekForward),
    (MediaCommand::PreviousTrack, Command::SeekBackward),
];

type Snapshot = (usize, PlaybackState, u8, Tick, u64);

pub struct MediaControls {
    handlers: Vec<HandlerToken>,
    published: Option<Snapshot>,
}

impl MediaControls {
    pub fn new(sender: &SyncSender<Command>) -> Option<Self> {
        let marker = MainThreadMarker::new()?;
        Some(autoreleasepool(|_| {
            let app = NSApplication::sharedApplication(marker);
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            app.finishLaunching();

            let handlers = COMMANDS
                .iter()
                .map(|&(media, command)| {
                    let sender = sender.clone();
                    add_command_handler(media, move || match sender.try_send(command) {
                        Ok(()) => HandlerStatus::Success,
                        Err(_) => HandlerStatus::CommandFailed,
                    })
                })
                .collect();

            Self {
                handlers,
                published: None,
            }
        }))
    }

    pub fn update(&mut self, names: &[String], view: &View) {
        let snapshot = (
            view.index,
            view.state,
            view.speed,
            view.session / SECOND,
            view.jumps,
        );
        if self.published == Some(snapshot) {
            return;
        }

        let playing = view.state == PlaybackState::Playing;
        autoreleasepool(|_| {
            set_now_playing_info(&NowPlayingInfo {
                title: &names[view.index],
                artist: Some("Soundrift"),
                playback_duration: view.track_duration as f64 / SECOND as f64,
                elapsed_playback_time: view.local as f64 / SECOND as f64,
                playback_rate: if playing {
                    f64::from(view.speed) / 10.0
                } else {
                    0.0
                },
                playback_queue_index: view.index as u64,
                playback_queue_count: names.len() as u64,
                ..NowPlayingInfo::default()
            });
            if self
                .published
                .is_none_or(|previous| previous.1 != view.state)
            {
                set_playback_state(if playing {
                    MediaState::Playing
                } else {
                    MediaState::Paused
                });
            }
        });
        self.published = Some(snapshot);
    }

    pub fn poll(&self) {
        autoreleasepool(|_| run_current_run_loop(Duration::from_millis(1)));
    }
}

impl Drop for MediaControls {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            self.handlers.clear();
            set_playback_state(MediaState::Stopped);
            clear_now_playing_info();
            run_current_run_loop(Duration::from_millis(1));
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_buttons_seek_in_their_respective_directions() {
        assert!(COMMANDS.contains(&(MediaCommand::NextTrack, Command::SeekForward)));
        assert!(COMMANDS.contains(&(MediaCommand::PreviousTrack, Command::SeekBackward)));
    }
}
