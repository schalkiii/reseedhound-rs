//! 主窗口定位/唤醒：供单实例判断与托盘菜单共用。
//!
//! GPUI 的窗口句柄不能跨线程调用，这里直接按窗口标题找 Win32 窗口，
//! 只做 ShowWindow/SetForegroundWindow，不触碰 GPUI 状态。

#[cfg(windows)]
pub const MAIN_WINDOW_TITLE: &str = "ReseedHound RS";

/// 托盘「退出」与窗口关闭按钮共用 WM_CLOSE；用这个开关区分“退出进程”和“收进托盘”。
#[cfg(windows)]
static EXIT_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
pub fn exit_requested() -> bool {
    EXIT_REQUESTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// 托盘「退出」：标记退出，再给主窗口发 WM_CLOSE，让 GPUI 正常走关窗/退出流程。
#[cfg(windows)]
pub fn request_exit_and_close() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW, WM_CLOSE};

    EXIT_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
    let title = wide(MAIN_WINDOW_TITLE);
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0
    }
}

/// 把已有主窗口还原到前台。找不到时最多等 2 秒（覆盖第二个进程先启动的情况）。
#[cfg(windows)]
pub fn focus_main_window() -> bool {
    use std::time::Duration;

    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, FindWindowW, GetForegroundWindow, GetWindowThreadProcessId,
        SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
    };

    let title = wide(MAIN_WINDOW_TITLE);
    for _ in 0..20 {
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
            if !hwnd.is_null() {
                // 窗口可能被「关闭时最小化到托盘」隐藏，先显式显示再还原。
                let _ = ShowWindow(hwnd, SW_SHOW);
                let _ = ShowWindow(hwnd, SW_RESTORE);

                // SetForegroundWindow 受前台锁限制；把自己临时挂到前台线程/目标线程
                // 的输入队列上，双击第二次时才能真正把窗口切过来。
                let current = GetCurrentThreadId();
                let foreground =
                    GetWindowThreadProcessId(GetForegroundWindow(), std::ptr::null_mut());
                let target = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());
                let attach_foreground = foreground != 0 && foreground != current;
                let attach_target = target != 0 && target != current && target != foreground;
                if attach_foreground {
                    let _ = AttachThreadInput(current, foreground, 1);
                }
                if attach_target {
                    let _ = AttachThreadInput(current, target, 1);
                }

                let _ = BringWindowToTop(hwnd);
                let _ = SetForegroundWindow(hwnd);

                if attach_target {
                    let _ = AttachThreadInput(current, target, 0);
                }
                if attach_foreground {
                    let _ = AttachThreadInput(current, foreground, 0);
                }
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// 点窗口关闭按钮时只隐藏窗口，保留托盘和后台调度。
#[cfg(windows)]
pub fn hide_main_window() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, ShowWindow, SW_HIDE};

    let title = wide(MAIN_WINDOW_TITLE);
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
        if hwnd.is_null() {
            return false;
        }
        let _ = ShowWindow(hwnd, SW_HIDE);
        true
    }
}

/// 已有实例但窗口还没创建时，给用户一个明确提示。
#[cfg(windows)]
pub fn show_already_running_message() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};

    let text = wide("ReseedHound 已经在运行，请从系统托盘打开。");
    let caption = wide(MAIN_WINDOW_TITLE);
    unsafe {
        let _ = MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

#[cfg(windows)]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(not(windows))]
pub const MAIN_WINDOW_TITLE: &str = "ReseedHound RS";

#[cfg(not(windows))]
pub fn focus_main_window() -> bool {
    false
}

#[cfg(not(windows))]
pub fn show_already_running_message() {}

#[cfg(not(windows))]
pub fn hide_main_window() -> bool {
    false
}

#[cfg(not(windows))]
pub fn exit_requested() -> bool {
    true
}

#[cfg(not(windows))]
pub fn request_exit_and_close() -> bool {
    false
}
