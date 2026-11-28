"use strict";

// The page only displays and asks; recording, files and settings are handled by the Rust side.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const $ = (id) => document.getElementById(id);
const SPACE_URL = /^https?:\/\/(?:www\.)?(?:x|twitter)\.com\/i\/spaces\/([A-Za-z0-9]+)(?:[/?#].*)?$/i;
const MAX_LOG_LINES = 2000;

const FORMATS = [
  { value: "source", label: "Source（推奨）", help: "Xの元の音声を変換せずM4Aで保存します。音質劣化なし・最速です。" },
  { value: "mp3", label: "MP3", help: "多くの機器で再生できます。変換に時間がかかり、わずかに音質が落ちます。" },
  { value: "wav", label: "WAV", help: "無圧縮で編集向けです。ファイルが非常に大きくなります。" },
  { value: "opus", label: "Opus", help: "小さい容量で高音質です。対応していない再生ソフトがあります。" },
];
const LOGINS = [
  { value: false, label: "ログインなし（推奨）", help: "公開Spaceはログインせずに取得できます。まずはこちらで試してください。" },
  { value: true, label: "Firefox", help: "FirefoxでXにログイン済みなら、そのCookieを使います。読み取れないときはFirefoxを完全に終了してください。" },
];

const PATHS = {
  play: '<path d="M7 4.5v15l12-7.5z" fill="currentColor" stroke="none"/>',
  folder: '<path d="M3 7a2 2 0 0 1 2-2h4l2 2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z"/>',
  rename: '<path d="M12 20h9"/><path d="M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z"/>',
  trash: '<path d="M3 6h18"/><path d="M8 6V4h8v2"/><path d="M19 6l-1 14H6L5 6"/><path d="M10 11v6M14 11v6"/>',
  check: '<path d="M20 6 9 17l-5-5"/>',
  cross: '<path d="M18 6 6 18M6 6l12 12"/>',
  chevronDown: '<path d="m6 9 6 6 6-6"/>',
  chevronRight: '<path d="m9 6 6 6-6 6"/>',
  sun: '<circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/>',
  moon: '<path d="M21 12.8A9 9 0 1 1 11.2 3a7 7 0 0 0 9.8 9.8z"/>',
  sliders: '<path d="M4 21v-7M4 10V3M12 21v-9M12 8V3M20 21v-5M20 12V3M1 14h6M9 8h6M17 16h6"/>',
  stop: '<rect x="6" y="6" width="12" height="12" rx="2" fill="currentColor" stroke="none"/>',
};

const ui = {
  env: null,
  prefs: null,
  recording: false,
  snapshot: null,
  logLines: [],
  logOpen: false,
  settingsOpen: false,
  notice: null,
  pollTimer: null,
  furthestStep: 0,
  closing: false,
  // Saved files the user has since renamed or deleted, so the result card never points at a stale path.
  moved: new Map(),
};

// ---------- small helpers ----------

function icon(name) {
  const span = document.createElement("span");
  span.style.display = "contents";
  span.innerHTML = `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${PATHS[name]}</svg>`;
  return span.firstElementChild;
}

function el(tag, attrs = {}, ...children) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (value === null || value === undefined || value === false) continue;
    if (key === "class") node.className = value;
    else if (key.startsWith("on")) node.addEventListener(key.slice(2), value);
    else node.setAttribute(key, value === true ? "" : value);
  }
  for (const child of children.flat()) {
    if (child === null || child === undefined || child === false) continue;
    node.append(child instanceof Node ? child : document.createTextNode(String(child)));
  }
  return node;
}

const pad = (n) => String(n).padStart(2, "0");

function formatDuration(seconds) {
  const total = Math.max(0, Math.floor(seconds || 0));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  return h ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}

function formatSize(bytes) {
  return bytes >= 1073741824 ? `${(bytes / 1073741824).toFixed(2)} GB` : `${(bytes / 1048576).toFixed(1)} MB`;
}

