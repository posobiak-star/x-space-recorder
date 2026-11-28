//! Desktop app: a Tauri window whose web page (ui/) drives the recording engine through these commands.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{mpsc, Arc, Mutex};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow, WindowEvent};
use xsr::archive::{ArchiveProgress, ArchiveSession, Outcome, SessionConfig, Timing};
use xsr::net::{hide_console, UreqHttp, YtDlp};
use xsr::prefs::{self, Preferences, FORMATS};
use xsr::space::{find_ffmpeg, find_firefox, normalize_space_url, safe_title, ytdlp_command};

const HELP_URL: &str = "https://github.com/posobiak-star/x-space-recorder#readme";
const FIREFOX_URL: &str = "https://www.mozilla.org/firefox/new/";
const AUDIO_EXTENSIONS: [&str; 4] = ["m4a", "mp3", "wav", "opus"];

struct Inner {
    prefs_path: PathBuf,
    prefs: Preferences,
    session: Option<Arc<ArchiveSession>>,
    last: Option<(Option<ProgressDto>, ResultDto)>,
    installing_ffmpeg: bool,
    close_when_done: bool,
    allow_close: bool,
    /// Keep-awake requests go to one long-lived thread, because Windows ties them to the calling thread.
    power: mpsc::Sender<bool>,
    /// A Space URL from the command line, and whether to record it right away; handed to the page once.
    launch: Option<LaunchArgs>,
}

#[derive(Serialize, Clone, Default)]
struct LaunchArgs {
    url: Option<String>,
    start: bool,
}

struct AppState(Mutex<Inner>);

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ProgressDto {
    phase: &'static str,
    title: String,
    downloaded_chunks: usize,
    known_chunks: usize,
    downloaded_bytes: u64,
    audio_seconds: f64,
    elapsed_seconds: f64,
    live: bool,
    pending_gaps: usize,
    repaired_chunks: usize,
}

