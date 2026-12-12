//! 站点 HTTP 客户端：对齐 Python src/network/client.py 的全部行为语义。
//!
//! - 全局信号量限流 + host 级下载间隔（含指数感知的 backoff 因子）
//! - 限流响应解析（"N分钟后"/"N秒后"文案 → 等待秒数 → 放大 host backoff）
//! - 硬失败短路（401/403/404/405/410、DNS 失败、证书错误不重试）
//! - HTML 错误页检测（登录/权限/删除/404 → 死种标记）
//! - 429 Retry-After 处理
//! - 死种缓存（内存 + 可选持久化回调）

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, Semaphore};

use crate::error::EngineError;

/// 与 Python DEAD_TORRENT_PATTERNS 对齐。
/// 返回原因码（用于日志与死种标记），None 表示未识别。
pub fn detect_html_reason(data: &[u8]) -> Option<&'static str> {
    let text = String::from_utf8_lossy(data);
    let t = text.as_ref();
    // 顺序即优先级，与 Python 列表序一致
    if t.contains("没有权限")
        || t.contains("没有该权限")
        || t.contains("无权访问")
        || t.contains("无权限")
    {
        return Some("permission_denied");
    }
    let lower = t.to_lowercase();
    if t.contains("种子已删除")
        || t.contains("已被删除")
        || t.contains("已被移除")
        || (lower.contains("torrent") && (lower.contains("deleted") || lower.contains("removed")))
    {
        return Some("torrent_deleted");
    }
    if t.contains("不存在")
        || lower.contains("not found")
        || lower.contains("no such")
        || lower.contains("404")
    {
        return Some("not_found");
    }
    // Python 正则 sign.?in 兼容 sign in / sign-in / signin 三种形式
    if t.contains("未登录")
        || t.contains("请登录")
        || t.contains("账号被禁用")
        || t.contains("账号已停用")
        || t.contains("帐号被禁用")
        || t.contains("帐号已停用")
        || lower.contains("login")
        || lower.contains("sign in")
        || lower.contains("sign-in")
        || lower.contains("signin")
        || lower.contains("account disabled")
        || lower.contains("account disabed")
        || lower.contains("account suspended")
        || lower.contains("account banned")
    {
        return Some("auth_required");
    }
    if t.contains("禁止访问")
        || lower.contains("access denied")
        || lower.contains("forbidden")
        || lower.contains("403")
    {
        return Some("forbidden");
    }
    None
}

/// 短文本错误页：账号被停用/封禁。常见站点直接返回
/// `account disabled or parked`，不是 torrent；识别为凭据错误，避免每颗种子重复下载。
pub fn detect_text_auth_error(data: &[u8]) -> Option<&'static str> {
    if data.len() > 500 {
        return None;
    }
    let text = String::from_utf8_lossy(data);
    let lower = text.to_lowercase();
    if lower.contains("account disabled")
        || lower.contains("account disabed")
        || lower.contains("account has been disabled")
        || lower.contains("account has been disabed")
        || lower.contains("account suspended")
        || lower.contains("account banned")
        || text.contains("账号被禁用")
        || text.contains("账号已停用")
        || text.contains("账号停用")
        || text.contains("帐号被禁用")
        || text.contains("帐号已停用")
    {
        Some("auth_required")
    } else {
        None
    }
}

/// 按字节上限截取字符串前缀，保证不切断 UTF-8 字符。
fn char_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = 0;
    for (i, ch) in text.char_indices() {
        if i + ch.len_utf8() > max_bytes {
            break;
        }
        end = i + ch.len_utf8();
    }
    &text[..end]
}

/// reqwest 请求错误 → 下载原因：超时单独标记（用于站点超时熔断）。
fn request_error_reason(err: &reqwest::Error) -> DownloadReason {
    if err.is_timeout() {
        DownloadReason::Timeout
    } else {
        DownloadReason::ConnectionError
    }
}

/// 与 Python RATE_LIMIT_HINT_PATTERNS / RATE_LIMIT_KEYWORDS 对齐。
/// 返回建议等待秒数；None 表示非限流响应。
pub fn parse_rate_limit_response(data: &[u8]) -> Option<f64> {
    if data.len() > 10000 {
        return None;
    }
    let text = String::from_utf8_lossy(data);
    let first = char_prefix(&text, 500);
    let has_keyword = RATE_LIMIT_KEYWORDS.iter().any(|kw| first.contains(kw));
    if !has_keyword {
        return None;
    }
    if let Some(delay) = extract_hint_delay(first) {
        Some(delay.max(10.0))
    } else {
        Some(60.0)
    }
}

/// Python `_is_likely_text_error`：短文本（<500B）且非 HTML 的限流提示。
pub fn is_likely_text_error(data: &[u8]) -> Option<f64> {
    if data.len() > 500 {
        return None;
    }
    let head = &data[..data.len().min(200)];
    let head_lower: Vec<u8> = head.iter().map(|b| b.to_ascii_lowercase()).collect();
    if head_lower.windows(5).any(|w| w == b"<html")
        || head_lower.windows(9).any(|w| w == b"<!doctype")
    {
        return None;
    }
    let text = String::from_utf8_lossy(data);
    let first = char_prefix(&text, 200);
    let has_keyword = RATE_LIMIT_KEYWORDS.iter().any(|kw| first.contains(kw));
    if !has_keyword {
        return None;
    }
    if let Some(delay) = extract_hint_delay(first) {
        Some(delay.max(10.0))
    } else {
        Some(60.0)
    }
}

const RATE_LIMIT_KEYWORDS: &[&str] = &["频繁", "rate limit", "too many", "请稍后", "请稍候"];

/// 限流提示正则（中文在前、英文在后，与 Python `_RATE_LIMIT_PATTERNS` 同序）。
/// 该函数在下载重试热路径上，编译结果全局缓存一次，不在每次调用里 `Regex::new`。
static HINT_PATTERNS: std::sync::OnceLock<Vec<(regex::Regex, bool)>> = std::sync::OnceLock::new();

