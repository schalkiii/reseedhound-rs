//! Windows 系统托盘：图标 + 右键菜单（打开仪表盘 / 立即辅种 / 退出）。
//!
//! 独立线程跑 Windows 消息泵（tray-icon 后端要求），事件经 mpsc 回主进程。
//! “退出”会先给主窗口发 WM_CLOSE 并置退出标志，让 GPUI 正常走关窗/退出流程；
//! 直接点窗口关闭按钮则只隐藏到托盘（见 window_focus.rs）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::dashboard::RunState;

#[derive(Clone)]
pub enum TrayCommand {
    Quit,
}

/// 托盘发回 GUI 的控制指令。
#[derive(Clone, Copy, Debug)]
pub enum TrayControl {
    SetScheduler(bool),
}

/// 把共享运行状态压成托盘提示文字。Windows 托盘提示最长 127 个字符，
/// 这里按字符截断，避免中文被按字节切坏。
pub fn status_text(state: &RunState) -> String {
    let mode = if state.dry_run {
        "演练"
    } else if state.scheduler_on {
        "定时"
    } else {
        "手动"
    };
    let text = if state.running {
        if state.progress_total > 0 {
            format!(
                "ReseedHound RS - 辅种中 · {} {}/{}",
                state.progress_label, state.progress_done, state.progress_total
            )
        } else {
            format!("ReseedHound RS - 辅种中（{mode}）")
        }
    } else if state.last_run.is_empty() {
        format!("ReseedHound RS - 空闲（{mode}）")
    } else {
        format!("ReseedHound RS - 空闲（{mode}） · 上次 {}", state.last_run)
    };
    if text.chars().count() > 120 {
        format!("{}...", text.chars().take(117).collect::<String>())
    } else {
        text
    }
}

