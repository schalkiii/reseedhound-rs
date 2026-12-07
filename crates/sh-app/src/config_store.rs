//! 配置读写中心：GUI 侧编辑 config.yaml / sites.yaml 的唯一通道。
//!
//! 写回策略（对齐 savept.rs 的行级写回哲学）：
//! - **已存在的键**：就地改值，保留注释与顺序
//! - **缺失的键**：在所属块内补行（缩进从块内已有字段推断）
//! - **新站点**：追加到文件末尾（缩进从最后条目推断）
//! - 每次写回后用 `serde_yaml::from_str` 验证产物有效，无效则拒写并返回错误
//!
//! 与调度器的协作：调度器每轮 `run_cycle` 都从磁盘重建引擎（CookieCloud
//! 同步路径），因此 GUI 保存后**下一轮自动生效**，无需重启进程。

use std::path::{Path, PathBuf};

use sh_core::config::{defaults, ConfigFile};

// ---------- 标量编解码（读写必须对称） ----------

/// YAML 标量 → 表单字符串。
///
/// YAML 会把 `port: 8090` 解析成整数、`tag: true` 解析成布尔；只认 `as_str()`
/// 会让 GUI 显示为空，并在下一次保存时把该字段写成空值（实测会把 qB 端口清空）。
fn scalar_text(value: &serde_yaml::Value) -> Option<String> {
    match value {
        serde_yaml::Value::String(text) => Some(text.clone()),
        serde_yaml::Value::Number(number) => Some(number.to_string()),
        serde_yaml::Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// 表单字符串 → YAML 标量字面量（字符串字段专用）。
///
/// 需要引号时必须显式加：否则 `password: 1357924` 会被读回成整数，
/// `Config::load` 直接报 `invalid type: integer ..., expected a string`。
fn yaml_scalar(text: &str) -> String {
    if text.is_empty() {
        return "\"\"".to_string();
    }
    if plain_safe(text) {
        text.to_string()
    } else {
        format!("\"{}\"", escape_double_quoted(text))
    }
}

/// 能否不加引号直接作为 YAML 纯量（plain scalar）。
fn plain_safe(text: &str) -> bool {
    let Some(first) = text.chars().next() else {
        return false;
    };
    // 首字符是 YAML 指示符时纯量有歧义（`-` 列表、`#` 注释、`*` 别名…）
    if "-?:,[]{}#&*!|>'\"%@`".contains(first) || first.is_whitespace() {
        return false;
    }
    if text.chars().last().is_some_and(|c| c.is_whitespace()) || text.ends_with(':') {
        return false;
    }
    // 控制字符、反斜杠（Windows 路径）、`: ` 与 ` #` 一律走双引号，避免歧义
    if text.chars().any(|c| c.is_control() || c == '\\') {
        return false;
    }
    if text.contains(": ") || text.contains(" #") {
        return false;
    }
    !parses_as_non_string(text)
}

/// 会被 YAML 解析成数字 / 布尔 / null 的字面量。
fn parses_as_non_string(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    matches!(
        lowered.as_str(),
        "true"
            | "false"
            | "yes"
            | "no"
            | "on"
            | "off"
            | "null"
            | "~"
            | ".inf"
            | "-.inf"
            | "+.inf"
            | ".nan"
    ) || text.parse::<i64>().is_ok()
        || text.parse::<u64>().is_ok()
        || text.parse::<f64>().is_ok()
}

fn escape_double_quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if ch.is_control() => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out
}

/// 就地更新或补建 `key: value` 行（顶层标量键）。
#[cfg(test)]
fn upsert_top_key(content: &str, key: &str, value: &str) -> String {
    let mut out = String::with_capacity(content.len() + 64);
    let mut found = false;
    for line in content.lines() {
        if !found {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix(&format!("{key}:")) {
                // 键行：冒号后可以是值或空（块级键则跳过）
                if rest.is_empty() || rest.starts_with(' ') {
                    out.push_str(&format!("{key}: {value}\n"));
                    found = true;
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if found {
        out
    } else {
        format!("{content}\n{key}: {value}\n")
    }
}

/// 顶层块（如 `downloader:`）内就地更新或补建字段行。
///
/// `field` 形如 `host` / `port`；`section` 形如 `downloader`。
/// 策略：定位 `section:` 行后，在块内（下一个缩进更小或同级的顶层键前）
/// 找**一级字段**行就地改；找不到则补到块内最后一条一级字段之后。
/// 只认一级缩进，避免把 `downloader.source.port` 当成 `downloader.port` 覆盖。
fn upsert_section_field(content: &str, section: &str, field: &str, value: &str) -> String {
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    let section_prefix = format!("{section}:");
    let field_prefix = format!("{field}:");

    // 1. 找 section 行
    let Some(sec_idx) = lines.iter().position(|l| {
        l.trim_start() == section_prefix || l.trim_start().starts_with(&format!("{section}: "))
    }) else {
        // 无此 section：追加整块
        lines.push(String::new());
        lines.push(format!("{section}:"));
        lines.push(format!("  {field}: {value}"));
        return lines.join("\n") + "\n";
    };
    // 行内空值形式（`downloader: {}` / `downloader: null`）先展开成块，否则补行会非法
    let inline = lines[sec_idx].trim_start()[section_prefix.len()..].trim_start();
    if inline.starts_with('{') || inline == "null" || inline == "~" {
        lines[sec_idx] = format!("{section}:");
    }

    // 2. 块边界 = 下一个缩进 0 的非空非注释行
    let mut block_end = lines.len();
    for (i, line) in lines.iter().enumerate().skip(sec_idx + 1) {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.len() == trimmed.len() {
            block_end = i;
            break;
        }
    }

    // 3. 一级字段缩进 = 块内首个子行的缩进（无子行时 2）
    let field_indent = lines[sec_idx + 1..block_end]
        .iter()
        .find(|l| {
            let t = l.trim_start();
            !t.is_empty() && !t.starts_with('#')
        })
        .map(|l| l.len() - l.trim_start().len())
        .unwrap_or(2);

    // 4. 块内找一级 field 行（就地改），同时记住最后一条一级字段行（补行位置）
    let mut last_direct_field = sec_idx;
    for i in sec_idx + 1..block_end {
        let trimmed = lines[i].trim_start().to_string();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = lines[i].len() - trimmed.len();
        if indent != field_indent {
            continue;
        }
        last_direct_field = i;
        if let Some(rest) = trimmed.strip_prefix(&field_prefix) {
            if rest.is_empty() || rest.starts_with(' ') {
                lines[i] = format!("{}{field}: {value}", " ".repeat(field_indent));
                return lines.join("\n") + "\n";
            }
        }
    }
    // 5. 补行：插到块内最后一条一级字段之后（保持块紧凑）
    lines.insert(
        last_direct_field + 1,
        format!("{}{field}: {value}", " ".repeat(field_indent)),
    );
    lines.join("\n") + "\n"
}

/// 站点条目字段就地更新：定位 `- name: <name>` 条目，在其字段区就地改值。
///
/// 若字段不存在则补行（缩进从该条目已有字段行推断）。
fn upsert_site_field(content: &str, name: &str, field: &str, value: &str) -> String {
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    let field_prefix = format!("{field}:");

    let mut entry_start: Option<usize> = None;
    let mut i = 0;
    while i < lines.len() {
        let line = &lines[i];
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("- name:") {
            let entry_name = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if entry_name == name {
                entry_start = Some(i);
                break;
            }
        }
        i += 1;
    }
    let Some(start) = entry_start else {
        return content.to_string(); // 未找到条目：不动（调用方保证先有条目）
    };

    // 条目边界：下一个 "- name:" 或文件尾
    let mut end = lines.len();
    for (j, line) in lines.iter().enumerate().skip(start + 1) {
        if line.trim_start().starts_with("- name:") {
            end = j;
            break;
        }
    }

    // 块内找 field 行；字段缩进以该条目首个子行实际缩进为准
    // （sites.yaml 既可能是 `- name:` 顶格，也可能缩进 2，混用会导致补行非法）
    let entry_indent = lines[start].len() - lines[start].trim_start().len();
    let mut first_field_indent: Option<usize> = None;
    for (j, line) in lines.iter().enumerate().take(end).skip(start + 1) {
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed.len();
        if indent > entry_indent && first_field_indent.is_none() {
            first_field_indent = Some(indent);
        }
        if trimmed.starts_with(&field_prefix) {
            let rest = &trimmed[field_prefix.len()..];
            if rest.is_empty() || rest.starts_with(' ') {
                let indent_str = " ".repeat(indent);
                lines[j] = format!("{indent_str}{field}: {value}");
                return lines.join("\n") + "\n";
            }
        }
    }
    // 补行：插到条目最后一条字段行之后
    let field_indent = first_field_indent.unwrap_or(entry_indent + 2);
    lines.insert(end, format!("{}{field}: {value}", " ".repeat(field_indent)));
    lines.join("\n") + "\n"
}

/// 删除指定站点的某个字段行（GUI 清空 api_url 时用；字段不存在则原样返回）。
fn remove_site_field(content: &str, name: &str, field: &str) -> String {
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    let field_prefix = format!("{field}:");
    let Some(start) = lines.iter().position(|line| {
        line.trim_start()
            .strip_prefix("- name:")
            .map(|rest| rest.trim().trim_matches('"').trim_matches('\'').trim() == name)
            .unwrap_or(false)
    }) else {
        return content.to_string();
    };
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| line.trim_start().starts_with("- name:"))
        .map(|(i, _)| i)
        .unwrap_or(lines.len());
    if let Some(i) = (start + 1..end).find(|&i| lines[i].trim_start().starts_with(&field_prefix)) {
        lines.remove(i);
    }
    lines.join("\n") + "\n"
}

/// 追加新站点到 `sites:` 块末尾（没有 `sites:` 时创建该段）。
///
/// 站点列表既可能是 Python 版导出的顶格 `- name:`，也可能是缩进 2 的模板格式；
/// 新条目必须沿用同级缩进，否则会插进上一个站点块，形成非法 YAML。
fn append_site(content: &str, name: &str, url: &str, passkey: &str, enabled: bool) -> String {
    let suffix = if enabled { "true" } else { "false" };
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();

    let section_idx = lines.iter().position(|line| {
        let trimmed = line.trim_start();
        line.len() == trimmed.len() && (trimmed == "sites:" || trimmed.starts_with("sites: "))
    });

    let (entry_indent, insert_at) = if let Some(sec) = section_idx {
        // `sites: []` / `sites: null` 先展开成块，否则后面追加密钥会变成非法 YAML。
        let inline = lines[sec].trim_start()["sites:".len()..].trim().to_string();
        if inline == "[]" || inline == "null" || inline == "~" || inline.starts_with('{') {
            lines[sec] = "sites:".to_string();
        }

        // 块边界：下一个顶格且不是序列项的行（顶格 `- name:` 仍属于 sites 块）。
        let block_end = lines
            .iter()
            .enumerate()
            .skip(sec + 1)
            .find(|(_, line)| {
                let trimmed = line.trim_start();
                !trimmed.is_empty()
                    && !trimmed.starts_with('#')
                    && line.len() == trimmed.len()
                    && !trimmed.starts_with('-')
            })
            .map(|(i, _)| i)
            .unwrap_or(lines.len());

        let entry_indent = lines[sec + 1..block_end]
            .iter()
            .find_map(|line| {
                let trimmed = line.trim_start();
                trimmed
                    .strip_prefix("- name:")
                    .map(|_| line.len() - trimmed.len())
            })
            .unwrap_or(0);
        let insert_at = (sec + 1..block_end)
            .rev()
            .find(|&i| !lines[i].trim().is_empty())
            .map(|i| i + 1)
            .unwrap_or(sec + 1);
        (entry_indent, insert_at)
    } else {
        // 没有 sites 段：先补段再追加，不能把序列项直接挂到别的映射末尾。
        if !lines.is_empty() && !lines.last().is_some_and(|line| line.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push("sites:".to_string());
        (0, lines.len())
    };

    let field_indent = " ".repeat(entry_indent + 2);
    let entry = format!(
        "{}- name: {}\n{field_indent}url: {}\n{field_indent}passkey: {}\n{field_indent}enabled: {suffix}",
        " ".repeat(entry_indent),
        yaml_scalar(name),
        yaml_scalar(url),
        yaml_scalar(passkey)
    );
    let entry_lines: Vec<String> = entry.lines().map(|line| line.to_string()).collect();
    lines.splice(insert_at..insert_at, entry_lines);
    lines.join("\n") + "\n"
}

/// 从 sites.yaml 移除未保留的站点条目（整条 `- name: …` 块，含注释行随块删除）。
/// `kept` 是要保留的站点名集合。
fn remove_site_entries(content: &str, kept: &std::collections::HashSet<&str>) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut skipping = false;
    for line in content.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("- name:") {
            let name = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !kept.contains(name) {
                skipping = true;
                continue;
            }
            skipping = false;
            out.push(line.to_string());
            continue;
        }
        if skipping {
            // 条目内：缩进 > 0 的行、紧邻的空行都跳过；回到顶层（缩进 0）即停
            if line.trim().is_empty() || line.starts_with(' ') || line.starts_with('\t') {
                continue;
            }
            skipping = false;
        }
        out.push(line.to_string());
    }
    // 去掉尾部多余空行
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    out.join("\n") + "\n"
}

/// 确保两级嵌套块 `parent:` → `  child:` 存在（存在则原样返回）。
fn ensure_nested_section(content: &str, parent: &str, child: &str) -> String {
    // 已有 parent 块？
    let has_parent = content.lines().any(|l| {
        let t = l.trim_start();
        t == format!("{parent}:") || t.starts_with(&format!("{parent}: "))
    });
    if !has_parent {
        let mut out = content.trim_end().to_string();
        out.push_str(&format!("\n\n{parent}:\n  {child}:\n"));
        return out;
    }
    // parent 块内已有 child？
    let parent_prefix = format!("{parent}:");
    let mut in_parent = false;
    for line in content.lines() {
        let t = line.trim_start();
        let indent = line.len() - t.len();
        if indent == 0 {
            in_parent = t == parent_prefix || t.starts_with(&format!("{parent}: "));
            continue;
        }
        if in_parent && (t == format!("{child}:") || t.starts_with(&format!("{child}: "))) {
            return content.to_string();
        }
    }
    // 有 parent 无 child：在 parent 行后插入 child 行
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    if let Some(idx) = lines.iter().position(|l| {
        l.trim_start() == parent_prefix || l.trim_start().starts_with(&format!("{parent}: "))
    }) {
        lines.insert(idx + 1, format!("  {child}:"));
    }
    lines.join("\n") + "\n"
}

/// 嵌套块内字段就地更新（`parent:` → `  child:` → `    field: value`）。
fn upsert_nested_field(
    content: &str,
    parent: &str,
    child: &str,
    field: &str,
    value: &str,
) -> String {
    let mut lines: Vec<String> = content.lines().map(|l| l.to_string()).collect();
    let parent_prefix = format!("{parent}:");
    let child_prefix = format!("{child}:");
    let field_prefix = format!("{field}:");

    // 1. 定位 parent（缩进 0）
    let Some(p_idx) = lines.iter().position(|l| {
        let t = l.trim_start();
        t == parent_prefix || t.starts_with(&format!("{parent}: "))
    }) else {
        return content.to_string();
    };
    // 2. 定位 child（parent 块内，缩进 > 0 且 < 下一顶层键）
    let mut c_idx = None;
    let mut insert_after = lines.len();
    for (i, line) in lines.iter().enumerate().skip(p_idx + 1) {
        let t = line.trim_start();
        let indent = line.len() - t.len();
        if indent == 0 && !t.is_empty() && !t.starts_with('#') {
            insert_after = i;
            break;
        }
        if indent > 0 && (t == child_prefix || t.starts_with(&format!("{child}: "))) {
            c_idx = Some(i);
            break;
        }
    }
    let Some(c_start) = c_idx else {
        return content.to_string(); // ensure_nested_section 应已建好
    };
    // 3. child 块内找 field（缩进 > child 的缩进）
    let child_indent = lines[c_start].len() - lines[c_start].trim_start().len();
    let mut end = insert_after;
    for (i, line) in lines.iter().enumerate().skip(c_start + 1) {
        let t = line.trim_start();
        let indent = line.len() - t.len();
        if !t.is_empty() && !t.starts_with('#') && indent <= child_indent {
            end = i;
            break;
        }
    }
    for (_i, line) in lines.iter_mut().enumerate().take(end).skip(c_start + 1) {
        let t = line.trim_start();
        let indent = line.len() - t.len();
        if indent > child_indent && t.starts_with(&field_prefix) {
            let rest = &t[field_prefix.len()..];
            if rest.is_empty() || rest.starts_with(' ') {
                *line = format!("{}{field}: {value}", " ".repeat(child_indent + 2));
                return lines.join("\n") + "\n";
            }
        }
    }
    // 4. 补行到 child 块内最后
    let mut last = c_start;
    for (i, line) in lines.iter().enumerate().take(end).skip(c_start + 1) {
        if !line.trim().is_empty() && !line.trim_start().starts_with('#') {
            last = i;
        }
    }
    lines.insert(
        last + 1,
        format!("{}{field}: {value}", " ".repeat(child_indent + 2)),
    );
    lines.join("\n") + "\n"
}

/// YAML 产物有效性验证：解析失败则拒写。
fn ensure_valid_yaml(content: &str) -> anyhow::Result<()> {
    let value: serde_yaml::Value =
        serde_yaml::from_str(content).map_err(|e| anyhow::anyhow!("写回的 YAML 无效: {e}"))?;
    if value.is_null() && !content.trim().is_empty() {
        anyhow::bail!("写回的 YAML 为空");
    }
    Ok(())
}

/// config.yaml 产物验证：语法 + 类型都要过。
///
/// 类型不合法意味着引擎下次启动必然失败（`invalid type: ..., expected a string`），
/// 因此宁可拒写并回报字段，也不要把坏配置落到磁盘。
fn ensure_valid_config(content: &str) -> anyhow::Result<()> {
    ensure_valid_yaml(content)?;
    serde_yaml::from_str::<sh_core::config::ConfigFile>(content)
        .map_err(|e| anyhow::anyhow!("写回的 config.yaml 字段类型不合法（引擎会加载失败）: {e}"))?;
    Ok(())
}

/// sites.yaml 产物验证：语法 + 类型。
fn ensure_valid_sites(content: &str) -> anyhow::Result<()> {
    ensure_valid_yaml(content)?;
    serde_yaml::from_str::<sh_core::config::SitesFile>(content)
        .map_err(|e| anyhow::anyhow!("写回的 sites.yaml 字段类型不合法: {e}"))?;
    Ok(())
}

/// GUI 编辑会话：读取时解析为表单模型，保存时逐字段写回。
#[derive(Clone)]
pub struct ConfigStore {
    config_path: PathBuf,
    sites_path: PathBuf,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DownloaderForm {
    pub dl_type: String,
    pub host: String,
    pub port: String,
    pub username: String,
    pub password: String,
    pub torrent_dir: String,
    /// 行为开关（缺省 true / true / SeedHound，空串表示不改）
    pub tag: String,
    pub skip_hash_check: Option<bool>,
    pub auto_start: Option<bool>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct FeishuForm {
    pub webhook_url: String,
    pub secret: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CookieCloudForm {
    pub enabled: bool,
    pub url: String,
    pub uuid: String,
    pub password: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct JackettForm {
    pub enabled: bool,
    pub url: String,
    pub api_key: String,
    pub concurrency: String,
    pub timeout: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SiteForm {
    pub name: String,
    pub url: String,
    pub passkey: String,
    /// HDArea 等 API 站点使用 api_key；普通站点留空。
    pub api_key: String,
    pub api_url: String,
    pub enabled: bool,
}

impl ConfigStore {
    pub fn new(config_path: &Path, sites_path: &Path) -> Self {
        Self {
            config_path: config_path.to_path_buf(),
            sites_path: sites_path.to_path_buf(),
        }
    }

    /// 读取当前配置文件原文（YAML 文本）。
    pub fn read_config_text(&self) -> anyhow::Result<String> {
        Ok(std::fs::read_to_string(&self.config_path)?)
    }

    pub fn read_sites_text(&self) -> anyhow::Result<String> {
        Ok(std::fs::read_to_string(&self.sites_path)?)
    }

    /// 从模板初始化配置（首启引导用）。
    pub fn init_from_example(&self) -> anyhow::Result<()> {
        let cfg_template = std::include_str!("../assets/config.example.yaml");
        let sites_template = std::include_str!("../assets/sites.example.yaml");
        if !self.config_path.exists() {
            std::fs::write(&self.config_path, cfg_template)?;
        }
        if !self.sites_path.exists() {
            std::fs::write(&self.sites_path, sites_template)?;
        }
        Ok(())
    }

    /// 保存下载器表单 → config.yaml（行级写回，保留注释）。
    pub fn save_downloader(&self, form: &DownloaderForm) -> anyhow::Result<()> {
        let content = self.read_config_text()?;
        // 类型缺省 = qbittorrent（对齐 Config::downloader_conn 的缺省语义）
        let dl_type = match form.dl_type.trim() {
            "" => defaults::DL_TYPE,
            other => other,
        };
        // 端口是数字字段：空 = 落默认端口（引擎同样按 8080 兜底），非法值拒写
        let port = match form.port.trim() {
            "" => defaults::DL_PORT.to_string(),
            text => text
                .parse::<u16>()
                .map_err(|_| anyhow::anyhow!("端口必须是 0-65535 的数字（当前: {text}）"))?
                .to_string(),
        };
        let mut next = content.clone();
        next = upsert_section_field(&next, "downloader", "type", &yaml_scalar(dl_type));
        next = upsert_section_field(&next, "downloader", "host", &yaml_scalar(form.host.trim()));
        next = upsert_section_field(&next, "downloader", "port", &port);
        next = upsert_section_field(
            &next,
            "downloader",
            "username",
            &yaml_scalar(form.username.trim()),
        );
        next = upsert_section_field(
            &next,
            "downloader",
            "password",
            &yaml_scalar(&form.password),
        );
        next = upsert_section_field(
            &next,
            "downloader",
            "torrent_dir",
            &yaml_scalar(form.torrent_dir.trim()),
        );
        if !form.tag.trim().is_empty() {
            next = upsert_section_field(&next, "downloader", "tag", &yaml_scalar(form.tag.trim()));
        }
        if let Some(skip) = form.skip_hash_check {
            let v = if skip { "true" } else { "false" };
            next = upsert_section_field(&next, "downloader", "skip_hash_check", v);
        }
        if let Some(auto) = form.auto_start {
            let v = if auto { "true" } else { "false" };
            next = upsert_section_field(&next, "downloader", "auto_start", v);
        }
        ensure_valid_config(&next)?;
        std::fs::write(&self.config_path, next)?;
        Ok(())
    }

    /// 保存站点表单集合 → sites.yaml（逐字段行级写回）。
    /// GUI 列表中已被删除的站点（yaml 有而表单无）一并从 yaml 移除。
    pub fn save_sites(&self, sites: &[SiteForm]) -> anyhow::Result<()> {
        let content = self.read_sites_text()?;
        let mut next = content.clone();
        for site in sites {
            if site.name.is_empty() {
                continue;
            }
            // 检查是否已有此条目（按 name 定位）
            let exists = next.lines().any(|l| {
                l.trim_start()
                    .strip_prefix("- name:")
                    .map(|r| r.trim().trim_matches('"').trim_matches('\'').trim() == site.name)
                    .unwrap_or(false)
            });
            if !exists {
                next = append_site(&next, &site.name, &site.url, &site.passkey, site.enabled);
            }
            next = upsert_site_field(&next, &site.name, "url", &yaml_scalar(&site.url));
            next = upsert_site_field(&next, &site.name, "passkey", &yaml_scalar(&site.passkey));
            if !site.api_key.is_empty() {
                next = upsert_site_field(&next, &site.name, "api_key", &yaml_scalar(&site.api_key));
            } else {
                // 普通站点没有 api_key；清空输入框时也删掉旧字段，避免残留凭据。
                next = remove_site_field(&next, &site.name, "api_key");
            }
            let flag = if site.enabled { "true" } else { "false" };
            next = upsert_site_field(&next, &site.name, "enabled", flag);
            if !site.api_url.is_empty() {
                next = upsert_site_field(&next, &site.name, "api_url", &yaml_scalar(&site.api_url));
            } else {
                // 清空输入框 = 删除该字段，否则空字符串会被当成 api_url 使用
                next = remove_site_field(&next, &site.name, "api_url");
            }
        }
        // 移除 GUI 列表中已删除的条目
        let kept: std::collections::HashSet<&str> = sites
            .iter()
            .filter(|s| !s.name.is_empty())
            .map(|s| s.name.as_str())
            .collect();
        next = remove_site_entries(&next, &kept);
        ensure_valid_sites(&next)?;
        std::fs::write(&self.sites_path, next)?;
        Ok(())
    }

    /// 读取当前调度设置，供托盘暂停/恢复时保留间隔与启动行为。
    pub fn scheduler_settings(&self) -> anyhow::Result<(bool, f64, bool)> {
        let content = self.read_config_text()?;
        let parsed: ConfigFile = serde_yaml::from_str(&content)?;
        let scheduler = parsed.scheduler.unwrap_or_default();
        Ok((
            scheduler.enabled.unwrap_or(defaults::SCHEDULER_ENABLED),
            scheduler
                .interval_minutes
                .unwrap_or(defaults::SCHEDULER_INTERVAL_MINUTES),
            scheduler
                .run_on_start
                .unwrap_or(defaults::SCHEDULER_RUN_ON_START),
        ))
    }

    /// 只切换调度开关，保留间隔与启动行为。
    pub fn set_scheduler_enabled(&self, enabled: bool) -> anyhow::Result<()> {
        let (_, interval, run_on_start) = self.scheduler_settings()?;
        self.save_scheduler(enabled, interval, run_on_start)
    }

    /// 保存调度设置 → config.yaml。
    pub fn save_scheduler(
        &self,
        enabled: bool,
        interval_minutes: f64,
        run_on_start: bool,
    ) -> anyhow::Result<()> {
        if !interval_minutes.is_finite() || interval_minutes <= 0.0 {
            anyhow::bail!("调度间隔必须是正数分钟（当前: {interval_minutes}）");
        }
        let content = self.read_config_text()?;
        let mut next = upsert_section_field(
            &content,
            "scheduler",
            "enabled",
            if enabled { "true" } else { "false" },
        );
        next = upsert_section_field(
            &next,
            "scheduler",
            "interval_minutes",
            &interval_minutes.to_string(),
        );
        next = upsert_section_field(
            &next,
            "scheduler",
            "run_on_start",
            if run_on_start { "true" } else { "false" },
        );
        ensure_valid_config(&next)?;
        std::fs::write(&self.config_path, next)?;
        Ok(())
    }

    /// 保存全局参数 → config.yaml。
    pub fn save_global(
        &self,
        concurrency: usize,
        batch_size: usize,
        mode: &str,
    ) -> anyhow::Result<()> {
        if concurrency == 0 || batch_size == 0 {
            anyhow::bail!("并发数与批量大小必须大于 0（当前: {concurrency} / {batch_size}）");
        }
        let mode = mode.trim();
        if !matches!(mode, "pieces_hash" | "jackett" | "both") {
            anyhow::bail!("辅种模式仅支持 pieces_hash / jackett / both（当前: {mode}）");
        }
        let content = self.read_config_text()?;
        let mut next =
            upsert_section_field(&content, "global", "concurrency", &concurrency.to_string());
        next = upsert_section_field(&next, "global", "batch_size", &batch_size.to_string());
        next = upsert_section_field(&next, "global", "mode", &yaml_scalar(mode));
        ensure_valid_config(&next)?;
        std::fs::write(&self.config_path, next)?;
        Ok(())
    }

    /// 保存飞书通知 → config.yaml（notify.feishu 块）。
    pub fn save_feishu(&self, form: &FeishuForm) -> anyhow::Result<()> {
        // notify.feishu 是嵌套块：先确保 notify: 与 feishu: 存在，再写子字段。
        // 简化路径：用 upsert_section_field 处理不了两级嵌套，这里做定向嵌套写。
        let content = self.read_config_text()?;
        let mut next = ensure_nested_section(&content, "notify", "feishu");
        let field = |next: String, k: &str, v: &str| -> String {
            upsert_nested_field(&next, "notify", "feishu", k, v)
        };
        next = field(next, "webhook_url", &yaml_scalar(&form.webhook_url));
        next = field(next, "secret", &yaml_scalar(&form.secret));
        ensure_valid_config(&next)?;
        std::fs::write(&self.config_path, next)?;
        Ok(())
    }

    /// 保存 CookieCloud → config.yaml。
    pub fn save_cookiecloud(&self, form: &CookieCloudForm) -> anyhow::Result<()> {
        let content = self.read_config_text()?;
        let mut next = content.clone();
        let flag = if form.enabled { "true" } else { "false" };
        next = upsert_section_field(&next, "cookiecloud", "enabled", flag);
        next = upsert_section_field(&next, "cookiecloud", "url", &yaml_scalar(&form.url));
        next = upsert_section_field(&next, "cookiecloud", "uuid", &yaml_scalar(&form.uuid));
        next = upsert_section_field(
            &next,
            "cookiecloud",
            "password",
            &yaml_scalar(&form.password),
        );
        ensure_valid_config(&next)?;
        std::fs::write(&self.config_path, next)?;
        Ok(())
    }

    /// 保存 Jackett → config.yaml。
    pub fn save_jackett(&self, form: &JackettForm) -> anyhow::Result<()> {
        let content = self.read_config_text()?;
        let mut next = content.clone();
        let flag = if form.enabled { "true" } else { "false" };
        next = upsert_section_field(&next, "jackett", "enabled", flag);
        next = upsert_section_field(&next, "jackett", "url", &yaml_scalar(&form.url));
        next = upsert_section_field(&next, "jackett", "api_key", &yaml_scalar(&form.api_key));
        // 数字字段：留空表示不改动，非空必须能解析，否则拒写（避免落下类型错误的 YAML）
        let concurrency = form.concurrency.trim();
        if !concurrency.is_empty() {
            let parsed: usize = concurrency.parse().map_err(|_| {
                anyhow::anyhow!("Jackett 并发数必须是正整数（当前: {concurrency}）")
            })?;
            next = upsert_section_field(&next, "jackett", "concurrency", &parsed.to_string());
        }
        let timeout = form.timeout.trim();
        if !timeout.is_empty() {
            let parsed: f64 = timeout
                .parse()
                .map_err(|_| anyhow::anyhow!("Jackett 超时必须是正数秒（当前: {timeout}）"))?;
            if !parsed.is_finite() || parsed <= 0.0 {
                anyhow::bail!("Jackett 超时必须是正数秒（当前: {timeout}）");
            }
            next = upsert_section_field(&next, "jackett", "timeout", &parsed.to_string());
        }
        ensure_valid_config(&next)?;
        std::fs::write(&self.config_path, next)?;
        Ok(())
    }

    /// 保存日志设置 → config.yaml（log.level / log.file）。
    pub fn save_log(&self, level: &str, file: &str) -> anyhow::Result<()> {
        let content = self.read_config_text()?;
        let mut next = upsert_section_field(&content, "log", "level", &yaml_scalar(level));
        next = upsert_section_field(&next, "log", "file", &yaml_scalar(file));
        ensure_valid_config(&next)?;
        std::fs::write(&self.config_path, next)?;
        Ok(())
    }

    /// 解析 sites.yaml 为表单模型（列表页展示用）。
    pub fn load_sites_form(&self) -> anyhow::Result<Vec<SiteForm>> {
        let text = self.read_sites_text()?;
        let parsed: serde_yaml::Value = serde_yaml::from_str(&text)?;
        let Some(list) = parsed.get("sites").and_then(|v| v.as_sequence()) else {
            return Ok(Vec::new());
        };
        Ok(list
            .iter()
            .filter_map(|entry| {
                let name = entry.get("name")?.as_str()?.to_string();
                let text = |key: &str| -> String {
                    entry.get(key).and_then(scalar_text).unwrap_or_default()
                };
                Some(SiteForm {
                    name,
                    url: text("url"),
                    passkey: text("passkey"),
                    api_key: text("api_key"),
                    api_url: text("api_url"),
                    enabled: entry
                        .get("enabled")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true),
                })
            })
            .collect())
    }

    /// 解析 config.yaml 的 downloader 块为表单模型。
    ///
    /// 标量用 `scalar_text` 读取（YAML 里 `port: 8090` 是整数，只认 `as_str`
    /// 会让端口在 GUI 里显示为空，保存时再被写成空值）。
    pub fn load_downloader_form(&self) -> anyhow::Result<DownloaderForm> {
        let text = self.read_config_text()?;
        let parsed: serde_yaml::Value = serde_yaml::from_str(&text)?;
        let get = |k: &str| -> String {
            parsed
                .get("downloader")
                .and_then(|d| d.get(k))
                .and_then(scalar_text)
                .unwrap_or_default()
        };
        let flag = |k: &str| -> Option<bool> {
            parsed
                .get("downloader")
                .and_then(|d| d.get(k))
                .and_then(|v| v.as_bool())
        };
        // 数值/枚举缺省值按引擎生效值显示，避免"表单空白但实际在跑默认值"
        let dl_type = match get("type") {
            t if t.is_empty() => defaults::DL_TYPE.to_string(),
            t => t,
        };
        let port = match get("port") {
            p if p.is_empty() => defaults::DL_PORT.to_string(),
            p => p,
        };
        let username = match get("username") {
            u if u.is_empty() => defaults::DL_USERNAME.to_string(),
            u => u,
        };
        Ok(DownloaderForm {
            dl_type,
            host: get("host"),
            port,
            username,
            password: get("password"),
            torrent_dir: get("torrent_dir"),
            tag: get("tag"),
            skip_hash_check: flag("skip_hash_check"),
            auto_start: flag("auto_start"),
        })
    }

    /// 解析 notify.feishu 块。
    pub fn load_feishu_form(&self) -> anyhow::Result<FeishuForm> {
        let parsed: serde_yaml::Value = serde_yaml::from_str(&self.read_config_text()?)?;
        let block = parsed.get("notify").and_then(|n| n.get("feishu"));
        let get = |k: &str| -> String {
            block
                .and_then(|b| b.get(k))
                .and_then(scalar_text)
                .unwrap_or_default()
        };
        Ok(FeishuForm {
            webhook_url: get("webhook_url"),
            secret: get("secret"),
        })
    }

    /// 解析 cookiecloud 块。
    pub fn load_cookiecloud_form(&self) -> anyhow::Result<CookieCloudForm> {
        let parsed: serde_yaml::Value = serde_yaml::from_str(&self.read_config_text()?)?;
        let block = parsed.get("cookiecloud");
        let enabled = block
            .and_then(|b| b.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let get = |k: &str| -> String {
            block
                .and_then(|b| b.get(k))
                .and_then(scalar_text)
                .unwrap_or_default()
        };
        Ok(CookieCloudForm {
            enabled,
            url: get("url"),
            uuid: get("uuid"),
            password: get("password"),
        })
    }

    /// 解析 jackett 块。
    pub fn load_jackett_form(&self) -> anyhow::Result<JackettForm> {
        let parsed: serde_yaml::Value = serde_yaml::from_str(&self.read_config_text()?)?;
        let block = parsed.get("jackett");
        let enabled = block
            .and_then(|b| b.get("enabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let get_str = |k: &str| -> String {
            block
                .and_then(|b| b.get(k))
                .and_then(scalar_text)
                .unwrap_or_default()
        };
        let get_num = |k: &str, d: &str| -> String {
            block
                .and_then(|b| b.get(k))
                .and_then(scalar_text)
                .unwrap_or_else(|| d.to_string())
        };
        Ok(JackettForm {
            enabled,
            url: get_str("url"),
            api_key: get_str("api_key"),
            concurrency: get_num("concurrency", "5"),
            timeout: get_num("timeout", "30"),
        })
    }

    /// 解析 log 块。
    pub fn load_log_form(&self) -> anyhow::Result<(String, String)> {
        let parsed: serde_yaml::Value = serde_yaml::from_str(&self.read_config_text()?)?;
        let block = parsed.get("log");
        let get = |k: &str, d: &str| -> String {
            block
                .and_then(|b| b.get(k))
                .and_then(scalar_text)
                .unwrap_or_else(|| d.to_string())
        };
        Ok((get("level", "INFO"), get("file", "logs/reseed.log")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_CONFIG: &str = r#"# 主配置
global:
  concurrency: 20   # 并发
  mode: pieces_hash

downloader:
  type: qbittorrent
  host: 127.0.0.1
  port: 8080
  username: admin
  password: old
  torrent_dir: D:/dl
"#;

    const SAMPLE_SITES: &str = r#"# 站点
sites:
  - name: siteA
    url: https://a.com
    passkey: pk1
    enabled: true

  - name: siteB
    url: https://b.com
    passkey: pk2
    # enabled 缺省
"#;

    #[test]
    fn upsert_section_updates_in_place() {
        let next = upsert_section_field(SAMPLE_CONFIG, "downloader", "password", "new");
        assert!(next.contains("password: new"));
        assert!(!next.contains("password: old"));
        // 注释保留
        assert!(next.contains("# 并发"));
        assert!(next.contains("# 主配置"));
    }

    #[test]
    fn upsert_section_appends_missing_section() {
        let next = upsert_section_field(
            "global:\n  mode: pieces_hash\n",
            "jackett",
            "enabled",
            "false",
        );
        assert!(next.contains("jackett:"));
        assert!(next.contains("enabled: false"));
        let v: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
        assert_eq!(
            v.get("jackett").unwrap().get("enabled").unwrap().as_bool(),
            Some(false)
        );
    }

    #[test]
    fn upsert_site_field_updates_in_place() {
        let next = upsert_site_field(SAMPLE_SITES, "siteB", "enabled", "false");
        assert!(next.contains("enabled: false"));
        assert!(next.contains("# enabled 缺省"));
        let v: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
        let sites = v.get("sites").unwrap().as_sequence().unwrap();
        assert_eq!(sites.len(), 2);
    }

    #[test]
    fn append_site_keeps_valid() {
        let next = append_site(SAMPLE_SITES, "siteC", "https://c.com", "pk3", true);
        let v: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
        let sites = v.get("sites").unwrap().as_sequence().unwrap();
        assert_eq!(sites.len(), 3);
        assert_eq!(sites[2].get("name").unwrap().as_str(), Some("siteC"));
    }

    #[test]
    fn append_site_follows_top_level_entry_indent() {
        // Python 导出的 sites.yaml 是顶格 `- name:`；新条目若固定缩进 2
        // 会被塞进上一个块映射，serde_yaml 报 "did not find expected key"。
        let sites = "sites:\n- name: HDArea\n  url: https://hdarea.club\n  passkey: ''\n";
        let next = append_site(sites, "yinghuapt", "https://pt.yinghuapt.top", "pk", true);
        ensure_valid_sites(&next).unwrap();
        let v: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
        let list = v.get("sites").unwrap().as_sequence().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].get("name").unwrap().as_str(), Some("yinghuapt"));
    }

    #[test]
    fn append_site_converts_empty_flow_sequence() {
        let next = append_site("sites: []\n", "siteC", "https://c.com", "pk3", true);
        ensure_valid_sites(&next).unwrap();
        let v: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
        let list = v.get("sites").unwrap().as_sequence().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].get("name").unwrap().as_str(), Some("siteC"));
    }

    #[test]
    fn append_site_inserts_inside_existing_block() {
        let sites = "sites:\n- name: siteA\n  url: https://a.com\n\nscheduler:\n  enabled: true\n";
        let next = append_site(sites, "siteB", "https://b.com", "pk", true);
        ensure_valid_sites(&next).unwrap();
        let v: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
        let list = v.get("sites").unwrap().as_sequence().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].get("name").unwrap().as_str(), Some("siteB"));
        assert_eq!(
            v.get("scheduler")
                .unwrap()
                .get("enabled")
                .unwrap()
                .as_bool(),
            Some(true)
        );
    }

    #[test]
    fn append_site_creates_missing_section() {
        let next = append_site(
            "downloader:\n  host: h\n",
            "siteA",
            "https://a.com",
            "pk",
            true,
        );
        ensure_valid_sites(&next).unwrap();
        let v: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
        assert_eq!(v.get("sites").unwrap().as_sequence().unwrap().len(), 1);
        assert_eq!(
            v.get("downloader").unwrap().get("host").unwrap().as_str(),
            Some("h")
        );
    }

    #[test]
    fn save_sites_appends_to_top_level_yaml() {
        let sites = "sites:\n- name: HDArea\n  url: https://hdarea.club\n  api_key: k\n  passkey: ''\n  enabled: true\n";
        let store = tmp_store("sitetop", "downloader:\n  host: h\n", sites);
        let mut forms = store.load_sites_form().unwrap();
        forms.push(SiteForm {
            name: "yinghuapt".into(),
            url: "https://pt.yinghuapt.top".into(),
            passkey: "pk".into(),
            api_key: String::new(),
            api_url: "https://pt.yinghuapt.top/api/pieces-hash".into(),
            enabled: true,
        });
        store.save_sites(&forms).unwrap();
        let saved = store.read_sites_text().unwrap();
        ensure_valid_sites(&saved).unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        let list = parsed.get("sites").unwrap().as_sequence().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].get("name").unwrap().as_str(), Some("yinghuapt"));
    }

    #[test]
    fn hdarea_api_key_round_trips_through_form() {
        let sites = "sites:\n- name: HDArea\n  url: https://hdarea.club\n  api_type: hdarea\n  api_key: secret-key\n  passkey: ''\n";
        let store = tmp_store("hdarea", "downloader:\n  host: h\n", sites);
        let mut forms = store.load_sites_form().unwrap();
        assert_eq!(forms[0].api_key, "secret-key");
        assert_eq!(forms[0].passkey, "");
        forms[0].api_key = "new-key".into();
        store.save_sites(&forms).unwrap();
        let saved = store.read_sites_text().unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        let entry = &parsed["sites"][0];
        assert_eq!(entry["api_key"].as_str(), Some("new-key"));
        assert_eq!(entry["passkey"].as_str(), Some(""));
        assert_eq!(entry["api_type"].as_str(), Some("hdarea"));
    }

    #[test]
    fn upsert_top_key_appends_when_missing() {
        let next = upsert_top_key("global:\n  mode: pieces_hash\n", "db", "path: data/x.db");
        assert!(next.contains("db: path: data/x.db"));
    }

    #[test]
    fn nested_field_creates_and_updates() {
        // 无 notify 块：创建
        let created = ensure_nested_section("global:\n  mode: pieces_hash\n", "notify", "feishu");
        assert!(created.contains("notify:"));
        assert!(created.contains("feishu:"));
        // 写字段
        let with_field = upsert_nested_field(
            &created,
            "notify",
            "feishu",
            "webhook_url",
            "https://open.feishu.cn/hook/x",
        );
        let v: serde_yaml::Value = serde_yaml::from_str(&with_field).unwrap();
        assert_eq!(
            v.get("notify")
                .unwrap()
                .get("feishu")
                .unwrap()
                .get("webhook_url")
                .unwrap()
                .as_str(),
            Some("https://open.feishu.cn/hook/x")
        );
        // 就地更新
        let updated = upsert_nested_field(
            &with_field,
            "notify",
            "feishu",
            "webhook_url",
            "https://other",
        );
        assert!(updated.contains("https://other"));
        assert!(!updated.contains("hook/x"));
    }

    #[test]
    fn nested_field_preserves_sibling_sections() {
        let cfg = "global:\n  mode: pieces_hash\n\nnotify:\n  feishu:\n    webhook_url: old\n\njackett:\n  enabled: false\n";
        let next = upsert_nested_field(cfg, "notify", "feishu", "webhook_url", "new");
        let v: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
        assert_eq!(
            v.get("jackett").unwrap().get("enabled").unwrap().as_bool(),
            Some(false)
        );
        assert_eq!(
            v.get("notify")
                .unwrap()
                .get("feishu")
                .unwrap()
                .get("webhook_url")
                .unwrap()
                .as_str(),
            Some("new")
        );
    }

    #[test]
    fn remove_site_entries_drops_unkept() {
        let mut kept = std::collections::HashSet::new();
        kept.insert("siteA");
        let next = remove_site_entries(SAMPLE_SITES, &kept);
        assert!(next.contains("siteA"));
        assert!(!next.contains("siteB"));
        assert!(next.contains("# 站点"));
        let v: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
        let sites = v.get("sites").unwrap().as_sequence().unwrap();
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].get("name").unwrap().as_str(), Some("siteA"));
    }

    #[test]
    fn remove_site_entries_all_kept_noop() {
        let mut kept = std::collections::HashSet::new();
        kept.insert("siteA");
        kept.insert("siteB");
        let next = remove_site_entries(SAMPLE_SITES, &kept);
        assert!(next.contains("siteA"));
        assert!(next.contains("siteB"));
    }

    // ---------- 回归：数值标量显示 / 写回类型 / 缩进 ----------

    fn tmp_store(tag: &str, config: &str, sites: &str) -> ConfigStore {
        let dir = std::env::temp_dir().join(format!("sh_cfgstore_{}_{tag}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.yaml");
        let sites_path = dir.join("sites.yaml");
        std::fs::write(&config_path, config).unwrap();
        std::fs::write(&sites_path, sites).unwrap();
        ConfigStore::new(&config_path, &sites_path)
    }

    #[test]
    fn yaml_scalar_quotes_only_when_needed() {
        assert_eq!(yaml_scalar("SeedHound"), "SeedHound");
        assert_eq!(yaml_scalar("https://a.com"), "https://a.com");
        assert_eq!(yaml_scalar("192.168.10.111"), "192.168.10.111");
        assert_eq!(yaml_scalar("1357924"), "\"1357924\"");
        assert_eq!(yaml_scalar("true"), "\"true\"");
        assert_eq!(yaml_scalar(""), "\"\"");
        assert_eq!(
            yaml_scalar(r"C:\CommonTools\x"),
            "\"C:\\\\CommonTools\\\\x\""
        );
        assert_eq!(yaml_scalar("a: b"), "\"a: b\"");
        assert_eq!(yaml_scalar("#x"), "\"#x\"");
        // 往返：任意字符串经 yaml_scalar 后必须解析回原值
        for text in [
            "1357924", "0.5", "007", "null", "~", "a#b", "x: y", r"C:\p\q", "  pad", "",
        ] {
            let doc = format!("k: {}", yaml_scalar(text));
            let value: serde_yaml::Value = serde_yaml::from_str(&doc).unwrap();
            assert_eq!(
                value["k"].as_str(),
                Some(text),
                "roundtrip failed: {text:?}"
            );
        }
    }

    #[test]
    fn numeric_port_is_shown_in_form() {
        let store = tmp_store(
            "numport",
            "downloader:\n  type: qbittorrent\n  host: 192.168.10.111\n  port: 8090\n",
            "sites: []\n",
        );
        let form = store.load_downloader_form().unwrap();
        // YAML 会把 8090 解析成整数：只认 as_str 时这里会是空串（旧缺陷）
        assert_eq!(form.port, "8090");
        assert_eq!(form.dl_type, "qbittorrent");
        assert_eq!(form.username, "admin"); // 缺省值按引擎生效值显示
    }

    #[test]
    fn numeric_strings_survive_roundtrip() {
        let store = tmp_store(
            "numstr",
            "downloader:\n  type: qbittorrent\n  host: 192.168.10.111\n  port: 8090\n  \
             username: 1357924\n  password: \"1357924\"\n  \
             torrent_dir: C:\\CommonTools\\qBittorrent\\BT_backup\n",
            "sites: []\n",
        );
        let form = store.load_downloader_form().unwrap();
        assert_eq!(form.username, "1357924");
        assert_eq!(form.password, "1357924");
        assert_eq!(form.torrent_dir, r"C:\CommonTools\qBittorrent\BT_backup");

        store.save_downloader(&form).unwrap();
        let saved = store.read_config_text().unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        // 写回后仍是字符串（旧缺陷写成 `password: 1357924` → Config::load 报
        // invalid type: integer ..., expected a string）
        assert_eq!(parsed["downloader"]["password"].as_str(), Some("1357924"));
        assert_eq!(parsed["downloader"]["username"].as_str(), Some("1357924"));
        assert_eq!(parsed["downloader"]["port"].as_u64(), Some(8090));
        assert_eq!(
            parsed["downloader"]["torrent_dir"].as_str(),
            Some(r"C:\CommonTools\qBittorrent\BT_backup")
        );
        // 产物必须能被强类型配置解析
        serde_yaml::from_str::<sh_core::config::ConfigFile>(&saved).unwrap();
    }

    #[test]
    fn invalid_port_is_rejected_without_touching_disk() {
        let store = tmp_store(
            "badport",
            "downloader:\n  host: h\n  port: 8090\n",
            "sites: []\n",
        );
        let before = store.read_config_text().unwrap();
        let mut form = store.load_downloader_form().unwrap();
        form.port = "70000".into();
        assert!(store.save_downloader(&form).is_err());
        assert_eq!(store.read_config_text().unwrap(), before);
    }

    #[test]
    fn empty_port_falls_back_to_default() {
        let store = tmp_store(
            "emptyport",
            "downloader:\n  host: h\n  port: \n",
            "sites: []\n",
        );
        let form = store.load_downloader_form().unwrap();
        assert_eq!(form.port, defaults::DL_PORT.to_string());
        store.save_downloader(&form).unwrap();
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&store.read_config_text().unwrap()).unwrap();
        assert_eq!(
            parsed["downloader"]["port"].as_u64(),
            Some(u64::from(defaults::DL_PORT))
        );
    }

    #[test]
    fn section_write_ignores_nested_roles() {
        // 双下载器配置：source/destination 里的 port 不能被根级 port 覆盖
        let config = "downloader:\n  source:\n    host: 10.0.0.1\n    port: 1111\n  \
                      destination:\n    host: 10.0.0.2\n    port: 2222\n  host: 10.0.0.3\n  port: 3333\n";
        let next = upsert_section_field(config, "downloader", "port", "9999");
        let value: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
        assert_eq!(value["downloader"]["port"].as_u64(), Some(9999));
        assert_eq!(value["downloader"]["source"]["port"].as_u64(), Some(1111));
        assert_eq!(
            value["downloader"]["destination"]["port"].as_u64(),
            Some(2222)
        );
    }

    #[test]
    fn site_missing_enabled_gets_sibling_indent() {
        // sites.yaml 顶格 `- name:`（Python 版导出格式）：补 enabled 必须与同级字段同缩进，
        // 否则写成 4 空格缩进会让整个 YAML 非法（旧缺陷：保存直接报错）
        let sites = "sites:\n- name: example\n  url: https://pt.soulvoice.club\n  \
                     passkey: deadbeefdeadbeefdeadbeefdeadbeef\n  download_interval: 10\n";
        let store = tmp_store("siteindent", "downloader:\n  host: h\n", sites);
        let forms = store.load_sites_form().unwrap();
        assert_eq!(forms.len(), 1);
        store.save_sites(&forms).unwrap();
        let saved = store.read_sites_text().unwrap();
        assert!(
            saved.contains("\n  enabled: true"),
            "unexpected yaml:\n{saved}"
        );
        assert!(saved.contains("download_interval: 10"));
        let parsed: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        assert_eq!(parsed["sites"].as_sequence().unwrap().len(), 1);
        serde_yaml::from_str::<sh_core::config::SitesFile>(&saved).unwrap();
    }

    #[test]
    fn site_numeric_passkey_stays_string() {
        let sites = "sites:\n  - name: numpass\n    url: https://a.com\n    passkey: 12345678\n";
        let store = tmp_store("sitepass", "downloader:\n  host: h\n", sites);
        let forms = store.load_sites_form().unwrap();
        assert_eq!(forms[0].passkey, "12345678");
        store.save_sites(&forms).unwrap();
        let saved = store.read_sites_text().unwrap();
        let parsed: serde_yaml::Value = serde_yaml::from_str(&saved).unwrap();
        assert_eq!(parsed["sites"][0]["passkey"].as_str(), Some("12345678"));
    }

    #[test]
    fn scheduler_toggle_preserves_interval_and_startup() {
        let store = tmp_store(
            "schedtoggle",
            "scheduler:\n  enabled: true\n  interval_minutes: 15\n  run_on_start: false\n",
            "sites: []\n",
        );
        store.set_scheduler_enabled(false).unwrap();
        assert_eq!(store.scheduler_settings().unwrap(), (false, 15.0, false));
        let saved = store.read_config_text().unwrap();
        assert!(saved.contains("interval_minutes: 15"));
        assert!(saved.contains("run_on_start: false"));
    }

    #[test]
    fn scheduler_settings_reads_existing_values() {
        let store = tmp_store(
            "schedread",
            "scheduler:\n  enabled: true\n  interval_minutes: 15\n  run_on_start: false\n",
            "sites: []\n",
        );
        assert_eq!(store.scheduler_settings().unwrap(), (true, 15.0, false));
    }

    // ---------- 配置读写分支：默认值、可选字段、错误拒写 ----------

    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        std::env::temp_dir().join(format!("sh_cfgstore_{}_{tag}_{nanos}", std::process::id()))
    }

    #[test]
    fn init_from_example_writes_missing_templates_without_overwrite() {
        let dir = unique_dir("init");
        let config = dir.join("config.yaml");
        let sites = dir.join("sites.yaml");
        std::fs::create_dir_all(&dir).unwrap();
        let store = ConfigStore::new(&config, &sites);

        store.init_from_example().unwrap();
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("downloader:"));
        assert!(std::fs::read_to_string(&sites).unwrap().contains("sites:"));

        std::fs::write(&config, "# 自定义配置\n").unwrap();
        store.init_from_example().unwrap();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), "# 自定义配置\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn downloader_defaults_and_optional_flags_roundtrip() {
        let store = tmp_store(
            "dlopts",
            "downloader:\n  tag: keep-me\n  skip_hash_check: true\n  auto_start: false\n",
            "sites: []\n",
        );
        let form = DownloaderForm {
            dl_type: " ".into(),
            host: "  h  ".into(),
            port: " ".into(),
            username: "u".into(),
            password: "p".into(),
            torrent_dir: " D:/dl ".into(),
            tag: "   ".into(),
            skip_hash_check: Some(false),
            auto_start: Some(true),
        };
        store.save_downloader(&form).unwrap();
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&store.read_config_text().unwrap()).unwrap();
        let dl = &parsed["downloader"];
        assert_eq!(dl["type"].as_str(), Some(defaults::DL_TYPE));
        assert_eq!(dl["host"].as_str(), Some("h"));
        assert_eq!(dl["port"].as_u64(), Some(u64::from(defaults::DL_PORT)));
        assert_eq!(dl["username"].as_str(), Some("u"));
        assert_eq!(dl["password"].as_str(), Some("p"));
        assert_eq!(dl["torrent_dir"].as_str(), Some("D:/dl"));
        // 空 tag 表示“不改动”，保留磁盘上的旧值。
        assert_eq!(dl["tag"].as_str(), Some("keep-me"));
        assert_eq!(dl["skip_hash_check"].as_bool(), Some(false));
        assert_eq!(dl["auto_start"].as_bool(), Some(true));
    }

    #[test]
    fn scheduler_rejects_non_positive_or_non_finite_interval() {
        let store = tmp_store(
            "schedbad",
            "scheduler:\n  enabled: true\n  interval_minutes: 15\n",
            "sites: []\n",
        );
        let before = store.read_config_text().unwrap();
        for interval in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(
                store.save_scheduler(true, interval, true).is_err(),
                "interval {interval} 应被拒绝"
            );
            assert_eq!(store.read_config_text().unwrap(), before);
        }
    }

    #[test]
    fn global_rejects_zero_and_unknown_mode() {
        let store = tmp_store("globalbad", "global:\n  mode: pieces_hash\n", "sites: []\n");
        let before = store.read_config_text().unwrap();
        assert!(store.save_global(0, 100, "pieces_hash").is_err());
        assert!(store.save_global(20, 0, "pieces_hash").is_err());
        assert!(store.save_global(20, 100, "unknown").is_err());
        assert_eq!(store.read_config_text().unwrap(), before);

        store.save_global(20, 100, "both").unwrap();
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&store.read_config_text().unwrap()).unwrap();
        assert_eq!(parsed["global"]["concurrency"].as_u64(), Some(20));
        assert_eq!(parsed["global"]["batch_size"].as_u64(), Some(100));
        assert_eq!(parsed["global"]["mode"].as_str(), Some("both"));
    }

    #[test]
    fn feishu_block_created_and_updated_in_place() {
        let store = tmp_store("feishu", "global:\n  mode: pieces_hash\n", "sites: []\n");
        let first = FeishuForm {
            webhook_url: "https://open.feishu.cn/hook/x".into(),
            secret: "s1".into(),
        };
        store.save_feishu(&first).unwrap();
        assert_eq!(
            store.load_feishu_form().unwrap().webhook_url,
            first.webhook_url
        );
        let text = store.read_config_text().unwrap();
        assert_eq!(text.matches("notify:").count(), 1);
        assert_eq!(text.matches("feishu:").count(), 1);

        let second = FeishuForm {
            webhook_url: "https://other".into(),
            secret: String::new(),
        };
        store.save_feishu(&second).unwrap();
        let loaded = store.load_feishu_form().unwrap();
        assert_eq!(loaded.webhook_url, "https://other");
        assert_eq!(loaded.secret, "");
    }

    #[test]
    fn cookiecloud_roundtrip_keeps_numeric_password_as_string() {
        let store = tmp_store(
            "cookiecloud",
            "global:\n  mode: pieces_hash\n",
            "sites: []\n",
        );
        let form = CookieCloudForm {
            enabled: true,
            url: "http://127.0.0.1:8082/cookie".into(),
            uuid: "uuid-1".into(),
            password: "1357924".into(),
        };
        store.save_cookiecloud(&form).unwrap();
        let loaded = store.load_cookiecloud_form().unwrap();
        assert!(loaded.enabled);
        assert_eq!(loaded.url, form.url);
        assert_eq!(loaded.uuid, form.uuid);
        assert_eq!(loaded.password, form.password);
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&store.read_config_text().unwrap()).unwrap();
        assert_eq!(parsed["cookiecloud"]["password"].as_str(), Some("1357924"));
    }

    #[test]
    fn jackett_roundtrip_and_invalid_numbers_are_rejected() {
        let store = tmp_store(
            "jackett",
            "jackett:\n  enabled: false\n  url: http://old\n  api_key: old\n  concurrency: 5\n  timeout: 30\n",
            "sites: []\n",
        );
        let form = JackettForm {
            enabled: true,
            url: "http://localhost:9117".into(),
            api_key: "key".into(),
            concurrency: "8".into(),
            timeout: "12.5".into(),
        };
        store.save_jackett(&form).unwrap();
        let loaded = store.load_jackett_form().unwrap();
        assert!(loaded.enabled);
        assert_eq!(loaded.url, form.url);
        assert_eq!(loaded.api_key, form.api_key);
        assert_eq!(loaded.concurrency, "8");
        assert_eq!(loaded.timeout, "12.5");

        let before = store.read_config_text().unwrap();
        for (concurrency, timeout) in [
            ("abc", "12.5"),
            ("8", "abc"),
            ("8", "0"),
            ("8", "NaN"),
            ("8", "inf"),
        ] {
            let bad = JackettForm {
                enabled: true,
                url: form.url.clone(),
                api_key: form.api_key.clone(),
                concurrency: concurrency.into(),
                timeout: timeout.into(),
            };
            assert!(
                store.save_jackett(&bad).is_err(),
                "concurrency={concurrency} timeout={timeout} 应被拒绝"
            );
            assert_eq!(store.read_config_text().unwrap(), before);
        }
    }

    #[test]
    fn log_form_defaults_and_roundtrip() {
        let store = tmp_store("log", "global:\n  mode: pieces_hash\n", "sites: []\n");
        assert_eq!(
            store.load_log_form().unwrap(),
            ("INFO".to_string(), "logs/reseed.log".to_string())
        );
        store.save_log("DEBUG", "logs/gui.log").unwrap();
        assert_eq!(
            store.load_log_form().unwrap(),
            ("DEBUG".to_string(), "logs/gui.log".to_string())
        );
    }

    #[test]
    fn load_forms_use_engine_defaults_when_blocks_are_missing() {
        let store = tmp_store(
            "loaddefaults",
            "global:\n  mode: pieces_hash\n",
            "sites: []\n",
        );
        let dl = store.load_downloader_form().unwrap();
        assert_eq!(dl.dl_type, defaults::DL_TYPE);
        assert_eq!(dl.port, defaults::DL_PORT.to_string());
        assert_eq!(dl.username, defaults::DL_USERNAME);
        assert_eq!(dl.skip_hash_check, None);
        assert_eq!(dl.auto_start, None);

        let feishu = store.load_feishu_form().unwrap();
        assert_eq!(feishu.webhook_url, "");
        assert_eq!(feishu.secret, "");

        let cc = store.load_cookiecloud_form().unwrap();
        assert!(!cc.enabled);

        let jackett = store.load_jackett_form().unwrap();
        assert!(!jackett.enabled);
        assert_eq!(jackett.concurrency, "5");
        assert_eq!(jackett.timeout, "30");
    }

    #[test]
    fn save_sites_clears_optional_api_fields() {
        let sites = "sites:\n  - name: siteA\n    url: https://a.com\n    passkey: pk\n    api_key: old\n    api_url: https://a/api\n    enabled: true\n";
        let store = tmp_store("clearsites", "downloader:\n  host: h\n", sites);
        let mut forms = store.load_sites_form().unwrap();
        forms[0].api_key.clear();
        forms[0].api_url.clear();
        store.save_sites(&forms).unwrap();
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&store.read_sites_text().unwrap()).unwrap();
        let entry = &parsed["sites"][0];
        assert_eq!(entry["api_key"].as_str(), None);
        assert_eq!(entry["api_url"].as_str(), None);
        assert_eq!(entry["passkey"].as_str(), Some("pk"));
        assert_eq!(entry["url"].as_str(), Some("https://a.com"));
    }

    #[test]
    fn remove_site_field_missing_site_or_field_is_noop() {
        let source = "sites:\n- name: a\n  url: https://a\n";
        assert_eq!(remove_site_field(source, "missing", "api_key"), source);
        assert_eq!(remove_site_field(source, "a", "api_key"), source);
    }

    #[test]
    fn append_site_expands_inline_null_and_mapping() {
        for input in ["sites: null\n", "sites: ~\n", "sites: {}\n"] {
            let next = append_site(input, "siteC", "https://c.com", "pk", true);
            ensure_valid_sites(&next).unwrap();
            let parsed: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
            assert_eq!(
                parsed["sites"].as_sequence().unwrap().len(),
                1,
                "input={input:?}"
            );
        }
    }

    #[test]
    fn upsert_section_expands_inline_empty_block() {
        for input in ["downloader: {}\n", "downloader: null\n", "downloader: ~\n"] {
            let next = upsert_section_field(input, "downloader", "host", "h");
            let parsed: serde_yaml::Value = serde_yaml::from_str(&next).unwrap();
            assert_eq!(
                parsed["downloader"]["host"].as_str(),
                Some("h"),
                "input={input:?}"
            );
        }
    }

    #[test]
    fn invalid_yaml_and_wrong_types_are_rejected() {
        assert!(ensure_valid_yaml("sites: [\n").is_err());
        assert!(ensure_valid_config("downloader:\n  port: not-a-port\n").is_err());
        assert!(ensure_valid_sites("sites: not-a-list\n").is_err());
    }

    #[test]
    fn scheduler_defaults_when_block_is_missing() {
        let store = tmp_store(
            "scheddefaults",
            "global:\n  mode: pieces_hash\n",
            "sites: []\n",
        );
        assert_eq!(
            store.scheduler_settings().unwrap(),
            (
                defaults::SCHEDULER_ENABLED,
                defaults::SCHEDULER_INTERVAL_MINUTES,
                defaults::SCHEDULER_RUN_ON_START
            )
        );
        store.set_scheduler_enabled(false).unwrap();
        assert_eq!(
            store.scheduler_settings().unwrap(),
            (
                false,
                defaults::SCHEDULER_INTERVAL_MINUTES,
                defaults::SCHEDULER_RUN_ON_START
            )
        );
    }
}
