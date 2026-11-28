//! Records a real live Space and audits the result. Not part of the app.
//!
//! Usage: verify_live <url> <output dir> <mode> <yt-dlp> <plugin dir>
//!   mode: end   record until the Space ends (4 hour cap)
//!         gap   after 30 s live, delete three chunks and fail every request for 75 s; stop 240 s into live
//!         final record until the end, but fail history requests while live and delete three chunks,
//!               so only the final repair can bring them back
//!         steady, steadyN  record 180 s (or N s) of live audio and report the traffic it took

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use xsr::archive::{ArchiveSession, SessionConfig, Timing};
use xsr::net::{Http, HttpError, UreqHttp, YtDlp};
use xsr::space::{find_ffmpeg, normalize_space_url};

/// Stands in for PC sleep or a network outage: every request fails until `blocked_until`.
struct Blockable {
    inner: UreqHttp,
    blocked_until: AtomicU64,
    block_history: AtomicBool,
    /// Requests and bytes per kind: master, history, live, chunk.
    traffic: std::sync::Mutex<std::collections::BTreeMap<&'static str, (u64, u64)>>,
}

fn kind_of(url: &str) -> &'static str {
    if url.contains("master_playlist") {
        "master"
    } else if url.contains("type=replay") {
        "history"
    } else if url.contains("dynamic_playlist") {
        "live"
    } else {
        "chunk"
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
}

impl Http for Blockable {
    fn get(&self, url: &str, timeout: Duration) -> Result<Vec<u8>, HttpError> {
        if now_ms() < self.blocked_until.load(Ordering::SeqCst) {
            return Err(HttpError::Other("simulated outage".into()));
        }
        if self.block_history.load(Ordering::SeqCst) && url.contains("type=replay") {
            return Err(HttpError::Other("simulated history outage".into()));
        }
        let result = self.inner.get(url, timeout);
        let mut traffic = self.traffic.lock().unwrap();
        let entry = traffic.entry(kind_of(url)).or_default();
        entry.0 += 1;
        entry.1 += result.as_ref().map(|data| data.len() as u64).unwrap_or(0);
        result
    }
}

