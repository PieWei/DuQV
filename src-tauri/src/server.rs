// 度曲 DuQV · 本地服务层（axum），前端 www/ 通过这些接口工作：
//   GET  /api/status        引擎状态
//   GET  /api/capabilities  格式能力
//   GET/POST /api/settings  设置读写
//   GET  /api/rightclick    右键菜单开关
//   GET  /api/open          打开指定路径文件（右键传入）
//   GET  /api/progress      转码进度
//   GET  /api/result        取转换结果
//   POST /api/convert       上传并转码
//   GET  /api/window        窗口控制（最小化/最大化/关闭，替代 __TAURI__）
//   POST /api/upload        仅上传（返回 token，不转码）——批量流程第 1 步
//   POST /api/start         批量启动转码（JSON jobs[{token,target,...}]：图片同参数合并为单次 ffmpeg 调用，音视频并发池）
//   GET  /api/jobs          批量查询任务状态（tokens=逗号分隔）
//   GET  /api/discard       丢弃未开始的任务（列表里移除文件时调用）
//   GET  /api/events        事件长轮询（since=已领取序号）：其它实例转交来的文件从这里下发给前端
//   其他 -> 静态文件 www/
// 另含：单实例锁（acquire_single_instance）、右键菜单注册表、子进程隐藏命令行窗口

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use tauri::Manager as _;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::{Mutex, Notify, Semaphore};
use tokio_util::io::ReaderStream;
use tower_http::services::ServeDir;

// ---------------------------------------------------------------
// 常量
// ---------------------------------------------------------------
pub const APP_NAME: &str = "度曲";
const MENU_KEY: &str = "度曲";
/// 音视频同时运行的 ffmpeg 进程数上限
const MAX_PARALLEL: u32 = 4;
/// 图片单次批量调用每批的文件数上限（控制命令行长度，Windows 上限约 32767 字符）
const IMAGE_BATCH_CHUNK: usize = 40;
/// 任务完成后结果一直无人领取时，多久后自动清理（秒）
const JOB_GC_SECS: u64 = 600;

// ---------------------------------------------------------------
// 子进程：不弹出命令行窗口
// ---------------------------------------------------------------
// DuQV.exe 本身是无控制台的 GUI 程序，它启动的控制台程序（ffmpeg.exe / reg.exe）
// 默认会各自弹出一个黑色命令行窗口（启动时：查右键开关 1 次 + 检测编码器 2 次；
// 转换时：每个 ffmpeg 进程一个）。所有子进程统一加 CREATE_NO_WINDOW 即可隐藏。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn hide_console(cmd: &mut TokioCommand) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}
#[cfg(not(windows))]
fn hide_console(_cmd: &mut TokioCommand) {}

/// 运行 reg.exe（右键菜单的注册表读写），返回是否执行成功
fn run_reg(args: &[&str]) -> bool {
    let mut cmd = std::process::Command::new("reg");
    cmd.args(args).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

// ---------------------------------------------------------------
// 目标格式定义
// ---------------------------------------------------------------
pub struct Target {
    pub kind: &'static str,
    pub ext: &'static str,
    pub mime: &'static str,
    pub alpha: bool,
    pub lossy: bool,
    pub args: &'static [&'static str], // 媒体目标固定参数
    pub req_enc: &'static [&'static str],
    pub req_mux: &'static [&'static str],
}

const IMAGE_TARGETS: [(&str, Target); 6] = [
    ("png",  Target { kind: "image", ext: "png",  mime: "image/png",    alpha: true,  lossy: false, args: &[], req_enc: &["png"],         req_mux: &[] }),
    ("jpg",  Target { kind: "image", ext: "jpg",  mime: "image/jpeg",   alpha: false, lossy: true,  args: &[], req_enc: &["mjpeg"],       req_mux: &[] }),
    ("webp", Target { kind: "image", ext: "webp", mime: "image/webp",   alpha: true,  lossy: true,  args: &[], req_enc: &["libwebp"],     req_mux: &[] }),
    ("bmp",  Target { kind: "image", ext: "bmp",  mime: "image/bmp",    alpha: false, lossy: false, args: &[], req_enc: &["bmp"],          req_mux: &[] }),
    ("ico",  Target { kind: "image", ext: "ico",  mime: "image/x-icon", alpha: true,  lossy: false, args: &[], req_enc: &["bmp"],          req_mux: &["ico"] }),
    ("avif", Target { kind: "image", ext: "avif", mime: "image/avif",   alpha: true,  lossy: true,  args: &[], req_enc: &["libaom-av1"],  req_mux: &["avif"] }),
];

const MEDIA_TARGETS: [(&str, Target); 12] = [
    ("mp4",  Target { kind: "video", ext: "mp4",  mime: "video/mp4",        alpha: true, lossy: true, args: &["-c:v","libx264","-preset","medium","-crf","23","-c:a","aac","-b:a","192k"], req_enc: &["libx264"],     req_mux: &["mp4"] }),
    ("webm", Target { kind: "video", ext: "webm", mime: "video/webm",       alpha: true, lossy: true, args: &["-c:v","libvpx-vp9","-crf","32","-b:v","0","-c:a","libopus"],              req_enc: &["libvpx-vp9"],  req_mux: &["webm"] }),
    ("mkv",  Target { kind: "video", ext: "mkv",  mime: "video/x-matroska", alpha: true, lossy: true, args: &["-c:v","libx264","-crf","23","-c:a","aac"],                            req_enc: &["libx264"],     req_mux: &["matroska"] }),
    ("mov",  Target { kind: "video", ext: "mov",  mime: "video/quicktime",  alpha: true, lossy: true, args: &["-c:v","libx264","-crf","23","-c:a","aac"],                            req_enc: &["libx264"],     req_mux: &["mov"] }),
    ("avi",  Target { kind: "video", ext: "avi",  mime: "video/x-msvideo",  alpha: true, lossy: true, args: &["-c:v","mpeg4","-q:v","5","-c:a","libmp3lame"],                        req_enc: &["mpeg4"],       req_mux: &["avi"] }),
    ("gif",  Target { kind: "video", ext: "gif",  mime: "image/gif",        alpha: true, lossy: true, args: &["-vf","fps=10,scale=640:-1:flags=lanczos"],                          req_enc: &[],              req_mux: &["gif"] }),
    ("mp3",  Target { kind: "audio", ext: "mp3",  mime: "audio/mpeg",       alpha: true, lossy: true, args: &["-vn","-c:a","libmp3lame","-q:a","2"],                               req_enc: &["libmp3lame"],  req_mux: &["mp3"] }),
    ("wav",  Target { kind: "audio", ext: "wav",  mime: "audio/wav",        alpha: true, lossy: false,args: &["-vn","-c:a","pcm_s16le"],                                            req_enc: &["pcm_s16le"],   req_mux: &["wav"] }),
    ("aac",  Target { kind: "audio", ext: "aac",  mime: "audio/aac",        alpha: true, lossy: true, args: &["-vn","-c:a","aac","-b:a","192k"],                                    req_enc: &["aac"],         req_mux: &["adts"] }),
    ("ogg",  Target { kind: "audio", ext: "ogg",  mime: "audio/ogg",        alpha: true, lossy: true, args: &["-vn","-c:a","libvorbis","-q:a","4"],                                 req_enc: &["libvorbis"],   req_mux: &["ogg"] }),
    ("flac", Target { kind: "audio", ext: "flac", mime: "audio/flac",       alpha: true, lossy: false,args: &["-vn","-c:a","flac"],                                               req_enc: &["flac"],        req_mux: &["flac"] }),
    ("m4a",  Target { kind: "audio", ext: "m4a",  mime: "audio/mp4",        alpha: true, lossy: true, args: &["-vn","-c:a","aac","-b:a","192k"],                                    req_enc: &["aac"],         req_mux: &["ipod"] }),
];

