#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use asb_core::{
    apply_game_mode_tuning, boost_descendant_processes, create_hardlink_snapshot,
    dedupe_download_path, resolve_download_dir, resolve_portable_data_root,
    restore_latest_snapshot,
};
use asb_server::{spawn_asb_home_server, spawn_local_app_server, spawn_risu_proxy, ProxyState};
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
#[cfg(windows)]
use tao::platform::windows::WindowExtWindows;
use tao::window::{Fullscreen, WindowBuilder};
use tracing::{info, warn};
use wry::{DragDropEvent, WebViewBuilder};
#[cfg(windows)]
use wry::{WebViewBuilderExtWindows, WebViewExtWindows};

const HOME_HTML: &str = include_str!("home.html");
const WARN_HTML: &str = include_str!("warn.html");
const DEFAULT_WALLPAPER: &[u8] = include_bytes!("../assets/wallpaper.jpg");

#[derive(Debug)]
enum UserEvent {
    Navigate(String),
    ProceedExternal(String),
    OpenLocalFile(PathBuf),
    PickFile,
    GoHome,
    SnapshotNow,
    ToggleFullscreen,
    SetFullscreen(bool),
    QueryFullscreen,
    SyncImeFocus {
        force: bool,
    },
    SyncImePosition,
    DownloadDone {
        filename: String,
        dir: String,
        success: bool,
    },
}

enum LaunchTarget {
    Home,
    ProxyUpstream(String),
    LocalHtmlFile(PathBuf),
    DirectUrl(String),
}

struct CliConfig {
    target: LaunchTarget,
    data_dir: Option<PathBuf>,
    download_dir: Option<PathBuf>,
    restore_latest: bool,
    ram_cache_mb: usize,
    vram_mb: usize,
    raster_threads: usize,
    v8_heap_mb: usize,
    debug_port: Option<u16>,
    uncapped_fps: bool,
    use_tsf_ime: bool,
    start_fullscreen: bool,
}

/// Generates an unforgeable 128-bit per-session random IPC token using OS CSPRNG
/// (via `std::collections::hash_map::RandomState` seeded from Windows BCryptGenRandom).
fn generate_ipc_token() -> String {
    let mut h1 = RandomState::new().build_hasher();
    let mut h2 = RandomState::new().build_hasher();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    h1.write_u128(nanos);
    h1.write_u32(std::process::id());
    h2.write_u128(nanos.rotate_left(37));
    h2.write_usize(&h1 as *const _ as usize);
    format!("{:016x}{:016x}", h1.finish(), h2.finish())
}

fn parse_cli() -> CliConfig {
    let mut cfg = CliConfig {
        target: LaunchTarget::Home,
        data_dir: None,
        download_dir: None,
        restore_latest: false,
        ram_cache_mb: 4096,
        vram_mb: 6144,
        raster_threads: 8,
        v8_heap_mb: 16384,
        debug_port: None,
        uncapped_fps: false,
        use_tsf_ime: false,
        start_fullscreen: false,
    };

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--upstream" => {
                if let Some(v) = args.next() {
                    cfg.target = LaunchTarget::ProxyUpstream(v);
                }
            }
            "--url" => {
                if let Some(v) = args.next() {
                    cfg.target = LaunchTarget::DirectUrl(v);
                }
            }
            "--file" => {
                if let Some(v) = args.next() {
                    cfg.target = LaunchTarget::LocalHtmlFile(PathBuf::from(v));
                }
            }
            "--data-dir" => {
                if let Some(v) = args.next() {
                    cfg.data_dir = Some(PathBuf::from(v));
                }
            }
            "--download-dir" => {
                if let Some(v) = args.next() {
                    cfg.download_dir = Some(PathBuf::from(v));
                }
            }
            "--restore-latest" => {
                cfg.restore_latest = true;
            }
            "--ram-mb" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.ram_cache_mb = v;
                }
            }
            "--vram-mb" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.vram_mb = v;
                }
            }
            "--raster-threads" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.raster_threads = v;
                }
            }
            "--v8-heap-mb" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.v8_heap_mb = v;
                }
            }
            "--uncapped" => {
                cfg.uncapped_fps = true;
            }
            "--tsf-ime" => {
                cfg.use_tsf_ime = true;
            }
            "--fullscreen" | "-f" => {
                cfg.start_fullscreen = true;
            }
            "--debug-port" => {
                if let Some(v) = args.next().and_then(|s| s.parse().ok()) {
                    cfg.debug_port = Some(v);
                }
            }
            other if !other.starts_with("--") => {
                if other.starts_with("http://") || other.starts_with("https://") {
                    cfg.target = LaunchTarget::DirectUrl(other.to_string());
                } else {
                    let p = PathBuf::from(other);
                    if p.exists() {
                        cfg.target = LaunchTarget::LocalHtmlFile(p);
                    }
                }
            }
            _ => {}
        }
    }
    cfg
}