function formatAge(seconds) {
  if (seconds < 60) return "たった今";
  if (seconds < 3600) return `${Math.floor(seconds / 60)}分前`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)}時間前`;
  return `${Math.floor(seconds / 86400)}日前`;
}

const baseName = (path) => path.split(/[\\/]/).pop();

/** Keeps the end of a long path, which is the part that tells folders apart. */
const shortenPath = (path, max) => (path.length <= max ? path : `…${path.slice(-(max - 1))}`);

function toast(text, tone = "") {
  const node = el("div", { class: `toast ${tone}` }, text);
  $("toasts").append(node);
  setTimeout(() => node.remove(), 2800);
}

async function call(command, args) {
  try {
    return await invoke(command, args);
  } catch (error) {
    toast(String(error), "error");
    throw error;
  }
}

/**
 * Shows an in-app dialog. Resolves to the input text (prompts), true (confirms) or null (cancelled).
 * `submit` may check the value and return { ok, error, value } to keep the dialog open on errors.
 */
function modal({ title, body = "", value = null, confirm = "OK", cancel = "キャンセル", destructive = false, submit = null }) {
  return new Promise((resolve) => {
    const root = $("modal-root");
    const input = value === null ? null : el("input", { type: "text", spellcheck: "false" });
    if (input) input.value = value;
    const error = el("p", { class: "modal-error" });
    const ok = el("button", { class: destructive ? "primary" : "dark", type: "button" }, confirm);
    const no = cancel ? el("button", { class: "secondary", type: "button" }, cancel) : null;
    const dialog = el("div", { class: "modal", role: "dialog", "aria-modal": "true" },
      el("h2", {}, title), body ? el("p", {}, body) : null, input, submit ? error : null,
      el("div", { class: "modal-actions" }, no, ok));
    const backdrop = el("div", { class: "modal-backdrop" }, dialog);

    const close = (result) => {
      document.removeEventListener("keydown", onKey, true);
      root.replaceChildren();
      resolve(result);
    };
    const accept = async () => {
      if (!submit) return close(input ? input.value : true);
      ok.disabled = true;
      const outcome = await submit(input ? input.value : undefined);
      ok.disabled = false;
      if (!outcome.ok) {
        error.textContent = outcome.error;
        return;
      }
      close(outcome.value ?? true);
    };
    const onKey = (event) => {
      if (event.key === "Escape" && no) { event.preventDefault(); close(null); }
      if (event.key === "Enter") { event.preventDefault(); accept(); }
    };
    ok.addEventListener("click", accept);
    if (no) no.addEventListener("click", () => close(null));
    backdrop.addEventListener("mousedown", (event) => { if (event.target === backdrop && no) close(null); });
    document.addEventListener("keydown", onKey, true);
    root.replaceChildren(backdrop);
    if (input) { input.focus(); input.select(); } else ok.focus();
  });
}

// ---------- environment, theme & settings ----------

async function refreshEnvironment() {
  ui.env = await invoke("environment");
  ui.prefs = ui.env.prefs;
  $("version").textContent = `v${ui.env.version}`;
  applyTheme();
  renderBanners();
  renderTools();
  renderHero();
}

function applyTheme() {
  document.documentElement.dataset.theme = ui.prefs.dark ? "dark" : "light";
  const button = $("theme-toggle");
  button.replaceChildren(icon(ui.prefs.dark ? "sun" : "moon"), ui.prefs.dark ? "ライト" : "ダーク");
}

async function savePrefs() {
  try {
    await invoke("save_prefs", { prefs: ui.prefs });
  } catch (error) {
    toast(String(error), "error");
    await refreshEnvironment();
  }
}

function renderBanners() {
  const banners = $("banners");
  banners.replaceChildren();
  if (!ui.env.ytdlp) {
    banners.append(el("div", { class: "banner error" },
      el("div", { class: "banner-text" },
        el("strong", {}, "yt-dlp が見つかりません"),
        el("p", {}, "アプリと同じフォルダに yt-dlp.exe を置いてください。配布版のZIPには同梱されています。"))));
  }
  if (!ui.env.ffmpeg) {
    const action = ui.env.installingFfmpeg
      ? el("span", { class: "fineprint" }, "導入中…")
      : el("button", { class: "primary", type: "button", onclick: installFfmpeg, disabled: ui.recording }, "FFmpegを導入");
    banners.append(el("div", { class: "banner warning" },
      el("div", { class: "banner-text" },
        el("strong", {}, "FFmpegが必要です"),
        el("p", {}, "初回だけ導入してください。音声ファイルの保存に使います。")),
      action));
  }
}

function renderTools() {
  const tools = $("tool-status");
  tools.replaceChildren(
    el("span", { class: `tool ${ui.env.ffmpeg ? "ok" : "missing"}` }, ui.env.ffmpeg ? "FFmpeg ✓" : "FFmpeg 未導入"),
    el("span", { class: `tool ${ui.env.ytdlp ? "ok" : "missing"}` }, ui.env.ytdlp ? "yt-dlp ✓" : "yt-dlp 未検出"),
    ui.recording ? el("span", { class: "tool" }, "録音中はPCの自動スリープを止めています") : null,
  );
}

function buildSettings() {
  const format = $("format-options");
  for (const option of FORMATS) {
    format.append(el("button", {
      type: "button", role: "radio", "data-value": option.value,
      onclick: () => { ui.prefs.audioFormat = option.value; savePrefs(); renderHero(); },
    }, option.label));
  }
  const login = $("login-options");
  for (const option of LOGINS) {
    login.append(el("button", {
      type: "button", role: "radio", "data-value": String(option.value),
      onclick: async () => { ui.prefs.firefox = option.value; await savePrefs(); ui.env = await invoke("environment"); renderHero(); },
    }, option.label));
  }
}

function renderSettings() {
  const panel = $("settings");
  panel.hidden = !ui.settingsOpen;
  const locked = ui.recording;
  const format = ui.prefs.audioFormat === "m4a" ? "source" : ui.prefs.audioFormat;
  for (const button of $("format-options").children) {
    button.setAttribute("aria-checked", String(button.dataset.value === format));
    button.disabled = locked;
  }
  $("format-help").textContent = (FORMATS.find((option) => option.value === format) || FORMATS[0]).help;
  for (const button of $("login-options").children) {
    button.setAttribute("aria-checked", String(button.dataset.value === String(ui.prefs.firefox)));
    button.disabled = locked;
  }
  const loginHelp = $("login-help");
  loginHelp.replaceChildren(LOGINS.find((option) => option.value === ui.prefs.firefox).help);
  if (ui.prefs.firefox && !ui.env.firefox) {
    loginHelp.append(el("br"), el("span", { class: "warning-text" }, "Firefoxが見つかりません。 "),
      el("a", { href: "#", onclick: (event) => { event.preventDefault(); call("open_link", { kind: "firefox" }); } }, "Firefoxをダウンロード"));
  }
  const folder = $("folder-path");
  folder.textContent = ui.prefs.outputDir;
  folder.title = ui.prefs.outputDir;
  $("folder-change").disabled = locked;
  $("settings-note").hidden = !locked;
  const toggle = $("settings-toggle");
  toggle.classList.toggle("open", ui.settingsOpen);
  toggle.replaceChildren(icon("sliders"), ui.settingsOpen ? "設定を閉じる" : "設定", icon("chevronDown"));
}

// ---------- hero: URL and the record button ----------

function setNotice(text, tone) {
  ui.notice = text ? { text, tone } : null;
  renderHint();
}

function renderHint() {
  const hint = $("url-hint");
  let text = "";
  let tone = "";
  if (ui.notice) {
    ({ text, tone } = ui.notice);
  } else {
    const value = $("url").value.trim();
    const match = value.match(SPACE_URL);
    if (match && !ui.recording) {
      text = `✓ Space ID: ${match[1]}`;
      tone = "success";
    } else if (value && !match) {
      text = "X SpaceのURL（https://x.com/i/spaces/…）を入力してください";
      tone = "warning";
    }
  }
  hint.textContent = text;
  hint.className = `hint ${tone}`;
}

function renderHero() {
  if (!ui.env) return;
  const phase = ui.snapshot?.progress?.phase;
  const valid = SPACE_URL.test($("url").value.trim());
  $("url").disabled = ui.recording;
  $("paste").disabled = ui.recording;
  $("record").hidden = ui.recording;
  $("record").disabled = !valid || ui.env.installingFfmpeg;
  $("stop").hidden = !ui.recording;
  $("stop").disabled = phase === "stopping" || phase === "saving";
  $("stop").title = "新しい取得を止め、取得済みの音声を保存します（最終補完は行いません）";

  const format = FORMATS.find((option) => option.value === (ui.prefs.audioFormat === "m4a" ? "source" : ui.prefs.audioFormat)) || FORMATS[0];
  const chips = $("chips");
  chips.replaceChildren(
    ...[format.label, ui.prefs.firefox ? "Firefoxでログイン" : "ログインなし", shortenPath(ui.prefs.outputDir, 30)].map((text) =>
      el("button", { class: "chip", type: "button", title: "クリックして録音設定を変更", onclick: toggleSettings }, text)),
  );
  renderHint();
  renderSettings();
}

function toggleSettings() {
  ui.settingsOpen = !ui.settingsOpen;
  renderSettings();
}

async function start() {
  if (ui.recording) return;
  const value = $("url").value.trim();
  const match = value.match(SPACE_URL);
  if (!match) {
    setNotice("X SpaceのURL（https://x.com/i/spaces/…）を入力してください", "error");
    return;
  }
  try {
    await invoke("start_recording", { url: value });
  } catch (error) {
    setNotice(String(error), "error");
    if (/保存先|Firefox/.test(String(error))) {
      ui.settingsOpen = true;
      renderSettings();
    }
    return;
  }
  $("url").value = `https://x.com/i/spaces/${match[1]}`;
  ui.notice = null;
  ui.settingsOpen = false;
  ui.furthestStep = 0;
  ui.recording = true;
  if (ui.logLines.length) addLog("──────────");
  await refreshSnapshot();
  startPolling();
}

