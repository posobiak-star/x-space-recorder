//! Local UI preferences, in the same file and format as the Python app. Space URLs, audio and cookies are never stored here.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

pub const FORMATS: [&str; 5] = ["source", "m4a", "mp3", "wav", "opus"];

#[derive(Debug, Clone, PartialEq)]
pub struct Preferences {
    pub output_dir: String,
    pub audio_format: String,
    pub browser: Option<String>,
    pub dark: bool,
}

pub fn preferences_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join("AppData").join("Local"));
    base.join("X Space Recorder").join("settings.json")
}

fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_default()
}

/// Prefers the D drive when present, otherwise the user's Music folder.
pub fn default_output_dir() -> PathBuf {
    let hdd = Path::new("D:\\");
    if cfg!(windows) && hdd.is_dir() {
        return hdd.join("X Space Recorder");
    }
    home_dir().join("Music").join("X Space Recorder")
}

pub fn load(path: &Path, default_output_dir: &Path) -> Preferences {
    // Editors such as Notepad may add a byte order mark, which JSON parsers reject.
    let data: Value = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(text.trim_start_matches('\u{feff}')).ok())
        .unwrap_or(Value::Null);
    let text = |key: &str| data.get(key).and_then(Value::as_str);
    let output_dir = text("output_dir")
        .filter(|value| !value.trim().is_empty() && !value.contains('\0'))
        .map(str::to_string)
        .unwrap_or_else(|| default_output_dir.display().to_string());
    let audio_format = text("audio_format").filter(|value| FORMATS.contains(value)).unwrap_or("source").to_string();
    Preferences {
        output_dir,
        audio_format,
        browser: (text("browser") == Some("firefox")).then(|| "firefox".to_string()),
        dark: text("theme") == Some("dark"),
    }
}

/// Writes through a temporary file so a crash never leaves a half-written settings file.
pub fn save(path: &Path, preferences: &Preferences) -> std::io::Result<()> {
    let folder = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(folder)?;
    let content = json!({
        "output_dir": preferences.output_dir,
        "audio_format": preferences.audio_format,
        "browser": preferences.browser,
        "theme": if preferences.dark { "dark" } else { "light" },
    });
    let mut temporary = tempfile::Builder::new().prefix("settings-").suffix(".tmp").tempfile_in(folder)?;
    temporary.write_all(serde_json::to_string_pretty(&content)?.as_bytes())?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_rejects_invalid_values() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("nested").join("settings.json");
        let saved = Preferences { output_dir: "E:\\録音".into(), audio_format: "mp3".into(), browser: Some("firefox".into()), dark: true };
        save(&path, &saved).unwrap();
        assert_eq!(load(&path, Path::new("default")), saved);
        fs::write(&path, r#"{"output_dir": "", "audio_format": "flac", "browser": "chrome", "theme": "blue"}"#).unwrap();
        assert_eq!(
            load(&path, Path::new("default")),
            Preferences { output_dir: "default".into(), audio_format: "source".into(), browser: None, dark: false }
        );
        fs::write(&path, "\u{feff}{\"audio_format\": \"wav\"}").unwrap();
        assert_eq!(load(&path, Path::new("default")).audio_format, "wav");
        fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path, Path::new("default")).audio_format, "source");
    }
}
