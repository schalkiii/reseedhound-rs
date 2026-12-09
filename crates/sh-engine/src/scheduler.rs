//! 定时调度器：循环运行辅种引擎。
//!
//! 对齐 Python src/scheduler.py：
//! - 每轮重建引擎保证状态干净
//! - 间隔 = scheduler.interval_minutes * 60
//! - 启动延迟 startup_delay / run_on_start 语义
//! - Ctrl+C / 托盘退出 → 优雅停止（本轮结束后退出）

use std::sync::Arc;
use std::time::Duration;

use sh_core::cache::{RunRecord, TorrentCache};
use sh_core::config::Config;

use crate::feishu::FeishuNotifier;
use crate::seeder::{ReseedEngine, RunOptions};

/// 每轮结果回调类型（GUI 状态同步）。
pub type CycleReportCallback = Arc<dyn Fn(&CycleReport) + Send + Sync>;

/// 每轮开始回调类型（GUI 运行状态同步）。
pub type CycleStartCallback = Arc<dyn Fn(u64) + Send + Sync>;

pub struct ReseedScheduler {
    config: Arc<Config>,
    /// config.yaml 路径（CookieCloud 同步后重建 Config 用）
    config_path: String,
    run_options: RunOptions,
    /// 运行选项动态提供者（GUI 演练模式开关等）：每轮 run_cycle 前拉取，
    /// 返回 None 时沿用构造时的 run_options。
    options_provider: Option<Arc<dyn Fn() -> Option<RunOptions> + Send + Sync>>,
    stop: tokio::sync::watch::Receiver<bool>,
    trigger: Option<tokio::sync::mpsc::Receiver<()>>,
    on_report: Option<CycleReportCallback>,
    on_cycle_start: Option<CycleStartCallback>,
}

/// 单站点轮次摘要。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SiteCycleSummary {
    pub name: String,
    pub matched: u64,
    pub succeeded: u64,
    pub failed: u64,
}

/// 调度器运行摘要（GUI 上报用）。
#[derive(Debug, Clone, Default)]
pub struct CycleReport {
    pub cycle: u64,
    pub total_torrents: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub matched: u64,
    pub dead: u64,
    /// 本轮耗时（秒）。
    pub duration_secs: f64,
    /// 本轮开始时刻（本地时间，YYYY-MM-DD HH:MM:SS）。
    pub started_at: String,
    /// 本轮结束时刻（本地时间，HH:MM:SS）。
    pub finished_at: String,
    /// scheduled / manual。
    pub trigger: String,
    /// copy / hardlink 等运行模式。
    pub mode: String,
    pub dry_run: bool,
    /// 站点明细（按名称排序）。
    pub sites: Vec<SiteCycleSummary>,
    pub error: Option<String>,
}

impl CycleReport {
    /// 转成落盘/界面共用的一行运行摘要，避免两处字段映射各写一遍。
    pub fn to_run_record(&self) -> RunRecord {
        RunRecord {
            id: 0,
            started_at: self.started_at.clone(),
            finished_at: self.finished_at.clone(),
            trigger: self.trigger.clone(),
            mode: self.mode.clone(),
            dry_run: self.dry_run,
            total_torrents: self.total_torrents,
            matched: self.matched,
            succeeded: self.succeeded,
            failed: self.failed,
            dead: self.dead,
            duration_secs: self.duration_secs,
            error: self.error.clone(),
        }
    }
}

impl ReseedScheduler {
    /// `config_path` 必填：每轮 `reload_config` / CookieCloud 同步后都要从磁盘重读，
    /// 必须与调用方实际加载的是同一个文件——早前缺省成 "config.yaml"，
    /// 导致 `--config other.yaml` 的定时任务每轮静默读错配置。
    pub fn new(
        config: Arc<Config>,
        config_path: impl Into<String>,
        run_options: RunOptions,
        stop: tokio::sync::watch::Receiver<bool>,
    ) -> Self {
        Self {
            config_path: config_path.into(),
            config,
            run_options,
            options_provider: None,
            stop,
            trigger: None,
            on_report: None,
            on_cycle_start: None,
        }
    }

