//! 单实例保护：同一登录会话只允许一个 GUI/托盘进程。
//!
//! 双击第二次时不会启动第二套调度器和第二个托盘图标，而是把已有窗口
//! 还原到前台；找不到窗口时弹一个提示框后退出。

#[cfg(windows)]
mod windows_impl {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    use crate::window_focus;

    const MUTEX_NAME: &str = "Local\\ReseedHoundRS.GUI";

    /// 持有命名互斥体；进程存活期间不能释放。
    pub struct InstanceGuard(HANDLE);

    impl Drop for InstanceGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// 尝试取得单实例锁。返回 `None` 表示已有实例，本进程应直接退出。
    pub fn acquire() -> Option<InstanceGuard> {
        let name = wide(MUTEX_NAME);
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if handle.is_null() {
                // 创建失败时不阻断启动，避免因权限/系统异常让 GUI 完全打不开。
                return Some(InstanceGuard(handle));
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                if !window_focus::focus_main_window() {
                    window_focus::show_already_running_message();
                }
                return None;
            }
            Some(InstanceGuard(handle))
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }
}

#[cfg(not(windows))]
mod windows_impl {
    /// 非 Windows 平台不启用单实例保护（当前 GUI 仅支持 Windows）。
    pub struct InstanceGuard;

    pub fn acquire() -> Option<InstanceGuard> {
        Some(InstanceGuard)
    }
}

pub use windows_impl::acquire;
