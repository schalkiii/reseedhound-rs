//! SQLite 缓存（对齐 Python src/storage/cache.py）。
//!
//! 基础三表 schema 与 Python 版完全兼容（老库直接可用）：
//! - pieces_cache / reseed_history / dead_torrents
//! - reseed_history 唯一索引首次升级先去重（老库兼容）
//!
//! 另有 Rust 版新增的 run_history（每轮辅种摘要，只追加），
//! 老库打开时自动建表，不影响 Python 版已有表。
//!
//! Python 版每操作开新连接（aiosqlite.connect per call）；Rust 版持有单个
//! Mutex<Connection>——语义等价（SQLite 串行写），且免每次连接开销。

use std::path::Path;
use std::sync::Mutex;

use rusqlite::Connection;

pub struct TorrentCache {
    conn: Mutex<Connection>,
}

/// 运行历史保留条数：只保留最近 200 轮，避免长期运行无限增长。
const RUN_HISTORY_KEEP: i64 = 200;

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 单轮辅种摘要（run_history 一行）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunRecord {
    pub id: i64,
    /// 本轮开始时刻（本地时间，YYYY-MM-DD HH:MM:SS）。
    pub started_at: String,
    /// 本轮结束时刻（本地时间，HH:MM:SS）。
    pub finished_at: String,
    /// scheduled / manual。
    pub trigger: String,
    /// copy / hardlink 等运行模式。
    pub mode: String,
    pub dry_run: bool,
    pub total_torrents: u64,
    pub matched: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub dead: u64,
    pub duration_secs: f64,
    pub error: Option<String>,
}