impl From<ArchiveProgress> for ProgressDto {
    fn from(progress: ArchiveProgress) -> Self {
        ProgressDto {
            phase: progress.phase,
            title: progress.title,
            downloaded_chunks: progress.downloaded_chunks,
            known_chunks: progress.known_chunks,
            downloaded_bytes: progress.downloaded_bytes,
            audio_seconds: progress.audio_seconds,
            elapsed_seconds: progress.elapsed.as_secs_f64(),
            live: progress.live,
            pending_gaps: progress.pending_gaps,
            repaired_chunks: progress.repaired_chunks,
        }
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ResultDto {
    success: bool,
    output: Option<String>,
    error: Option<String>,
    recovery: Option<String>,
    /// The user asked to close after saving, but saving failed, so the window stayed open.
    close_cancelled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    recording: bool,
    progress: Option<ProgressDto>,
    result: Option<ResultDto>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct PrefsDto {
    output_dir: String,
    audio_format: String,
    firefox: bool,
    dark: bool,
}

impl From<&Preferences> for PrefsDto {
    fn from(prefs: &Preferences) -> Self {
        PrefsDto {
            output_dir: prefs.output_dir.clone(),
            audio_format: prefs.audio_format.clone(),
            firefox: prefs.browser.is_some(),
            dark: prefs.dark,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Environment {
    version: &'static str,
    prefs: PrefsDto,
    ffmpeg: bool,
    ytdlp: bool,
    firefox: bool,
    installing_ffmpeg: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RecentDto {
    path: String,
    name: String,
    size: u64,
    age_seconds: u64,
}

#[derive(Serialize, Clone)]
struct FfmpegResult {
    ok: bool,
    message: String,
}

#[derive(Serialize, Clone)]
struct CloseRequest {
    /// "recording", "saving" or "ffmpeg".
    kind: &'static str,
}

fn on_path(executable: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|directory| directory.join(executable).is_file()))
}

fn ytdlp_found(command: &[String]) -> bool {
    command[0] != "yt-dlp" || on_path("yt-dlp.exe")
}

fn set_window_theme(window: &WebviewWindow, dark: bool) {
    let _ = window.set_theme(Some(if dark { tauri::Theme::Dark } else { tauri::Theme::Light }));
}

fn keep_awake(enabled: bool) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
        let flags = if enabled { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
        // SAFETY: SetThreadExecutionState only records a power request for this thread.
        unsafe { SetThreadExecutionState(flags) };
    }
    #[cfg(not(windows))]
    let _ = enabled;
}

fn power_thread() -> mpsc::Sender<bool> {
    let (sender, receiver) = mpsc::channel::<bool>();
    std::thread::spawn(move || {
        for awake in receiver {
            keep_awake(awake);
        }
        keep_awake(false);
    });
    sender
}

/// Only audio files inside the current recording folder may be renamed or deleted from the page.
fn recording_in_folder(path: &str, folder: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(path);
    let extension = path.extension().and_then(|value| value.to_str()).unwrap_or("").to_ascii_lowercase();
    if !AUDIO_EXTENSIONS.contains(&extension.as_str()) {
        return Err("音声ファイルではありません。".into());
    }
    let parent = path.parent().and_then(|parent| parent.canonicalize().ok());
    let folder = Path::new(folder).canonicalize().ok();
    if parent.is_none() || parent != folder || !path.is_file() {
        return Err("保存先フォルダの録音ではないため操作できません。".into());
    }
    Ok(path)
}

#[tauri::command]
fn environment(state: State<AppState>) -> Environment {
    let inner = state.0.lock().unwrap();
    let (ytdlp, _) = ytdlp_command(None, None);
    Environment {
        version: env!("CARGO_PKG_VERSION"),
        prefs: PrefsDto::from(&inner.prefs),
        ffmpeg: find_ffmpeg().is_some(),
        ytdlp: ytdlp_found(&ytdlp),
        firefox: find_firefox().is_some(),
        installing_ffmpeg: inner.installing_ffmpeg,
    }
}

#[tauri::command]
fn launch_args(state: State<AppState>) -> LaunchArgs {
    state.0.lock().unwrap().launch.take().unwrap_or_default()
}

#[tauri::command]
fn check_url(url: String) -> Result<String, String> {
    normalize_space_url(&url).map(|(_, space_id)| space_id)
}

#[tauri::command]
fn save_prefs(window: WebviewWindow, state: State<AppState>, prefs: PrefsDto) -> Result<(), String> {
    let mut inner = state.0.lock().unwrap();
    if inner.session.is_some() && prefs.output_dir != inner.prefs.output_dir {
        return Err("録音中は保存先を変更できません。".into());
    }
    if prefs.output_dir.trim().is_empty() {
        return Err("保存先を選んでください。".into());
    }
    inner.prefs = Preferences {
        output_dir: prefs.output_dir,
        audio_format: if FORMATS.contains(&prefs.audio_format.as_str()) { prefs.audio_format } else { "source".into() },
        browser: prefs.firefox.then(|| "firefox".to_string()),
        dark: prefs.dark,
    };
    set_window_theme(&window, inner.prefs.dark);
    prefs::save(&inner.prefs_path, &inner.prefs).map_err(|error| format!("設定を保存できませんでした: {error}"))
}

#[tauri::command]
async fn pick_output_dir(window: WebviewWindow, state: State<'_, AppState>) -> Result<Option<String>, String> {
    let current = state.0.lock().unwrap().prefs.output_dir.clone();
    let picked = rfd::FileDialog::new().set_title("録音の保存先").set_directory(&current).set_parent(&window).pick_folder();
    Ok(picked.map(|folder| folder.display().to_string()))
}

#[tauri::command]
fn start_recording(app: AppHandle, state: State<AppState>, url: String) -> Result<(), String> {
    let mut inner = state.0.lock().unwrap();
    if inner.session.is_some() || inner.installing_ffmpeg {
        return Err("処理中です。終わるまでお待ちください。".into());
    }
    let (url, space_id) = normalize_space_url(&url)?;
    if inner.prefs.browser.is_some() && find_firefox().is_none() {
        return Err("Firefoxが見つかりません。インストールするか、ログイン設定を「ログインなし」にしてください。".into());
    }
    let ffmpeg = find_ffmpeg().ok_or("音声の保存にはFFmpegが必要です。上の案内から導入してください。")?;
    let (ytdlp, _) = ytdlp_command(None, None);
    if !ytdlp_found(&ytdlp) {
        return Err("yt-dlp が見つかりません。アプリと同じフォルダに yt-dlp.exe を置いてください。".into());
    }
    let output = std::path::absolute(&inner.prefs.output_dir).unwrap_or_else(|_| PathBuf::from(&inner.prefs.output_dir));
    std::fs::create_dir_all(&output)
        .and_then(|_| tempfile_check(&output))
        .map_err(|error| format!("保存先に書き込めません。別のフォルダを選んでください: {error}"))?;

    let log_app = app.clone();
    let done_app = app.clone();
    let session = ArchiveSession::new(
        SessionConfig {
            url: url.clone(),
            space_id,
            output_dir: output.clone(),
            audio_format: inner.prefs.audio_format.clone(),
            browser: inner.prefs.browser.clone(),
            ffmpeg_dir: ffmpeg,
            http: Arc::new(UreqHttp::new()),
            extractor: Arc::new(YtDlp { command: ytdlp }),
            timing: Timing::default(),
        },
        move |line| {
            let _ = log_app.emit("log", line.to_string());
        },
        move |outcome| finish(&done_app, outcome),
    );
    let _ = app.emit("log", format!("録音開始: {url}"));
    let _ = app.emit("log", format!("保存先: {}", output.display()));
    let _ = inner.power.send(true);
    inner.close_when_done = false;
    inner.last = None;
    session.start();
    inner.session = Some(session);
    Ok(())
}

fn tempfile_check(folder: &Path) -> std::io::Result<()> {
    let probe = folder.join(format!(".write-test-{}", std::process::id()));
    std::fs::write(&probe, b"")?;
    std::fs::remove_file(probe)
}

/// Runs on the recording thread once the session has ended, successfully or not.
fn finish(app: &AppHandle, outcome: Outcome) {
    let state = app.state::<AppState>();
    let mut inner = state.0.lock().unwrap();
    let _ = inner.power.send(false);
    let session = inner.session.take();
    let progress = session.as_ref().map(|session| ProgressDto::from(session.progress()));
    let recovery = if outcome.success { None } else { session.as_ref().and_then(|session| session.recovery_dir()) };
    let closing = std::mem::take(&mut inner.close_when_done);
    let result = ResultDto {
        success: outcome.success,
        output: outcome.output.map(|path| path.display().to_string()),
        error: outcome.error,
        recovery: recovery.map(|path| path.display().to_string()),
        close_cancelled: closing && !outcome.success,
    };
    inner.last = Some((progress, result.clone()));
    let close_now = closing && outcome.success;
    if close_now {
        inner.allow_close = true;
    }
    drop(inner);
    let _ = app.emit("done", result);
    if close_now {
        app.exit(0);
    }
}

#[tauri::command]
fn stop_recording(app: AppHandle, state: State<AppState>) {
    let session = state.0.lock().unwrap().session.clone();
    if let Some(session) = session {
        if !matches!(session.progress().phase, "stopping" | "saving") {
            let _ = app.emit("log", "録音を停止します。取得済み分の保存へ進みます…");
            session.stop();
        }
    }
}

#[tauri::command]
fn snapshot(state: State<AppState>) -> Snapshot {
    let inner = state.0.lock().unwrap();
    match (&inner.session, &inner.last) {
        (Some(session), _) => Snapshot { recording: true, progress: Some(session.progress().into()), result: None },
        (None, Some((progress, result))) => Snapshot { recording: false, progress: progress.clone(), result: Some(result.clone()) },
        (None, None) => Snapshot { recording: false, progress: None, result: None },
    }
}

/// The user confirmed closing during a recording: stop, save, then close if saving works.
#[tauri::command]
fn close_after_saving(app: AppHandle, state: State<AppState>) {
    let session = {
        let mut inner = state.0.lock().unwrap();
        inner.close_when_done = true;
        inner.session.clone()
    };
    match session {
        Some(session) => {
            if !matches!(session.progress().phase, "stopping" | "saving") {
                let _ = app.emit("log", "録音を停止し、保存が終わったらアプリを閉じます…");
                session.stop();
            }
        }
        None => app.exit(0),
    }
}

#[tauri::command]
fn force_close(app: AppHandle, state: State<AppState>) {
    state.0.lock().unwrap().allow_close = true;
    app.exit(0);
}

#[tauri::command]
fn list_recent(state: State<AppState>) -> Vec<RecentDto> {
    let folder = PathBuf::from(&state.0.lock().unwrap().prefs.output_dir);
    let now = SystemTime::now();
    let mut files: Vec<(SystemTime, RecentDto)> = std::fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let extension = path.extension()?.to_str()?.to_ascii_lowercase();
            if !AUDIO_EXTENSIONS.contains(&extension.as_str()) {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            let modified = metadata.modified().ok()?;
            let dto = RecentDto {
                path: path.display().to_string(),
                name: path.file_name()?.to_string_lossy().into_owned(),
                size: metadata.len(),
                age_seconds: now.duration_since(modified).map(|age| age.as_secs()).unwrap_or(0),
            };
            Some((modified, dto))
        })
        .collect();
    files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    files.into_iter().take(8).map(|(_, dto)| dto).collect()
}

#[tauri::command]
fn delete_recording(state: State<AppState>, path: String) -> Result<(), String> {
    let folder = state.0.lock().unwrap().prefs.output_dir.clone();
    let path = recording_in_folder(&path, &folder)?;
    // The recycle bin keeps a mistaken delete recoverable.
    trash::delete(&path).map_err(|error| format!("ごみ箱へ移動できませんでした: {error}"))
}

/// The new path for a recording, keeping its extension and making the name safe for Windows.
fn rename_target(path: &Path, new_name: &str) -> Result<PathBuf, String> {
    let extension = path.extension().and_then(|value| value.to_str()).unwrap_or("m4a").to_string();
    let typed = new_name.trim();
    // People often retype the extension; keep the file's real one either way.
    let stem = typed.strip_suffix(&format!(".{extension}")).unwrap_or(typed);
    if stem.trim().is_empty() {
        return Err("新しい名前を入力してください。".into());
    }
    Ok(path.with_file_name(format!("{}.{extension}", safe_title(stem))))
}

#[tauri::command]
fn rename_recording(state: State<AppState>, path: String, new_name: String) -> Result<String, String> {
    let folder = state.0.lock().unwrap().prefs.output_dir.clone();
    let path = recording_in_folder(&path, &folder)?;
    let target = rename_target(&path, &new_name)?;
    if target == path {
        return Ok(path.display().to_string());
    }
    if target.exists() {
        return Err("同じ名前のファイルがすでにあります。".into());
    }
    std::fs::rename(&path, &target).map_err(|error| format!("名前を変更できませんでした: {error}"))?;
    Ok(target.display().to_string())
}

/// Opens a recording or a folder with Windows' default app; nothing else may be launched from the page.
#[tauri::command]
fn open_path(path: String) -> Result<(), String> {
    let path = PathBuf::from(path);
    let extension = path.extension().and_then(|value| value.to_str()).unwrap_or("").to_ascii_lowercase();
    let allowed = path.is_dir() || (path.is_file() && AUDIO_EXTENSIONS.contains(&extension.as_str()));
    if !allowed {
        return Err("このファイルは開けません。".into());
    }
    open::that(&path).map_err(|error| format!("開けませんでした: {error}"))
}

#[tauri::command]
fn reveal_path(path: String) -> Result<(), String> {
    let path = PathBuf::from(path);
    if !path.exists() {
        return Err("ファイルが見つかりません。移動または削除された可能性があります。".into());
    }
    let mut command = Command::new("explorer");
    command.arg(format!("/select,{}", path.display()));
    command.spawn().map(|_| ()).map_err(|error| format!("エクスプローラーを開けませんでした: {error}"))
}

#[tauri::command]
fn open_output_dir(state: State<AppState>) -> Result<(), String> {
    let folder = PathBuf::from(&state.0.lock().unwrap().prefs.output_dir);
    std::fs::create_dir_all(&folder).map_err(|error| format!("保存先を作れませんでした: {error}"))?;
    open::that(&folder).map_err(|error| format!("保存先を開けませんでした: {error}"))
}

#[tauri::command]
fn open_link(kind: String) -> Result<(), String> {
    let url = match kind.as_str() {
        "help" => HELP_URL,
        "firefox" => FIREFOX_URL,
        _ => return Err("不明なリンクです。".into()),
    };
    open::that(url).map_err(|error| format!("ブラウザを開けませんでした: {error}"))
}

#[tauri::command]
fn read_clipboard() -> Result<String, String> {
    arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text()).map_err(|_| "クリップボードにテキストがありません。".into())
}

#[tauri::command]
fn copy_text(text: String) -> Result<(), String> {
    arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(text)).map_err(|error| error.to_string())
}

#[tauri::command]
fn install_ffmpeg(app: AppHandle, state: State<AppState>) -> Result<(), String> {
    {
        let mut inner = state.0.lock().unwrap();
        if inner.session.is_some() || inner.installing_ffmpeg {
            return Err("処理中です。終わるまでお待ちください。".into());
        }
        if !on_path("winget.exe") {
            return Err("wingetが見つかりません。Microsoft Storeの「アプリ インストーラー」を更新するか、FFmpegを手動で導入してください。".into());
        }
        inner.installing_ffmpeg = true;
    }
    let _ = app.emit("log", "FFmpegをインストールしています…");
    std::thread::spawn(move || {
        let mut command = Command::new("winget");
        command.args(["install", "--id", "Gyan.FFmpeg", "--exact", "--accept-package-agreements", "--accept-source-agreements"]);
        hide_console(&mut command);
        let result = match command.output() {
            Ok(output) if output.status.success() && find_ffmpeg().is_some() => FfmpegResult { ok: true, message: "FFmpegを導入しました。録音できます。".into() },
            Ok(output) if output.status.success() => FfmpegResult { ok: true, message: "FFmpegを導入しました。認識されない場合はアプリを起動し直してください。".into() },
            Ok(output) => {
                // winget reports most failures on stdout.
                let text = format!("{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
                let detail = text.lines().rev().map(str::trim).find(|line| !line.is_empty()).map(str::to_string);
                FfmpegResult { ok: false, message: detail.unwrap_or_else(|| format!("winget終了コード: {:?}", output.status.code())) }
            }
            Err(error) => FfmpegResult { ok: false, message: error.to_string() },
        };
        app.state::<AppState>().0.lock().unwrap().installing_ffmpeg = false;
        let line = if result.ok { "FFmpegのインストールが完了しました。".to_string() } else { format!("エラー: FFmpegをインストールできませんでした: {}", result.message) };
        let _ = app.emit("log", line);
        let _ = app.emit("ffmpeg-installed", result);
    });
    Ok(())
}

fn main() {
    let prefs_path = prefs::preferences_path();
    let prefs = prefs::load(&prefs_path, &prefs::default_output_dir());
    let dark = prefs.dark;
    // x-space-recorder-app [<Space URL>] [--start]
    let args: Vec<String> = std::env::args().skip(1).collect();
    let launch = LaunchArgs {
        url: args.iter().find(|arg| !arg.starts_with("--")).cloned(),
        start: args.iter().any(|arg| arg == "--start"),
    };
    tauri::Builder::default()
        .manage(AppState(Mutex::new(Inner {
            prefs_path,
            prefs,
            session: None,
            last: None,
            installing_ffmpeg: false,
            close_when_done: false,
            allow_close: false,
            power: power_thread(),
            launch: Some(launch),
        })))
        .setup(move |app| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_title(&format!("X Space Recorder {}", env!("CARGO_PKG_VERSION")));
                set_window_theme(&window, dark);
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            let WindowEvent::CloseRequested { api, .. } = event else { return };
            let state = window.state::<AppState>();
            let inner = state.0.lock().unwrap();
            if inner.allow_close {
                return;
            }
            let kind = match &inner.session {
                Some(session) if session.progress().phase == "saving" => Some("saving"),
                Some(_) => Some("recording"),
                None if inner.installing_ffmpeg => Some("ffmpeg"),
                None => None,
            };
            if let Some(kind) = kind {
                // The page asks first; closing mid-recording would lose the audio.
                api.prevent_close();
                if !inner.close_when_done {
                    let _ = window.emit("close-requested", CloseRequest { kind });
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            launch_args,
            environment,
            check_url,
            save_prefs,
            pick_output_dir,
            start_recording,
            stop_recording,
            snapshot,
            close_after_saving,
            force_close,
            list_recent,
            delete_recording,
            rename_recording,
            open_path,
            reveal_path,
            open_output_dir,
            open_link,
            read_clipboard,
            copy_text,
            install_ffmpeg,
        ])
        .run(tauri::generate_context!())
        .expect("X Space Recorder could not start");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_audio_files_directly_in_the_recording_folder_can_be_changed() {
        let folder = std::env::temp_dir().join(format!("xsr-app-test-{}", std::process::id()));
        let nested = folder.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        for file in [folder.join("Space.m4a"), folder.join("notes.txt"), nested.join("Inner.m4a")] {
            std::fs::write(file, b"x").unwrap();
        }
        let folder_text = folder.display().to_string();
        assert!(recording_in_folder(&folder.join("Space.m4a").display().to_string(), &folder_text).is_ok());
        assert!(recording_in_folder(&folder.join("notes.txt").display().to_string(), &folder_text).is_err());
        assert!(recording_in_folder(&nested.join("Inner.m4a").display().to_string(), &folder_text).is_err());
        assert!(recording_in_folder(&folder.join("missing.m4a").display().to_string(), &folder_text).is_err());
        // A path that climbs out of the folder must not pass for one inside it.
        let escaped = nested.join("..").join("..").join("Space.m4a").display().to_string();
        assert!(recording_in_folder(&escaped, &folder_text).is_err());
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn rename_keeps_the_extension_and_cleans_the_name() {
        let path = Path::new("C:\\rec\\old.m4a");
        assert_eq!(rename_target(path, "新しい名前").unwrap(), Path::new("C:\\rec\\新しい名前.m4a"));
        assert_eq!(rename_target(path, "typed.m4a").unwrap(), Path::new("C:\\rec\\typed.m4a"));
        assert_eq!(rename_target(path, "a/b:c").unwrap(), Path::new("C:\\rec\\a_b_c.m4a"));
        assert!(rename_target(path, "   ").is_err());
    }
}