const SUBTITLE_TARGETS: [(&str, Target); 4] = [
    ("srt", Target { kind: "subtitle", ext: "srt", mime: "text/plain", alpha: true, lossy: false, args: &["-c:s","srt"],     req_enc: &["srt"],     req_mux: &["srt"] }),
    ("ass", Target { kind: "subtitle", ext: "ass", mime: "text/plain", alpha: true, lossy: false, args: &["-c:s","ass"],     req_enc: &["ass"],     req_mux: &["ass"] }),
    ("ssa", Target { kind: "subtitle", ext: "ssa", mime: "text/plain", alpha: true, lossy: false, args: &["-c:s","ass"],     req_enc: &["ass"],     req_mux: &["ass"] }),
    ("vtt", Target { kind: "subtitle", ext: "vtt", mime: "text/vtt",   alpha: true, lossy: false, args: &["-c:s","webvtt"], req_enc: &["webvtt"], req_mux: &["webvtt"] }),
];

fn get_target(id: &str) -> Option<&'static Target> {
    IMAGE_TARGETS.iter().chain(MEDIA_TARGETS.iter()).chain(SUBTITLE_TARGETS.iter())
        .find(|(k, _)| *k == id)
        .map(|(_, t)| t)
}

// ---------------------------------------------------------------
// 应用状态
// ---------------------------------------------------------------
pub struct AppState {
    pub root: PathBuf,
    pub www: PathBuf,
    pub ffmpeg: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub settings_file: PathBuf,
    pub jobs: Mutex<HashMap<String, Arc<Job>>>,
    pub caps: Mutex<HashMap<String, bool>>,
    pub caps_done: Notify,
    pub handle: Mutex<Option<tauri::AppHandle>>,
    /// 音视频并发池（同时运行的 ffmpeg 进程数上限）
    pub sem: Arc<Semaphore>,
    /// 事件队列（前端通过 /api/events 长轮询领取）：list 里是 (事件名, 数据)
    pub events: Mutex<EventLog>,
    pub events_notify: Notify,
    /// 已处理过的转发消息 id（同一批文件不会被重复加入列表）
    pub seen_msgs: Mutex<HashSet<String>>,
}

/// 事件队列：base 是 list[0] 的全局序号（列表截断时前移），前端用 since=<序号> 增量领取
#[derive(Default)]
pub struct EventLog {
    pub list: Vec<(String, Value)>,
    pub base: u64,
}

impl AppState {
    /// 登记一个事件，并唤醒所有在 /api/events 上等待的请求
    pub async fn push_event(&self, name: &str, data: Value) {
        {
            let mut ev = self.events.lock().await;
            ev.list.push((name.to_string(), data));
            if ev.list.len() > 500 {
                // 只保留最近一半，序号前移，前端按序号续领
                let drop_n = ev.list.len() - 250;
                ev.list.drain(..drop_n);
                ev.base += drop_n as u64;
            }
        }
        self.events_notify.notify_waiters();
    }

    /// 接收别的实例转交来的文件：去重 → 下发给前端加入列表 → 把窗口拉到前台。
    /// files 为空（度曲开着时再次双击）只把窗口拉到前台。
    pub async fn receive_files(&self, msg_id: &str, files: Vec<String>) {
        if !msg_id.is_empty() {
            let mut seen = self.seen_msgs.lock().await;
            if seen.contains(msg_id) { return; }
            if seen.len() > 1000 { seen.clear(); }
            seen.insert(msg_id.to_string());
        }
        if !files.is_empty() {
            self.push_event("open-files", json!({ "paths": files })).await;
        }
        self.focus_window().await;
    }

    /// 把主窗口还原并拉到前台（右键转交文件时窗口可能最小化或在后台）
    async fn focus_window(&self) {
        let handle = self.handle.lock().await.clone();
        let Some(handle) = handle else { return };
        if let Some(w) = handle.get_webview_window("main") {
            let _ = w.unminimize();
            let _ = w.show();
            let _ = w.set_focus();
        }
    }
}

impl AppState {
    pub fn new() -> Self {
        // 根目录 = exe 所在目录（可用 DUQV_ROOT 覆盖，便于开发调试）
        let root = std::env::var("DUQV_ROOT")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(|x| x.to_path_buf()))
                    .unwrap_or_else(|| PathBuf::from("."))
            });
        let www = root.join("www");
        let data_dir = root.join("data");
        let cache_dir = root.join("cache");
        let settings_file = data_dir.join("settings.json");
        let ffmpeg = root.join("ffmpeg.exe");
        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::create_dir_all(&cache_dir);
        clean_stale_cache(&cache_dir);
        // 并发数 = CPU 逻辑核数，上限 4（音视频编码多为单线程，并发几乎线性提速）
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let concurrency = cores.clamp(1, MAX_PARALLEL as usize);
        Self {
            root,
            www,
            ffmpeg,
            data_dir,
            cache_dir,
            settings_file,
            jobs: Mutex::new(HashMap::new()),
            caps: Mutex::new(HashMap::new()),
            caps_done: Notify::new(),
            handle: Mutex::new(None),
            sem: Arc::new(Semaphore::new(concurrency)),
            events: Mutex::new(EventLog::default()),
            events_notify: Notify::new(),
            seen_msgs: Mutex::new(HashSet::new()),
        }
    }
}

// ---------------------------------------------------------------
// 转码任务
// ---------------------------------------------------------------
pub struct Job {
    pub out_time: Mutex<String>,
    pub speed: Mutex<String>,
    pub fps: Mutex<String>,
    pub result: Mutex<Option<PathBuf>>,
    pub error: Mutex<Option<String>>,
    pub started: AtomicBool,
    pub mime: Mutex<&'static str>,
    pub token: String,
    pub dir: PathBuf,
    pub input: PathBuf,
    pub done: Notify,
}

