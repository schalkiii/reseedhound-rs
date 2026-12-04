//! 首次关闭到托盘时的一次性气泡提示。
//!
//! 提示只负责“告诉用户程序还在后台”，不改变窗口和调度状态。气泡用
//! `Shell_NotifyIconW` 的隐藏临时图标显示：图标不进入通知区域，气泡关闭后
//! 由后台线程删除，避免留下第二个托盘图标。
//!
//! 是否已经提示过用 exe 同目录的 `data/.tray-hint-shown` 标记。标记写失败时
//! 下次启动会再提示一次，但不影响辅种和托盘功能。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tracing::warn;

/// 相对 exe 目录的标记文件；与 config.yaml、data/cache.db 同层级。
pub const HINT_MARKER: &str = "data/.tray-hint-shown";
const HINT_TITLE: &str = "ReseedHound";
const HINT_TEXT: &str =
    "ReseedHound 仍在后台运行，已收进系统托盘。双击托盘图标可以重新打开；右键图标可打开菜单退出。";

/// 同一次进程里只尝试一次，避免用户连续点关闭时叠出多个气泡。
static HINT_ATTEMPTED: AtomicBool = AtomicBool::new(false);

/// 标记文件的完整路径。
pub fn hint_marker_path(exe_dir: &Path) -> PathBuf {
    exe_dir.join(HINT_MARKER)
}

/// 没有标记文件才需要提示。
fn should_show_hint(marker: &Path) -> bool {
    !marker.exists()
}

/// 写标记；先建 data 目录，兼容首次运行还没生成数据库的情况。
fn mark_hint_shown(marker: &Path) -> io::Result<()> {
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(marker, b"shown\n")
}

/// 关闭按钮收进托盘后调用。首次成功显示气泡后写标记，之后不再重复。
pub fn show_after_hide_once() {
    if HINT_ATTEMPTED.swap(true, Ordering::SeqCst) {
        return;
    }

    let Some(marker) = default_marker_path() else {
        HINT_ATTEMPTED.store(false, Ordering::SeqCst);
        warn!("无法定位程序目录，跳过首次收进托盘提示");
        return;
    };
    if !should_show_hint(&marker) {
        return;
    }

    std::thread::spawn(move || {
        // 等窗口先隐藏，气泡不会和窗口残影一起出现。
        std::thread::sleep(Duration::from_millis(350));
        if !show_balloon() {
            // 不写标记：下次关闭再试，可能是 Explorer 正在重启。
            HINT_ATTEMPTED.store(false, Ordering::SeqCst);
            warn!("首次收进托盘提示没有显示");
            return;
        }
        if let Err(error) = mark_hint_shown(&marker) {
            warn!(%error, "首次收进托盘提示已显示，但标记文件写入失败");
        }
    });
}

fn default_marker_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(hint_marker_path(exe.parent()?))
}

#[cfg(windows)]
fn show_balloon() -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_STATE, NIF_TIP, NIIF_INFO, NIM_ADD,
        NIM_DELETE, NIM_MODIFY, NIS_HIDDEN, NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, LoadIconW, IDI_APPLICATION};

    const TEMP_ICON_ID: u32 = 0x5348_0001;
    const BALLOON_TIMEOUT_MS: u32 = 8_000;

    let title = wide(crate::window_focus::MAIN_WINDOW_TITLE);
    let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
    if hwnd.is_null() {
        return false;
    }

    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TEMP_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_STATE,
        hIcon: unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION) },
        dwState: NIS_HIDDEN,
        dwStateMask: NIS_HIDDEN,
        ..Default::default()
    };
    copy_wide(&mut data.szTip, "ReseedHound");
    if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } == 0 {
        return false;
    }

    // 图标先隐藏加入，再单独发气泡；这样不会在通知区域多出第二个托盘图标。
    copy_wide(&mut data.szInfoTitle, HINT_TITLE);
    copy_wide(&mut data.szInfo, HINT_TEXT);
    data.uFlags = NIF_INFO;
    data.Anonymous.uTimeout = BALLOON_TIMEOUT_MS;
    data.dwInfoFlags = NIIF_INFO;
    if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } == 0 {
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &data);
        }
        return false;
    }

    // 气泡由 Explorer 持有；保留临时图标到气泡超时，再删除。
    let hwnd_value = hwnd as usize;
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(u64::from(BALLOON_TIMEOUT_MS) + 500));
        let cleanup = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd_value as HWND,
            uID: TEMP_ICON_ID,
            ..Default::default()
        };
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &cleanup);
        }
    });
    true
}

#[cfg(not(windows))]
fn show_balloon() -> bool {
    false
}

#[cfg(windows)]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn copy_wide<const N: usize>(target: &mut [u16; N], value: &str) {
    let encoded: Vec<u16> = value.encode_utf16().collect();
    let length = encoded.len().min(N.saturating_sub(1));
    target[..length].copy_from_slice(&encoded[..length]);
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{hint_marker_path, mark_hint_shown, should_show_hint, HINT_TEXT, HINT_TITLE};

    fn temp_marker_dir() -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间应晚于 UNIX_EPOCH")
            .as_nanos();
        std::env::temp_dir().join(format!("reseedhound-hint-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn marker_switches_from_missing_to_shown() {
        let dir = temp_marker_dir();
        let marker = hint_marker_path(&dir);
        assert!(should_show_hint(&marker));

        mark_hint_shown(&marker).expect("写标记");
        assert!(marker.exists());
        assert!(!should_show_hint(&marker));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn marker_lives_under_data_directory() {
        let marker = hint_marker_path(std::path::Path::new("reseedhound"));
        assert_eq!(
            marker,
            std::path::PathBuf::from("reseedhound")
                .join("data")
                .join(".tray-hint-shown")
        );
    }

    #[test]
    fn balloon_text_fits_win32_limits() {
        assert!(HINT_TITLE.encode_utf16().count() < 64);
        assert!(HINT_TEXT.encode_utf16().count() < 256);
    }

    #[cfg(windows)]
    #[test]
    fn wide_and_copy_wide_terminate_and_truncate() {
        let encoded = super::wide("ReseedHound");
        assert_eq!(encoded.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&encoded[..encoded.len() - 1]).unwrap(),
            "ReseedHound"
        );

        let mut target = [0u16; 5];
        super::copy_wide(&mut target, "abcdefgh");
        assert_eq!(
            &target[..4],
            &['a' as u16, 'b' as u16, 'c' as u16, 'd' as u16]
        );
        assert_eq!(target[4], 0, "必须保留结尾 NUL");
    }
}
