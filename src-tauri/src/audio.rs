use rodio::{Decoder, DeviceSinkBuilder, Player};
use std::io::Cursor;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Manager, State};

const CONNECTED_WAV: &[u8] = include_bytes!("../resources/connected.wav");
const DISCONNECTED_WAV: &[u8] = include_bytes!("../resources/disconnected.wav");

enum AudioBytes {
    Static(&'static [u8]),
    Owned(Vec<u8>),
}

impl AsRef<[u8]> for AudioBytes {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Static(b) => b,
            Self::Owned(b) => b.as_slice(),
        }
    }
}

/// Lazy audio player that only opens the OS audio sink while a cue is actively
/// playing, then drops it immediately so TalkU never holds the audio device
/// open in the tray and headset switches take effect automatically.
pub struct AudioPlayer {
    generation: Arc<AtomicU64>,
}

impl AudioPlayer {
    pub fn new() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn play(&self, sound_name: &str, app: &AppHandle) -> Result<(), String> {
        let bytes = match sound_name {
            "connected" => AudioBytes::Static(CONNECTED_WAV),
            "disconnected" => AudioBytes::Static(DISCONNECTED_WAV),
            other => {
                let resource_path = app
                    .path()
                    .resolve(
                        format!("resources/{other}.wav"),
                        tauri::path::BaseDirectory::Resource,
                    )
                    .map_err(|e| format!("Failed to resolve resource path: {e}"))?;
                let data = std::fs::read(&resource_path)
                    .map_err(|e| format!("Failed to open audio file at {:?}: {e}", resource_path))?;
                AudioBytes::Owned(data)
            }
        };

        let my_gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let generation = self.generation.clone();
        let cue = sound_name.to_string();

        std::thread::Builder::new()
            .name("talku-audio".into())
            .spawn(move || {
                let mut stream = match DeviceSinkBuilder::open_default_sink() {
                    Ok(s) => s,
                    Err(e) => {
                        log::warn!("failed to open audio sink for '{cue}': {e}");
                        return;
                    }
                };
                stream.log_on_drop(false);

                let source = match Decoder::new(Cursor::new(bytes)) {
                    Ok(s) => s,
                    Err(e) => {
                        log::warn!("failed to decode audio cue '{cue}': {e}");
                        return;
                    }
                };

                let player = Player::connect_new(stream.mixer());
                player.append(source);
                player.play();

                while !player.empty() && generation.load(Ordering::SeqCst) == my_gen {
                    std::thread::sleep(Duration::from_millis(25));
                }
                player.stop();
            })
            .map_err(|e| format!("Failed to spawn audio thread: {e}"))?;

        Ok(())
    }

    pub fn stop(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
}

/// Tauri command to play a bundled audio resource by name (e.g. "connected" or "disconnected")
#[tauri::command]
pub fn play_audio(
    sound_name: String,
    app: AppHandle,
    player_state: State<'_, AudioPlayer>,
) -> Result<(), String> {
    player_state.play(&sound_name, &app)
}

/// Tauri command to stop current audio playback
#[tauri::command]
pub fn stop_audio(player_state: State<'_, AudioPlayer>) -> Result<(), String> {
    player_state.stop();
    Ok(())
}
