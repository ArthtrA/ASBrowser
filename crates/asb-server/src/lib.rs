use ahash::RandomState;
use bytes::Bytes;
use hashbrown::HashMap;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_TYPE, ETAG, HOST, UPGRADE};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use parking_lot::Mutex;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::fs::OpenOptions;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
use tracing::{info, warn};

type BoxBody = http_body_util::combinators::BoxBody<Bytes, hyper::Error>;

#[derive(Clone)]
struct CachedHttpAsset {
    status: StatusCode,
    content_type: Option<HeaderValue>,
    etag: Option<HeaderValue>,
    cache_control: Option<HeaderValue>,
    body: Bytes,
    last_touch: u64,
}

/// Multi-gigabyte in-memory HTTP asset LRU cache tuned for both RisuBard (194k+ assets)
/// and local Twine/HTML5 web games with thousands of sprites, portraits, and audio files.
pub struct RamHttpCache {
    map: HashMap<String, CachedHttpAsset, RandomState>,
    evict_heap: BinaryHeap<Reverse<(u64, String)>>,
    clock: u64,
    used_bytes: usize,
    max_bytes: usize,
}

impl RamHttpCache {
    pub fn new(max_mb: usize) -> Self {
        Self {
            map: HashMap::with_hasher(RandomState::new()),
            evict_heap: BinaryHeap::new(),
            clock: 0,
            used_bytes: 0,
            max_bytes: max_mb.max(128) * 1024 * 1024,
        }
    }

    fn get(&mut self, key: &str) -> Option<CachedHttpAsset> {
        self.clock += 1;
        let now = self.clock;
        if let Some(entry) = self.map.get_mut(key) {
            entry.last_touch = now;
            self.evict_heap.push(Reverse((now, key.to_string())));
            return Some(entry.clone());
        }
        None
    }

    fn insert(&mut self, key: String, mut entry: CachedHttpAsset) {
        let bytes = entry.body.len();
        if bytes == 0 || bytes > 64 * 1024 * 1024 {
            return;
        }
        self.clock += 1;
        let now = self.clock;
        entry.last_touch = now;

        if let Some(old) = self.map.insert(key.clone(), entry) {
            self.used_bytes = self.used_bytes.saturating_sub(old.body.len());
        }
        self.used_bytes += bytes;
        self.evict_heap.push(Reverse((now, key)));

        while self.used_bytes > self.max_bytes {
            let Some(Reverse((stamp, cand))) = self.evict_heap.pop() else {
                break;
            };
            let should_evict = self
                .map
                .get(&cand)
                .map(|e| e.last_touch == stamp)
                .unwrap_or(false);
            if should_evict {
                if let Some(removed) = self.map.remove(&cand) {
                    self.used_bytes = self.used_bytes.saturating_sub(removed.body.len());
                }
            }
        }

        if self.evict_heap.len() > self.map.len().saturating_mul(4).max(8192) {
            self.evict_heap.clear();
            for (k, v) in &self.map {
                self.evict_heap.push(Reverse((v.last_touch, k.clone())));
            }
        }
    }

    pub fn remove_prefix(&mut self, prefix: &str) -> usize {
        let keys: Vec<String> = self
            .map
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect();
        let count = keys.len();
        for k in keys {
            if let Some(removed) = self.map.remove(&k) {
                self.used_bytes = self.used_bytes.saturating_sub(removed.body.len());
            }
        }
        count
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.evict_heap.clear();
        self.used_bytes = 0;
        self.clock = 0;
    }

    pub fn stats(&self) -> (usize, f64, f64) {
        (
            self.map.len(),
            self.used_bytes as f64 / (1024.0 * 1024.0),
            self.max_bytes as f64 / (1024.0 * 1024.0),
        )
    }
}

#[derive(Clone)]
pub enum BackendMode {
    ProxyUpstream(String),
    LocalStaticDir(PathBuf),
    HomeScreen {
        home_html: &'static str,
        warn_html: &'static str,
        default_wallpaper: &'static [u8],
        wallpaper_dir: PathBuf,
    },
}

pub struct ProxyState {
    pub mode: BackendMode,
    pub cache: Mutex<RamHttpCache>,
    pub client: Client<HttpConnector, Incoming>,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub bytes_from_ram: AtomicU64,
    pub passthrough_reqs: AtomicU64,
    pub boosted_pids: AtomicU64,
    pub logs: Mutex<VecDeque<String>>,
    pub log_file: Mutex<Option<std::fs::File>>,
}