fn chunk_numbers(dir: &std::path::Path) -> Vec<i64> {
    let mut numbers: Vec<i64> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            (path.extension()? == "aac").then_some(())?;
            path.file_stem()?.to_str()?.parse().ok()
        })
        .collect();
    numbers.sort_unstable();
    numbers
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (url, space_id) = normalize_space_url(&args[1]).unwrap();
    let output_dir = PathBuf::from(&args[2]);
    let mode = args[3].clone();
    let http = Arc::new(Blockable {
        inner: UreqHttp::new(),
        blocked_until: AtomicU64::new(0),
        block_history: AtomicBool::new(false),
        traffic: Default::default(),
    });
    let mut live_traffic_start: Option<std::collections::BTreeMap<&'static str, (u64, u64)>> = None;
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&lines);
    let (sender, receiver) = mpsc::channel();
    let session = ArchiveSession::new(
        SessionConfig {
            url: url.clone(),
            space_id,
            output_dir,
            audio_format: "source".into(),
            browser: None,
            ffmpeg_dir: find_ffmpeg().expect("FFmpeg"),
            http: http.clone(),
            extractor: Arc::new(YtDlp { command: vec![args[4].clone(), "--plugin-dirs".into(), args[5].clone()] }),
            timing: Timing::default(),
        },
        move |line| {
            if !line.contains("音声チャンク取得済み") {
                println!("  log: {line}");
            }
            sink.lock().unwrap().push(line.to_string());
        },
        move |outcome| {
            let _ = sender.send(outcome);
        },
    );
    session.start();
    let started = Instant::now();
    let mut phase = "";
    let mut live_since: Option<Instant> = None;
    let mut gap_done = false;
    let mut stopped = false;
    let mut last_report = Instant::now();
    let outcome = loop {
        if let Ok(outcome) = receiver.recv_timeout(Duration::from_millis(200)) {
            break outcome;
        }
        let progress = session.progress();
        if progress.phase != phase {
            phase = progress.phase;
            println!("[{:>5.0}s] phase={phase}", started.elapsed().as_secs_f64());
            // Only the live phase loses the history; the final repair gets it back.
            http.block_history.store(mode == "final" && phase == "live", Ordering::SeqCst);
            if phase == "live" && live_since.is_none() {
                live_since = Some(Instant::now());
                println!("MARK live {:.3}", now_ms() as f64 / 1000.0);
                live_traffic_start = Some(http.traffic.lock().unwrap().clone());
                let saved = session.recovery_dir().map(|temp| chunk_numbers(&temp)).unwrap_or_default();
                println!("backfill: {} chunks, first {:?}, last {:?}", saved.len(), saved.first(), saved.last());
            }
        }
        let live_for = live_since.map(|since| since.elapsed()).unwrap_or_default();
        if mode == "gap" && !gap_done && live_for >= Duration::from_secs(30) {
            gap_done = true;
            let temp = session.recovery_dir().expect("chunks while live");
            let numbers = chunk_numbers(&temp);
            let deleted = [numbers[1], numbers[numbers.len() / 2], numbers[numbers.len() - 20]];
            for number in deleted {
                std::fs::remove_file(temp.join(format!("{number:09}.aac"))).unwrap();
            }
            http.blocked_until.store(now_ms() + 75_000, Ordering::SeqCst);
            println!("[{:>5.0}s] deleted {deleted:?}, network blocked for 75s, last chunk {}", started.elapsed().as_secs_f64(), numbers.last().unwrap());
        }
        if mode == "final" && !gap_done && live_for >= Duration::from_secs(15) {
            gap_done = true;
            let temp = session.recovery_dir().expect("chunks while live");
            let numbers = chunk_numbers(&temp);
            // Stay clear of the live edge, which the live poll would simply fetch again.
            let deleted = [numbers[0], numbers[numbers.len() / 2], numbers[numbers.len().saturating_sub(8)]];
            for number in deleted {
                let _ = std::fs::remove_file(temp.join(format!("{number:09}.aac")));
            }
            println!("[{:>5.0}s] deleted {deleted:?} of {} chunks; history blocked while live", started.elapsed().as_secs_f64(), numbers.len());
        }
        let limit = match mode.as_str() {
            "gap" => Duration::from_secs(240),
            "steady" => Duration::from_secs(180),
            steady if steady.starts_with("steady") => Duration::from_secs(steady[6..].parse().unwrap_or(180)),
            _ => Duration::from_secs(4 * 3600),
        };
        if !stopped && live_for >= limit {
            println!("MARK stop {:.3}", now_ms() as f64 / 1000.0);
            // Traffic while live only, leaving out the backfill.
            let start = live_traffic_start.clone().unwrap_or_default();
            let seconds = live_for.as_secs_f64();
            for (kind, (requests, bytes)) in http.traffic.lock().unwrap().iter() {
                let (requests0, bytes0) = start.get(kind).copied().unwrap_or_default();
                println!(
                    "traffic while live: {kind:<7} {:>5} requests {:>10} bytes = {:>7.1} KB/s",
                    requests - requests0,
                    bytes - bytes0,
                    (bytes - bytes0) as f64 / 1024.0 / seconds
                );
            }
        }
        if !stopped && (live_for >= limit || started.elapsed() >= Duration::from_secs(4 * 3600)) {
            stopped = true;
            // Audit against the newest history right before stopping, while the Space is still live.
            if let Some(temp) = session.recovery_dir() {
                let saved = chunk_numbers(&temp);
                println!("audit before stop: saved {} chunks, first {:?}, last {:?}", saved.len(), saved.first(), saved.last());
            }
            session.stop();
        }
        if last_report.elapsed() >= Duration::from_secs(300) {
            last_report = Instant::now();
            println!("[{:>5.0}s] {}/{} chunks, {:.0}s audio", started.elapsed().as_secs_f64(), progress.downloaded_chunks, progress.known_chunks, progress.audio_seconds);
        }
    };
    session.join();
    let progress = session.progress();
    let logs = lines.lock().unwrap();
    let warnings: Vec<&String> = logs.iter().filter(|line| line.contains("警告") || line.contains("エラー")).collect();
    println!(
        "SUMMARY mode={mode} success={} manual_stop={stopped} elapsed={:.0}s chunks={}/{} audio={:.0}s output={:?} warnings={warnings:?}",
        outcome.success,
        started.elapsed().as_secs_f64(),
        progress.downloaded_chunks,
        progress.known_chunks,
        progress.audio_seconds,
        outcome.output.as_ref().map(|path| path.file_name().unwrap().to_string_lossy().into_owned()),
    );
}
