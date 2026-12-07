//! 仪表盘：紧凑数据条 + 站点明细表 + 日志流（专业工具风）。
//!
//! 视觉原则（去 AI 味）：
//! - 不用 emoji 图标；数据用排版层级表达（数值大、标签小写灰）
//! - 指标不做成 8 张等宽卡片阵列，而是顶栏下的一行内联数据条
//! - 卡片少边框：靠背景明度分层（SURFACE vs BG）
//! - Tab 用下划线激活态而非彩色底块

use std::sync::{Arc, Mutex};

use gpui::*;
use sh_core::cache::RunRecord;

use crate::log_panel::{self, LogPanelState};
use crate::text_input::TextInput;
use crate::theme;
use crate::tray::TrayCommand;

/// GUI 与后台调度共享的运行状态快照。
#[derive(Debug, Clone, Default)]
pub struct RunState {
    /// 定时调度是否启用（配置决定）。
    pub scheduler_on: bool,
    /// 本轮辅种是否正在执行。
    pub running: bool,
    pub cycle: u64,
    pub last_run: String,
    pub mode: String,
    pub total_torrents: u64,
    pub matched_count: u64,
    pub succeeded_count: u64,
    pub failed_count: u64,
    pub dead_count: u64,
    /// 站点明细（最近一轮）。
    pub sites: Vec<sh_engine::scheduler::SiteCycleSummary>,
    pub log_lines: Vec<String>,
    /// 日志追加序号：即使环形缓冲已满（行数不变）也能触发自动滚底。
    pub log_seq: u64,
    /// 演练模式（CLI --dry_run 对应）：只查询不添加种子。
    pub dry_run: bool,
    /// 最近一次工具动作（sync-cookies / check-dead / weekly-report）的结果文本。
    pub action_result: String,
    /// 工具动作是否正在执行。
    pub action_running: bool,
    /// 流水线进度（由日志行驱动，GUI 进度条显示）
    pub progress_label: String,
    pub progress_done: u64,
    pub progress_total: u64,
    /// 本轮站点范围（空 = 全部）。GUI 选择后由调度器 options_provider 注入 `--site`，
    /// 每轮结束由 on_report 清空——只影响下一轮，定时轮次仍跑全部站点。
    pub selected_sites: Vec<String>,
    /// 终止标志：GUI「终止本轮」置位，引擎在批次边界提前收尾。
    pub cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// 最近若干轮摘要（新 → 旧，最多 20 条）。
    pub recent_runs: Vec<RunRecord>,
}

impl RunState {
    /// 取（或建）终止标志：调度器 options_provider 每轮引用同一实例。
    pub fn cancel_flag(&mut self) -> Arc<std::sync::atomic::AtomicBool> {
        self.cancel
            .get_or_insert_with(|| Arc::new(std::sync::atomic::AtomicBool::new(false)))
            .clone()
    }

    pub fn push_log(&mut self, line: String) {
        self.log_lines.push(line);
        if self.log_lines.len() > 400 {
            self.log_lines.remove(0);
        }
        self.log_seq = self.log_seq.wrapping_add(1);
    }
}

/// 主窗口页面路由。
#[derive(Clone, Copy, PartialEq)]
pub enum Page {
    Dashboard,
    History,
    Settings,
}

/// GUI 触发的后台工具动作（对齐 CLI 子命令）。
#[derive(Debug, Clone)]
pub enum GuiAction {
    /// sync-cookies：从 CookieCloud 同步站点 Cookie
    SyncCookies,
    /// check-dead：对照 savept.icu 死亡名单（不落盘，只出建议）
    CheckDead,
    /// weekly-report：生成最近 7 天周报
    WeeklyReport,
}

pub struct Dashboard {
    pub state: Arc<Mutex<RunState>>,
    pub trigger: tokio::sync::mpsc::Sender<()>,
    pub tray: std::sync::mpsc::Sender<TrayCommand>,
    /// 工具动作通道（sync-cookies / check-dead / weekly-report）
    pub actions: tokio::sync::mpsc::Sender<GuiAction>,
    pub page: Page,
    /// 设置页（进入设置页时创建，离开时丢弃——保证每次从磁盘加载最新值）
    pub settings: Option<Entity<crate::settings::SettingsPage>>,
    /// 配置读写中心（设置页用）
    pub config_store: Arc<crate::config_store::ConfigStore>,
    /// 站点选择面板是否展开（本轮站点范围）
    pub picker_open: bool,
    /// 可选站点名（打开面板时从 sites.yaml 加载，仅 enabled 站点）
    pub site_names: Vec<String>,
    /// 日志面板滚动句柄（自动滚到底部）
    pub log_scroll: ScrollHandle,
    /// 上次渲染的日志序号（变化时触达底部）
    pub last_log_seq: u64,
    /// 日志面板显示选项（暂停跟随 / 过滤 / 清空点）
    pub log_panel: LogPanelState,
    /// 日志过滤输入框
    pub log_filter_input: Entity<TextInput>,
}

