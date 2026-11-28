//! Backfill and continuously archive X Space HLS audio chunks, repairing gaps until the Space ends.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use regex::Regex;
use url::Url;

use crate::net::{hide_console, ExtractError, Extractor, Http, HttpError, SpaceInfo};
use crate::space::{safe_title, unique_output_path};
use crate::sync::Flag;

#[derive(Debug, Clone, PartialEq)]
pub enum ArchiveError {
    /// A normal stop by the user; not a failure.
    Cancelled(String),
    /// The output folder cannot be written, so retrying cannot help.
    Storage(String),
    Failed(String),
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArchiveError::Cancelled(message) | ArchiveError::Storage(message) | ArchiveError::Failed(message) => {
                f.write_str(message)
            }
        }
    }
}

impl From<HttpError> for ArchiveError {
    fn from(error: HttpError) -> Self {
        ArchiveError::Failed(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq)]
enum SegmentError {
    Storage(String),
    Fetch(HttpError),
}

/// Intervals and timeouts; tests shorten them.
#[derive(Debug, Clone)]
pub struct Timing {
    pub history_repair_interval: Duration,
    pub live_poll_interval: Duration,
    pub live_status_check_after: Duration,
    /// How often the history is checked while nothing is missing.
    pub history_idle_interval: Duration,
    pub final_repair_attempts: usize,
    pub final_repair_retry: Duration,
    pub segment_timeout: Duration,
    pub playlist_timeout: Duration,
    pub space_info_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            history_repair_interval: Duration::from_secs(5),
            live_poll_interval: Duration::from_millis(1500),
            live_status_check_after: Duration::from_secs(30),
            history_idle_interval: Duration::from_secs(30),
            final_repair_attempts: 4,
            final_repair_retry: Duration::from_secs(5),
            segment_timeout: Duration::from_secs(10),
            playlist_timeout: Duration::from_secs(10),
            space_info_timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveProgress {
    pub phase: &'static str,
    pub title: String,
    pub downloaded_chunks: usize,
    pub known_chunks: usize,
    pub downloaded_bytes: u64,
    pub audio_seconds: f64,
    pub elapsed: Duration,
    /// Whether the Space was live when recording started, rather than a finished replay.
    pub live: bool,
    /// Chunks known to be missing that the repair is still trying to fetch.
    pub pending_gaps: usize,
    /// Missing chunks the repairs have brought back so far.
    pub repaired_chunks: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    /// True for a saved file and for a normal cancellation.
    pub success: bool,
    pub output: Option<PathBuf>,
    pub error: Option<String>,
}

pub struct SessionConfig {
    pub url: String,
    pub space_id: String,
    pub output_dir: PathBuf,
    /// One of source, m4a, mp3, wav or opus.
    pub audio_format: String,
    pub browser: Option<String>,
    pub ffmpeg_dir: PathBuf,
    pub http: Arc<dyn Http>,
    pub extractor: Arc<dyn Extractor>,
    pub timing: Timing,
}

#[derive(Default)]
struct State {
    claimed: HashSet<i64>,
    known: BTreeMap<i64, String>,
    downloaded: usize,
    saved_sizes: HashMap<i64, u64>,
    durations: HashMap<i64, f64>,
    phase: &'static str,
    title: String,
    finished_at: Option<Instant>,
    temp_dir: Option<PathBuf>,
    live_url: Option<String>,
    history_replay_url: Option<String>,
    status_replay_url: Option<String>,
    status_live_url: Option<String>,
    ended_without_replay: bool,
    last_status_result: Option<String>,
    last_repair_pending: BTreeSet<i64>,
    repaired_total: usize,
    worker_error: Option<String>,
}

type LogFn = Box<dyn Fn(&str) + Send + Sync>;
type DoneFn = Box<dyn FnOnce(Outcome) + Send>;

pub struct ArchiveSession {
    config: SessionConfig,
    stop_flag: Flag,
    manual_stop: Flag,
    cancel: Flag,
    state: Mutex<State>,
    repair_requested: AtomicBool,
    started_at: Instant,
    on_log: LogFn,
    on_done: Mutex<Option<DoneFn>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

fn segment_sequence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"_(\d+)_[a-z]+\.aac(?:\?|$)").unwrap())
}

fn public_history_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(/Transcoding/v1/hls/[^/]+)/transcode/([^/]+/[^/]+)/[^/]+/(audio-space/[^/]+)$").unwrap()
    })
}

fn join_url(base: &str, reference: &str) -> String {
    Url::parse(base).and_then(|base| base.join(reference)).map(String::from).unwrap_or_else(|_| reference.to_string())
}

fn set_query(url: &mut Url, pairs: &[(String, String)]) {
    if pairs.is_empty() {
        url.set_query(None);
    } else {
        url.query_pairs_mut().clear().extend_pairs(pairs);
    }
    url.set_fragment(None);
}

fn is_media_line(line: &str) -> bool {
    !line.is_empty() && !line.starts_with('#') && !line.contains(".m3u8")
}

/// Chunk numbers and absolute URLs listed in a playlist.
pub fn parse_playlist(playlist_url: &str, body: &str) -> Vec<(i64, String)> {
    let mut media_sequence = 0;
    let mut entries = Vec::new();
    let mut fallback_index = 0;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            media_sequence = value.trim().parse().unwrap_or(0);
        } else if is_media_line(line) {
            let sequence = segment_sequence_re()
                .captures(line)
                .and_then(|captures| captures[1].parse().ok())
                .unwrap_or(media_sequence + fallback_index);
            entries.push((sequence, join_url(playlist_url, line)));
            fallback_index += 1;
        }
    }
    entries
}

fn parse_durations(body: &str) -> Vec<f64> {
    let mut durations = Vec::new();
    let mut duration = 0.0;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if let Some(value) = line.strip_prefix("#EXTINF:") {
            duration = value.split(',').next().unwrap_or("").trim().parse::<f64>().unwrap_or(0.0);
            if !duration.is_finite() || duration < 0.0 {
                duration = 0.0;
            }
        } else if is_media_line(line) {
            durations.push(duration);
            duration = 0.0;
        }
    }
    durations
}

impl ArchiveSession {
    pub fn new(
        config: SessionConfig,
        on_log: impl Fn(&str) + Send + Sync + 'static,
        on_done: impl FnOnce(Outcome) + Send + 'static,
    ) -> Arc<Self> {
        Arc::new(ArchiveSession {
            config,
            stop_flag: Flag::new(),
            manual_stop: Flag::new(),
            cancel: Flag::new(),
            state: Mutex::new(State {
                phase: "preparing",
                title: "Space情報を確認しています".to_string(),
                ..State::default()
            }),
            repair_requested: AtomicBool::new(false),
            started_at: Instant::now(),
            on_log: Box::new(on_log),
            on_done: Mutex::new(Some(Box::new(on_done))),
            thread: Mutex::new(None),
        })
    }

    pub fn start(self: &Arc<Self>) {
        let session = Arc::clone(self);
        *self.thread.lock().unwrap() = Some(thread::spawn(move || session.run()));
    }

    /// Stops fetching and saves what has arrived, skipping the final repair.
    pub fn stop(&self) {
        self.manual_stop.set();
        self.cancel.set();
        self.stop_flag.set();
        self.set_phase("stopping");
    }

