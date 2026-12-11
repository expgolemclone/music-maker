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
    Previous(u64),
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

fn next_index(index: usize, outcome: player::Outcome) -> Option<usize> {
    match outcome {
        player::Outcome::Finished | player::Outcome::Next => Some(index + 1),
        player::Outcome::Previous => Some(index.saturating_sub(1)),
        player::Outcome::Quit => None,
    }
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
    let mut index = 0;
    while let Some(score) = scores.get(index) {
        println!("{}", score.display());
        let generation = session.set_score(score)?;
        let outcome = player::play(score, &states, &receiver, last_finished)?;
        if matches!(outcome, player::Outcome::Finished) {
            last_finished = generation;
        }
        match next_index(index, outcome) {
            Some(next) => index = next,
            None => break,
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

#[cfg(test)]
mod tests {
    use super::*;
    use player::Outcome;

    #[test]
    fn playlist_moves_in_both_directions_without_wrapping() {
        assert_eq!(next_index(0, Outcome::Previous), Some(0));
        assert_eq!(next_index(1, Outcome::Previous), Some(0));
        assert_eq!(next_index(2, Outcome::Previous), Some(1));
        assert_eq!(next_index(0, Outcome::Next), Some(1));
        assert_eq!(next_index(1, Outcome::Finished), Some(2));
        assert_eq!(next_index(1, Outcome::Quit), None);
    }
}
