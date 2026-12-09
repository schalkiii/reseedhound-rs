//! 端到端流水线测试：mock 站点 + mock qBittorrent，跑完整 `ReseedEngine::run()`。
//!
//! 覆盖的是单测覆盖不到的那条链路：扫描 → pieces_hash 批量查询 → 下载 .torrent →
//! 解析校验 → 写下载器 → 统计口径。HTTP 层用手写 `TcpListener` 顶替，
//! 不引入额外依赖，也不依赖真实站点的配额与凭据。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sh_core::config::Config;
use sh_engine::seeder::{ReseedEngine, RunOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------- 极简 bencode 生成（只为造种子，不复用生产解析器） ----------

fn bstr(s: &str) -> Vec<u8> {
    format!("{}:{}", s.len(), s).into_bytes()
}

/// 造一个单文件种子。`pieces` 决定 pieces_hash，`name` 决定 info_hash。
fn make_torrent(name: &str, announce: &str, pieces: &[u8], length: i64) -> Vec<u8> {
    let mut info = Vec::new();
    info.push(b'd');
    info.extend(bstr("length"));
    info.extend(format!("i{length}e").into_bytes());
    info.extend(bstr("name"));
    info.extend(bstr(name));
    info.extend(bstr("piece length"));
    info.extend(b"i32768e");
    info.extend(bstr("pieces"));
    info.extend(format!("{}:", pieces.len()).into_bytes());
    info.extend(pieces);
    info.push(b'e');

    let mut out = Vec::new();
    out.push(b'd');
    out.extend(bstr("announce"));
    out.extend(bstr(announce));
    out.extend(bstr("info"));
    out.extend(info);
    out.push(b'e');
    out
}

// ---------- mock HTTP ----------

type Response = (u16, Vec<(String, String)>, Vec<u8>);
type Handler = fn(&MockState, &str, &str, &str) -> Response;

#[derive(Default)]
struct MockState {
    /// qB 现有种子：(info_hash, save_path)
    qb_torrents: Vec<(String, String)>,
    /// `torrents/add` 的返回（状态码, 响应体）
    add_response: (u16, String),
    /// 站点 pieces_hash -> torrent_id
    pieces_map: HashMap<String, i64>,
    /// `/api/pieces-hash` 返回状态码（默认 200）
    pieces_status: u16,
    /// 下载接口返回的种子字节
    download_body: Vec<u8>,
    /// 成功 add 后 qB 里出现的目标 info_hash（用于验证自动开始）
    add_hash: Option<String>,
    /// 为 true 时，add 成功的 hash 只出现在无过滤的全量 `torrents/info`，
    /// 单 hash 查询看不到，用于模拟 qB 批量添加后的可见性延迟。
    deferred_visible_after: u64,
    deferred_queries: AtomicU64,
    /// add 成功后动态出现的种子；与初始 `qb_torrents` 分开，阶段 2 仍只看初始列表
    added_torrents: Mutex<Vec<(String, String)>>,
    /// 单 hash 查询不可见、全量快照可见的种子（模拟可见性延迟）
    deferred_added_torrents: Mutex<Vec<(String, String)>>,
    /// 收到的请求：(method, path, body)
    requests: Mutex<Vec<(String, String, String)>>,
}

impl MockState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            add_response: (
                200,
                r#"{"success_count":1,"failure_count":0,"pending_count":0}"#.into(),
            ),
            pieces_status: 200,
            ..Default::default()
        })
    }

    fn requests_matching(&self, method: &str, path_prefix: &str) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, p, _)| m == method && p.starts_with(path_prefix))
            .map(|(_, _, b)| b.clone())
            .collect()
    }
}

async fn spawn_mock(state: Arc<MockState>, handler: Handler) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let st = state.clone();
            tokio::spawn(async move {
                let _ = serve_once(&mut stream, st, handler).await;
            });
        }
    });
    port
}