    pub fn is_running(&self) -> bool {
        self.thread.lock().unwrap().as_ref().is_some_and(|handle| !handle.is_finished())
    }

    pub fn join(&self) {
        if let Some(handle) = self.thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    pub fn progress(&self) -> ArchiveProgress {
        let state = self.state.lock().unwrap();
        ArchiveProgress {
            phase: state.phase,
            title: state.title.clone(),
            downloaded_chunks: state.saved_sizes.len(),
            known_chunks: state.known.len(),
            downloaded_bytes: state.saved_sizes.values().sum(),
            audio_seconds: state.saved_sizes.keys().map(|number| state.durations.get(number).copied().unwrap_or(0.0)).sum(),
            elapsed: state.finished_at.unwrap_or_else(Instant::now) - self.started_at,
            live: state.live_url.is_some(),
            pending_gaps: state.last_repair_pending.len(),
            repaired_chunks: state.repaired_total,
        }
    }

    /// The temporary folder, while it still holds audio chunks worth recovering.
    pub fn recovery_dir(&self) -> Option<PathBuf> {
        let temp_dir = self.state.lock().unwrap().temp_dir.clone()?;
        let has_chunks = fs::read_dir(&temp_dir)
            .ok()?
            .flatten()
            .any(|entry| chunk_number(&entry.path()).is_some());
        has_chunks.then_some(temp_dir)
    }

    fn set_phase(&self, phase: &'static str) {
        let mut state = self.state.lock().unwrap();
        if self.manual_stop.is_set() && !matches!(phase, "stopping" | "saving" | "done" | "error" | "cancelled") {
            return;
        }
        state.phase = phase;
    }

    fn cancel_requested(&self) -> bool {
        self.cancel.is_set() || self.manual_stop.is_set()
    }

    fn storage_failed(&self, message: String) {
        self.state.lock().unwrap().worker_error = Some(message);
        self.cancel.set();
        self.stop_flag.set();
    }

    fn log(&self, message: &str) {
        (self.on_log)(message.trim_end());
    }

    fn read_text(&self, url: &str) -> Result<String, HttpError> {
        let data = self.config.http.get(url, self.config.timing.playlist_timeout)?;
        Ok(String::from_utf8_lossy(&data).into_owned())
    }

    fn extract_info(&self) -> Result<SpaceInfo, ArchiveError> {
        let cancelled = || self.cancel_requested();
        self.config
            .extractor
            .extract(&self.config.url, self.config.browser.as_deref(), true, &cancelled, self.config.timing.space_info_timeout)
            .map_err(|error| match error {
                ExtractError::Cancelled => ArchiveError::Cancelled("録音停止によりSpace情報の確認を中断しました".to_string()),
                ExtractError::TimedOut => ArchiveError::Failed("Space情報の確認が30秒以内に完了しませんでした".to_string()),
                ExtractError::Failed(detail) => ArchiveError::Failed(format!("Space情報を取得できませんでした: {detail}")),
            })
    }

    /// Refreshes Space metadata without assuming that a stalled playlist means the Space ended.
    fn check_space_status(&self) -> Result<&'static str, ArchiveError> {
        let info = self.extract_info()?;
        let replay_url = info.url.clone();
        let mut state = self.state.lock().unwrap();
        let (result, message): (String, Option<String>) = match info.live_status.as_str() {
            "is_live" => {
                state.status_live_url = replay_url;
                ("live".to_string(), Some("状態確認: Spaceは進行中です。ライブ取得を再試行します。".to_string()))
            }
            "was_live" | "post_live" => {
                state.ended_without_replay = replay_url.is_none();
                let message = if replay_url.is_some() {
                    "状態確認: Space終了・公開リプレイあり。最終補完を開始します。"
                } else {
                    "状態確認: Space終了・公開リプレイなし。読める履歴で最終補完してから保存します。"
                };
                let result = if replay_url.is_some() { "ended_with_replay" } else { "ended_without_replay" };
                state.status_replay_url = replay_url;
                (result.to_string(), Some(message.to_string()))
            }
            other => {
                let shown = if other.is_empty() { "状態不明" } else { other };
                (
                    format!("other:{}", if other.is_empty() { "unknown" } else { other }),
                    Some(format!("状態確認: Spaceは終了していません（{shown}）。")),
                )
            }
        };
        // Ended states are always reported once; repeated "still live" checks stay quiet.
        let ended = result.starts_with("ended");
        let repeated = state.last_status_result.as_deref() == Some(result.as_str());
        state.last_status_result = Some(result.clone());
        drop(state);
        if let Some(message) = message.filter(|_| ended || !repeated) {
            self.log(&message);
        }
        if ended {
            self.stop_flag.set();
            return Ok("ended");
        }
        Ok(if result == "live" { "live" } else { "other" })
    }

    /// Finds the history playlist for a live Space from its live playlist URL.
    pub fn derive_live_replay_url(&self, dynamic_url: &str) -> Result<String, ArchiveError> {
        self.derive_history(dynamic_url).map(|(url, _body)| url)
    }