fn build_unleashed_chromium_args(cfg: &CliConfig) -> String {
    // Hardened high-performance flag set: keeps Chromium sandbox, Site Isolation,
    // IPC flooding protection, and HTTPS validation intact while unleashing GPU/V8/cache.
    let mut flags = vec![
        "--disable-background-timer-throttling".to_string(),
        "--disable-renderer-backgrounding".to_string(),
        "--disable-backgrounding-occluded-windows".to_string(),
        "--disable-hang-monitor".to_string(),
        "--ignore-gpu-blocklist".to_string(),
        "--force-high-performance-gpu".to_string(),
        "--use-angle=d3d11".to_string(),
        "--enable-gpu-rasterization".to_string(),
        "--enable-zero-copy".to_string(),
        "--enable-oop-rasterization".to_string(),
        "--enable-accelerated-2d-canvas".to_string(),
        "--enable-accelerated-video-decode".to_string(),
        "--enable-gpu-memory-buffer-video-frames".to_string(),
        format!("--force-gpu-mem-available-mb={}", cfg.vram_mb),
        format!("--num-raster-threads={}", cfg.raster_threads),
        "--enable-features=CanvasOopRasterization,ParallelDownloading,VaapiVideoDecoder".to_string(),
        if cfg.use_tsf_ime {
            "--disable-features=CalculateNativeWinOcclusion,IntensiveWakeUpThrottling,TabFreeze,QuickIntensiveWakeUpThrottlingAfterLoading".to_string()
        } else {
            // Disable Chromium's out-of-process TSF IME bridge by default to prevent the
            // Windows 10/11 Korean/CJK floating top-left (0,0) composition box & delayed
            // commit bug in WebView2; Chromium cleanly falls back to inline IMM32.
            "--disable-features=CalculateNativeWinOcclusion,IntensiveWakeUpThrottling,TabFreeze,QuickIntensiveWakeUpThrottlingAfterLoading,TSFImeSupport".to_string()
        },
        format!(
            "--js-flags=\"--max-old-space-size={} --max-semi-space-size=128 --expose-gc\"",
            cfg.v8_heap_mb
        ),
        "--disk-cache-size=4294967296".to_string(),
        "--unlimited-storage".to_string(),
        "--autoplay-policy=no-user-gesture-required".to_string(),
        "--disable-extensions".to_string(),
        "--disable-sync".to_string(),
        "--disable-background-networking".to_string(),
        "--disable-component-update".to_string(),
    ];

    if let Some(port) = cfg.debug_port {
        flags.push(format!("--remote-debugging-port={port}"));
    }

    if cfg.uncapped_fps {
        flags.push("--disable-frame-rate-limit".to_string());
    }

    flags.join(" ")
}

fn resolve_exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn url_encode_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Extracts lowercase host from an `http://` or `https://` URL and reports whether
/// it is a trusted local/LAN host (`localhost`, `127.0.0.1`, `[::1]`).
fn extract_host_and_is_external(url: &str) -> (String, bool) {
    let stripped = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url);
    let authority = stripped.split(['/', '?', '#']).next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_else(|| authority.to_string())
    } else {
        authority
            .split(':')
            .next()
            .unwrap_or(authority)
            .to_ascii_lowercase()
    };
    let is_local = host == "localhost" || host == "127.0.0.1" || host == "[::1]";
    (host, !is_local)
}

