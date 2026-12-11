use crate::Control;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    fs, io,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
        Threading::CREATE_NO_WINDOW,
    },
};

const POLL: Duration = Duration::from_millis(100);

pub enum Outcome {
    Finished,
    Next,
    Previous,
    Quit,
}

impl From<Control> for Outcome {
    fn from(control: Control) -> Self {
        match control {
            Control::Next(_) => Self::Next,
            Control::Previous(_) => Self::Previous,
            Control::Quit => Self::Quit,
        }
    }
}

#[derive(Deserialize)]
struct PlayerState {
    pid: u32,
    port: u16,
    state: String,
}

struct PlayerInfo {
    port: u16,
    state_file: PathBuf,
}

fn command(name: &str) -> Command {
    let mut command = Command::new(name);
    command.env("ALDA_DISABLE_SPAWNING", "yes");
    command
}

pub fn state_directory() -> Result<PathBuf> {
    let output = command("alda-player").arg("info").output()?;
    ensure!(output.status.success(), "alda-player info failed");
    let info = String::from_utf8(output.stdout)?;
    let version = info
        .lines()
        .find_map(|line| line.strip_prefix("alda-player "))
        .context("alda-player info did not report a version")?;
    let logs = info
        .lines()
        .find_map(|line| line.strip_prefix("log path: "))
        .context("alda-player info did not report a log path")?;
    let cache = Path::new(logs)
        .parent()
        .context("Alda log path has no parent")?;
    Ok(cache.join("state").join("players").join(version.trim()))
}

struct Process(Child);

impl Process {
    fn start(command: &mut Command) -> Result<Self> {
        Ok(Self(command.spawn()?))
    }

    fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        Ok(self.0.try_wait()?)
    }

    fn terminate(&mut self) -> Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        let status = Command::new("taskkill")
            .args(["/pid", &self.0.id().to_string(), "/t", "/f"])
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() && self.try_wait()?.is_none() {
            bail!("Could not terminate process tree {}", self.0.id());
        }
        self.0.wait()?;
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

struct Snapshot(HANDLE);

impl Drop for Snapshot {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn parent_pid(pid: u32) -> Result<Option<u32>> {
    let snapshot = Snapshot(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)? });
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe { Process32FirstW(snapshot.0, &mut entry)? };
    loop {
        if entry.th32ProcessID == pid {
            return Ok(Some(entry.th32ParentProcessID));
        }
        if unsafe { Process32NextW(snapshot.0, &mut entry) }.is_err() {
            return Ok(None);
        }
    }
}

fn read_state(path: &Path) -> Option<PlayerState> {
    // Alda rewrites its state file in place, so it can briefly be incomplete.
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn find_ready(states: &Path, launcher_pid: u32) -> Result<Option<PlayerInfo>> {
    let entries = match fs::read_dir(states) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let path = entry?.path();
        if path
            .extension()
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        if let Some(state) = read_state(&path)
            && state.state == "ready"
            && (state.pid == launcher_pid || parent_pid(state.pid)? == Some(launcher_pid))
        {
            return Ok(Some(PlayerInfo {
                port: state.port,
                state_file: path,
            }));
        }
    }
    Ok(None)
}

fn receive_control(receiver: &Receiver<Control>, last_finished: u64) -> Result<Option<Control>> {
    match receiver.recv_timeout(POLL) {
        // A late press for a naturally finished score must not affect the next one.
        Ok(Control::Next(generation) | Control::Previous(generation))
            if generation <= last_finished =>
        {
            Ok(None)
        }
        Ok(control) => Ok(Some(control)),
        Err(RecvTimeoutError::Timeout) => Ok(None),
        Err(RecvTimeoutError::Disconnected) => bail!("Media control channel disconnected"),
    }
}

struct Player {
    process: Process,
    info: Option<PlayerInfo>,
}

impl Player {
    fn start() -> Result<Self> {
        let mut cmd = command("alda-player");
        cmd.arg("run")
            .creation_flags(CREATE_NO_WINDOW.0)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(Self {
            process: Process::start(&mut cmd)?,
            info: None,
        })
    }