impl Job {
    fn new(token: String, dir: PathBuf, input: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            out_time: Mutex::new("0".into()),
            speed: Mutex::new("0".into()),
            fps: Mutex::new("0".into()),
            result: Mutex::new(None),
            error: Mutex::new(None),
            started: AtomicBool::new(false),
            mime: Mutex::new("application/octet-stream"),
            token,
            dir,
            input,
            done: Notify::new(),
        })
    }

    /// pending=已上传未开始 / run=转码中 / ok / err
    async fn status(&self) -> &'static str {
        if self.result.lock().await.is_some() { return "ok"; }
        if self.error.lock().await.is_some() { return "err"; }
        if self.started.load(Ordering::Relaxed) { "run" } else { "pending" }
    }

    fn is_running(&self) -> bool {
        self.started.load(Ordering::Relaxed)
    }
}

// ---------------------------------------------------------------
// 工具
// ---------------------------------------------------------------
fn mjpeg_q(q: u32) -> u32 {
    (31.0 - (q as f64 / 100.0) * 29.0).round().clamp(2.0, 31.0) as u32
}
fn avif_q(q: u32) -> u32 {
    (50.0 - (q as f64 / 100.0) * 32.0).round().clamp(0.0, 63.0) as u32
}
fn norm_color(c: &str) -> String {
    let c = c.trim_start_matches('#');
    format!("0x{c}")
}

fn scale_expr(w: u32, h: u32) -> Option<String> {
    if w > 0 || h > 0 {
        // force_divisible_by=2：JPG/WebP/AVIF 等用 4:2:0 采样的格式要求宽高为偶数。
        // 只给一边（另一边 -1 自动算）时可能算出奇数，不强制取偶会直接转码失败。
        Some(format!("scale={}:{}:force_divisible_by=2", if w > 0 { w.to_string() } else { "-1".into() }, if h > 0 { h.to_string() } else { "-1".into() }))
    } else {
        None
    }
}

/// 图片输出参数（单文件与多图批量共用）：idx = 该图在命令行里的输入序号。
/// 包含 -frames:v 1、缩放、透明图转不透明时的背景合成、编码器参数，并显式 -map。
/// 滤镜标签统一带 idx 后缀，避免多个 -filter_complex 之间标签冲突。
fn image_output_args(idx: usize, target_id: &str, t: &Target, opts: &ConvertOpts) -> Vec<String> {
    let mut args = vec!["-frames:v".to_string(), "1".to_string()];
    let scale = scale_expr(opts.w, opts.h);
    let need_bg = !t.alpha;
    let bg = norm_color(&opts.bg);
    match (scale, need_bg) {
        (Some(s), true) => {
            args.push("-filter_complex".into());
            args.push(format!("[{idx}:v]{s}[sc{idx}];color={bg}:s=2x2[c{idx}];[c{idx}][sc{idx}]scale2ref[b{idx}][f{idx}];[b{idx}][f{idx}]overlay=format=auto[o{idx}]"));
            args.push("-map".into());
            args.push(format!("[o{idx}]"));
        }
        (Some(s), false) => {
            args.push("-vf".into());
            args.push(s);
            args.push("-map".into());
            args.push(format!("{idx}:v"));
        }
        (None, true) => {
            args.push("-filter_complex".into());
            args.push(format!("color={bg}:s=2x2[c{idx}];[c{idx}][{idx}:v]scale2ref[b{idx}][f{idx}];[b{idx}][f{idx}]overlay=format=auto[o{idx}]"));
            args.push("-map".into());
            args.push(format!("[o{idx}]"));
        }
        (None, false) => {
            args.push("-map".into());
            args.push(format!("{idx}:v"));
        }
    }
    match target_id {
        "png"  => { args.push("-c:v".into()); args.push("png".into()); }
        "jpg"  => { args.push("-c:v".into()); args.push("mjpeg".into()); args.push("-q:v".into()); args.push(mjpeg_q(opts.quality).to_string()); }
        "webp" => { args.push("-c:v".into()); args.push("libwebp".into()); args.push("-quality".into()); args.push(opts.quality.to_string()); }
        "bmp"  => { args.push("-c:v".into()); args.push("bmp".into()); }
        "ico"  => { args.push("-c:v".into()); args.push("bmp".into()); }
        "avif" => { args.push("-c:v".into()); args.push("libaom-av1".into()); args.push("-still-picture".into()); args.push("1".into()); args.push("-crf".into()); args.push(avif_q(opts.quality).to_string()); }
        _ => {}
    }
    args
}

/// 文件名 -> 安全的临时文件扩展名（只保留字母数字，防路径穿越/NTFS 数据流语法）
fn safe_ext(name: &str) -> String {
    let raw = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("bin").to_lowercase();
    let cleaned: String = raw.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
    if cleaned.is_empty() { "bin".into() } else { cleaned }
}

fn parse_names(output: &str) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.trim().split_whitespace().collect();
        if parts.len() >= 2 {
            let first = parts[0];
            if !first.is_empty() && first.chars().all(|c| c.is_ascii_uppercase() || c == '.') {
                names.insert(parts[1].to_string());
            }
        }
    }
    names
}

async fn run_capture(ffmpeg: &Path, extra: &[&str]) -> String {
    let mut cmd = TokioCommand::new(ffmpeg);
    hide_console(&mut cmd);
    cmd.args(["-hide_banner"]).args(extra).stdout(Stdio::piped()).stderr(Stdio::null());
    match cmd.spawn() {
        Ok(mut child) => {
            let mut out = String::new();
            if let Some(mut stdout) = child.stdout.take() {
                let mut buf = Vec::new();
                let _ = stdout.read_to_end(&mut buf).await;
                out = String::from_utf8_lossy(&buf).into_owned();
            }
            let _ = child.wait().await;
            out
        }
        Err(_) => String::new(),
    }
}

async fn detect_caps(state: &Arc<AppState>) {
    let ffmpeg = state.ffmpeg.clone();
    let enc = run_capture(&ffmpeg, &["-encoders"]).await;
    let mux = run_capture(&ffmpeg, &["-muxers"]).await;
    let enc_names = parse_names(&enc);
    let mux_names = parse_names(&mux);
    let mut caps = HashMap::new();
    for (id, t) in IMAGE_TARGETS.iter().chain(MEDIA_TARGETS.iter()).chain(SUBTITLE_TARGETS.iter()) {
        let ok_enc = t.req_enc.iter().all(|n| enc_names.contains(*n));
        let ok_mux = t.req_mux.iter().all(|n| mux_names.contains(*n));
        caps.insert(id.to_string(), ok_enc && ok_mux);
    }
    *state.caps.lock().await = caps;
    state.caps_done.notify_waiters();
}

fn clean_stale_cache(cache_dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("fmtconv-") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

// ---------------------------------------------------------------
// 设置读写
// ---------------------------------------------------------------
const DEFAULT_SETTINGS: &str = r#"{"onboarded":false,"theme":"light","formats":null}"#;

fn load_settings(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::from_str(DEFAULT_SETTINGS).unwrap())
}

fn save_settings(path: &Path, v: &Value) -> bool {
    std::fs::write(path, serde_json::to_string_pretty(v).unwrap_or_default()).is_ok()
}