/// 日志滚动条拖拽载荷：记录轨道/滑块几何，拖动时换算为滚动偏移。
struct LogScrollDrag {
    track_h: f32,
    thumb_h: f32,
    max_offset: f32,
    grab_y: f32,
}

/// 拖拽时跟随鼠标的占位视图（滚动条不需要可见的拖影）。
struct LogScrollGhost;

impl Render for LogScrollGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().w(px(0.)).h(px(0.))
    }
}

impl Dashboard {
    /// 打开/关闭站点范围面板；打开时从磁盘重读启用站点名。
    fn toggle_picker(&mut self, cx: &mut Context<Self>) {
        self.picker_open = !self.picker_open;
        if self.picker_open {
            self.site_names = self
                .config_store
                .load_sites_form()
                .map(|forms| {
                    forms
                        .into_iter()
                        .filter(|form| form.enabled && !form.name.is_empty())
                        .map(|form| form.name)
                        .collect()
                })
                .unwrap_or_default();
        }
        cx.notify();
    }

    /// 切换单个站点的选中态（写入共享 RunState，调度器下轮读取）。
    fn toggle_site(&mut self, name: &str, cx: &mut Context<Self>) {
        if let Ok(mut s) = self.state.lock() {
            match s.selected_sites.iter().position(|n| n == name) {
                Some(idx) => {
                    s.selected_sites.remove(idx);
                }
                None => s.selected_sites.push(name.to_string()),
            }
        }
        cx.notify();
    }

    /// 一次性设置全部站点（全选 / 清空）。
    fn set_all_sites(&mut self, all: bool, cx: &mut Context<Self>) {
        if let Ok(mut s) = self.state.lock() {
            s.selected_sites = if all {
                self.site_names.clone()
            } else {
                Vec::new()
            };
        }
        cx.notify();
    }
}

impl Dashboard {
    /// 请求立即辅种（通道满 1 则忽略，天然防连点）。
    pub fn request_run_now(&self) {
        let _ = self.trigger.try_send(());
    }

    /// 请求执行工具动作（通道满 1 则忽略，防连点）。
    pub fn request_action(&self, action: GuiAction) {
        let _ = self.actions.try_send(action);
    }

    /// 请求终止本轮辅种：置位后引擎在批次边界收尾（已开始的批次会跑完）。
    pub fn request_stop(&mut self, cx: &mut Context<Self>) {
        if let Ok(mut s) = self.state.lock() {
            s.cancel_flag()
                .store(true, std::sync::atomic::Ordering::Relaxed);
            s.push_log("[终止] 已请求终止本轮，将在批次边界收尾…".into());
        }
        cx.notify();
    }

    /// 暂停/恢复日志自动跟随；恢复时立即追到最新一行。
    fn toggle_log_follow(&mut self, cx: &mut Context<Self>) {
        let paused = self.log_panel.toggle_paused();
        if !paused {
            if let Ok(s) = self.state.lock() {
                self.last_log_seq = s.log_seq;
            }
            self.log_scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    /// 清空当前显示：只记录清空点，不删日志文件、不动环形缓冲。
    fn clear_log_view(&mut self, cx: &mut Context<Self>) {
        if let Ok(s) = self.state.lock() {
            self.log_panel.clear(s.log_seq);
        }
        cx.notify();
    }

    /// 导出当前显示（过滤 + 清空后的行）到 `logs/gui-log-时间戳.txt`。
    fn export_log_view(&mut self, cx: &mut Context<Self>) {
        let (lines, log_seq) = match self.state.lock() {
            Ok(s) => (s.log_lines.clone(), s.log_seq),
            Err(_) => return,
        };
        let visible = log_panel::visible_lines(
            &lines,
            log_seq,
            self.log_panel.cleared_after_seq,
            &self.log_panel.filter,
        );
        let path = log_panel::export_path(chrono::Local::now());
        let message = match log_panel::export_lines(&path, &visible) {
            Ok((count, actual_path)) => format!(
                "[日志] 已导出 {count} 行到 {}",
                actual_path.to_string_lossy().replace('\\', "/")
            ),
            Err(error) => format!("[日志] 导出失败：{error}"),
        };
        if let Ok(mut s) = self.state.lock() {
            s.push_log(message);
        }
        cx.notify();
    }

    /// 清空过滤框（按钮用；输入框本身仍支持 Ctrl+A / Backspace）。
    fn clear_log_filter(&mut self, cx: &mut Context<Self>) {
        self.log_filter_input
            .update(cx, |input, cx| input.set_value("", cx));
        cx.notify();
    }

    /// 数据条单元：小灰标签 + 数值（无框无卡，纯排版）。
    fn stat(label: &str, value: String, color: Rgba) -> impl IntoElement + use<> {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(theme::TEXT_FAINT)
                    .child(label.to_string()),
            )
            .child(
                div()
                    .text_lg()
                    .text_color(color)
                    .font_family("Consolas")
                    .child(value),
            )
    }

    /// 顶栏右侧文字按钮（ghost 风格，无底色边框）。
    fn header_button(
        label: &str,
        id: &'static str,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .px_2()
            .py_1()
            .rounded_md()
            .text_sm()
            .text_color(theme::TEXT_DIM)
            .hover(|s| s.cursor_pointer().bg(theme::BTN_GHOST_HOVER))
            .child(label.to_string())
            .on_mouse_down(MouseButton::Left, handler)
            .into_any_element()
    }

    /// 工具动作按钮（文字按钮，语义弱于主操作）。
    fn tool_button(
        label: &str,
        id: &'static str,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .px_2()
            .py_1()
            .rounded_md()
            .text_xs()
            .text_color(theme::TEXT_DIM)
            .hover(|s| s.cursor_pointer().bg(theme::BTN_GHOST_HOVER))
            .child(label.to_string())
            .on_mouse_down(MouseButton::Left, handler)
            .into_any_element()
    }
}

impl Render for Dashboard {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 页面路由：设置页独立渲染
        if self.page == Page::Settings {
            return self.render_settings_entry(cx).into_any_element();
        }
        if self.page == Page::History {
            return self.render_history_entry(cx).into_any_element();
        }