    /// 每轮前置：从 CookieCloud 同步站点 Cookie（受 cookiecloud.enabled 控制）。
    ///
    /// 同步失败仅告警并继续本轮，避免 CookieCloud 不可达导致整轮辅种失败。
    /// 同步成功后从磁盘重建 Config（等价 Python reload_sites），本轮引擎使用最新 Cookie。
    async fn sync_cookies_if_enabled(&self) -> Arc<Config> {
        if !self.config.cookiecloud_enabled() {
            return self.config.clone();
        }
        let (Some(uuid), Some(password)) = (
            self.config.cookiecloud_uuid(),
            self.config.cookiecloud_password(),
        ) else {
            tracing::warn!("CookieCloud 未配置 uuid/password，跳过本轮 Cookie 同步");
            return self.config.clone();
        };
        let sites_path = self.config.sites_path.to_string_lossy().to_string();
        match crate::cookiecloud::sync_cookies(
            &self.config.cookiecloud_url(),
            &uuid,
            &password,
            &sites_path,
        )
        .await
        {
            Ok(_) => match Config::load(&self.config_path, &sites_path) {
                Ok(fresh) => {
                    tracing::info!("CookieCloud 同步完成，已重新加载 sites 配置");
                    Arc::new(fresh)
                }
                Err(e) => {
                    tracing::warn!("sites 配置重载失败(本轮使用已有 Cookie): {e}");
                    self.config.clone()
                }
            },
            Err(e) => {
                tracing::warn!("CookieCloud 同步异常(本轮使用已有 Cookie): {e}");
                self.config.clone()
            }
        }
    }

    /// 注入手动触发通道（托盘"立即辅种"等场景）。
    pub fn with_trigger(mut self, rx: tokio::sync::mpsc::Receiver<()>) -> Self {
        self.trigger = Some(rx);
        self
    }

    /// 注入每轮结果回调（GUI 状态同步）。
    pub fn with_on_report(mut self, f: CycleReportCallback) -> Self {
        self.on_report = Some(f);
        self
    }

    /// 注入每轮开始回调（GUI 运行状态同步）。
    pub fn with_on_cycle_start(mut self, f: CycleStartCallback) -> Self {
        self.on_cycle_start = Some(f);
        self
    }

    /// 是否启用定时调度。
    pub fn scheduler_enabled(&self) -> bool {
        self.config.scheduler_enabled()
    }

    /// 更新运行选项（GUI 演练模式开关等；下一轮 run_cycle 生效）。
    pub fn set_run_options(&mut self, options: RunOptions) {
        self.run_options = options;
    }

    /// 注册运行选项动态提供者：每轮 run_cycle 前拉取（GUI 实时开关用）。
    pub fn with_options_provider(
        mut self,
        f: Arc<dyn Fn() -> Option<RunOptions> + Send + Sync>,
    ) -> Self {
        self.options_provider = Some(f);
        self
    }

    /// 当前生效的运行选项（优先 options_provider）。
    fn effective_options(&self) -> RunOptions {
        if let Some(provider) = &self.options_provider {
            if let Some(opts) = provider() {
                return opts;
            }
        }
        self.run_options.clone()
    }

    /// 取出手动触发通道（禁用定时调度时常驻循环自用）。
    pub fn take_trigger(&mut self) -> Option<tokio::sync::mpsc::Receiver<()>> {
        self.trigger.take()
    }

    /// 对外触发结果回调（GUI 状态同步）。
    pub fn report_to(&self, report: &CycleReport) {
        if let Some(cb) = &self.on_report {
            cb(report);
        }
    }

    /// 本轮飞书通知器；`--no-feishu` 或未配置 webhook 时返回 None。
    fn notifier_for(&self, options: &RunOptions) -> Option<FeishuNotifier> {
        if options.no_feishu {
            return None;
        }
        FeishuNotifier::from_config(
            &self.config.feishu_webhook_url(),
            self.config.feishu_secret().as_deref(),
        )
    }