#[cfg(windows)]
fn open_html_file_dialog() -> Option<PathBuf> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let filter: Vec<u16> = "Web App / Twine HTML (*.html;*.htm)\0*.html;*.htm\0All Files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title: Vec<u16> = "ASB — 웹앱 / Twine HTML 파일 열기\0".encode_utf16().collect();
    let mut file_buf = vec![0u16; 1024];

    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = file_buf.as_mut_ptr();
    ofn.nMaxFile = file_buf.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok != 0 {
        let len = file_buf.iter().position(|&c| c == 0).unwrap_or(0);
        if len > 0 {
            let s = String::from_utf16_lossy(&file_buf[..len]);
            return Some(PathBuf::from(s));
        }
    }
    None
}

#[cfg(not(windows))]
fn open_html_file_dialog() -> Option<PathBuf> {
    None
}

#[cfg(windows)]
mod win_ime {
    use super::UserEvent;
    use tao::event_loop::EventLoopProxy;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GUITHREADINFO, WM_DESTROY,
        WM_DISPLAYCHANGE, WM_EXITSIZEMOVE, WM_IME_STARTCOMPOSITION,
    };

    const ASB_IME_SUBCLASS_ID: usize = 0x4153_4201;

    unsafe extern "system" fn ime_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        uid_subclass: usize,
        dw_ref_data: usize,
    ) -> LRESULT {
        let proxy_ptr = dw_ref_data as *mut EventLoopProxy<UserEvent>;
        if !proxy_ptr.is_null() {
            match msg {
                WM_IME_STARTCOMPOSITION => {
                    // Outer tao host window should never own an IME composition session;
                    // defer focus immediately into WebView2's inner Chromium HWND.
                    let _ = (*proxy_ptr).send_event(UserEvent::SyncImeFocus { force: true });
                }
                WM_EXITSIZEMOVE | WM_DISPLAYCHANGE => {
                    let _ = (*proxy_ptr).send_event(UserEvent::SyncImePosition);
                }
                WM_DESTROY => {
                    let _ = RemoveWindowSubclass(hwnd, Some(ime_subclass_proc), uid_subclass);
                    drop(Box::from_raw(proxy_ptr));
                    return DefSubclassProc(hwnd, msg, wparam, lparam);
                }
                _ => {}
            }
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }

    pub fn install_subclass(parent_hwnd: isize, proxy: EventLoopProxy<UserEvent>) {
        let boxed = Box::into_raw(Box::new(proxy));
        unsafe {
            let ok = SetWindowSubclass(
                parent_hwnd as HWND,
                Some(ime_subclass_proc),
                ASB_IME_SUBCLASS_ID,
                boxed as usize,
            );
            if ok == 0 {
                drop(Box::from_raw(boxed));
            }
        }
    }

    /// Returns `true` only if ASB is the foreground window AND Win32 keyboard focus is
    /// currently trapped on the outer `tao` / `WRY_WEBVIEW` wrapper rather than inside
    /// Chromium's inner `Chrome_RenderWidgetHostHWND` (so active Korean IME composition
    /// inside the page is never disrupted).
    pub fn should_refocus_webview(parent_hwnd: isize) -> bool {
        unsafe {
            let parent = parent_hwnd as HWND;
            if GetForegroundWindow() != parent {
                return false;
            }
            let mut gui: GUITHREADINFO = std::mem::zeroed();
            gui.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            if GetGUIThreadInfo(0, &mut gui) == 0 {
                return false;
            }
            let focused = gui.hwndFocus;
            if focused.is_null() || focused == parent {
                return true;
            }
            let mut buf = [0u16; 128];
            let len = GetClassNameW(focused, buf.as_mut_ptr(), buf.len() as i32);
            if len <= 0 {
                return true;
            }
            let cls = String::from_utf16_lossy(&buf[..len as usize]);
            if cls.starts_with("Chrome_") {
                return false;
            }
            true
        }
    }
}

struct AsbRouter {
    home_url: String,
    ram_cache_mb: usize,
    log_path: PathBuf,
    home_state: Option<Arc<ProxyState>>,
    static_servers: HashMap<PathBuf, (SocketAddr, Arc<ProxyState>)>,
    proxy_servers: HashMap<String, (SocketAddr, Arc<ProxyState>)>,
    approved_external_hosts: HashSet<String>,
}

impl AsbRouter {
    fn log(&self, level: &str, src: &str, msg: &str) {
        if let Some(ref st) = self.home_state {
            st.push_log(level, src, msg);
        }
    }

