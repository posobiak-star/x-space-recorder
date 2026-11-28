//! Offline HTTP/FFmpeg integration test. Uses generated tones, never X or cookies.
//! Skipped when FFmpeg is not installed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use xsr::archive::{ArchiveSession, Outcome, SessionConfig, Timing};
use xsr::net::{ExtractError, Extractor, SpaceInfo, UreqHttp};
use xsr::space::find_ffmpeg;

const MASTER_ENTRY: &str = "/b/Transcoding/v1/hls/tok/transcode/pdxa/replays/jwt/audio-space/playlist_1.m3u8";
const STORE_DIR: &str = "/Transcoding/v1/hls/tok/non_transcode/pdxa/replays/audio-space";

struct FixedInfo(SpaceInfo);

impl Extractor for FixedInfo {
    fn extract(&self, _: &str, _: Option<&str>, _: bool, _: &dyn Fn() -> bool, _: Duration) -> Result<SpaceInfo, ExtractError> {
        Ok(self.0.clone())
    }
}

fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("Timed out waiting for {what}");
}

fn run(program: &Path, args: &[&str]) -> String {
    let output = Command::new(program).args(args).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn playlist(numbers: impl Iterator<Item = u32>, duration: f64, finished: bool) -> Vec<u8> {
    let mut body = String::from("#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n");
    for number in numbers {
        body += &format!("#EXTINF:{duration},\nchunk_0_{number}_b.aac\n");
    }
    if finished {
        body += "#EXT-X-ENDLIST\n";
    }
    body.into_bytes()
}

struct Server {
    base_url: String,
    ended: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Serves X's current layout: live playlist at the root, history snapshot in the replay store.
fn start_server(chunk: Vec<u8>, duration: f64) -> Server {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let ended = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));
    let history_path = format!("{STORE_DIR}/playlist_1.m3u8");
    let fail_once: Vec<String> =
        vec![history_path.clone(), format!("{STORE_DIR}/chunk_0_2_b.aac"), format!("{STORE_DIR}/chunk_0_7_b.aac")];
    let (ended_flag, stop) = (Arc::clone(&ended), Arc::clone(&shutdown));
    let handle = thread::spawn(move || {
        let mut requests: HashMap<String, usize> = HashMap::new();
        while !stop.load(Ordering::SeqCst) {
            let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(50)) else { continue };
            let path = request.url().split('?').next().unwrap_or("").to_string();
            let count = requests.entry(path.clone()).or_insert(0);
            *count += 1;
            let finished = ended_flag.load(Ordering::SeqCst);
            let response: Result<Vec<u8>, u16> = if fail_once.contains(&path) && *count == 1 {
                Err(503)
            } else if path == "/master_playlist.m3u8" {
                Ok(format!("#EXTM3U\n{MASTER_ENTRY}\n").into_bytes())
            } else if path == history_path {
                // X's live history is a finished-looking snapshot kept in the replay store.
                Ok(playlist(0..12, duration, true))
            } else if path == "/replay/playlist.m3u8" {
                Ok(playlist(0..12, duration, finished))
            } else if path == "/dynamic_playlist.m3u8" {
                Ok(playlist(9..12, duration, finished))
            } else if path.starts_with("/b/") && path.ends_with(".aac") {
                Err(400)
            } else if (path.starts_with(STORE_DIR) || path.starts_with("/replay/")) && path.ends_with(".aac") {
                Ok(chunk.clone())
            } else if path.ends_with(".aac") && ["_9_b.aac", "_10_b.aac", "_11_b.aac"].iter().any(|edge| path.ends_with(edge)) {
                // The live store only serves the current edge; older chunks must come from the replay store.
                Ok(chunk.clone())
            } else {
                Err(404)
            };
            let _ = match response {
                Ok(body) => request.respond(tiny_http::Response::from_data(body)),
                Err(code) => request.respond(tiny_http::Response::from_string("error").with_status_code(code)),
            };
        }
    });
    Server { base_url: format!("http://127.0.0.1:{port}"), ended, shutdown, handle: Some(handle) }
}

struct Recording {
    session: Arc<ArchiveSession>,
    logs: Arc<Mutex<Vec<String>>>,
    outcome: Arc<Mutex<Option<Outcome>>>,
}

