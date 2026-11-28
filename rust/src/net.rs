//! HTTP access and Space metadata through yt-dlp, behind traits so tests can replace them.

use std::fmt;
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub enum HttpError {
    Status(u16),
    Other(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::Status(code) => write!(f, "HTTP Error {code}"),
            HttpError::Other(message) => f.write_str(message),
        }
    }
}

pub trait Http: Send + Sync {
    fn get(&self, url: &str, timeout: Duration) -> Result<Vec<u8>, HttpError>;
}

/// Plain HTTPS client with the headers X's CDN expects. Only http and https URLs are fetched.
pub struct UreqHttp {
    agent: ureq::Agent,
}

impl UreqHttp {
    pub fn new() -> Self {
        Self { agent: ureq::AgentBuilder::new().redirects(5).build() }
    }
}

impl Default for UreqHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl Http for UreqHttp {
    fn get(&self, url: &str, timeout: Duration) -> Result<Vec<u8>, HttpError> {
        let response = self
            .agent
            .get(url)
            .set("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)")
            .set("Referer", "https://x.com/")
            .timeout(timeout)
            .call()
            .map_err(|error| match error {
                ureq::Error::Status(code, _) => HttpError::Status(code),
                ureq::Error::Transport(transport) => HttpError::Other(transport.to_string()),
            })?;
        let mut data = Vec::new();
        response.into_reader().read_to_end(&mut data).map_err(|error| HttpError::Other(error.to_string()))?;
        Ok(data)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpaceInfo {
    pub title: String,
    pub live_status: String,
    /// The live playlist while a Space is live, or its public replay after it ends.
    pub url: Option<String>,
}

impl SpaceInfo {
    pub fn from_json(value: &serde_json::Value) -> Self {
        let text = |key: &str| value.get(key).and_then(|v| v.as_str()).filter(|v| !v.is_empty()).map(str::to_string);
        SpaceInfo {
            title: text("fulltitle").or_else(|| text("title")).unwrap_or_else(|| "X Space".to_string()),
            live_status: text("live_status").unwrap_or_default(),
            url: text("url"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExtractError {
    Cancelled,
    TimedOut,
    Failed(String),
}

pub trait Extractor: Send + Sync {
    fn extract(
        &self,
        url: &str,
        browser: Option<&str>,
        allow_no_formats: bool,
        cancelled: &dyn Fn() -> bool,
        timeout: Duration,
    ) -> Result<SpaceInfo, ExtractError>;
}

/// Runs yt-dlp; `command` is the program followed by fixed arguments such as `--plugin-dirs`.
pub struct YtDlp {
    pub command: Vec<String>,
}

impl Extractor for YtDlp {
    fn extract(
        &self,
        url: &str,
        browser: Option<&str>,
        allow_no_formats: bool,
        cancelled: &dyn Fn() -> bool,
        timeout: Duration,
    ) -> Result<SpaceInfo, ExtractError> {
        let mut command = Command::new(&self.command[0]);
        command.args(&self.command[1..]).args(["--ignore-config", "--no-download", "--dump-single-json"]);
        if allow_no_formats {
            command.arg("--ignore-no-formats-error");
        }
        if let Some(browser) = browser {
            command.args(["--cookies-from-browser", browser]);
        }
        command.args(["--", url]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        hide_console(&mut command);
        let mut child = command.spawn().map_err(|error| ExtractError::Failed(format!("yt-dlpを起動できませんでした: {error}")))?;
        // Drain both pipes on their own threads so a full pipe can never stall yt-dlp.
        let mut stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let out_reader = thread::spawn(move || {
            let mut text = String::new();
            let _ = stdout.read_to_string(&mut text);
            text
        });
        let err_reader = thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stderr.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        });
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait().map_err(|error| ExtractError::Failed(error.to_string()))? {
                break status;
            }
            if cancelled() || Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(if cancelled() { ExtractError::Cancelled } else { ExtractError::TimedOut });
            }
            thread::sleep(Duration::from_millis(250));
        };
        let stdout = out_reader.join().unwrap_or_default();
        let stderr = err_reader.join().unwrap_or_default();
        if !status.success() {
            let detail = stderr.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("取得情報なし");
            return Err(ExtractError::Failed(detail.trim().to_string()));
        }
        let value: serde_json::Value = serde_json::from_str(&stdout)
            .map_err(|_| ExtractError::Failed("Space情報の応答を解析できませんでした".to_string()))?;
        Ok(SpaceInfo::from_json(&value))
    }
}

/// Keeps child consoles from flashing up when the app runs without a console of its own.
pub fn hide_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = command;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn space_info_prefers_full_title_and_treats_empty_url_as_missing() {
        let info = SpaceInfo::from_json(&serde_json::json!({
            "fulltitle": "Full", "title": "Short", "live_status": "was_live", "url": ""
        }));
        assert_eq!(info, SpaceInfo { title: "Full".into(), live_status: "was_live".into(), url: None });
    }
}