    fn all_states(&self) -> Vec<Arc<ProxyState>> {
        let mut out = Vec::new();
        if let Some(ref st) = self.home_state {
            out.push(st.clone());
        }
        for (_, st) in self.static_servers.values() {
            out.push(st.clone());
        }
        for (_, st) in self.proxy_servers.values() {
            out.push(st.clone());
        }
        out
    }

    fn warning_url_for(&self, target_url: &str) -> String {
        let base = self.home_url.trim_end_matches('/');
        format!("{base}/__asb/warn?target={}", url_encode_component(target_url))
    }

    fn resolve_local_file(&mut self, path: &Path) -> String {
        let (root_dir, entry_name) = if path.is_dir() {
            (path.to_path_buf(), "index.html".to_string())
        } else {
            let dir = path
                .parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let fname = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("index.html")
                .to_string();
            (dir, fname)
        };
        let canon_dir = std::fs::canonicalize(&root_dir).unwrap_or(root_dir);

        if let Some((addr, _)) = self.static_servers.get(&canon_dir) {
            return format!("http://{}/{}", addr, url_encode_component(&entry_name));
        }

        match spawn_local_app_server(canon_dir.clone(), self.ram_cache_mb, Some(self.log_path.clone()))
        {
            Ok(srv) => {
                let addr = srv.listen_addr;
                self.log(
                    "INFO",
                    "ROUTER",
                    &format!("Mounted local web app {} -> http://{addr}/", path.display()),
                );
                self.static_servers.insert(canon_dir, (addr, srv.state));
                format!("http://{}/{}", addr, url_encode_component(&entry_name))
            }
            Err(err) => {
                warn!("Local server error: {err}");
                let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
                format!("file:///{}", abs.display().to_string().replace('\\', "/"))
            }
        }
    }

    fn resolve_proxy(&mut self, upstream: &str, suffix_path: &str) -> String {
        if let Some((addr, _)) = self.proxy_servers.get(upstream) {
            return format!("http://{addr}{suffix_path}");
        }
        match spawn_risu_proxy(upstream.to_string(), self.ram_cache_mb, Some(self.log_path.clone()))
        {
            Ok(proxy) => {
                let addr = proxy.listen_addr;
                self.log(
                    "INFO",
                    "ROUTER",
                    &format!("Accelerated proxy http://{addr}/ -> http://{upstream}/"),
                );
                self.proxy_servers
                    .insert(upstream.to_string(), (addr, proxy.state));
                format!("http://{addr}{suffix_path}")
            }
            Err(_) => format!("http://{upstream}{suffix_path}"),
        }
    }