        let s = self.state.lock().unwrap().clone();
        let (status_label, status_color) = theme::status_badge(s.running, s.scheduler_on);
        let running = s.running;
        let dry_run = s.dry_run;
        let action_running = s.action_running;
        let action_result = if s.action_result.is_empty() {
            None
        } else {
            Some(s.action_result.clone())
        };
        let selected_sites = s.selected_sites.clone();
        let picker_open = self.picker_open;
        let site_names = self.site_names.clone();

        // 过滤框内容由输入框持有；输入变化会通知本视图重绘。
        self.log_panel.filter = self.log_filter_input.read(cx).value();
        let log_lines = log_panel::visible_lines(
            &s.log_lines,
            s.log_seq,
            self.log_panel.cleared_after_seq,
            &self.log_panel.filter,
        );
        let log_paused = self.log_panel.paused;
        let log_cleared = self.log_panel.cleared_after_seq.is_some();
        let log_filtering = !self.log_panel.filter_is_empty();
        let log_text = if log_lines.is_empty() {
            if s.log_lines.is_empty() {
                "等待运行…".to_string()
            } else if log_filtering {
                "没有匹配的日志".to_string()
            } else if log_cleared {
                "显示已清空，新日志会继续出现".to_string()
            } else {
                "等待运行…".to_string()
            }
        } else {
            log_lines.join("\n")
        };

        // 日志自动滚到底部：日志序号变化（即使 400 行环形缓冲已满、行数不变）
        // 就请求下一次布局滚到末尾；暂停跟随后不再拽回，手动上滚也不会被拽回。
        if !log_paused && s.log_seq != self.last_log_seq {
            self.last_log_seq = s.log_seq;
            self.log_scroll.scroll_to_bottom();
        }