    /// 单轮辅种（CookieCloud 前置同步 + 引擎重建 + 飞书通知）。
    pub async fn run_cycle(&self, cycle: u64) -> CycleReport {
        let start = std::time::Instant::now();
        if let Some(cb) = &self.on_cycle_start {
            cb(cycle);
        }
        let mut report = CycleReport {
            cycle,
            started_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
            ..Default::default()
        };
        let config = self.sync_cookies_if_enabled().await;
        let run_options = self.effective_options();
        report.mode = config.operation_mode();
        report.dry_run = run_options.dry_run;
        match ReseedEngine::new(config).await {
            Ok(engine) => {
                if let Err(e) = engine.start().await {
                    report.error = Some(format!("引擎启动失败: {e}"));
                } else {
                    match engine.run(&run_options).await {
                        Ok(stats) => {
                            report.total_torrents = stats.total_torrents;
                            report.succeeded = stats.succeeded_count;
                            report.failed = stats.failed_count;
                            report.matched = stats.matched_count;
                            report.dead = stats.dead_count;
                            // 站点明细（名称排序）
                            let mut names: std::collections::BTreeSet<String> =
                                stats.site_match_counts.keys().cloned().collect();
                            names.extend(stats.site_succeeded.keys().cloned());
                            names.extend(stats.site_failed.keys().cloned());
                            report.sites = names
                                .into_iter()
                                .map(|name| SiteCycleSummary {
                                    matched: stats
                                        .site_match_counts
                                        .get(&name)
                                        .copied()
                                        .unwrap_or(0),
                                    succeeded: stats
                                        .site_succeeded
                                        .get(&name)
                                        .copied()
                                        .unwrap_or(0),
                                    failed: stats.site_failed.get(&name).copied().unwrap_or(0),
                                    name,
                                })
                                .collect();
                            // 飞书通知（凭据始终取原始配置，与同步无关）
                            if let Some(notifier) = self.notifier_for(&run_options) {
                                notifier.send_report_card(&stats).await;
                                if !stats.credential_failures.is_empty() {
                                    notifier
                                        .send_credential_alert(&stats.credential_failures)
                                        .await;
                                }
                            }
                        }
                        Err(e) => {
                            report.error = Some(format!("辅种运行失败: {e}"));
                        }
                    }
                }
            }
            Err(e) => {
                report.error = Some(format!("引擎构建失败: {e}"));
            }
        }
        report.duration_secs = start.elapsed().as_secs_f64();
        report.finished_at = chrono::Local::now().format("%H:%M:%S").to_string();
        report
    }

    /// 从磁盘重读 config.yaml（GUI 保存即写盘，调度参数实时生效）。
    /// 读取失败时沿用现有配置并告警。
    fn reload_config(&self) -> Arc<Config> {
        let sites_path = self.config.sites_path.to_string_lossy().to_string();
        match Config::load(&self.config_path, &sites_path) {
            Ok(fresh) => Arc::new(fresh),
            Err(e) => {
                tracing::warn!("config 重读失败(沿用旧配置): {e}");
                self.config.clone()
            }
        }
    }

