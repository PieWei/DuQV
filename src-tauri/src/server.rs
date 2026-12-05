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
//   GET  /api/engine        转码引擎状态：当前用的哪个 ffmpeg、来源、版本、候选列表、下载进度
//   POST /api/engine/download  下载 FFmpeg（source=gyan|btbn，默认 gyan；失败自动换另一个源）
//   GET  /api/engine/progress 下载进度（前端定时轮询）
//   POST /api/engine/cancel    取消下载
//   POST /api/engine/scan      重新查找本机的 FFmpeg
//   其他 -> 静态文件 www/
// 另含：FFmpeg 自动获取（自带 → 系统已有的 → 下载）、单实例锁（acquire_single_instance）、
//       右键菜单注册表、子进程隐藏命令行窗口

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
    hide_console_std(&mut cmd);
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

/// 同 hide_console()，用于同步的 std::process::Command（reg / tar / powershell / 校验用 ffmpeg）
fn hide_console_std(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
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
    /// 转码引擎：当前使用的 ffmpeg.exe 及其来源（找不到时 path=None，由前端提示下载）
    pub ffmpeg: Mutex<Engine>,
    /// FFmpeg 下载进度（下载在独立线程里跑，这里只做短暂的同步读写）
    pub dl: std::sync::Mutex<DlProgress>,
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

/// 转码引擎的当前状态
#[derive(Clone, Default)]
pub struct Engine {
    /// 当前使用的 ffmpeg.exe；None = 没找到
    pub path: Option<PathBuf>,
    /// bundled=度曲目录自带（含下载的） / system=系统里已有的 / none=未找到
    pub source: String,
    /// `ffmpeg -version` 输出的第一行
    pub version: String,
    /// 探测到的候选（自带在前），供引擎面板展示
    pub candidates: Vec<Candidate>,
    /// 首次探测是否已完成
    pub scanned: bool,
}

/// 一个候选的 ffmpeg.exe
#[derive(Clone)]
pub struct Candidate {
    pub path: PathBuf,
    pub source: &'static str,
}

/// FFmpeg 下载进度（下载在独立线程里跑，这里只做短暂的同步读写）
#[derive(Default)]
pub struct DlProgress {
    pub active: bool,
    /// 当前在用的下载源 id（gyan / btbn）
    pub source: String,
    /// 阶段文案：准备中 / 连接中 / 正在下载 / 解压中 / 校验中 / 完成 / 失败 / 已取消
    pub stage: String,
    pub received: u64,
    pub total: u64,
    pub error: Option<String>,
    pub cancel: Arc<AtomicBool>,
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

    /// 当前使用的 ffmpeg.exe；没有可用引擎时为 None
    async fn ffmpeg_path(&self) -> Option<PathBuf> {
        self.ffmpeg.lock().await.path.clone()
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
        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::create_dir_all(&cache_dir);
        clean_stale_cache(&cache_dir);
        // 上次替换 ffmpeg 时若旧文件被占用，会留下 ffmpeg.exe.old；现在进程已重启，可以清掉
        let _ = std::fs::remove_file(root.join("ffmpeg.exe.old"));
        // 并发数 = CPU 逻辑核数，上限 4（音视频编码多为单线程，并发几乎线性提速）
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let concurrency = cores.clamp(1, MAX_PARALLEL as usize);
        let candidates = find_ffmpeg_candidates(&root);
        Self {
            root,
            www,
            ffmpeg: Mutex::new(Engine { candidates, ..Default::default() }),
            dl: std::sync::Mutex::new(DlProgress::default()),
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

    /// 正在转码中（已开始且还没有结果 / 报错）。
    /// 注意不能只看 started：它是"已开始"的意思，转完也不会复位，
    /// 否则转码过一次之后"下载引擎"会一直被当成"有文件正在转换"而拒绝（409）。
    async fn is_running(&self) -> bool {
        self.started.load(Ordering::Relaxed)
            && self.result.lock().await.is_none()
            && self.error.lock().await.is_none()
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

/// 按 ffmpeg 的 -encoders / -muxers 输出，判断各目标格式能否转换
fn compute_caps(enc_names: &HashSet<String>, mux_names: &HashSet<String>) -> HashMap<String, bool> {
    let mut caps = HashMap::new();
    for (id, t) in IMAGE_TARGETS.iter().chain(MEDIA_TARGETS.iter()).chain(SUBTITLE_TARGETS.iter()) {
        let ok_enc = t.req_enc.iter().all(|n| enc_names.contains(*n));
        let ok_mux = t.req_mux.iter().all(|n| mux_names.contains(*n));
        caps.insert(id.to_string(), ok_enc && ok_mux);
    }
    caps
}

/// 探测转码引擎：按候选顺序（自带 → 系统已有的）逐个试跑，第一个能跑且有编码器的胜出。
/// 启动时、手动"重新查找"、下载完成后各调用一次；结束后唤醒在 /api/capabilities 上等待的请求。
async fn init_engine(state: &Arc<AppState>) {
    let candidates = state.ffmpeg.lock().await.candidates.clone();
    let mut chosen: Option<(PathBuf, &'static str, String)> = None;
    let mut caps = HashMap::new();
    for c in &candidates {
        let ver = run_capture(&c.path, &["-version"]).await;
        let enc = run_capture(&c.path, &["-encoders"]).await;
        let mux = run_capture(&c.path, &["-muxers"]).await;
        let enc_names = parse_names(&enc);
        // 跑不起来、或是个缺编码器的残缺版 → 换下一个候选
        if ver.is_empty() || enc_names.is_empty() { continue; }
        caps = compute_caps(&enc_names, &parse_names(&mux));
        chosen = Some((c.path.clone(), c.source, ver.lines().next().unwrap_or("").trim().to_string()));
        break;
    }
    {
        let mut e = state.ffmpeg.lock().await;
        match chosen {
            Some((p, s, v)) => { e.path = Some(p); e.source = s.to_string(); e.version = v; }
            None => { e.path = None; e.source = "none".into(); e.version.clear(); }
        }
        e.scanned = true;
    }
    *state.caps.lock().await = caps;
    state.caps_done.notify_waiters();
}

fn clean_stale_cache(cache_dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            // fmtconv-* = 上次没来得及清的转换临时目录；ffmpeg-dl.* = 上次没下完的 FFmpeg 安装包
            if name.starts_with("fmtconv-") || name.starts_with("ffmpeg-dl.") {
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
    let Some(ffmpeg) = state.ffmpeg_path().await else {
        set_error(job, "没有可用的 FFmpeg，请先在「引擎」里下载").await;
        return false;
    };
    let mut args = vec!["-y".to_string(), "-i".into(), job.input.to_string_lossy().into_owned(), "-progress".into(), "pipe:1".into(), "-nostats".into()];
    if t.kind == "image" {
        args.extend(image_output_args(0, target_id, t, opts));
    } else {
        args.extend(t.args.iter().map(|s| s.to_string()));
    }
    args.push(output.to_string_lossy().into_owned());

    let (code, stderr) = spawn_ffmpeg(&ffmpeg, &args, Some(job.clone())).await;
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
    let Some(ffmpeg) = state.ffmpeg_path().await else {
        for it in &items { set_error(&it.job, "没有可用的 FFmpeg，请先在「引擎」里下载").await; }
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
        let (code, _stderr) = spawn_ffmpeg(&ffmpeg, &args, None).await;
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
    let ffmpeg_ok = state.ffmpeg.lock().await.path.is_some();
    json_res(StatusCode::OK, json!({
        "ok": true, "app": APP_NAME,
        "ffmpeg": ffmpeg_ok,
        "rightclick": is_rightclick_enabled()
    }))
}

async fn api_caps(State(state): State<St>) -> Response {
    // 等引擎探测完成（通常 <1s，最多等 3 秒）。没有可用引擎时 caps 为空、ready=false，前端据此提示下载，
    // 下载完成后前端会重新请求。每轮等待都新建句柄并先 enable（Notified 是 fused 的，见 /api/events 处的说明）。
    loop {
        let notified = state.caps_done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let scanned = state.ffmpeg.lock().await.scanned;
        if scanned || tokio::time::timeout(Duration::from_secs(3), &mut notified).await.is_ok() { break; }
    }
    let caps = state.caps.lock().await.clone();
    let ready = state.ffmpeg.lock().await.path.is_some();
    json_res(StatusCode::OK, json!({ "caps": caps, "ready": ready }))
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
        if job.started.load(Ordering::Relaxed) || job.result.lock().await.is_some() || job.error.lock().await.is_some() {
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

// ---------------------------------------------------------------
// 转码引擎接口
// ---------------------------------------------------------------
async fn api_engine(State(state): State<St>) -> Response {
    let e = state.ffmpeg.lock().await.clone();
    let dl = state.dl.lock().map(|d| dl_snapshot(&d)).unwrap_or_else(|_| json!({ "active": false, "stage": "" }));
    json_res(StatusCode::OK, json!({
        "path": e.path,
        "source": e.source,
        "version": e.version,
        "scanned": e.scanned,
        "candidates": e.candidates.iter().map(|c| json!({ "path": c.path, "source": c.source })).collect::<Vec<_>>(),
        "dl": dl,
        "sources": SOURCES.iter().map(|s| json!({ "id": s.id, "name": s.name, "size": s.size })).collect::<Vec<_>>(),
    }))
}

/// 开始下载 FFmpeg。转码进行中不允许：替换 ffmpeg.exe 会因文件被占用而失败。
async fn api_engine_download(State(state): State<St>, Query(q): Query<HashMap<String, String>>) -> Response {
    let prefer = q.get("source").cloned().unwrap_or_else(|| "gyan".into());
    if !SOURCES.iter().any(|s| s.id == prefer) {
        return json_res(StatusCode::BAD_REQUEST, json!({ "error": format!("未知下载源: {prefer}") }));
    }
        let mut running = false;
        for j in state.jobs.lock().await.values() {
            if j.is_running().await { running = true; break; }
        }
    if running {
        return json_res(StatusCode::CONFLICT, json!({ "error": "有文件正在转换，请等转换结束后再下载" }));
    }
    {
        let mut d = match state.dl.lock() {
            Ok(d) => d,
            Err(_) => return json_res(StatusCode::INTERNAL_SERVER_ERROR, json!({ "error": "下载状态不可用" })),
        };
        if d.active {
            return json_res(StatusCode::CONFLICT, json!({ "error": "已有下载正在进行" }));
        }
        *d = DlProgress { active: true, source: prefer.clone(), stage: "准备中".into(), ..Default::default() };
    }
    let st = state.clone();
    let prefer2 = prefer.clone();
    std::thread::spawn(move || run_download(st, prefer2));
    json_res(StatusCode::OK, json!({ "ok": true, "source": prefer }))
}

async fn api_engine_progress(State(state): State<St>) -> Response {
    let v = state.dl.lock().map(|d| dl_snapshot(&d)).unwrap_or_else(|_| json!({ "active": false }));
    json_res(StatusCode::OK, v)
}

async fn api_engine_cancel(State(state): State<St>) -> Response {
    if let Ok(d) = state.dl.lock() {
        d.cancel.store(true, Ordering::Relaxed);
    }
    json_res(StatusCode::OK, json!({ "ok": true }))
}

/// 重新查找本机的 FFmpeg（用户手动装了 ffmpeg 后点"重新查找"）
async fn api_engine_scan(State(state): State<St>) -> Response {
    {
        let mut e = state.ffmpeg.lock().await;
        e.candidates = find_ffmpeg_candidates(&state.root);
        e.scanned = false;
    }
    let st = state.clone();
    tauri::async_runtime::spawn(async move { init_engine(&st).await; });
    json_res(StatusCode::OK, json!({ "ok": true }))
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
// FFmpeg 自动获取
// ---------------------------------------------------------------
// 查找顺序：① 度曲目录自带的 ffmpeg.exe（随包分发的，或之前下载的）
//          → ② 系统里已有的（PATH、常见安装位置）
//          → ③ 都没有才提示下载。
// 自带优先是因为不同构建自带的编码器不同：系统里那份若是个精简版，会缺格式。
// 下载：在独立线程里用系统自带的 WinHTTP（支持系统代理、断点续传），不弹命令行窗口；
//       默认从 gyan.dev 下载 7z 版（比 zip 小三分之二），失败自动换 BtbN 的 zip。

/// 一个下载源
struct Source {
    id: &'static str,
    name: &'static str,
    url: &'static str,
    /// 压缩包扩展名（下载到 cache/ffmpeg-dl.<ext>，断点续传时接着写）
    ext: &'static str,
    size: &'static str,
}

const SOURCES: [Source; 2] = [
    // 稳定版的固定别名，每次发版自动指向最新版本
    Source { id: "gyan", name: "gyan.dev 稳定版", url: "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.7z", ext: "7z", size: "约 35 MB" },
    Source { id: "btbn", name: "BtbN（GitHub）", url: "https://github.com/BtbN/FFmpeg-Builds/releases/latest/download/ffmpeg-master-latest-win64-gpl.zip", ext: "zip", size: "约 200 MB" },
];

fn same_path(a: &Path, b: &Path) -> bool {
    // Windows 文件名不区分大小写
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// 探测本机的候选 ffmpeg.exe，自带在前、系统里的在后
fn find_ffmpeg_candidates(root: &Path) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut push = |p: PathBuf, s: &'static str| {
        // scoop / winget 的入口是符号链接，is_file() 会跟随链接判断目标是否存在
        if p.is_file() && !out.iter().any(|c| same_path(&c.path, &p)) {
            out.push(Candidate { path: p, source: s });
        }
    };
    let var = |k: &str| std::env::var_os(k).map(PathBuf::from);

    // ① 自带：程序目录；程序目录不可写时，下载的副本会放在用户目录
    push(root.join("ffmpeg.exe"), "bundled");
    if let Some(la) = var("LOCALAPPDATA") {
        push(la.join("DuQV").join("ffmpeg.exe"), "bundled");
    }
    // ② PATH 里的
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            push(dir.join("ffmpeg.exe"), "system");
        }
    }
    // ② 常见安装位置（手动解压、scoop、chocolatey、winget）
    let mut bases = vec![PathBuf::from(r"C:\ffmpeg")];
    for k in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(p) = var(k) { bases.push(p.join("ffmpeg")); }
    }
    for b in &bases {
        push(b.join("bin").join("ffmpeg.exe"), "system");
        push(b.join("ffmpeg.exe"), "system");
    }
    if let Some(u) = var("USERPROFILE") {
        push(u.join("scoop").join("shims").join("ffmpeg.exe"), "system");
        push(u.join("scoop").join("apps").join("ffmpeg").join("current").join("bin").join("ffmpeg.exe"), "system");
    }
    if let Some(p) = var("ProgramData") { push(p.join("chocolatey").join("bin").join("ffmpeg.exe"), "system"); }
    if let Some(p) = var("ChocolateyInstall") { push(p.join("bin").join("ffmpeg.exe"), "system"); }
    if let Some(la) = var("LOCALAPPDATA") {
        let winget = la.join("Microsoft").join("WinGet");
        push(winget.join("Links").join("ffmpeg.exe"), "system");
        // winget 的包目录名带版本号，需要遍历
        if let Ok(rd) = std::fs::read_dir(winget.join("Packages")) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().to_ascii_lowercase().contains("ffmpeg") {
                    if let Some(exe) = find_file_recursive(&e.path(), "ffmpeg.exe", 4) { push(exe, "system"); }
                }
            }
        }
    }
    out
}

/// 在 dir 下（限 depth 层）找名为 name 的文件
fn find_file_recursive(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    let rd = std::fs::read_dir(dir).ok()?;
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if depth > 0 {
                if let Some(f) = find_file_recursive(&p, name, depth - 1) { return Some(f); }
            }
        } else if e.file_name().to_string_lossy().to_ascii_lowercase() == name {
            return Some(p);
        }
    }
    None
}

fn dl_update(state: &AppState, f: impl FnOnce(&mut DlProgress)) {
    if let Ok(mut p) = state.dl.lock() { f(&mut p); }
}

fn dl_cancelled(state: &AppState) -> bool {
    state.dl.lock().map(|d| d.cancel.load(Ordering::Relaxed)).unwrap_or(false)
}

fn dl_snapshot(p: &DlProgress) -> Value {
    json!({ "active": p.active, "source": p.source, "stage": p.stage, "received": p.received, "total": p.total, "error": p.error })
}

/// 下载并安装 FFmpeg（在独立线程里跑）。失败自动换下一个源；用户取消则停止。
fn run_download(state: Arc<AppState>, prefer: String) {
    let mut order: Vec<&Source> = SOURCES.iter().collect();
    if let Some(i) = order.iter().position(|s| s.id == prefer) {
        order.swap(0, i);
    }
    let mut success = false;
    let mut errs: Vec<String> = Vec::new();
    for src in &order {
        if dl_cancelled(&state) { break; }
        let part = state.cache_dir.join(format!("ffmpeg-dl.{}", src.ext));
        // 上次没下完的接着下（先显示已有大小，让用户看到是续传）
        let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        dl_update(&state, |d| {
            d.source = src.id.into();
            d.received = have;
            d.total = 0;
            d.error = None;
            d.stage = format!("正在连接 {} …（{}）", src.name, src.size);
        });
        let work = state.cache_dir.join("ffmpeg-extract");
        let outcome: Result<(), String> = (|| {
            http_download(&src.url, &part, &|| dl_cancelled(&state), &|received, total| {
                dl_update(&state, |d| { d.received = received; d.total = total; d.stage = format!("正在从 {} 下载", src.name); });
            }).map_err(|e| format!("下载失败：{e}"))?;

            dl_update(&state, |d| d.stage = "正在解压…".into());
            let _ = std::fs::remove_dir_all(&work);
            let _ = std::fs::create_dir_all(&work);
            let exe = extract_ffmpeg(&part, &work)?;

            dl_update(&state, |d| d.stage = "正在校验…".into());
            verify_ffmpeg(&exe)?;

            dl_update(&state, |d| d.stage = "正在安装…".into());
            install_ffmpeg(&state.root, &exe).map_err(|e| format!("安装失败：{e}"))
        })();
        let _ = std::fs::remove_dir_all(&work);
        if dl_cancelled(&state) { break; }
        match outcome {
            Ok(()) => { success = true; break; }
            // 记下这个源为什么失败，换下一个源（都失败时把每个源的原因一并列出来）
            Err(e) => errs.push(format!("{}：{e}", src.name)),
        }
    }
    let last_err = errs.join("；");
    if success {
        for s in &SOURCES { let _ = std::fs::remove_file(state.cache_dir.join(format!("ffmpeg-dl.{}", s.ext))); }
        // 先重新探测、探测完了再报"完成"：界面一看到"完成"就去取格式能力，不能让它拿到旧的空结果。
        // 新装的 ffmpeg.exe 在候选里排最前（自带优先）。
        dl_update(&state, |d| d.stage = "正在启用…".into());
        {
            let mut e = state.ffmpeg.blocking_lock();
            e.candidates = find_ffmpeg_candidates(&state.root);
            e.scanned = false;
        }
        tauri::async_runtime::block_on(init_engine(&state));
    }
    let cancelled = dl_cancelled(&state);
    dl_update(&state, |d| {
        d.active = false;
        d.stage = if success { "完成".into() } else if cancelled { "已取消".into() } else { "失败".into() };
        d.error = if success || cancelled { None } else { Some(last_err.clone()) };
    });
}

/// 校验下载出来的 ffmpeg.exe 能跑、且带有常见编码器（防止拿到残缺 / 损坏的文件）
fn verify_ffmpeg(exe: &Path) -> Result<(), String> {
    let out = run_hidden(exe, &["-hide_banner", "-encoders"]).map_err(|e| format!("下载的 ffmpeg 无法运行：{e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() || parse_names(&text).len() < 20 {
        return Err("下载的 ffmpeg 无法运行或编码器不完整".into());
    }
    Ok(())
}

/// 安装到最终位置。优先装到程序目录（保持便携，与 exe 同目录）；
/// 程序目录不可写（比如放在 Program Files 下）时装到 %LOCALAPPDATA%\DuQV\。
fn install_ffmpeg(root: &Path, exe: &Path) -> std::io::Result<()> {
    let writable = |dir: &Path| {
        let probe = dir.join(".duqv-write-test");
        let ok = std::fs::write(&probe, b"").is_ok();
        let _ = std::fs::remove_file(&probe);
        ok
    };
    let dir = if writable(root) {
        root.to_path_buf()
    } else {
        match std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            Some(la) => {
                let d = la.join("DuQV");
                std::fs::create_dir_all(&d)?;
                d
            }
            // 用户目录环境变量都没有：交回错误
            None => return Err(io_err("程序目录不可写")),
        }
    };
    let final_path = dir.join("ffmpeg.exe");
    let old = dir.join("ffmpeg.exe.old");
    // Windows 上 rename 不能覆盖已存在的文件：先把旧的挪开，新的失败再挪回来
    let had_old = final_path.exists();
    if had_old {
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&final_path, &old)?;
    }
    let moved = move_file(exe, &final_path);
    if let Err(e) = moved {
        if had_old { let _ = std::fs::rename(&old, &final_path); }
        return Err(e);
    }
    let _ = std::fs::remove_file(&old);
    Ok(())
}

/// 移动文件：同盘 rename，跨盘（缓存目录与安装目录在不同盘）退化为复制 + 删除
fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::rename(from, to).is_ok() { return Ok(()); }
    std::fs::copy(from, to).map(|_| ()).and_then(|_| std::fs::remove_file(from))
}

/// 从压缩包里只取出 ffmpeg.exe，返回解压出来的文件路径。
/// 用 Windows 自带的 tar.exe（bsdtar，Win10 1803 起都有）——它认 7z 和 zip；
/// 没有它或读不了时退回 PowerShell 的 Expand-Archive（只认 zip）。
/// 压缩包里的顶层目录名带版本号（如 ffmpeg-9.1-essentials_build/），所以先列目录再按条目名解压。
fn extract_ffmpeg(archive: &Path, work: &Path) -> Result<PathBuf, String> {
    let a = archive.to_string_lossy().into_owned();
    let w = work.to_string_lossy().into_owned();
    let tar = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|r| r.join("System32").join("tar.exe"))
        .filter(|p| p.is_file());
    if let Some(tar) = tar {
        if let Ok(list) = run_hidden(&tar, &["-tf", &a]) {
            // 取路径最短的 ffmpeg.exe 条目
            let text = String::from_utf8_lossy(&list.stdout).into_owned();
            let entry = text.lines()
                .map(str::trim)
                .filter(|l| l.ends_with("ffmpeg.exe"))
                .min_by_key(|l| l.len());
            if let Some(entry) = entry {
                let ok = run_hidden(&tar, &["-xf", &a, "-C", &w, entry]).map(|o| o.status.success()).unwrap_or(false);
                let p = work.join(entry);
                if ok && p.is_file() { return Ok(p); }
            }
        }
    }
    // 回退：PowerShell 解压整个压缩包（慢一些，但系统一定有；只认 zip）
    let ps = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .map(|r| r.join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("powershell.exe"));
    let cmd = format!("Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force", a.replace('\'', "''"), w.replace('\'', "''"));
    let out = run_hidden(&ps, &["-NoProfile", "-NonInteractive", "-Command", &cmd]).map_err(|e| format!("无法启动 PowerShell：{e}"))?;
    if !out.status.success() { return Err("PowerShell 也无法解压".into()); }
    find_file_recursive(work, "ffmpeg.exe", 4).ok_or_else(|| "压缩包里找不到 ffmpeg.exe".into())
}