// ---------------------------------------------------------------
// 右键菜单（HKCU 用户级，无需管理员）
// ---------------------------------------------------------------
fn is_rightclick_enabled() -> bool {
    run_reg(&["query", &format!("HKCU\\Software\\Classes\\*\\shell\\{MENU_KEY}")])
}

fn set_rightclick(enable: bool) -> bool {
    let exe = std::env::current_exe().unwrap_or_default();
    let exe_str = exe.to_string_lossy().into_owned();
    let key = format!("HKCU\\Software\\Classes\\*\\shell\\{MENU_KEY}");
    if enable {
        // 命令行 "%1"：资源管理器对多选文件的右键命令是"每个文件各启动一个进程"，
        // 多出来的进程由单实例锁把文件转交给已经在运行的那个度曲（见 main.rs）。
        let ok1 = run_reg(&["add", &key, "/ve", "/t", "REG_SZ", "/d", "用度曲转换", "/f"]);
        let ok2 = run_reg(&["add", &key, "/v", "Icon", "/t", "REG_SZ", "/d", &format!("{exe_str},0"), "/f"]);
        let ok3 = run_reg(&["add", &format!("{key}\\command"), "/ve", "/t", "REG_SZ", "/d", &format!("\"{exe_str}\" \"%1\""), "/f"]);
        ok1 && ok2 && ok3
    } else {
        run_reg(&["delete", &key, "/f"])
    }
}

// ---------------------------------------------------------------
// 转码
// ---------------------------------------------------------------
#[derive(Default, Clone)]
struct ConvertOpts {
    quality: u32,
    w: u32,
    h: u32,
    bg: String,
}

impl ConvertOpts {
    /// 图片同参数合并的分组键（目标格式 + 质量 + 尺寸 + 背景色）
    fn group_key(&self, target: &str) -> (String, u32, u32, u32, String) {
        (target.to_string(), self.quality, self.w, self.h, self.bg.trim().to_lowercase())
    }
}

/// 批次里的一项：一个任务 + 它的目标格式 + 选项
#[derive(Clone)]
struct BatchItem {
    job: Arc<Job>,
    target: String,
    opts: ConvertOpts,
}

async fn set_error(job: &Job, msg: &str) {
    *job.error.lock().await = Some(msg.to_string());
    job.done.notify_waiters();
}

async fn set_result(job: &Job, path: PathBuf) {
    *job.result.lock().await = Some(path);
    job.done.notify_waiters();
}

/// 任务完成后若一直没人取结果，超时自动清理（防止列表里移除文件后临时目录残留）
fn gc_later(state: Arc<AppState>, token: String, dir: PathBuf) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(JOB_GC_SECS)).await;
        let _ = std::fs::remove_dir_all(&dir);
        state.jobs.lock().await.remove(&token);
    });
}

/// 启动一次 ffmpeg 并等待结束。track=Some(job) 时把进度写入该任务（单文件）；
/// None 时不解析进度（批量），stdout 直接丢弃。返回 (退出码, stderr 末尾)。
async fn spawn_ffmpeg(ffmpeg: &Path, args: &[String], track: Option<Arc<Job>>) -> (i32, String) {
    let mut cmd = TokioCommand::new(ffmpeg);
    hide_console(&mut cmd);
    if track.is_some() { cmd.stdout(Stdio::piped()); } else { cmd.stdout(Stdio::null()); }
    let mut child = match cmd.args(args).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => return (-1, format!("无法启动 ffmpeg: {e}")),
    };

    // 解析 stdout 进度（-progress 输出 key=value 行）
    if let (Some(job), Some(stdout)) = (track, child.stdout.take()) {
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(v) = line.strip_prefix("out_time_ms=") {
                    if let Ok(ms) = v.trim().parse::<f64>() {
                        *job.out_time.lock().await = format!("{:.1}", ms / 1_000_000.0);
                    }
                } else if let Some(v) = line.strip_prefix("speed=") {
                    *job.speed.lock().await = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("fps=") {
                    *job.fps.lock().await = v.trim().to_string();
                }
            }
        });
    }

    // 收集 stderr（出错时取末尾几行）
    let mut stderr = String::new();
    if let Some(mut err) = child.stderr.take() {
        let mut buf = [0u8; 2048];
        loop {
            match err.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    stderr.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if stderr.len() > 8000 {
                        stderr = stderr.chars().rev().take(8000).collect::<String>().chars().rev().collect();
                    }
                }
            }
        }
    }
    let code = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(-1);
    (code, stderr)
}

/// 从 ffmpeg stderr 里提取给用户看的失败原因：先滤掉纯统计/收尾噪音行
/// （frame=、Nothing was written…、Task finished…），保留真正说明原因的行。
fn stderr_tail(stderr: &str) -> String {
    let noise = |l: &str| {
        let t = l.trim_start();
        t.is_empty()
            || t.starts_with("frame=")
            || t.starts_with("out#")
            || t.starts_with("[out#")
            || t.contains("Nothing was written")
            || t.contains("Conversion failed")
            || t.contains("Task finished with error")
            || t.contains("Terminating thread")
            || t.contains("Error sending frames")
            || t.contains("Error reinitializing")
            || t.contains("Error while filtering")
            || t.contains("Error closing")
    };
    let mut lines: Vec<&str> = stderr.lines().filter(|l| !noise(l)).collect();
    if lines.is_empty() { lines = stderr.lines().collect(); }
    lines.iter().rev().take(4).rev().copied().collect::<Vec<_>>().join(" | ")
}

/// 单文件转码：一个 ffmpeg 进程转一个文件。
async fn run_single(state: &Arc<AppState>, job: &Arc<Job>, target_id: &str, opts: &ConvertOpts) -> bool {
    let Some(t) = get_target(target_id) else {
        set_error(job, "未知目标格式").await;
        return false;
    };
    let output = job.dir.join(format!("output.{}", t.ext));
    let mut args = vec!["-y".to_string(), "-i".into(), job.input.to_string_lossy().into_owned(), "-progress".into(), "pipe:1".into(), "-nostats".into()];
    if t.kind == "image" {
        args.extend(image_output_args(0, target_id, t, opts));
    } else {
        args.extend(t.args.iter().map(|s| s.to_string()));
    }
    args.push(output.to_string_lossy().into_owned());

    let (code, stderr) = spawn_ffmpeg(&state.ffmpeg, &args, Some(job.clone())).await;
    let ok = code == 0 && output.exists();
    if ok {
        set_result(job, output).await;
    } else {
        let tail = stderr_tail(&stderr);
        set_error(job, &format!("转码失败（code={code}）：{tail}")).await;
    }
    gc_later(state.clone(), job.token.clone(), job.dir.clone());
    ok
}

