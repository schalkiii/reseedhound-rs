//! 日志面板的显示状态：暂停自动跟随、关键字过滤、清空显示、导出当前显示。
//!
//! 这里只放不依赖 GPUI 的纯逻辑，仪表盘负责按钮和滚动句柄；导出只写当前
//! 显示出来的行，不删除 `logs/reseed.log`，也不改动环形缓冲。

use std::path::{Path, PathBuf};

/// 日志面板的显示选项（不包含日志内容本身）。
#[derive(Debug, Clone, Default)]
pub struct LogPanelState {
    /// 暂停自动滚到底部；新日志仍会进入缓冲，只是不跟到底。
    pub paused: bool,
    /// 关键字过滤（空 = 全部），大小写不敏感。
    pub filter: String,
    /// 清空显示时的日志序号：只隐藏该序号及之前的行，新日志继续显示。
    pub cleared_after_seq: Option<u64>,
}

impl LogPanelState {
    /// 暂停/恢复自动跟随；恢复时调用方负责滚到底部。
    pub fn toggle_paused(&mut self) -> bool {
        self.paused = !self.paused;
        self.paused
    }

    /// 清空当前显示：记录当前序号，不删日志文件、不动环形缓冲。
    pub fn clear(&mut self, current_seq: u64) {
        self.cleared_after_seq = Some(current_seq);
    }

    /// 过滤关键字是否为空。
    pub fn filter_is_empty(&self) -> bool {
        self.filter.trim().is_empty()
    }
}

/// 计算当前面板应该显示的行。
///
/// `log_seq` 是最后一条日志的序号；`lines` 是环形缓冲（可能已经丢过前面的行）。
/// 第一条日志的序号由“最后序号 - 行数 + 1”反推，清空和过滤都基于这个序号。
pub fn visible_lines(
    lines: &[String],
    log_seq: u64,
    cleared_after_seq: Option<u64>,
    filter: &str,
) -> Vec<String> {
    if lines.is_empty() {
        return Vec::new();
    }
    let first_seq = log_seq.saturating_sub(lines.len().saturating_sub(1) as u64);
    let needle = filter.trim().to_lowercase();
    lines
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            let seq = first_seq.saturating_add(*index as u64);
            !matches!(cleared_after_seq, Some(cleared) if seq <= cleared)
        })
        .filter(|(_, line)| needle.is_empty() || line.to_lowercase().contains(&needle))
        .map(|(_, line)| line.clone())
        .collect()
}

/// 导出目录：exe 同目录的 `logs`（main 已把工作目录锚定到 exe 目录）。
pub fn export_dir() -> PathBuf {
    PathBuf::from("logs")
}

/// 导出文件名：`gui-log-YYYYmmdd-HHMMSS-mmm.txt`。
///
/// 文件名带毫秒只是第一道保险；同一毫秒内连续导出时，`export_lines`
/// 还会用 `create_new` 找到第一个不存在的序号后缀，绝不覆盖旧文件。
pub fn export_path(now: chrono::DateTime<chrono::Local>) -> PathBuf {
    export_dir().join(format!("gui-log-{}.txt", now.format("%Y%m%d-%H%M%S-%3f")))
}

/// 把当前显示的行写到文件，返回写入行数和实际使用的路径。
///
/// 目标已存在时依次尝试 `-2`、`-3` 后缀；只有新建成功才写入，
/// 避免同一秒/同一毫秒内连续导出把上一个文件截断。
pub fn export_lines(path: &Path, lines: &[String]) -> std::io::Result<(usize, PathBuf)> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    let (mut file, actual_path) = create_unique(path)?;
    file.write_all(text.as_bytes())?;
    Ok((lines.len(), actual_path))
}

/// 以 `create_new` 打开第一个可用文件名，返回文件句柄和实际路径。
fn create_unique(path: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    use std::fs::OpenOptions;

    let mut candidate = path.to_path_buf();
    for suffix in 1..=1000 {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                candidate = numbered_path(path, suffix + 1);
            }
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "导出文件名连续冲突超过 1000 次",
    ))
}

