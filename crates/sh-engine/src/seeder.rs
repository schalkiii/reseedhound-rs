//! 辅种引擎：三阶段流水线编排。
//!
//! 对齐 Python src/engine/seeder.py：
//! - 阶段1 扫描：本地 torrent 目录 → 解析 → 去重 → 缓存增量
//! - 阶段2 查询：并发查站点（pieces_hash 通用通道 / HDArea info_hash 通道），
//!   tracker 域名排除 + 历史辅种排除
//! - 阶段3 添加：下载 → 解析校验 → 添加下载器，严重错误/超时熔断站点，
//!   auto_start 语义、凭据错误记录
//!
//! 状态语义：qB pausedUP / stoppedUP（5.x 改名）/ TR completed = 做种完成。
//! 凭据类错误（passkey/Cookie 失效）单独记录，供飞书「更新凭据」提醒。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, RwLock, Semaphore};

use sh_core::cache::TorrentCache;
use sh_core::config::{defaults, Config, DownloaderRole};
use sh_core::parser::{parse_bytes, scan_directory_with_cache, TorrentInfo};
use sh_core::stats::ReseedStats;

use crate::downloader::{DownloaderClient, DownloaderConn, DownloaderKind};
use crate::hdarea::{is_hdarea_site, HdareaMatcher};
use crate::jackett::JackettClient;
use crate::site_client::{DeadTorrentCache, DownloadReason, SiteClient, SiteClientConfig};

/// 已停止但内容已校验完成的状态（qB 5.x 改名 stoppedUP；TR 为 completed）。
pub const STOPPED_COMPLETE_STATES: &[&str] = &["pausedUP", "stoppedUP", "completed"];

/// 凭据类错误：passkey / Cookie 失效、权限不足。
pub const CREDENTIAL_ERRORS: &[&str] = &[
    "http_401",
    "http_403",
    "html_permission_denied",
    "html_forbidden",
    "html_auth_required",
    "auth_redirect",
];

/// 死种类错误：只说明单颗种子不存在/已删除，不能代表整站不可用。
/// 这类错误交给每站下载上限兜底，不能触发整站熔断。
pub const DEAD_TORRENT_ERRORS: &[&str] = &[
    "http_404",
    "http_410",
    "html_torrent_deleted",
    "html_not_found",
];

/// 严重错误（达到阈值熔断站点）。
/// 只保留凭据/权限类错误；404/410 等死种错误不能熔断整站。
pub const SERIOUS_ERRORS: &[&str] = &[
    "http_401",
    "http_403",
    "html_permission_denied",
    "html_forbidden",
    "html_auth_required",
    "auth_redirect",
];

const MAX_SERIOUS_ERRORS: usize = 3;
const MAX_TIMEOUT_ERRORS: usize = 30;

// 阶段2 站点「已查过且无匹配」负缓存有效期由配置决定（默认 14 小时）。
//
// 14 小时对应默认 12 小时调度间隔并留 2 小时余量：站点后补的种子最多延迟
// 约 14 小时发现，同时重复轮次不再把全部待查种子重发给每个站点。只缓存
// 明确成功且响应里没有的 hash，429/403/超时等不确定结果绝不写入。

fn reason_str(reason: &DownloadReason) -> String {
    reason.as_str()
}

/// 供报告/飞书通知统计凭据类失败（阶段3 spawn 内无法直接写 stats，
/// 由返回值聚合后统一回填）。
fn is_credential_error(reason: &str) -> bool {
    CREDENTIAL_ERRORS.contains(&reason)
}

fn is_serious_error(reason: &str) -> bool {
    SERIOUS_ERRORS.contains(&reason)
}

/// qB add 返回成功后，torrents/info 可能有短暂可见性延迟。
/// 实测 43k 种子时 2 秒窗口会漏掉刚写入的种子；这里给 4 秒预算。
async fn wait_until_visible<F, Fut>(mut check: F, attempts: usize, delay: Duration) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for attempt in 0..attempts {
        if check().await {
            return true;
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(delay).await;
        }
    }
    false
}

async fn qb_torrent_exists_with_retry(dl: &DownloaderClient, info_hash: &str) -> bool {
    const ATTEMPTS: usize = 16;
    const DELAY_MS: u64 = 250;
    wait_until_visible(
        || dl.qb_torrent_exists(info_hash),
        ATTEMPTS,
        Duration::from_millis(DELAY_MS),
    )
    .await
}

/// 引擎运行参数（runner/scheduler 传入）。
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub dry_run: bool,
    /// 站点过滤（逗号分隔，空 = 全部）
    pub site_name: Option<String>,
    /// 终止标志：置位后引擎在批次边界提前收尾（GUI「终止本轮」）。
    /// 已完成的部分统计照常上报，未开始的批次不再请求站点/下载器。
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 本轮不发送飞书通知。CLI `--no-feishu` 在调度器模式下也生效。
    pub no_feishu: bool,
}

/// 添加返回成功、但短轮询窗口内还没在 qB 看到的种子。
/// 不立刻按失败计，留到阶段3 末尾用一次全量快照对账。
struct PendingVerify {
    pieces_hash: String,
    site_name: String,
    torrent_id: i64,
    info_hash: String,
    file_name: String,
}

/// 单颗种子的阶段3结果（跨 spawn 聚合，避免逐个字段拆元组）。
#[derive(Default)]
struct TaskOutcome {
    failed: u64,
    failed_by_site: HashMap<String, u64>,
    credential_failures: HashMap<String, String>,
    skipped: u64,
    already: u64,
    succeeded: u64,
    succeeded_by_site: HashMap<String, u64>,
    pending_verify: Vec<PendingVerify>,
}

/// 收口单颗种子的失败统计（对齐 Python：任一站点成功则丢弃本次失败计数）。
fn settle_piece(
    outcome: &mut TaskOutcome,
    piece_succeeded: bool,
    failed_by_site: HashMap<String, u64>,
) {
    if piece_succeeded {
        outcome.failed = 0;
        outcome.failed_by_site.clear();
    } else {
        outcome.failed_by_site = failed_by_site;
    }
}

/// 本轮是否已被终止（批次边界检查，粒度 = 一批查询 / 一颗种子）。
fn is_cancelled(cancel: &Option<Arc<std::sync::atomic::AtomicBool>>) -> bool {
    cancel
        .as_ref()
        .is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
}

/// 添加成功后确认种子真的在做种（对齐 Python `_ensure_started`）。
///
/// qB 全局 `add_stopped_enabled=true` 时，即使 add 时显式传 stopped=false，
/// 个别版本仍可能以 stoppedUP 落库；这里最多补 3 次 resume，每次间隔 0.6s。
async fn ensure_started(dl: &DownloaderClient, info_hash: &str, file_name: &str, site_name: &str) {
    if !matches!(dl.conn_kind(), DownloaderKind::Qbittorrent) {
        return;
    }
    for _ in 0..3 {
        tokio::time::sleep(std::time::Duration::from_secs_f64(0.6)).await;
        let Some((_, state)) = dl.qb_torrent_info(info_hash).await else {
            continue;
        };
        if !STOPPED_COMPLETE_STATES.contains(&state.as_str()) {
            return;
        }
        if dl.qb_resume(info_hash).await {
            tracing::info!("自动开始: {file_name} ({site_name}, {state})");
            return;
        }
    }
    tracing::warn!("自动开始失败，种子仍处于停止态: {file_name} ({site_name})");
}

pub struct ReseedEngine {
    config: Arc<Config>,
    cache: Arc<TorrentCache>,
    dead_cache: Arc<DeadTorrentCache>,
    client: Arc<SiteClient>,
    hdarea: Arc<HdareaMatcher>,
    jackett: Option<Arc<JackettClient>>,
    /// 目标下载器。客户端内部自管会话、可并发调用；这里只在 start 时写入。
    downloader: RwLock<Option<Arc<DownloaderClient>>>,
    mode: String,
    batch_size: usize,
}