async fn serve_once(
    stream: &mut tokio::net::TcpStream,
    state: Arc<MockState>,
    handler: Handler,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    // 读到头部结束
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let mut lines = head.split("\r\n");
            let request_line = lines.next().unwrap_or_default().to_string();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            let content_length = lines
                .filter_map(|l| l.split_once(':'))
                .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                .unwrap_or(0);

            let mut body = buf[pos + 4..].to_vec();
            while body.len() < content_length {
                let n = stream.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            let body_text = String::from_utf8_lossy(&body).to_string();

            let (status, headers, payload) = handler(&state, &method, &path, &body_text);
            let reason = match status {
                200 => "OK",
                204 => "No Content",
                403 => "Forbidden",
                409 => "Conflict",
                404 => "Not Found",
                _ => "Error",
            };
            let mut resp = format!("HTTP/1.1 {status} {reason}\r\n");
            resp.push_str(&format!("Content-Length: {}\r\n", payload.len()));
            resp.push_str("Connection: close\r\n");
            for (k, v) in headers {
                resp.push_str(&format!("{k}: {v}\r\n"));
            }
            resp.push_str("\r\n");
            stream.write_all(resp.as_bytes()).await?;
            stream.write_all(&payload).await?;
            stream.flush().await?;
            return Ok(());
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------- qB 与站点行为 ----------

fn qb_handler(state: &MockState, method: &str, path: &str, body: &str) -> Response {
    state
        .requests
        .lock()
        .unwrap()
        .push((method.to_string(), path.to_string(), body.to_string()));

    let plain = path.split('?').next().unwrap_or(path);
    match (method, plain) {
        ("POST", "/api/v2/auth/login") => (
            204,
            vec![("Set-Cookie".into(), "SID=mock-session; path=/".to_string())],
            Vec::new(),
        ),
        ("GET", "/api/v2/torrents/info") => {
            let hash_filter = path
                .split("hashes=")
                .nth(1)
                .map(|s| s.split('&').next().unwrap_or(s).to_ascii_lowercase());
            let added = state.added_torrents.lock().unwrap();
            let deferred = state.deferred_added_torrents.lock().unwrap();
            let defer_visible = if hash_filter.is_none() {
                true
            } else {
                state.deferred_queries.fetch_add(1, Ordering::Relaxed) + 1
                    >= state.deferred_visible_after
            };
            let list: Vec<String> = state
                .qb_torrents
                .iter()
                .chain(added.iter())
                .chain(deferred.iter().filter(|_| defer_visible))
                .filter(|(h, _)| {
                    hash_filter
                        .as_deref()
                        .is_none_or(|want| want == h.to_ascii_lowercase())
                })
                .map(|(h, save_path)| {
                    format!(r#"{{"hash":"{h}","save_path":"{save_path}","state":"pausedUP"}}"#)
                })
                .collect();
            (
                200,
                Vec::new(),
                format!("[{}]", list.join(",")).into_bytes(),
            )
        }
        ("POST", "/api/v2/torrents/add") => {
            let (status, body) = &state.add_response;
            if (200..300).contains(status) {
                if let Some(hash) = &state.add_hash {
                    let target = if state.deferred_visible_after > 0 {
                        &state.deferred_added_torrents
                    } else {
                        &state.added_torrents
                    };
                    let mut added = target.lock().unwrap();
                    if !added.iter().any(|(h, _)| h.eq_ignore_ascii_case(hash)) {
                        added.push((hash.clone(), "Z:/Downloads".into()));
                    }
                }
            }
            (*status, Vec::new(), body.clone().into_bytes())
        }
        ("POST", "/api/v2/torrents/resume") => (200, Vec::new(), Vec::new()),
        _ => (404, Vec::new(), b"not found".to_vec()),
    }
}

fn site_handler(state: &MockState, method: &str, path: &str, body: &str) -> Response {
    state
        .requests
        .lock()
        .unwrap()
        .push((method.to_string(), path.to_string(), body.to_string()));
    let plain = path.split('?').next().unwrap_or(path);
    match (method, plain) {
        ("POST", "/api/pieces-hash") => {
            let data: Vec<String> = state
                .pieces_map
                .iter()
                .map(|(ph, id)| format!(r#""{ph}":{id}"#))
                .collect();
            (
                state.pieces_status,
                Vec::new(),
                format!(r#"{{"data":{{{}}}}}"#, data.join(",")).into_bytes(),
            )
        }
        ("GET", "/download.php") => (200, Vec::new(), state.download_body.clone()),
        _ => (404, Vec::new(), b"not found".to_vec()),
    }
}

// ---------- 测试夹具 ----------

struct Harness {
    engine: ReseedEngine,
    state: Arc<MockState>,
    site_state: Arc<MockState>,
    /// 必须放在最后一个字段：Harness 的自定义 Drop 先执行，字段按声明顺序析构，
    /// 只有引擎（含 SQLite 句柄）已释放，TempDir 的清理才能删掉文件。
    _dir: TempDir,
}

struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        // Windows 上还有句柄时删除会失败；失败只是留下 ≤1MB 目录，不影响断言。
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct HarnessOptions {
    auto_start: bool,
    mode: String,
    site_cookie_and_interval: bool,
}

impl Default for HarnessOptions {
    fn default() -> Self {
        Self {
            auto_start: false,
            mode: "pieces_hash".into(),
            site_cookie_and_interval: true,
        }
    }
}

async fn build_harness(qb_state: Arc<MockState>, site_state: Arc<MockState>) -> Harness {
    build_harness_with(qb_state, site_state, HarnessOptions::default()).await
}

async fn build_harness_with(
    qb_state: Arc<MockState>,
    site_state: Arc<MockState>,
    options: HarnessOptions,
) -> Harness {
    // Windows 的 SystemTime 分辨率可能让两个并行测试拿到同一个纳秒值；只用
    // pid + 时间会撞目录，导致一个测试把另一个的配置/缓存删掉。进程内序号兜底。
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let qb_port = spawn_mock(qb_state.clone(), qb_handler).await;
    let site_port = spawn_mock(site_state.clone(), site_handler).await;

    let dir = std::env::temp_dir().join(format!(
        "sh_pipeline_{}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let torrent_dir = dir.join("torrents");
    std::fs::create_dir_all(&torrent_dir).unwrap();

    // 本地种子与站上种子的 pieces 相同、info 不同（模拟「同内容不同发布」）
    let pieces: Vec<u8> = (0u8..20).collect();
    let local = make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    );
    std::fs::write(torrent_dir.join("movie.torrent"), &local).unwrap();

    let cfg = format!(
        r#"global:
  concurrency: 2
  batch_size: 10
  api_timeout: 5.0
  download_timeout: 5.0
  download_interval: 0.0
  retry_count: 0
  retry_delay: 0.0
  mode: {mode}
downloader:
  type: qbittorrent
  host: 127.0.0.1
  port: {qb_port}
  username: admin
  password: mock
  torrent_dir: {torrent_dir}
  skip_hash_check: true
  auto_start: {auto_start}
  tag: SeedHound
db:
  path: data/cache.db
log:
  level: ERROR
  file: logs/reseed.log
scheduler:
  enabled: false
"#,
        mode = options.mode,
        auto_start = options.auto_start,
        torrent_dir = torrent_dir.display()
    );
    let site_extra = if options.site_cookie_and_interval {
        "    cookie: mockcookie\n    download_interval: 0.05\n"
    } else {
        ""
    };
    let sites = format!(
        r#"sites:
  - name: MockSite
    url: http://127.0.0.1:{site_port}
    api_url: http://127.0.0.1:{site_port}/api/pieces-hash
    passkey: mockpasskey
    enabled: true
{site_extra}"#
    );
    std::fs::write(dir.join("config.yaml"), cfg).unwrap();
    std::fs::write(dir.join("sites.yaml"), sites).unwrap();

    let config = Config::load(
        dir.join("config.yaml").to_str().unwrap(),
        dir.join("sites.yaml").to_str().unwrap(),
    )
    .unwrap();
    let engine = ReseedEngine::new(Arc::new(config)).await.unwrap();

    Harness {
        engine,
        state: qb_state,
        site_state,
        _dir: TempDir(dir),
    }
}

fn local_pieces_hash(local_torrent: &[u8]) -> String {
    sh_core::parser::parse_bytes(local_torrent, "movie.torrent", "")
        .unwrap()
        .pieces_hash
}

// ---------- 用例 ----------

/// 主链路：匹配 → 下载 → 解析 → 添加成功，表单字段按 auto_start/skip_hash_check 双写。
#[tokio::test]
async fn pipeline_adds_torrent_with_expected_form_fields() {
    let pieces: Vec<u8> = (0u8..20).collect();
    let local = make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    );
    let (local_info_hash, local_pieces) = {
        let parsed = sh_core::parser::parse_bytes(&local, "movie.torrent", "").unwrap();
        (parsed.info_hash, parsed.pieces_hash)
    };
    assert_eq!(local_pieces, local_pieces_hash(&local));

    // 站上种子：pieces 相同、name 不同 → info_hash 不同
    let site_torrent = make_torrent(
        "movie-site.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    );
    let site_info_hash = sh_core::parser::parse_bytes(&site_torrent, "movie-site.torrent", "")
        .unwrap()
        .info_hash;

    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        // 源种子必须在下载器里（否则阶段 3 整颗跳过）
        inner.qb_torrents = vec![(local_info_hash.clone(), "Z:/Downloads".to_string())];
        // add 成功后 qB 应出现目标种子；阶段 3 会回查确认
        inner.add_hash = Some(site_info_hash);
        Arc::new(inner)
    };

    let site_state = {
        let s = MockState::new();
        let mut inner = Arc::try_unwrap(s).ok().unwrap();
        inner.pieces_map.insert(local_pieces.clone(), 101);
        inner.download_body = site_torrent;
        Arc::new(inner)
    };

    let h = build_harness(qb_state.clone(), site_state).await;
    h.engine.start().await.unwrap();
    let stats = h.engine.run(&RunOptions::default()).await.unwrap();

    assert_eq!(stats.total_torrents, 1, "扫描数");
    assert_eq!(stats.matched_count, 1, "匹配数");
    assert_eq!(stats.succeeded_count, 1, "成功数");
    assert_eq!(stats.failed_count, 0, "失败数");

    let adds = h.state.requests_matching("POST", "/api/v2/torrents/add");
    assert_eq!(adds.len(), 1, "应只发起一次 add");
    let add = &adds[0];
    assert!(
        add.contains("skip_checking"),
        "skip_hash_check 应写入: {add}"
    );
    assert!(add.contains("seedMode"), "qB 5.3 需双写 seedMode: {add}");
    assert!(!add.contains("autoTMM"), "代码不写 autoTMM，断言防止误加");
    assert!(add.contains("savepath"), "源种子 save_path 应透传: {add}");
    // auto_start=false → paused=true + stopped=true（qB 5.3 双写）
    assert!(add.contains("paused"), "paused 字段缺失");
    assert!(add.contains("stopped"), "stopped 字段缺失");
    assert!(add.contains("SeedHound"), "tag 应写入: {add}");
    // auto_start=false 时不应调用 resume
    assert!(h
        .state
        .requests_matching("POST", "/api/v2/torrents/resume")
        .is_empty());
}

#[tokio::test]
async fn pipeline_reconciles_add_success_not_visible_in_short_poll() {
    let (pieces, local_info, _site_info, site_body) = seed_pair();
    let pieces_hash = local_pieces_hash(&make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    ));
    let site_info = sh_core::parser::parse_bytes(&site_body, "site.torrent", "")
        .unwrap()
        .info_hash;
    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info, "Z:/Downloads".into())];
        inner.add_hash = Some(site_info);
        // 前 16 次单查（4 秒短轮询）看不到，阶段末第 17 次补查看得到
        inner.deferred_visible_after = 17;
        Arc::new(inner)
    };
    let site_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.pieces_map.insert(pieces_hash, 307);
        inner.download_body = site_body;
        Arc::new(inner)
    };
    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();
    let stats = h.engine.run(&RunOptions::default()).await.unwrap();
    assert_eq!(stats.matched_count, 1);
    assert_eq!(stats.succeeded_count, 1, "阶段末对账应补记为成功");
    assert_eq!(stats.failed_count, 0, "短轮询失败不应在可对账时计失败");
    let full_snapshots = {
        let reqs = h.state.requests.lock().unwrap();
        reqs.iter()
            .filter(|(m, p, _)| {
                m == "GET" && p.starts_with("/api/v2/torrents/info") && !p.contains("hashes=")
            })
            .count()
    };
    assert_eq!(full_snapshots, 1, "阶段末对账走单查，不再拉全量快照");
    let single_queries = {
        let reqs = h.state.requests.lock().unwrap();
        reqs.iter()
            .filter(|(m, p, _)| {
                m == "GET" && p.starts_with("/api/v2/torrents/info") && p.contains("hashes=")
            })
            .count()
    };
    assert!(
        single_queries >= 17,
        "16 次短轮询 + 至少 1 次对账补查: {single_queries}"
    );
}

/// qB 409：目标已在下载器，记为 already_in_downloader，不计失败、不重试。
#[tokio::test]
async fn pipeline_treats_409_as_already_in_downloader() {
    let pieces: Vec<u8> = (0u8..20).collect();
    let local = make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    );
    let (local_info_hash, local_pieces) = {
        let parsed = sh_core::parser::parse_bytes(&local, "movie.torrent", "").unwrap();
        (parsed.info_hash, parsed.pieces_hash)
    };

    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info_hash, "Z:/Downloads".to_string())];
        inner.add_response = (409, String::new());
        Arc::new(inner)
    };
    let site_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.pieces_map.insert(local_pieces, 202);
        inner.download_body = make_torrent(
            "movie-site.mkv",
            "http://tracker.example.com/announce",
            &pieces,
            1_000_000,
        );
        Arc::new(inner)
    };

    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();
    let stats = h.engine.run(&RunOptions::default()).await.unwrap();

    assert_eq!(stats.matched_count, 1);
    assert_eq!(stats.already_in_downloader, 1, "409 应记「已在下载器」");
    assert_eq!(stats.succeeded_count, 0);
    assert_eq!(stats.failed_count, 0, "409 是良性终态，不应计失败");
}