/// 在文件名和扩展名之间插入序号：`gui-log.txt` → `gui-log-2.txt`。
fn numbered_path(path: &Path, number: u32) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    match path.extension() {
        Some(extension) => {
            path.with_file_name(format!("{stem}-{number}.{}", extension.to_string_lossy()))
        }
        None => path.with_file_name(format!("{stem}-{number}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn filter_is_case_insensitive_and_trims_spaces() {
        let lines = sample(&["Alpha", "beta", "GAMMA"]);
        assert_eq!(
            visible_lines(&lines, 3, None, "  a  "),
            sample(&["Alpha", "beta", "GAMMA"])
        );
        assert_eq!(visible_lines(&lines, 3, None, "mm"), sample(&["GAMMA"]));
        assert!(visible_lines(&lines, 3, None, "not-found").is_empty());
    }

    #[test]
    fn clear_hides_only_lines_up_to_current_seq() {
        let lines = sample(&["one", "two", "three", "four"]);
        // 最后序号 4，四条日志的序号分别是 1..4；清到 2 后只显示 3、4。
        assert_eq!(
            visible_lines(&lines, 4, Some(2), ""),
            sample(&["three", "four"])
        );
        // 清空后又来新日志：序号继续增长，新日志可见。
        let lines = sample(&["one", "two", "three", "four", "five"]);
        assert_eq!(visible_lines(&lines, 5, Some(4), ""), sample(&["five"]));
    }

    #[test]
    fn clear_older_than_ring_buffer_shows_everything() {
        // 环形缓冲只保留最后 3 条，序号 8..10；清空点 3 已不在缓冲内。
        let lines = sample(&["eight", "nine", "ten"]);
        assert_eq!(
            visible_lines(&lines, 10, Some(3), ""),
            sample(&["eight", "nine", "ten"])
        );
    }

    #[test]
    fn clear_and_filter_combine() {
        let lines = sample(&["start one", "start two", "new three"]);
        assert_eq!(
            visible_lines(&lines, 3, Some(2), "three"),
            sample(&["new three"])
        );
    }

    #[test]
    fn toggle_paused_flips_state() {
        let mut panel = LogPanelState::default();
        assert!(!panel.paused);
        assert!(panel.toggle_paused());
        assert!(!panel.toggle_paused());
    }

    #[test]
    fn export_writes_visible_lines_and_trailing_newline() {
        let dir = std::env::temp_dir().join(format!(
            "reseedhound-log-export-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("gui-log.txt");
        let (written, actual) = export_lines(&path, &sample(&["a", "b"])).unwrap();
        assert_eq!(written, 2);
        assert_eq!(actual, path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nb\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_does_not_overwrite_existing_file() {
        let dir = std::env::temp_dir().join(format!(
            "reseedhound-log-no-overwrite-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gui-log.txt");
        std::fs::write(&path, "old\n").unwrap();

        let (written, actual) = export_lines(&path, &sample(&["new"])).unwrap();
        assert_eq!(written, 1);
        assert_eq!(actual, dir.join("gui-log-2.txt"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");
        assert_eq!(std::fs::read_to_string(&actual).unwrap(), "new\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_empty_view_creates_empty_file() {
        let dir = std::env::temp_dir().join(format!(
            "reseedhound-log-empty-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("nested").join("gui-log.txt");

        let (written, actual) = export_lines(&path, &[]).unwrap();
        assert_eq!(written, 0);
        assert_eq!(actual, path);
        assert_eq!(std::fs::read_to_string(&actual).unwrap(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_buffer_has_no_visible_lines() {
        assert!(visible_lines(&[], 0, None, "").is_empty());
        assert!(visible_lines(&[], 0, Some(5), "error").is_empty());
    }

    #[test]
    fn clear_at_zero_keeps_new_logs_visible() {
        let mut panel = LogPanelState::default();
        panel.clear(0);
        assert_eq!(
            visible_lines(
                &sample(&["first", "second"]),
                2,
                panel.cleared_after_seq,
                ""
            ),
            sample(&["first", "second"])
        );
    }

    #[test]
    fn export_path_uses_timestamp_name() {
        let now = chrono::Local::now();
        let path = export_path(now);
        let name = path.file_name().unwrap().to_string_lossy();
        let expected = format!("gui-log-{}.txt", now.format("%Y%m%d-%H%M%S-%3f"));
        assert_eq!(name, expected);
        assert_eq!(path.parent(), Some(Path::new("logs")));
    }

    #[test]
    fn filter_is_empty_ignores_whitespace() {
        let mut panel = LogPanelState::default();
        assert!(panel.filter_is_empty());
        panel.filter = "   ".into();
        assert!(panel.filter_is_empty());
        panel.filter = " error ".into();
        assert!(!panel.filter_is_empty());
    }

    #[test]
    fn numbered_path_handles_extension_and_extensionless_paths() {
        assert_eq!(
            numbered_path(Path::new("logs/gui-log.txt"), 2),
            PathBuf::from("logs/gui-log-2.txt")
        );
        assert_eq!(
            numbered_path(Path::new("logs/gui-log"), 3),
            PathBuf::from("logs/gui-log-3")
        );
    }
}