/// 图片批量转码：同一目标格式 + 同一选项的所有图片，合并为一次 ffmpeg 调用（每批 ≤ IMAGE_BATCH_CHUNK 张）。
/// 合并调用中若有个别文件失败（如损坏图导致整批中断），这些文件自动回退为逐个单独转换。
async fn run_image_batch(state: Arc<AppState>, items: Vec<BatchItem>) {
    let Some(t) = get_target(&items[0].target) else {
        for it in &items { set_error(&it.job, "未知目标格式").await; }
        return;
    };
    for chunk in items.chunks(IMAGE_BATCH_CHUNK) {
        let outs: Vec<PathBuf> = chunk.iter().map(|it| it.job.dir.join(format!("output.{}", t.ext))).collect();
        let mut args = vec!["-y".to_string()];
        for it in chunk {
            args.push("-i".into());
            args.push(it.job.input.to_string_lossy().into_owned());
        }
        for (i, it) in chunk.iter().enumerate() {
            args.extend(image_output_args(i, &it.target, t, &it.opts));
            args.push(outs[i].to_string_lossy().into_owned());
        }
        // 只有整批退出码为 0 才算全部成功。个别文件失败（如损坏图、ICO 超过 256x256）时
        // ffmpeg 可能留下只有几字节的残缺输出文件，不能仅凭"文件存在"判断成功。
        let (code, _stderr) = spawn_ffmpeg(&state.ffmpeg, &args, None).await;
        let all_ok = code == 0 && outs.iter().all(|o| o.exists());

        for (it, out) in chunk.iter().zip(&outs) {
            if all_ok {
                set_result(&it.job, out.clone()).await;
                gc_later(state.clone(), it.job.token.clone(), it.job.dir.clone());
            } else {
                // 回退：删掉残缺输出，逐个单独再转一次（失败原因由 run_single 写入 job.error）
                let _ = std::fs::remove_file(out);
                run_single(&state, &it.job, &it.target, &it.opts).await;
            }
        }
    }
}

// ---------------------------------------------------------------
// HTTP Handlers
// ---------------------------------------------------------------
type St = Arc<AppState>;

fn json_res(code: StatusCode, v: Value) -> Response {
    (code, axum::Json(v)).into_response()
}

async fn api_status(State(state): State<St>) -> Response {
    let ffmpeg_ok = state.ffmpeg.exists();
    json_res(StatusCode::OK, json!({
        "ok": true, "app": APP_NAME,
        "ffmpeg": ffmpeg_ok,
        "rightclick": is_rightclick_enabled()
    }))
}

async fn api_caps(State(state): State<St>) -> Response {
    // 等待能力检测完成（通常 <1s）
    let notified = state.caps_done.notified();
    let done = !state.caps.lock().await.is_empty();
    if !done { notified.await; }
    let caps = state.caps.lock().await.clone();
    json_res(StatusCode::OK, json!({ "caps": caps }))
}

async fn api_settings(State(state): State<St>, req: Request) -> Response {
    if req.method() == axum::http::Method::POST {
        let bytes = axum::body::to_bytes(req.into_body(), 200_000).await.unwrap_or_default();
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) => {
                let merged = match load_settings(&state.settings_file) {
                    Value::Object(mut m) => {
                        if let Value::Object(n) = v { m.extend(n); }
                        Value::Object(m)
                    }
                    _ => v,
                };
                let ok = save_settings(&state.settings_file, &merged);
                json_res(if ok { StatusCode::OK } else { StatusCode::INTERNAL_SERVER_ERROR }, json!({ "ok": ok, "settings": merged }))
            }
            Err(_) => json_res(StatusCode::BAD_REQUEST, json!({ "error": "设置格式错误" })),
        }
    } else {
        json_res(StatusCode::OK, load_settings(&state.settings_file))
    }
}

async fn api_rightclick(Query(q): Query<HashMap<String, String>>) -> Response {
    let enable = q.get("enable").map(|s| s == "1").unwrap_or(false);
    let ok = set_rightclick(enable);
    json_res(if ok { StatusCode::OK } else { StatusCode::INTERNAL_SERVER_ERROR }, json!({ "ok": ok, "rightclick": enable }))
}

async fn api_open(Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(fp) = q.get("path") else {
        return json_res(StatusCode::BAD_REQUEST, json!({ "error": "缺少 path 参数" }));
    };
    let path = PathBuf::from(fp);
    if !path.exists() {
        return json_res(StatusCode::NOT_FOUND, json!({ "error": "文件不存在或不可访问" }));
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    let mime = mime_for(ext);
    match tokio::fs::File::open(&path).await {
        Ok(file) => {
            let stream = ReaderStream::new(file);
            Response::builder()
                .status(StatusCode::OK)
                .header(axum::http::header::CONTENT_TYPE, mime)
                .body(Body::from_stream(stream))
                .unwrap()
        }
        Err(_) => json_res(StatusCode::NOT_FOUND, json!({ "error": "读取失败" })),
    }
}

fn mime_for(ext: String) -> &'static str {
    match ext.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "svg" => "image/svg+xml",
        "ico" => "image/x-icon",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "srt" | "ass" | "ssa" => "text/plain; charset=utf-8",
        "vtt" => "text/vtt; charset=utf-8",
        _ => "application/octet-stream",
    }
}

async fn api_progress(State(state): State<St>, Query(q): Query<HashMap<String, String>>) -> Response {
    let token = q.get("token").cloned().unwrap_or_default();
    let jobs = state.jobs.lock().await;
    if let Some(job) = jobs.get(&token) {
        let (o, s, f) = (job.out_time.lock().await.clone(), job.speed.lock().await.clone(), job.fps.lock().await.clone());
        json_res(StatusCode::OK, json!({ "out_time": o, "speed": s, "fps": f }))
    } else {
        json_res(StatusCode::OK, json!({ "out_time": "0", "speed": "0", "fps": "0" }))
    }
}

async fn api_result(State(state): State<St>, Query(q): Query<HashMap<String, String>>) -> Response {
    let token = q.get("token").cloned().unwrap_or_default();
    let job = {
        let jobs = state.jobs.lock().await;
        jobs.get(&token).cloned()
    };
    let Some(job) = job else {
        return json_res(StatusCode::NOT_FOUND, json!({ "error": "任务不存在或已过期" }));
    };

    // 等待完成
    loop {
        let notified = job.done.notified();
        let (r, e) = (job.result.lock().await.clone(), job.error.lock().await.clone());
        if r.is_some() || e.is_some() {
            if let Some(err) = e {
                return json_res(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": err }));
            }
            let path = r.unwrap();
            match tokio::fs::File::open(&path).await {
                Ok(file) => {
                    let stream = ReaderStream::new(file);
                    let resp = Response::builder()
                        .status(StatusCode::OK)
                        .header(axum::http::header::CONTENT_TYPE, *job.mime.lock().await)
                        .body(Body::from_stream(stream))
                        .unwrap();
                    // 8 秒后清理临时目录
                    let state2 = state.clone();
                    let token2 = token.clone();
                    let dir = job.dir.clone();
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(8)).await;
                        let _ = std::fs::remove_dir_all(&dir);
                        state2.jobs.lock().await.remove(&token2);
                    });
                    return resp;
                }
                Err(_) => return json_res(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "读取结果失败" })),
            }
        }
        drop(r);
        drop(e);
        notified.await;
    }
}