async function stop() {
  await call("stop_recording");
  await refreshSnapshot();
}

async function paste() {
  try {
    $("url").value = (await invoke("read_clipboard")).trim();
    ui.notice = null;
    renderHero();
    $("url").focus();
  } catch (error) {
    setNotice(String(error), "warning");
  }
}

async function installFfmpeg() {
  const ok = await modal({
    title: "FFmpegを導入しますか？",
    body: "Windowsのwingetを使ってFFmpegをインストールします。\n提供元: Gyan.FFmpeg",
    confirm: "導入する",
  });
  if (!ok) return;
  try {
    await invoke("install_ffmpeg");
    ui.env.installingFfmpeg = true;
    renderBanners();
    renderHero();
  } catch (error) {
    toast(String(error), "error");
  }
}

// ---------- status ----------

function startPolling() {
  if (!ui.pollTimer) ui.pollTimer = setInterval(refreshSnapshot, 300);
}

function stopPolling() {
  clearInterval(ui.pollTimer);
  ui.pollTimer = null;
}

async function refreshSnapshot() {
  const snapshot = await invoke("snapshot");
  const wasRecording = ui.recording;
  ui.snapshot = snapshot;
  ui.recording = snapshot.recording;
  if (ui.recording) startPolling();
  else stopPolling();
  renderStatus();
  renderHero();
  if (wasRecording !== ui.recording) {
    renderTools();
    renderBanners();
  }
}