impl ProxyState {
    pub fn push_log(&self, level: &str, source: &str, msg: &str) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() % 86400)
            .unwrap_or(0);
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        let line = format!("[{h:02}:{m:02}:{s:02}][{level}][{source}] {msg}");
        {
            let mut q = self.logs.lock();
            if q.len() >= 500 {
                q.pop_front();
            }
            q.push_back(line.clone());
        }
        if let Some(ref mut f) = *self.log_file.lock() {
            let _ = writeln!(f, "{line}");
            let _ = f.flush();
        }
    }

    pub fn logs_json(&self) -> String {
        let q = self.logs.lock();
        let mut out = String::with_capacity(q.len() * 80 + 16);
        out.push('[');
        for (i, line) in q.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('"');
            for ch in line.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => {}
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => {}
                    c => out.push(c),
                }
            }
            out.push('"');
        }
        out.push(']');
        out
    }

    pub fn stats_json(&self) -> String {
        let (items, used_mb, max_mb) = self.cache.lock().stats();
        let hits = self.cache_hits.load(Ordering::Relaxed);
        let misses = self.cache_misses.load(Ordering::Relaxed);
        let ram_mb_served = self.bytes_from_ram.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
        let total = hits + misses;
        let hit_rate = if total > 0 {
            (hits as f64 / total as f64) * 100.0
        } else {
            0.0
        };
        let boosted = self.boosted_pids.load(Ordering::Relaxed);
        let target_label = match &self.mode {
            BackendMode::ProxyUpstream(u) => u.clone(),
            BackendMode::LocalStaticDir(d) => d.display().to_string().replace('\\', "/"),
            BackendMode::HomeScreen { .. } => "ASB Home".to_string(),
        };
        format!(
            "{{\"items\":{},\"usedMb\":{:.1},\"maxMb\":{:.0},\"hits\":{},\"misses\":{},\"hitRate\":{:.1},\"servedMb\":{:.1},\"boostedPids\":{},\"target\":\"{}\"}}",
            items, used_mb, max_mb, hits, misses, hit_rate, ram_mb_served, boosted, target_label
        )
    }
}

pub struct RunningProxy {
    pub listen_addr: SocketAddr,
    pub state: Arc<ProxyState>,
}

/// Computes a deterministic local port in 18000..27999 for a given directory path so
/// local Twine / HTML5 games keep a stable origin (`http://127.0.0.1:<port>`) and
/// preserve `localStorage` / `IndexedDB` save files across restarts!
pub fn stable_port_for_dir(dir: &Path) -> u16 {
    let canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut hasher = ahash::AHasher::default();
    canon.to_string_lossy().to_ascii_lowercase().hash(&mut hasher);
    18000 + (hasher.finish() % 10000) as u16
}

pub fn spawn_asb_home_server(
    home_html: &'static str,
    warn_html: &'static str,
    default_wallpaper: &'static [u8],
    wallpaper_dir: PathBuf,
    log_path: Option<PathBuf>,
) -> Result<RunningProxy, String> {
    spawn_asb_server(
        BackendMode::HomeScreen {
            home_html,
            warn_html,
            default_wallpaper,
            wallpaper_dir,
        },
        17770,
        128,
        log_path,
    )
}

pub fn spawn_risu_proxy(
    upstream_host_port: String,
    ram_cache_mb: usize,
    log_path: Option<PathBuf>,
) -> Result<RunningProxy, String> {
    spawn_asb_server(
        BackendMode::ProxyUpstream(upstream_host_port),
        7778,
        ram_cache_mb,
        log_path,
    )
}

/// Launches an ultra-fast RAM-cached local HTTP server for a Twine / HTML5 web game directory
/// on a deterministic stable port so `localStorage` & `IndexedDB` saves persist forever.
pub fn spawn_local_app_server(
    root_dir: PathBuf,
    ram_cache_mb: usize,
    log_path: Option<PathBuf>,
) -> Result<RunningProxy, String> {
    let preferred_port = stable_port_for_dir(&root_dir);
    spawn_asb_server(
        BackendMode::LocalStaticDir(root_dir),
        preferred_port,
        ram_cache_mb,
        log_path,
    )
}