impl ReseedEngine {
    pub async fn new(config: Arc<Config>) -> anyhow::Result<Self> {
        let cache = Arc::new(TorrentCache::open(&config.db_path())?);

        // 站点 cookie / host interval 收集
        let mut site_cookies = HashMap::new();
        let mut host_intervals = HashMap::new();
        for s in &config.sites {
            if let Some(cookie) = s.cookie.as_deref().or(s.cookies.as_deref()) {
                if !cookie.is_empty() && !s.url.is_empty() {
                    site_cookies.insert(s.url.clone(), cookie.to_string());
                }
            }
            if let Some(interval) = s.download_interval {
                if interval > 0.0 && !s.url.is_empty() {
                    if let Ok(u) = url::Url::parse(&s.url) {
                        if let Some(host) = u.host_str() {
                            host_intervals.insert(host.to_string(), interval);
                        }
                    }
                }
            }
        }

        let sc = SiteClientConfig {
            concurrency: config.concurrency(),
            api_timeout_secs: config.api_timeout(),
            download_timeout_secs: config.download_timeout(),
            retry_count: config.retry_count(),
            retry_delay_secs: config.retry_delay(),
            download_interval_secs: config.download_interval(),
            api_interval_secs: defaults::GLOBAL_API_INTERVAL,
            host_intervals,
            site_cookies,
        };
        let api_intervals = cache.load_host_rate_limits().unwrap_or_else(|e| {
            tracing::warn!("读取站点 API 间隔失败，使用默认值: {e}");
            HashMap::new()
        });
        if !api_intervals.is_empty() {
            tracing::info!("载入 {} 个站点 API 自适应间隔", api_intervals.len());
        }
        // 死种标记即写 SQLite 持久化（对齐 Python mark_dead → record_dead），
        // 跨轮次/跨重启生效，避免重复下载已知死种。
        let dead_cache = Arc::new(DeadTorrentCache::with_persist({
            let cache = cache.clone();
            move |site, id| {
                if let Err(e) = cache.record_dead(&site, id) {
                    tracing::warn!("死种持久化失败 ({site}, {id}): {e}");
                }
            }
        }));
        let client = Arc::new(SiteClient::new_with_rate_limits(
            sc,
            dead_cache.clone(),
            api_intervals,
            Some(Box::new({
                let cache = cache.clone();
                move |host, interval| {
                    if let Err(e) = cache.save_host_rate_limit(&host, interval) {
                        tracing::warn!("站点 API 间隔持久化失败 ({host}): {e}");
                    }
                }
            })),
        )?);

        let hdarea = HdareaMatcher::new(
            client.clone(),
            config.hdarea_request_interval(),
            config.hdarea_concurrency(),
            config.retry_count(),
        );

        // 模式：jackett 模式需要 jackett.enabled
        let mut mode = config.operation_mode().to_string();
        if (mode == "jackett" || mode == "both") && !config.jackett_enabled() {
            tracing::warn!(
                "运行模式 {mode} 需要 jackett.enabled=true，当前未启用，回退为 pieces_hash"
            );
            mode = "pieces_hash".into();
        }

        let jackett = if mode == "jackett" || mode == "both" {
            Some(Arc::new(JackettClient::new(
                &config.jackett_url(),
                &config.jackett_api_key(),
                config.jackett_search_interval(),
                config.jackett_retry_count().max(config.retry_count()),
                config.retry_delay(),
            )))
        } else {
            None
        };

        Ok(Self {
            config: config.clone(),
            cache,
            dead_cache,
            client,
            hdarea: Arc::new(hdarea),
            jackett,
            downloader: RwLock::new(None),
            mode,
            batch_size: config.batch_size(),
        })
    }

    pub fn mode(&self) -> &str {
        &self.mode
    }

    pub async fn start(&self) -> anyhow::Result<()> {
        // 持久化死种灌入
        let persistent_dead = self.cache.load_persistent_dead(15.0)?;
        if !persistent_dead.is_empty() {
            self.dead_cache
                .seed(persistent_dead.into_iter().collect())
                .await;
            tracing::info!(
                "载入持久化死种(>=15天): {} 条，本轮回跳过下载",
                self.dead_cache.size().await
            );
        }
        if let Some(j) = &self.jackett {
            j.load_cache().await;
        }

        // 主下载器 = destination（双下载器模式）或唯一 downloader
        let conn = self.build_conn(DownloaderRole::Destination)?;
        let dl = Arc::new(DownloaderClient::new(conn));
        if !self.test_downloader(&dl).await {
            anyhow::bail!("下载器连接失败");
        }
        *self.downloader.write().await = Some(dl);

        if self.config.is_dual_downloader() {
            // 双下载器只影响配置角色（torrent_dir 取 source 角色）；
            // 目标下载器仍是 destination，源端不需要额外网络连接。
            tracing::info!("双下载器模式: 源种子目录 -> 目标下载器");
        }
        Ok(())
    }

    fn build_conn(&self, role: DownloaderRole) -> anyhow::Result<DownloaderConn> {
        let conn = self
            .config
            .downloader_conn(role)
            .ok_or(crate::error::EngineError::DownloaderMissingHost)?;
        Ok(DownloaderConn {
            kind: DownloaderKind::from_type(&conn.dl_type)?,
            host: conn.host,
            port: conn.port,
            username: conn.username,
            password: conn.password,
        })
    }

    async fn test_downloader(&self, dl: &DownloaderClient) -> bool {
        // 连接测试：qB 登录 / TR session 探测由首次实际调用完成，这里做轻量探测
        match dl.conn_kind() {
            DownloaderKind::Qbittorrent => dl.qb_login().await.is_ok(),
            DownloaderKind::Transmission => dl.tr_ping().await,
        }
    }

    /// 完整运行（三阶段）。
    pub async fn run(&self, opts: &RunOptions) -> anyhow::Result<ReseedStats> {
        let start = Instant::now();
        let mut stats = ReseedStats {
            start_time: start.elapsed().as_secs_f64(),
            ..Default::default()
        };

        tracing::info!("{}", "=".repeat(60));
        tracing::info!(
            "{} [模式: {}]{}{}",
            sh_core::log_setup::RUN_MARKER,
            self.mode,
            if self.config.is_dual_downloader() {
                " [双下载器]"
            } else {
                ""
            },
            if opts.dry_run {
                " [演练模式] 只查询不添加"
            } else {
                ""
            }
        );
        tracing::info!("{}", "=".repeat(60));

        // 阶段1 扫描
        let torrents = self.phase_scan(&mut stats).await?;

        // 站点过滤
        let mut sites: Vec<_> = self.config.sites.clone();
        if let Some(filter) = &opts.site_name {
            let names: HashSet<String> =
                filter.split(',').map(|s| s.trim().to_lowercase()).collect();
            let found: HashSet<String> = self
                .config
                .sites
                .iter()
                .map(|s| s.name.to_lowercase())
                .collect();
            let missing: Vec<&str> = names
                .iter()
                .filter(|n| !found.contains(*n))
                .map(|n| n.as_str())
                .collect();
            if !missing.is_empty() {
                tracing::warn!("以下站点未在配置中找到: {}", missing.join(", "));
            }
            sites.retain(|s| names.contains(&s.name.to_lowercase()));
            if sites.is_empty() {
                let available: Vec<&str> =
                    self.config.sites.iter().map(|s| s.name.as_str()).collect();
                tracing::error!("未找到指定站点: {filter} (可用: {})", available.join(", "));
                stats.end_time = stats.start_time + start.elapsed().as_secs_f64();
                return Ok(stats);
            }
        }

        let use_pieces_hash = self.mode == "pieces_hash" || self.mode == "both";
        let use_jackett = self.mode == "jackett" || self.mode == "both";

        if use_jackett && !opts.dry_run {
            self.phase_jackett_search(&torrents, &mut stats).await?;
        }

        if use_pieces_hash {
            tracing::info!(
                "启用站点: {} 个, 待查询种子: {} 个 (其中新增 {} 个)",
                sites.len(),
                torrents.len(),
                stats.new_torrents
            );
            let (match_map, download_url_map) = self
                .phase_query_sites(&sites, &torrents, &mut stats, &opts.cancel)
                .await?;

            if is_cancelled(&opts.cancel) {
                tracing::warn!("收到终止信号，跳过阶段3（本轮部分结果已统计）");
            } else if !opts.dry_run {
                self.phase_add_torrents(
                    &match_map,
                    &download_url_map,
                    &sites,
                    &torrents,
                    &mut stats,
                    &opts.cancel,
                )
                .await?;
            } else {
                tracing::info!("[演练模式] 跳过阶段3（添加种子到下载器）");
            }
        } else if !opts.dry_run {
            tracing::info!("[Jackett模式] 跳过 pieces_hash 查询");
        }

        stats.end_time = stats.start_time + start.elapsed().as_secs_f64();
        stats.dead_count = self.dead_cache.size().await as u64;
        tracing::info!("{}", "=".repeat(60));
        tracing::info!(
            "辅种完成: 扫描={}, 去重={}, 新={}, 匹配={}, 追踪器跳过={}, 成功={}, 失败={}, 已在下载器={}, 跳过={}, 死种={}, 耗时={}",
            stats.total_torrents, stats.duplicate_count, stats.new_torrents,
            stats.matched_count, stats.tracker_skip_count, stats.succeeded_count,
            stats.failed_count, stats.already_in_downloader, stats.skipped_count,
            stats.dead_count, stats.duration_str()
        );
        tracing::info!("{}", "=".repeat(60));
        Ok(stats)
    }