fn record(root: &Path, ffmpeg_dir: &Path, audio_format: &str, title: &str, live_status: &str, url: String) -> Recording {
    let logs = Arc::new(Mutex::new(Vec::new()));
    let outcome = Arc::new(Mutex::new(None));
    let (log_sink, done_sink) = (Arc::clone(&logs), Arc::clone(&outcome));
    let session = ArchiveSession::new(
        SessionConfig {
            url: "https://x.com/i/spaces/test".into(),
            space_id: "test".into(),
            output_dir: root.to_path_buf(),
            audio_format: audio_format.into(),
            browser: None,
            ffmpeg_dir: ffmpeg_dir.to_path_buf(),
            http: Arc::new(UreqHttp::new()),
            extractor: Arc::new(FixedInfo(SpaceInfo { title: title.into(), live_status: live_status.into(), url: Some(url) })),
            timing: Timing {
                history_repair_interval: Duration::from_millis(200),
                history_idle_interval: Duration::from_millis(200),
                live_poll_interval: Duration::from_millis(100),
                final_repair_retry: Duration::from_millis(200),
                ..Timing::default()
            },
        },
        move |line| log_sink.lock().unwrap().push(line.to_string()),
        move |result| *done_sink.lock().unwrap() = Some(result),
    );
    session.start();
    Recording { session, logs, outcome }
}

fn temp_chunk(root: &Path, number: u32) -> PathBuf {
    let temp = std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.file_name().unwrap().to_string_lossy().starts_with(".recording-"))
        .unwrap();
    temp.join(format!("{number:09}.aac"))
}

fn finished(recording: &Recording) -> Outcome {
    wait_for("the recording to finish", || recording.outcome.lock().unwrap().is_some());
    recording.session.join();
    let outcome = recording.outcome.lock().unwrap().clone().unwrap();
    assert!(outcome.success, "{:?}\n{:?}", outcome, recording.logs.lock().unwrap());
    outcome
}

#[test]
fn records_repairs_ends_stops_and_converts_every_format() {
    let Some(ffmpeg_dir) = find_ffmpeg() else {
        eprintln!("FFmpeg is not installed; skipping the integration test");
        return;
    };
    let ffmpeg = ffmpeg_dir.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
    let ffprobe = ffmpeg_dir.join(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" });
    let directory = tempfile::Builder::new().prefix("x-space-recorder-integration-").tempdir().unwrap();
    let root = directory.path();
    let tone = root.join("tone.aac");
    let tone_arg = tone.to_str().unwrap();
    run(&ffmpeg, &["-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-t", "0.25", "-c:a", "aac", "-f", "adts", tone_arg]);
    let chunk = std::fs::read(&tone).unwrap();
    let chunk_duration: f64 = run(&ffprobe, &["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1", tone_arg]).trim().parse().unwrap();
    std::fs::remove_file(&tone).unwrap();
    let server = start_server(chunk, chunk_duration);
    let live_url = format!("{}/dynamic_playlist.m3u8?type=live", server.base_url);
    let replay_url = format!("{}/replay/playlist.m3u8?type=replay", server.base_url);
    let mut outputs: Vec<(&str, PathBuf)> = Vec::new();

    let live = record(root, &ffmpeg_dir, "source", "Live repair", "is_live", live_url.clone());
    wait_for("all 12 chunks", || live.session.progress().downloaded_chunks == 12);
    let deleted = [1, 2, 3, 7, 10];
    let paths: Vec<PathBuf> = deleted.iter().map(|number| temp_chunk(root, *number)).collect();
    for path in &paths {
        std::fs::remove_file(path).unwrap();
    }
    wait_for("deleted chunks to be repaired", || paths.iter().all(|path| path.is_file()));
    server.ended.store(true, Ordering::SeqCst);
    outputs.push(("live-repair", finished(&live).output.unwrap()));
    let logs = live.logs.lock().unwrap().join("\n");
    assert!(logs.contains("過去音声の取得待ち:"), "{logs}");
    assert!(logs.contains("自動補完完了:"), "{logs}");
    assert!(!logs.contains("補完できませんでした"), "{logs}");

    for audio_format in ["m4a", "mp3", "wav", "opus"] {
        let replay = record(root, &ffmpeg_dir, audio_format, &format!("Replay {audio_format}"), "was_live", replay_url.clone());
        outputs.push((audio_format, finished(&replay).output.unwrap()));
    }

    server.ended.store(false, Ordering::SeqCst);
    let manual = record(root, &ffmpeg_dir, "source", "Manual stop", "is_live", live_url);
    wait_for("the first chunk", || manual.session.progress().downloaded_chunks > 0);
    manual.session.stop();
    outputs.push(("manual-stop", finished(&manual).output.unwrap()));

    for (label, path) in &outputs {
        let path_arg = path.to_str().unwrap();
        let duration: f64 = run(&ffprobe, &["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1", path_arg]).trim().parse().unwrap();
        assert!(duration > 0.0, "{label}");
        if *label != "manual-stop" {
            assert!((duration - 12.0 * chunk_duration).abs() < 0.25, "{label}: {duration}");
        }
        run(&ffmpeg, &["-v", "error", "-i", path_arg, "-f", "null", "-"]);
        println!("{label}: {duration:.3}s pass");
    }
    let leftovers: Vec<_> = std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".recording-"))
        .collect();
    assert!(leftovers.is_empty(), "Temporary chunks remain after successful saves");
}
