use crate::Control;
use anyhow::Result;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::Sender,
    },
};
use windows::{
    Foundation::TypedEventHandler,
    Media::{
        MediaPlaybackStatus, MediaPlaybackType, Playback::MediaPlayer,
        SystemMediaTransportControls, SystemMediaTransportControlsButton,
        SystemMediaTransportControlsButtonPressedEventArgs,
    },
    core::HSTRING,
};

pub struct MediaSession {
    player: MediaPlayer,
    controls: SystemMediaTransportControls,
    button_token: i64,
    generation: Arc<AtomicU64>,
}

impl MediaSession {
    pub fn new(sender: Sender<Control>) -> Result<Self> {
        let player = MediaPlayer::new()?;
        player.CommandManager()?.SetIsEnabled(false)?;
        let controls = player.SystemMediaTransportControls()?;
        controls.SetIsEnabled(true)?;
        controls.SetIsNextEnabled(true)?;
        controls.SetIsPreviousEnabled(true)?;
        controls
            .DisplayUpdater()?
            .SetType(MediaPlaybackType::Music)?;
        let generation = Arc::new(AtomicU64::new(0));
        let current = Arc::clone(&generation);
        let button_token = controls.ButtonPressed(&TypedEventHandler::new(
            move |_,
                  args: windows::core::Ref<
                '_,
                SystemMediaTransportControlsButtonPressedEventArgs,
            >| {
                let generation = current.load(Ordering::SeqCst);
                let control = match args.ok()?.Button()? {
                    SystemMediaTransportControlsButton::Next => Control::Next(generation),
                    SystemMediaTransportControlsButton::Previous => Control::Previous(generation),
                    _ => return Ok(()),
                };
                let _ = sender.send(control);
                Ok(())
            },
        ))?;
        controls.SetPlaybackStatus(MediaPlaybackStatus::Playing)?;
        Ok(Self {
            player,
            controls,
            button_token,
            generation,
        })
    }

    pub fn set_score(&self, path: &Path) -> Result<u64> {
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let title = path.file_stem().unwrap_or_default().to_string_lossy();
        let display = self.controls.DisplayUpdater()?;
        display
            .MusicProperties()?
            .SetTitle(&HSTRING::from(title.as_ref()))?;
        display.Update()?;
        Ok(generation)
    }
}

impl Drop for MediaSession {
    fn drop(&mut self) {
        let _ = self
            .controls
            .SetPlaybackStatus(MediaPlaybackStatus::Stopped);
        let _ = self.controls.RemoveButtonPressed(self.button_token);
        let _ = self.controls.SetIsEnabled(false);
        let _ = self.player.Close();
    }
}