fn seed_pair() -> (Vec<u8>, String, String, Vec<u8>) {
    let pieces: Vec<u8> = (0u8..20).collect();
    let local = make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    );
    let local_info = sh_core::parser::parse_bytes(&local, "movie.torrent", "")
        .unwrap()
        .info_hash;
    let site = make_torrent(
        "movie-site.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    );
    let site_info = sh_core::parser::parse_bytes(&site, "movie-site.torrent", "")
        .unwrap()
        .info_hash;
    (pieces, local_info, site_info, site)
}

#[tokio::test]
async fn pipeline_auto_start_confirms_and_resumes_stopped_torrent() {
    let (pieces, local_info, site_info, site_body) = seed_pair();
    let pieces_hash = local_pieces_hash(&make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    ));
    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info, "Z:/Downloads".into())];
        inner.add_hash = Some(site_info);
        Arc::new(inner)
    };
    let site_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.pieces_map.insert(pieces_hash, 301);
        inner.download_body = site_body;
        Arc::new(inner)
    };
    let h = build_harness_with(
        qb_state,
        site_state,
        HarnessOptions {
            auto_start: true,
            ..Default::default()
        },
    )
    .await;
    h.engine.start().await.unwrap();
    let stats = h.engine.run(&RunOptions::default()).await.unwrap();
    assert_eq!(stats.succeeded_count, 1);
    let adds = h.state.requests_matching("POST", "/api/v2/torrents/add");
    assert_eq!(adds.len(), 1);
    let paused = adds[0]
        .split("name=\"paused\"")
        .nth(1)
        .unwrap()
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap()
        .trim();
    let stopped = adds[0]
        .split("name=\"stopped\"")
        .nth(1)
        .unwrap()
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap()
        .trim();
    assert_eq!(
        (paused, stopped),
        ("false", "false"),
        "auto_start=true 应请求直接开始: {}",
        adds[0]
    );
    assert_eq!(
        h.state
            .requests_matching("POST", "/api/v2/torrents/resume")
            .len(),
        1,
        "qB 落库为暂停态时应补一次 resume"
    );
}