function describe(progress, result) {
  switch (progress.phase) {
    case "preparing": return ["Spaceを確認しています…", "公開状態と音声データを確認しています。", "busy"];
    case "history": return progress.live
      ? ["開始時点までさかのぼって取得中", "過去の音声を取り込みながら、ライブ音声も並行して保存しています。", "busy"]
      : ["公開リプレイを取得中", "終了済みSpaceの音声を取り込んでいます。", "busy"];
    case "live": return ["録音中", "新しい音声を追加しています。欠けた部分は配信中に自動で補完します。", "live"];
    case "stopping": return ["停止しています…", "新しい取得を止めています。通信中の処理が終わるまでお待ちください。", "busy"];
    case "final_repair": return ["最後の補完をしています…", "Spaceの終了を確認しました。取りこぼしがないか最終確認しています。", "busy"];
    case "saving": return ["ファイルに保存しています…", "取得した音声を1つのファイルにまとめています。", "busy"];
    case "done": return ["保存しました", "", "done"];
    case "cancelled": return ["中止しました", "", "stopped"];
    default: return ["保存できませんでした", result?.recovery ? "取得済みの音声チャンクは一時フォルダに残っています。" : "詳細ログで原因を確認できます。", "failed"];
  }
}

function renderStatus() {
  const card = $("status-card");
  const progress = ui.snapshot?.progress;
  if (!progress) {
    card.hidden = true;
    $("tips-card").hidden = false;
    return;
  }
  card.hidden = false;
  $("tips-card").hidden = true;
  const result = ui.snapshot.result;
  const [headline, detail, tone] = describe(progress, result);

  const statusIcon = $("status-icon");
  statusIcon.className = `status-icon ${tone}`;
  statusIcon.replaceChildren(tone === "done" ? icon("check") : tone === "failed" ? icon("cross") : tone === "stopped" ? icon("stop") : "");
  const headlineNode = $("status-headline");
  headlineNode.textContent = headline;
  headlineNode.className = tone === "busy" ? "" : tone;
  $("status-elapsed").textContent = formatDuration(progress.elapsedSeconds);
  $("status-title").textContent = progress.phase === "preparing" ? "" : progress.title;

  renderStepper(progress);
  renderBar(progress);

  $("m-audio").textContent = formatDuration(progress.audioSeconds);
  $("m-size").textContent = formatSize(progress.downloadedBytes);
  $("m-chunks").textContent = progress.downloadedChunks.toLocaleString();
  $("m-chunks-sub").textContent = progress.knownChunks ? `${progress.knownChunks.toLocaleString()}個中` : "";
  const gapBox = $("m-gaps-box");
  if (progress.pendingGaps > 0) {
    gapBox.className = "metric pending";
    $("m-gaps").textContent = `補完待ち ${progress.pendingGaps}`;
  } else {
    gapBox.className = "metric good";
    $("m-gaps").textContent = "なし ✓";
  }
  $("m-gaps-sub").textContent = progress.repairedChunks > 0 ? `${progress.repairedChunks}個を回収済み` : "";
  $("status-detail").textContent = detail;
  $("status-detail").hidden = !detail;
  renderResult(result);
}