    /// The history playlist URL, with its body when finding it already meant reading it.
    fn derive_history(&self, dynamic_url: &str) -> Result<(String, Option<String>), ArchiveError> {
        let not_found = || ArchiveError::Failed("ライブ履歴プレイリストを特定できませんでした".to_string());
        let parts = Url::parse(dynamic_url).map_err(|_| not_found())?;
        if !parts.path().ends_with("/dynamic_playlist.m3u8") {
            return Err(not_found());
        }
        let directory = parts.path().rsplit_once('/').map(|(directory, _)| directory.to_string()).unwrap_or_default();
        let query: Vec<(String, String)> =
            parts.query_pairs().filter(|(key, _)| key != "type").map(|(key, value)| (key.into_owned(), value.into_owned())).collect();
        let mut master_url = parts.clone();
        master_url.set_path(&format!("{directory}/master_playlist.m3u8"));
        set_query(&mut master_url, &query);
        let master = self.read_text(master_url.as_str())?;
        let entry = master
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#') && line.contains(".m3u8"))
            .ok_or_else(|| ArchiveError::Failed("ライブ履歴のマスタープレイリストが空です".to_string()))?;
        let target = master_url.join(entry).map_err(|_| not_found())?;
        let mut history_query = query.clone();
        history_query.push(("type".to_string(), "replay".to_string()));
        let name = target.path().rsplit('/').next().unwrap_or_default().to_string();
        let mut nearby = parts.clone();
        nearby.set_path(&format!("{directory}/{name}"));
        set_query(&mut nearby, &history_query);
        let mut candidates = vec![nearby];
        if let Some(public) = public_history_path_re().captures(target.path()) {
            // The replay store holds every chunk, unlike the live store, and serves them next to this playlist.
            let mut public_url = target.clone();
            public_url.set_path(&format!("{}/non_transcode/{}/{}", &public[1], &public[2], &public[3]));
            set_query(&mut public_url, &history_query);
            candidates.insert(0, public_url);
        }
        for candidate in candidates {
            match self.read_text(candidate.as_str()) {
                Ok(body) => return Ok((candidate.to_string(), Some(body))),
                Err(HttpError::Status(404)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        let mut fallback = target;
        set_query(&mut fallback, &history_query);
        Ok((fallback.to_string(), None))
    }

    fn temp_dir(&self) -> PathBuf {
        self.state.lock().unwrap().temp_dir.clone().expect("temporary folder is created before chunks are saved")
    }

    fn segment_path(&self, sequence: i64) -> PathBuf {
        self.temp_dir().join(format!("{sequence:09}.aac"))
    }

    fn remember_playlist(&self, playlist_url: &str, body: &str) -> Vec<(i64, String)> {
        let live_url = self.state.lock().unwrap().live_url.clone();
        // A transcode playlist cannot serve its own chunks, so fall back to the live store.
        let uses_live_store = live_url.is_some()
            && Url::parse(playlist_url).map(|url| url.path().contains("/transcode/")).unwrap_or(false);
        let base_url = if uses_live_store { live_url.unwrap() } else { playlist_url.to_string() };
        let segments = parse_playlist(&base_url, body);
        let durations = parse_durations(body);
        let mut state = self.state.lock().unwrap();
        for ((sequence, url), seconds) in segments.iter().zip(durations) {
            state.known.insert(*sequence, url.clone());
            state.durations.insert(*sequence, seconds);
        }
        segments
    }

    fn missing_known_segments(&self) -> Vec<(i64, String)> {
        let (known, claimed) = {
            let state = self.state.lock().unwrap();
            if state.temp_dir.is_none() {
                return Vec::new();
            }
            (state.known.clone(), state.claimed.clone())
        };
        let missing: Vec<(i64, String)> = known
            .into_iter()
            .filter(|(sequence, _)| !claimed.contains(sequence) && !self.segment_path(*sequence).is_file())
            .collect();
        let mut state = self.state.lock().unwrap();
        for (sequence, _) in &missing {
            state.saved_sizes.remove(sequence);
        }
        missing
    }

    /// Downloads chunks in parallel and returns how many failed for reasons other than storage.
    fn download_batch(&self, segments: &[(i64, String)], workers: usize, attempts: usize) -> Result<usize, ArchiveError> {
        let next = AtomicUsize::new(0);
        let failures = AtomicUsize::new(0);
        let storage_error: Mutex<Option<String>> = Mutex::new(None);
        thread::scope(|scope| {
            for _ in 0..workers.min(segments.len()) {
                scope.spawn(|| loop {
                    if self.cancel_requested() {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::SeqCst);
                    let Some((sequence, url)) = segments.get(index) else { break };
                    match self.download_segment(*sequence, url, attempts) {
                        Ok(_) => {}
                        Err(SegmentError::Storage(message)) => {
                            self.storage_failed(message.clone());
                            *storage_error.lock().unwrap() = Some(message);
                            break;
                        }
                        Err(SegmentError::Fetch(_)) => {
                            failures.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                });
            }
        });
        match storage_error.into_inner().unwrap() {
            Some(message) => Err(ArchiveError::Storage(message)),
            None => Ok(failures.into_inner()),
        }
    }

    fn download_segment(&self, sequence: i64, url: &str, attempts: usize) -> Result<bool, SegmentError> {
        if self.cancel_requested() {
            return Ok(false);
        }
        let target = self.segment_path(sequence);
        {
            let mut state = self.state.lock().unwrap();
            if target.is_file() || state.claimed.contains(&sequence) {
                return Ok(false);
            }
            state.claimed.insert(sequence);
        }
        let result = self.fetch_segment(sequence, url, attempts, &target);
        self.state.lock().unwrap().claimed.remove(&sequence);
        result
    }

    fn fetch_segment(&self, sequence: i64, url: &str, attempts: usize, target: &Path) -> Result<bool, SegmentError> {
        for attempt in 0..attempts {
            if self.cancel_requested() {
                return Ok(false);
            }
            let fetched = self.config.http.get(url, self.config.timing.segment_timeout).and_then(|data| {
                if data.is_empty() {
                    Err(HttpError::Other("empty segment".to_string()))
                } else {
                    Ok(data)
                }
            });
            match fetched {
                Ok(data) => {
                    let temporary = target.with_extension("tmp");
                    fs::write(&temporary, &data).and_then(|_| fs::rename(&temporary, target)).map_err(|error| {
                        SegmentError::Storage(format!(
                            "音声データを保存先に書き込めません。空き容量とアクセス権を確認してください: {error}"
                        ))
                    })?;
                    let count = {
                        let mut state = self.state.lock().unwrap();
                        state.downloaded += 1;
                        state.saved_sizes.insert(sequence, data.len() as u64);
                        state.downloaded
                    };
                    if count % 100 == 0 {
                        self.log(&format!("音声チャンク取得済み: {count}"));
                    }
                    return Ok(true);
                }
                Err(error) => {
                    if self.cancel_requested() {
                        return Ok(false);
                    }
                    // Some listed chunks never exist; the history repair retries them without backing off here.
                    if attempt + 1 == attempts || error == HttpError::Status(404) {
                        return Err(SegmentError::Fetch(error));
                    }
                    self.cancel.wait_timeout(Duration::from_secs(1u64 << attempt.min(3)));
                }
            }
        }
        Ok(false)
    }

    fn download_history(&self, playlist_url: &str, body: Option<String>, continuing_live: bool) -> Result<(), ArchiveError> {
        let body = match body {
            Some(body) => body,
            None => self.read_text(playlist_url)?,
        };
        if self.cancel_requested() {
            return Ok(());
        }
        let segments = self.remember_playlist(playlist_url, &body);
        if segments.is_empty() {
            return Err(ArchiveError::Failed("過去音声チャンクが見つかりませんでした".to_string()));
        }
        let duration: f64 = {
            let state = self.state.lock().unwrap();
            segments.iter().map(|(sequence, _)| state.durations.get(sequence).copied().unwrap_or(0.0)).sum()
        };
        self.log(&format!("過去音声を取得: {}チャンク（約{:.1}分）", segments.len(), duration / 60.0));
        let failures = self.download_batch(&segments, 8, 5)?;
        if self.cancel_requested() {
            return Ok(());
        }
        if failures > 0 {
            self.log(&format!("過去音声の再試行対象: {failures}チャンク"));
            for (sequence, url) in &segments {
                if self.cancel_requested() {
                    return Ok(());
                }
                if self.segment_path(*sequence).is_file() {
                    continue;
                }
                // A permanently unavailable chunk must not discard the audio already saved.
                if let Err(SegmentError::Storage(message)) = self.download_segment(*sequence, url, 5) {
                    return Err(ArchiveError::Storage(message));
                }
            }
        }
        if continuing_live && self.stop_flag.is_set() {
            self.log("過去音声の取り込みが完了しました。Space終了処理へ進みます。");
        } else if continuing_live {
            self.log("過去音声の取り込みが完了しました。ライブ音声を継続取得中です。");
        } else {
            self.log("公開リプレイの取り込みが完了しました。");
        }
        Ok(())
    }

    fn repair_history_once(&self, playlist_url: &str, body: Option<String>, final_repair: bool) -> Result<usize, ArchiveError> {
        if self.cancel_requested() {
            return Ok(0);
        }
        let body = match body {
            Some(body) => body,
            None => self.read_text(playlist_url)?,
        };
        if self.cancel_requested() {
            return Ok(0);
        }
        let (previous_known, previous_latest) = {
            let state = self.state.lock().unwrap();
            let known: BTreeSet<i64> = state.known.keys().copied().collect();
            let latest = known.iter().next_back().copied().unwrap_or(-1);
            (known, latest)
        };
        let segments = self.remember_playlist(playlist_url, &body);
        if segments.is_empty() {
            return Err(ArchiveError::Failed("補完用の履歴プレイリストが空です".to_string()));
        }
        // X marks the history as ended even during a live Space, so only the live playlist can signal the end.
        let missing = self.missing_known_segments();
        if missing.is_empty() {
            self.state.lock().unwrap().last_repair_pending.clear();
            return Ok(0);
        }
        let stage = if final_repair { "最終補完" } else { "自動補完" };
        // New chunks at the live edge are normal arrivals, not recording gaps.
        let reported: BTreeSet<i64> = missing
            .iter()
            .map(|(sequence, _)| *sequence)
            .filter(|sequence| final_repair || previous_known.contains(sequence) || *sequence < previous_latest)
            .collect();
        let previous_pending = self.state.lock().unwrap().last_repair_pending.clone();
        if !reported.is_empty() && reported != previous_pending {
            self.log(&format!("欠落を検知: {}チャンクを{stage}します…", reported.len()));
        }
        self.download_batch(&missing, 8, 5)?;
        let remaining: BTreeSet<i64> = self.missing_known_segments().into_iter().map(|(sequence, _)| sequence).collect();
        let repaired = missing.len().saturating_sub(remaining.len());
        let reported_remaining: BTreeSet<i64> = reported.intersection(&remaining).copied().collect();
        let reported_repaired = reported.len() - reported_remaining.len();
        if reported_repaired > 0 {
            self.log(&format!("{stage}完了: {reported_repaired}チャンクを回収しました"));
        }
        if !reported_remaining.is_empty() && reported_remaining != previous_pending {
            if final_repair {
                self.log(&format!("最終補完で未取得: {}チャンク", reported_remaining.len()));
            } else {
                self.log(&format!(
                    "自動補完待ち: {}チャンク。配信中は履歴を再確認して再試行します",
                    reported_remaining.len()
                ));
            }
        }
        let mut state = self.state.lock().unwrap();
        state.last_repair_pending = reported_remaining;
        state.repaired_total += reported_repaired;
        Ok(repaired)
    }

    fn final_repair(&self, stream_url: &str) {
        // The replay can lag right after a Space ends, and this is the last chance to fill gaps.
        self.state.lock().unwrap().last_repair_pending.clear();
        let attempts = self.config.timing.final_repair_attempts;
        for attempt in 0..attempts {
            let mut failure: Option<ArchiveError> = None;
            match self.final_repair_once(stream_url) {
                Ok(()) => {
                    if self.missing_known_segments().is_empty() {
                        return;
                    }
                }
                Err(ArchiveError::Storage(message)) => {
                    self.log(&format!("最終補完を中断しました: {message}"));
                    return;
                }
                Err(error) => {
                    if attempt == 0 {
                        self.log(&format!("最終補完の再試行待ち: {error}"));
                    }
                    failure = Some(error);
                }
            }
            if attempt + 1 == attempts {
                if let Some(error) = failure {
                    self.log(&format!("最終補完用の履歴を確認できませんでした: {error}"));
                }
                return;
            }
            if self.cancel.wait_timeout(self.config.timing.final_repair_retry) {
                return;
            }
        }
    }

    fn final_repair_once(&self, stream_url: &str) -> Result<(), ArchiveError> {
        let (status_replay, live_url) = {
            let state = self.state.lock().unwrap();
            (state.status_replay_url.clone(), state.live_url.clone())
        };
        let mut body = None;
        if status_replay.is_none() {
            match self.derive_history(live_url.as_deref().unwrap_or(stream_url)) {
                Ok((url, history)) => {
                    self.state.lock().unwrap().history_replay_url = Some(url);
                    body = history;
                }
                // The live master can vanish once a Space ends; an older snapshot may still help.
                Err(error) => {
                    if self.state.lock().unwrap().history_replay_url.is_none() {
                        return Err(error);
                    }
                }
            }
        }
        let playlist_url = {
            let state = self.state.lock().unwrap();
            state.status_replay_url.clone().or_else(|| state.history_replay_url.clone()).unwrap_or_default()
        };
        self.repair_history_once(&playlist_url, body, true).map(|_| ())
    }

    /// Asks the history repair to check now instead of at its next scheduled time.
    fn request_repair(&self) {
        self.repair_requested.store(true, Ordering::SeqCst);
    }

    fn poll_history_repairs(&self, dynamic_url: String) {
        let timing = &self.config.timing;
        let slice = timing.history_repair_interval.min(Duration::from_millis(250));
        let mut consecutive_errors = 0;
        let mut next_check = Instant::now() + timing.history_repair_interval;
        // The history grows with the Space and is read whole, so check it often only while something is missing.
        while !self.stop_flag.wait_timeout(slice) {
            let requested = self.repair_requested.swap(false, Ordering::SeqCst);
            if !requested && Instant::now() < next_check {
                continue;
            }
            let attempt = (|| -> Result<(), ArchiveError> {
                // Each history playlist is a frozen snapshot, and newer ones get a new name.
                let live_url = self.state.lock().unwrap().live_url.clone().unwrap_or_else(|| dynamic_url.clone());
                let (url, body) = self.derive_history(&live_url)?;
                self.state.lock().unwrap().history_replay_url = Some(url.clone());
                self.repair_history_once(&url, body, false).map(|_| ())
            })();
            let gaps_pending = attempt.is_err() || !self.state.lock().unwrap().last_repair_pending.is_empty();
            next_check = Instant::now()
                + if gaps_pending { timing.history_repair_interval } else { timing.history_idle_interval };
            match attempt {
                Ok(()) => consecutive_errors = 0,
                Err(error) => {
                    if self.state.lock().unwrap().worker_error.is_some() {
                        return;
                    }
                    consecutive_errors += 1;
                    if consecutive_errors == 1 || consecutive_errors == 5 {
                        self.log(&format!("履歴の自動補完待ち: {error}"));
                    }
                }
            }
        }
    }

    fn poll_live(&self, mut dynamic_url: String) {
        let timing = self.config.timing.clone();
        let mut consecutive_errors = 0;
        let mut latest_sequence: Option<i64> = None;
        let mut last_progress_at = Instant::now();
        let mut last_status_check_at: Option<Instant> = None;
        let mut status_check_errors = 0;
        while !self.stop_flag.is_set() {
            let polled = (|| -> Result<bool, ArchiveError> {
                let body = self.read_text(&dynamic_url)?;
                let segments = self.remember_playlist(&dynamic_url, &body);
                // History repair retries slow or missing chunks; keep the live poll responsive.
                let failures = self.download_batch(&segments, 4, 1)?;
                let oldest = segments.iter().map(|(sequence, _)| *sequence).min();
                // Chunks that left the live window unseen, or failed here, can only come back through the history.
                let skipped = matches!((latest_sequence, oldest), (Some(latest), Some(oldest)) if oldest > latest + 1);
                if failures > 0 || skipped || consecutive_errors > 0 {
                    self.request_repair();
                }
                if let Some(current) = segments.iter().map(|(sequence, _)| *sequence).max() {
                    if latest_sequence.is_none_or(|latest| current > latest) {
                        latest_sequence = Some(current);
                        last_progress_at = Instant::now();
                        status_check_errors = 0;
                        self.state.lock().unwrap().last_status_result = None;
                    }
                }
                Ok(body.contains("#EXT-X-ENDLIST"))
            })();
            match polled {
                Ok(true) if !self.stop_flag.is_set() => {
                    self.log("Spaceの終了を検知しました。最終補完を開始します。");
                    self.stop_flag.set();
                    break;
                }
                Ok(_) => consecutive_errors = 0,
                Err(error) => {
                    if self.state.lock().unwrap().worker_error.is_some() {
                        return;
                    }
                    consecutive_errors += 1;
                    if consecutive_errors == 1 || consecutive_errors == 5 {
                        self.log(&format!("ライブ更新待ち: {error}"));
                    }
                }
            }
            let now = Instant::now();
            let check_due = last_status_check_at.is_none_or(|at| now - at >= timing.live_status_check_after);
            if !self.stop_flag.is_set() && now - last_progress_at >= timing.live_status_check_after && check_due {
                last_status_check_at = Some(now);
                match self.check_space_status() {
                    Ok(status) => {
                        status_check_errors = 0;
                        let refreshed = self.state.lock().unwrap().status_live_url.clone();
                        if status == "live" {
                            if let Some(url) = refreshed {
                                dynamic_url = url.clone();
                                self.state.lock().unwrap().live_url = Some(url);
                            }
                        }
                    }
                    Err(error) => {
                        status_check_errors += 1;
                        if status_check_errors == 1 || status_check_errors == 5 {
                            self.log(&format!("Space状態の再確認待ち: {error}"));
                        }
                    }
                }
            }
            self.stop_flag.wait_timeout(timing.live_poll_interval);
        }
        if !self.cancel_requested() {
            if let Ok(body) = self.read_text(&dynamic_url) {
                let segments = self.remember_playlist(&dynamic_url, &body);
                let _ = self.download_batch(&segments, 4, 1);
            }
        }
    }

    fn finalize(&self, title: &str) -> Result<PathBuf, ArchiveError> {
        let temp_dir = self.temp_dir();
        let mut numbers: Vec<i64> = fs::read_dir(&temp_dir)
            .map_err(|error| ArchiveError::Failed(error.to_string()))?
            .flatten()
            .filter_map(|entry| chunk_number(&entry.path()))
            .collect();
        numbers.sort_unstable();
        if numbers.is_empty() {
            return Err(ArchiveError::Failed("保存できる音声チャンクがありません".to_string()));
        }
        let known: BTreeSet<i64> = self.state.lock().unwrap().known.keys().copied().collect();
        let saved: BTreeSet<i64> = numbers.iter().copied().collect();
        let unresolved = known.difference(&saved).count();
        if unresolved > 0 {
            if self.manual_stop.is_set() {
                self.log(&format!("注意: 手動停止のため{unresolved}個の未取得チャンクを省略し、取得済み分だけを保存します"));
            } else {
                self.log(&format!(
                    "警告: 履歴上で確認できた{unresolved}個の音声チャンクを補完できませんでした。欠落部分は無音を追加せず、前後をつないで保存します"
                ));
            }
        }
        if let (Some(first), Some(last)) = (known.first(), known.last()) {
            let source_gaps = (last - first + 1) as usize - known.len();
            if source_gaps > 0 {
                self.log(&format!("警告: {source_gaps}個のチャンク番号を取得・確認できませんでした。その部分の音声は抜けています"));
            }
        }

        let combined_aac = temp_dir.join("combined.aac");
        {
            let mut combined = io::BufWriter::new(
                fs::File::create(&combined_aac).map_err(|error| ArchiveError::Failed(error.to_string()))?,
            );
            for number in &numbers {
                let mut source = fs::File::open(temp_dir.join(format!("{number:09}.aac")))
                    .map_err(|error| ArchiveError::Failed(error.to_string()))?;
                io::copy(&mut source, &mut combined).map_err(|error| ArchiveError::Failed(error.to_string()))?;
            }
            io::Write::flush(&mut combined).map_err(|error| ArchiveError::Failed(error.to_string()))?;
        }
        let extension = match self.config.audio_format.as_str() {
            "source" | "m4a" => "m4a",
            other => other,
        };
        let converted = temp_dir.join(format!("encoded.{extension}"));
        let codec_args: &[&str] = match extension {
            "mp3" => &["-vn", "-c:a", "libmp3lame", "-q:a", "2"],
            "wav" => &["-vn", "-c:a", "pcm_s16le"],
            "opus" => &["-vn", "-c:a", "libopus"],
            _ => &["-vn", "-c:a", "copy"],
        };
        self.log(&format!("{}チャンクを音声ファイルへ結合しています…", numbers.len()));
        let ffmpeg = self.config.ffmpeg_dir.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
        let mut command = Command::new(ffmpeg);
        command
            .args(["-y", "-loglevel", "error", "-f", "aac", "-i"])
            .arg(&combined_aac)
            .args(codec_args)
            .arg(&converted);
        hide_console(&mut command);
        let result = command
            .output()
            .map_err(|error| ArchiveError::Failed(format!("音声ファイルの結合に失敗しました: {error}")))?;
        let converted_size = fs::metadata(&converted).map(|metadata| metadata.len()).unwrap_or(0);
        if !result.status.success() || converted_size == 0 {
            return Err(ArchiveError::Failed(format!(
                "音声ファイルの結合に失敗しました: {}",
                String::from_utf8_lossy(&result.stderr).trim()
            )));
        }
        // Reserve a unique name across simultaneous app instances before publishing the file.
        let output = loop {
            let candidate = unique_output_path(&self.config.output_dir, &safe_title(title), extension);
            match fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
                Ok(_) => break candidate,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(ArchiveError::Failed(error.to_string())),
            }
        };
        if let Err(error) = fs::rename(&converted, &output) {
            let _ = fs::remove_file(&output);
            return Err(ArchiveError::Failed(error.to_string()));
        }
        if fs::remove_dir_all(&temp_dir).is_err() {
            self.log("注意: 音声の保存は完了しましたが、一時データを削除できませんでした。");
        }
        Ok(output)
    }

    fn run(self: Arc<Self>) {
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        let result = self.run_archive(&mut workers);
        self.cancel.set();
        self.stop_flag.set();
        for worker in workers {
            let _ = worker.join();
        }
        let outcome = match result {
            Ok(output) => {
                self.log(&format!("保存完了: {}", output.display()));
                self.set_phase("done");
                Outcome { success: true, output: Some(output), error: None }
            }
            Err(ArchiveError::Cancelled(message)) => {
                self.log(&message);
                self.set_phase("cancelled");
                Outcome { success: true, output: None, error: None }
            }
            Err(error) => {
                self.log(&format!("エラー: {error}"));
                self.set_phase("error");
                Outcome { success: false, output: None, error: Some(error.to_string()) }
            }
        };
        let temp_dir = self.state.lock().unwrap().temp_dir.clone();
        if !outcome.success && self.recovery_dir().is_some() {
            self.log(&format!("取得済みの音声チャンクは残しています: {}", temp_dir.unwrap().display()));
        } else if outcome.output.is_none() {
            if let Some(temp_dir) = temp_dir {
                let _ = fs::remove_dir_all(temp_dir);
            }
        }
        self.state.lock().unwrap().finished_at = Some(Instant::now());
        // Release the lock first: the callback may call back into this session.
        let on_done = self.on_done.lock().unwrap().take();
        if let Some(on_done) = on_done {
            on_done(outcome);
        }
    }

    fn run_archive(self: &Arc<Self>, workers: &mut Vec<JoinHandle<()>>) -> Result<PathBuf, ArchiveError> {
        fs::create_dir_all(&self.config.output_dir).map_err(|error| ArchiveError::Storage(error.to_string()))?;
        let info = self.extract_info()?;
        if self.cancel_requested() {
            return Err(ArchiveError::Cancelled("録音を中止しました".to_string()));
        }
        let title = info.title.clone();
        self.state.lock().unwrap().title = title.clone();
        let temp_dir = tempfile::Builder::new()
            .prefix(&format!(".recording-{}-", self.config.space_id))
            .tempdir_in(&self.config.output_dir)
            .map_err(|error| ArchiveError::Storage(error.to_string()))?
            .keep();
        self.state.lock().unwrap().temp_dir = Some(temp_dir);
        self.log(&format!("Space: {title}"));

        match info.live_status.as_str() {
            "is_live" => {
                let stream_url = info.url.clone().ok_or_else(|| {
                    ArchiveError::Failed("進行中Spaceの音声URLを取得できませんでした。ログイン設定を確認してください".to_string())
                })?;
                self.state.lock().unwrap().live_url = Some(stream_url.clone());
                self.set_phase("history");
                self.log("ライブ開始前まで遡り、現在音声を並行取得します。");
                let poller = Arc::clone(self);
                let live_url = stream_url.clone();
                workers.push(thread::spawn(move || poller.poll_live(live_url)));
                let history = (|| -> Result<(), ArchiveError> {
                    let (url, body) = self.derive_history(&stream_url)?;
                    self.state.lock().unwrap().history_replay_url = Some(url.clone());
                    self.download_history(&url, body, true)
                })();
                match history {
                    Err(ArchiveError::Storage(message)) => return Err(ArchiveError::Storage(message)),
                    Err(error) if !self.cancel_requested() => {
                        self.log(&format!("過去音声の取得待ち: {error}。ライブ取得を続け、履歴を再試行します。"));
                    }
                    _ => {}
                }
                if !self.stop_flag.is_set() {
                    self.set_phase("live");
                    let repairer = Arc::clone(self);
                    let live_url = stream_url.clone();
                    workers.push(thread::spawn(move || repairer.poll_history_repairs(live_url)));
                }
                self.stop_flag.wait();
                for worker in workers.drain(..) {
                    let _ = worker.join();
                }
                if let Some(message) = self.state.lock().unwrap().worker_error.clone() {
                    return Err(ArchiveError::Storage(message));
                }
                let (has_history, ended_without_replay) = {
                    let state = self.state.lock().unwrap();
                    (state.history_replay_url.is_some(), state.ended_without_replay)
                };
                if self.manual_stop.is_set() {
                    self.log("録音を強制停止しました。最終補完を省略して保存します。");
                // A Space without a public replay can still have its history readable for a while.
                } else if has_history || !ended_without_replay {
                    self.set_phase("final_repair");
                    self.final_repair(&stream_url);
                }
            }
            "was_live" | "post_live" => {
                let replay_url = info.url.clone().ok_or_else(|| {
                    ArchiveError::Failed(
                        "終了済みSpaceですが、公開リプレイがありません。ホストが録音を残していないか、リプレイが削除されています"
                            .to_string(),
                    )
                })?;
                self.log("終了済みSpaceの公開リプレイを取得します。");
                self.set_phase("history");
                self.download_history(&replay_url, None, false)?;
            }
            other => {
                let shown = if other.is_empty() { "不明" } else { other };
                return Err(ArchiveError::Failed(format!("現在のSpace状態は取得対象外です: {shown}")));
            }
        }

        if self.manual_stop.is_set() && self.recovery_dir().is_none() {
            return Err(ArchiveError::Cancelled("録音を中止しました。保存できる音声はまだありません".to_string()));
        }
        self.set_phase("saving");
        self.finalize(&title)
    }
}

fn chunk_number(path: &Path) -> Option<i64> {
    if path.extension()? != "aac" {
        return None;
    }
    let stem = path.file_stem()?.to_str()?;
    if stem.is_empty() || !stem.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    type Handler = dyn Fn(&str) -> Result<Vec<u8>, HttpError> + Send + Sync;

    struct MockHttp {
        handler: Box<Handler>,
        calls: Mutex<Vec<String>>,
    }

    impl Http for MockHttp {
        fn get(&self, url: &str, _timeout: Duration) -> Result<Vec<u8>, HttpError> {
            self.calls.lock().unwrap().push(url.to_string());
            (self.handler)(url)
        }
    }

    struct MockExtractor(Result<SpaceInfo, ExtractError>);

    impl Extractor for MockExtractor {
        fn extract(&self, _: &str, _: Option<&str>, _: bool, _: &dyn Fn() -> bool, _: Duration) -> Result<SpaceInfo, ExtractError> {
            self.0.clone()
        }
    }

    struct Harness {
        session: Arc<ArchiveSession>,
        http: Arc<MockHttp>,
        logs: Arc<Mutex<Vec<String>>>,
        outcome: Arc<Mutex<Option<Outcome>>>,
    }

    fn fast_timing() -> Timing {
        Timing {
            history_repair_interval: Duration::from_millis(10),
            live_poll_interval: Duration::from_millis(10),
            final_repair_retry: Duration::ZERO,
            ..Timing::default()
        }
    }

    fn harness(
        output_dir: &Path,
        info: Result<SpaceInfo, ExtractError>,
        handler: impl Fn(&str) -> Result<Vec<u8>, HttpError> + Send + Sync + 'static,
    ) -> Harness {
        let http = Arc::new(MockHttp { handler: Box::new(handler), calls: Mutex::new(Vec::new()) });
        let logs = Arc::new(Mutex::new(Vec::new()));
        let outcome = Arc::new(Mutex::new(None));
        let log_sink = Arc::clone(&logs);
        let done_sink = Arc::clone(&outcome);
        let session = ArchiveSession::new(
            SessionConfig {
                url: "https://x.com/i/spaces/abcdefghijklmn".into(),
                space_id: "abcdefghijklmn".into(),
                output_dir: output_dir.to_path_buf(),
                audio_format: "source".into(),
                browser: None,
                ffmpeg_dir: output_dir.join("no-ffmpeg-here"),
                http: http.clone(),
                extractor: Arc::new(MockExtractor(info)),
                timing: fast_timing(),
            },
            move |line| log_sink.lock().unwrap().push(line.to_string()),
            move |result| *done_sink.lock().unwrap() = Some(result),
        );
        Harness { session, http, logs, outcome }
    }

    fn with_temp_dir(harness: &Harness, directory: &Path) {
        harness.session.state.lock().unwrap().temp_dir = Some(directory.to_path_buf());
    }

    fn logged(harness: &Harness, text: &str) -> bool {
        harness.logs.lock().unwrap().iter().any(|line| line.contains(text))
    }

    fn ok(body: &str) -> Result<Vec<u8>, HttpError> {
        Ok(body.as_bytes().to_vec())
    }

    #[test]
    fn parse_playlist_reads_numbers_from_any_suffix_and_falls_back_to_media_sequence() {
        let body = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:42\n#EXTINF:3.0,\nchunk_100_7_a.aac\n#EXTINF:3.0,\nchunk_100_8_b.aac?type=live\n#EXTINF:3.0,\nsegment.aac\n";
        assert_eq!(
            parse_playlist("https://cdn.example/audio/playlist.m3u8", body),
            vec![
                (7, "https://cdn.example/audio/chunk_100_7_a.aac".to_string()),
                (8, "https://cdn.example/audio/chunk_100_8_b.aac?type=live".to_string()),
                (44, "https://cdn.example/audio/segment.aac".to_string()),
            ]
        );
    }

    #[test]
    fn derive_history_url_keeps_query_and_audio_directory_for_old_layout() {
        let directory = tempfile::tempdir().unwrap();
        let h = harness(directory.path(), Err(ExtractError::Cancelled), |url| {
            if url.contains("master_playlist") { ok("#EXTM3U\nplaylist_123.m3u8\n") } else { ok("#EXTM3U\n") }
        });
        let url = h
            .session
            .derive_live_replay_url("https://cdn.example/audio/dynamic_playlist.m3u8?type=live&token=abc%2B123")
            .unwrap();
        assert_eq!(url, "https://cdn.example/audio/playlist_123.m3u8?token=abc%2B123&type=replay");
        assert_eq!(h.http.calls.lock().unwrap()[0], "https://cdn.example/audio/master_playlist.m3u8?token=abc%2B123");
    }

    #[test]
    fn derive_history_url_prefers_complete_replay_store() {
        let directory = tempfile::tempdir().unwrap();
        let h = harness(directory.path(), Err(ExtractError::Cancelled), |url| {
            if url.contains("master_playlist") {
                ok("#EXTM3U\n/b/Transcoding/v1/hls/tok/transcode/pdxa/replays/jwt/audio-space/playlist_123.m3u8\n")
            } else {
                ok("#EXTM3U\n")
            }
        });
        let url = h
            .session
            .derive_live_replay_url("https://cdn.example/Transcoding/v1/hls/tok/non_transcode/atla/live/audio-space/dynamic_playlist.m3u8?type=live")
            .unwrap();
        assert_eq!(url, "https://cdn.example/Transcoding/v1/hls/tok/non_transcode/pdxa/replays/audio-space/playlist_123.m3u8?type=replay");
    }

    #[test]
    fn derive_history_url_falls_back_to_master_entry_but_not_on_temporary_errors() {
        let directory = tempfile::tempdir().unwrap();
        let master = "#EXTM3U\n/b/Transcoding/v1/hls/abc/playlist_123.m3u8\n";
        let missing = harness(directory.path(), Err(ExtractError::Cancelled), move |url| {
            if url.contains("master_playlist") { ok(master) } else { Err(HttpError::Status(404)) }
        });
        assert_eq!(
            missing.session.derive_live_replay_url("https://cdn.example/x/audio-space/dynamic_playlist.m3u8?type=live").unwrap(),
            "https://cdn.example/b/Transcoding/v1/hls/abc/playlist_123.m3u8?type=replay"
        );
        let unavailable = harness(directory.path(), Err(ExtractError::Cancelled), move |url| {
            if url.contains("master_playlist") { ok(master) } else { Err(HttpError::Status(503)) }
        });
        assert!(unavailable.session.derive_live_replay_url("https://cdn.example/x/audio-space/dynamic_playlist.m3u8?type=live").is_err());
    }

    #[test]
    fn transcode_chunks_come_from_live_store_but_replay_chunks_stay_with_their_playlist() {
        let directory = tempfile::tempdir().unwrap();
        let h = harness(directory.path(), Err(ExtractError::Cancelled), |_| ok(""));
        h.session.state.lock().unwrap().live_url = Some("https://cdn.example/x/audio-space/dynamic_playlist.m3u8?type=live".into());
        let body = "#EXTM3U\n#EXTINF:3.0,\nchunk_100_5_b.aac\n";
        assert_eq!(
            h.session.remember_playlist("https://cdn.example/b/Transcoding/transcode/playlist.m3u8?type=replay", body),
            vec![(5, "https://cdn.example/x/audio-space/chunk_100_5_b.aac".to_string())]
        );
        assert_eq!(
            h.session.remember_playlist("https://replay.example/y/playlist.m3u8?type=replay", body),
            vec![(5, "https://replay.example/y/chunk_100_5_b.aac".to_string())]
        );
    }

    #[test]
    fn progress_counts_duration_and_redownload_without_duplicates() {
        let directory = tempfile::tempdir().unwrap();
        let h = harness(directory.path(), Err(ExtractError::Cancelled), |_| ok("audio"));
        with_temp_dir(&h, directory.path());
        h.session.remember_playlist("https://cdn.example/history.m3u8", "#EXTM3U\n#EXTINF:2.5,title\nfirst.aac\n#EXTINF:1.25,\nsecond.aac\n");
        h.session.download_segment(0, "first", 5).unwrap();
        h.session.download_segment(1, "second", 5).unwrap();
        fs::remove_file(h.session.segment_path(0)).unwrap();
        h.session.missing_known_segments();
        h.session.download_segment(0, "first", 5).unwrap();
        let progress = h.session.progress();
        assert_eq!((progress.downloaded_chunks, progress.downloaded_bytes), (2, 10));
        assert!((progress.audio_seconds - 3.75).abs() < 1e-9);
    }

    #[test]
    fn missing_chunk_is_not_retried_with_backoff() {
        let directory = tempfile::tempdir().unwrap();
        let h = harness(directory.path(), Err(ExtractError::Cancelled), |_| Err(HttpError::Status(404)));
        with_temp_dir(&h, directory.path());
        assert!(h.session.download_segment(1, "https://cdn.example/1.aac", 5).is_err());
        assert_eq!(h.http.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn history_endlist_does_not_end_live_recording() {
        let directory = tempfile::tempdir().unwrap();
        let h = harness(directory.path(), Err(ExtractError::Cancelled), |url| {
            if url.ends_with(".m3u8") { ok("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:70\n#EXTINF:3.0,\n70.aac\n#EXT-X-ENDLIST\n") } else { ok("audio") }
        });
        with_temp_dir(&h, directory.path());
        h.session.download_history("https://cdn.example/replay.m3u8", None, true).unwrap();
        h.session.repair_history_once("https://cdn.example/replay.m3u8", None, false).unwrap();
        assert!(!h.session.stop_flag.is_set());
        assert!(logged(&h, "ライブ音声を継続取得中"));
    }

    fn history_server(directory: &Path) -> Harness {
        let h = harness(directory, Err(ExtractError::Cancelled), |url| {
            if url.contains("master_playlist") {
                ok("#EXTM3U\nplaylist_1.m3u8\n")
            } else if url.contains("type=replay") {
                ok("#EXTM3U\n#EXTINF:3.0,\nchunk_1_0_b.aac\n")
            } else {
                ok("audio")
            }
        });
        with_temp_dir(&h, directory);
        h
    }

    fn reads_of(h: &Harness, part: &str) -> usize {
        h.http.calls.lock().unwrap().iter().filter(|url| url.contains(part)).count()
    }

    #[test]
    fn history_is_read_once_per_check_and_rarely_while_nothing_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        let mut h = history_server(directory.path());
        Arc::get_mut(&mut h.session).unwrap().config.timing.history_idle_interval = Duration::from_secs(3600);
        let session = Arc::clone(&h.session);
        let repairer = thread::spawn(move || session.poll_history_repairs("https://cdn.example/a/dynamic_playlist.m3u8".into()));
        thread::sleep(Duration::from_millis(300));
        // The first check fetched the missing chunk; the next one finds nothing missing and backs off.
        let after_quiet_period = reads_of(&h, "type=replay");
        assert!(h.session.segment_path(0).is_file());
        assert!(after_quiet_period <= 2, "{after_quiet_period}");
        assert_eq!(reads_of(&h, "type=replay"), reads_of(&h, "master_playlist"));
        h.session.request_repair();
        thread::sleep(Duration::from_millis(100));
        assert_eq!(reads_of(&h, "type=replay"), after_quiet_period + 1);
        h.session.stop_flag.set();
        repairer.join().unwrap();
    }

    #[test]
    fn live_poll_asks_for_repair_when_chunks_slip_past_unseen() {
        let directory = tempfile::tempdir().unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        let h = harness(directory.path(), Err(ExtractError::Cancelled), move |url| {
            if !url.ends_with(".m3u8") {
                return ok("audio");
            }
            // After the first read the live window jumps ahead, as after the PC wakes up.
            match counter.fetch_add(1, Ordering::SeqCst) {
                0 => ok("#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:3.0,\nc_1_1_b.aac\n#EXTINF:3.0,\nc_1_2_b.aac\n"),
                _ => ok("#EXT-X-MEDIA-SEQUENCE:9\n#EXTINF:3.0,\nc_1_9_b.aac\n#EXT-X-ENDLIST\n"),
            }
        });
        with_temp_dir(&h, directory.path());
        h.session.poll_live("https://cdn.example/a/dynamic_playlist.m3u8".into());
        assert!(h.session.repair_requested.load(Ordering::SeqCst));
    }

    #[test]
    fn steady_live_poll_does_not_ask_for_repair() {
        let directory = tempfile::tempdir().unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        let h = harness(directory.path(), Err(ExtractError::Cancelled), move |url| {
            if !url.ends_with(".m3u8") {
                return ok("audio");
            }
            match counter.fetch_add(1, Ordering::SeqCst) {
                0 => ok("#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:3.0,\nc_1_1_b.aac\n#EXTINF:3.0,\nc_1_2_b.aac\n"),
                _ => ok("#EXT-X-MEDIA-SEQUENCE:2\n#EXTINF:3.0,\nc_1_2_b.aac\n#EXTINF:3.0,\nc_1_3_b.aac\n#EXT-X-ENDLIST\n"),
            }
        });
        with_temp_dir(&h, directory.path());
        h.session.poll_live("https://cdn.example/a/dynamic_playlist.m3u8".into());
        assert!(!h.session.repair_requested.load(Ordering::SeqCst));
    }

    #[test]
    fn final_repair_retries_until_missing_chunks_arrive() {
        let directory = tempfile::tempdir().unwrap();
        let playlist_reads = Arc::new(AtomicUsize::new(0));
        let reads = Arc::clone(&playlist_reads);
        let h = harness(directory.path(), Err(ExtractError::Cancelled), move |url| {
            if url.contains("master_playlist") {
                return Err(HttpError::Status(404));
            }
            if url.ends_with("history") {
                // The first snapshot is unreadable, as right after a Space ends.
                return if reads.fetch_add(1, Ordering::SeqCst) == 0 { Err(HttpError::Status(503)) } else { ok("#EXTINF:3.0,\nchunk_1_1_b.aac\n") };
            }
            ok("audio")
        });
        with_temp_dir(&h, directory.path());
        h.session.state.lock().unwrap().history_replay_url = Some("https://cdn.example/a/history".into());
        h.session.final_repair("https://cdn.example/a/dynamic_playlist.m3u8");
        assert!(h.session.segment_path(1).is_file());
        assert!(logged(&h, "最終補完の再試行待ち"));
        assert!(logged(&h, "最終補完完了: 1チャンクを回収しました"));
    }

    #[test]
    fn final_repair_gives_up_after_its_attempts() {
        let directory = tempfile::tempdir().unwrap();
        let h = harness(directory.path(), Err(ExtractError::Cancelled), |_| Err(HttpError::Status(503)));
        with_temp_dir(&h, directory.path());
        h.session.final_repair("https://cdn.example/a/dynamic_playlist.m3u8");
        // Each attempt asks for the newest master playlist once and gets no further.
        assert_eq!(h.http.calls.lock().unwrap().len(), Timing::default().final_repair_attempts);
        assert!(logged(&h, "最終補完用の履歴を確認できませんでした"));
    }

    #[test]
    fn manual_stop_ends_final_repair_retries() {
        let directory = tempfile::tempdir().unwrap();
        let stopped = Arc::new(AtomicBool::new(false));
        let session_slot: Arc<Mutex<Option<Arc<ArchiveSession>>>> = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&session_slot);
        let flag = Arc::clone(&stopped);
        let h = harness(directory.path(), Err(ExtractError::Cancelled), move |_| {
            if !flag.swap(true, Ordering::SeqCst) {
                if let Some(session) = slot.lock().unwrap().as_ref() {
                    session.stop();
                }
            }
            Err(HttpError::Status(503))
        });
        *session_slot.lock().unwrap() = Some(Arc::clone(&h.session));
        with_temp_dir(&h, directory.path());
        h.session.final_repair("https://cdn.example/a/dynamic_playlist.m3u8");
        assert_eq!(h.http.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn failure_without_audio_leaves_no_temporary_folder() {
        for status in ["was_live", "is_upcoming"] {
            let directory = tempfile::tempdir().unwrap();
            let info = SpaceInfo { title: "t".into(), live_status: status.into(), url: None };
            let h = harness(directory.path(), Ok(info), |_| ok(""));
            h.session.start();
            h.session.join();
            assert!(!h.outcome.lock().unwrap().as_ref().unwrap().success);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0, "{status}");
        }
    }

    #[test]
    fn failure_with_audio_keeps_chunks_for_recovery() {
        let directory = tempfile::tempdir().unwrap();
        let info = SpaceInfo { title: "t".into(), live_status: "was_live".into(), url: Some("https://cdn.example/r/playlist.m3u8".into()) };
        let h = harness(directory.path(), Ok(info), |url| {
            if url.ends_with(".m3u8") { ok("#EXTINF:3.0,\nchunk_1_0_b.aac\n") } else { ok("audio") }
        });
        h.session.start();
        h.session.join();
        // FFmpeg is missing on purpose, so joining fails after the chunk arrived.
        let outcome = h.outcome.lock().unwrap().clone().unwrap();
        assert!(!outcome.success);
        let recovery = h.session.recovery_dir().expect("chunks stay for recovery");
        assert!(recovery.join("000000000.aac").is_file());
        assert!(logged(&h, "取得済みの音声チャンクは残しています"));
    }

    #[test]
    fn stop_before_audio_is_a_normal_cancellation() {
        let directory = tempfile::tempdir().unwrap();
        let h = harness(directory.path(), Err(ExtractError::Cancelled), |_| ok(""));
        h.session.stop();
        h.session.start();
        h.session.join();
        assert_eq!(h.outcome.lock().unwrap().clone().unwrap(), Outcome { success: true, output: None, error: None });
        assert_eq!(h.session.progress().phase, "cancelled");
    }
}