    fn resolve_address_input(&mut self, raw: &str, bypass_warning: bool) -> (String, String) {
        let trimmed = raw.trim().trim_matches('"');
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("asb://home") {
            return (self.home_url.clone(), "ASB".to_string());
        }

        if let Some(rest) = trimmed.strip_prefix("file:///") {
            let p = PathBuf::from(rest.replace('/', "\\"));
            if p.exists() {
                let label = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Local App")
                    .to_string();
                return (self.resolve_local_file(&p), format!("ASB — {label}"));
            }
        }

        let local_candidate = PathBuf::from(trimmed);
        if local_candidate.exists() {
            let label = local_candidate
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Local App")
                .to_string();
            return (
                self.resolve_local_file(&local_candidate),
                format!("ASB — {label}"),
            );
        }

        let lower = trimmed.to_ascii_lowercase();
        for prefix in [
            "http://localhost:7777",
            "http://127.0.0.1:7777",
            "localhost:7777",
            "127.0.0.1:7777",
        ] {
            if lower.starts_with(prefix) {
                let suffix = &trimmed[prefix.len()..];
                let path = if suffix.is_empty() { "/" } else { suffix };
                let url = self.resolve_proxy("127.0.0.1:7777", path);
                return (url, "ASB — localhost:7777".to_string());
            }
        }

        let url = if lower.starts_with("http://") || lower.starts_with("https://") {
            trimmed.to_string()
        } else if lower.starts_with("localhost")
            || lower.starts_with("127.0.0.1")
            || lower.starts_with("192.168.")
            || lower.starts_with("10.")
        {
            format!("http://{trimmed}")
        } else {
            format!("https://{trimmed}")
        };

        let (host, is_external) = extract_host_and_is_external(&url);
        if is_external {
            if bypass_warning {
                self.approved_external_hosts.insert(host.clone());
                self.log(
                    "WARN",
                    "SEC",
                    &format!("User acknowledged external web warning for {host}"),
                );
                return (url, format!("ASB — ⚠ {host}"));
            }
            if !self.approved_external_hosts.contains(&host) {
                self.log(
                    "WARN",
                    "SEC",
                    &format!("Showing external website warning before loading {url}"),
                );
                return (
                    self.warning_url_for(&url),
                    format!("ASB — ⚠ 외부 사이트 경고 ({host})"),
                );
            }
            return (url, format!("ASB — ⚠ {host}"));
        }

        (url, format!("ASB — {trimmed}"))
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cfg = parse_cli();
    let tune = apply_game_mode_tuning();
    let ipc_token = generate_ipc_token();
    let exe_dir = resolve_exe_dir();
    let log_path = exe_dir.join("asb.log");
    let _ = std::fs::write(&log_path, "");

    let (data_root, is_portable) = resolve_portable_data_root(&exe_dir, cfg.data_dir.as_deref());
    let profile_dir = data_root.join("Profile");
    let snapshots_dir = data_root.join("snapshots");
    let download_dir = resolve_download_dir(cfg.download_dir.as_deref());
    let _ = std::fs::create_dir_all(&profile_dir);

    let mut restore_note: Option<String> = None;
    if cfg.restore_latest {
        match restore_latest_snapshot(&profile_dir, &snapshots_dir) {
            Ok(restored) => {
                restore_note = Some(format!(
                    "Restored latest Vault snapshot: {}",
                    restored.display()
                ));
            }
            Err(err) => {
                restore_note = Some(format!("Vault restore skipped: {err}"));
            }
        }
    }

    let (home_url, home_state) = match spawn_asb_home_server(
        HOME_HTML,
        WARN_HTML,
        DEFAULT_WALLPAPER,
        exe_dir.clone(),
        Some(log_path.clone()),
    ) {
        Ok(srv) => {
            srv.state.push_log(
                "INFO",
                "HOST",
                &format!(
                    "ASB OS tuned: {} cores | HighPrio={} | EcoQoS_Off={} | Timer1ms={}",
                    tune.logical_cores,
                    tune.high_priority_applied,
                    tune.eco_qos_disabled,
                    tune.timer_1ms_applied
                ),
            );
            srv.state.push_log(
                "INFO",
                "VAULT",
                &format!(
                    "Profile: {} (portable={}) | Snapshots: {} | Downloads: {}",
                    profile_dir.display(),
                    is_portable,
                    snapshots_dir.display(),
                    download_dir.display()
                ),
            );
            if let Some(note) = restore_note.take() {
                srv.state.push_log("INFO", "VAULT", &note);
            }
            (format!("http://{}/", srv.listen_addr), Some(srv.state))
        }
        Err(err) => {
            warn!("Home server failed: {err}");
            ("about:blank".to_string(), None)
        }
    };

    let mut router = AsbRouter {
        home_url: home_url.clone(),
        ram_cache_mb: cfg.ram_cache_mb,
        log_path: log_path.clone(),
        home_state: home_state.clone(),
        static_servers: HashMap::new(),
        proxy_servers: HashMap::new(),
        approved_external_hosts: HashSet::new(),
    };

    let (initial_url, initial_title) = match &cfg.target {
        LaunchTarget::Home => (home_url.clone(), "ASB".to_string()),
        LaunchTarget::DirectUrl(u) => router.resolve_address_input(u, false),
        LaunchTarget::LocalHtmlFile(p) => {
            let url = router.resolve_local_file(p);
            let label = p.file_name().and_then(|s| s.to_str()).unwrap_or("Local App");
            (url, format!("ASB — {label}"))
        }
        LaunchTarget::ProxyUpstream(u) => {
            let url = router.resolve_proxy(u, "/");
            (url, format!("ASB — {u}"))
        }
    };

    let browser_args = build_unleashed_chromium_args(&cfg);
    router.log("INFO", "ENGINE", &format!("Flags: {browser_args}"));
    std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", &browser_args);

    let active_states = Arc::new(std::sync::Mutex::new(router.all_states()));
    let states_for_booster = active_states.clone();
    std::thread::Builder::new()
        .name("asb-ecoqos-killer".into())
        .spawn(move || loop {
            let boosted = boost_descendant_processes() as u64;
            if let Ok(list) = states_for_booster.lock() {
                for st in list.iter() {
                    st.boosted_pids.store(boosted, Ordering::Relaxed);
                }
            }
            std::thread::sleep(Duration::from_secs(2));
        })
        .ok();

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy_ipc = event_loop.create_proxy();
    let proxy_dnd = event_loop.create_proxy();
    let proxy_dl = event_loop.create_proxy();
    let proxy_ime = event_loop.create_proxy();

    let mut win_builder = WindowBuilder::new()
        .with_title(&initial_title)
        .with_inner_size(LogicalSize::new(1600.0, 960.0));
    if cfg.start_fullscreen {
        win_builder = win_builder.with_fullscreen(Some(Fullscreen::Borderless(None)));
    }
    let window = win_builder
        .build(&event_loop)
        .expect("Failed to create ASB window");

    let mut web_context = wry::WebContext::new(Some(profile_dir.clone()));
    let turbo_js = include_str!("turbo_inject.js").replace("__ASB_IPC_TOKEN__", &ipc_token);

    let expected_token = ipc_token.clone();
    let sec_log_state = home_state.clone();
    let dl_dir_for_start = download_dir.clone();
    let dl_log_state = home_state.clone();

    let mut builder = WebViewBuilder::with_web_context(&mut web_context)
        .with_url(&initial_url)
        .with_devtools(true)
        .with_initialization_script(&turbo_js)
        .with_download_started_handler(move |_url, dest_path| {
            let final_path = dedupe_download_path(&dl_dir_for_start, dest_path);
            if let Some(ref st) = dl_log_state {
                st.push_log(
                    "INFO",
                    "DOWNLOAD",
                    &format!("Downloading -> {}", final_path.display()),
                );
            }
            *dest_path = final_path;
            true
        })
        .with_download_completed_handler(move |_url, saved_path, success| {
            let (filename, dir) = match saved_path {
                Some(ref p) => (
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("file")
                        .to_string(),
                    p.parent()
                        .map(|d| d.display().to_string())
                        .unwrap_or_default(),
                ),
                None => ("file".to_string(), String::new()),
            };
            let _ = proxy_dl.send_event(UserEvent::DownloadDone {
                filename,
                dir,
                success,
            });
        })
        .with_ipc_handler(move |req| {
            let body = req.body();
            let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
                return;
            };
            let provided_token = v.get("token").and_then(|t| t.as_str()).unwrap_or("");
            if provided_token != expected_token {
                if let Some(ref st) = sec_log_state {
                    st.push_log("WARN", "SEC", "Blocked unauthenticated window.ipc call");
                }
                return;
            }
            match v.get("cmd").and_then(|c| c.as_str()) {
                Some("navigate") => {
                    if let Some(t) = v.get("target").and_then(|s| s.as_str()) {
                        let _ = proxy_ipc.send_event(UserEvent::Navigate(t.to_string()));
                    }
                }
                Some("proceed_external") => {
                    if let Some(t) = v.get("target").and_then(|s| s.as_str()) {
                        let _ = proxy_ipc.send_event(UserEvent::ProceedExternal(t.to_string()));
                    }
                }
                Some("pick_file") => {
                    let _ = proxy_ipc.send_event(UserEvent::PickFile);
                }
                Some("home") => {
                    let _ = proxy_ipc.send_event(UserEvent::GoHome);
                }
                Some("snapshot") => {
                    let _ = proxy_ipc.send_event(UserEvent::SnapshotNow);
                }
                Some("toggle_fullscreen") => {
                    let _ = proxy_ipc.send_event(UserEvent::ToggleFullscreen);
                }
                Some("set_fullscreen") => {
                    if let Some(en) = v.get("enabled").and_then(|b| b.as_bool()) {
                        let _ = proxy_ipc.send_event(UserEvent::SetFullscreen(en));
                    }
                }
                Some("query_fullscreen") => {
                    let _ = proxy_ipc.send_event(UserEvent::QueryFullscreen);
                }
                _ => {}
            }
        })
        .with_drag_drop_handler(move |ev| {
            if let DragDropEvent::Drop { paths, .. } = ev {
                if let Some(first) = paths.into_iter().next() {
                    if let Some(ext) = first.extension().and_then(|e| e.to_str()) {
                        if ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm") {
                            let _ = proxy_dnd.send_event(UserEvent::OpenLocalFile(first));
                            return true;
                        }
                    }
                }
            }
            false
        });

    #[cfg(windows)]
    {
        builder = builder
            .with_additional_browser_args(&browser_args)
            .with_browser_accelerator_keys(true);
    }

    let mut webview = Some(
        builder
            .build(&window)
            .expect("Failed to initialize ASB WebView2 runtime"),
    );

    #[cfg(windows)]
    {
        win_ime::install_subclass(window.hwnd(), event_loop.create_proxy());
    }
    let _ = proxy_ime.send_event(UserEvent::SyncImeFocus { force: true });

    router.log("INFO", "HOST", &format!("ASB live -> {initial_url}"));
    info!(url = %initial_url, "ASB live");

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::Navigate(target)) => {
                let (url, title) = router.resolve_address_input(&target, false);
                if let Ok(mut list) = active_states.lock() {
                    *list = router.all_states();
                }
                window.set_title(&title);
                if let Some(ref wv) = webview {
                    let _ = wv.load_url(&url);
                }
                let _ = proxy_ime.send_event(UserEvent::SyncImeFocus { force: true });
            }
            Event::UserEvent(UserEvent::ProceedExternal(target)) => {
                let (url, title) = router.resolve_address_input(&target, true);
                window.set_title(&title);
                if let Some(ref wv) = webview {
                    let _ = wv.load_url(&url);
                }
                let _ = proxy_ime.send_event(UserEvent::SyncImeFocus { force: true });
            }
            Event::UserEvent(UserEvent::OpenLocalFile(path)) => {
                let url = router.resolve_local_file(&path);
                if let Ok(mut list) = active_states.lock() {
                    *list = router.all_states();
                }
                let label = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Local App");
                window.set_title(&format!("ASB — {label}"));
                if let Some(ref wv) = webview {
                    let _ = wv.load_url(&url);
                }
                let _ = proxy_ime.send_event(UserEvent::SyncImeFocus { force: true });
            }
            Event::UserEvent(UserEvent::PickFile) => {
                if let Some(path) = open_html_file_dialog() {
                    let url = router.resolve_local_file(&path);
                    if let Ok(mut list) = active_states.lock() {
                        *list = router.all_states();
                    }
                    let label = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Local App");
                    window.set_title(&format!("ASB — {label}"));
                    if let Some(ref wv) = webview {
                        let _ = wv.load_url(&url);
                    }
                }
                let _ = proxy_ime.send_event(UserEvent::SyncImeFocus { force: true });
            }
            Event::UserEvent(UserEvent::GoHome) => {
                window.set_title("ASB");
                if let Some(ref wv) = webview {
                    let _ = wv.load_url(&router.home_url);
                }
                let _ = proxy_ime.send_event(UserEvent::SyncImeFocus { force: true });
            }
            Event::UserEvent(UserEvent::SyncImePosition) => {
                #[cfg(windows)]
                if let Some(ref wv) = webview {
                    unsafe {
                        let _ = wv.controller().NotifyParentWindowPositionChanged();
                    }
                }
            }
            Event::UserEvent(UserEvent::SyncImeFocus { force }) => {
                if let Some(ref wv) = webview {
                    #[cfg(windows)]
                    {
                        unsafe {
                            let _ = wv.controller().NotifyParentWindowPositionChanged();
                        }
                        if force || win_ime::should_refocus_webview(window.hwnd()) {
                            let _ = wv.focus();
                        }
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = force;
                        let _ = wv.focus();
                    }
                }
            }
            Event::UserEvent(UserEvent::SnapshotNow) => {
                let msg = match create_hardlink_snapshot(&profile_dir, &snapshots_dir, 5) {
                    Some(rep) => {
                        let m = format!(
                            "금고 스냅샷 완료 ({}링크/{}복사, {:.0}ms)",
                            rep.hardlinked_files, rep.copied_files, rep.elapsed_ms
                        );
                        router.log("INFO", "VAULT", &m);
                        m
                    }
                    None => "스냅샷할 저장 데이터(IndexedDB/LocalStorage)가 아직 없습니다".to_string(),
                };
                if let Some(ref wv) = webview {
                    let js = format!(
                        "window.dispatchEvent(new CustomEvent('__asb_toast', {{ detail: {} }}));",
                        serde_json::to_string(&msg).unwrap_or_else(|_| "\"OK\"".into())
                    );
                    let _ = wv.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEvent::ToggleFullscreen) => {
                let next = window.fullscreen().is_none();
                window.set_fullscreen(if next {
                    Some(Fullscreen::Borderless(None))
                } else {
                    None
                });
                let _ = proxy_ime.send_event(UserEvent::SyncImePosition);
                if let Some(ref wv) = webview {
                    let js = format!(
                        "window.dispatchEvent(new CustomEvent('__asb_fullscreen', {{ detail: {} }}));",
                        if next { "true" } else { "false" }
                    );
                    let _ = wv.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEvent::SetFullscreen(enabled)) => {
                let is_fs = window.fullscreen().is_some();
                if is_fs != enabled {
                    window.set_fullscreen(if enabled {
                        Some(Fullscreen::Borderless(None))
                    } else {
                        None
                    });
                    let _ = proxy_ime.send_event(UserEvent::SyncImePosition);
                }
                if let Some(ref wv) = webview {
                    let js = format!(
                        "window.dispatchEvent(new CustomEvent('__asb_fullscreen', {{ detail: {} }}));",
                        if enabled { "true" } else { "false" }
                    );
                    let _ = wv.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEvent::QueryFullscreen) => {
                let is_fs = window.fullscreen().is_some();
                if let Some(ref wv) = webview {
                    let js = format!(
                        "window.dispatchEvent(new CustomEvent('__asb_fullscreen', {{ detail: {} }}));",
                        if is_fs { "true" } else { "false" }
                    );
                    let _ = wv.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEvent::DownloadDone {
                filename,
                dir,
                success,
            }) => {
                let msg = if success {
                    router.log("INFO", "DOWNLOAD", &format!("Saved {filename} in {dir}"));
                    format!("다운로드 완료: {filename}  ({dir})")
                } else {
                    router.log("WARN", "DOWNLOAD", &format!("Download failed: {filename}"));
                    format!("다운로드 실패: {filename}")
                };
                if let Some(ref wv) = webview {
                    let js = format!(
                        "window.dispatchEvent(new CustomEvent('__asb_toast', {{ detail: {} }}));",
                        serde_json::to_string(&msg).unwrap_or_else(|_| "\"OK\"".into())
                    );
                    let _ = wv.evaluate_script(&js);
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                // Close WebView first so IndexedDB/LevelDB flushes cleanly, then take a sub-second
                // NTFS hardlink rolling snapshot (keeps 5 most recent intact generations).
                webview.take();
                std::thread::sleep(Duration::from_millis(250));
                if let Some(rep) = create_hardlink_snapshot(&profile_dir, &snapshots_dir, 5) {
                    router.log(
                        "INFO",
                        "VAULT",
                        &format!(
                            "Exit snapshot saved -> {} ({} hardlinked, {} copied, {:.1}ms)",
                            rep.snapshot_dir.display(),
                            rep.hardlinked_files,
                            rep.copied_files,
                            rep.elapsed_ms
                        ),
                    );
                }
                *control_flow = ControlFlow::Exit;
            }
            Event::WindowEvent {
                event: WindowEvent::Focused(true),
                ..
            } => {
                // Defer WebView focus sync to the next message-loop tick so Windows finishes
                // native window activation & IME thread attachment before we touch focus.
                let _ = proxy_ime.send_event(UserEvent::SyncImeFocus { force: false });
            }
            Event::WindowEvent {
                event: WindowEvent::Resized(_) | WindowEvent::Moved(_),
                ..
            } => {
                let _ = proxy_ime.send_event(UserEvent::SyncImePosition);
            }
            _ => {}
        }
    });
}
