use std::{
    io::{self, Stdout, stdout},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
    },
    thread::ScopedJoinHandle,
    time::{Duration, Instant},
};

use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MediaKeyCode},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Gauge, Paragraph},
};

use crate::{
    app::{Command, PlaybackState, View},
    domain::{SECOND, Tick},
};

#[cfg(target_os = "linux")]
use crate::linux_media::MediaControls;
#[cfg(target_os = "macos")]
use crate::macos_media::MediaControls;

struct TerminalSession;

impl TerminalSession {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let guard = Self;
        execute!(stdout(), EnterAlternateScreen, crossterm::cursor::Hide)?;
        Ok(guard)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = execute!(stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
        let _ = disable_raw_mode();
    }
}

pub fn run<T>(
    names: &[String],
    commands: &SyncSender<Command>,
    view: &Mutex<Option<View>>,
    worker: &ScopedJoinHandle<'_, T>,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    let _session = TerminalSession::enter()?;
    let mut terminal: Terminal<CrosstermBackend<Stdout>> =
        Terminal::new(CrosstermBackend::new(stdout()))?;
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    let mut resize = true;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut media = None;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let mut media_attempted = false;
    while !worker.is_finished() {
        if resize || last_draw.elapsed() >= Duration::from_millis(100) {
            let view = view
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            if let Some(view) = &view {
                if !media_attempted {
                    media_attempted = true;
                    media = MediaControls::new(commands);
                }
                if let Some(media) = &mut media {
                    media.update(names, view);
                }
            }
            terminal.draw(|frame| render(frame, names, view.as_ref()))?;
            last_draw = Instant::now();
            resize = false;
        }
        let wait = Duration::from_millis(100).saturating_sub(last_draw.elapsed());
        #[cfg(target_os = "macos")]
        let wait = if let Some(media) = &media {
            media.poll();
            wait.min(Duration::from_millis(20))
        } else {
            wait
        };
        if event::poll(wait)? {
            match event::read()? {
                Event::Resize(..) => resize = true,
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if quits(key) {
                        shutdown.store(true, Ordering::Release);
                        break;
                    }
                    if let Some(command) = command(key) {
                        let _ = commands.try_send(command);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(())
}

pub fn quits(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('q' | 'Q'))
        || matches!(key.code, KeyCode::Char('c' | 'C'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn command(key: KeyEvent) -> Option<Command> {
    match (key.code, key.kind) {
        (KeyCode::Char('s' | 'S'), KeyEventKind::Press) => Some(Command::RandomJump),
        (KeyCode::Char(' ') | KeyCode::Media(MediaKeyCode::PlayPause), KeyEventKind::Press) => {
            Some(Command::TogglePause)
        }
        (KeyCode::Media(MediaKeyCode::Play), KeyEventKind::Press) => Some(Command::Play),
        (KeyCode::Media(MediaKeyCode::Pause), KeyEventKind::Press) => Some(Command::Pause),
        (
            KeyCode::Media(MediaKeyCode::TrackPrevious | MediaKeyCode::Rewind),
            KeyEventKind::Press,
        ) => Some(Command::SeekBackward),
        (
            KeyCode::Media(MediaKeyCode::TrackNext | MediaKeyCode::FastForward),
            KeyEventKind::Press,
        ) => Some(Command::SeekForward),
        (KeyCode::Char('+' | '='), _) => Some(Command::Faster),
        (KeyCode::Char('-'), _) => Some(Command::Slower),
        (KeyCode::Left, _) => Some(Command::SeekBackward),
        (KeyCode::Right, _) => Some(Command::SeekForward),
        _ => None,
    }
}

fn display_time(time: Tick) -> String {
    let seconds = time / SECOND;
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

fn safe_text(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { '�' } else { ch })
        .collect()
}

fn panel(title: &str) -> Block<'_> {
    Block::default().borders(Borders::ALL).title(title)
}

const SHORTCUTS: &str = "Space Pause/Play  S Random jump  ←/→ Seek 10s  -/+ Speed  Q Quit";

fn render(frame: &mut Frame<'_>, names: &[String], view: Option<&View>) {
    let Some(view) = view else {
        frame.render_widget(
            Paragraph::new("Preparing playback…\n\nQ Quit").block(panel(" Soundrift ")),
            frame.area(),
        );
        return;
    };
    let area = frame.area();
    let state = match view.state {
        PlaybackState::Playing => "Playing",
        PlaybackState::Paused => "Paused",
    };
    let status = format!(" {state} · {:.2}× ", f32::from(view.speed) / 10.0);
    if area.height < 19 || area.width < 45 {
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(safe_text(&names[view.index])),
                Line::from(format!(
                    "{} / {}",
                    display_time(view.local),
                    display_time(view.track_duration)
                )),
                Line::from(status.trim().to_owned()),
                Line::from("Space  S  ←/→  -/+  Q"),
            ])
            .block(panel(" Soundrift ")),
            area,
        );
        return;
    }
    let [track, range, stats, keys] = Layout::vertical([
        Constraint::Length(5),
        Constraint::Length(5),
        Constraint::Min(6),
        Constraint::Length(2),
    ])
    .areas(area);

    let header = panel(" Soundrift ").title_top(Line::from(status).right_aligned());
    let [file, progress, details] =
        Layout::vertical([Constraint::Length(1); 3]).areas(header.inner(track));
    frame.render_widget(header, track);
    frame.render_widget(
        Paragraph::new(safe_text(&names[view.index]))
            .style(Style::default().add_modifier(Modifier::BOLD)),
        file,
    );
    frame.render_widget(
        Gauge::default()
            .ratio(view.local as f64 / view.track_duration as f64)
            .gauge_style(Style::default().fg(Color::Cyan))
            .label(format!(
                "{} / {}",
                display_time(view.local),
                display_time(view.track_duration)
            )),
        progress,
    );
    frame.render_widget(
        Paragraph::new(format!("Track {} / {}", view.index + 1, names.len())),
        details,
    );

    let timeline = panel(" Virtual timeline ");
    let inner = timeline.inner(range);
    frame.render_widget(timeline, range);
    frame.render_widget(
        Paragraph::new(timeline_lines(view, usize::from(inner.width))),
        inner,
    );

    let unique = view.history.unique();
    let statistics = vec![
        Line::from(format!(
            "Session                  {}",
            display_time(view.session)
        )),
        Line::from(format!(
            "Total playback           {}",
            display_time(view.playback)
        )),
        Line::from(format!("Unique audio listened    {}", display_time(unique))),
        Line::from(format!(
            "Listening coverage       {:.1}%",
            100.0 * unique as f64 / view.total as f64
        )),
        Line::from(format!("Random jumps             {}", view.jumps)),
    ];
    frame.render_widget(
        Paragraph::new(statistics).block(panel(" Session statistics ")),
        stats,
    );
    let shortcuts = if area.width >= 64 {
        SHORTCUTS
    } else {
        "Space  S Jump  ←/→ Seek  -/+ Speed  Q Quit"
    };
    let mut footer = vec![Line::from(shortcuts)];
    if let Some(notice) = &view.notice {
        footer.push(Line::styled(
            safe_text(notice),
            Style::default().fg(Color::Yellow),
        ));
    }
    frame.render_widget(Paragraph::new(footer), keys);
}

fn timeline_lines(view: &View, width: usize) -> Vec<Line<'static>> {
    let mut intervals = view.history.intervals().iter().peekable();
    let mut cells = Vec::with_capacity(width);
    for column in 0..width {
        let start = (u128::from(view.total) * column as u128 / width as u128) as Tick;
        let end = (u128::from(view.total) * (column + 1) as u128 / width as u128) as Tick;
        while intervals
            .peek()
            .is_some_and(|interval| interval.end <= start)
        {
            intervals.next();
        }
        let listened = intervals
            .peek()
            .is_some_and(|interval| interval.start < end);
        cells.push(if listened {
            Span::styled("█", Style::default().fg(Color::Cyan))
        } else {
            Span::raw("░")
        });
    }
    let cursor = (u128::from(view.position) * width as u128 / u128::from(view.total)) as usize;
    let marker = format!("{}▲", " ".repeat(cursor.min(width.saturating_sub(1))));
    let subtitle = format!(
        "{} / {}  █ Listened  ░ Unlistened",
        display_time(view.position),
        display_time(view.total)
    );
    vec![Line::from(cells), Line::from(marker), Line::from(subtitle)]
}

#[cfg(test)]
mod tests {
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::domain::History;

    #[test]
    fn screen_renders_progress_history_statistics_and_keys_after_resize() {
        let view = View {
            index: 0,
            local: 5 * SECOND,
            position: 5 * SECOND,
            track_duration: 20 * SECOND,
            total: 20 * SECOND,
            history: {
                let mut history = History::new(20 * SECOND);
                history.add(0, 5 * SECOND);
                history
            },
            playback: 5 * SECOND,
            session: 8 * SECOND,
            jumps: 1,
            state: PlaybackState::Paused,
            speed: 11,
            notice: None,
        };
        let names = ["comedy.mp3".to_owned()];
        let mut terminal = Terminal::new(TestBackend::new(80, 19)).unwrap();
        terminal
            .draw(|frame| render(frame, &names, Some(&view)))
            .unwrap();
        let screen = terminal.backend().to_string();
        for expected in [
            "Paused · 1.10×",
            "comedy.mp3",
            "00:00:05 / 00:00:20",
            "25.0%",
            "S Random jump",
            "-/+ Speed",
            "▲",
            "█",
            "░",
        ] {
            assert!(
                screen.contains(expected),
                "{expected} missing from\n{screen}"
            );
        }
        terminal.backend_mut().resize(28, 8);
        terminal
            .draw(|frame| render(frame, &names, Some(&view)))
            .unwrap();
        assert!(
            terminal
                .backend()
                .to_string()
                .contains("Space  S  ←/→  -/+  Q")
        );
    }

    #[test]
    fn keys_translate_to_commands_and_ctrl_c_quits() {
        assert!(quits(KeyEvent::new(
            KeyCode::Char('c'),
            KeyModifiers::CONTROL
        )));
        assert!(quits(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)));
        for (code, expected) in [
            (KeyCode::Char('s'), Command::RandomJump),
            (KeyCode::Char(' '), Command::TogglePause),
            (KeyCode::Media(MediaKeyCode::Play), Command::Play),
            (KeyCode::Media(MediaKeyCode::Pause), Command::Pause),
            (
                KeyCode::Media(MediaKeyCode::PlayPause),
                Command::TogglePause,
            ),
            (
                KeyCode::Media(MediaKeyCode::TrackNext),
                Command::SeekForward,
            ),
            (
                KeyCode::Media(MediaKeyCode::TrackPrevious),
                Command::SeekBackward,
            ),
            (
                KeyCode::Media(MediaKeyCode::FastForward),
                Command::SeekForward,
            ),
            (KeyCode::Char('+'), Command::Faster),
            (KeyCode::Char('='), Command::Faster),
            (KeyCode::Char('-'), Command::Slower),
            (KeyCode::Left, Command::SeekBackward),
            (KeyCode::Right, Command::SeekForward),
        ] {
            assert!(command(KeyEvent::new(code, KeyModifiers::NONE)) == Some(expected));
        }
    }
}
