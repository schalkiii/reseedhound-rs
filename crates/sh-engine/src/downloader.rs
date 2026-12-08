//! 下载器适配层：qBittorrent / Transmission REST API。
//!
//! 对齐 Python src/engine/downloader.py：
//! - qB：login → torrents/add（skip_checking=1 等价 skip_hash_check）→ torrents/info 状态确认
//! - TR：rpc-version 探测 → session-get → torrent-add（paused:true 等价）
//! - 状态语义：qB pausedUP / TR stoppedUP = 做种完成
//!
//! Python 依赖 qbittorrent-api / transmission_rpc 库；Rust 版手写 REST（这两个
//! 库本身也是 REST 封装，Python 版 client.py 同样包了一层）。

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::error::EngineError;

#[derive(Debug, Clone, PartialEq)]
pub enum DownloaderKind {
    Qbittorrent,
    Transmission,
}

impl DownloaderKind {
    pub fn from_type(s: &str) -> Result<Self, EngineError> {
        match s.to_lowercase().as_str() {
            "qbittorrent" | "qb" => Ok(DownloaderKind::Qbittorrent),
            "transmission" | "tr" => Ok(DownloaderKind::Transmission),
            other => Err(EngineError::UnsupportedDownloaderType(other.to_string())),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloaderConn {
    pub kind: DownloaderKind,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

pub struct DownloaderClient {
    conn: DownloaderConn,
    http: reqwest::Client,
    /// qB 会话 cookie（名, 值）：qB ≤4.x 为 `SID`，5.x 改名为 `QBT_SID_<端口>`。
    /// 用同步 Mutex 只保护短小的读写，不跨 await 持有；客户端本身可并发使用
    /// （对齐 Python 侧 20 路并发 add 的用法）。
    qb_session: std::sync::Mutex<Option<(String, String)>>,
}

/// `torrents/add` 结果分类。
///
/// qB 5.2+ 对「目标已存在」返回 409 Conflict（实测 qB 5.3.0），与真实失败
/// 混计会让重复辅种表现为「失败 N 且配额被消耗」。重复是良性终态，单独归类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddOutcome {
    /// 新增成功
    Success,
    /// 目标已在下载器（qB 409 / 幂等预检命中 / Transmission torrent-duplicate）
    Duplicate,
    /// 真实失败
    Failed,
}

/// 判定 `torrents/add` 是否被 qB 受理（对齐 Python `_is_add_success`）。
///
/// qB 的返回体随版本而变：WebAPI v2.14.0（qB 5.2）起是 JSON 计数
/// （success_count / failure_count / pending_count），旧版才是纯文本 "Ok."；
/// 一条都没加进去时服务端返回 409。只看 HTTP 2xx 会把 5.2+ 上的
/// 「200 + failure_count」当成成功——辅种被记成功、qB 里却没有，且下载配额已消耗。
fn is_qb_add_success(status: reqwest::StatusCode, body: &str) -> bool {
    if !status.is_success() {
        return false;
    }
    let trimmed = body.trim();
    if trimmed.is_empty() || trimmed == "Ok." {
        return true;
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let Some(obj) = v.as_object() {
            let count = |k: &str| obj.get(k).and_then(|n| n.as_u64()).unwrap_or(0);
            return count("success_count") + count("pending_count") > 0;
        }
        return false;
    }
    false
}

/// 从 Set-Cookie 头提取 qB 会话 cookie。
///
/// qB ≤4.x 用 `SID=<值>`，5.x 起改名为 `QBT_SID_<WebUI 端口>=<值>`；
/// 只认 `SID` 会让 5.x 登录成功（204）却被判成连接失败。
fn parse_qb_session<'a>(set_cookies: impl Iterator<Item = &'a str>) -> Option<(String, String)> {
    set_cookies
        .filter_map(|line| line.split(';').next())
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| *name == "SID" || name.starts_with("QBT_SID_"))
        .map(|(name, value)| (name.to_string(), value.to_string()))
}

/// qB `torrents/add` 的跳过校验与启停参数。
///
/// WebAPI 2.16（qB 5.3）把 `skip_checking` 改名为 `seedMode`，旧参数被**静默忽略**；
/// 两个都发才能同时兼容 4.x/5.x。启动语义同理：`paused` 已废弃为 `stopped`，
/// 且 qB 全局 `add_stopped_enabled=true` 时，只有显式传 false 才会真正开始做种。
fn qb_add_toggle_fields(
    skip_hash_check: bool,
    auto_start: bool,
) -> Vec<(&'static str, &'static str)> {
    let mut fields = Vec::with_capacity(4);
    if skip_hash_check {
        fields.push(("skip_checking", "true"));
        fields.push(("seedMode", "true"));
    }
    let paused = if auto_start { "false" } else { "true" };
    fields.push(("paused", paused));
    fields.push(("stopped", paused));
    fields
}

impl DownloaderClient {
    pub fn new(conn: DownloaderConn) -> Self {
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(4)
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("reqwest client");
        Self {
            conn,
            http,
            qb_session: std::sync::Mutex::new(None),
        }
    }

