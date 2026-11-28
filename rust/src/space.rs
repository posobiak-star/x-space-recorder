//! Space URLs, output file names and locating FFmpeg.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;

fn space_url_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^https?://(?:www\.)?(?:x|twitter)\.com/i/spaces/([A-Za-z0-9]+)(?:[/?#].*)?$").unwrap()
    })
}

/// Returns the canonical x.com URL and the Space ID, or an error message for the user.
pub fn normalize_space_url(value: &str) -> Result<(String, String), String> {
    let captures = space_url_re()
        .captures(value.trim())
        .ok_or_else(|| "X SpaceのURLを指定してください（例: https://x.com/i/spaces/1abcDEF）".to_string())?;
    let space_id = captures[1].to_string();
    Ok((format!("https://x.com/i/spaces/{space_id}"), space_id))
}

/// Makes a Space title usable as a Windows file name.
pub fn safe_title(value: &str) -> String {
    static INVALID: OnceLock<Regex> = OnceLock::new();
    static RESERVED: OnceLock<Regex> = OnceLock::new();
    let invalid = INVALID.get_or_init(|| Regex::new(r#"[<>:"/\\|?*\x00-\x1f]"#).unwrap());
    let reserved = RESERVED.get_or_init(|| Regex::new(r"(?i)^(CON|PRN|AUX|NUL|COM[1-9]|LPT[1-9])$").unwrap());
    let replaced = invalid.replace_all(value, "_");
    let trimmed = replaced.trim_matches([' ', '.']);
    let shortened: String = trimmed.chars().take(100).collect();
    let mut cleaned = shortened.trim_end_matches([' ', '.']).to_string();
    if cleaned.is_empty() {
        cleaned = "X Space".to_string();
    }
    if reserved.is_match(cleaned.split('.').next().unwrap_or("")) {
        cleaned.insert(0, '_');
    }
    cleaned
}

/// The first `title.ext`, `title (2).ext`, ... that does not exist yet.
pub fn unique_output_path(directory: &Path, title: &str, extension: &str) -> PathBuf {
    let mut candidate = directory.join(format!("{title}.{extension}"));
    let mut counter = 2;
    while candidate.exists() {
        candidate = directory.join(format!("{title} ({counter}).{extension}"));
        counter += 1;
    }
    candidate
}

/// Finds the folder holding ffmpeg on PATH or in WinGet's per-user package directory.
pub fn find_ffmpeg() -> Option<PathBuf> {
    let executable = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    if let Some(paths) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&paths) {
            if directory.join(executable).is_file() {
                return Some(directory);
            }
        }
    }
    let packages = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Microsoft").join("WinGet").join("Packages");
    let mut matches = Vec::new();
    for package in std::fs::read_dir(packages).ok()?.flatten() {
        if !package.file_name().to_string_lossy().starts_with("Gyan.FFmpeg_") {
            continue;
        }
        for build in std::fs::read_dir(package.path()).into_iter().flatten().flatten() {
            let bin = build.path().join("bin");
            if bin.join(executable).is_file() {
                matches.push(bin);
            }
        }
    }
    matches.sort();
    matches.pop()
}

/// The folder beside the app that holds its helpers, so the download shows little more than the app itself.
pub const RESOURCES_DIR: &str = "resources";

/// Looks beside this program and in its resources folder, then in the folders a source checkout uses.
fn locate(explicit: Option<PathBuf>, name: &str) -> Option<PathBuf> {
    if explicit.is_some() {
        return explicit;
    }
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let checkout = exe_dir.ancestors().find(|dir| dir.join("ytdlp_plugins").is_dir() && dir.join(".tools").is_dir());
    [
        Some(exe_dir.join(RESOURCES_DIR).join(name)),
        Some(exe_dir.join(name)),
        checkout.map(|dir| dir.join(".tools").join(name)),
        checkout.map(|dir| dir.join(name)),
    ]
    .into_iter()
    .flatten()
    .find(|path| path.exists())
}

/// The yt-dlp command line with the full-ID plugin when it is found, and whether it was.
pub fn ytdlp_command(explicit_ytdlp: Option<PathBuf>, explicit_plugins: Option<PathBuf>) -> (Vec<String>, bool) {
    let name = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };
    let ytdlp = locate(explicit_ytdlp, name).map(|path| path.display().to_string()).unwrap_or_else(|| "yt-dlp".to_string());
    let mut command = vec![ytdlp];
    let plugins = locate(explicit_plugins, "ytdlp_plugins");
    if let Some(plugins) = &plugins {
        command.extend(["--plugin-dirs".to_string(), plugins.display().to_string()]);
    }
    (command, plugins.is_some())
}

pub fn find_firefox() -> Option<PathBuf> {
    let executable = if cfg!(windows) { "firefox.exe" } else { "firefox" };
    let on_path = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|directory| directory.join(executable));
    let installed = ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|root| PathBuf::from(root).join("Mozilla Firefox").join("firefox.exe"));
    on_path.chain(installed).find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_x_and_twitter_urls() {
        assert_eq!(
            normalize_space_url("https://x.com/i/spaces/1AbC23/peek?x=1").unwrap(),
            ("https://x.com/i/spaces/1AbC23".to_string(), "1AbC23".to_string())
        );
        assert_eq!(
            normalize_space_url(" https://twitter.com/i/spaces/1VNLPqOAVlyeqz?s=20 ").unwrap().1,
            "1VNLPqOAVlyeqz"
        );
        assert!(normalize_space_url("https://x.com/user/status/123").is_err());
    }

    #[test]
    fn safe_title_handles_invalid_reserved_and_empty_names() {
        assert_eq!(safe_title("a/b:c?"), "a_b_c_");
        assert_eq!(safe_title("CON"), "_CON");
        assert_eq!(safe_title(" ... "), "X Space");
        assert_eq!(safe_title(&"あ".repeat(150)).chars().count(), 100);
    }

    #[test]
    fn unique_output_path_avoids_overwrite() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("Space名.m4a"), b"").unwrap();
        assert_eq!(unique_output_path(directory.path(), "Space名", "m4a"), directory.path().join("Space名 (2).m4a"));
    }
}
