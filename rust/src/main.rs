//! Command-line recorder. Ctrl+C stops and saves what has arrived; a second Ctrl+C quits at once.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use xsr::archive::{ArchiveSession, SessionConfig, Timing};
use xsr::net::{UreqHttp, YtDlp};
use xsr::space::{find_ffmpeg, normalize_space_url, ytdlp_command};

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Source,
    M4a,
    Mp3,
    Wav,
    Opus,
}

#[derive(Parser)]
#[command(
    version,
    about = "X Spaceを開始時点から保存し、欠けた音声を補完します。",
    after_help = "停止するには Ctrl+C を押してください。録音・保存する権限があるSpaceでのみ使用してください。"
)]
struct Args {
    /// https://x.com/i/spaces/... のURL
    url: String,
    /// 保存先
    #[arg(short, long, default_value = "recordings")]
    output_dir: PathBuf,
    /// 保存形式
    #[arg(long, value_enum, default_value = "source")]
    format: Format,
    /// ログイン済みブラウザのCookieを利用
    #[arg(long, value_parser = ["firefox"])]
    browser: Option<String>,
    /// yt-dlp の実行ファイル（既定: このプログラムの隣、またはPATH上）
    #[arg(long)]
    yt_dlp: Option<PathBuf>,
    /// yt-dlp プラグインのフォルダ（既定: このプログラムの隣の ytdlp_plugins）
    #[arg(long)]
    plugin_dir: Option<PathBuf>,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let (url, space_id) = match normalize_space_url(&args.url) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    let Some(ffmpeg_dir) = find_ffmpeg() else {
        eprintln!("X Spaceの保存にはFFmpegが必要です。setup.ps1 -InstallFfmpeg を実行してください。");
        return ExitCode::from(2);
    };
    let (command, has_plugins) = ytdlp_command(args.yt_dlp, args.plugin_dir);
    if !has_plugins {
        eprintln!("注意: ytdlp_plugins が見つかりません。14文字のSpace IDを読めない場合があります。");
    }
    let output_dir = std::path::absolute(&args.output_dir).unwrap_or(args.output_dir);
    let audio_format = match args.format {
        Format::Source => "source",
        Format::M4a => "m4a",
        Format::Mp3 => "mp3",
        Format::Wav => "wav",
        Format::Opus => "opus",
    };

    let (done_sender, done_receiver) = mpsc::channel();
    let session = ArchiveSession::new(
        SessionConfig {
            url: url.clone(),
            space_id,
            output_dir: output_dir.clone(),
            audio_format: audio_format.to_string(),
            browser: args.browser.clone(),
            ffmpeg_dir,
            http: Arc::new(UreqHttp::new()),
            extractor: Arc::new(YtDlp { command }),
            timing: Timing::default(),
        },
        |line| println!("{line}"),
        move |outcome| {
            let _ = done_sender.send(outcome);
        },
    );
    let stopper = Arc::clone(&session);
    let mut interrupts = 0;
    let handler = ctrlc::set_handler(move || {
        interrupts += 1;
        if interrupts > 1 {
            std::process::exit(130);
        }
        eprintln!("\n停止して取得済み分を保存します…（もう一度 Ctrl+C で即終了）");
        stopper.stop();
    });
    if let Err(error) = handler {
        eprintln!("注意: Ctrl+C を受け取れません: {error}");
    }

    println!("録音開始: {url}");
    println!("保存先: {}", output_dir.display());
    if args.browser.is_none() {
        println!("認証エラーの場合は --browser firefox を追加してください。");
    }
    session.start();
    let outcome = loop {
        match done_receiver.recv_timeout(Duration::from_secs(60)) {
            Ok(outcome) => break outcome,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let progress = session.progress();
                println!(
                    "[{}] {}/{}チャンク・音声{:.0}秒・{:.1}MB",
                    progress.phase,
                    progress.downloaded_chunks,
                    progress.known_chunks,
                    progress.audio_seconds,
                    progress.downloaded_bytes as f64 / 1_048_576.0
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return ExitCode::FAILURE,
        }
    };
    session.join();
    if outcome.success {
        ExitCode::SUCCESS
    } else {
        if let Some(recovery) = session.recovery_dir() {
            eprintln!("取得済みの音声チャンク: {}", recovery.display());
        }
        ExitCode::FAILURE
    }
}