fn spawn_asb_server(
    mode: BackendMode,
    preferred_port: u16,
    ram_cache_mb: usize,
    log_path: Option<PathBuf>,
) -> Result<RunningProxy, String> {
    let (tx_ready, rx_ready) = std::sync::mpsc::channel::<Result<RunningProxy, String>>();

    std::thread::Builder::new()
        .name("asb-io-server".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = tx_ready.send(Err(format!("Failed to build ASB tokio runtime: {e}")));
                    return;
                }
            };

            rt.block_on(async move {
                let bind_addr = format!("127.0.0.1:{preferred_port}");
                let listener = match TcpListener::bind(&bind_addr).await {
                    Ok(l) => l,
                    Err(_) => match TcpListener::bind("127.0.0.1:0").await {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = tx_ready.send(Err(format!("ASB bind failed: {e}")));
                            return;
                        }
                    },
                };

                let listen_addr = match listener.local_addr() {
                    Ok(a) => a,
                    Err(e) => {
                        let _ = tx_ready.send(Err(format!("ASB local_addr failed: {e}")));
                        return;
                    }
                };

                let mut connector = HttpConnector::new();
                connector.set_nodelay(true);
                connector.enforce_http(false);
                let client = Client::builder(TokioExecutor::new())
                    .pool_max_idle_per_host(64)
                    .build(connector);

                let log_file = log_path.as_ref().and_then(|p| {
                    OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(p)
                        .ok()
                });

                let mode_desc = match &mode {
                    BackendMode::ProxyUpstream(u) => format!("upstream http://{u}/"),
                    BackendMode::LocalStaticDir(d) => format!("local dir {}", d.display()),
                    BackendMode::HomeScreen { .. } => "ASB Home".to_string(),
                };

                let state = Arc::new(ProxyState {
                    mode,
                    cache: Mutex::new(RamHttpCache::new(ram_cache_mb)),
                    client,
                    cache_hits: AtomicU64::new(0),
                    cache_misses: AtomicU64::new(0),
                    bytes_from_ram: AtomicU64::new(0),
                    passthrough_reqs: AtomicU64::new(0),
                    boosted_pids: AtomicU64::new(0),
                    logs: Mutex::new(VecDeque::with_capacity(512)),
                    log_file: Mutex::new(log_file),
                });
                state.push_log(
                    "INFO",
                    "ASB-IO",
                    &format!("Listening on http://{listen_addr}/ -> {mode_desc} (RAM cache {ram_cache_mb}MB)"),
                );

                info!(
                    listen = %listen_addr,
                    target = %mode_desc,
                    ram_cache_mb = ram_cache_mb,
                    "ASB Rust Accelerator Server listening"
                );

                let _ = tx_ready.send(Ok(RunningProxy {
                    listen_addr,
                    state: state.clone(),
                }));

                loop {
                    let Ok((stream, _peer)) = listener.accept().await else {
                        continue;
                    };
                    let _ = stream.set_nodelay(true);
                    let io = TokioIo::new(stream);
                    let st = state.clone();

                    tokio::spawn(async move {
                        let service = service_fn(move |req| {
                            let st = st.clone();
                            async move { handle_request(st, req).await }
                        });
                        if let Err(err) = server_http1::Builder::new()
                            .preserve_header_case(true)
                            .serve_connection(io, service)
                            .with_upgrades()
                            .await
                        {
                            let msg = err.to_string();
                            if !msg.contains("connection closed") && !msg.contains("broken pipe") {
                                warn!("ASB conn closed: {msg}");
                            }
                        }
                    });
                }
            });
        })
        .map_err(|e| format!("Failed to spawn ASB server thread: {e}"))?;

    rx_ready
        .recv()
        .map_err(|e| format!("ASB startup channel closed: {e}"))?
}

fn is_immutable_asset_path(path: &str) -> bool {
    path.starts_with("/api/asset/") || path.starts_with("/assets/") || path.starts_with("/lua/")
}

fn is_volatile_read_cache_path(path: &str) -> bool {
    path == "/api/list"
        || path.starts_with("/api/chat-content/")
        || path.starts_with("/api/chat-preview/")
}

fn is_asset_mutation_path(path: &str) -> bool {
    path.starts_with("/api/remove")
        || path.starts_with("/api/asset-store/")
        || path.starts_with("/api/character-assets/")
        || path.starts_with("/api/db/orphans/")
        || path.starts_with("/api/backup/restore")
        || path.starts_with("/api/backup/import")
}