    /// 调度主循环：定时轮次 + 手动触发 + 退出信号三路 select。
    ///
    /// 调度开关与间隔每轮（及等待期间每 CONFIG_TICK）从磁盘重读，
    /// GUI 修改保存后无需重启程序即可生效。
    pub async fn run(&mut self) -> anyhow::Result<()> {
        const CONFIG_TICK: Duration = Duration::from_secs(5);
        let startup_delay = Duration::from_secs_f64(self.config.scheduler_startup_delay());
        let run_on_start = self.config.scheduler_run_on_start();

        let mut cycle: u64 = 0;
        let mut first = true;
        tracing::info!(
            "调度器启动: 间隔 {:.0?}{}",
            Duration::from_secs_f64(self.config.scheduler_interval_seconds()),
            if run_on_start {
                ", 立即执行首轮"
            } else {
                ""
            }
        );

        if startup_delay > Duration::ZERO {
            tracing::info!("启动延迟 {:.0?}", startup_delay);
            tokio::select! {
                _ = tokio::time::sleep(startup_delay) => {}
                _ = self.stop.changed() => {
                    tracing::info!("退出信号：调度器未启动即停止");
                    return Ok(());
                }
            }
        }

        loop {
            // 每轮重读配置（本轮引擎与 CookieCloud 同步使用最新值）
            self.config = self.reload_config();
            let mut enabled = self.config.scheduler_enabled();
            let mut interval = self.config.scheduler_interval_seconds();

            if enabled && (run_on_start || !first) {
                cycle += 1;
                self.execute_cycle(cycle, "scheduled").await;
            }
            first = false;

            // 等待间隔 / 手动触发 / 退出信号；每 CONFIG_TICK 重读调度配置
            let mut elapsed = 0f64;
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(CONFIG_TICK) => {
                        elapsed += CONFIG_TICK.as_secs_f64();
                        self.config = self.reload_config();
                        let new_enabled = self.config.scheduler_enabled();
                        let new_interval = self.config.scheduler_interval_seconds();
                        if new_enabled != enabled || new_interval != interval {
                            tracing::info!(
                                "调度配置已变更: enabled={new_enabled}, interval={new_interval:.0}s（实时生效）"
                            );
                            enabled = new_enabled;
                            interval = new_interval;
                            elapsed = 0.0;
                        }
                        if enabled && elapsed >= interval {
                            break;
                        }
                    }
                    _ = self.stop.changed() => {
                        tracing::info!("收到退出信号，调度器停止");
                        return Ok(());
                    }
                    received = async {
                        match self.trigger.as_mut() {
                            Some(rx) => rx.recv().await.is_some(),
                            None => std::future::pending().await,
                        }
                    } => {
                        if received {
                            cycle += 1;
                            tracing::info!("===== 手动触发 第 {cycle} 轮辅种 =====");
                            self.execute_cycle(cycle, "manual").await;
                            elapsed = 0.0;
                        }
                        // 触发通道关闭（发送端全部 drop）→ 忽略，继续定时轮次
                    }
                }
            }
        }
    }

    /// 执行单轮并上报（日志 + 回调）。
    async fn execute_cycle(&self, cycle: u64, trigger: &str) {
        tracing::info!("===== 第 {cycle} 轮辅种 =====");
        let mut report = self.run_cycle(cycle).await;
        report.trigger = trigger.to_string();
        if let Some(err) = &report.error {
            tracing::error!("{err}");
        }
        self.record_run(&report);
        if let Some(cb) = &self.on_report {
            cb(&report);
        }
    }

    /// 落盘本轮摘要。写库失败只告警，不影响辅种结果与 GUI 上报。
    fn record_run(&self, report: &CycleReport) {
        let record = report.to_run_record();
        let db_path = self.config.db_path();
        match TorrentCache::open(&db_path).and_then(|cache| cache.insert_run(&record)) {
            Ok(id) => tracing::debug!("运行历史已写入 id={id}（{db_path}）"),
            Err(e) => tracing::warn!("运行历史写入失败（{db_path}）: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scheduler_stops_on_signal() {
        let cfg_path = std::env::temp_dir().join("sh_sched_test_cfg.yaml");
        let sites_path = std::env::temp_dir().join("sh_sched_test_sites.yaml");
        // run_on_start=false：避免首轮 execute_cycle 构建引擎时
        // 以默认 db 路径在 crate 目录下创建 data/cache.db
        std::fs::write(
            &cfg_path,
            "global: {mode: pieces_hash}\nscheduler: {enabled: true, run_on_start: false}\n",
        )
        .unwrap();
        std::fs::write(&sites_path, "sites: []\n").unwrap();
        let config = Arc::new(
            Config::load(cfg_path.to_str().unwrap(), sites_path.to_str().unwrap()).unwrap(),
        );
        let (tx, rx) = tokio::sync::watch::channel(false);
        let mut scheduler = ReseedScheduler::new(
            config,
            cfg_path.to_str().unwrap(),
            RunOptions::default(),
            rx,
        );

        // 立即发停止信号：run() 应快速返回而非进入循环
        tx.send(true).unwrap();
        let start = std::time::Instant::now();
        // run_on_start=false 时首轮直接等待 → 收到信号退出
        let result = tokio::time::timeout(Duration::from_secs(2), scheduler.run()).await;
        assert!(result.is_ok(), "scheduler should exit promptly");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    /// 定时模式每轮重读的必须是调用方指定的那份配置。
    /// 回归 2026-12-02 前缺省 "config.yaml" 导致的静默换配置问题。
    #[tokio::test]
    async fn reload_reads_the_given_config_path() {
        let dir = std::env::temp_dir().join(format!(
            "sh_sched_path_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("alt.yaml");
        let sites = dir.join("sites.yaml");
        std::fs::write(
            &cfg,
            "global: {mode: pieces_hash}\nscheduler: {enabled: false}\n",
        )
        .unwrap();
        std::fs::write(&sites, "sites: []\n").unwrap();

        let config =
            Arc::new(Config::load(cfg.to_str().unwrap(), sites.to_str().unwrap()).unwrap());
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let scheduler =
            ReseedScheduler::new(config, cfg.to_str().unwrap(), RunOptions::default(), rx);

        // 改盘上内容：reload 必须读 alt.yaml，而不是工作目录下的 config.yaml
        std::fs::write(
            &cfg,
            "global: {mode: jackett}\nscheduler: {enabled: false}\n",
        )
        .unwrap();
        assert_eq!(scheduler.reload_config().operation_mode(), "jackett");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_feishu_option_skips_notifier() {
        let dir = temp_dir("no_feishu");
        let (config, cfg_path) = write_config(
            &dir,
            "notify: {feishu: {webhook_url: \"https://example.com/hook\"}}\n",
        );
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let scheduler = ReseedScheduler::new(config, cfg_path, RunOptions::default(), stop_rx);

        assert!(scheduler
            .notifier_for(&RunOptions {
                no_feishu: true,
                ..Default::default()
            })
            .is_none());
        assert!(scheduler.notifier_for(&RunOptions::default()).is_some());
    }

    #[test]
    fn cycle_report_maps_to_run_record() {
        let report = CycleReport {
            cycle: 9,
            total_torrents: 100,
            succeeded: 7,
            failed: 2,
            matched: 12,
            dead: 1,
            duration_secs: 3.5,
            started_at: "2026-12-04 10:00:00".into(),
            finished_at: "10:00:03".into(),
            trigger: "manual".into(),
            mode: "copy".into(),
            dry_run: true,
            sites: vec![],
            error: Some("站点超时".into()),
        };
        let run = report.to_run_record();
        assert_eq!(run.id, 0);
        assert_eq!(run.started_at, report.started_at);
        assert_eq!(run.trigger, "manual");
        assert_eq!(run.mode, "copy");
        assert!(run.dry_run);
        assert_eq!(run.total_torrents, 100);
        assert_eq!(run.matched, 12);
        assert_eq!(run.succeeded, 7);
        assert_eq!(run.failed, 2);
        assert_eq!(run.dead, 1);
        assert_eq!(run.duration_secs, 3.5);
        assert_eq!(run.error.as_deref(), Some("站点超时"));
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sh_sched_{name}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_config(dir: &std::path::Path, extra: &str) -> (Arc<Config>, String) {
        let torrent_dir = dir.join("torrents");
        std::fs::create_dir_all(&torrent_dir).unwrap();
        let cfg_path = dir.join("config.yaml");
        let sites_path = dir.join("sites.yaml");
        let text = format!(
            "global: {{mode: pieces_hash}}\n\
             downloader: {{torrent_dir: \"{}\"}}\n\
             db: {{path: \"{}\"}}\n\
             log: {{level: ERROR, file: \"{}\"}}\n\
             scheduler: {{enabled: false}}\n{extra}",
            torrent_dir.to_string_lossy().replace('\\', "/"),
            dir.join("data/cache.db")
                .to_string_lossy()
                .replace('\\', "/"),
            dir.join("logs/reseed.log")
                .to_string_lossy()
                .replace('\\', "/")
        );
        std::fs::write(&cfg_path, text).unwrap();
        std::fs::write(&sites_path, "sites: []\n").unwrap();
        let config = Arc::new(
            Config::load(cfg_path.to_str().unwrap(), sites_path.to_str().unwrap()).unwrap(),
        );
        (config, cfg_path.to_string_lossy().into_owned())
    }

    #[tokio::test]
    async fn manual_trigger_runs_cycle_reports_and_records() {
        let dir = temp_dir("manual");
        let (config, cfg_path) = write_config(&dir, "");
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let (trigger_tx, trigger_rx) = tokio::sync::mpsc::channel(1);
        let (report_tx, mut report_rx) = tokio::sync::mpsc::unbounded_channel();
        let starts = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let starts_for_cb = starts.clone();
        let mut scheduler = ReseedScheduler::new(config, cfg_path, RunOptions::default(), stop_rx)
            .with_trigger(trigger_rx)
            .with_on_report(Arc::new(move |report: &CycleReport| {
                let _ = report_tx.send(report.clone());
            }))
            .with_on_cycle_start(Arc::new(move |_cycle| {
                starts_for_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }));

        let handle = tokio::spawn(async move { scheduler.run().await });
        trigger_tx.send(()).await.unwrap();
        let report = tokio::time::timeout(Duration::from_secs(5), report_rx.recv())
            .await
            .expect("manual cycle should report within 5s")
            .expect("report channel should stay open");
        assert_eq!(report.trigger, "manual");
        assert!(report.error.is_some(), "没有下载器 host 时应上报启动失败");
        assert_eq!(starts.load(std::sync::atomic::Ordering::Relaxed), 1);

        stop_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("scheduler should stop")
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn startup_delay_can_be_interrupted_by_stop_signal() {
        let dir = temp_dir("delay");
        let torrent_dir = dir.join("torrents");
        std::fs::create_dir_all(&torrent_dir).unwrap();
        let cfg_path = dir.join("config.yaml");
        let sites_path = dir.join("sites.yaml");
        std::fs::write(
            &cfg_path,
            format!(
                "global: {{mode: pieces_hash}}\n\
                 downloader: {{torrent_dir: \"{}\"}}\n\
                 db: {{path: \"{}\"}}\n\
                 scheduler: {{enabled: true, startup_delay: 60, run_on_start: true}}\n",
                torrent_dir.to_string_lossy().replace('\\', "/"),
                dir.join("data/cache.db")
                    .to_string_lossy()
                    .replace('\\', "/")
            ),
        )
        .unwrap();
        std::fs::write(&sites_path, "sites: []\n").unwrap();
        let config = Arc::new(
            Config::load(cfg_path.to_str().unwrap(), sites_path.to_str().unwrap()).unwrap(),
        );
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let mut scheduler = ReseedScheduler::new(
            config,
            cfg_path.to_string_lossy().into_owned(),
            RunOptions::default(),
            stop_rx,
        );
        stop_tx.send(true).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), scheduler.run()).await;
        assert!(result.is_ok(), "启动延迟应被退出信号打断");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn sync_cookies_skips_disabled_and_missing_credentials() {
        let dir = temp_dir("cookie");
        let (config, cfg_path) = write_config(&dir, "");
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let scheduler =
            ReseedScheduler::new(config.clone(), cfg_path, RunOptions::default(), stop_rx);
        let same = scheduler.sync_cookies_if_enabled().await;
        assert!(Arc::ptr_eq(&same, &config));

        let no_uuid_dir = temp_dir("cookie_no_uuid");
        let (no_uuid, no_uuid_path) = write_config(&no_uuid_dir, "cookiecloud: {enabled: true}\n");
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let scheduler = ReseedScheduler::new(
            no_uuid.clone(),
            no_uuid_path,
            RunOptions::default(),
            stop_rx,
        );
        let same = scheduler.sync_cookies_if_enabled().await;
        assert!(Arc::ptr_eq(&same, &no_uuid));

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&no_uuid_dir);
    }

    #[test]
    fn effective_options_prefers_provider_and_falls_back() {
        let dir = temp_dir("opts");
        let (config, cfg_path) = write_config(&dir, "");
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let mut scheduler = ReseedScheduler::new(
            config,
            cfg_path,
            RunOptions {
                dry_run: false,
                ..Default::default()
            },
            stop_rx,
        );
        scheduler = scheduler.with_options_provider(Arc::new(|| {
            Some(RunOptions {
                dry_run: true,
                ..Default::default()
            })
        }));
        assert!(scheduler.effective_options().dry_run);

        scheduler.options_provider = Some(Arc::new(|| None));
        assert!(!scheduler.effective_options().dry_run);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_reload_keeps_previous_config() {
        let dir = temp_dir("bad_reload");
        let (config, cfg_path) = write_config(&dir, "");
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let scheduler =
            ReseedScheduler::new(config, cfg_path.clone(), RunOptions::default(), stop_rx);
        std::fs::write(&cfg_path, "global: [\n").unwrap();
        assert_eq!(scheduler.reload_config().operation_mode(), "pieces_hash");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_callback_and_trigger_take_work() {
        let dir = temp_dir("callback");
        let (config, cfg_path) = write_config(&dir, "");
        let (_stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let (trigger_tx, trigger_rx) = tokio::sync::mpsc::channel(1);
        let seen = Arc::new(std::sync::Mutex::new(None));
        let seen_for_cb = seen.clone();
        let mut scheduler = ReseedScheduler::new(config, cfg_path, RunOptions::default(), stop_rx)
            .with_trigger(trigger_rx)
            .with_on_report(Arc::new(move |report: &CycleReport| {
                *seen_for_cb.lock().unwrap() = Some(report.cycle);
            }));
        scheduler.report_to(&CycleReport {
            cycle: 7,
            ..Default::default()
        });
        assert_eq!(*seen.lock().unwrap(), Some(7));
        assert!(scheduler.take_trigger().is_some());
        assert!(scheduler.take_trigger().is_none());
        drop(trigger_tx);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