    /// 阶段1：扫描本地种子。
    async fn phase_scan(&self, stats: &mut ReseedStats) -> anyhow::Result<Vec<TorrentInfo>> {
        tracing::info!("[阶段1] 扫描本地种子文件...");
        let torrent_dir = self.config.downloader_value(
            sh_core::config::DownloaderKey::TorrentDir,
            DownloaderRole::Source,
        );
        if torrent_dir.is_empty() {
            anyhow::bail!("downloader.torrent_dir 未配置：请在 config.yaml 中填写种子文件目录");
        }
        // 文件级解析缓存：(path,mtime,size) 命中则跳过读盘解析
        let scan = scan_directory_with_cache(&torrent_dir, &self.cache)?;
        let torrents = scan.torrents;
        stats.total_torrents = torrents.len() as u64;
        tracing::info!(
            "[阶段1] 文件级解析缓存: 命中 {}（跳过解析）, 解析 {}",
            scan.cache_hits,
            scan.parsed
        );

        // 缓存增量
        let pieces: Vec<String> = torrents.iter().map(|t| t.pieces_hash.clone()).collect();
        let uncached = self.cache.filter_uncached(&pieces)?;
        stats.new_torrents = uncached.len() as u64;
        if !uncached.is_empty() {
            let entries: Vec<(String, String, String)> = torrents
                .iter()
                .filter(|t| uncached.contains(&t.pieces_hash))
                .map(|t| {
                    (
                        t.pieces_hash.clone(),
                        t.info_hash.clone(),
                        t.file_name.clone(),
                    )
                })
                .collect();
            self.cache.add_batch(&entries)?;
        }

        // pieces_hash 去重
        let mut seen = HashSet::new();
        let mut unique = Vec::new();
        for t in torrents {
            if seen.insert(t.pieces_hash.clone()) {
                unique.push(t);
            }
        }
        stats.duplicate_count = stats.total_torrents - unique.len() as u64;

        tracing::info!(
            "扫描完成: 总计={}, 新增={}, 已缓存={}, 去重={}, 待查询={}",
            stats.total_torrents,
            stats.new_torrents,
            stats.total_torrents - stats.new_torrents,
            stats.duplicate_count,
            unique.len()
        );
        Ok(unique)
    }

