//! Windows 系统托盘：图标 + 右键菜单（打开仪表盘 / 立即辅种 / 退出）。
//!
//! 独立线程跑 Windows 消息泵（tray-icon 后端要求），事件经 mpsc 回主进程。
//! “退出”会先给主窗口发 WM_CLOSE 并置退出标志，让 GPUI 正常走关窗/退出流程；
//! 直接点窗口关闭按钮则只隐藏到托盘（见 window_focus.rs）。

use std::time::Duration;

#[derive(Clone)]
pub enum TrayCommand {
    Quit,
}

/// 托盘主循环：阻塞直到收到退出。
pub fn run_tray(
    rx: std::sync::mpsc::Receiver<TrayCommand>,
    trigger: tokio::sync::mpsc::Sender<()>,
    stop: tokio::sync::watch::Sender<bool>,
) -> Result<(), Box<dyn std::error::Error>> {
    use tray_icon::menu::{Menu, MenuItem};
    use tray_icon::TrayIconBuilder;

    let open = MenuItem::new("打开仪表盘", true, None);
    let run_now = MenuItem::new("立即辅种", true, None);
    let quit = MenuItem::new("退出", true, None);
    let menu = Menu::new();
    menu.append(&open)?;
    menu.append(&run_now)?;
    menu.append(&quit)?;

    let icon = tray_icon()?;
    let _tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("ReseedHound RS - 辅种引擎")
        .with_icon(icon)
        .build()?;

    loop {
        if let Ok(event) = tray_icon::menu::MenuEvent::receiver().try_recv() {
            if event.id == open.id() {
                crate::window_focus::focus_main_window();
            } else if event.id == run_now.id() {
                let _ = trigger.try_send(());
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

/// 托盘图标复用应用图标：32px PNG 已随 assets 打包，避免托盘是旧十字、
/// 任务栏是猎犬的两套身份。
fn tray_icon() -> Result<tray_icon::Icon, Box<dyn std::error::Error>> {
    const APP_ICON_PNG: &[u8] = include_bytes!("../assets/app-icon-32.png");
    let image = image::load_from_memory(APP_ICON_PNG)?.to_rgba8();
    let (width, height) = image.dimensions();
    Ok(tray_icon::Icon::from_rgba(image.into_raw(), width, height)?)
}