/// 启动一个控制台程序并等它结束，不弹出命令行窗口，收集标准输出
fn run_hidden(prog: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut cmd = std::process::Command::new(prog);
    hide_console_std(&mut cmd);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::null()).output()
}

// WinHTTP 常见错误码 → 给人看的说明
#[cfg(windows)]
fn winhttp_hint(code: i32) -> Option<&'static str> {
    Some(match code {
        12002 => "连接超时（网络不稳定，或该下载源当前访问不了）",
        12007 => "域名解析失败（检查网络是否正常，或 DNS / 代理设置）",
        12029 => "无法连接到服务器（检查网络，或代理 / VPN 是否可用）",
        12030 => "连接被中断（网络不稳定，可以重试，会接着上次继续下载）",
        12037 | 12038 | 12045 | 12169 | 12175 => "证书校验失败（检查系统时间是否正确，或是否有软件在拦截 HTTPS）",
        12044 => "服务器要求客户端证书",
        _ => return None,
    })
}

// WinHTTP 下载（Windows 自带的 HTTP 客户端，支持 HTTPS、断点续传）。
// 用它的原因：不引入第三方网络库（exe 体积不增加）。
// 代理：环境变量里有配置就用环境变量，否则跟随系统代理设置（老系统跟随不了则直连）。
#[cfg(windows)]
fn http_download(url: &str, dest: &Path, cancelled: &dyn Fn() -> bool, progress: &dyn Fn(u64, u64)) -> std::io::Result<()> {
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    type H = *mut c_void;
    const ACCESS_DEFAULT_PROXY: u32 = 0;
    // 跟随系统代理设置（Windows 设置 / 浏览器里配的那个，Clash 等工具开代理时靠它）
    const ACCESS_AUTOMATIC_PROXY: u32 = 4;
    const ACCESS_NAMED_PROXY: u32 = 3;
    const FLAG_SECURE: u32 = 0x0080_0000;
    const QUERY_CONTENT_LENGTH: u32 = 5;
    const QUERY_STATUS_CODE: u32 = 19;
    const QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

    #[repr(C)]
    struct UrlComponents {
        struct_size: u32,
        scheme: *mut u16,
        scheme_len: u32,
        n_scheme: i32,
        host: *mut u16,
        host_len: u32,
        port: u16,
        user: *mut u16,
        user_len: u32,
        password: *mut u16,
        password_len: u32,
        path: *mut u16,
        path_len: u32,
        extra: *mut u16,
        extra_len: u32,
    }

    #[link(name = "winhttp")]
    extern "system" {
        fn WinHttpOpen(agent: *const u16, access: u32, proxy: *const u16, bypass: *const u16, flags: u32) -> H;
        fn WinHttpSetTimeouts(h: H, resolve: i32, connect: i32, send: i32, receive: i32) -> i32;
        fn WinHttpCrackUrl(url: *const u16, len: u32, flags: u32, parts: *mut UrlComponents) -> i32;
        fn WinHttpConnect(session: H, host: *const u16, port: u16, reserved: u32) -> H;
        fn WinHttpOpenRequest(conn: H, verb: *const u16, object: *const u16, version: *const u16, referrer: *const u16, accept: *const *const u16, flags: u32) -> H;
        fn WinHttpSendRequest(req: H, headers: *const u16, headers_len: u32, optional: *mut c_void, optional_len: u32, total: u32, context: usize) -> i32;
        fn WinHttpReceiveResponse(req: H, reserved: *mut c_void) -> i32;
        fn WinHttpQueryHeaders(req: H, level: u32, name: *const u16, buffer: *mut c_void, len: *mut u32, index: *mut u32) -> i32;
        fn WinHttpReadData(req: H, buffer: *mut c_void, to_read: u32, read: *mut u32) -> i32;
        fn WinHttpCloseHandle(h: H) -> i32;
    }

    struct Own(H);
    impl Drop for Own {
        fn drop(&mut self) { unsafe { WinHttpCloseHandle(self.0); } }
    }
    fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() }
    // 哪一步失败直接写进错误信息（用户看到的不再只是一个错误码）
    fn step_err(step: &str) -> std::io::Error {
        let e = std::io::Error::last_os_error();
        let msg = match e.raw_os_error() {
            None => step.to_string(),
            // WinHTTP 的错误码系统没有自带文字说明，常见的几种翻译成人话
            Some(c) => match winhttp_hint(c) {
                Some(h) => format!("{step}：{h}"),
                None => format!("{step}（{e}）"),
            },
        };
        std::io::Error::new(e.kind(), msg)
    }
    macro_rules! try_step {
        ($r:expr, $step:expr) => { if $r == 0 { return Err(step_err($step)); } };
    }
    let p = |v: &[u16]| if v.is_empty() { null() } else { v.as_ptr() };

    // 代理：优先用环境变量里显式配置的，否则跟随系统代理设置（跟随不了再退到直连）
    let env_proxy = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "HTTP_PROXY", "http_proxy"].iter()
        .find_map(|k| std::env::var(k).ok())
        .filter(|s| !s.is_empty());
    let (access, proxy, bypass) = match env_proxy {
        Some(u) => {
            // "http://host:port[/]" → "http=host:port;https=host:port"（WinHTTP 命名代理的写法）
            let hp = u.split("://").nth(1).unwrap_or(u.as_str()).trim_end_matches('/').to_string();
            (ACCESS_NAMED_PROXY, wide(&format!("http={hp};https={hp}")), wide("<local>"))
        }
        None => (ACCESS_AUTOMATIC_PROXY, Vec::new(), Vec::new()),
    };

    let wurl = wide(url);
    // 注意：WinHttpCrackUrl 在指针为空时并不会把"所需长度"填回来（实测各长度都是 0），
    // 所以要先按整条 URL 的长度分配缓冲，一次调用直接拿到内容。
    let cap = wurl.len() as u32 - 1; // 各段的缓冲区可容纳字符数（不含结尾 0）
    let mut host = vec![0u16; wurl.len()];
    let mut path = vec![0u16; wurl.len()];
    let mut extra = vec![0u16; wurl.len()];
    let mut parts = UrlComponents {
        struct_size: std::mem::size_of::<UrlComponents>() as u32,
        scheme: null_mut(), scheme_len: 0, n_scheme: 0,
        host: host.as_mut_ptr(), host_len: cap, port: 0,
        user: null_mut(), user_len: 0,
        password: null_mut(), password_len: 0,
        path: path.as_mut_ptr(), path_len: cap,
        extra: extra.as_mut_ptr(), extra_len: cap,
    };
    unsafe {
    try_step!(WinHttpCrackUrl(wurl.as_ptr(), 0, 0, &mut parts), "下载地址无法解析");
    let to_s = |v: &[u16]| String::from_utf16_lossy(&v[..v.iter().position(|&c| c == 0).unwrap_or(v.len())]);
    let object = wide(&format!("{}{}", to_s(&path), to_s(&extra)));
    let port = parts.port;
    let secure = parts.n_scheme == 2; // INTERNET_SCHEME_HTTPS

    let agent = wide("DuQV/0.1");
    let mut session = Own(WinHttpOpen(agent.as_ptr(), access, p(&proxy), p(&bypass), 0));
    // 老系统不认 AUTOMATIC：退到默认方式再试一次
    if session.0.is_null() && access == ACCESS_AUTOMATIC_PROXY {
        session = Own(WinHttpOpen(agent.as_ptr(), ACCESS_DEFAULT_PROXY, null(), null(), 0));
    }
    if session.0.is_null() { return Err(step_err("无法初始化网络组件")); }
    // 解析 10 秒 / 连接 15 秒 / 发送 30 秒 / 接收 60 秒（接收超时按"单次读"计：长时间没有新数据才算卡死）
    WinHttpSetTimeouts(session.0, 10_000, 15_000, 30_000, 60_000);
    let conn = Own(WinHttpConnect(session.0, host.as_ptr(), port, 0));
    if conn.0.is_null() { return Err(step_err("无法建立连接")); }
    let verb = wide("GET");
    let req = Own(WinHttpOpenRequest(conn.0, verb.as_ptr(), object.as_ptr(), null(), null(), null(), if secure { FLAG_SECURE } else { 0 }));
    if req.0.is_null() { return Err(step_err("无法创建请求")); }

    // 断点续传：已有未下完的文件时请求剩余部分
    let resume = std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    let range = if resume > 0 { wide(&format!("Range: bytes={resume}-\r\n")) } else { Vec::new() };
    try_step!(WinHttpSendRequest(req.0, p(&range), range.len().saturating_sub(1) as u32, null_mut(), 0, 0, 0), "发送请求失败");
    try_step!(WinHttpReceiveResponse(req.0, null_mut()), "连接超时或被拒绝");

    let mut status: u32 = 0;
    let mut n: u32 = 4;
    WinHttpQueryHeaders(req.0, QUERY_STATUS_CODE | QUERY_FLAG_NUMBER, null(), &mut status as *mut u32 as *mut c_void, &mut n, null_mut());
    let mut len32: u32 = 0;
    n = 4;
    WinHttpQueryHeaders(req.0, QUERY_CONTENT_LENGTH | QUERY_FLAG_NUMBER, null(), &mut len32 as *mut u32 as *mut c_void, &mut n, null_mut());

    // 缓存文件写不进去（多为缓存目录不可写）
    let open = |append: bool| std::fs::OpenOptions::new().append(append).create(!append).write(!append).truncate(!append).open(dest)
        .map_err(|e| io_err(&format!("无法写入缓存目录 {}：{e}", dest.display())));
    let (mut file, mut received, total) = match status {
        // 续传成功：接着已有文件往后写
        206 => {
            let f = open(true)?;
            (f, resume, resume + len32 as u64)
        }
        // 服务器不支持续传（或本地没有未下完的文件）：从头下
        200 => {
            let f = open(false)?;
            (f, 0u64, len32 as u64)
        }
        // 本地的未下完文件比完整文件还长：删掉重来
        416 if resume > 0 => {
            let _ = std::fs::remove_file(dest);
            return http_download(url, dest, cancelled, progress);
        }
        s => return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("服务器返回 HTTP {s}"))),
    };
    progress(received, total);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancelled() { return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "已取消")); }
        let mut got: u32 = 0;
        try_step!(WinHttpReadData(req.0, buf.as_mut_ptr() as *mut c_void, buf.len() as u32, &mut got), "读取数据失败");
        if got == 0 { break; }
        file.write_all(&buf[..got as usize])?;
        received += got as u64;
        progress(received, total);
    }
    file.flush()?;
    Ok(())
    }
}

#[cfg(not(windows))]
fn http_download(_url: &str, _dest: &Path, _cancelled: &dyn Fn() -> bool, _progress: &dyn Fn(u64, u64)) -> std::io::Result<()> {
    Err(io_err("仅支持 Windows"))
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
        init_engine(&caps_state).await;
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
        .route("/api/engine", get(api_engine))
        .route("/api/engine/download", post(api_engine_download))
        .route("/api/engine/progress", get(api_engine_progress))
        .route("/api/engine/cancel", post(api_engine_cancel))
        .route("/api/engine/scan", post(api_engine_scan))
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