fn hint_patterns() -> &'static [(regex::Regex, bool)] {
    HINT_PATTERNS.get_or_init(|| {
        [
            (r"(\d+)\s*分钟后", true),
            (r"(\d+)\s*秒后", false),
            (r"wait\s+(\d+)\s+minute", true),
            (r"try\s+again\s+in\s+(\d+)\s+second", false),
            (r"retry\s+after\s+(\d+)\s+second", false),
        ]
        .into_iter()
        .filter_map(|(pat, is_minute)| regex::Regex::new(pat).ok().map(|re| (re, is_minute)))
        .collect()
    })
}

/// "(\d+)\s*分钟后" / "(\d+)\s*秒后" / "wait N minute(s)" / "try again in N second(s)" / "retry after N second(s)"
fn extract_hint_delay(text: &str) -> Option<f64> {
    // 中文不受 to_lowercase 影响，英文统一小写匹配：一次小写化即可覆盖两类模式。
    let lower = text.to_lowercase();
    for (re, is_minute) in hint_patterns() {
        if let Some(v) = re
            .captures(&lower)
            .and_then(|caps| caps.get(1))
            .and_then(|m| m.as_str().parse::<f64>().ok())
        {
            return Some(if *is_minute { v * 60.0 } else { v });
        }
    }
    None
}

/// 这些状态码是硬失败，重试不会成功。
const NON_RETRYABLE_HTTP_STATUS: &[u16] = &[401, 403, 404, 405, 410];

/// DNS / 证书类硬失败的错误消息特征（小写子串匹配）。
const NON_RETRYABLE_ERROR_HINTS: &[&str] = &[
    "getaddrinfo failed",
    "name or service not known",
    "certificate verify failed",
    "certificateverifyfailed",
    "clientconnectorcertificateerror",
    "ssl: certificate_verify_failed",
    "dns error",
    "error building cert",
];

pub fn is_non_retryable_error(message: &str) -> bool {
    let low = message.to_lowercase();
    NON_RETRYABLE_ERROR_HINTS.iter().any(|h| low.contains(h))
}

/// 下载失败原因码（与 Python 版字符串对齐，便于日志对照）。
#[derive(Debug, Clone, PartialEq)]
pub enum DownloadReason {
    Ok,
    DeadCached,
    Timeout,
    ConnectionError,
    AuthRedirect,
    RateLimit,
    TooShort,
    /// html_<reason>
    HtmlReason(String),
    /// http_<code>
    HttpStatus(u16),
    /// 重试次数耗尽仍超时
    TimeoutExhausted,
}

impl DownloadReason {
    pub fn as_str(&self) -> String {
        match self {
            DownloadReason::Ok => "ok".into(),
            DownloadReason::DeadCached => "dead_cached".into(),
            DownloadReason::Timeout => "timeout".into(),
            DownloadReason::ConnectionError => "connection_error".into(),
            DownloadReason::AuthRedirect => "auth_redirect".into(),
            DownloadReason::RateLimit => "rate_limit".into(),
            DownloadReason::TooShort => "too_short".into(),
            DownloadReason::HtmlReason(r) => format!("html_{r}"),
            DownloadReason::HttpStatus(s) => format!("http_{s}"),
            DownloadReason::TimeoutExhausted => "timeout".into(),
        }
    }
}

/// 死种缓存：内存集合 + 可选持久化回调。
pub struct DeadTorrentCache {
    dead: Mutex<HashSet<(String, i64)>>,
    persist: Option<Box<dyn Fn(String, i64) + Send + Sync>>,
}

impl DeadTorrentCache {
    pub fn new() -> Self {
        Self {
            dead: Mutex::new(HashSet::new()),
            persist: None,
        }
    }

    pub fn with_persist<F: Fn(String, i64) + Send + Sync + 'static>(f: F) -> Self {
        Self {
            dead: Mutex::new(HashSet::new()),
            persist: Some(Box::new(f)),
        }
    }

    pub async fn is_dead(&self, site: &str, torrent_id: i64) -> bool {
        self.dead
            .lock()
            .await
            .contains(&(site.to_string(), torrent_id))
    }

    pub async fn mark_dead(&self, site: &str, torrent_id: i64) {
        self.dead
            .lock()
            .await
            .insert((site.to_string(), torrent_id));
        if let Some(f) = &self.persist {
            f(site.to_string(), torrent_id);
        }
    }

    /// 启动时灌入持久化数据（Python seed()）。
    pub async fn seed(&self, entries: Vec<(String, i64)>) {
        let mut dead = self.dead.lock().await;
        for e in entries {
            dead.insert(e);
        }
    }

    pub async fn size(&self) -> usize {
        self.dead.lock().await.len()
    }
}

impl Default for DeadTorrentCache {
    fn default() -> Self {
        Self::new()
    }
}

/// SiteClient 参数（对齐 Python SiteClient.__init__ 的默认值）。
#[derive(Debug, Clone)]
pub struct SiteClientConfig {
    pub concurrency: usize,
    pub api_timeout_secs: f64,
    pub download_timeout_secs: f64,
    pub retry_count: u32,
    pub retry_delay_secs: f64,
    pub download_interval_secs: f64,
    /// 阶段2 站点 API 的起始间隔；429 后自适应放大并持久化。
    pub api_interval_secs: f64,
    /// host -> interval 覆盖
    pub host_intervals: HashMap<String, f64>,
    /// domain -> cookie 字符串
    pub site_cookies: HashMap<String, String>,
}

impl Default for SiteClientConfig {
    /// 对齐 Python `SiteClient.__init__`：默认值全部取 `DEFAULTS["global"][...]`，
    /// 不在这里复制一份字面量（早前 15/60/0.3/5 与配置默认值互相矛盾）。
    fn default() -> Self {
        use sh_core::config::defaults;
        Self {
            concurrency: defaults::GLOBAL_CONCURRENCY,
            api_timeout_secs: defaults::GLOBAL_API_TIMEOUT,
            download_timeout_secs: defaults::GLOBAL_DOWNLOAD_TIMEOUT,
            retry_count: defaults::GLOBAL_RETRY_COUNT,
            retry_delay_secs: defaults::GLOBAL_RETRY_DELAY,
            download_interval_secs: defaults::GLOBAL_DOWNLOAD_INTERVAL,
            api_interval_secs: defaults::GLOBAL_API_INTERVAL,
            host_intervals: HashMap::new(),
            site_cookies: HashMap::new(),
        }
    }
}