/// 托盘主循环：阻塞直到收到退出。
pub fn run_tray(
    rx: std::sync::mpsc::Receiver<TrayCommand>,
    trigger: tokio::sync::mpsc::Sender<()>,
    stop: tokio::sync::watch::Sender<bool>,
    status: Arc<Mutex<String>>,
    control: std::sync::mpsc::Sender<TrayControl>,
    scheduler_on: Arc<AtomicBool>,
) -> Result<(), Box<dyn std::error::Error>> {
    use tray_icon::menu::{Menu, MenuItem};
    use tray_icon::{TrayIconBuilder, TrayIconEvent};

    let open = MenuItem::new("打开仪表盘", true, None);
    let run_now = MenuItem::new("立即辅种", true, None);
    let pause = MenuItem::new("暂停调度", true, None);
    let resume = MenuItem::new("恢复调度", true, None);
    let quit = MenuItem::new("退出", true, None);
    let menu = Menu::new();
    menu.append(&open)?;
    menu.append(&run_now)?;
    menu.append(&pause)?;
    menu.append(&resume)?;
    menu.append(&quit)?;

    let mut last_scheduler_on = scheduler_on.load(Ordering::Relaxed);
    pause.set_enabled(last_scheduler_on);
    resume.set_enabled(!last_scheduler_on);

    let icon = tray_icon()?;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("ReseedHound RS")
        .with_icon(icon)
        .build()?;
    let mut last_tooltip = String::new();

    loop {
        // tray-icon 的 Windows 后端把点击、右键菜单和 WM_TIMER 都投递到它自己创建的
        // 隐藏窗口；这个线程必须自己泵消息，否则图标能显示，但双击和右键菜单永远
        // 收不到（此前只 try_recv 事件，没有 PeekMessage）。
        pump_thread_messages();

        let enabled = scheduler_on.load(Ordering::Relaxed);
        if enabled != last_scheduler_on {
            pause.set_enabled(enabled);
            resume.set_enabled(!enabled);
            last_scheduler_on = enabled;
        }

        if let Ok(text) = status.lock() {
            if *text != last_tooltip {
                let _ = tray.set_tooltip(Some(text.as_str()));
                last_tooltip = text.clone();
            }
        }

        if let Ok(event) = TrayIconEvent::receiver().try_recv() {
            let opens_window = matches!(
                event,
                TrayIconEvent::Click {
                    button: tray_icon::MouseButton::Left,
                    button_state: tray_icon::MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: tray_icon::MouseButton::Left,
                    ..
                }
            );
            if opens_window {
                crate::window_focus::focus_main_window();
            }
        }

        if let Ok(event) = tray_icon::menu::MenuEvent::receiver().try_recv() {
            if event.id == open.id() {
                crate::window_focus::focus_main_window();
            } else if event.id == run_now.id() {
                let _ = trigger.try_send(());
            } else if event.id == pause.id() {
                let _ = control.send(TrayControl::SetScheduler(false));
            } else if event.id == resume.id() {
                let _ = control.send(TrayControl::SetScheduler(true));
            } else if event.id == quit.id() {
                crate::window_focus::request_exit_and_close();
                let _ = stop.send(true);
                break;
            }
        }
        if let Ok(cmd) = rx.try_recv() {
            match cmd {
                TrayCommand::Quit => {
                    crate::window_focus::request_exit_and_close();
                    let _ = stop.send(true);
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// 在当前托盘线程泵 Windows 消息。
///
/// tray-icon 的 Windows 实现会创建一个隐藏窗口，托盘点击、右键菜单、tooltip 定时器
/// 都以窗口消息形式投递到该窗口；只轮询 `TrayIconEvent::receiver()` 不够，必须把
/// 消息从线程队列取出并 Dispatch，隐藏窗口的 WndProc 才有机会运行。
#[cfg(windows)]
fn pump_thread_messages() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(not(windows))]
fn pump_thread_messages() {}

/// 托盘图标复用应用图标：32px PNG 已随 assets 打包，避免托盘是旧十字、
/// 任务栏是猎犬的两套身份。
fn tray_icon() -> Result<tray_icon::Icon, Box<dyn std::error::Error>> {
    const APP_ICON_PNG: &[u8] = include_bytes!("../assets/app-icon-32.png");
    let image = image::load_from_memory(APP_ICON_PNG)?.to_rgba8();
    let (width, height) = image.dimensions();
    Ok(tray_icon::Icon::from_rgba(image.into_raw(), width, height)?)
}

#[cfg(test)]
mod tests {
    use super::status_text;
    use crate::dashboard::RunState;

    #[test]
    fn status_text_shows_idle_and_last_run() {
        let state = RunState {
            scheduler_on: true,
            last_run: "2026-12-04 07:00 · 成功 3 / 失败 0 / 耗时 12.5s".into(),
            ..RunState::default()
        };
        let text = status_text(&state);
        assert!(text.contains("空闲（定时）"));
        assert!(text.contains("成功 3"));
    }

    #[test]
    fn status_text_shows_progress_and_stays_short() {
        let state = RunState {
            running: true,
            progress_label: "阶段3 添加".into(),
            progress_done: 120,
            progress_total: 400,
            ..RunState::default()
        };
        let text = status_text(&state);
        assert!(text.contains("辅种中"));
        assert!(text.contains("120/400"));
        assert!(text.chars().count() <= 120);
    }

    #[test]
    fn status_text_marks_dry_run_and_running_without_total() {
        let idle = RunState {
            dry_run: true,
            scheduler_on: true,
            ..RunState::default()
        };
        assert!(status_text(&idle).contains("空闲（演练）"));

        let running = RunState {
            running: true,
            scheduler_on: true,
            ..RunState::default()
        };
        assert!(status_text(&running).contains("辅种中（定时）"));
    }

    #[test]
    fn status_text_manual_idle_and_long_last_run_truncation() {
        assert!(status_text(&RunState::default()).contains("空闲（手动）"));

        let state = RunState {
            last_run: "长".repeat(200),
            ..RunState::default()
        };
        let text = status_text(&state);
        assert_eq!(text.chars().count(), 120);
        assert!(text.ends_with("..."));
    }
}