    /// 阶段2：并发查询站点。
    async fn phase_query_sites(
        &self,
        sites: &[sh_core::config::SiteEntry],
        torrents: &[TorrentInfo],
        stats: &mut ReseedStats,
        cancel: &Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> anyhow::Result<(
        HashMap<String, Vec<(String, i64, String)>>,
        HashMap<(String, i64), String>,
    )> {
        tracing::info!("[阶段2] 并发查询各站点...");
        // HDArea 短效直链表：(site_name, torrent_id) -> dl_token 直链
        // （对齐 Python _download_url_map：接口签发 1800 秒有效，阶段3 优先使用）
        let mut download_url_map: HashMap<(String, i64), String> = HashMap::new();

        // info_hash <-> pieces_hash 索引（阶段内只读，用 Arc 共享）：
        // 早前每个站点各克隆一份全量 map，代价是 O(站点数 × 种子数) 的
        // HashMap 重建（65 站 × 4254 种 ≈ 每次运行多分配 27 万个 String）。
        let mut info_hash_index: HashMap<String, String> = HashMap::new();
        let mut pieces_to_info: HashMap<String, String> = HashMap::new();
        for t in torrents {
            info_hash_index.insert(t.info_hash.to_lowercase(), t.pieces_hash.clone());
            pieces_to_info.insert(t.pieces_hash.clone(), t.info_hash.clone());
        }
        let info_hash_index = Arc::new(info_hash_index);
        let pieces_to_info = Arc::new(pieces_to_info);

        // tracker 域名排除 + 历史辅种排除
        let mut domain_to_site: HashMap<String, String> = HashMap::new();
        for s in sites {
            if let Ok(u) = url::Url::parse(&s.url) {
                if let Some(host) = u.host_str() {
                    domain_to_site.insert(host.to_string(), s.name.clone());
                }
            }
        }

        let mut site_exclude: HashMap<String, HashSet<String>> = HashMap::new();
        let mut tracker_total = 0usize;
        for t in torrents {
            if let Some(announce) = &t.announce {
                if let Ok(u) = url::Url::parse(announce) {
                    if let Some(host) = u.host_str() {
                        if let Some(site_name) = domain_to_site.get(host) {
                            site_exclude
                                .entry(site_name.clone())
                                .or_default()
                                .insert(t.pieces_hash.clone());
                            tracker_total += 1;
                        }
                    }
                }
            }
        }
        stats.tracker_skip_count = tracker_total as u64;

        let pieces_all: Vec<String> = torrents.iter().map(|t| t.pieces_hash.clone()).collect();
        let reseeded = self.cache.get_reseeded_hashes_by_site(&pieces_all)?;
        let mut reseed_total = 0usize;
        let qb_pieces: HashSet<String> = torrents.iter().map(|t| t.pieces_hash.clone()).collect();
        for (site_name, hashes) in reseeded {
            let valid: HashSet<String> = hashes
                .into_iter()
                .filter(|h| qb_pieces.contains(h))
                .collect();
            if !valid.is_empty() {
                reseed_total += valid.len();
                site_exclude.entry(site_name).or_default().extend(valid);
            }
        }

        let total_skipped = tracker_total + reseed_total;
        if total_skipped > 0 {
            tracing::info!(
                "总计跳过 {} 个已知种子: {} tracker + {} 历史缓存 ({} 个站点)",
                total_skipped,
                tracker_total,
                reseed_total,
                site_exclude.len()
            );
        }

        // 并发查站（信号量 = global.concurrency）
        let site_sem = Arc::new(Semaphore::new(self.config.concurrency()));
        let mut handles = Vec::new();

        // 先清过期负缓存，避免表随轮次无限增长；清理失败不影响查询。
        let site_query_ttl = self.config.site_query_ttl_secs();
        if let Err(e) = self.cache.prune_site_query_cache(site_query_ttl) {
            tracing::warn!("清理站点查询负缓存失败: {e}");
        }

        for site in sites {
            let permit = match site_sem.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => break,
            };
            let site = site.clone();
            let exclude = site_exclude.get(&site.name).cloned().unwrap_or_default();
            let client = self.client.clone();
            let hdarea = self.hdarea.clone();
            let info_hash_index = Arc::clone(&info_hash_index);
            let pieces_to_info = Arc::clone(&pieces_to_info);
            let batch_size = self.batch_size;
            let retry_count = self.config.retry_count();
            // 先取拥有所有权的终止标志（外层任务闭包需要 move 进去）
            let cancel = cancel.as_ref().cloned();
            let mut site_hashes: Vec<String> = pieces_all
                .iter()
                .filter(|ph| !exclude.contains(ph.as_str()))
                .cloned()
                .collect();
            // 标准 pieces-hash 站点：有效期内已确认无匹配的 hash 不再重发。
            // HDArea 走 info_hash 接口，暂时不接入负缓存。
            if !is_hdarea_site(site.api_type.as_deref().unwrap_or("")) {
                match self
                    .cache
                    .fresh_site_queries(&site.name, &site_hashes, site_query_ttl)
                {
                    Ok(fresh) if !fresh.is_empty() => {
                        let before = site_hashes.len();
                        site_hashes.retain(|ph| !fresh.contains(ph));
                        tracing::info!(
                            "站点 {} 负缓存跳过 {} 个种子，本轮待查 {}",
                            site.name,
                            before - site_hashes.len(),
                            site_hashes.len()
                        );
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!("读取站点 {} 负缓存失败: {e}", site.name),
                }
            }
            let cache = self.cache.clone();

            handles.push((
                site.name.clone(),
                tokio::spawn(async move {
                    let _site_permit = permit;
                    if is_hdarea_site(site.api_type.as_deref().unwrap_or("")) {
                        let info_hashes: Vec<String> = site_hashes
                            .iter()
                            .filter_map(|ph| pieces_to_info.get(ph))
                            .cloned()
                            .collect();
                        tracing::info!(
                            "查询站点: {} (HDArea info_hash 通道, {} 个种子)",
                            site.name,
                            info_hashes.len()
                        );
                        let matches = hdarea
                            .query(
                                &site.name,
                                site.api_url.as_deref().unwrap_or(""),
                                site.url.as_str(),
                                site.api_key.as_deref().unwrap_or(""),
                                &info_hashes,
                            )
                            .await;
                        let mut results = Vec::new();
                        let mut site_dl_urls = Vec::new();
                        for m in matches {
                            let Some(pieces_hash) = info_hash_index.get(&m.info_hash) else {
                                continue;
                            };
                            if !m.download_url.is_empty() {
                                site_dl_urls
                                    .push(((site.name.clone(), m.torrent_id), m.download_url));
                            }
                            results.push((pieces_hash.clone(), m.torrent_id));
                        }
                        (site, results, site_dl_urls)
                    } else {
                        tracing::info!("查询站点: {} ({} 个种子)", site.name, site_hashes.len());
                        // 站内批次并发（对齐 Python query_site_batched）：
                        // 并发 2 + 连续失败 5 次熔断跳过剩余批次 + 批次统计日志
                        const SITE_BATCH_CONCURRENCY: usize = 2;
                        const MAX_CONSECUTIVE_FAILURES: usize = 5;
                        let batch_sem = Arc::new(Semaphore::new(SITE_BATCH_CONCURRENCY));
                        let site_dead = Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let consecutive_failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                        let batch_ok = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                        let batch_fail = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                        let results = Arc::new(tokio::sync::Mutex::new(Vec::new()));

                        let batches: Vec<Vec<String>> = site_hashes
                            .chunks(batch_size.max(1))
                            .map(|c| c.to_vec())
                            .collect();
                        let total_batches = batches.len();
                        let mut batch_handles = Vec::new();
                        for batch in batches.into_iter() {
                            let site = site.clone();
                            let client = client.clone();
                            let batch_sem = batch_sem.clone();
                            let site_dead = site_dead.clone();
                            let consecutive_failures = consecutive_failures.clone();
                            let batch_ok = batch_ok.clone();
                            let batch_fail = batch_fail.clone();
                            let results = results.clone();
                            let cache = cache.clone();
                            let retry_count = retry_count.max(1);
                            let cancel = cancel.as_ref().cloned();
                            batch_handles.push(tokio::spawn(async move {
                                if is_cancelled(&cancel) {
                                    return;
                                }
                                if site_dead.load(std::sync::atomic::Ordering::Relaxed) {
                                    return;
                                }
                                let _permit = match batch_sem.acquire().await {
                                    Ok(p) => p,
                                    Err(_) => return,
                                };
                                if site_dead.load(std::sync::atomic::Ordering::Relaxed) {
                                    return;
                                }
                                let body = serde_json::json!({
                                    "passkey": site.passkey,
                                    "pieces_hash": batch.clone(),
                                });
                                let Some(api_url) = site.api_url.clone() else {
                                    return;
                                };
                                let resp = client
                                    .post_json(&api_url, &body, None, retry_count, "")
                                    .await;
                                match resp {
                                    Some(v) => {
                                        batch_ok.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                        consecutive_failures
                                            .store(0, std::sync::atomic::Ordering::Relaxed);
                                        if let Some(data) = v.get("data").and_then(|d| d.as_object())
                                        {
                                            let mut guard = results.lock().await;
                                            for (ph, tid) in data {
                                                if ph == "passkey" || ph == "pieces_hash" {
                                                    continue;
                                                }
                                                let id = match tid {
                                                    serde_json::Value::Number(n) => {
                                                        n.as_i64().unwrap_or(0)
                                                    }
                                                    serde_json::Value::String(sv) => {
                                                        sv.parse::<i64>().unwrap_or(0)
                                                    }
                                                    _ => 0,
                                                };
                                                if id > 0 {
                                                    guard.push((ph.clone(), id));
                                                }
                                            }
                                            drop(guard);

                                            // 只把“明确成功且响应里没有”的 hash 记为无匹配；
                                            // 响应里出现的 hash 可能匹配失败/待添加，下次仍需重查。
                                            let no_match: Vec<String> = batch
                                                .iter()
                                                .filter(|ph| !data.contains_key(ph.as_str()))
                                                .cloned()
                                                .collect();
                                            if !no_match.is_empty() {
                                                if let Err(e) =
                                                    cache.mark_site_queries(&site.name, &no_match)
                                                {
                                                    tracing::warn!(
                                                        "写入站点 {} 负缓存失败: {e}",
                                                        site.name
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    None => {
                                        let fails = batch_fail
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                            + 1;
                                        let consecutive = consecutive_failures
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                            + 1;
                                        if consecutive >= MAX_CONSECUTIVE_FAILURES
                                            && !site_dead
                                                .swap(true, std::sync::atomic::Ordering::Relaxed)
                                        {
                                            tracing::warn!(
                                                "站点 {} 连续 {} 次失败 (共 {}/{} 批次失败)，跳过剩余批次",
                                                site.name,
                                                consecutive,
                                                fails,
                                                total_batches
                                            );
                                        }
                                    }
                                }
                            }));
                        }
                        for h in batch_handles {
                            let _ = h.await;
                        }
                        let results = results.lock().await.clone();
                        if batch_fail.load(std::sync::atomic::Ordering::Relaxed) > 0 {
                            tracing::warn!(
                                "站点 {} 批次查询: 成功 {}/{}",
                                site.name,
                                batch_ok.load(std::sync::atomic::Ordering::Relaxed),
                                total_batches
                            );
                        }
                        (site, results, Vec::new())
                    }
                }),
            ));
        }

        // 收集
        let mut match_map: HashMap<String, Vec<(String, i64, String)>> = HashMap::new();
        let mut site_match_counts: HashMap<String, u64> = HashMap::new();
        let total_sites = handles.len();
        let mut sites_done = 0usize;
        for (site_name, handle) in handles {
            let (site, results, site_dl_urls) = match handle.await {
                Ok(r) => r,
                Err(e) => {
                    tracing::error!("站点 {site_name} 查询异常: {e}");
                    stats.failed_sites.push(site_name.clone());
                    sites_done += 1;
                    tracing::info!("[阶段2] 站点进度 {sites_done}/{total_sites}");
                    continue;
                }
            };
            sites_done += 1;
            tracing::info!(
                "[阶段2] 站点进度 {sites_done}/{total_sites} · {site_name} 匹配 {}",
                results.len()
            );
            // 记录 HDArea 短效直链（覆盖同键以先到者为准，与 Python 一致）
            for (key, url) in site_dl_urls {
                download_url_map.entry(key).or_insert(url);
            }
            stats
                .site_details
                .insert(site_name.clone(), results.len() as u64);
            tracing::info!("站点 {} 匹配到 {} 个种子", site.name, results.len());
            if results.is_empty() {
                stats.failed_sites.push(site_name.clone());
            }
            for (pieces_hash, torrent_id) in results {
                match_map.entry(pieces_hash.clone()).or_default().push((
                    site.name.clone(),
                    torrent_id,
                    site.url.clone(),
                ));
                *site_match_counts.entry(site.name.clone()).or_insert(0) += 1;
            }
        }

        stats.matched_count = match_map.len() as u64;
        tracing::info!("全局匹配: {} 个种子可跨站辅种", stats.matched_count);
        stats.site_match_counts = site_match_counts;

        Ok((match_map, download_url_map))
    }

    /// 阶段3：添加种子到下载器。
    #[allow(clippy::too_many_arguments)]
    async fn phase_add_torrents(
        &self,
        match_map: &HashMap<String, Vec<(String, i64, String)>>,
        download_url_map: &HashMap<(String, i64), String>,
        sites: &[sh_core::config::SiteEntry],
        torrents: &[TorrentInfo],
        stats: &mut ReseedStats,
        cancel: &Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> anyhow::Result<()> {
        tracing::info!("[阶段3] 添加种子到下载器...");
        if match_map.is_empty() {
            tracing::info!("没有可辅种的种子");
            return Ok(());
        }

        let add_sem = Arc::new(Semaphore::new(20));
        let no_access_sites = Arc::new(Mutex::new(HashSet::new()));
        let site_serious_errors = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let site_timeout_errors = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        // 每站每轮下载上限（默认 100）：下载 .torrent 即消耗站点配额，超限熔断并提示
        let download_limit = self.config.download_limit_per_site() as u64;
        let site_download_counts = Arc::new(Mutex::new(HashMap::<String, u64>::new()));
        let capped_sites = Arc::new(Mutex::new(HashSet::new()));

        // 下载器现有种子 info_hash 全量集合（增量去重 + 统计口径对齐 Python：
        // 已在下载器的种子直接记成功，不再发起 add 请求）
        //
        // 全量列表可能有几万条（qB 返回约 90 MB）：失败时不能静默当成空集合，
        // 否则会把所有已在下载器的种子重新 add。失败后降级为逐颗查询。
        let qb_existing_hashes: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new({
            let guard = self.downloader.read().await;
            match guard.as_ref() {
                Some(d) => match d.qb_get_all_info_hashes().await {
                    Ok(set) => {
                        tracing::info!("下载器现有种子: {} 个", set.len());
                        set
                    }
                    Err(e) => {
                        tracing::warn!(
                            "获取下载器种子列表失败 ({e})，降级为逐颗查询；本轮不会按空列表批量重加"
                        );
                        HashSet::new()
                    }
                },
                None => HashSet::new(),
            }
        }));

        let site_configs: HashMap<&str, &sh_core::config::SiteEntry> =
            sites.iter().map(|s| (s.name.as_str(), s)).collect();

        let skip_hash = self.config.downloader_flag(
            sh_core::config::DownloaderFlag::SkipHashCheck,
            DownloaderRole::Destination,
        );
        let auto_start = self.config.downloader_flag(
            sh_core::config::DownloaderFlag::AutoStart,
            DownloaderRole::Destination,
        );
        let torrent_tag = self.config.downloader_value(
            sh_core::config::DownloaderKey::Tag,
            DownloaderRole::Destination,
        );

        let pieces_index: HashMap<&str, &TorrentInfo> = torrents
            .iter()
            .map(|t| (t.pieces_hash.as_str(), t))
            .collect();

        let mut handles = Vec::new();
        for (pieces_hash, matches) in match_map {
            let permit = match add_sem.clone().acquire_owned().await {
                Ok(p) => p,
                Err(_) => break,
            };
            // 克隆需要的数据（Spawn 生命周期）
            let entry = match pieces_index.get(pieces_hash.as_str()) {
                Some(e) => (*e).clone(),
                None => {
                    drop(permit);
                    continue;
                }
            };
            let matches = matches.clone();
            // 本种子命中的短效直链子集（spawn 生命周期，需克隆）
            let dl_urls_owned: HashMap<(String, i64), String> = matches
                .iter()
                .filter_map(|(sn, tid, _)| {
                    download_url_map
                        .get(&(sn.clone(), *tid))
                        .map(|u| ((sn.clone(), *tid), u.clone()))
                })
                .collect();
            let site_configs_owned: Vec<Option<sh_core::config::SiteEntry>> = matches
                .iter()
                .map(|(sn, _, _)| site_configs.get(sn.as_str()).map(|s| (*s).clone()))
                .collect();
            let torrent_tag = torrent_tag.clone();
            let no_access = no_access_sites.clone();
            let site_download_counts = site_download_counts.clone();
            let capped_sites = capped_sites.clone();
            let serious = site_serious_errors.clone();
            let timeouts = site_timeout_errors.clone();
            let qb_existing = qb_existing_hashes.clone();
            let client = self.client.clone();
            let cache = self.cache.clone();
            let dl = self.downloader.read().await.clone(); // Option<Arc<DownloaderClient>>
            let cancel = cancel.as_ref().cloned();

            handles.push(tokio::spawn(
                PieceTask {
                    permit,
                    cancel,
                    dl,
                    entry,
                    matches,
                    dl_urls: dl_urls_owned,
                    site_configs: site_configs_owned,
                    torrent_tag,
                    no_access,
                    download_counts: site_download_counts,
                    capped_sites,
                    serious,
                    timeouts,
                    qb_existing,
                    client,
                    cache,
                    skip_hash,
                    auto_start,
                    download_limit,
                }
                .run(),
            ));
        }

        let total_entries = handles.len();
        let mut entries_done = 0usize;
        let mut pending_verify = Vec::new();
        for h in handles {
            match h.await {
                Ok(outcome) => {
                    stats.skipped_count += outcome.skipped;
                    stats.already_in_downloader += outcome.already;
                    stats.failed_count += outcome.failed;
                    stats.succeeded_count += outcome.succeeded;
                    pending_verify.extend(outcome.pending_verify);
                    for (site, cnt) in outcome.succeeded_by_site {
                        *stats.site_succeeded.entry(site).or_insert(0) += cnt;
                    }
                    for (site, cnt) in outcome.failed_by_site {
                        *stats.site_failed.entry(site).or_insert(0) += cnt;
                    }
                    // setdefault 语义：同站点只保留最先收到的凭据错误原因
                    for (site, reason) in outcome.credential_failures {
                        stats.credential_failures.entry(site).or_insert(reason);
                    }
                }
                // 对齐 Python gather(return_exceptions=True)：任务 panic 计一次失败并留痕，
                // 不能静默丢弃，否则表现为「种子消失了但统计没算」。
                Err(e) => {
                    stats.failed_count += 1;
                    tracing::error!("添加种子任务异常: {e}");
                }
            }
            entries_done += 1;
            if entries_done.is_multiple_of(50) || entries_done == total_entries {
                tracing::info!("[阶段3] 进度 {entries_done}/{total_entries} 颗种子");
            }
        }

        if !pending_verify.is_empty() {
            self.reconcile_pending_verify(pending_verify, stats).await;
        }
        Ok(())
    }

    /// 用逐颗单查对账「add 成功但短轮询没看到」的种子。
    ///
    /// 批量添加几百颗种子时，qB 写入可能有数秒延迟；逐颗继续等 4 秒太贵。
    /// 这里等阶段3 全部添加完，再对少量待对账种子补查一次，仍查不到才计失败；
    /// 比再拉一次 90 MB 的 `torrents/info` 全量快照便宜得多。
    async fn reconcile_pending_verify(&self, pending: Vec<PendingVerify>, stats: &mut ReseedStats) {
        let total = pending.len();
        tracing::info!("[阶段3] 对账 {total} 颗添加成功但短轮询不可见的种子...");
        let dl = self.downloader.read().await.clone();
        let Some(dl) = dl else {
            for item in pending {
                stats.failed_count += 1;
                *stats.site_failed.entry(item.site_name.clone()).or_insert(0) += 1;
                tracing::warn!(
                    "阶段末对账失败（下载器不可用）: {} (站点: {}, id={})",
                    item.file_name,
                    item.site_name,
                    item.torrent_id
                );
            }
            return;
        };

        // 同一颗种子可能在多个站点都 add 成功但都不可见；按 pieces_hash 分组，
        // 只要有一个 info_hash 在 qB 里，这颗种子只记一次成功。
        let mut groups: HashMap<String, Vec<PendingVerify>> = HashMap::new();
        for item in pending {
            groups
                .entry(item.pieces_hash.clone())
                .or_default()
                .push(item);
        }
        for (pieces_hash, items) in groups {
            let mut hit = None;
            for item in &items {
                // 两查：先立即查一次，仍没有就等 300ms 再查一次。
                if dl.qb_torrent_exists(&item.info_hash).await {
                    hit = Some(item);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
                if dl.qb_torrent_exists(&item.info_hash).await {
                    hit = Some(item);
                    break;
                }
            }
            if let Some(item) = hit {
                stats.succeeded_count += 1;
                *stats
                    .site_succeeded
                    .entry(item.site_name.clone())
                    .or_insert(0) += 1;
                let _ =
                    self.cache
                        .add_reseed_record(&pieces_hash, &item.site_name, item.torrent_id);
                tracing::info!(
                    "阶段末对账补记成功: {} -> {} (id={}, target={})",
                    item.file_name,
                    item.site_name,
                    item.torrent_id,
                    item.info_hash
                );
                if self.config.downloader_flag(
                    sh_core::config::DownloaderFlag::AutoStart,
                    DownloaderRole::Destination,
                ) {
                    ensure_started(
                        dl.as_ref(),
                        &item.info_hash,
                        &item.file_name,
                        &item.site_name,
                    )
                    .await;
                }
            } else {
                let item = &items[0];
                stats.failed_count += 1;
                *stats.site_failed.entry(item.site_name.clone()).or_insert(0) += 1;
                tracing::warn!(
                    "阶段末对账确认失败: {} (站点: {}, id={})，补查仍无此 hash",
                    item.file_name,
                    item.site_name,
                    item.torrent_id
                );
            }
        }
    }

    /// Jackett 阶段（对齐 Python _phase_jackett_search 的核心语义）。
    async fn phase_jackett_search(
        &self,
        torrents: &[TorrentInfo],
        stats: &mut ReseedStats,
    ) -> anyhow::Result<()> {
        let Some(jackett) = &self.jackett else {
            return Ok(());
        };
        tracing::info!("[Jackett] 通过 Jackett 搜索辅种...");
        let dl = self.downloader.read().await.clone();
        let mut qb_hashes: HashSet<String> = match dl.as_ref() {
            Some(d) => d.qb_get_all_info_hashes().await.unwrap_or_default(),
            None => HashSet::new(),
        };

        let tag = self.config.downloader_value(
            sh_core::config::DownloaderKey::Tag,
            DownloaderRole::Destination,
        );

        for (idx, t) in torrents.iter().enumerate() {
            let mut search_name = t
                .torrent_name
                .clone()
                .unwrap_or_else(|| t.file_name.clone());
            if let Some(stripped) = search_name.strip_suffix(".torrent") {
                search_name = stripped.to_string();
            }
            let torrent_size = t.total_size.unwrap_or(0);
            if search_name.is_empty() || torrent_size == 0 {
                continue;
            }
            if (idx + 1) % 10 == 0 || idx == 0 {
                let jstats = jackett.stats.lock().await;
                tracing::info!(
                    "Jackett 进度 [{}/{}], 下载={}, 成功={}",
                    idx + 1,
                    torrents.len(),
                    jstats.downloaded_count,
                    stats.succeeded_count
                );
            }

            let downloaded = jackett
                .search_and_download(&search_name, torrent_size, &t.pieces_hash, &self.client)
                .await;
            let Some((torrent_data, result)) = downloaded else {
                continue;
            };
            let parsed = parse_bytes(&torrent_data, &search_name, "");
            let Some(parsed) = parsed else {
                stats.failed_count += 1;
                continue;
            };
            if qb_hashes.contains(&parsed.info_hash) {
                stats.already_in_downloader += 1;
                tracing::info!("已在下载器: {} -> [jackett]，跳过添加", t.file_name);
                continue;
            }
            let indexer = if result.indexer_name.is_empty() {
                "jackett".to_string()
            } else {
                result.indexer_name.clone()
            };
            // 源种子状态前置检查（对齐 Python Jackett 分支 get_torrent_info）：
            // 源种子不存在 / 正在下载中直接跳过；同时取 save_path。
            let Some(d) = dl.as_ref() else { continue };
            let Some((source_save_path, source_state)) = d.qb_torrent_info(&t.info_hash).await
            else {
                continue;
            };
            if source_state == "downloading" {
                continue;
            }
            let save_path = Some(source_save_path.as_str()).filter(|p| !p.is_empty());
            let outcome = d
                .add_torrent_bytes(&torrent_data, false, true, Some(tag.as_str()), save_path)
                .await;
            match outcome {
                crate::downloader::AddOutcome::Success => {
                    stats.succeeded_count += 1;
                    *stats.site_succeeded.entry(indexer.clone()).or_insert(0) += 1;
                    *stats.site_details.entry(indexer.clone()).or_insert(0) += 1;
                    stats.matched_count += 1;
                    qb_hashes.insert(parsed.info_hash.clone());
                    tracing::info!(
                        "Jackett 辅种成功: {} -> {indexer}",
                        search_name.chars().take(60).collect::<String>()
                    );
                }
                crate::downloader::AddOutcome::Duplicate => {
                    stats.already_in_downloader += 1;
                    stats.matched_count += 1;
                }
                crate::downloader::AddOutcome::Failed => {
                    stats.failed_count += 1;
                }
            }
        }
        Ok(())
    }
}

/// 阶段 3 单颗种子的处理任务。
///
/// 之前这段状态机内联在 `phase_add_torrents` 的闭包里（约 270 行），
/// 下载回退、熔断计数、统计口径全搅在一起，任何一条分支都无法单测。
/// 拆成独立类型后：字段即依赖清单，`run` 只保留单颗种子的状态流转。
struct PieceTask {
    permit: tokio::sync::OwnedSemaphorePermit,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    dl: Option<Arc<DownloaderClient>>,
    entry: TorrentInfo,
    matches: Vec<(String, i64, String)>,
    dl_urls: HashMap<(String, i64), String>,
    site_configs: Vec<Option<sh_core::config::SiteEntry>>,
    torrent_tag: String,
    no_access: Arc<Mutex<HashSet<String>>>,
    download_counts: Arc<Mutex<HashMap<String, u64>>>,
    capped_sites: Arc<Mutex<HashSet<String>>>,
    serious: Arc<Mutex<HashMap<String, usize>>>,
    timeouts: Arc<Mutex<HashMap<String, usize>>>,
    qb_existing: Arc<Mutex<HashSet<String>>>,
    client: Arc<SiteClient>,
    cache: Arc<TorrentCache>,
    skip_hash: bool,
    auto_start: bool,
    download_limit: u64,
}

impl PieceTask {
    async fn run(self) -> TaskOutcome {
        let Self {
            permit,
            cancel,
            dl,
            entry,
            matches,
            dl_urls,
            site_configs,
            torrent_tag,
            no_access,
            download_counts,
            capped_sites,
            serious,
            timeouts,
            qb_existing,
            client,
            cache,
            skip_hash,
            auto_start,
            download_limit,
        } = self;
        let _add_permit = permit;
        if is_cancelled(&cancel) {
            return TaskOutcome::default();
        }
        let mut outcome = TaskOutcome::default();
        let mut piece_succeeded = false;
        let mut source_skipped = false;
        let mut piece_failed_by_site: HashMap<String, u64> = HashMap::new();
        let mut credential_failures: HashMap<String, String> = HashMap::new();
        let mut source_save_path: Option<String> = None;

        // 源种子状态前置检查（对齐 Python get_torrent_info）：
        // 不在下载器 / 正在下载中则整颗跳过，避免无效的站点下载请求；
        // 同时取源种子 save_path，供辅种种子落盘到同一目录。
        if let Some(dl) = dl.as_ref() {
            let info = dl.qb_torrent_info(&entry.info_hash).await;
            match info.as_ref().map(|(_, state)| state.as_str()) {
                None => {
                    tracing::debug!(
                        "跳过辅种: 源种子 {} 无法从下载器获取信息(可能已移除/离线)",
                        entry.file_name
                    );
                    outcome.skipped += 1;
                    source_skipped = true;
                }
                Some("downloading") => {
                    tracing::debug!("跳过辅种: 源种子 {} 正在下载中", entry.file_name);
                    outcome.skipped += 1;
                    source_skipped = true;
                }
                Some(_) => {
                    source_save_path = info.map(|(path, _)| path).filter(|p| !p.is_empty());
                }
            }
        }

        for (i, (site_name, torrent_id, site_url)) in matches.iter().enumerate() {
            if source_skipped || is_cancelled(&cancel) {
                break;
            }
            let Some(site_cfg) = site_configs.get(i).and_then(|c| c.as_ref()) else {
                continue;
            };
            {
                let na = no_access.lock().await;
                if na.contains(site_name) {
                    continue;
                }
            }

            // HDArea 通道优先接口签发的 dl_token 短效直链（1800 秒有效），
            // 无短效链接再退回 apikey/passkey 拼接（对齐 Python 行为）。
            let dl_url = if let Some(u) = dl_urls.get(&(site_name.clone(), *torrent_id)) {
                u.clone()
            } else {
                match site_cfg.api_type.as_deref().unwrap_or("") {
                    t if is_hdarea_site(t) => {
                        tracing::warn!(
                            "站点 {site_name} 无短效下载链接，退回 apikey 直链 (id={torrent_id})"
                        );
                        format!(
                            "{site_url}/download.php?id={torrent_id}&apikey={}",
                            site_cfg.api_key.as_deref().unwrap_or("")
                        )
                    }
                    _ => {
                        let passkey = site_cfg.passkey.as_deref().unwrap_or("");
                        if passkey.is_empty() {
                            tracing::warn!(
                                "站点 {site_name} 既无短效下载链接也无 passkey，跳过 (id={torrent_id})"
                            );
                            continue;
                        }
                        format!("{site_url}/download.php?id={torrent_id}&passkey={passkey}")
                    }
                }
            };

            // 每站每轮下载上限：命中即熔断该站剩余匹配（首次触发时提示一次）
            {
                let counts = download_counts.lock().await;
                if counts.get(site_name).copied().unwrap_or(0) >= download_limit {
                    drop(counts);
                    let mut capped = capped_sites.lock().await;
                    if capped.insert(site_name.clone()) {
                        tracing::warn!(
                            "站点 {site_name} 本轮下载已达上限 ({download_limit})，跳过剩余匹配"
                        );
                    }
                    continue;
                }
            }
            let (mut data, mut reason) = client.try_download(&dl_url, site_name, *torrent_id).await;
            // HDArea 短效直链可能已过期（1800s）：403 时退回 apikey 直链重试一次
            if data.is_none()
                && reason == crate::site_client::DownloadReason::HttpStatus(403)
                && is_hdarea_site(site_cfg.api_type.as_deref().unwrap_or(""))
            {
                let fallback_key = site_cfg.api_key.as_deref().unwrap_or("");
                let fallback =
                    format!("{site_url}/download.php?id={torrent_id}&apikey={fallback_key}");
                if !fallback_key.is_empty() && fallback != dl_url {
                    tracing::info!(
                        "站点 {site_name} 短效直链返回 403，改用 apikey 重试 (id={torrent_id})"
                    );
                    let retry = client.try_download(&fallback, site_name, *torrent_id).await;
                    data = retry.0;
                    reason = retry.1;
                }
            }
            // 计数只含真实发起的请求（死种缓存命中不消耗配额，不计）
            if reason != crate::site_client::DownloadReason::DeadCached {
                *download_counts
                    .lock()
                    .await
                    .entry(site_name.clone())
                    .or_insert(0) += 1;
            }
            let Some(torrent_data) = data else {
                let reason_s = reason_str(&reason);
                if reason_s == "dead_cached" {
                    // 已知死种：与 Python 一致计入「跳过」后继续下一站
                    outcome.skipped += 1;
                    continue;
                }
                outcome.failed += 1;
                *piece_failed_by_site.entry(site_name.clone()).or_insert(0) += 1;
                if reason_s == "timeout" {
                    let mut t = timeouts.lock().await;
                    let c = t.entry(site_name.clone()).or_insert(0);
                    *c += 1;
                    if *c >= MAX_TIMEOUT_ERRORS {
                        let mut na = no_access.lock().await;
                        if na.insert(site_name.clone()) {
                            tracing::warn!("站点 {site_name} 累计 {c} 次下载超时，跳过后续下载");
                        }
                    }
                } else if is_serious_error(&reason_s) {
                    // 凭据类错误记录首个原因，供飞书「去更新凭据」提醒
                    // （对齐 Python setdefault 语义：同站点只留首个）
                    if is_credential_error(&reason_s) {
                        credential_failures
                            .entry(site_name.clone())
                            .or_insert_with(|| reason_s.clone());
                    }
                    let mut s = serious.lock().await;
                    let c = s.entry(site_name.clone()).or_insert(0);
                    *c += 1;
                    if *c >= MAX_SERIOUS_ERRORS {
                        let mut na = no_access.lock().await;
                        if na.insert(site_name.clone()) {
                            tracing::warn!(
                                "站点 {site_name} ({c}次严重错误: {reason_s})，跳过后续下载"
                            );
                        }
                    }
                }
                continue;
            };

            let parsed = parse_bytes(&torrent_data, &entry.file_name, &entry.file_path);
            let Some(parsed) = parsed else {
                outcome.failed += 1;
                *piece_failed_by_site.entry(site_name.clone()).or_insert(0) += 1;
                // 对齐 Python：打印前 20 字节 hex，短文本错误页（如账号停用）可直接辨认
                let head_hex: String = torrent_data
                    .iter()
                    .take(20)
                    .map(|b| format!("{b:02x}"))
                    .collect();
                tracing::warn!(
                    "下载的不是有效torrent文件: {} (站点: {site_name}, 大小: {}, 前20字节: {head_hex})",
                    entry.file_name,
                    torrent_data.len()
                );
                continue;
            };

            // 存活确认：清除死种记录
            let _ = cache.clear_dead_if_alive(site_name, *torrent_id);

            // 增量去重（对齐 Python qb_info_hashes）：已存在直接记「已存在」
            // 并写入辅种记录，跳过下载器 add 请求（双方均为小写 hex）。
            //
            // 全量快照可能因为 qB 刚启动/列表读取失败而不完整；快照没有时再向
            // qB 单查一次。qB 对「同 info_hash、不同 tracker」的重复 add 可能
            // 返回成功（合并 tracker），不单查就会把重复项记成辅种成功。
            let already_known = qb_existing.lock().await.contains(&parsed.info_hash);
            let Some(dl) = dl.clone() else { continue };
            let already_exists = already_known
                || (matches!(dl.conn_kind(), DownloaderKind::Qbittorrent)
                    && dl.qb_torrent_exists(&parsed.info_hash).await);
            if already_exists {
                qb_existing.lock().await.insert(parsed.info_hash.clone());
                let _ = cache.add_reseed_record(&entry.pieces_hash, site_name, *torrent_id);
                piece_succeeded = true;
                outcome.already += 1;
                tracing::info!(
                    "已在下载器: {} -> {site_name} (id={torrent_id})，跳过添加",
                    entry.file_name
                );
                continue;
            }

            // 添加（save_path 传源种子保存目录，辅种种子落盘同目录）
            let result = dl
                .add_torrent_bytes(
                    &torrent_data,
                    skip_hash,
                    auto_start,
                    Some(torrent_tag.as_str()),
                    source_save_path.as_deref(),
                )
                .await;
            match result {
                crate::downloader::AddOutcome::Success => {
                    // qB 对重复 info_hash（常见于同内容不同 tracker）可能返回
                    // 成功但不新增种子；必须回查一次，避免把 tracker 合并
                    // 误记成辅种成功（qB 里没有新种子，用户看到 0 个）。
                    //
                    // 但 qB 写入后到 torrents/info 可见有短暂延迟，刚 add 完
                    // 立刻查可能查不到；必须短轮询，否则会把真实成功误判成失败。
                    let verified = if matches!(dl.conn_kind(), DownloaderKind::Qbittorrent) {
                        qb_torrent_exists_with_retry(&dl, &parsed.info_hash).await
                    } else {
                        true
                    };
                    if !verified {
                        // 批量添加时 qB 可能超过 4 秒才可见；先不判失败，
                        // 阶段3 末尾用一次全量 torrents/info 快照对账。
                        outcome.pending_verify.push(PendingVerify {
                            pieces_hash: entry.pieces_hash.clone(),
                            site_name: site_name.clone(),
                            torrent_id: *torrent_id,
                            info_hash: parsed.info_hash.clone(),
                            file_name: entry.file_name.clone(),
                        });
                        tracing::warn!(
                            "qB 返回添加成功但 4 秒内不可见，留到阶段末对账: {} (站点: {site_name}, id={torrent_id})",
                            entry.file_name
                        );
                        continue;
                    }
                    piece_succeeded = true;
                    outcome.succeeded += 1;
                    *outcome
                        .succeeded_by_site
                        .entry(site_name.clone())
                        .or_insert(0) += 1;
                    qb_existing.lock().await.insert(parsed.info_hash.clone());
                    let _ = cache.add_reseed_record(&entry.pieces_hash, site_name, *torrent_id);
                    tracing::info!(
                        "辅种成功: {} -> {site_name} (id={torrent_id}, target={})",
                        entry.file_name,
                        parsed.info_hash
                    );
                    if auto_start {
                        ensure_started(dl.as_ref(), &parsed.info_hash, &entry.file_name, site_name)
                            .await;
                    }
                }
                crate::downloader::AddOutcome::Duplicate => {
                    // 目标已在下载器（qB 409/幂等命中）：良性终态，配额已消耗但不算失败
                    piece_succeeded = true;
                    outcome.already += 1;
                    let _ = cache.add_reseed_record(&entry.pieces_hash, site_name, *torrent_id);
                    tracing::info!(
                        "已在下载器: {} -> {site_name} (id={torrent_id})，跳过添加",
                        entry.file_name
                    );
                }
                crate::downloader::AddOutcome::Failed => {
                    // 下载 .torrent 已消耗站点下载配额，添加失败必须显式记录，
                    // 否则表现为「配额被消耗但 qB 里没有」却无从追查
                    tracing::warn!(
                        "添加失败（已消耗 {site_name} 下载配额）: {} (id={torrent_id}, save_path={:?})",
                        entry.file_name,
                        source_save_path,
                    );
                    outcome.failed += 1;
                    *piece_failed_by_site.entry(site_name.clone()).or_insert(0) += 1;
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs_f64(0.3)).await;
        }

        // Python 口径：一颗种子只要任一站点成功（含「已在下载器」），
        // 本次的失败不进入总失败/站点失败统计。
        settle_piece(&mut outcome, piece_succeeded, piece_failed_by_site);
        // 这颗种子已通过别的站点成功（或确认已在下载器），待对账项不再影响统计。
        if piece_succeeded {
            outcome.pending_verify.clear();
        }
        outcome.credential_failures = credential_failures;
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serious_errors_only_cover_site_wide_failures() {
        // 404/410/页面不存在是单颗种子死亡，不能熔断整站
        for reason in DEAD_TORRENT_ERRORS {
            assert!(!is_serious_error(reason), "{reason} 不应算整站严重错误");
        }
        // 凭据/权限类错误仍然熔断
        for reason in [
            "http_401",
            "http_403",
            "html_permission_denied",
            "html_forbidden",
            "html_auth_required",
            "auth_redirect",
        ] {
            assert!(is_serious_error(reason), "{reason} 应算整站严重错误");
        }
        assert!(!is_serious_error("timeout"));
    }

    #[test]
    fn settle_piece_discards_failures_after_any_success() {
        // 一颗种子命中两个站点：一个下载失败、另一个成功 -> 失败不计
        let mut outcome = TaskOutcome {
            failed: 1,
            ..Default::default()
        };
        let by_site = HashMap::from([("a".to_string(), 1)]);
        settle_piece(&mut outcome, true, by_site);
        assert_eq!(outcome.failed, 0);
        assert!(outcome.failed_by_site.is_empty());
    }

    #[test]
    fn settle_piece_keeps_failures_when_all_sites_failed() {
        let mut outcome = TaskOutcome {
            failed: 2,
            ..Default::default()
        };
        let by_site = HashMap::from([("a".to_string(), 1), ("b".to_string(), 1)]);
        settle_piece(&mut outcome, false, by_site.clone());
        assert_eq!(outcome.failed, 2);
        assert_eq!(outcome.failed_by_site, by_site);
    }

    #[tokio::test]
    async fn qb_visibility_retries_until_torrent_appears() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let check_calls = calls.clone();
        let visible = wait_until_visible(
            || {
                let check_calls = check_calls.clone();
                async move {
                    let n = check_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    n >= 3
                }
            },
            5,
            Duration::ZERO,
        )
        .await;

        assert!(visible);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn qb_visibility_gives_up_after_budget() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let check_calls = calls.clone();
        let visible = wait_until_visible(
            || {
                let check_calls = check_calls.clone();
                async move {
                    check_calls.fetch_add(1, Ordering::SeqCst);
                    false
                }
            },
            3,
            Duration::ZERO,
        )
        .await;

        assert!(!visible);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