        // 自绘滚动条几何：gpui 0.2 只预留滚动条宽度，不绘制滑块。
        let log_view_h = f32::from(self.log_scroll.bounds().size.height);
        let log_max = f32::from(self.log_scroll.max_offset().height);
        let log_offset = -f32::from(self.log_scroll.offset().y);
        let track_h = (log_view_h - 12.0).max(0.0);
        let thumb_h = if log_max > 0.5 && track_h > 0.0 {
            (log_view_h * log_view_h / (log_view_h + log_max)).clamp(24.0_f32.min(track_h), track_h)
        } else {
            0.0
        };
        let thumb_top = if log_max > 0.5 && track_h > thumb_h {
            (log_offset / log_max).clamp(0.0, 1.0) * (track_h - thumb_h)
        } else {
            0.0
        };
        let show_scrollbar = log_max > 0.5 && thumb_h > 0.0;

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme::BG)
            .p_5()
            .gap_0()
            // 顶栏：产品名（普通白色字重）+ 状态 + 导航
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .pb_3()
                    .border_b_1()
                    .border_color(theme::DIVIDER)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .text_base()
                                    .text_color(theme::TEXT)
                                    .child("ReseedHound"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div().w(px(6.)).h(px(6.)).rounded_full().bg(status_color),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::TEXT_DIM)
                                            .child(status_label.to_string()),
                                    ),
                            )
                            .children(if dry_run {
                                vec![div()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(theme::YELLOW)
                                    .text_xs()
                                    .text_color(theme::YELLOW)
                                    .child("演练")]
                            } else {
                                vec![]
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .items_center()
                            .child(Self::header_button(
                                "历史",
                                "nav-history",
                                cx.listener(|this, _ev, _w, cx| {
                                    this.page = Page::History;
                                    cx.notify();
                                }),
                            ))
                            .child(Self::header_button(
                                "设置",
                                "nav-settings",
                                cx.listener(|this, _ev, _w, cx| {
                                    this.page = Page::Settings;
                                    cx.notify();
                                }),
                            )),
                    ),
            )
            // 数据条：一行内联指标（无卡片）
            .child(
                div()
                    .flex()
                    .gap_8()
                    .py_3()
                    .child(Self::stat(
                        "种子",
                        s.total_torrents.to_string(),
                        theme::TEXT,
                    ))
                    .child(Self::stat("匹配", s.matched_count.to_string(), theme::TEXT))
                    .child(Self::stat(
                        "成功",
                        s.succeeded_count.to_string(),
                        theme::GREEN,
                    ))
                    .child(Self::stat("失败", s.failed_count.to_string(), theme::RED))
                    .child(Self::stat("死种", s.dead_count.to_string(), theme::YELLOW))
                    .child(Self::stat("轮次", s.cycle.to_string(), theme::TEXT_DIM))
                    .child(Self::stat(
                        "模式",
                        if s.mode.is_empty() {
                            "—".into()
                        } else {
                            s.mode.clone()
                        },
                        theme::TEXT_DIM,
                    ))
                    .child(if s.last_run.is_empty() {
                        Self::stat("上次运行", "—".into(), theme::TEXT_DIM)
                    } else {
                        Self::stat("上次运行", s.last_run.clone(), theme::TEXT_DIM)
                    }),
            )
            // 最近轮次：最多 3 条，和日志/站点明细同屏，不额外占一页
            .child(if s.recent_runs.is_empty() {
                div().into_any_element()
            } else {
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .pb_2()
                    .child(div().text_xs().text_color(theme::TEXT_FAINT).child("最近"))
                    .children(s.recent_runs.iter().take(3).map(|run| {
                        let time = run.started_at.get(5..16).unwrap_or(&run.started_at);
                        let trigger = if run.trigger == "manual" {
                            "手动"
                        } else {
                            "定时"
                        };
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_xs()
                            .text_color(theme::TEXT_DIM)
                            .font_family("Consolas")
                            .child(time.to_string())
                            .child(trigger)
                            .child(format!("成功 {}", run.succeeded))
                            .child(format!("失败 {}", run.failed))
                            .child(format!("{:.1}s", run.duration_secs))
                            .children(if run.error.is_some() {
                                vec![div().text_color(theme::RED).child("异常")]
                            } else {
                                vec![]
                            })
                    }))
                    .into_any_element()
            })
            // 流水线进度条（阶段1/2/3，由日志行驱动）
            .child(if s.progress_total > 0 {
                let frac = (s.progress_done as f32 / s.progress_total.max(1) as f32).min(1.0);
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .py_2()
                    .child(
                        div()
                            .w(px(72.))
                            .text_xs()
                            .text_color(theme::TEXT_DIM)
                            .child(s.progress_label.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .h(px(6.))
                            .rounded_full()
                            .bg(theme::SURFACE)
                            .child(
                                div()
                                    .w(relative(frac))
                                    .h_full()
                                    .rounded_full()
                                    .bg(theme::ACCENT),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::TEXT_DIM)
                            .font_family("Consolas")
                            .child(format!("{}/{}", s.progress_done, s.progress_total)),
                    )
                    .into_any_element()
            } else {
                div().into_any_element()
            })
            // 主区：左站点明细 / 右日志
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    // 站点明细（表式，等宽数字）
                    .child(
                        div()
                            .id("site-list")
                            .w(px(280.))
                            .flex()
                            .flex_col()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme::TEXT_FAINT)
                                    .pb_2()
                                    .child("站点"),
                            )
                            .children(if s.sites.is_empty() {
                                vec![div()
                                    .text_sm()
                                    .text_color(theme::TEXT_FAINT)
                                    .child("首轮辅种后显示")]
                            } else {
                                s.sites
                                    .iter()
                                    .map(|site| {
                                        let (dot, color) = theme::status_dot(
                                            site.failed,
                                            site.succeeded,
                                            site.matched,
                                        );
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .py_1p5()
                                            .border_b_1()
                                            .border_color(theme::DIVIDER)
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(color)
                                                    .child(dot.to_string()),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .text_sm()
                                                    .text_color(theme::TEXT)
                                                    .child(site.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme::TEXT_DIM)
                                                    .font_family("Consolas")
                                                    .child(format!(
                                                        "{}/{}",
                                                        site.succeeded, site.matched
                                                    )),
                                            )
                                            .children(if site.failed > 0 {
                                                vec![div()
                                                    .text_xs()
                                                    .text_color(theme::RED)
                                                    .font_family("Consolas")
                                                    .child(format!("−{}", site.failed))]
                                            } else {
                                                vec![]
                                            })
                                    })
                                    .collect::<Vec<_>>()
                            }),
                    )
                    // 日志面板：工具条（过滤/跟随/清空/导出）+ 终端风内容 + 自绘滚动条
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .pb_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme::TEXT_FAINT)
                                            .child(format!("日志 · {} 行", log_lines.len())),
                                    )
                                    .child(div().w(px(180.)).child(self.log_filter_input.clone()))
                                    .child(Self::tool_button(
                                        if log_paused {
                                            "恢复跟随"
                                        } else {
                                            "暂停跟随"
                                        },
                                        "log-toggle-follow",
                                        cx.listener(|this, _ev, _w, cx| this.toggle_log_follow(cx)),
                                    ))
                                    .child(Self::tool_button(
                                        "清空显示",
                                        "log-clear-view",
                                        cx.listener(|this, _ev, _w, cx| this.clear_log_view(cx)),
                                    ))
                                    .child(Self::tool_button(
                                        "导出",
                                        "log-export",
                                        cx.listener(|this, _ev, _w, cx| this.export_log_view(cx)),
                                    ))
                                    .children(if log_filtering {
                                        vec![Self::tool_button(
                                            "清空过滤",
                                            "log-clear-filter",
                                            cx.listener(|this, _ev, _w, cx| {
                                                this.clear_log_filter(cx)
                                            }),
                                        )]
                                    } else {
                                        vec![]
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .relative()
                                    .on_drag_move(cx.listener(
                                        |this,
                                         event: &DragMoveEvent<LogScrollDrag>,
                                         _window,
                                         cx| {
                                            let Some(drag) = event
                                                .dragged_item()
                                                .downcast_ref::<LogScrollDrag>()
                                            else {
                                                return;
                                            };
                                            // 轨道上下各留 6px；鼠标位置换算成轨道内的相对坐标。
                                            let local_y = f32::from(
                                                event.event.position.y - event.bounds.top(),
                                            ) - 6.0;
                                            let travel = (drag.track_h - drag.thumb_h).max(1.0);
                                            let top = (local_y - drag.grab_y).clamp(0.0, travel);
                                            let ratio = top / travel;
                                            this.log_scroll.set_offset(point(
                                                px(0.),
                                                px(-ratio * drag.max_offset),
                                            ));
                                            cx.notify();
                                        },
                                    ))
                                    .child(
                                        div()
                                            .id("log-panel")
                                            .track_scroll(&self.log_scroll)
                                            .size_full()
                                            .rounded_md()
                                            .bg(theme::INPUT_BG)
                                            .p_3()
                                            .pr_5()
                                            .overflow_y_scroll()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .text_color(theme::TEXT_DIM)
                                                    .font_family("Consolas")
                                                    .line_height(relative(1.6))
                                                    .child(log_text),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("log-scrollbar")
                                            .absolute()
                                            .top(px(6.))
                                            .bottom(px(6.))
                                            .right(px(4.))
                                            .w(px(6.))
                                            .rounded_full()
                                            .bg(if show_scrollbar {
                                                theme::DIVIDER
                                            } else {
                                                theme::TRANSPARENT
                                            })
                                            .children(if show_scrollbar {
                                                vec![div()
                                                    .id("log-scrollbar-thumb")
                                                    .absolute()
                                                    .left(px(0.))
                                                    .top(px(thumb_top))
                                                    .w_full()
                                                    .h(px(thumb_h))
                                                    .rounded_full()
                                                    .bg(theme::TEXT_FAINT)
                                                    .cursor_pointer()
                                                    .hover(|this| this.bg(theme::ACCENT))
                                                    .on_drag(
                                                        LogScrollDrag {
                                                            track_h,
                                                            thumb_h,
                                                            max_offset: log_max,
                                                            grab_y: thumb_h / 2.0,
                                                        },
                                                        |_info, _position, _window, cx| {
                                                            cx.new(|_| LogScrollGhost)
                                                        },
                                                    )]
                                            } else {
                                                vec![]
                                            }),
                                    ),
                            ),
                    ),
            )
            // 站点范围面板（本轮只跑选中站点；每轮结束自动恢复全部）
            .child(if picker_open {
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .pb_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xs().text_color(theme::TEXT_FAINT).child(format!(
                                "站点范围 · 已选 {} / {}（本轮生效，跑完自动恢复全部）",
                                selected_sites.len(),
                                site_names.len()
                            )))
                            .child(
                                div()
                                    .flex()
                                    .gap_1()
                                    .child(Self::tool_button(
                                        "全选",
                                        "site-pick-all",
                                        cx.listener(|this, _ev, _w, cx| {
                                            this.set_all_sites(true, cx)
                                        }),
                                    ))
                                    .child(Self::tool_button(
                                        "清空",
                                        "site-pick-none",
                                        cx.listener(|this, _ev, _w, cx| {
                                            this.set_all_sites(false, cx)
                                        }),
                                    ))
                                    .child(Self::tool_button(
                                        "收起",
                                        "site-pick-close",
                                        cx.listener(|this, _ev, _w, cx| {
                                            this.picker_open = false;
                                            cx.notify();
                                        }),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .id("site-picker")
                            .max_h(px(176.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .children(site_names.iter().enumerate().map(|(idx, name)| {
                                let name = name.clone();
                                let selected = selected_sites.iter().any(|n| n == &name);
                                let toggle_name = name.clone();
                                div()
                                    .id(("site-pick", idx))
                                    .px_2()
                                    .py(px(3.))
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(if selected {
                                        theme::ACCENT
                                    } else {
                                        theme::DIVIDER
                                    })
                                    .bg(if selected {
                                        theme::SURFACE
                                    } else {
                                        theme::INPUT_BG
                                    })
                                    .text_xs()
                                    .text_color(if selected {
                                        theme::TEXT
                                    } else {
                                        theme::TEXT_DIM
                                    })
                                    .hover(|s| s.cursor_pointer())
                                    .child(format!("{} {name}", if selected { "●" } else { "○" }))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _ev, _w, cx| {
                                            this.toggle_site(&toggle_name, cx);
                                        }),
                                    )
                            })),
                    )
                    .into_any_element()
            } else {
                div().into_any_element()
            })
            // 工具动作行 + 结果
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .pt_3()
                    .mt_1()
                    .border_t_1()
                    .border_color(theme::DIVIDER)
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .items_center()
                            .child(Self::tool_button(
                                &if selected_sites.is_empty() {
                                    "站点范围 · 全部".to_string()
                                } else {
                                    format!("站点范围 · 已选 {} 个", selected_sites.len())
                                },
                                "act-site-scope",
                                cx.listener(|this, _ev, _w, cx| this.toggle_picker(cx)),
                            ))
                            .child(Self::tool_button(
                                "同步 Cookie",
                                "act-sync-cookies",
                                cx.listener(|this, _ev, _w, _cx| {
                                    this.request_action(GuiAction::SyncCookies);
                                }),
                            ))
                            .child(Self::tool_button(
                                "死站检测",
                                "act-check-dead",
                                cx.listener(|this, _ev, _w, _cx| {
                                    this.request_action(GuiAction::CheckDead);
                                }),
                            ))
                            .child(Self::tool_button(
                                "生成周报",
                                "act-weekly-report",
                                cx.listener(|this, _ev, _w, _cx| {
                                    this.request_action(GuiAction::WeeklyReport);
                                }),
                            ))
                            .child(
                                div()
                                    .id("dry-run-toggle")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .text_xs()
                                    .text_color(if dry_run {
                                        theme::YELLOW
                                    } else {
                                        theme::TEXT_DIM
                                    })
                                    .hover(|s| s.cursor_pointer().bg(theme::BTN_GHOST_HOVER))
                                    .child(if dry_run {
                                        "演练模式 · 开"
                                    } else {
                                        "演练模式 · 关"
                                    })
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _ev, _w, cx| {
                                            if let Ok(mut s) = this.state.lock() {
                                                s.dry_run = !s.dry_run;
                                                let now_dry = s.dry_run;
                                                s.push_log(if now_dry {
                                                    "[演练模式] 已开启：只查询站点，不添加种子"
                                                        .into()
                                                } else {
                                                    "[演练模式] 已关闭".into()
                                                });
                                            }
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(if action_running {
                                div()
                                    .text_xs()
                                    .text_color(theme::TEXT_FAINT)
                                    .child("执行中…")
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }),
                    )
                    .children(action_result.map(|text| {
                        div()
                            .id("action-result")
                            .max_h(px(160.))
                            .overflow_y_scroll()
                            .p_3()
                            .rounded_md()
                            .bg(theme::INPUT_BG)
                            .text_xs()
                            .text_color(theme::TEXT_DIM)
                            .font_family("Consolas")
                            .line_height(relative(1.4))
                            .child(text)
                    })),
            )
            // 底部操作
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_2()
                    .pt_3()
                    .child(
                        div()
                            .id("quit-btn")
                            .px_3()
                            .py_1p5()
                            .rounded_md()
                            .text_sm()
                            .text_color(theme::TEXT_FAINT)
                            .hover(|s| {
                                s.cursor_pointer()
                                    .text_color(theme::RED)
                                    .bg(theme::BTN_GHOST_HOVER)
                            })
                            .child("退出")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _window, _cx| {
                                    let _ = this.tray.send(TrayCommand::Quit);
                                }),
                            ),
                    )
                    .children(if s.running {
                        vec![div()
                            .id("stop-btn")
                            .px_4()
                            .py_1p5()
                            .rounded_md()
                            .border_1()
                            .border_color(theme::RED)
                            .text_color(theme::RED)
                            .text_sm()
                            .hover(|s| s.cursor_pointer().bg(theme::BTN_GHOST_HOVER))
                            .child("终止本轮")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _window, cx| {
                                    this.request_stop(cx);
                                }),
                            )]
                    } else {
                        vec![]
                    })
                    .child(
                        div()
                            .id("run-now-btn")
                            .px_4()
                            .py_1p5()
                            .rounded_md()
                            .bg(if s.running {
                                theme::DISABLED
                            } else {
                                theme::BTN_PRIMARY
                            })
                            .text_color(theme::TEXT_ON_PRIMARY)
                            .text_sm()
                            .hover(move |s| {
                                if running {
                                    s
                                } else {
                                    s.cursor_pointer().bg(theme::BTN_PRIMARY_HOVER)
                                }
                            })
                            .child(if s.running {
                                "辅种运行中…".to_string()
                            } else {
                                "立即辅种".to_string()
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _ev, _window, _cx| {
                                    this.request_run_now();
                                }),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Dashboard {
    /// 设置页入口：每次进入都从磁盘重建 SettingsPage（配置以磁盘为准，
    /// 避免向导/外部修改后显示陈旧值），保存走行级写回。
    /// 运行历史页：只读最近 20 轮，字段与 run_history / 仪表盘“最近”一致。
    fn render_history_entry(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let runs = self
            .state
            .lock()
            .map(|s| s.recent_runs.clone())
            .unwrap_or_default();

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme::BG)
            .p_5()
            .gap_0()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .pb_3()
                    .border_b_1()
                    .border_color(theme::DIVIDER)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(Self::header_button(
                                "←",
                                "nav-back-history",
                                cx.listener(|this, _ev, _w, cx| {
                                    this.page = Page::Dashboard;
                                    cx.notify();
                                }),
                            ))
                            .child(div().text_base().text_color(theme::TEXT).child("运行历史")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::TEXT_FAINT)
                            .child(format!("最近 {} 轮（最多保留 200 轮）", runs.len())),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .pt_3()
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .pb_2()
                            .text_xs()
                            .text_color(theme::TEXT_FAINT)
                            .child(div().w(px(148.)).child("开始"))
                            .child(div().w(px(36.)).child("触发"))
                            .child(div().w(px(88.)).child("模式"))
                            .child(div().w(px(36.)).child("演练"))
                            .child(div().w(px(180.)).child("种子 / 匹配 / 成功 / 失败 / 死种"))
                            .child(div().w(px(56.)).child("耗时"))
                            .child("备注"),
                    )
                    .child(if runs.is_empty() {
                        div()
                            .text_sm()
                            .text_color(theme::TEXT_FAINT)
                            .child("还没有运行记录；完成一轮辅种后写入")
                            .into_any_element()
                    } else {
                        div()
                            .id("run-history-list")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .children(runs.iter().map(|run| {
                                let trigger = if run.trigger == "manual" {
                                    "手动"
                                } else {
                                    "定时"
                                };
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .py_2()
                                    .border_b_1()
                                    .border_color(theme::DIVIDER)
                                    .text_xs()
                                    .text_color(theme::TEXT_DIM)
                                    .font_family("Consolas")
                                    .child(div().w(px(148.)).child(run.started_at.clone()))
                                    .child(div().w(px(36.)).child(trigger))
                                    .child(div().w(px(88.)).child(run.mode.clone()))
                                    .child(
                                        div()
                                            .w(px(36.))
                                            .text_color(if run.dry_run {
                                                theme::YELLOW
                                            } else {
                                                theme::TEXT_FAINT
                                            })
                                            .child(if run.dry_run { "是" } else { "—" }),
                                    )
                                    .child(div().w(px(180.)).child(format!(
                                        "{} / {} / {} / {} / {}",
                                        run.total_torrents,
                                        run.matched,
                                        run.succeeded,
                                        run.failed,
                                        run.dead
                                    )))
                                    .child(
                                        div()
                                            .w(px(56.))
                                            .child(format!("{:.1}s", run.duration_secs)),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_color(if run.error.is_some() {
                                                theme::RED
                                            } else {
                                                theme::TEXT_FAINT
                                            })
                                            .child(
                                                run.error
                                                    .clone()
                                                    .unwrap_or_else(|| "—".to_string()),
                                            ),
                                    )
                            }))
                            .into_any_element()
                    }),
            )
    }

    fn render_settings_entry(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        if self.settings.is_none() {
            let store = self.config_store.clone();
            self.settings = Some(cx.new(|cx| crate::settings::SettingsPage::new(store, cx)));
        }
        let settings = self.settings.clone().unwrap();

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(theme::BG)
            .p_5()
            .gap_0()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .pb_3()
                    .border_b_1()
                    .border_color(theme::DIVIDER)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(Self::header_button(
                                "←",
                                "nav-back-dash",
                                cx.listener(|this, _ev, _w, cx| {
                                    this.page = Page::Dashboard;
                                    this.settings = None; // 离开时丢弃，下次进入重新从磁盘加载
                                    cx.notify();
                                }),
                            ))
                            .child(div().text_base().text_color(theme::TEXT).child("设置")),
                    ),
            )
            .child(
                // flex_1 + min_h_0：给 SettingsPage 一个可解析的弹性约束
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .pt_4()
                    .child(settings),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use gpui::{point, px, size, AppContext, ScrollHandle, TestAppContext};
    use sh_core::cache::RunRecord;
    use sh_engine::scheduler::SiteCycleSummary;

    use super::{Dashboard, GuiAction, Page, RunState};
    use crate::config_store::ConfigStore;
    use crate::log_panel::LogPanelState;
    use crate::text_input::TextInput;

    fn temp_config_store(tag: &str) -> (Arc<ConfigStore>, std::path::PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("sh_dash_{tag}_{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.yaml");
        let sites = dir.join("sites.yaml");
        std::fs::write(
            &config,
            "downloader:\n  type: qbittorrent\n  host: 127.0.0.1\n  port: 8080\nglobal:\n  concurrency: 20\n  batch_size: 100\n  mode: pieces_hash\n",
        )
        .unwrap();
        std::fs::write(
            &sites,
            "sites:\n  - name: 测试站\n    url: https://example.test\n    passkey: abc\n    enabled: true\n  - name: 停用站\n    url: https://off.test\n    passkey: x\n    enabled: false\n",
        )
        .unwrap();
        (Arc::new(ConfigStore::new(&config, &sites)), dir)
    }

    #[test]
    fn log_seq_keeps_advancing_after_ring_buffer_is_full() {
        let mut state = RunState::default();
        for index in 0..450 {
            state.push_log(format!("line {index}"));
        }
        assert_eq!(state.log_lines.len(), 400);
        assert_eq!(state.log_seq, 450);
        assert_eq!(state.log_lines.last().map(String::as_str), Some("line 449"));
    }

    #[test]
    fn ring_buffer_keeps_exactly_400_lines_at_boundary() {
        let mut state = RunState::default();
        for index in 0..400 {
            state.push_log(format!("line {index}"));
        }
        assert_eq!(state.log_lines.len(), 400);
        assert_eq!(state.log_lines.first().map(String::as_str), Some("line 0"));

        state.push_log("line 400".into());
        assert_eq!(state.log_lines.len(), 400);
        assert_eq!(state.log_lines.first().map(String::as_str), Some("line 1"));
        assert_eq!(state.log_lines.last().map(String::as_str), Some("line 400"));
    }

    #[test]
    fn cancel_flag_reuses_the_same_atomic() {
        let mut state = RunState::default();
        let first = state.cancel_flag();
        let second = state.cancel_flag();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        assert!(!first.load(std::sync::atomic::Ordering::SeqCst));

        first.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(state
            .cancel_flag()
            .load(std::sync::atomic::Ordering::SeqCst));
    }

    #[gpui::test]
    fn dashboard_renders_pages_and_handles_site_and_log_actions(cx: &mut TestAppContext) {
        let (store, dir) = temp_config_store("render");
        let cx = cx.add_empty_window();

        let record = RunRecord {
            started_at: "2026-12-07 20:00:00".into(),
            finished_at: "20:31:00".into(),
            trigger: "manual".into(),
            mode: "copy".into(),
            total_torrents: 42_608,
            matched: 524,
            succeeded: 42,
            failed: 33,
            dead: 118,
            duration_secs: 1_849.0,
            ..RunRecord::default()
        };

        let state = RunState {
            scheduler_on: true,
            total_torrents: 42_608,
            matched_count: 524,
            succeeded_count: 42,
            failed_count: 33,
            dead_count: 118,
            mode: "copy".into(),
            last_run: "2026-12-07 20:31:00".into(),
            sites: vec![SiteCycleSummary {
                name: "测试站".into(),
                matched: 12,
                succeeded: 8,
                failed: 1,
            }],
            log_lines: vec!["[阶段1] 开始".into(), "[阶段2] 完成".into()],
            log_seq: 2,
            recent_runs: vec![record],
            ..RunState::default()
        };
        let state = Arc::new(Mutex::new(state));
        let (trigger, mut trigger_rx) = tokio::sync::mpsc::channel(1);
        let (actions, mut actions_rx) = tokio::sync::mpsc::channel(1);
        let (tray, _tray_rx) = std::sync::mpsc::channel();

        let dashboard = cx.new(|cx| Dashboard {
            state: state.clone(),
            trigger,
            tray,
            actions,
            page: Page::Dashboard,
            settings: None,
            config_store: store,
            picker_open: false,
            site_names: Vec::new(),
            log_scroll: ScrollHandle::new(),
            last_log_seq: 0,
            log_panel: LogPanelState::default(),
            log_filter_input: cx.new(|cx| TextInput::new(cx, "过滤日志", "", false)),
        });
        let bounds = size(px(1280.), px(800.));

        for page in [Page::Dashboard, Page::History, Page::Settings] {
            dashboard.update(cx, |dashboard, cx| {
                dashboard.page = page;
                cx.notify();
            });
            cx.draw(point(px(0.), px(0.)), bounds, |_, _| dashboard.clone());
        }

        dashboard.update(cx, |dashboard, cx| {
            dashboard.toggle_picker(cx);
            assert!(dashboard.picker_open);
            assert_eq!(dashboard.site_names, vec!["测试站".to_string()]);

            dashboard.toggle_site("测试站", cx);
            dashboard.toggle_site("另一个站", cx);
            assert_eq!(
                state.lock().unwrap().selected_sites,
                vec!["测试站".to_string(), "另一个站".to_string()]
            );

            dashboard.set_all_sites(true, cx);
            assert_eq!(
                state.lock().unwrap().selected_sites,
                vec!["测试站".to_string()]
            );
            dashboard.set_all_sites(false, cx);
            assert!(state.lock().unwrap().selected_sites.is_empty());

            dashboard.request_stop(cx);
            assert!(state.lock().unwrap().cancel.is_some());

            dashboard.toggle_log_follow(cx);
            assert!(dashboard.log_panel.paused);
            dashboard.toggle_log_follow(cx);
            assert!(!dashboard.log_panel.paused);

            dashboard.clear_log_view(cx);
            assert!(dashboard.log_panel.cleared_after_seq.is_some());

            dashboard.request_run_now();
            dashboard.request_action(GuiAction::SyncCookies);
        });

        assert!(trigger_rx.try_recv().is_ok());
        assert!(matches!(actions_rx.try_recv(), Ok(GuiAction::SyncCookies)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