#[tokio::test]
async fn pipeline_dry_run_reports_matches_without_adding() {
    let (pieces, local_info, _site_info, site_body) = seed_pair();
    let pieces_hash = local_pieces_hash(&make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    ));
    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info, "Z:/Downloads".into())];
        Arc::new(inner)
    };
    let site_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.pieces_map.insert(pieces_hash, 302);
        inner.download_body = site_body;
        Arc::new(inner)
    };
    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();
    let stats = h
        .engine
        .run(&RunOptions {
            dry_run: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(stats.matched_count, 1);
    assert_eq!(stats.succeeded_count, 0);
    assert_eq!(stats.failed_count, 0);
    assert!(h
        .state
        .requests_matching("POST", "/api/v2/torrents/add")
        .is_empty());
    assert!(h
        .site_state
        .requests_matching("GET", "/download.php")
        .is_empty());
}

#[tokio::test]
async fn pipeline_counts_add_failure() {
    let (pieces, local_info, _site_info, site_body) = seed_pair();
    let pieces_hash = local_pieces_hash(&make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    ));
    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info, "Z:/Downloads".into())];
        inner.add_response = (500, "add failed".into());
        Arc::new(inner)
    };
    let site_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.pieces_map.insert(pieces_hash, 303);
        inner.download_body = site_body;
        Arc::new(inner)
    };
    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();
    let stats = h.engine.run(&RunOptions::default()).await.unwrap();
    assert_eq!(stats.matched_count, 1);
    assert_eq!(stats.succeeded_count, 0);
    assert_eq!(stats.failed_count, 1, "添加失败必须计入失败");
    assert_eq!(
        h.state
            .requests_matching("POST", "/api/v2/torrents/add")
            .len(),
        1
    );
}

