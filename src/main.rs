use std::{
    io,
    path::Path,
    process::ExitCode,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use clap::Parser;
use rand::{SeedableRng, rngs::StdRng, seq::SliceRandom};
use soundrift::{
    app::Controller,
    audio::{Result, discover},
    playback::Engine,
    ui,
};

#[derive(Parser)]
#[command(version, about)]
struct Cli {}

fn main() -> ExitCode {
    Cli::parse();
    let Some(directory) = rfd::FileDialog::new()
        .set_title("Soundrift — Select your MP3 folder")
        .pick_folder()
    else {
        return ExitCode::SUCCESS;
    };
    match run(&directory) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("soundrift: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(directory: &Path) -> Result<()> {
    let started = Instant::now();
    let (mut files, warnings) = discover(directory)?;
    for warning in warnings {
        eprintln!("soundrift: skipping {warning}");
    }
    if files.is_empty() {
        return Err(format!("{}: no playable MP3 files", directory.display()).into());
    }
    let mut rng = StdRng::from_entropy();
    files.shuffle(&mut rng);
    let names: Vec<_> = files
        .iter()
        .map(|file| {
            file.path
                .file_name()
                .unwrap_or(file.path.as_os_str())
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let count = files.len();
    let (commands, receive) = mpsc::sync_channel(8);
    let view = Mutex::new(None);
    let shutdown = AtomicBool::new(false);
    thread::scope(|scope| {
        let worker_view = &view;
        let worker_shutdown = &shutdown;
        let worker = scope.spawn(move || -> Result<()> {
            let backend = Engine::open(files).map_err(|error| {
                io::Error::other(format!("cannot initialize audio output: {error}"))
            })?;
            let mut controller = Controller::start(backend, count, rng, started)?;
            while !worker_shutdown.load(Ordering::Acquire) {
                controller.refresh()?;
                *worker_view
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(controller.view());
                match receive.recv_timeout(Duration::from_millis(25)) {
                    Ok(command) if !worker_shutdown.load(Ordering::Acquire) => {
                        controller.handle(command)?
                    }
                    Ok(_) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
            controller.stop()
        });
        let result = ui::run(&names, &commands, &view, &worker, &shutdown);
        shutdown.store(true, Ordering::Release);
        drop(commands);
        let audio_result = worker
            .join()
            .map_err(|_| io::Error::other("playback worker panicked"))?;
        audio_result?;
        result.map_err(|error| io::Error::other(format!("terminal error: {error}")).into())
    })
}