/// 把上传内容流式写入 cache/fmtconv-{token}/input.{ext}，并登记任务（未开始转码）
async fn store_upload(state: &AppState, q: &HashMap<String, String>, req: Request) -> Result<(String, Arc<Job>), Response> {
    let orig_name = q.get("name").cloned().unwrap_or_else(|| "input.bin".into());
    let ext = safe_ext(&orig_name);
    let token = uuid::Uuid::new_v4().simple().to_string();
    let dir = state.cache_dir.join(format!("fmtconv-{token}"));
    if std::fs::create_dir_all(&dir).is_err() {
        return Err(json_res(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "创建临时目录失败" })));
    }
    let input = dir.join(format!("input.{ext}"));

    let body = req.into_body();
    let mut stream = body.into_data_stream();
    let mut ok = true;
    match tokio::fs::File::create(&input).await {
        Ok(mut file) => {
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(c) => { if file.write_all(&c).await.is_err() { ok = false; break; } }
                    Err(_) => { ok = false; break; }
                }
            }
            let _ = file.flush().await;
        }
        Err(_) => ok = false,
    }
    if !ok {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(json_res(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "写入临时文件失败" })));
    }

    let job = Job::new(token.clone(), dir, input);
    state.jobs.lock().await.insert(token.clone(), job.clone());
    Ok((token, job))
}

/// 仅上传（不转码）：返回 token，之后由 /api/start 统一启动
async fn api_upload(State(state): State<St>, Query(q): Query<HashMap<String, String>>, req: Request) -> Response {
    match store_upload(&state, &q, req).await {
        Ok((token, _)) => json_res(StatusCode::OK, json!({ "token": token })),
        Err(r) => r,
    }
}

#[derive(Deserialize)]
struct StartItem {
    token: String,
    target: String,
    #[serde(default)]
    quality: Option<u32>,
    #[serde(default)]
    w: Option<u32>,
    #[serde(default)]
    h: Option<u32>,
    #[serde(default)]
    bg: Option<String>,
}

#[derive(Deserialize)]
struct StartReq {
    jobs: Vec<StartItem>,
}

/// 批量启动：一次请求把整批任务交给后端。
/// - 图片：目标格式 + 选项完全相同的任务合并为单次 ffmpeg 调用（真正"一次转完"）
/// - 音视频：进入并发池，同时运行 ≤ MAX_PARALLEL 个 ffmpeg 进程
async fn api_start(State(state): State<St>, axum::Json(req): axum::Json<StartReq>) -> Response {
    let mut media: Vec<BatchItem> = Vec::new();
    let mut image_groups: HashMap<(String, u32, u32, u32, String), Vec<BatchItem>> = HashMap::new();
    let mut missing: Vec<String> = Vec::new();
    let mut started = 0usize;

    for it in req.jobs {
        let job = {
            let jobs = state.jobs.lock().await;
            jobs.get(&it.token).cloned()
        };
        let Some(job) = job else { missing.push(it.token); continue; };
        // 已开始或已有结果的任务不重复启动
        if job.is_running() || job.result.lock().await.is_some() || job.error.lock().await.is_some() {
            continue;
        }
        let Some(t) = get_target(&it.target) else { missing.push(it.token); continue; };
        let mut opts = ConvertOpts {
            quality: it.quality.unwrap_or(92),
            w: it.w.unwrap_or(0),
            h: it.h.unwrap_or(0),
            bg: it.bg.unwrap_or_else(|| "#ffffff".into()),
        };
        if t.kind != "image" { opts = ConvertOpts::default(); } // 音视频/字幕不使用图片选项

        job.started.store(true, Ordering::Relaxed);
        *job.mime.lock().await = t.mime;
        let item = BatchItem { job, target: it.target, opts };
        if t.kind == "image" {
            image_groups.entry(item.opts.group_key(&item.target)).or_default().push(item);
        } else {
            media.push(item);
        }
        started += 1;
    }

    // 图片组：每组一个任务（组内每 40 张一次调用）
    let n_image_groups = image_groups.len();
    for (_, items) in image_groups {
        let state2 = state.clone();
        tauri::async_runtime::spawn(async move { run_image_batch(state2, items).await; });
    }
    // 音视频：并发池
    let n_media = media.len();
    for item in media {
        let state2 = state.clone();
        let sem = state.sem.clone();
        tauri::async_runtime::spawn(async move {
            let _permit = sem.acquire().await;
            run_single(&state2, &item.job, &item.target, &item.opts).await;
        });
    }

    json_res(StatusCode::OK, json!({
        "ok": true, "started": started, "missing": missing,
        "image_groups": n_image_groups, "media": n_media
    }))
}

/// 批量查询任务状态：tokens=逗号分隔；返回 { token: {status, out_time, speed, error} }
async fn api_jobs(State(state): State<St>, Query(q): Query<HashMap<String, String>>) -> Response {
    let tokens: Vec<String> = q.get("tokens")
        .map(|s| s.split(',').filter(|x| !x.is_empty()).map(|x| x.to_string()).collect())
        .unwrap_or_default();
    let jobs: Vec<(String, Arc<Job>)> = {
        let m = state.jobs.lock().await;
        tokens.into_iter().filter_map(|t| m.get(&t).cloned().map(|j| (t, j))).collect()
    };
    let mut out = serde_json::Map::new();
    for (t, j) in jobs {
        let (o, s, e) = (j.out_time.lock().await.clone(), j.speed.lock().await.clone(), j.error.lock().await.clone());
        let st = j.status().await;
        out.insert(t, json!({ "status": st, "out_time": o, "speed": s, "error": e }));
    }
    json_res(StatusCode::OK, Value::Object(out))
}

/// 丢弃任务（列表里移除文件时调用）：未开始的直接删目录；转码中的不动
async fn api_discard(State(state): State<St>, Query(q): Query<HashMap<String, String>>) -> Response {
    let token = q.get("token").cloned().unwrap_or_default();
    let job = { state.jobs.lock().await.remove(&token) };
    let Some(job) = job else {
        return json_res(StatusCode::OK, json!({ "ok": true, "removed": false, "reason": "not_found" }));
    };
    let status = job.status().await;
    if status == "run" {
        state.jobs.lock().await.insert(token, job.clone());
        return json_res(StatusCode::OK, json!({ "ok": false, "removed": false, "reason": "running" }));
    }
    let _ = std::fs::remove_dir_all(&job.dir);
    json_res(StatusCode::OK, json!({ "ok": true, "removed": true, "reason": status }))
}