function renderStepper(progress) {
  const list = $("stepper");
  if (progress.phase === "preparing") {
    list.replaceChildren();
    return;
  }
  const steps = progress.live ? ["確認", "過去分", "ライブ録音", "最終補完", "保存"] : ["確認", "リプレイ取得", "保存"];
  const map = progress.live
    ? { history: 1, live: 2, final_repair: 3, stopping: 4, saving: 4 }
    : { history: 1, saving: 2 };
  let index = progress.phase === "done" ? steps.length : map[progress.phase];
  if (index === undefined) index = ui.furthestStep;
  ui.furthestStep = index;
  const failed = progress.phase === "error" || progress.phase === "cancelled";
  const items = [];
  steps.forEach((label, position) => {
    let state = "";
    let mark = String(position + 1);
    if (position < index) { state = "done"; mark = icon("check"); }
    else if (position === index && failed) { state = "failed"; mark = icon("cross"); }
    else if (position === index) { state = progress.phase === "live" ? "current live" : "current"; }
    items.push(el("li", { class: `step ${state}` }, el("span", { class: "mark" }, mark), label));
    if (position + 1 < steps.length) items.push(el("li", { class: `step-line ${position < index ? "done" : ""}`, "aria-hidden": "true" }));
  });
  list.replaceChildren(...items);
}

