// 度曲 DuQV · Tauri 入口
// 1. 单实例检查：已有度曲在运行 → 把命令行里的文件交给它，本进程直接退出
// 2. 启动本地 HTTP 服务（axum，仅监听 127.0.0.1）
// 3. 创建无边框原生窗口（decorations: false），加载本地服务页面
// 4. ffmpeg 自动获取：先用自带的，没有再找系统里已有的，都没有才下载（见 server.rs）

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod server;

use std::sync::Arc;

use tauri::{WebviewUrl, WebviewWindowBuilder};

fn main() {
    use server::Lock;

    // 右键菜单命令是 DuQV.exe "%1"。资源管理器对多选文件的右键命令是
    // "每个文件各启动一个进程"，所以这里通常只拿到一个文件，
    // 其余的由单实例锁转交给已经在运行的那个度曲。
    let files = server::collect_file_args();

    // 单实例检查必须放在最前面（AppState::new 之前）：
    // AppState::new 会清理 cache，后启动的进程如果先走到那一步，
    // 会把正在运行的那个实例的转换缓存删掉。
    let lock = server::acquire_single_instance(&files);
    if let Lock::Forwarded = lock {
        return; // 文件已交给正在运行的度曲
    }

    let state = Arc::new(server::AppState::new());
    if let Lock::Primary(listener) = lock {
        server::start_lock_server(listener, state.clone());
        // 自己带来的文件也走同一条通道下发给前端（和别的实例转交来的一致）
        if !files.is_empty() {
            let st = state.clone();
            tauri::async_runtime::spawn(async move { st.receive_files("", files).await; });
        }
    }

    tauri::Builder::default()
        .setup(move |app| {
            // 注入 AppHandle，供窗口控制与"把窗口拉到前台"使用
            state.handle.blocking_lock().replace(app.handle().clone());

            // 启动本地服务，同步拿到端口（阻塞仅在此处，毫秒级）
            let port = server::serve(state.clone())
                .map_err(|e| format!("本地服务启动失败: {e}"))?;
            // shell=tauri 标记告诉前端这是 Tauri 无边框环境（页内标题栏显示窗口按钮）
            let base = format!("http://127.0.0.1:{port}/?shell=tauri");

            // 创建无边框窗口（标题栏由前端页面自己画：一行，左边 logo、右边窗口按钮）。
            // 默认尺寸按"左右两栏一屏放完、不出滚动条"取的。
            let win = WebviewWindowBuilder::new(
                app,
                "main",
                WebviewUrl::External(base.parse().expect("invalid url")),
            )
            .title("度曲")
            .inner_size(1060.0, 720.0)
            .min_inner_size(880.0, 600.0)
            .resizable(true)
            .decorations(false)
            // 关闭 Tauri 原生拖放拦截器：否则 Windows 上网页的 HTML5 drop 事件不会触发，
            // 前端拖拽导入失效（Tauri v2 官方要求：使用 HTML5 拖放必须禁用）。
            .disable_drag_drop_handler()
            .build()?;

            win.set_focus()?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