/// 兼容旧流程：上传并立即转码（单文件）。新前端用 /api/upload + /api/start。
async fn api_convert(State(state): State<St>, Query(q): Query<HashMap<String, String>>, req: Request) -> Response {
    let target_id = q.get("target").cloned().unwrap_or_else(|| "mp4".into());
    if get_target(&target_id).is_none() {
        return json_res(StatusCode::BAD_REQUEST, json!({ "error": format!("不支持的目标格式: {target_id}") }));
    }
    let opts = ConvertOpts {
        quality: q.get("quality").and_then(|s| s.parse().ok()).unwrap_or(92),
        w: q.get("w").and_then(|s| s.parse().ok()).unwrap_or(0),
        h: q.get("h").and_then(|s| s.parse().ok()).unwrap_or(0),
        bg: q.get("bg").cloned().unwrap_or_else(|| "#ffffff".into()),
    };
    let (token, job) = match store_upload(&state, &q, req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let t = get_target(&target_id).unwrap();
    job.started.store(true, Ordering::Relaxed);
    *job.mime.lock().await = t.mime;
    let state2 = state.clone();
    let target2 = target_id.clone();
    tauri::async_runtime::spawn(async move {
        run_single(&state2, &job, &target2, &opts).await;
    });
    json_res(StatusCode::OK, json!({ "token": token }))
}

// 窗口控制（替代 __TAURI__，通过本地服务控制原生窗口）
async fn api_window(State(state): State<St>, Query(q): Query<HashMap<String, String>>) -> Response {
    let action = q.get("action").cloned().unwrap_or_default();
    let handle = state.handle.lock().await.clone();
    let Some(handle) = handle else {
        return json_res(StatusCode::OK, json!({ "ok": false, "error": "窗口不可用" }));
    };
    let result = match action.as_str() {
        "minimize" => handle.get_webview_window("main").map(|w| { let _ = w.minimize(); }),
        "maximize" => handle.get_webview_window("main").map(|w| { let _ = w.maximize(); }),
        "unmaximize" => handle.get_webview_window("main").map(|w| { let _ = w.unmaximize(); }),
        "toggle_maximize" => handle.get_webview_window("main").map(|w| {
            let _ = if w.is_maximized().unwrap_or(false) { w.unmaximize() } else { w.maximize() };
        }),
        "drag" => handle.get_webview_window("main").map(|w| { let _ = w.start_dragging(); }),
        "close" => handle.get_webview_window("main").map(|w| { let _ = w.close(); }),
        _ => None,
    };
    json_res(StatusCode::OK, json!({ "ok": result.is_some() }))
}

// ---------------------------------------------------------------
// 单实例锁（右键「用度曲转换」/ 度曲开着时再次双击 → 文件交给已在运行的实例）
// ---------------------------------------------------------------
// 把 127.0.0.1 上的几个固定端口当作"实例锁"，按顺序尝试：
//   bind 成功 → 本实例是主实例，在这个端口上接收其它实例的转交；
//   bind 失败 → 端口被占，尝试握手：对方是度曲就把文件交给它然后退出；
//               握手不成立（被别的程序占用 / 对方正在退出）→ 换下一个端口当锁。
// 用 bind 而不是"随机端口 + 写端口文件"：bind 是系统级的原子操作，
// 多个进程同时启动时有且只有一个能绑上，不会出现两个主实例。
//
// 握手协议（文本行 + 小端长度）：
//   后来的进程                          主实例
//   ── "DUQV/1\n" ─────────────────▶  │ 口令不符 → 直接断开
//   ◀───────────────────── "OK <pid>\n"
//   AllowSetForegroundWindow(pid)      ← 把"允许切到前台"的权利交给主实例
//   ── 消息 id（u32 长度 + utf8）──▶
//   ── 文件数 u32 + N ×（u32 长度 + utf8）──▶
//   ◀──────────────────────────  "ACK\n"

/// 实例锁端口（仅本机回环，按顺序尝试；避开 Windows 动态端口段 49152+）
const LOCK_PORTS: [u16; 4] = [47231, 47233, 47235, 47237];
const LOCK_MAGIC: &str = "DUQV/1";

pub enum Lock {
    /// 本实例是主实例（携带已绑定的监听器，负责接收其它实例的转交）
    Primary(TcpListener),
    /// 已有度曲在运行，文件已交给它，本进程应直接退出
    Forwarded,
    /// 锁端口全被别的程序占用：放弃转发能力，独立运行
    Standalone,
}

/// 命令行传入的文件（右键菜单命令: DuQV.exe "%1"）
pub fn collect_file_args() -> Vec<String> {
    std::env::args_os()
        .skip(1)
        .filter_map(|a| a.into_string().ok())
        .filter(|a| !a.starts_with('-') && Path::new(a).is_file())
        .collect()
}

fn io_err(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
}

fn put_str(buf: &mut Vec<u8>, s: &str) {
    buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
    buf.extend_from_slice(s.as_bytes());
}

fn read_str(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > 1_000_000 { return Err(io_err("too long")); }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf)?;
    String::from_utf8(buf).map_err(|_| io_err("not utf8"))
}

/// 读一行（以 \n 结束，最多 64 字节），返回不含换行的内容
fn read_line(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut line = Vec::new();
    loop {
        let mut b = [0u8; 1];
        stream.read_exact(&mut b)?;
        if b[0] == b'\n' { break; }
        line.push(b[0]);
        if line.len() > 64 { return Err(io_err("line too long")); }
    }
    String::from_utf8(line).map_err(|_| io_err("not utf8"))
}

/// 让指定进程有权限把窗口切到前台。
/// Windows 默认不允许后台程序抢前台：主实例不是资源管理器直接启动的，
/// 没有这一步，右键转交文件时窗口只会在任务栏闪烁、不会弹到最前。
/// "后来启动的进程"是资源管理器启动的，自带这个权利，转交给主实例后自己退出。
#[cfg(windows)]
fn allow_foreground(pid: u32) {
    #[link(name = "user32")]
    extern "system" {
        fn AllowSetForegroundWindow(dw_process_id: u32) -> i32;
    }
    // SAFETY: 纯 Win32 调用，仅传一个进程号；没有权限时系统直接返回 0，无副作用。
    unsafe { AllowSetForegroundWindow(pid); }
}
#[cfg(not(windows))]
fn allow_foreground(_pid: u32) {}

/// 向 port 上的监听方转交文件。true = 对方是度曲且已接收；false = 对方不是度曲或没响应。
fn try_forward(port: u16, files: &[String]) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(600)) else { return false };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1200)));
    if stream.write_all(format!("{LOCK_MAGIC}\n").as_bytes()).is_err() { return false; }
    // 对方回 "OK <pid>" 才说明是度曲；被别的程序占着端口时不会这样回
    let Ok(reply) = read_line(&mut stream) else { return false };
    let Some(pid) = reply.strip_prefix("OK ").and_then(|s| s.parse::<u32>().ok()) else { return false };
    allow_foreground(pid);

    let mut msg = Vec::new();
    put_str(&mut msg, &uuid::Uuid::new_v4().simple().to_string()); // 消息 id：主实例据此去重
    msg.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for f in files { put_str(&mut msg, f); }
    if stream.write_all(&msg).is_err() { return false; }
    // 等到 ACK = 确认送达。等超时（对方没及时回，但连接还在）也按送达处理并退出：
    // 否则会继续去绑下一个端口，结果是冒出第二个主实例。
    match read_line(&mut stream) {
        Ok(r) => r == "ACK",
        Err(e) => matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut),
    }
}

