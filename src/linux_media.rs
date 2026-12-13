//! MPRIS integration so that desktop media keys and shell media widgets can control playback.

use std::{collections::HashMap, sync::mpsc::SyncSender};

use zbus::{
    blocking::{Connection, connection},
    fdo, interface,
    object_server::SignalEmitter,
    zvariant::{ObjectPath, OwnedValue, Value},
};

use crate::{
    app::{Command, PlaybackState, View},
    domain::{SECOND, Tick},
};

const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";

type Snapshot = (usize, PlaybackState, u8);

struct Root;

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {}

    fn quit(&self) {}

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn identity(&self) -> &str {
        "Soundrift"
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player {
    sender: SyncSender<Command>,
    state: PlaybackState,
    speed: u8,
    title: String,
    index: usize,
    length: Tick,
}

impl Player {
    fn send(&self, command: Command) -> fdo::Result<()> {
        self.sender
            .try_send(command)
            .map_err(|error| fdo::Error::Failed(error.to_string()))
    }
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn next(&self) -> fdo::Result<()> {
        self.send(Command::SeekForward)
    }

    fn previous(&self) -> fdo::Result<()> {
        self.send(Command::SeekBackward)
    }

    fn pause(&self) -> fdo::Result<()> {
        self.send(Command::Pause)
    }

    fn play_pause(&self) -> fdo::Result<()> {
        self.send(Command::TogglePause)
    }

    fn stop(&self) -> fdo::Result<()> {
        self.send(Command::Pause)
    }

    fn play(&self) -> fdo::Result<()> {
        self.send(Command::Play)
    }

    fn seek(&self, _offset: i64) {}

    fn set_position(&self, _track_id: ObjectPath<'_>, _position: i64) {}

    fn open_uri(&self, _uri: &str) {}

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        match self.state {
            PlaybackState::Playing => "Playing",
            PlaybackState::Paused => "Paused",
        }
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        f64::from(self.speed) / 10.0
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        metadata(&self.title, self.index, self.length)
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        3.0
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

fn metadata(title: &str, index: usize, length: Tick) -> HashMap<String, OwnedValue> {
    let mut map = HashMap::new();
    let track_id = format!("{OBJECT_PATH}/track/{index}");
    if let Ok(path) = ObjectPath::try_from(track_id) {
        insert(&mut map, "mpris:trackid", Value::from(path));
    }
    let micros = i64::try_from(length / (SECOND / 1_000_000)).unwrap_or(i64::MAX);
    insert(&mut map, "mpris:length", Value::from(micros));
    insert(&mut map, "xesam:title", Value::from(title));
    insert(&mut map, "xesam:artist", Value::from(vec!["Soundrift"]));
    map
}

fn insert(map: &mut HashMap<String, OwnedValue>, key: &str, value: Value<'_>) {
    if let Ok(value) = value.try_to_owned() {
        map.insert(key.to_owned(), value);
    }
}

pub struct MediaControls {
    connection: Connection,
    published: Option<Snapshot>,
}

impl MediaControls {
    /// Registers Soundrift on the session bus; returns `None` when no session bus is reachable.
    pub fn new(sender: &SyncSender<Command>) -> Option<Self> {
        let player = Player {
            sender: sender.clone(),
            state: PlaybackState::Playing,
            speed: 10,
            title: String::new(),
            index: 0,
            length: 0,
        };
        let name = format!(
            "org.mpris.MediaPlayer2.soundrift.instance{}",
            std::process::id()
        );
        let connection = connection::Builder::session()
            .ok()?
            .name(name)
            .ok()?
            .serve_at(OBJECT_PATH, Root)
            .ok()?
            .serve_at(OBJECT_PATH, player)
            .ok()?
            .build()
            .ok()?;
        Some(Self {
            connection,
            published: None,
        })
    }

    pub fn update(&mut self, names: &[String], view: &View) {
        let snapshot = (view.index, view.state, view.speed);
        if self.published == Some(snapshot) {
            return;
        }
        let Ok(iface) = self
            .connection
            .object_server()
            .interface::<_, Player>(OBJECT_PATH)
        else {
            return;
        };
        let mut player = iface.get_mut();
        player.state = view.state;
        player.speed = view.speed;
        player.title.clone_from(&names[view.index]);
        player.index = view.index;
        player.length = view.track_duration;
        let emitter = iface.signal_emitter();
        let _ = zbus::block_on(emit_changes(&player, emitter));
        self.published = Some(snapshot);
    }
}

async fn emit_changes(player: &Player, emitter: &SignalEmitter<'_>) -> zbus::Result<()> {
    player.playback_status_changed(emitter).await?;
    player.rate_changed(emitter).await?;
    player.metadata_changed(emitter).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_describes_current_track() {
        let map = metadata("episode.mp3", 3, 90 * SECOND);
        assert_eq!(
            map["xesam:title"],
            OwnedValue::try_from(Value::from("episode.mp3")).unwrap()
        );
        assert_eq!(map["mpris:length"], OwnedValue::from(90_000_000_i64));
        assert_eq!(
            map["mpris:trackid"],
            OwnedValue::try_from(Value::from(
                ObjectPath::try_from("/org/mpris/MediaPlayer2/track/3").unwrap()
            ))
            .unwrap()
        );
    }

    #[test]
    fn track_buttons_seek_in_their_respective_directions() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let player = Player {
            sender,
            state: PlaybackState::Playing,
            speed: 10,
            title: String::new(),
            index: 0,
            length: 0,
        };
        player.next().unwrap();
        player.previous().unwrap();
        player.play_pause().unwrap();
        assert!(receiver.try_recv() == Ok(Command::SeekForward));
        assert!(receiver.try_recv() == Ok(Command::SeekBackward));
        assert!(receiver.try_recv() == Ok(Command::TogglePause));
    }
}