function renderBar(progress) {
  const bar = $("bar");
  const fill = $("bar-fill");
  bar.className = "bar";
  bar.hidden = false;
  fill.style.width = "";
  if (progress.phase === "history" && progress.knownChunks > 0) {
    fill.style.width = `${(100 * progress.downloadedChunks) / progress.knownChunks}%`;
  } else if (progress.phase === "done") {
    bar.classList.add("done");
    fill.style.width = "100%";
  } else if (progress.phase === "error" || progress.phase === "cancelled") {
    bar.hidden = true;
  } else {
    bar.classList.add("indeterminate");
    if (progress.phase === "live") bar.classList.add("live");
  }
}

function currentPath(path) {
  while (ui.moved.has(path)) path = ui.moved.get(path);
  return path;
}

function renderResult(result) {
  const box = $("result");
  box.replaceChildren();
  if (!result) {
    box.hidden = true;
    return;
  }
  box.hidden = false;
  if (result.output) {
    const path = currentPath(result.output);
    if (path === null) {
      box.append(el("span", { class: "muted" }, "保存したファイルはごみ箱へ移動しました。"));
      return;
    }
    box.append(
      el("span", { class: "file-name", dir: "auto", title: path }, baseName(path)),
      el("div", { class: "result-actions" },
        el("button", { class: "primary", type: "button", onclick: () => call("open_path", { path }) }, icon("play"), "再生"),
        el("button", { class: "secondary", type: "button", onclick: () => call("reveal_path", { path }) }, icon("folder"), "フォルダで表示")),
    );
  } else if (result.error) {
    box.append(el("p", { class: "error-text" }, result.error));
    if (result.recovery) {
      box.append(
        el("span", { class: "muted" }, "取得済みの音声チャンクは残してあります。"),
        el("button", { class: "secondary", type: "button", onclick: () => call("open_path", { path: result.recovery }) }, icon("folder"), "取得済みデータを開く"),
      );
    }
  } else {
    box.append(el("span", { class: "muted" }, "音声を取得する前に停止したため、ファイルは作成していません。"));
  }
}

// ---------- recent recordings ----------

async function refreshRecent() {
  const list = $("recent-list");
  let items;
  try {
    items = await invoke("list_recent");
  } catch {
    items = [];
  }
  if (!items.length) {
    list.replaceChildren(el("li", { class: "empty" }, "まだ録音はありません。"));
    return;
  }
  list.replaceChildren(...items.map((item) =>
    el("li", { class: "recent-item" },
      el("button", { class: "play-button", type: "button", title: "再生", "aria-label": `${item.name} を再生`, onclick: () => call("open_path", { path: item.path }) }, icon("play")),
      el("div", { class: "recent-text" },
        el("span", { class: "recent-name", dir: "auto", title: item.name }, item.name),
        el("span", { class: "recent-meta" }, `${formatSize(item.size)} · ${formatAge(item.ageSeconds)}`)),
      el("div", { class: "recent-actions" },
        el("button", { class: "icon-button", type: "button", title: "フォルダで表示", "aria-label": "フォルダで表示", onclick: () => call("reveal_path", { path: item.path }) }, icon("folder")),
        el("button", { class: "icon-button", type: "button", title: "名前を変更", "aria-label": "名前を変更", onclick: () => renameRecording(item) }, icon("rename")),
        el("button", { class: "icon-button danger-hover", type: "button", title: "ごみ箱へ移動", "aria-label": "ごみ箱へ移動", onclick: () => deleteRecording(item) }, icon("trash"))))));
}

