mod media;
mod player;

use anyhow::{Context, Result, bail};
use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::mpsc,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
    Next(u64),
    Quit,
}

struct WindowsRuntime;

impl WindowsRuntime {
    fn new() -> Result<Self> {
        unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
        Ok(Self)
    }
}

impl Drop for WindowsRuntime {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

fn collect_scores(dir: &Path, scores: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("Cannot read {}", dir.display()))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_scores(&entry.path(), scores)?;
        } else if kind.is_file()
            && entry
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("alda"))
        {
            scores.push(entry.path());
        }
    }
    Ok(())
}

fn run() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let score = args.next();
    if args.next().is_some() {
        bail!("Usage: music-maker [score.alda]");
    }

    let mut scores = Vec::new();
    if let Some(score) = score {
        scores.push(PathBuf::from(score));
    } else {
        collect_scores(Path::new("songs"), &mut scores)?;
        scores.sort_by_cached_key(|path| path.to_string_lossy().to_lowercase());
    }
    if scores.is_empty() {
        return Ok(());
    }

    let _runtime = WindowsRuntime::new()?;
    let (sender, receiver) = mpsc::channel();
    let quit = sender.clone();
    ctrlc::set_handler(move || {
        let _ = quit.send(Control::Quit);
    })?;
    let session = media::MediaSession::new(sender)?;
    let states = player::state_directory()?;

    let mut last_finished = 0;
    for score in scores {
        println!("{}", score.display());
        let generation = session.set_score(&score)?;
        match player::play(&score, &states, &receiver, last_finished)? {
            player::Outcome::Finished => last_finished = generation,
            player::Outcome::Skipped => {}
            player::Outcome::Quit => break,
        }
    }
    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Error: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