    pub fn conn_kind(&self) -> &DownloaderKind {
        &self.conn.kind
    }

    /// TR 轻量连通性探测（409 + session id 即可达）。
    pub async fn tr_ping(&self) -> bool {
        self.tr_session_id().await.is_ok()
    }

    /// qB 拉全量种子 info_hash（ torrents/info 全表）。
    ///
    /// 会话过期（服务端重启/超时）时先重登再重试一次——对齐 Python
    /// `get_all_info_hashes` 的 `_reconnect()` 语义；否则会拿到空集合，
    /// 导致本轮把已在下载器的种子全部重新 add 一遍。
    pub async fn qb_get_all_info_hashes(&self) -> Result<HashSet<String>, EngineError> {
        let url = format!("{}/api/v2/torrents/info", self.base_url());
        for attempt in 0..2 {
            if self.qb_auth().is_none() && self.qb_login().await.is_err() {
                return Err(EngineError::DownloaderConnect);
            }
            let mut req = self
                .http
                .get(&url)
                .timeout(std::time::Duration::from_secs(120));
            if let Some((name, value)) = self.qb_auth() {
                req = req.header(name, value);
            }
            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    let arr: Value = resp
                        .json()
                        .await
                        .map_err(|_| EngineError::DownloaderConnect)?;
                    let mut set = HashSet::new();
                    if let Some(items) = arr.as_array() {
                        for item in items {
                            if let Some(h) = item.get("hash").and_then(|v| v.as_str()) {
                                set.insert(h.to_lowercase());
                            }
                        }
                    }
                    return Ok(set);
                }
                Ok(resp) => {
                    tracing::warn!(
                        "获取 qB 种子列表失败: HTTP {}，重新登录后重试",
                        resp.status()
                    );
                    self.invalidate_qb_session();
                }
                Err(e) => {
                    tracing::warn!("获取 qB 种子列表失败: {e}，重新登录后重试");
                    self.invalidate_qb_session();
                }
            }
            if attempt == 1 || self.qb_login().await.is_err() {
                return Err(EngineError::DownloaderConnect);
            }
        }
        Err(EngineError::DownloaderConnect)
    }

    /// 以字节流添加种子（qB multipart / TR metainfo base64）。
    /// save_path：辅种种子落盘目录（源种子 save_path；None = 下载器默认目录）。
    pub async fn add_torrent_bytes(
        &self,
        torrent_bytes: &[u8],
        skip_hash_check: bool,
        auto_start: bool,
        tag: Option<&str>,
        save_path: Option<&str>,
    ) -> AddOutcome {
        match self.conn.kind {
            DownloaderKind::Qbittorrent => {
                // 不做前置 info 查询：阶段3 已用 qb_info_hashes 整表去重，
                // 这里直接 add；目标已存在时 qB 返回 409 → Duplicate。
                // （对齐 Python add_torrent：不为每颗种子多打一次 torrents/info）
                if self.qb_auth().is_none() && self.qb_login().await.is_err() {
                    return AddOutcome::Failed;
                }
                let url = format!("{}/api/v2/torrents/add", self.base_url());
                for attempt in 0..2 {
                    let mut form = reqwest::multipart::Form::new().part(
                        "torrents",
                        reqwest::multipart::Part::bytes(torrent_bytes.to_vec())
                            .file_name("reseed.torrent"),
                    );
                    for (key, value) in qb_add_toggle_fields(skip_hash_check, auto_start) {
                        form = form.text(key, value);
                    }
                    if let Some(tag) = tag {
                        if !tag.is_empty() {
                            form = form.text("tags", tag.to_string());
                        }
                    }
                    if let Some(path) = save_path {
                        if !path.is_empty() {
                            form = form.text("savepath", path.to_string());
                        }
                    }
                    let mut req = self.http.post(&url).multipart(form);
                    if let Some((name, value)) = self.qb_auth() {
                        req = req.header(name, value);
                    }
                    match req.send().await {
                        Ok(r) => {
                            let status = r.status();
                            // 409 Conflict = 目标已存在（qB 5.3.0 实测），归 Duplicate
                            if status == reqwest::StatusCode::CONFLICT {
                                return AddOutcome::Duplicate;
                            }
                            if matches!(
                                status,
                                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
                            ) && attempt == 0
                            {
                                // 会话过期：重登后重试一次（对齐 qbittorrent-api 行为）
                                self.invalidate_qb_session();
                                if self.qb_login().await.is_err() {
                                    return AddOutcome::Failed;
                                }
                                continue;
                            }
                            let body = r.text().await.unwrap_or_default();
                            if is_qb_add_success(status, &body) {
                                return AddOutcome::Success;
                            }
                            tracing::debug!(
                                "qB add 未受理: HTTP {status}, body={:.120}",
                                body.trim()
                            );
                            return AddOutcome::Failed;
                        }
                        Err(_) => return AddOutcome::Failed,
                    }
                }
                AddOutcome::Failed
            }
            DownloaderKind::Transmission => {
                use base64::Engine;
                let b64 = base64::engine::general_purpose::STANDARD.encode(torrent_bytes);
                let body = json!({
                    "method": "torrent-add",
                    "arguments": {
                        "metainfo": b64,
                        "paused": !auto_start,
                    }
                });
                let url = format!("{}/transmission/rpc", self.base_url());
                let Ok(session_id) = self.tr_session_id().await else {
                    return AddOutcome::Failed;
                };
                match self
                    .http
                    .post(&url)
                    .header("X-Transmission-Session-Id", &session_id)
                    .json(&body)
                    .send()
                    .await
                {
                    Ok(r) => match r.json::<Value>().await {
                        Ok(v) => match v.get("result").and_then(|r| r.as_str()) {
                            Some("success") => AddOutcome::Success,
                            Some("torrent-duplicate") => AddOutcome::Duplicate,
                            _ => AddOutcome::Failed,
                        },
                        Err(_) => AddOutcome::Failed,
                    },
                    Err(_) => AddOutcome::Failed,
                }
            }
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}:{}", self.conn.host, self.conn.port)
    }

    /// qB 登录（SID cookie）。
    pub async fn qb_login(&self) -> Result<(), EngineError> {
        let url = format!("{}/api/v2/auth/login", self.base_url());
        let params = [
            ("username", self.conn.username.as_str()),
            ("password", self.conn.password.as_str()),
        ];
        let resp = self
            .http
            .post(&url)
            .form(&params)
            .send()
            .await
            .map_err(|_| EngineError::DownloaderConnect)?;
        if !resp.status().is_success() {
            return Err(EngineError::DownloaderConnect);
        }
        // 会话 cookie 在 Set-Cookie：qB ≤4.x 是 `SID`，5.x 起是 `QBT_SID_<端口>`
        let session = parse_qb_session(
            resp.headers()
                .get_all(reqwest::header::SET_COOKIE)
                .iter()
                .filter_map(|v| v.to_str().ok()),
        );
        match session {
            Some(s) => {
                if let Ok(mut guard) = self.qb_session.lock() {
                    *guard = Some(s);
                }
                Ok(())
            }
            None => Err(EngineError::DownloaderConnect),
        }
    }

    fn invalidate_qb_session(&self) {
        if let Ok(mut guard) = self.qb_session.lock() {
            *guard = None;
        }
    }

    /// qB 鉴权头：`Cookie: <会话名>=<值>`（4.x / 5.x 通用写法）。
    fn qb_auth(&self) -> Option<(reqwest::header::HeaderName, reqwest::header::HeaderValue)> {
        let guard = self.qb_session.lock().ok()?;
        let (name, value) = guard.as_ref()?;
        let header = reqwest::header::HeaderValue::from_str(&format!("{name}={value}")).ok()?;
        Some((reqwest::header::COOKIE, header))
    }

    /// qB 查询种子保存路径与状态（源种子状态前置检查 + save_path 传递用）。
    /// 对齐 Python get_torrent_info：返回 (save_path, state)，种子不存在返回 None。
    pub async fn qb_torrent_info(&self, info_hash: &str) -> Option<(String, String)> {
        let url = format!("{}/api/v2/torrents/info", self.base_url());
        for attempt in 0..2 {
            if self.qb_auth().is_none() && self.qb_login().await.is_err() {
                return None;
            }
            let mut req = self.http.get(&url).query(&[("hashes", info_hash)]);
            if let Some((name, value)) = self.qb_auth() {
                req = req.header(name, value);
            }
            let resp = req.send().await.ok()?;
            if matches!(
                resp.status(),
                reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
            ) && attempt == 0
            {
                self.invalidate_qb_session();
                continue;
            }
            let arr: Value = resp.json().await.ok()?;
            let t = arr.as_array()?.first()?;
            let save_path = t
                .get("save_path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let state = t
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            return Some((save_path, state));
        }
        None
    }

    /// qB 中是否存在该 info_hash。
    /// 复用 `qb_torrent_info` 的单颗查询；查询失败按不存在处理，
    /// 由调用方在 add 后回查验证，避免把失败静默记成成功。
    pub async fn qb_torrent_exists(&self, info_hash: &str) -> bool {
        self.qb_torrent_info(info_hash).await.is_some()
    }

    /// qB 恢复（开始）种子：`torrents/resume`。对齐 Python `resume_torrent`。
    pub async fn qb_resume(&self, info_hash: &str) -> bool {
        if self.qb_auth().is_none() && self.qb_login().await.is_err() {
            return false;
        }
        let url = format!("{}/api/v2/torrents/resume", self.base_url());
        let mut req = self.http.post(&url).form(&[("hashes", info_hash)]);
        if let Some((name, value)) = self.qb_auth() {
            req = req.header(name, value);
        }
        match req.send().await {
            Ok(r) => r.status().is_success(),
            Err(_) => false,
        }
    }

    async fn tr_session_id(&self) -> Result<String, EngineError> {
        let url = format!("{}/transmission/rpc", self.base_url());
        let resp = self
            .http
            .post(&url)
            .body("{}")
            .send()
            .await
            .map_err(|_| EngineError::DownloaderConnect)?;
        if let Some(sid) = resp
            .headers()
            .get("X-Transmission-Session-Id")
            .and_then(|v| v.to_str().ok())
        {
            return Ok(sid.to_string());
        }
        Err(EngineError::DownloaderConnect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_from_type() {
        assert_eq!(
            DownloaderKind::from_type("qbittorrent").unwrap(),
            DownloaderKind::Qbittorrent
        );
        assert_eq!(
            DownloaderKind::from_type("QBitTorrent").unwrap(),
            DownloaderKind::Qbittorrent
        );
        assert_eq!(
            DownloaderKind::from_type("transmission").unwrap(),
            DownloaderKind::Transmission
        );
        assert!(DownloaderKind::from_type("aria2").is_err());
    }

    #[test]
    fn qb_add_success_matches_qb_response_variants() {
        use reqwest::StatusCode;
        // 旧版纯文本 "Ok." / 空响应体
        assert!(is_qb_add_success(StatusCode::OK, "Ok."));
        assert!(is_qb_add_success(StatusCode::OK, ""));
        // qB 5.2+ JSON 计数
        assert!(is_qb_add_success(
            StatusCode::OK,
            r#"{"success_count":1,"failure_count":0,"pending_count":0}"#
        ));
        assert!(is_qb_add_success(
            StatusCode::OK,
            r#"{"success_count":0,"failure_count":0,"pending_count":2}"#
        ));
        // 200 但一条都没加进去（Python 语义：失败）
        assert!(!is_qb_add_success(
            StatusCode::OK,
            r#"{"success_count":0,"failure_count":1,"pending_count":0}"#
        ));
        // 409 = 一条都没加进去
        assert!(!is_qb_add_success(StatusCode::CONFLICT, "Ok."));
        // 4xx 一律失败
        assert!(!is_qb_add_success(StatusCode::BAD_REQUEST, "Ok."));
    }

    #[test]
    fn qb_session_cookie_v4_and_v5() {
        // qB ≤4.x：SID=<值>
        let v4 = parse_qb_session(["SID=abc123; HttpOnly; path=/", "other=1"].into_iter());
        assert_eq!(v4, Some(("SID".to_string(), "abc123".to_string())));

        // qB 5.x：QBT_SID_<端口>=<值>（实测 qB 5.3.0 登录返回 204 + 该 cookie）
        let v5 = parse_qb_session(
            ["QBT_SID_9091=C9xAiq+7x4A; HttpOnly; expires=Tue, 17-Nov-2026 14:00:24 GMT; path=/"]
                .into_iter(),
        );
        assert_eq!(
            v5,
            Some(("QBT_SID_9091".to_string(), "C9xAiq+7x4A".to_string()))
        );

        // 无会话 cookie（登录失败）→ None
        assert_eq!(parse_qb_session(["foo=bar"].into_iter()), None);
    }

    #[test]
    fn qb_add_toggle_writes_legacy_and_new_fields() {
        // qB 5.3：seedMode / stopped 是新名，skip_checking / paused 是旧名，
        // 必须双写才能同时兼容 4.x 与 5.x（对齐 qbittorrent-api）。
        let fields = qb_add_toggle_fields(true, true);
        assert!(fields.contains(&("skip_checking", "true")));
        assert!(fields.contains(&("seedMode", "true")));
        assert!(fields.contains(&("paused", "false")));
        assert!(fields.contains(&("stopped", "false")));

        // 不跳过校验、不自动开始
        let fields = qb_add_toggle_fields(false, false);
        assert!(!fields.iter().any(|(k, _)| *k == "skip_checking"));
        assert!(!fields.iter().any(|(k, _)| *k == "seedMode"));
        assert!(fields.contains(&("paused", "true")));
        assert!(fields.contains(&("stopped", "true")));
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    type MockHandler =
        Arc<dyn Fn(usize, &str, &str) -> (u16, Vec<(String, String)>, Vec<u8>) + Send + Sync>;

    async fn spawn_mock(handler: MockHandler) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let seq = Arc::new(AtomicUsize::new(0));
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                let seq = seq.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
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
                    let mut lines = head.lines();
                    let request_line = lines.next().unwrap_or_default();
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let path = parts.next().unwrap_or_default().to_string();
                    let length = lines
                        .filter_map(|line| line.split_once(':'))
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    let mut body = buf[head_end + 4..].to_vec();
                    while body.len() < length {
                        let Ok(n) = stream.read(&mut chunk).await else {
                            return;
                        };
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&chunk[..n]);
                    }
                    let body = String::from_utf8_lossy(&body).into_owned();
                    let count = seq.fetch_add(1, Ordering::Relaxed) + 1;
                    let (status, headers, payload) = handler(count, &method, &path);
                    let reason = match status {
                        200 => "OK",
                        204 => "No Content",
                        401 => "Unauthorized",
                        403 => "Forbidden",
                        409 => "Conflict",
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
                    let _ = body;
                });
            }
        });
        port
    }

    fn qb_conn(port: u16) -> DownloaderConn {
        DownloaderConn {
            kind: DownloaderKind::Qbittorrent,
            host: "127.0.0.1".into(),
            port,
            username: "admin".into(),
            password: "pw".into(),
        }
    }

    fn tr_conn(port: u16) -> DownloaderConn {
        DownloaderConn {
            kind: DownloaderKind::Transmission,
            host: "127.0.0.1".into(),
            port,
            username: "admin".into(),
            password: "pw".into(),
        }
    }

    fn login_ok() -> (u16, Vec<(String, String)>, Vec<u8>) {
        (
            204,
            vec![(
                "Set-Cookie".into(),
                "QBT_SID_8080=abc123; HttpOnly; path=/".into(),
            )],
            Vec::new(),
        )
    }

    #[tokio::test]
    async fn qb_login_stores_cookie_and_rejects_bad_responses() {
        let port = spawn_mock(Arc::new(|_seq, _method, path| {
            if path.starts_with("/api/v2/auth/login") {
                login_ok()
            } else {
                (404, Vec::new(), Vec::new())
            }
        }))
        .await;
        let client = DownloaderClient::new(qb_conn(port));
        client.qb_login().await.unwrap();
        let (name, value) = client.qb_auth().unwrap();
        assert_eq!(name, reqwest::header::COOKIE);
        assert_eq!(value.to_str().unwrap(), "QBT_SID_8080=abc123");

        let port = spawn_mock(Arc::new(|_seq, _method, _path| {
            (403, Vec::new(), Vec::new())
        }))
        .await;
        assert!(DownloaderClient::new(qb_conn(port))
            .qb_login()
            .await
            .is_err());

        let port = spawn_mock(Arc::new(|_seq, _method, _path| {
            (204, Vec::new(), Vec::new())
        }))
        .await;
        assert!(DownloaderClient::new(qb_conn(port))
            .qb_login()
            .await
            .is_err());
    }

    #[tokio::test]
    async fn qb_get_all_hashes_relogs_after_401() {
        let port = spawn_mock(Arc::new(|seq, _method, path| {
            if path.starts_with("/api/v2/auth/login") {
                login_ok()
            } else if path.starts_with("/api/v2/torrents/info") && seq == 2 {
                (401, Vec::new(), Vec::new())
            } else if path.starts_with("/api/v2/torrents/info") {
                (
                    200,
                    Vec::new(),
                    br#"[{"hash":"ABCDEF"},{"hash":"abcdef"},{"nohash":1}]"#.to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        }))
        .await;
        let client = DownloaderClient::new(qb_conn(port));
        let hashes = client.qb_get_all_info_hashes().await.unwrap();
        assert_eq!(hashes.len(), 1);
        assert!(hashes.contains("abcdef"));
    }

    #[tokio::test]
    async fn qb_torrent_info_and_resume_paths() {
        let port = spawn_mock(Arc::new(|seq, method, path| {
            if path.starts_with("/api/v2/auth/login") {
                login_ok()
            } else if path.starts_with("/api/v2/torrents/info") && seq == 3 {
                (401, Vec::new(), Vec::new())
            } else if path.starts_with("/api/v2/torrents/info") {
                (
                    200,
                    Vec::new(),
                    br#"[{"save_path":"Z:/dl","state":"pausedUP"}]"#.to_vec(),
                )
            } else if path.starts_with("/api/v2/torrents/resume") && method == "POST" {
                (200, Vec::new(), Vec::new())
            } else {
                (404, Vec::new(), Vec::new())
            }
        }))
        .await;
        let client = DownloaderClient::new(qb_conn(port));
        let info = client.qb_torrent_info("abc").await.unwrap();
        assert_eq!(info.0, "Z:/dl");
        assert_eq!(info.1, "pausedUP");
        assert!(client.qb_torrent_exists("abc").await);
        assert!(client.qb_resume("abc").await);

        let empty_port = spawn_mock(Arc::new(|_seq, _method, path| {
            if path.starts_with("/api/v2/auth/login") {
                login_ok()
            } else {
                (200, Vec::new(), b"[]".to_vec())
            }
        }))
        .await;
        assert!(DownloaderClient::new(qb_conn(empty_port))
            .qb_torrent_info("abc")
            .await
            .is_none());
    }

    #[tokio::test]
    async fn qb_add_handles_retry_duplicate_and_failure_body() {
        let port = spawn_mock(Arc::new(|seq, method, path| {
            if path.starts_with("/api/v2/auth/login") {
                login_ok()
            } else if path.starts_with("/api/v2/torrents/add") && seq == 2 {
                (401, Vec::new(), Vec::new())
            } else if path.starts_with("/api/v2/torrents/add") {
                (
                    200,
                    Vec::new(),
                    br#"{"success_count":1,"failure_count":0,"pending_count":0}"#.to_vec(),
                )
            } else {
                let _ = method;
                (404, Vec::new(), Vec::new())
            }
        }))
        .await;
        let client = DownloaderClient::new(qb_conn(port));
        assert_eq!(
            client
                .add_torrent_bytes(b"torrent", true, true, Some("tag"), Some("Z:/dl"))
                .await,
            AddOutcome::Success
        );

        let port = spawn_mock(Arc::new(|_seq, _method, path| {
            if path.starts_with("/api/v2/auth/login") {
                login_ok()
            } else if path.starts_with("/api/v2/torrents/add") {
                (409, Vec::new(), Vec::new())
            } else {
                (404, Vec::new(), Vec::new())
            }
        }))
        .await;
        assert_eq!(
            DownloaderClient::new(qb_conn(port))
                .add_torrent_bytes(b"torrent", false, false, None, None)
                .await,
            AddOutcome::Duplicate
        );

        let port = spawn_mock(Arc::new(|_seq, _method, path| {
            if path.starts_with("/api/v2/auth/login") {
                login_ok()
            } else if path.starts_with("/api/v2/torrents/add") {
                (
                    200,
                    Vec::new(),
                    br#"{"success_count":0,"failure_count":1,"pending_count":0}"#.to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        }))
        .await;
        assert_eq!(
            DownloaderClient::new(qb_conn(port))
                .add_torrent_bytes(b"torrent", true, false, Some(""), Some(""))
                .await,
            AddOutcome::Failed
        );
    }

    #[tokio::test]
    async fn transmission_session_ping_and_add_outcomes() {
        let result_json = |result: &'static str| {
            format!(r#"{{"result":"{result}","arguments":{{}}}}"#).into_bytes()
        };
        let port = spawn_mock(Arc::new(move |seq, _method, path| {
            if !path.starts_with("/transmission/rpc") {
                return (404, Vec::new(), Vec::new());
            }
            if seq <= 2 {
                (
                    409,
                    vec![("X-Transmission-Session-Id".into(), "sid123".into())],
                    Vec::new(),
                )
            } else {
                (200, Vec::new(), result_json("success"))
            }
        }))
        .await;
        let client = DownloaderClient::new(tr_conn(port));
        assert!(client.tr_ping().await);
        assert_eq!(
            client
                .add_torrent_bytes(b"torrent", true, true, None, None)
                .await,
            AddOutcome::Success
        );

        let port = spawn_mock(Arc::new(move |seq, _method, _path| {
            if seq <= 1 {
                (
                    409,
                    vec![("X-Transmission-Session-Id".into(), "sid".into())],
                    Vec::new(),
                )
            } else {
                (200, Vec::new(), result_json("torrent-duplicate"))
            }
        }))
        .await;
        assert_eq!(
            DownloaderClient::new(tr_conn(port))
                .add_torrent_bytes(b"torrent", true, true, None, None)
                .await,
            AddOutcome::Duplicate
        );

        let port = spawn_mock(Arc::new(|_seq, _method, _path| {
            (500, Vec::new(), Vec::new())
        }))
        .await;
        assert!(!DownloaderClient::new(tr_conn(port)).tr_ping().await);
        assert_eq!(
            DownloaderClient::new(tr_conn(port))
                .add_torrent_bytes(b"torrent", true, true, None, None)
                .await,
            AddOutcome::Failed
        );
    }
}