/// 主实例侧处理一条转交连接：校验口令 → 回本进程 pid → 读消息 id 与文件列表 → 回 ACK。
/// Ok(None) = 口令不符（不是度曲）。
fn handle_lock_conn(stream: &mut TcpStream) -> std::io::Result<Option<(String, Vec<String>)>> {
    if read_line(stream)? != LOCK_MAGIC { return Ok(None); }
    stream.write_all(format!("OK {}\n", std::process::id()).as_bytes())?;
    let msg_id = read_str(stream)?;
    let mut n = [0u8; 4];
    stream.read_exact(&mut n)?;
    let mut files = Vec::new();
    for _ in 0..u32::from_le_bytes(n).min(10_000) {
        files.push(read_str(stream)?);
    }
    stream.write_all(b"ACK\n")?;
    Ok(Some((msg_id, files)))
}

/// 在一个锁端口上监听；每条连接单独开线程处理，互不阻塞
fn lock_listen(listener: TcpListener, state: Arc<AppState>, held: Arc<std::sync::Mutex<Vec<u16>>>) {
    if let Ok(mut v) = held.lock() {
        if let Ok(a) = listener.local_addr() { v.push(a.port()); }
    }
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            let st = state.clone();
            std::thread::spawn(move || {
                if let Ok(Some((msg_id, files))) = handle_lock_conn(&mut stream) {
                    tauri::async_runtime::spawn(async move { st.receive_files(&msg_id, files).await; });
                }
            });
        }
    });
}

/// 主实例：开始接收其它实例的转交
pub fn start_lock_server(listener: TcpListener, state: Arc<AppState>) {
    let held = Arc::new(std::sync::Mutex::new(Vec::new()));
    lock_listen(listener, state.clone(), held.clone());
    // 补绑：如果本实例是因为前面的端口被占（比如上一个度曲正好在退出）才当上主实例的，
    // 那些端口之后可能空出来。定期补绑，保证后来的进程无论探到哪个端口都能找到本实例。
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(3));
        let held_now = held.lock().map(|v| v.clone()).unwrap_or_default();
        for port in LOCK_PORTS {
            if held_now.contains(&port) { continue; }
            if let Ok(l) = TcpListener::bind(("127.0.0.1", port)) {
                lock_listen(l, state.clone(), held.clone());
            }
        }
    });
}

/// 取得单实例锁。必须在建 AppState 之前调用：后来的进程不碰 cache/data，交出文件就退出。
pub fn acquire_single_instance(files: &[String]) -> Lock {
    for port in LOCK_PORTS {
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
            return Lock::Primary(listener);
        }
        if try_forward(port, files) {
            return Lock::Forwarded;
        }
    }
    Lock::Standalone
}

/// 事件长轮询：since=已领取到的事件序号。有新事件立即返回；没有则最多挂起 25 秒后返回空，前端随即重发。
async fn api_events(State(state): State<St>, Query(q): Query<HashMap<String, String>>) -> Response {
    let since: u64 = q.get("since").and_then(|s| s.parse().ok()).unwrap_or(0);
    loop {
        // 每一轮都新建等待句柄：Notified 被唤醒一次后就"完成"了，之后再 poll 永远立刻就绪
        // （tokio 文档：This future is fused），复用它会在被唤醒过一次之后变成空转、永不返回。
        let notified = state.events_notify.notified();
        tokio::pin!(notified);
        // 先注册"等待者"再去查队列：Notified 要被启用过一次才算在等，
        // 否则"查完队列 → 开始等"之间到的事件不会唤醒本次请求（只能等超时）。
        notified.as_mut().enable();

        let pending = {
            let ev = state.events.lock().await;
            let latest = ev.base + ev.list.len() as u64;
            if latest > since {
                let start = since.saturating_sub(ev.base).min(ev.list.len() as u64) as usize;
                let events: Vec<Value> = ev.list[start..].iter()
                    .map(|(name, data)| json!({ "name": name, "data": data }))
                    .collect();
                Some(json!({ "next": latest, "events": events }))
            } else {
                None
            }
        };
        if let Some(v) = pending { return json_res(StatusCode::OK, v); }
        if tokio::time::timeout(Duration::from_secs(25), &mut notified).await.is_err() {
            return json_res(StatusCode::OK, json!({ "next": since, "events": [] }));
        }
    }
}

// ---------------------------------------------------------------
// 服务启动
// ---------------------------------------------------------------
pub fn serve(state: Arc<AppState>) -> std::io::Result<u16> {
    // 日志文件（便于排查；位于程序目录 data/ 内）
    let log_path = state.data_dir.join("server.log");
    let mut log = std::fs::File::create(&log_path).unwrap_or_else(|_| {
        // 兜底：写系统临时目录
        std::fs::File::create(std::env::temp_dir().join("duqv-server.log")).unwrap()
    });
    use std::io::Write;
    let _ = writeln!(log, "[{}] 度曲服务启动", chrono_like_now());

    let www = state.www.clone();
    let caps_state = state.clone();
    tauri::async_runtime::spawn(async move {
        detect_caps(&caps_state).await;
    });

    let app = Router::new()
        .route("/api/status", get(api_status))
        .route("/api/capabilities", get(api_caps))
        .route("/api/settings", get(api_settings).post(api_settings))
        .route("/api/rightclick", get(api_rightclick))
        .route("/api/open", get(api_open))
        .route("/api/progress", get(api_progress))
        .route("/api/result", get(api_result))
        .route("/api/convert", post(api_convert))
        .route("/api/upload", post(api_upload))
        .route("/api/start", post(api_start))
        .route("/api/jobs", get(api_jobs))
        .route("/api/discard", get(api_discard))
        .route("/api/events", get(api_events))
        .route("/api/window", get(api_window))
        .fallback_service(ServeDir::new(&www))
        .with_state(state);

    // 绑定 127.0.0.1 随机端口，仅本机回环
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let _ = writeln!(log, "[{}] 已绑定端口 {port}", chrono_like_now());

    // 注意：from_std 必须在 tokio runtime 内执行，故放在 spawn 中
    tauri::async_runtime::spawn(async move {
        match tokio::net::TcpListener::from_std(listener) {
            Ok(l) => {
                if let Err(e) = axum::serve(l, app).await {
                    eprintln!("本地服务退出: {e}");
                }
            }
            Err(e) => eprintln!("本地服务启动失败: {e}"),
        }
    });

    Ok(port)
}

/// 简易时间戳（避免引入 chrono 依赖）
fn chrono_like_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    format!("t{secs}")
}