/// host 级节流状态（per-host interval + backoff 因子）。
#[derive(Default)]
struct HostThrottle {
    last_request: Option<Instant>,
    backoff: f64,
}

/// 阶段2 API 的自适应节流状态。
///
/// - `next_allowed` 是下一个可用时隙，多个批次任务会按 interval 排队；
/// - `blocked_until` 是 429 返回的冷却截止时刻，优先级高于时隙；
/// - 429 时间隔翻倍，连续成功后缓慢回落，收敛到该站不触发限流的间隔。
#[derive(Default)]
struct ApiThrottle {
    next_allowed: Option<Instant>,
    blocked_until: Option<Instant>,
    interval_secs: f64,
    success_streak: u32,
}

impl ApiThrottle {
    fn new(interval_secs: f64) -> Self {
        Self {
            next_allowed: None,
            blocked_until: None,
            interval_secs: if interval_secs.is_finite() {
                interval_secs.max(0.0)
            } else {
                API_MAX_INTERVAL_SECS
            },
            success_streak: 0,
        }
    }
}

const API_MIN_INTERVAL_SECS: f64 = 0.5;
const API_MAX_INTERVAL_SECS: f64 = 120.0;
const API_DECAY_AFTER_SUCCESSES: u32 = 8;
const API_DECAY_FACTOR: f64 = 0.8;

/// 持久化回调：把收敛后的间隔写回 SQLite。
pub type ApiIntervalPersist = Box<dyn Fn(String, f64) + Send + Sync>;

pub struct SiteClient {
    http: reqwest::Client,
    download_http: reqwest::Client,
    semaphore: Arc<Semaphore>,
    config: SiteClientConfig,
    dead_cache: Arc<DeadTorrentCache>,
    host_throttle: Arc<Mutex<HashMap<String, HostThrottle>>>,
    api_throttle: Arc<Mutex<HashMap<String, ApiThrottle>>>,
    persist_api_interval: Option<ApiIntervalPersist>,
}

impl SiteClient {
    pub fn new(
        config: SiteClientConfig,
        dead_cache: Arc<DeadTorrentCache>,
    ) -> Result<Self, EngineError> {
        Self::new_with_rate_limits(config, dead_cache, HashMap::new(), None)
    }