fn is_list_or_chat_mutation_path(method: &Method, path: &str) -> bool {
    if *method == Method::GET && !path.starts_with("/api/remove") {
        return false;
    }
    path.starts_with("/api/write")
        || path.starts_with("/api/remove")
        || path.starts_with("/api/patch")
        || path.starts_with("/api/chat-content")
        || path.starts_with("/api/inlays/")
        || path.starts_with("/api/backup/")
        || path.starts_with("/api/db/")
        || path.starts_with("/api/migrate/")
        || path.starts_with("/api/live-files/sync")
        || path.starts_with("/api/live-files/scan-assets")
        || path.starts_with("/api/external-changes/resolve")
}

fn try_patch_stores_levenshtein(path: &str, body: Bytes) -> (Bytes, bool) {
    if !path.starts_with("/assets/stores.svelte-") || !path.ends_with(".js") {
        return (body, false);
    }
    let Ok(text) = std::str::from_utf8(&body) else {
        return (body, false);
    };
    const TARGET: &str = "function _ge(e,t,n){let r=B4(e),i=1/0,a=[];for(let[e,n]of Object.entries(t)){let t=z4(r,B4(e));t<i?(i=t,a=[n]):t===i&&a.push(n)}if(a.length===0||i>n)return null;let o=a[0].ext;return{srcPaths:[...new Set(a.filter(e=>e.ext===o).flatMap(e=>e.srcPaths))],ext:o}}";
    const REPLACEMENT: &str = "var __asbMiss=new WeakMap;function _ge(e,t,n){if(typeof e===`string`&&e.startsWith(`argon_`))return null;let m=__asbMiss.get(t);if(m&&m.has(e))return null;let r=B4(e),rl=r.length,i=n+1,a=[];for(let[k,v]of Object.entries(t)){let bk=B4(k);if(Math.abs(rl-bk.length)>=i)continue;let d=z4(r,bk);d<i?(i=d,a=[v]):d===i&&a.push(v);if(i===0)break}if(a.length===0||i>n){if(!m){m=new Set;__asbMiss.set(t,m)}m.add(e);return null}let o=a[0].ext;return{srcPaths:[...new Set(a.filter(x=>x.ext===o).flatMap(x=>x.srcPaths))],ext:o}}";

    if !text.contains(TARGET) {
        return (body, false);
    }
    let patched = text.replacen(TARGET, REPLACEMENT, 1);
    (Bytes::from(patched), true)
}

fn full_body(bytes: Bytes) -> BoxBody {
    Full::new(bytes).map_err(|never| match never {}).boxed()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs" | "cjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("mp3") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        _ => "application/octet-stream",
    }
}

async fn handle_local_static_request(
    state: Arc<ProxyState>,
    root_dir: &Path,
    path: &str,
) -> Result<Response<BoxBody>, hyper::Error> {
    let decoded = percent_decode(path.trim_start_matches('/'));
    let mut rel = PathBuf::new();
    for comp in Path::new(&decoded).components() {
        match comp {
            Component::Normal(c) => rel.push(c),
            Component::CurDir => {}
            _ => {
                return Ok(Response::builder()
                    .status(StatusCode::FORBIDDEN)
                    .body(full_body(Bytes::from("Forbidden path")))
                    .unwrap());
            }
        }
    }
    if rel.as_os_str().is_empty() {
        rel.push("index.html");
    }
    let full_path = root_dir.join(&rel);
    let cache_key = format!("STATIC:{}", rel.to_string_lossy());

    if let Some(cached) = state.cache.lock().get(&cache_key) {
        state.cache_hits.fetch_add(1, Ordering::Relaxed);
        state
            .bytes_from_ram
            .fetch_add(cached.body.len() as u64, Ordering::Relaxed);
        let mut b = Response::builder()
            .status(StatusCode::OK)
            .header("X-ASB-Cache", "HIT-RAM");
        if let Some(ct) = cached.content_type {
            b = b.header(CONTENT_TYPE, ct);
        }
        return Ok(b.body(full_body(cached.body)).unwrap());
    }

    match tokio::fs::read(&full_path).await {
        Ok(bytes) => {
            state.cache_misses.fetch_add(1, Ordering::Relaxed);
            let mime = mime_for_path(&full_path);
            let body = Bytes::from(bytes);
            let ct = HeaderValue::from_static(mime);
            state.cache.lock().insert(
                cache_key,
                CachedHttpAsset {
                    status: StatusCode::OK,
                    content_type: Some(ct.clone()),
                    etag: None,
                    cache_control: Some(HeaderValue::from_static("public, max-age=3600")),
                    body: body.clone(),
                    last_touch: 0,
                },
            );
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, ct)
                .header("X-ASB-Cache", "MISS-STORED")
                .body(full_body(body))
                .unwrap())
        }
        Err(_) => Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(full_body(Bytes::from(format!("ASB 404: {}", rel.display()))))
            .unwrap()),
    }
}