#[tokio::test]
async fn pipeline_counts_invalid_torrent_body() {
    let (pieces, local_info, _site_info, _site_body) = seed_pair();
    let pieces_hash = local_pieces_hash(&make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    ));
    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info, "Z:/Downloads".into())];
        Arc::new(inner)
    };
    let site_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.pieces_map.insert(pieces_hash, 304);
        inner.download_body = b"<html>account disabled</html>".to_vec();
        Arc::new(inner)
    };
    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();
    let stats = h.engine.run(&RunOptions::default()).await.unwrap();
    assert_eq!(stats.matched_count, 1);
    assert_eq!(stats.succeeded_count, 0);
    assert_eq!(stats.failed_count, 1, "非 torrent 响应应计入失败");
    assert!(h
        .state
        .requests_matching("POST", "/api/v2/torrents/add")
        .is_empty());
}

#[tokio::test]
async fn pipeline_no_match_leaves_stats_empty() {
    let (_pieces, local_info, _site_info, _site_body) = seed_pair();
    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info, "Z:/Downloads".into())];
        Arc::new(inner)
    };
    let site_state = MockState::new();
    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();
    let stats = h.engine.run(&RunOptions::default()).await.unwrap();
    assert_eq!(stats.total_torrents, 1);
    assert_eq!(stats.matched_count, 0);
    assert_eq!(stats.succeeded_count, 0);
    assert_eq!(stats.failed_count, 0);
    assert!(h
        .state
        .requests_matching("POST", "/api/v2/torrents/add")
        .is_empty());
}

