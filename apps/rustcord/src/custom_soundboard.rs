//! Your own soundboard sounds: audio files you add from your computer, kept
//! in RustCord's config folder (`custom-sounds/`).
//!
//! They play for you on your speakers even when the server turns Discord's
//! soundboard off. While you are in a call and can be heard, they also go
//! through your microphone as your voice, so the others in the call hear
//! them (unless you are muted, server muted, deafened or can't speak there).
//! Nothing is uploaded to Discord.

use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The largest file My Sounds accepts.
pub const MAX_BYTES: u64 = 25 * 1024 * 1024;
/// Audio file types RustCord can decode.
pub const AUDIO_EXTS: &[&str] = &["mp3", "ogg", "wav", "flac", "m4a", "aac"];
/// The folder's name inside RustCord's config folder.
const FOLDER: &str = "custom-sounds";
/// The list of sounds, inside that folder.
const LIST: &str = "sounds.json";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CustomSound {
    pub id: u64,
    /// The name shown in the picker (the file's name without its extension).
    pub name: String,
    /// The audio file's name inside the custom-sounds folder.
    pub file: String,
}

/// The saved list of custom sounds, loaded the first time the soundboard opens.
#[derive(Default)]
pub struct CustomSounds {
    dir: Option<PathBuf>,
    loaded: bool,
    pub sounds: Vec<CustomSound>,
    next_id: u64,
}

impl CustomSounds {
    /// Read the saved list (once) from `config_dir`. No folder (tests): empty.
    pub fn ensure_loaded(&mut self, config_dir: Option<&Path>) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        self.dir = config_dir.map(|d| d.join(FOLDER));
        let Some(dir) = self.dir.clone() else { return };
        let Ok(text) = std::fs::read_to_string(dir.join(LIST)) else { return };
        let Ok(sounds) = serde_json::from_str::<Vec<CustomSound>>(&text) else { return };
        self.sounds = sounds.into_iter().filter(|s| dir.join(&s.file).is_file()).collect();
        self.next_id = self.sounds.iter().map(|s| s.id).max().unwrap_or(0) + 1;
    }

    fn save(&self) {
        let Some(dir) = &self.dir else { return };
        crate::features::write_json(&dir.join(LIST), &self.sounds);
    }

    /// Where a sound's audio file is kept.
    pub fn path(&self, sound: &CustomSound) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(&sound.file))
    }

    /// Add the audio file at `path`: checked, copied into RustCord's config
    /// folder, and listed in the picker from now on.
    pub fn add_path(&mut self, path: &Path) -> Result<CustomSound, String> {
        let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
        if !AUDIO_EXTS.contains(&ext.as_str()) {
            return Err(format!("use an audio file ({})", AUDIO_EXTS.join(", ")));
        }
        let name = path.file_stem().and_then(|n| n.to_str()).unwrap_or("Sound").trim().to_string();
        let name = if name.is_empty() { "Sound".to_string() } else { name };
        let bytes: Arc<[u8]> = std::fs::read(path).map_err(|e| format!("couldn't read the file: {e}"))?.into();
        if bytes.is_empty() {
            return Err("the file is empty".into());
        }
        if bytes.len() as u64 > MAX_BYTES {
            return Err(format!("the file is larger than {} MB", MAX_BYTES / (1024 * 1024)));
        }
        // Decode the start of it now, so a file that isn't audio is refused
        // before it joins the list.
        let decoded = crate::audio::mic_sound(bytes.clone(), 1.0).map_err(|e| format!("that file isn't audio RustCord can play: {e}"))?;
        if decoded.is_empty() {
            return Err("that file isn't audio RustCord can play".into());
        }
        let Some(dir) = self.dir.clone() else { return Err("RustCord has no config folder".into()) };
        std::fs::create_dir_all(&dir).map_err(|e| format!("couldn't make the sounds folder: {e}"))?;
        let id = self.next_id.max(1);
        self.next_id = id + 1;
        let file = format!("{id}.{ext}");
        std::fs::write(dir.join(&file), &bytes).map_err(|e| format!("couldn't save the sound: {e}"))?;
        let sound = CustomSound { id, name, file };
        self.sounds.push(sound.clone());
        self.save();
        Ok(sound)
    }

    /// Remove one of your sounds, and its audio file.
    pub fn remove(&mut self, id: u64) {
        let Some(at) = self.sounds.iter().position(|s| s.id == id) else { return };
        let sound = self.sounds.remove(at);
        if let Some(path) = self.path(&sound) {
            let _ = std::fs::remove_file(path);
        }
        self.save();
    }

    /// Read a sound's audio file for playing.
    pub fn load_bytes(&self, sound: &CustomSound) -> Result<Arc<[u8]>, String> {
        let path = self.path(sound).ok_or("RustCord has no config folder")?;
        std::fs::read(&path).map(Arc::from).map_err(|e| format!("couldn't read {}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let data = (frames * 2) as u32;
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&48_000u32.to_le_bytes());
        out.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data.to_le_bytes());
        for _ in 0..frames {
            out.extend_from_slice(&8_000i16.to_le_bytes());
        }
        out
    }

    #[test]
    fn added_sounds_are_copied_saved_and_removed() {
        let root = std::env::temp_dir().join(format!("rustcord-custom-sounds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let source = root.join("air horn.wav");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&source, wav(4_800)).unwrap();

        let mut sounds = CustomSounds::default();
        sounds.ensure_loaded(Some(&root));
        let added = sounds.add_path(&source).expect("a WAV is accepted");
        assert_eq!(added.name, "air horn");
        let kept = sounds.path(&added).unwrap();
        assert!(kept.is_file(), "copied into the config folder");
        assert!(sounds.load_bytes(&added).is_ok());

        // A second run finds it again.
        let mut again = CustomSounds::default();
        again.ensure_loaded(Some(&root));
        assert_eq!(again.sounds, vec![added.clone()]);
        assert_eq!(again.add_path(&source).unwrap().id, added.id + 1, "new id, no clash");

        again.remove(added.id);
        assert!(!kept.exists());
        let mut last = CustomSounds::default();
        last.ensure_loaded(Some(&root));
        assert_eq!(last.sounds.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn files_that_are_not_audio_are_refused() {
        let root = std::env::temp_dir().join(format!("rustcord-custom-sounds-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let text = root.join("notes.txt");
        std::fs::write(&text, b"hello").unwrap();
        let fake = root.join("fake.mp3");
        std::fs::write(&fake, b"not audio at all").unwrap();
        let mut sounds = CustomSounds::default();
        sounds.ensure_loaded(Some(&root));
        assert!(sounds.add_path(&text).is_err());
        assert!(sounds.add_path(&fake).is_err());
        assert!(sounds.sounds.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