fn is_same_loopback_origin(req: &Request<Incoming>) -> bool {
    let Some(origin) = req.headers().get("origin").and_then(|v| v.to_str().ok()) else {
        return true; // Same-origin GET requests often omit Origin
    };
    origin.starts_with("http://127.0.0.1:")
        || origin.starts_with("http://localhost:")
        || origin == "http://127.0.0.1"
        || origin == "http://localhost"
}

async fn handle_request(
    state: Arc<ProxyState>,
    mut req: Request<Incoming>,
) -> Result<Response<BoxBody>, hyper::Error> {
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());
    let path = req.uri().path().to_string();

    // 1. Internal telemetry & log endpoints for ASB HUD (STRICT loopback same-origin only; NO wildcard CORS!)
    if path.starts_with("/__asb/") && path != "/__asb/wallpaper" && path != "/__asb/warn" {
        if !is_same_loopback_origin(&req) {
            return Ok(Response::builder()
                .status(StatusCode::FORBIDDEN)
                .header(CONTENT_TYPE, "text/plain")
                .body(full_body(Bytes::from("Forbidden cross-origin access to ASB internal API")))
                .unwrap());
        }
    }

    if path == "/__asb/stats" {
        let body = state.stats_json();
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/json")
            .header(CACHE_CONTROL, "no-store")
            .body(full_body(Bytes::from(body)))
            .unwrap());
    }

    if path == "/__asb/logs" {
        let body = state.logs_json();
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/json")
            .header(CACHE_CONTROL, "no-store")
            .body(full_body(Bytes::from(body)))
            .unwrap());
    }

    if path == "/__asb/client-log" && req.method() == Method::POST {
        let collected = req.into_body().collect().await?.to_bytes();
        if let Ok(text) = std::str::from_utf8(&collected) {
            for line in text.lines().take(20) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    state.push_log("JS", "PAGE", trimmed);
                }
            }
        }
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/json")
            .body(full_body(Bytes::from("{\"ok\":true}")))
            .unwrap());
    }

    if path == "/__asb/clear-cache" && req.method() == Method::POST {
        state.cache.lock().clear();
        state.push_log("INFO", "CACHE", "RAM cache cleared by user");
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "application/json")
            .body(full_body(Bytes::from("{\"ok\":true}")))
            .unwrap());
    }

    // 2. Home screen, external-site warning interstitial, or local static web game/app mode
    let upstream_authority = match &state.mode {
        BackendMode::HomeScreen {
            home_html,
            warn_html,
            default_wallpaper,
            wallpaper_dir,
        } => {
            if path == "/__asb/warn" {
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(CACHE_CONTROL, "no-store")
                    .body(full_body(Bytes::from_static(warn_html.as_bytes())))
                    .unwrap());
            }
            if path == "/__asb/wallpaper" {
                // Allow user override by placing wallpaper.png/jpg/webp next to ASB.exe
                for (fname, mime) in [
                    ("wallpaper.webp", "image/webp"),
                    ("wallpaper.png", "image/png"),
                    ("wallpaper.jpg", "image/jpeg"),
                    ("wallpaper.jpeg", "image/jpeg"),
                ] {
                    let candidate = wallpaper_dir.join(fname);
                    if let Ok(bytes) = tokio::fs::read(&candidate).await {
                        return Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(CONTENT_TYPE, mime)
                            .header(CACHE_CONTROL, "no-cache")
                            .body(full_body(Bytes::from(bytes)))
                            .unwrap());
                    }
                }
                return Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "image/jpeg")
                    .header(CACHE_CONTROL, "public, max-age=86400")
                    .body(full_body(Bytes::from_static(default_wallpaper)))
                    .unwrap());
            }
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "text/html; charset=utf-8")
                .header(CACHE_CONTROL, "no-store")
                .body(full_body(Bytes::from_static(home_html.as_bytes())))
                .unwrap());
        }
        BackendMode::LocalStaticDir(dir) => {
            let dir = dir.clone();
            return handle_local_static_request(state, &dir, &path).await;
        }
        BackendMode::ProxyUpstream(u) => u.clone(),
    };

    // 3. WebSocket upgrade passthrough
    if req.headers().contains_key(UPGRADE) {
        return handle_websocket_upgrade(state, upstream_authority, req).await;
    }

    // 4. Invalidate RAM caches safely on mutating writes/deletes
    if is_asset_mutation_path(&path) {
        state.cache.lock().clear();
    } else if is_list_or_chat_mutation_path(req.method(), &path) {
        let mut c = state.cache.lock();
        c.remove_prefix("VOL:/api/list");
        c.remove_prefix("VOL:/api/chat-content/");
        c.remove_prefix("VOL:/api/chat-preview/");
    }

    // 5. Fast-path RAM Cache Hit
    let is_immutable = req.method() == Method::GET && is_immutable_asset_path(&path);
    let is_volatile = req.method() == Method::GET && is_volatile_read_cache_path(&path);
    let cacheable = is_immutable || is_volatile;

    let needs_auth = path.starts_with("/api/");
    let has_auth_context = !needs_auth
        || req.headers().contains_key("cookie")
        || req.headers().contains_key("risu-auth")
        || req.headers().contains_key("authorization");

    let cache_key = if is_volatile {
        let kp = req
            .headers()
            .get("key-prefix")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let cid = req
            .headers()
            .get("x-chat-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        format!("VOL:{path_and_query}|kp={kp}|cid={cid}")
    } else {
        path_and_query.clone()
    };

    if cacheable && has_auth_context {
        if let Some(cached) = state.cache.lock().get(&cache_key) {
            state.cache_hits.fetch_add(1, Ordering::Relaxed);
            state
                .bytes_from_ram
                .fetch_add(cached.body.len() as u64, Ordering::Relaxed);

            if let (Some(req_etag), Some(cached_etag)) =
                (req.headers().get("if-none-match"), cached.etag.as_ref())
            {
                if req_etag == cached_etag {
                    let mut b = Response::builder()
                        .status(StatusCode::NOT_MODIFIED)
                        .header("X-ASB-Cache", "HIT-304")
                        .header(ETAG, cached_etag.clone());
                    if let Some(cc) = cached.cache_control {
                        b = b.header(CACHE_CONTROL, cc);
                    }
                    return Ok(b.body(full_body(Bytes::new())).unwrap());
                }
            }

            let mut builder = Response::builder()
                .status(cached.status)
                .header(
                    "X-ASB-Cache",
                    if is_volatile { "HIT-RAM-FAST" } else { "HIT-RAM" },
                );
            if let Some(ct) = cached.content_type {
                builder = builder.header(CONTENT_TYPE, ct);
            }
            if let Some(et) = cached.etag {
                builder = builder.header(ETAG, et);
            }
            if let Some(cc) = cached.cache_control {
                builder = builder.header(CACHE_CONTROL, cc);
            }
            return Ok(builder.body(full_body(cached.body)).unwrap());
        }
    }

    // 6. Forward to upstream server
    let req_method = req.method().clone();
    let t_req = Instant::now();
    if path.starts_with("/assets/stores.svelte-") && path.ends_with(".js") {
        req.headers_mut().remove(hyper::header::ACCEPT_ENCODING);
    }
    let upstream_uri: hyper::Uri = format!("http://{upstream_authority}{path_and_query}")
        .parse()
        .unwrap_or_else(|_| format!("http://{upstream_authority}/").parse().unwrap());
    *req.uri_mut() = upstream_uri;
    req.headers_mut().insert(
        HOST,
        HeaderValue::from_str(&upstream_authority)
            .unwrap_or_else(|_| HeaderValue::from_static("127.0.0.1:7777")),
    );

    let upstream_resp = match state.client.request(req).await {
        Ok(r) => r,
        Err(e) => {
            let msg = format!(
                "ASB Proxy: Upstream ({upstream_authority}) unreachable for {req_method} {path}: {e}"
            );
            state.push_log("ERR", "PROXY", &msg);
            return Ok(Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .header(CONTENT_TYPE, "text/plain; charset=utf-8")
                .body(full_body(Bytes::from(msg)))
                .unwrap());
        }
    };

    let elapsed_ms = t_req.elapsed().as_secs_f64() * 1000.0;
    let status_u16 = upstream_resp.status().as_u16();
    if status_u16 >= 400 || elapsed_ms >= 250.0 {
        let lvl = if status_u16 >= 400 { "WARN" } else { "SLOW" };
        state.push_log(
            lvl,
            "HTTP",
            &format!("{req_method} {path} -> {status_u16} ({elapsed_ms:.0}ms)"),
        );
    }

    if cacheable && has_auth_context && upstream_resp.status() == StatusCode::OK {
        state.cache_misses.fetch_add(1, Ordering::Relaxed);
        let (mut parts, body) = upstream_resp.into_parts();
        let raw_collected = body.collect().await?.to_bytes();

        let (collected, was_patched) = if !parts.headers.contains_key("content-encoding") {
            try_patch_stores_levenshtein(&path, raw_collected)
        } else {
            (raw_collected, false)
        };
        if was_patched {
            parts.headers.remove(hyper::header::CONTENT_LENGTH);
            parts.headers.remove(ETAG);
            state.push_log(
                "INFO",
                "PATCH",
                "Accelerated RisuBard Levenshtein asset matcher (length pre-filter + negative cache + argon skip)",
            );
        }

        let content_type = parts.headers.get(CONTENT_TYPE).cloned();
        let etag = parts.headers.get(ETAG).cloned();
        let cache_control = if is_volatile {
            Some(HeaderValue::from_static("no-store"))
        } else {
            parts
                .headers
                .get(CACHE_CONTROL)
                .cloned()
                .or_else(|| Some(HeaderValue::from_static("private, max-age=31536000, immutable")))
        };

        state.cache.lock().insert(
            cache_key,
            CachedHttpAsset {
                status: parts.status,
                content_type,
                etag,
                cache_control: cache_control.clone(),
                body: collected.clone(),
                last_touch: 0,
            },
        );

        parts.headers.insert(
            HeaderName::from_static("x-asb-cache"),
            HeaderValue::from_static("MISS-STORED"),
        );
        return Ok(Response::from_parts(parts, full_body(collected)));
    }

    state.passthrough_reqs.fetch_add(1, Ordering::Relaxed);
    let (parts, body) = upstream_resp.into_parts();
    Ok(Response::from_parts(parts, body.boxed()))
}