async function renameRecording(item) {
  const dot = item.name.lastIndexOf(".");
  const extension = dot > 0 ? item.name.slice(dot) : "";
  const newPath = await modal({
    title: "名前を変更",
    body: extension ? `拡張子（${extension}）はそのまま残ります。` : "",
    value: dot > 0 ? item.name.slice(0, dot) : item.name,
    confirm: "変更",
    submit: async (name) => {
      try {
        return { ok: true, value: await invoke("rename_recording", { path: item.path, newName: name }) };
      } catch (error) {
        return { ok: false, error: String(error) };
      }
    },
  });
  if (!newPath) return;
  if (newPath !== item.path) ui.moved.set(item.path, newPath);
  toast("名前を変更しました");
  await refreshRecent();
  renderStatus();
}

async function deleteRecording(item) {
  const ok = await modal({
    title: "ごみ箱へ移動しますか？",
    body: `「${item.name}」をごみ箱へ移動します。必要ならごみ箱から元に戻せます。`,
    confirm: "ごみ箱へ移動",
    destructive: true,
  });
  if (!ok) return;
  try {
    await invoke("delete_recording", { path: item.path });
  } catch (error) {
    toast(String(error), "error");
    return;
  }
  ui.moved.set(item.path, null);
  toast("ごみ箱へ移動しました");
  await refreshRecent();
  renderStatus();
}

// ---------- log ----------

function toneOf(line) {
  if (line.includes("エラー:")) return "error";
  if (/警告:|注意:|待ち:/.test(line)) return "warning";
  if (line.startsWith("保存完了:")) return "success";
  return "";
}

function addLog(line) {
  const tone = toneOf(line);
  ui.logLines.push({ line, tone });
  if (ui.logLines.length > MAX_LOG_LINES) ui.logLines.splice(0, ui.logLines.length - MAX_LOG_LINES);
  // Errors and lost audio must not stay hidden in a closed log.
  const mustShow = tone === "error" || line.includes("警告:");
  if (mustShow && !ui.logOpen) {
    ui.logOpen = true;
    renderLog();
    return;
  }
  renderLogHeader();
  if (ui.logOpen) {
    const body = $("log-body");
    const atBottom = body.scrollHeight - body.scrollTop - body.clientHeight < 24;
    body.append(el("div", { class: `log-line ${tone}` }, line));
    while (body.childElementCount > MAX_LOG_LINES) body.firstElementChild.remove();
    if (atBottom) body.scrollTop = body.scrollHeight;
  }
}

function renderLogHeader() {
  const toggle = $("log-toggle");
  toggle.classList.toggle("open", ui.logOpen);
  toggle.replaceChildren(icon("chevronRight"), "詳細ログ", el("span", { class: "log-count" }, `${ui.logLines.length}行`));
}

function renderLog() {
  renderLogHeader();
  const body = $("log-body");
  body.hidden = !ui.logOpen;
  if (!ui.logOpen) return;
  body.replaceChildren(...(ui.logLines.length
    ? ui.logLines.map(({ line, tone }) => el("div", { class: `log-line ${tone}` }, line))
    : [el("div", { class: "log-line" }, "ログはまだありません。")]));
  body.scrollTop = body.scrollHeight;
}

// ---------- events from the Rust side ----------