    fn play(
        &mut self,
        score: &Path,
        states: &Path,
        receiver: &Receiver<Control>,
        last_finished: u64,
    ) -> Result<Outcome> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(control) = receive_control(receiver, last_finished)? {
                return Ok(control.into());
            }
            if let Some(status) = self.process.try_wait()? {
                bail!("Alda player exited before becoming ready: {status}");
            }
            self.info = find_ready(states, self.process.0.id())?;
            if self.info.is_some() {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "Timed out waiting for Alda player to become ready"
            );
        }

        let info = self.info.as_ref().unwrap();
        let mut cmd = command("alda");
        cmd.arg("play")
            .arg("--port")
            .arg(info.port.to_string())
            .arg("-f")
            .arg(score);
        let mut play = Process::start(&mut cmd)?;
        let mut scheduled = false;
        loop {
            if let Some(control) = receive_control(receiver, last_finished)? {
                play.terminate()?;
                return Ok(control.into());
            }
            if let Some(status) = self.process.try_wait()? {
                bail!("Alda player exited before playback finished: {status}");
            }
            if !scheduled && let Some(status) = play.try_wait()? {
                ensure!(status.success(), "alda play failed: {status}");
                scheduled = true;
            }
            if scheduled
                && read_state(&info.state_file).is_some_and(|state| state.state == "finished")
            {
                return Ok(Outcome::Finished);
            }
        }
    }

    fn shutdown(&mut self) -> Result<()> {
        if self.process.try_wait()?.is_some() {
            return Ok(());
        }
        if let Some(info) = &self.info {
            let output = command("alda")
                .arg("shutdown")
                .arg("--port")
                .arg(info.port.to_string())
                .output()?;
            ensure!(
                output.status.success(),
                "alda shutdown failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if self.process.try_wait()?.is_some() {
                    return Ok(());
                }
                thread::sleep(POLL);
            }
        }
        self.process.terminate()
    }
}

pub fn play(
    score: &Path,
    states: &Path,
    receiver: &Receiver<Control>,
    last_finished: u64,
) -> Result<Outcome> {
    let mut player = Player::start().context("Cannot start Alda player")?;
    let result = player.play(score, states, receiver, last_finished);
    let cleanup = player.shutdown();
    match result {
        Ok(control) => {
            cleanup?;
            Ok(control)
        }
        Err(error) => {
            if let Err(cleanup_error) = cleanup {
                eprintln!("Could not shut down Alda player: {cleanup_error:#}");
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_navigation_after_natural_completion_does_not_affect_the_next_score() -> Result<()> {
        let (sender, receiver) = std::sync::mpsc::channel();
        sender.send(Control::Next(1))?;
        sender.send(Control::Previous(1))?;
        sender.send(Control::Next(2))?;
        sender.send(Control::Previous(2))?;
        sender.send(Control::Quit)?;
        assert_eq!(receive_control(&receiver, 1)?, None);
        assert_eq!(receive_control(&receiver, 1)?, None);
        assert_eq!(receive_control(&receiver, 1)?, Some(Control::Next(2)));
        assert_eq!(receive_control(&receiver, 1)?, Some(Control::Previous(2)));
        assert_eq!(receive_control(&receiver, 1)?, Some(Control::Quit));

        // Consecutive presses for a skipped score remain queued in order.
        sender.send(Control::Previous(3))?;
        sender.send(Control::Next(3))?;
        assert_eq!(receive_control(&receiver, 1)?, Some(Control::Previous(3)));
        assert_eq!(receive_control(&receiver, 1)?, Some(Control::Next(3)));
        Ok(())
    }

    #[test]
    fn ready_player_must_belong_to_launcher_and_have_a_complete_state() -> Result<()> {
        let dir = tempfile::Builder::new()
            .prefix("music-maker-state-")
            .tempdir_in("C:/dev/tmp")?;
        let current = std::process::id();
        let parent = parent_pid(current)?.context("Test process has no parent")?;
        let foreign = dir.path().join("foreign.json");
        let partial = dir.path().join("partial.json");
        let owned = dir.path().join("owned.json");

        fs::write(
            &foreign,
            format!(r#"{{"pid":{parent},"port":1001,"state":"ready"}}"#),
        )?;
        fs::write(&partial, b"{\"pid\":")?;
        fs::write(
            &owned,
            format!(r#"{{"pid":{current},"port":1002,"state":"active"}}"#),
        )?;
        assert!(find_ready(dir.path(), current)?.is_none());

        fs::write(
            &owned,
            format!(r#"{{"pid":{current},"port":1002,"state":"ready"}}"#),
        )?;
        let found = find_ready(dir.path(), current)?.context("Owned player not found")?;
        assert_eq!(found.port, 1002);
        assert_eq!(found.state_file, owned);

        fs::write(
            &foreign,
            format!(r#"{{"pid":{parent},"port":1001,"state":"active"}}"#),
        )?;
        let found = find_ready(dir.path(), parent)?.context("Child player not found")?;
        assert_eq!(found.port, 1002);
        assert_eq!(found.state_file, owned);
        Ok(())
    }
}