    /// 构造时载入上次持久化的 API 间隔，并注册写回回调。
    pub fn new_with_rate_limits(
        config: SiteClientConfig,
        dead_cache: Arc<DeadTorrentCache>,
        initial_api_intervals: HashMap<String, f64>,
        persist_api_interval: Option<ApiIntervalPersist>,
    ) -> Result<Self, EngineError> {
        // force_close 等价：pool_max_idle_per_host(0) 连接用完即关，
        // 规避 PT 站长连接静默断开（PYTHON-INDEX §5.1）
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs_f64(config.api_timeout_secs))
            .user_agent("SeedHound-RS/1.0")
            .build()?;
        // 下载走独立 client（更长超时），同样 force_close
        let download_http = reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs_f64(config.download_timeout_secs))
            .user_agent("SeedHound-RS/1.0")
            .build()?;
        let api_throttle = initial_api_intervals
            .into_iter()
            .map(|(host, interval)| {
                (
                    host,
                    ApiThrottle::new(interval.max(config.api_interval_secs)),
                )
            })
            .collect();
        Ok(Self {
            http,
            download_http,
            semaphore: Arc::new(Semaphore::new(config.concurrency)),
            config,
            dead_cache,
            host_throttle: Arc::new(Mutex::new(HashMap::new())),
            api_throttle: Arc::new(Mutex::new(api_throttle)),
            persist_api_interval,
        })
    }

    pub fn dead_cache(&self) -> &Arc<DeadTorrentCache> {
        &self.dead_cache
    }

    /// host 级下载间隔（对齐 Python get_bytes 的 host lock + backoff 逻辑）。
    async fn wait_host_slot(&self, url: &str) {
        let host = match url::Url::parse(url) {
            Ok(u) => u.host_str().unwrap_or("").to_string(),
            Err(_) => String::new(),
        };
        if host.is_empty() {
            return;
        }
        let interval = self
            .config
            .host_intervals
            .get(&host)
            .copied()
            .unwrap_or(self.config.download_interval_secs);
        if interval <= 0.0 {
            return;
        }
        loop {
            let wait = {
                let mut throttle = self.host_throttle.lock().await;
                let t = throttle.entry(host.clone()).or_default();
                let backoff = if t.backoff > 0.0 { t.backoff } else { 1.0 };
                let need = Duration::from_secs_f64(interval * backoff);
                let Some(last) = t.last_request else {
                    t.last_request = Some(Instant::now());
                    return;
                };
                let elapsed = last.elapsed();
                if elapsed >= need {
                    t.last_request = Some(Instant::now());
                    return;
                }
                need - elapsed
            };
            tokio::time::sleep(wait).await;
        }
    }

    /// 按 URL host 查找站点 Cookie（sites.yaml cookie/cookies）。
    ///
    /// Python 版把站点 cookie 按域注入 aiohttp cookie_jar，所有请求自动携带；
    /// Rust 移植初期只收集未注入，导致 CF/登录保护的站点查询 403
    /// （实测 1ptba：无 cookie 403、带 cookie 200）。
    fn site_cookie_for(&self, url: &str) -> Option<String> {
        let host = url::Url::parse(url).ok()?.host_str()?.to_string();
        self.config
            .site_cookies
            .iter()
            .find_map(|(site_url, cookie)| {
                let site_url = url::Url::parse(site_url).ok()?;
                let site_host = site_url.host_str()?;
                if site_host == host {
                    Some(cookie.clone())
                } else {
                    None
                }
            })
    }

    fn host_of(url: &str) -> String {
        url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_string()))
            .unwrap_or_default()
    }

    /// 阶段2 API 的 host 级时隙：同一 host 的批次按自适应间隔排队。
    async fn wait_api_slot(&self, url: &str) {
        let host = Self::host_of(url);
        if host.is_empty() {
            return;
        }
        let base = self.config.api_interval_secs;
        loop {
            let wait = {
                let mut map = self.api_throttle.lock().await;
                let t = map
                    .entry(host.clone())
                    .or_insert_with(|| ApiThrottle::new(base));
                let now = Instant::now();
                if let Some(blocked) = t.blocked_until {
                    if blocked > now {
                        blocked - now
                    } else {
                        t.blocked_until = None;
                        let next = t.next_allowed.unwrap_or(now);
                        if next <= now {
                            t.next_allowed = Some(now + Duration::from_secs_f64(t.interval_secs));
                            return;
                        }
                        next - now
                    }
                } else {
                    let next = t.next_allowed.unwrap_or(now);
                    if next <= now {
                        t.next_allowed = Some(now + Duration::from_secs_f64(t.interval_secs));
                        return;
                    }
                    next - now
                }
            };
            if wait.is_zero() {
                return;
            }
            tokio::time::sleep(wait).await;
        }
    }

    /// 429：先按 Retry-After 冷却，再把该 host 的间隔翻倍。冷却和时隙分开，
    /// 避免把所有批次都永久压到 45 秒；连续成功后 `note_api_success` 再慢慢回落。
    async fn note_api_429(&self, url: &str, retry_after: f64) {
        let host = Self::host_of(url);
        if host.is_empty() {
            return;
        }
        let retry = if retry_after.is_finite() {
            retry_after.clamp(0.05, 300.0)
        } else {
            5.0
        };
        let (old, new) = {
            let mut map = self.api_throttle.lock().await;
            let t = map.entry(host.clone()).or_insert_with(ApiThrottle::default);
            let old = t.interval_secs;
            // Retry-After 是服务器给出的最低等待时间，直接作为间隔下限，
            // 避免从 1s 开始连续撞 429 才慢慢翻倍。
            t.interval_secs = (old.max(API_MIN_INTERVAL_SECS) * 2.0)
                .max(2.0)
                .max(retry + 1.0)
                .min(API_MAX_INTERVAL_SECS);
            t.success_streak = 0;
            let until = Instant::now() + Duration::from_secs_f64(retry);
            t.blocked_until = Some(until);
            t.next_allowed = Some(match t.next_allowed {
                Some(next) if next > until => next,
                _ => until,
            });
            (old, t.interval_secs)
        };
        if (new - old).abs() > 0.05 {
            self.persist_api_interval(&host, new);
        }
        tracing::info!("站点 {host} API 429，冷却 {retry:.1}s，间隔 {old:.1}s -> {new:.1}s");
    }

    /// 连续成功后逐步缩短间隔，收敛到刚好不触发 429 的值。
    async fn note_api_success(&self, url: &str) {
        let host = Self::host_of(url);
        if host.is_empty() {
            return;
        }
        let base = self.config.api_interval_secs.max(API_MIN_INTERVAL_SECS);
        let mut changed = None;
        {
            let mut map = self.api_throttle.lock().await;
            let t = map.entry(host.clone()).or_insert_with(ApiThrottle::default);
            t.success_streak = t.success_streak.saturating_add(1);
            if t.success_streak >= API_DECAY_AFTER_SUCCESSES && t.interval_secs > base + 0.05 {
                let old = t.interval_secs;
                let new = (old * API_DECAY_FACTOR).max(base);
                t.interval_secs = new;
                t.success_streak = 0;
                if (new - old).abs() > 0.05 {
                    changed = Some((old, new));
                }
            }
        }
        if let Some((old, new)) = changed {
            self.persist_api_interval(&host, new);
            tracing::debug!("站点 {host} API 间隔回落 {old:.1}s -> {new:.1}s");
        }
    }

    fn persist_api_interval(&self, host: &str, interval_secs: f64) {
        if let Some(persist) = &self.persist_api_interval {
            persist(host.to_string(), interval_secs);
        }
    }

    /// 检测到限流后放大该 host 的 backoff（对齐 Python：limit_delay / host_interval）。
    async fn bump_host_backoff(&self, url: &str, limit_delay: f64) {
        let host = match url::Url::parse(url) {
            Ok(u) => u.host_str().unwrap_or("").to_string(),
            Err(_) => String::new(),
        };
        if host.is_empty() {
            return;
        }
        let interval = self
            .config
            .host_intervals
            .get(&host)
            .copied()
            .unwrap_or(self.config.download_interval_secs)
            .max(1.0);
        let factor = (limit_delay / interval).max(1.0);
        let mut throttle = self.host_throttle.lock().await;
        let t = throttle.entry(host).or_default();
        if t.backoff < factor {
            t.backoff = factor;
        }
    }

    /// 单次 GET 下载（对齐 Python get_bytes 全部分支）。
    pub async fn get_bytes(
        &self,
        url: &str,
        site_name: &str,
        torrent_id: i64,
    ) -> (Option<Vec<u8>>, DownloadReason) {
        // host 级节流
        self.wait_host_slot(url).await;

        let _permit = match self.semaphore.acquire().await {
            Ok(p) => p,
            Err(_) => return (None, DownloadReason::ConnectionError),
        };

        let mut dl_req = self.download_http.get(url);
        if let Some(ck) = self.site_cookie_for(url) {
            dl_req = dl_req.header(reqwest::header::COOKIE, ck);
        }
        let resp = match dl_req.send().await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("下载错误 {url}: {e}");
                return (None, request_error_reason(&e));
            }
        };
        // reqwest 默认跟随重定向。Python 版未 follow，对 redirect 到 login 的场景
        // 标记 auth_redirect。这里检查最终 URL 是否跳到了 login 页。
        let final_url = resp.url().clone();
        let status = resp.status();
        let headers = resp.headers().clone();
        // 对齐 Python：错误日志带上 Content-Type 便于定位 HTML/文本错误页
        let content_type = headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let data = match resp.bytes().await {
            Ok(b) => b.to_vec(),
            Err(e) => {
                tracing::warn!("下载错误 {url}: {e}");
                return (None, request_error_reason(&e));
            }
        };

        if !status.is_success() {
            tracing::warn!(
                "下载失败 {url}: HTTP {} (Content-Type: {content_type})",
                status.as_u16()
            );
            // reqwest 已跟随重定向；若最终落在 login 页面（3xx→login 的语义等价）
            if final_url.as_str().to_lowercase().contains("login") {
                tracing::warn!("  站点 {site_name} 需要登录 Cookie，已标记为 auth_required");
                if !site_name.is_empty() && torrent_id > 0 {
                    self.dead_cache.mark_dead(site_name, torrent_id).await;
                }
                return (None, DownloadReason::AuthRedirect);
            }
            if let Some(delay) = parse_rate_limit_response(&data) {
                tracing::warn!(
                    "  服务器返回限流响应 (HTTP {}, Content-Type: {content_type}, 大小 {})",
                    status.as_u16(),
                    data.len()
                );
                self.bump_host_backoff(url, delay).await;
                return (None, DownloadReason::RateLimit);
            }
            // 404/410 是单颗种子已删除/不存在，记入死种缓存；
            // 不能升级成整站严重错误，否则连续几颗死种会跳过整站。
            if matches!(status.as_u16(), 404 | 410) && !site_name.is_empty() && torrent_id > 0 {
                self.dead_cache.mark_dead(site_name, torrent_id).await;
            }
            return (None, DownloadReason::HttpStatus(status.as_u16()));
        }

        let head_lower: Vec<u8> = data[..data.len().min(200)]
            .iter()
            .map(|b| b.to_ascii_lowercase())
            .collect();
        let is_html = head_lower.windows(5).any(|w| w == b"<html")
            || head_lower.windows(9).any(|w| w == b"<!doctype");

        if is_html {
            let reason = detect_html_reason(&data);
            tracing::warn!(
                "下载返回HTML而非torrent: {url} (Content-Type: {content_type}, 大小: {}, 原因: {})",
                data.len(),
                reason.unwrap_or("未知")
            );
            if let Some(r) = reason {
                if r != "unknown" && !site_name.is_empty() && torrent_id > 0 {
                    self.dead_cache.mark_dead(site_name, torrent_id).await;
                }
                return (None, DownloadReason::HtmlReason(r.to_string()));
            }
            return (None, DownloadReason::HtmlReason("unknown".into()));
        }

        if let Some(reason) = detect_text_auth_error(&data) {
            tracing::warn!(
                "下载返回文本错误而非torrent: {url} (Content-Type: {content_type}, 大小: {}, 原因: {reason})",
                data.len()
            );
            return (None, DownloadReason::HtmlReason(reason.to_string()));
        }

        if let Some(delay) = is_likely_text_error(&data) {
            tracing::warn!(
                "下载返回文本错误而非torrent: {url} (Content-Type: {content_type}, 大小: {})",
                data.len()
            );
            self.bump_host_backoff(url, delay).await;
            return (None, DownloadReason::RateLimit);
        }

        if data.is_empty() || data.len() < 20 {
            tracing::warn!(
                "下载数据过短 ({} 字节): {url} (Content-Type: {content_type})",
                data.len()
            );
            return (None, DownloadReason::TooShort);
        }

        (Some(data), DownloadReason::Ok)
    }

    /// 带重试的下载（对齐 Python try_download：仅 timeout 触发重试）。
    pub async fn try_download(
        &self,
        url: &str,
        site_name: &str,
        torrent_id: i64,
    ) -> (Option<Vec<u8>>, DownloadReason) {
        if !site_name.is_empty()
            && torrent_id > 0
            && self.dead_cache.is_dead(site_name, torrent_id).await
        {
            return (None, DownloadReason::DeadCached);
        }

        for attempt in 0..=self.config.retry_count {
            let (data, reason) = self.get_bytes(url, site_name, torrent_id).await;
            if data.is_some() {
                if attempt > 0 {
                    tracing::info!("下载成功 {url} (第 {attempt} 次重试后恢复)");
                }
                return (data, DownloadReason::Ok);
            }
            if reason == DownloadReason::Timeout && attempt < self.config.retry_count {
                let delay = self.config.retry_delay_secs * (attempt as f64 + 1.0);
                tracing::debug!(
                    "下载超时 {url}，等待 {delay:.1} 秒后重试 ({}/{})",
                    attempt + 1,
                    self.config.retry_count
                );
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            } else {
                return (None, reason);
            }
        }
        (None, DownloadReason::TimeoutExhausted)
    }

    /// POST JSON（对齐 Python post_json：429 处理、硬失败短路、重试计数）。
    pub async fn post_json(
        &self,
        url: &str,
        body: &serde_json::Value,
        headers: Option<&reqwest::header::HeaderMap>,
        retries: u32,
        label: &str,
    ) -> Option<serde_json::Value> {
        let suffix = if label.is_empty() {
            String::new()
        } else {
            format!(" [{label}]")
        };
        let mut last_error = String::new();
        // 首次失败原因：重试恢复时一并打出，便于定位超时/限流（否则只有 DEBUG 可见）
        let mut first_error = String::new();
        let mut attempts = 0u32;

        for attempt in 0..retries.max(1) {
            attempts = attempt + 1;
            self.wait_api_slot(url).await;
            {
                let _permit = match self.semaphore.acquire().await {
                    Ok(p) => p,
                    Err(_) => return None,
                };
                let mut req = self.http.post(url).json(body);
                if let Some(h) = headers {
                    req = req.headers(h.clone());
                }
                if let Some(ck) = self.site_cookie_for(url) {
                    req = req.header(reqwest::header::COOKIE, ck);
                }
                match req.send().await {
                    Ok(resp) => {
                        let status = resp.status();
                        if status.is_success() {
                            match resp.json::<serde_json::Value>().await {
                                Ok(v) => {
                                    if attempt > 0 {
                                        tracing::info!(
                                            "请求成功 {url}{suffix} (第 {attempt} 次重试后恢复，首次错误: {first_error})"
                                        );
                                    }
                                    self.note_api_success(url).await;
                                    return Some(v);
                                }
                                Err(_) => {
                                    // HTTP 200 但非 JSON：表单错误页/登录跳转，不重试
                                    tracing::warn!(
                                        "请求失败 {url}{suffix} (html_invalid_response: HTTP 200 但返回非 JSON，可能是表单错误页或需登录，不重试)"
                                    );
                                    return None;
                                }
                            }
                        }
                        let code = status.as_u16();
                        if code == 429 {
                            let retry_after = resp
                                .headers()
                                .get("Retry-After")
                                .and_then(|v| v.to_str().ok())
                                .and_then(|v| v.parse::<f64>().ok())
                                .unwrap_or(5.0);
                            last_error = format!("HTTP 429 (Retry-After {retry_after}s)");
                            if first_error.is_empty() {
                                first_error = last_error.clone();
                            }
                            tracing::debug!(
                                "{last_error} from {url}{suffix} (attempt {}/{retries})",
                                attempt + 1
                            );
                            // 不在持有全局 permit 时 sleep：只记录冷却和自适应间隔，
                            // 下一轮循环在 wait_api_slot 中等待，让其它站点先用并发槽。
                            self.note_api_429(url, retry_after).await;
                            continue;
                        }
                        last_error = format!("HTTP {code}");
                        if first_error.is_empty() {
                            first_error = last_error.clone();
                        }
                        if NON_RETRYABLE_HTTP_STATUS.contains(&code) {
                            tracing::warn!("请求失败 {url}{suffix} ({last_error}，硬失败不重试)");
                            return None;
                        }
                        tracing::debug!(
                            "{last_error} from {url}{suffix} (attempt {}/{retries})",
                            attempt + 1
                        );
                    }
                    Err(e) => {
                        last_error = e.to_string();
                        if first_error.is_empty() {
                            first_error = last_error.clone();
                        }
                        if is_non_retryable_error(&last_error) {
                            tracing::warn!("请求失败 {url}{suffix} ({last_error}，硬失败不重试)");
                            return None;
                        }
                        tracing::debug!(
                            "请求错误 {url}: {last_error}{suffix} (attempt {}/{retries})",
                            attempt + 1
                        );
                    }
                }
            }
            if attempt + 1 < retries.max(1) {
                let delay = self.config.retry_delay_secs * (attempt as f64 + 1.0);
                tokio::time::sleep(Duration::from_secs_f64(delay)).await;
            }
        }
        tracing::warn!("请求失败 {url}{suffix} ({last_error}, 共尝试 {attempts} 次)");
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_prefix_never_splits_utf8() {
        let text = "中文种子名".repeat(200);
        for limit in [1usize, 2, 3, 500, 999] {
            let head = char_prefix(&text, limit);
            assert!(text.starts_with(head));
            assert!(head.len() <= limit.max(3));
        }
        assert_eq!(char_prefix("abc", 10), "abc");
    }

    #[test]
    fn site_cookie_matches_by_host() {
        let mut cfg = SiteClientConfig::default();
        cfg.site_cookies.insert(
            "https://1ptba.com".to_string(),
            "c_secure_uid=abc; c_secure_pass=def".to_string(),
        );
        let client = SiteClient::new(cfg, Arc::new(DeadTorrentCache::new())).unwrap();
        assert_eq!(
            client
                .site_cookie_for("https://1ptba.com/api/pieces-hash")
                .as_deref(),
            Some("c_secure_uid=abc; c_secure_pass=def")
        );
        // 子域 / 其他站不误配
        assert_eq!(
            client.site_cookie_for("https://api.piggo.me/api/pieces-hash"),
            None
        );
    }

    #[test]
    fn html_reason_detection_matches_python_matrix() {
        assert_eq!(
            detect_html_reason("对不起，您没有权限下载".as_bytes()),
            Some("permission_denied")
        );
        assert_eq!(
            detect_html_reason("你没有该权限！".as_bytes()),
            Some("permission_denied")
        );
        assert_eq!(
            detect_html_reason(b"account disabled or parked"),
            Some("auth_required")
        );
        assert_eq!(
            detect_html_reason(b"account disabed or parked"),
            Some("auth_required")
        );
        assert_eq!(
            detect_html_reason("该种子已删除".as_bytes()),
            Some("torrent_deleted")
        );
        assert_eq!(
            detect_html_reason(b"Torrent was removed by uploader"),
            Some("torrent_deleted")
        );
        assert_eq!(
            detect_html_reason("资源不存在".as_bytes()),
            Some("not_found")
        );
        assert_eq!(
            detect_html_reason("请登录后下载".as_bytes()),
            Some("auth_required")
        );
        // Python 正则 `请登录` 为连续匹配："请先登录"（中间隔字）两边都不命中
        assert_eq!(detect_html_reason("请先登录".as_bytes()), None);
        assert_eq!(detect_html_reason(b"Access Denied"), Some("forbidden"));
        assert_eq!(detect_html_reason("正常页面内容".as_bytes()), None);
    }

    #[test]
    fn rate_limit_parsing_matches_python() {
        // 分钟提示
        let d = parse_rate_limit_response("请求过于频繁，请 5 分钟后重试".as_bytes());
        assert_eq!(d, Some(300.0));
        // 秒提示
        let d = parse_rate_limit_response("操作频繁，请10秒后再试".as_bytes());
        assert_eq!(d, Some(10.0));
        // 有关键词无数字 → 默认 60s
        let d = parse_rate_limit_response("请求过于频繁".as_bytes());
        assert_eq!(d, Some(60.0));
        // 无关键词 → None
        assert_eq!(
            parse_rate_limit_response("normal response".as_bytes()),
            None
        );
        // 英文（关键词大小写敏感，与 Python `in` 一致；"Too many" 大写 T 不命中）
        let d = parse_rate_limit_response(b"too many requests, wait 2 minutes");
        assert_eq!(d, Some(120.0));
        assert_eq!(parse_rate_limit_response(b"Too many requests"), None);
    }

    #[test]
    fn text_error_detection() {
        // 短文本 + 关键词
        let d = is_likely_text_error("rate limit: try again in 30 seconds".as_bytes());
        assert_eq!(d, Some(30.0));
        // HTML 头 → None（交给 html 检测）
        let d = is_likely_text_error(b"<html>too many requests</html>");
        assert_eq!(d, None);
        // 超长 → None
        let long = vec![b'a'; 600];
        assert_eq!(is_likely_text_error(&long), None);
    }

    #[test]
    fn account_disabled_text_is_auth_error() {
        assert_eq!(
            detect_text_auth_error(b"account disabled or parked"),
            Some("auth_required")
        );
        // sbpt 实际返回的站点拼写错误；少一个 l
        assert_eq!(
            detect_text_auth_error(b"account disabed or parked"),
            Some("auth_required")
        );
        assert_eq!(
            detect_text_auth_error("账号已停用".as_bytes()),
            Some("auth_required")
        );
        assert_eq!(detect_text_auth_error(b"normal response"), None);
    }

    #[tokio::test]
    async fn dead_cache_mark_and_query() {
        let cache = DeadTorrentCache::new();
        cache.mark_dead("MTeam", 123).await;
        assert!(cache.is_dead("MTeam", 123).await);
        assert!(!cache.is_dead("MTeam", 124).await);
        assert!(!cache.is_dead("Other", 123).await);
        cache.seed(vec![("HDSky".into(), 9)]).await;
        assert!(cache.is_dead("HDSky", 9).await);
        assert_eq!(cache.size().await, 2);
    }

    #[tokio::test]
    async fn host_throttle_enforces_interval() {
        // 间隔 0.2s：两次请求间应至少间隔 0.2s
        let config = SiteClientConfig {
            download_interval_secs: 0.2,
            ..Default::default()
        };
        let client = SiteClient::new(config, Arc::new(DeadTorrentCache::new())).unwrap();
        let start = Instant::now();
        client.wait_host_slot("https://example.com/a").await;
        client.wait_host_slot("https://example.com/b").await;
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(190), "elapsed {elapsed:?}");
    }

    #[tokio::test]
    async fn api_throttle_blocks_after_429_and_decays() {
        let config = SiteClientConfig {
            api_interval_secs: 0.0,
            ..Default::default()
        };
        let client = SiteClient::new(config, Arc::new(DeadTorrentCache::new())).unwrap();
        client.note_api_429("https://example.com/api", 0.2).await;
        let start = Instant::now();
        client.wait_api_slot("https://example.com/api").await;
        assert!(
            start.elapsed() >= Duration::from_millis(150),
            "429 cooldown should block next slot: {:?}",
            start.elapsed()
        );
        let interval = {
            let map = client.api_throttle.lock().await;
            map.get("example.com").unwrap().interval_secs
        };
        assert!(interval >= 2.0, "interval should grow: {interval}");

        for _ in 0..API_DECAY_AFTER_SUCCESSES {
            client.note_api_success("https://example.com/api").await;
        }
        let interval = {
            let map = client.api_throttle.lock().await;
            map.get("example.com").unwrap().interval_secs
        };
        assert!(interval < 2.0, "interval should decay: {interval}");
        assert!(interval >= API_MIN_INTERVAL_SECS);
    }

    #[tokio::test]
    async fn api_throttle_persists_changed_interval() {
        let saved: TestArc<std::sync::Mutex<Vec<(String, f64)>>> =
            TestArc::new(std::sync::Mutex::new(Vec::new()));
        let client = SiteClient::new_with_rate_limits(
            SiteClientConfig {
                api_interval_secs: 0.0,
                ..Default::default()
            },
            Arc::new(DeadTorrentCache::new()),
            HashMap::new(),
            Some(Box::new({
                let saved = saved.clone();
                move |host, interval| {
                    saved.lock().unwrap().push((host, interval));
                }
            })),
        )
        .unwrap();
        client.note_api_429("https://example.com/api", 0.01).await;
        let saved = saved.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].0, "example.com");
        assert!(saved[0].1 >= 2.0);
    }

    #[tokio::test]
    async fn post_json_retries_429_with_retry_after() {
        let calls = TestArc::new(std::sync::atomic::AtomicUsize::new(0));
        let port = spawn_mock(Box::new({
            let calls = calls.clone();
            move |_path| {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    (
                        429,
                        vec![("Retry-After".to_string(), "0.05".to_string())],
                        b"{}".to_vec(),
                    )
                } else {
                    (200, Vec::new(), br#"{"ok":true}"#.to_vec())
                }
            }
        }))
        .await;
        let client = client_with(5.0, 2, 0.0);
        let start = Instant::now();
        let result = client
            .post_json(
                &format!("http://127.0.0.1:{port}/api/pieces-hash"),
                &serde_json::json!({"pieces_hash": ["a"]}),
                None,
                2,
                "Mock",
            )
            .await;
        assert!(result.is_some());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            start.elapsed() >= Duration::from_millis(40),
            "should honor Retry-After: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn hint_delay_matches_chinese_and_english() {
        assert_eq!(
            extract_hint_delay("请求过于频繁，请 3 分钟后重试"),
            Some(180.0)
        );
        assert_eq!(extract_hint_delay("请 45 秒后重试"), Some(45.0));
        assert_eq!(extract_hint_delay("Try again in 30 seconds"), Some(30.0));
        assert_eq!(
            extract_hint_delay("RATE LIMIT: WAIT 2 MINUTES"),
            Some(120.0)
        );
        assert_eq!(extract_hint_delay("retry after 5 second(s)"), Some(5.0));
        assert_eq!(extract_hint_delay("普通错误，无等待提示"), None);
    }

    /// 默认值必须与配置层单一来源一致（对齐 Python `DEFAULTS["global"]`）。
    #[test]
    fn default_config_follows_global_defaults() {
        use sh_core::config::defaults;
        let cfg = SiteClientConfig::default();
        assert_eq!(cfg.concurrency, defaults::GLOBAL_CONCURRENCY);
        assert_eq!(cfg.api_timeout_secs, defaults::GLOBAL_API_TIMEOUT);
        assert_eq!(cfg.download_timeout_secs, defaults::GLOBAL_DOWNLOAD_TIMEOUT);
        assert_eq!(cfg.retry_count, defaults::GLOBAL_RETRY_COUNT);
        assert_eq!(cfg.retry_delay_secs, defaults::GLOBAL_RETRY_DELAY);
        assert_eq!(
            cfg.download_interval_secs,
            defaults::GLOBAL_DOWNLOAD_INTERVAL
        );
        assert_eq!(cfg.api_interval_secs, defaults::GLOBAL_API_INTERVAL);
    }

    use std::sync::Arc as TestArc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    type MockHandler = Box<dyn Fn(&str) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync>;

    async fn spawn_mock(handler: MockHandler) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = TestArc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 2048];
                    let head_end = loop {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos;
                        }
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    let path = head
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_string();
                    let (status, headers, payload) = handler(&path);
                    let reason = match status {
                        200 => "OK",
                        302 => "Found",
                        403 => "Forbidden",
                        429 => "Too Many Requests",
                        500 => "Internal Server Error",
                        _ => "Error",
                    };
                    let mut resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        payload.len()
                    );
                    for (k, v) in headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str("\r\n");
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(&payload).await;
                    let _ = stream.flush().await;
                });
            }
        });
        port
    }

    fn client_with(timeout: f64, retry: u32, interval: f64) -> SiteClient {
        SiteClient::new(
            SiteClientConfig {
                concurrency: 2,
                api_timeout_secs: timeout,
                download_timeout_secs: timeout,
                retry_count: retry,
                retry_delay_secs: 0.0,
                download_interval_secs: interval,
                api_interval_secs: 0.0,
                host_intervals: HashMap::new(),
                site_cookies: HashMap::new(),
            },
            Arc::new(DeadTorrentCache::new()),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn get_bytes_success_html_dead_and_short() {
        let port = spawn_mock(Box::new(|path| match path {
            "/ok" => (200, Vec::new(), b"012345678901234567890123456789".to_vec()),
            "/html" => (
                200,
                Vec::new(),
                "<html>对不起，您没有权限下载</html>".as_bytes().to_vec(),
            ),
            "/account" => (200, Vec::new(), b"account disabed or parked".to_vec()),
            "/short" => (200, Vec::new(), b"x".to_vec()),
            "/rate" => (
                429,
                Vec::new(),
                "请求过于频繁，请 5 分钟后重试".as_bytes().to_vec(),
            ),
            _ => (404, Vec::new(), b"not found".to_vec()),
        }))
        .await;
        let client = client_with(5.0, 0, 0.0);
        let url = |p: &str| format!("http://127.0.0.1:{port}{p}");

        let (data, reason) = client.get_bytes(&url("/ok"), "Mock", 1).await;
        assert_eq!(reason, DownloadReason::Ok);
        assert_eq!(data.unwrap().len(), 30);

        let (data, reason) = client.get_bytes(&url("/html"), "Mock", 2).await;
        assert!(data.is_none());
        assert_eq!(
            reason,
            DownloadReason::HtmlReason("permission_denied".into())
        );
        assert!(client.dead_cache.is_dead("Mock", 2).await);
        let (_, dead) = client.try_download(&url("/html"), "Mock", 2).await;
        assert_eq!(dead, DownloadReason::DeadCached);

        let (data, reason) = client.get_bytes(&url("/account"), "Mock", 6).await;
        assert!(data.is_none());
        assert_eq!(reason, DownloadReason::HtmlReason("auth_required".into()));
        assert!(!client.dead_cache.is_dead("Mock", 6).await);

        let (_, reason) = client.get_bytes(&url("/short"), "Mock", 3).await;
        assert_eq!(reason, DownloadReason::TooShort);

        // 404/410 是单颗种子死亡：记入死种缓存，后续 try_download 不再请求
        let (_, reason) = client.get_bytes(&url("/missing"), "Mock", 5).await;
        assert_eq!(reason, DownloadReason::HttpStatus(404));
        assert!(client.dead_cache.is_dead("Mock", 5).await);
        let (_, dead) = client.try_download(&url("/missing"), "Mock", 5).await;
        assert_eq!(dead, DownloadReason::DeadCached);

        let (_, reason) = client.get_bytes(&url("/rate"), "Mock", 4).await;
        assert_eq!(reason, DownloadReason::RateLimit);
    }

    #[tokio::test]
    async fn get_bytes_redirect_to_login_is_auth_redirect() {
        let port = spawn_mock(Box::new(|path| match path {
            "/download" => (302, vec![("Location".into(), "/login".into())], Vec::new()),
            "/login" => (403, Vec::new(), b"login required".to_vec()),
            _ => (404, Vec::new(), b"not found".to_vec()),
        }))
        .await;
        let client = client_with(5.0, 0, 0.0);
        let (data, reason) = client
            .get_bytes(&format!("http://127.0.0.1:{port}/download"), "Mock", 9)
            .await;
        assert!(data.is_none());
        assert_eq!(reason, DownloadReason::AuthRedirect);
        assert!(client.dead_cache.is_dead("Mock", 9).await);
    }

    #[tokio::test]
    async fn post_json_returns_none_after_all_attempts_fail() {
        let port = spawn_mock(Box::new(|_path| {
            (500, Vec::new(), b"server error".to_vec())
        }))
        .await;
        let client = client_with(5.0, 2, 0.0);
        let body = serde_json::json!({"pieces_hash": ["a"]});
        let result = client
            .post_json(
                &format!("http://127.0.0.1:{port}/api"),
                &body,
                None,
                2,
                "Mock",
            )
            .await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn host_backoff_grows_after_rate_limit() {
        let client = client_with(5.0, 0, 1.0);
        client.bump_host_backoff("https://example.com/a", 5.0).await;
        let throttle = client.host_throttle.lock().await;
        let backoff = throttle.get("example.com").unwrap().backoff;
        assert!(backoff >= 5.0, "backoff should grow: {backoff}");
    }
}