#[tokio::test]
async fn pipeline_negative_cache_skips_repeated_no_match_queries() {
    let (_pieces, local_info, _site_info, _site_body) = seed_pair();
    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info, "Z:/Downloads".into())];
        Arc::new(inner)
    };
    let site_state = MockState::new();
    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();

    let first = h.engine.run(&RunOptions::default()).await.unwrap();
    assert_eq!(first.matched_count, 0);
    let after_first = h
        .site_state
        .requests_matching("POST", "/api/pieces-hash")
        .len();
    assert_eq!(after_first, 1, "首轮应查询一次");

    let second = h.engine.run(&RunOptions::default()).await.unwrap();
    assert_eq!(second.matched_count, 0);
    let after_second = h
        .site_state
        .requests_matching("POST", "/api/pieces-hash")
        .len();
    assert_eq!(
        after_second, after_first,
        "第二轮应命中负缓存，不再发站点查询"
    );
}

#[tokio::test]
async fn pipeline_negative_cache_does_not_cache_http_failure() {
    let (_pieces, local_info, _site_info, _site_body) = seed_pair();
    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info, "Z:/Downloads".into())];
        Arc::new(inner)
    };
    let site_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.pieces_status = 500;
        Arc::new(inner)
    };
    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();

    let _ = h.engine.run(&RunOptions::default()).await.unwrap();
    let after_first = h
        .site_state
        .requests_matching("POST", "/api/pieces-hash")
        .len();
    assert!(after_first >= 1, "首轮应尝试查询");

    let _ = h.engine.run(&RunOptions::default()).await.unwrap();
    let after_second = h
        .site_state
        .requests_matching("POST", "/api/pieces-hash")
        .len();
    assert!(
        after_second > after_first,
        "500 结果不能写负缓存，第二轮必须重查"
    );
}