impl TorrentCache {
    pub fn open(db_path: &str) -> anyhow::Result<Self> {
        let path = Path::new(db_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let cache = Self {
            conn: Mutex::new(conn),
        };
        cache.init()?;
        Ok(cache)
    }

    /// 取连接：锁中毒不传染。
    ///
    /// 持锁线程 panic 后标准库会把 Mutex 标记为中毒，此前每处 `lock().unwrap()`
    /// 都会连锁 panic，把一次局部异常放大成进程级崩溃。SQLite 自身有事务保证，
    /// 这里直接复用内层连接即可。
    fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn init(&self) -> anyhow::Result<()> {
        let conn = self.conn();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS pieces_cache (
                pieces_hash TEXT PRIMARY KEY,
                info_hash TEXT NOT NULL,
                file_name TEXT NOT NULL,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE IF NOT EXISTS reseed_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                pieces_hash TEXT NOT NULL,
                site_name TEXT NOT NULL,
                torrent_id INTEGER NOT NULL,
                created_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
            );
            CREATE INDEX IF NOT EXISTS idx_pieces_hash ON pieces_cache(pieces_hash);
            CREATE TABLE IF NOT EXISTS file_cache (
                path TEXT PRIMARY KEY,
                mtime INTEGER NOT NULL,
                size INTEGER NOT NULL,
                info_hash TEXT NOT NULL,
                pieces_hash TEXT NOT NULL,
                file_name TEXT NOT NULL,
                torrent_name TEXT,
                total_size INTEGER,
                announce TEXT,
                announce_list TEXT
            );
            CREATE TABLE IF NOT EXISTS site_query_cache (
                site_name TEXT NOT NULL,
                pieces_hash TEXT NOT NULL,
                checked_at INTEGER NOT NULL,
                PRIMARY KEY (site_name, pieces_hash)
            );
            CREATE INDEX IF NOT EXISTS idx_site_query_checked
            ON site_query_cache(checked_at);
            CREATE TABLE IF NOT EXISTS host_rate_limits (
                host TEXT PRIMARY KEY,
                interval_secs REAL NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS dead_torrents (
                site_name TEXT NOT NULL,
                torrent_id INTEGER NOT NULL,
                first_dead_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                last_dead_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP,
                PRIMARY KEY (site_name, torrent_id)
            );
            CREATE INDEX IF NOT EXISTS idx_dead_first ON dead_torrents(first_dead_at);
            CREATE TABLE IF NOT EXISTS run_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                started_at TEXT NOT NULL,
                finished_at TEXT NOT NULL,
                trigger TEXT NOT NULL,
                mode TEXT NOT NULL,
                dry_run INTEGER NOT NULL DEFAULT 0,
                total_torrents INTEGER NOT NULL DEFAULT 0,
                matched INTEGER NOT NULL DEFAULT 0,
                succeeded INTEGER NOT NULL DEFAULT 0,
                failed INTEGER NOT NULL DEFAULT 0,
                dead INTEGER NOT NULL DEFAULT 0,
                duration_secs REAL NOT NULL DEFAULT 0,
                error TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_run_history_started
            ON run_history(started_at DESC);",
        )?;
        // 唯一索引首次升级：先去重（对齐 Python 首次升级逻辑）
        let exists: bool = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='uq_reseed_history'",
            [],
            |row| row.get::<_, i64>(0),
        )? > 0;
        if !exists {
            conn.execute_batch(
                "DELETE FROM reseed_history WHERE id NOT IN (
                    SELECT MIN(id) FROM reseed_history
                    GROUP BY pieces_hash, site_name, torrent_id
                );
                CREATE UNIQUE INDEX IF NOT EXISTS uq_reseed_history
                ON reseed_history(pieces_hash, site_name, torrent_id);",
            )?;
        }
        Ok(())
    }

    /// 返回 pieces_hash 不在缓存中的条目索引集合语义：
    /// 直接返回未缓存的 pieces_hash 列表（500 一批，对齐 Python batch 语义）。
    pub fn filter_uncached(&self, hashes: &[String]) -> anyhow::Result<Vec<String>> {
        let conn = self.conn();
        let mut uncached = Vec::new();
        for batch in hashes.chunks(500) {
            let placeholders = vec!["?"; batch.len()].join(",");
            let sql = format!(
                "SELECT pieces_hash FROM pieces_cache WHERE pieces_hash IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let cached: std::collections::HashSet<String> = stmt
                .query_map(rusqlite::params_from_iter(batch.iter()), |row| {
                    row.get::<_, String>(0)
                })?
                .filter_map(|r| r.ok())
                .collect();
            uncached.extend(batch.iter().filter(|h| !cached.contains(*h)).cloned());
        }
        Ok(uncached)
    }

    pub fn add_batch(
        &self,
        entries: &[(String, String, String)], // (pieces_hash, info_hash, file_name)
    ) -> anyhow::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO pieces_cache (pieces_hash, info_hash, file_name) VALUES (?, ?, ?)")?;
            for (ph, ih, name) in entries {
                stmt.execute(rusqlite::params![ph, ih, name])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 追加一轮运行摘要，返回自增 id。
    pub fn insert_run(&self, run: &RunRecord) -> anyhow::Result<i64> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO run_history (
                started_at, finished_at, trigger, mode, dry_run,
                total_torrents, matched, succeeded, failed, dead,
                duration_secs, error
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            rusqlite::params![
                run.started_at,
                run.finished_at,
                run.trigger,
                run.mode,
                run.dry_run as i64,
                run.total_torrents as i64,
                run.matched as i64,
                run.succeeded as i64,
                run.failed as i64,
                run.dead as i64,
                run.duration_secs,
                run.error,
            ],
        )?;
        let id = conn.last_insert_rowid();
        // 只保留最近 RUN_HISTORY_KEEP 条；单表很小，NOT IN 子查询足够。
        conn.execute(
            "DELETE FROM run_history WHERE id NOT IN (
                SELECT id FROM run_history ORDER BY id DESC LIMIT ?
            )",
            [RUN_HISTORY_KEEP],
        )?;
        Ok(id)
    }

    /// 最近若干轮，按时间从新到旧。
    pub fn recent_runs(&self, limit: usize) -> anyhow::Result<Vec<RunRecord>> {
        let limit = limit.clamp(1, 500) as i64;
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, started_at, finished_at, trigger, mode, dry_run,
                    total_torrents, matched, succeeded, failed, dead,
                    duration_secs, error
             FROM run_history ORDER BY id DESC LIMIT ?",
        )?;
        let rows = stmt.query_map([limit], |row| {
            Ok(RunRecord {
                id: row.get(0)?,
                started_at: row.get(1)?,
                finished_at: row.get(2)?,
                trigger: row.get(3)?,
                mode: row.get(4)?,
                dry_run: row.get::<_, i64>(5)? != 0,
                total_torrents: row.get::<_, i64>(6)?.max(0) as u64,
                matched: row.get::<_, i64>(7)?.max(0) as u64,
                succeeded: row.get::<_, i64>(8)?.max(0) as u64,
                failed: row.get::<_, i64>(9)?.max(0) as u64,
                dead: row.get::<_, i64>(10)?.max(0) as u64,
                duration_secs: row.get(11)?,
                error: row.get(12)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// 批量查询文件级解析缓存（path + mtime + size 完全一致才算命中）。
    ///
    /// 命中可跳过整个「读文件 + bencode 解析 + 算 pieces_hash」流程——
    /// pieces_cache 只按 pieces_hash 记账，无法替代这一步。
    pub fn lookup_file_cache(
        &self,
        keys: &[(String, i64, i64)],
    ) -> anyhow::Result<std::collections::HashMap<String, crate::parser::TorrentInfo>> {
        use crate::parser::TorrentInfo;
        let conn = self.conn();
        let mut out = std::collections::HashMap::new();
        for batch in keys.chunks(900) {
            let identity: std::collections::HashMap<&str, (i64, i64)> = batch
                .iter()
                .map(|(p, m, s)| (p.as_str(), (*m, *s)))
                .collect();
            let placeholders = vec!["?"; batch.len()].join(",");
            let sql = format!(
                "SELECT path, mtime, size, info_hash, pieces_hash, file_name, \
                        torrent_name, total_size, announce, announce_list \
                 FROM file_cache WHERE path IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(
                rusqlite::params_from_iter(batch.iter().map(|k| k.0.clone())),
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                    ))
                },
            )?;
            for row in rows {
                let (
                    path,
                    mtime,
                    size,
                    info_hash,
                    pieces_hash,
                    file_name,
                    torrent_name,
                    total_size,
                    announce,
                    announce_list,
                ) = row?;
                // 文件身份校验：mtime/size 任一不符即视为未命中（文件被替换过）
                if identity.get(path.as_str()) != Some(&(mtime, size)) {
                    continue;
                }
                let announce_list =
                    announce_list.and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok());
                out.insert(
                    path,
                    TorrentInfo {
                        info_hash,
                        pieces_hash,
                        file_name,
                        file_path: String::new(),
                        torrent_name,
                        total_size,
                        announce,
                        announce_list,
                    },
                );
            }
        }
        Ok(out)
    }

    /// 写入/更新文件级解析缓存（INSERT OR REPLACE）。
    pub fn store_file_cache(
        &self,
        entries: &[(String, i64, i64, crate::parser::TorrentInfo)],
    ) -> anyhow::Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO file_cache \
                 (path, mtime, size, info_hash, pieces_hash, file_name, \
                  torrent_name, total_size, announce, announce_list) \
                 VALUES (?,?,?,?,?,?,?,?,?,?)",
            )?;
            for (path, mtime, size, info) in entries {
                let announce_list = info
                    .announce_list
                    .as_ref()
                    .map(|l| serde_json::to_string(l).unwrap_or_default());
                stmt.execute(rusqlite::params![
                    path,
                    mtime,
                    size,
                    info.info_hash,
                    info.pieces_hash,
                    info.file_name,
                    info.torrent_name,
                    info.total_size,
                    info.announce,
                    announce_list
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 裁剪 keep 集合之外的陈旧行（对应文件已从 BT_backup 删除）。
    pub fn prune_file_cache(
        &self,
        keep: &std::collections::HashSet<String>,
    ) -> anyhow::Result<usize> {
        let conn = self.conn();
        let mut stale: Vec<String> = Vec::new();
        {
            let mut stmt = conn.prepare("SELECT path FROM file_cache")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                let path = row?;
                if !keep.contains(&path) {
                    stale.push(path);
                }
            }
        }
        let mut deleted = 0usize;
        for batch in stale.chunks(900) {
            let placeholders = vec!["?"; batch.len()].join(",");
            let sql = format!("DELETE FROM file_cache WHERE path IN ({placeholders})");
            deleted += conn.execute(&sql, rusqlite::params_from_iter(batch.iter()))?;
        }
        Ok(deleted)
    }

    pub fn add_reseed_record(
        &self,
        pieces_hash: &str,
        site_name: &str,
        torrent_id: i64,
    ) -> anyhow::Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT OR IGNORE INTO reseed_history (pieces_hash, site_name, torrent_id) VALUES (?, ?, ?)",
            rusqlite::params![pieces_hash, site_name, torrent_id],
        )?;
        Ok(())
    }

    /// 返回 {site_name: {pieces_hash}}（只含传入列表中命中的）
    pub fn get_reseeded_hashes_by_site(
        &self,
        hashes: &[String],
    ) -> anyhow::Result<std::collections::HashMap<String, std::collections::HashSet<String>>> {
        let mut result: std::collections::HashMap<String, std::collections::HashSet<String>> =
            Default::default();
        if hashes.is_empty() {
            return Ok(result);
        }
        let conn = self.conn();
        for batch in hashes.chunks(500) {
            let placeholders = vec!["?"; batch.len()].join(",");
            let sql = format!(
                "SELECT DISTINCT pieces_hash, site_name FROM reseed_history WHERE pieces_hash IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(batch.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (ph, site) = row?;
                result.entry(site).or_default().insert(ph);
            }
        }
        Ok(result)
    }

    /// 返回近 `ttl_secs` 秒内已确认过「站点无此 pieces_hash」的集合。
    ///
    /// 只由阶段2 的真实成功响应写入；429/403/超时不会写入，避免把不确定结果
    /// 当成永久无匹配。`ttl_secs <= 0` 表示关闭负缓存。
    pub fn fresh_site_queries(
        &self,
        site_name: &str,
        hashes: &[String],
        ttl_secs: i64,
    ) -> anyhow::Result<std::collections::HashSet<String>> {
        let mut fresh = std::collections::HashSet::new();
        if ttl_secs <= 0 || hashes.is_empty() {
            return Ok(fresh);
        }
        let cutoff = now_unix_secs().saturating_sub(ttl_secs);
        let conn = self.conn();
        for batch in hashes.chunks(500) {
            let placeholders = vec!["?"; batch.len()].join(",");
            let sql = format!(
                "SELECT pieces_hash FROM site_query_cache \
                 WHERE site_name = ? AND checked_at >= ? AND pieces_hash IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut params: Vec<rusqlite::types::Value> =
                vec![site_name.to_string().into(), cutoff.into()];
            params.extend(batch.iter().cloned().map(Into::into));
            let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
                row.get::<_, String>(0)
            })?;
            for row in rows {
                fresh.insert(row?);
            }
        }
        Ok(fresh)
    }

    /// 记录「这些 pieces_hash 已在站点查过且无匹配」。
    ///
    /// 调用方必须只在站点返回明确成功、且响应里没有该 hash 时调用；
    /// 匹配到的 hash 不写入，失败后下次仍会重查。
    pub fn mark_site_queries(&self, site_name: &str, hashes: &[String]) -> anyhow::Result<()> {
        if hashes.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO site_query_cache (site_name, pieces_hash, checked_at) \
                 VALUES (?, ?, ?)",
            )?;
            let now = now_unix_secs();
            for batch in hashes.chunks(300) {
                for hash in batch {
                    stmt.execute(rusqlite::params![site_name, hash, now])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// 清理超过 TTL 的负缓存条目，防止表随轮次无限增长。
    pub fn prune_site_query_cache(&self, ttl_secs: i64) -> anyhow::Result<usize> {
        if ttl_secs <= 0 {
            return Ok(0);
        }
        let cutoff = now_unix_secs().saturating_sub(ttl_secs);
        let conn = self.conn();
        let deleted = conn.execute(
            "DELETE FROM site_query_cache WHERE checked_at < ?",
            [cutoff],
        )?;
        Ok(deleted)
    }

    /// 读取上一次运行收敛出的站点 API 间隔（host -> 秒）。
    ///
    /// 只保存间隔本身，不保存 `next_allowed` 这类进程内时刻；这样重启后不会
    /// 因为旧时间戳而永久阻塞。非法值直接跳过，按默认间隔重新学习。
    pub fn load_host_rate_limits(&self) -> anyhow::Result<std::collections::HashMap<String, f64>> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT host, interval_secs FROM host_rate_limits")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (host, interval) = row?;
            if !host.is_empty() && interval.is_finite() && interval > 0.0 {
                out.insert(host, interval);
            }
        }
        Ok(out)
    }

    /// 持久化一个 host 的 API 间隔；调用方负责只在间隔真正变化时写。
    pub fn save_host_rate_limit(&self, host: &str, interval_secs: f64) -> anyhow::Result<()> {
        if host.is_empty() || !interval_secs.is_finite() || interval_secs <= 0.0 {
            return Ok(());
        }
        let conn = self.conn();
        conn.execute(
            "INSERT INTO host_rate_limits (host, interval_secs, updated_at) VALUES (?, ?, ?) \
             ON CONFLICT(host) DO UPDATE SET interval_secs = excluded.interval_secs, \
             updated_at = excluded.updated_at",
            rusqlite::params![host, interval_secs, now_unix_secs()],
        )?;
        Ok(())
    }

    pub fn get_stats(&self) -> anyhow::Result<(i64, i64)> {
        let conn = self.conn();
        let cached: i64 = conn.query_row("SELECT COUNT(*) FROM pieces_cache", [], |r| r.get(0))?;
        let reseeded: i64 =
            conn.query_row("SELECT COUNT(*) FROM reseed_history", [], |r| r.get(0))?;
        Ok((cached, reseeded))
    }

    /// 持续死亡 ≥ min_days 天的 (site, torrent_id)
    pub fn load_persistent_dead(
        &self,
        min_days: f64,
    ) -> anyhow::Result<std::collections::HashSet<(String, i64)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT site_name, torrent_id FROM dead_torrents \
             WHERE julianday('now') - julianday(first_dead_at) >= ?",
        )?;
        let rows = stmt.query_map(rusqlite::params![min_days], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = std::collections::HashSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    pub fn record_dead(&self, site_name: &str, torrent_id: i64) -> anyhow::Result<()> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO dead_torrents (site_name, torrent_id, first_dead_at, last_dead_at) \
             VALUES (?, ?, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP) \
             ON CONFLICT(site_name, torrent_id) DO UPDATE SET last_dead_at = CURRENT_TIMESTAMP",
            rusqlite::params![site_name, torrent_id],
        )?;
        Ok(())
    }

    pub fn clear_dead_if_alive(&self, site_name: &str, torrent_id: i64) -> anyhow::Result<()> {
        let conn = self.conn();
        conn.execute(
            "DELETE FROM dead_torrents WHERE site_name = ? AND torrent_id = ?",
            rusqlite::params![site_name, torrent_id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_db(name: &str) -> String {
        let p = std::env::temp_dir().join(format!("sh_cache_test_{name}.db"));
        let _ = std::fs::remove_file(&p);
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn cache_roundtrip() {
        let db = tmp_db("roundtrip");
        let cache = TorrentCache::open(&db).unwrap();

        let uncached = cache
            .filter_uncached(&["a".into(), "b".into(), "c".into()])
            .unwrap();
        assert_eq!(uncached.len(), 3);

        cache
            .add_batch(&[
                ("a".into(), "ia".into(), "fa".into()),
                ("b".into(), "ib".into(), "fb".into()),
            ])
            .unwrap();

        let uncached = cache
            .filter_uncached(&["a".into(), "b".into(), "c".into()])
            .unwrap();
        assert_eq!(uncached, vec!["c".to_string()]);

        cache.add_reseed_record("a", "site1", 42).unwrap();
        // 幂等：唯一索引去重
        cache.add_reseed_record("a", "site1", 42).unwrap();
        let by_site = cache.get_reseeded_hashes_by_site(&["a".into()]).unwrap();
        assert_eq!(by_site["site1"].len(), 1);

        let (cached, reseeded) = cache.get_stats().unwrap();
        assert_eq!((cached, reseeded), (2, 1));
    }

    #[test]
    fn site_query_cache_roundtrip_and_ttl() {
        let db = tmp_db("site_query");
        let cache = TorrentCache::open(&db).unwrap();
        cache
            .mark_site_queries("site1", &["a".into(), "b".into()])
            .unwrap();

        let fresh = cache
            .fresh_site_queries("site1", &["a".into(), "b".into(), "c".into()], 3600)
            .unwrap();
        assert_eq!(fresh.len(), 2);
        assert!(fresh.contains("a") && fresh.contains("b"));
        assert!(!fresh.contains("c"));

        // 不同站点不串缓存
        let other = cache
            .fresh_site_queries("site2", &["a".into()], 3600)
            .unwrap();
        assert!(other.is_empty());

        // TTL <= 0 视为关闭
        let disabled = cache.fresh_site_queries("site1", &["a".into()], 0).unwrap();
        assert!(disabled.is_empty());

        // 过期清理只删旧记录；刚写入的保留
        assert_eq!(cache.prune_site_query_cache(3600).unwrap(), 0);
        assert!(cache
            .fresh_site_queries("site1", &["a".into()], 3600)
            .unwrap()
            .contains("a"));
    }

    #[test]
    fn host_rate_limits_roundtrip() {
        let db = tmp_db("host_rate_limits");
        let cache = TorrentCache::open(&db).unwrap();
        cache.save_host_rate_limit("example.com", 4.0).unwrap();
        cache.save_host_rate_limit("other.example", 12.5).unwrap();
        let loaded = cache.load_host_rate_limits().unwrap();
        assert_eq!(loaded.get("example.com"), Some(&4.0));
        assert_eq!(loaded.get("other.example"), Some(&12.5));

        // 同一 host 只保留最新值
        cache.save_host_rate_limit("example.com", 9.0).unwrap();
        let loaded = cache.load_host_rate_limits().unwrap();
        assert_eq!(loaded.get("example.com"), Some(&9.0));
    }

    #[test]
    fn dead_torrent_upsert_and_clear() {
        let db = tmp_db("dead");
        let cache = TorrentCache::open(&db).unwrap();
        cache.record_dead("s", 1).unwrap();
        cache.record_dead("s", 1).unwrap(); // upsert 不重复
                                            // 刚写入的记录不满 15 天，不入 persistent 集合
        let persistent = cache.load_persistent_dead(15.0).unwrap();
        assert!(persistent.is_empty());
        cache.clear_dead_if_alive("s", 1).unwrap();
        let (cached, reseeded) = cache.get_stats().unwrap();
        assert_eq!((cached, reseeded), (0, 0));
    }

    #[test]
    fn reopen_keeps_data() {
        let db = tmp_db("reopen");
        {
            let cache = TorrentCache::open(&db).unwrap();
            cache
                .add_batch(&[("x".into(), "ix".into(), "fx".into())])
                .unwrap();
        }
        let cache = TorrentCache::open(&db).unwrap();
        let uncached = cache.filter_uncached(&["x".into()]).unwrap();
        assert!(uncached.is_empty());
    }

    #[test]
    fn run_history_roundtrip_and_limit() {
        let db = tmp_db("run_history");
        let cache = TorrentCache::open(&db).unwrap();
        for i in 0..3 {
            let id = cache
                .insert_run(&RunRecord {
                    id: 0,
                    started_at: format!("2026-12-04 09:0{i}:00"),
                    finished_at: format!("09:0{i}:30"),
                    trigger: if i == 2 { "manual" } else { "scheduled" }.into(),
                    mode: "copy".into(),
                    dry_run: i == 1,
                    total_torrents: 100 + i,
                    matched: 10 + i,
                    succeeded: 5 + i,
                    failed: i,
                    dead: 2,
                    duration_secs: 12.5 + i as f64,
                    error: None,
                })
                .unwrap();
            assert_eq!(id, i as i64 + 1);
        }
        // 重开连接验证落盘
        drop(cache);
        let cache = TorrentCache::open(&db).unwrap();
        let recent = cache.recent_runs(2).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].started_at, "2026-12-04 09:02:00");
        assert_eq!(recent[0].trigger, "manual");
        assert_eq!(recent[0].total_torrents, 102);
        assert_eq!(recent[1].started_at, "2026-12-04 09:01:00");
        assert!(recent[1].dry_run);
    }

    #[test]
    fn run_history_keeps_latest_200() {
        let db = tmp_db("run_history_limit");
        let cache = TorrentCache::open(&db).unwrap();
        for i in 0..205 {
            cache
                .insert_run(&RunRecord {
                    id: 0,
                    started_at: format!("2026-12-04 10:{i:02}:00"),
                    finished_at: "10:00:01".into(),
                    trigger: "scheduled".into(),
                    mode: "copy".into(),
                    dry_run: false,
                    total_torrents: i,
                    matched: 0,
                    succeeded: 0,
                    failed: 0,
                    dead: 0,
                    duration_secs: 1.0,
                    error: None,
                })
                .unwrap();
        }
        let rows = cache.recent_runs(500).unwrap();
        assert_eq!(rows.len(), 200);
        assert_eq!(rows[0].started_at, "2026-12-04 10:204:00");
        assert_eq!(rows[199].started_at, "2026-12-04 10:05:00");
    }
}