async function onDone(event) {
  const result = event.payload;
  stopPolling();
  await refreshSnapshot();
  await refreshRecent();
  if (result.closeCancelled) {
    ui.closing = false;
    let body = `音声を保存できなかったため、アプリを閉じませんでした。\n\n${result.error || ""}`;
    if (result.recovery) body += `\n\n取得済みの音声チャンク:\n${result.recovery}`;
    await modal({ title: "保存できませんでした", body, confirm: "OK", cancel: null });
  } else if (result.success && result.output) {
    toast("保存しました");
  }
}

async function onFfmpegInstalled(event) {
  const { ok, message } = event.payload;
  await refreshEnvironment();
  setNotice(ok ? message : "FFmpegをインストールできませんでした。詳細ログを確認してください。", ok ? "success" : "error");
}

async function onCloseRequested(event) {
  if (ui.closing || $("modal-root").childElementCount) return;
  const { kind } = event.payload;
  if (kind === "ffmpeg") {
    const ok = await modal({ title: "FFmpegを導入中です", body: "導入はバックグラウンドで続きます。アプリを閉じますか？", confirm: "閉じる" });
    if (ok) await invoke("force_close");
    return;
  }
  const saving = kind === "saving";
  const ok = await modal({
    title: saving ? "保存中です" : "録音中です",
    body: saving
      ? "保存が終わったら、自動でアプリを閉じますか？"
      : "録音を停止し、取得済み分を保存してからアプリを閉じますか？\n停止すると最終補完は行いません。",
    confirm: saving ? "保存後に閉じる" : "保存して閉じる",
  });
  if (!ok) return;
  ui.closing = true;
  await call("close_after_saving");
  toast("保存が終わったら自動で閉じます");
}

// ---------- start-up ----------

function bindEvents() {
  const url = $("url");
  url.addEventListener("input", () => { ui.notice = null; renderHero(); });
  url.addEventListener("keydown", (event) => { if (event.key === "Enter") start(); });
  $("paste").addEventListener("click", paste);
  $("record").addEventListener("click", start);
  $("stop").addEventListener("click", stop);
  $("settings-toggle").addEventListener("click", toggleSettings);
  $("folder-change").addEventListener("click", async () => {
    const picked = await call("pick_output_dir");
    if (!picked) return;
    ui.prefs.outputDir = picked;
    await savePrefs();
    renderHero();
    await refreshRecent();
  });
  $("folder-open").addEventListener("click", () => call("open_output_dir"));
  $("recent-open").addEventListener("click", () => call("open_output_dir"));
  $("recent-refresh").addEventListener("click", refreshRecent);
  $("theme-toggle").addEventListener("click", () => { ui.prefs.dark = !ui.prefs.dark; applyTheme(); savePrefs(); });
  $("help").addEventListener("click", () => call("open_link", { kind: "help" }));
  $("log-toggle").addEventListener("click", () => { ui.logOpen = !ui.logOpen; renderLog(); });
  $("log-copy").addEventListener("click", async () => {
    await call("copy_text", { text: ui.logLines.map(({ line }) => line).join("\n") });
    toast("ログをコピーしました");
  });
  document.addEventListener("keydown", (event) => {
    if (event.key === "F1") { event.preventDefault(); call("open_link", { kind: "help" }); }
  });
}

async function init() {
  bindEvents();
  buildSettings();
  await listen("log", (event) => addLog(event.payload));
  await listen("done", onDone);
  await listen("ffmpeg-installed", onFfmpegInstalled);
  await listen("close-requested", onCloseRequested);
  await refreshEnvironment();
  await refreshSnapshot();
  await refreshRecent();
  renderLog();
  // Keep "n分前" fresh without reloading the list on every poll.
  setInterval(() => { if (!ui.recording) refreshRecent(); }, 60000);
  // A URL given on the command line (shortcuts, "send to") fills the box, and --start records it at once.
  const launch = await invoke("launch_args");
  if (launch.url && !ui.recording) {
    $("url").value = launch.url;
    renderHero();
    if (launch.start) await start();
  }
  $("url").focus();
}

init();