#[tokio::test]
async fn pipeline_skips_torrents_missing_from_downloader() {
    let (pieces, _local_info, _site_info, site_body) = seed_pair();
    let pieces_hash = local_pieces_hash(&make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    ));
    let qb_state = MockState::new();
    let site_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.pieces_map.insert(pieces_hash, 305);
        inner.download_body = site_body;
        Arc::new(inner)
    };
    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();
    let stats = h.engine.run(&RunOptions::default()).await.unwrap();
    assert_eq!(stats.matched_count, 1);
    assert_eq!(stats.succeeded_count, 0);
    assert!(h
        .state
        .requests_matching("POST", "/api/v2/torrents/add")
        .is_empty());
}

#[tokio::test]
async fn pipeline_unknown_site_filter_returns_early() {
    let (_pieces, local_info, _site_info, _site_body) = seed_pair();
    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info, "Z:/Downloads".into())];
        Arc::new(inner)
    };
    let site_state = MockState::new();
    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();
    let stats = h
        .engine
        .run(&RunOptions {
            site_name: Some("__none__".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(stats.total_torrents, 1);
    assert_eq!(stats.matched_count, 0);
    assert!(
        h.site_state
            .requests_matching("POST", "/api/pieces-hash")
            .is_empty(),
        "未知站点过滤不应发起站点查询"
    );
}

#[tokio::test]
async fn pipeline_cancel_before_add_still_returns_partial_stats() {
    let (pieces, local_info, _site_info, site_body) = seed_pair();
    let pieces_hash = local_pieces_hash(&make_torrent(
        "movie.mkv",
        "http://tracker.example.com/announce",
        &pieces,
        1_000_000,
    ));
    let qb_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.qb_torrents = vec![(local_info, "Z:/Downloads".into())];
        Arc::new(inner)
    };
    let site_state = {
        let mut inner = Arc::try_unwrap(MockState::new()).ok().unwrap();
        inner.pieces_map.insert(pieces_hash, 306);
        inner.download_body = site_body;
        Arc::new(inner)
    };
    let h = build_harness(qb_state, site_state).await;
    h.engine.start().await.unwrap();
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let stats = h
        .engine
        .run(&RunOptions {
            cancel: Some(cancel),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(stats.total_torrents, 1);
    assert!(h
        .state
        .requests_matching("POST", "/api/v2/torrents/add")
        .is_empty());
}

#[tokio::test]
async fn pipeline_jackett_mode_without_jackett_falls_back() {
    let qb_state = MockState::new();
    let site_state = MockState::new();
    let h = build_harness_with(
        qb_state,
        site_state,
        HarnessOptions {
            mode: "jackett".into(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(h.engine.mode(), "pieces_hash");
}