async fn handle_websocket_upgrade(
    state: Arc<ProxyState>,
    upstream_authority: String,
    mut client_req: Request<Incoming>,
) -> Result<Response<BoxBody>, hyper::Error> {
    let path_and_query = client_req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());

    let upstream_stream = match tokio::net::TcpStream::connect(&upstream_authority).await {
        Ok(s) => s,
        Err(e) => {
            state.push_log("ERR", "WS", &format!("Upstream WS connect error: {e}"));
            return Ok(Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(full_body(Bytes::from(format!("WS upstream connect error: {e}"))))
                .unwrap());
        }
    };
    let _ = upstream_stream.set_nodelay(true);

    let (mut sender, conn) =
        hyper::client::conn::http1::handshake(TokioIo::new(upstream_stream)).await?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });

    let mut up_req_builder = Request::builder()
        .method(client_req.method().clone())
        .uri(path_and_query);
    for (k, v) in client_req.headers() {
        up_req_builder = up_req_builder.header(k, v);
    }
    let up_req = up_req_builder
        .header(HOST, &upstream_authority)
        .body(Full::new(Bytes::new()))
        .unwrap();

    let mut up_resp = sender.send_request(up_req).await?;
    let status = up_resp.status();
    let mut client_resp_builder = Response::builder().status(status);
    for (k, v) in up_resp.headers() {
        client_resp_builder = client_resp_builder.header(k, v);
    }

    if status == StatusCode::SWITCHING_PROTOCOLS {
        tokio::spawn(async move {
            let Ok(client_upgraded) = hyper::upgrade::on(&mut client_req).await else {
                return;
            };
            let Ok(upstream_upgraded) = hyper::upgrade::on(&mut up_resp).await else {
                return;
            };
            let mut c_io = TokioIo::new(client_upgraded);
            let mut u_io = TokioIo::new(upstream_upgraded);
            let _ = tokio::io::copy_bidirectional(&mut c_io, &mut u_io).await;
        });
    }

    Ok(client_resp_builder.body(full_body(Bytes::new())).unwrap())
}
