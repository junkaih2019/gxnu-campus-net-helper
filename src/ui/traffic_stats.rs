//! 设置中心「历史流量」多维统计与交互图表视图：
//! - 支持 **按月 / 按日 / 按时** 三级时间粒度切换，并支持点击柱状图从「月 → 日 → 时」逐级下钻与面包屑返回；
//! - 支持 **按终端 IP 筛选**（下拉选择已知终端、按 IP/备注关键字实时过滤、点击底部终端排行行一键单选/取消）；
//! - 纯 `egui::Painter` 绘制抗锯齿上下行堆叠柱状图、自适应整刻度网格与多维悬停详情卡片，筛选未变时零每帧堆分配。

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::Path;

use chrono::{Datelike, Local, NaiveDate, TimeZone};
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2,
};

use crate::models::{LocalNicDay, OnlineDevice, SelfServiceState, Settings};
use crate::self_service;
use crate::traffic::TrafficTracker;
use crate::traffic_history::{
    self, AccountTrafficArchive, DayWindow, HourSpanBlock, HourWindow, IpTrafficRank,
    StatsDataSource, StatsGranularity, TrafficBucket, TrafficStatsQuery, TrafficStatsReport,
    DEFAULT_SYNC_MONTHS, MAX_RETENTION_MONTHS,
};
use crate::ui::charts::{format_duration_short, format_mb_compact};
use crate::ui::icons::{self, Icon};
use crate::ui::settings::{group_card, row_divider, styled_text_box};
use crate::ui::theme::{
    body_text, bold_text, lerp_color, with_alpha, Palette, ThemeMode, RADIUS_SM,
};
use crate::ui::widgets::{badge, icon_button, secondary_button, segmented_control};

#[derive(Default)]
pub struct TrafficStatsActions {
    /// `(account_id, months, force)`：通知守护进程回溯同步指定月数的历史账单。
    pub sync_history: Option<(String, u8, bool)>,
}

pub struct TrafficStatsState {
    pub selected_account_id: String,
    pub query: TrafficStatsQuery,
    pub request_ip_focus: bool,
    pub ip_picker_open: bool,
    pub ip_picker_anchor: Option<Rect>,
    pub ip_picker_just_clicked: bool,
    pub account_picker_open: bool,
    pub account_picker_anchor: Option<Rect>,
    pub account_picker_just_clicked: bool,
    pub date_picker_open: bool,
    pub date_picker_anchor: Option<Rect>,
    pub date_picker_just_clicked: bool,
    pub picker_year: i32,
    pub picker_month: u32,
    /// 记录从「每月」下钻到「每天」或从「每天」下钻到「每小时」的来源，支持一键返回上级视图。
    pub drill_parent: Option<StatsGranularity>,

    // ── 按需磁盘与聚合缓存（保证界面平时 0 磁盘 I/O、0 每帧重算分配）──
    loaded_account_key: String,
    loaded_local_key: String,
    loaded_rev: u64,
    loaded_nic_slot: i64,
    archive: Option<AccountTrafficArchive>,
    local_nic_days: Vec<LocalNicDay>,
    cached_eval_hash: u64,
    cached_report: TrafficStatsReport,
    cached_cal_hash: u64,
    cached_cal_day_kb: [f64; 32],
    cached_cal_month_kb: [f64; 13],
    auto_synced_span_by_key: HashMap<String, u8>,
}

impl Default for TrafficStatsState {
    fn default() -> Self {
        let today = Local::now().date_naive();
        Self {
            selected_account_id: String::new(),
            query: TrafficStatsQuery {
                granularity: StatsGranularity::Day,
                month_span: DEFAULT_SYNC_MONTHS as usize,
                // 默认展示当前自然月每天的流量，与校园网自然月账单及主页月流量直接对齐
                day_window: DayWindow::CalendarMonth {
                    year: today.year(),
                    month: today.month(),
                },
                // 按小时默认展示今天 00:00–24:00
                hour_window: HourWindow::CalendarDay(today),
                ip_filter: String::new(),
            },
            request_ip_focus: false,
            ip_picker_open: false,
            ip_picker_anchor: None,
            ip_picker_just_clicked: false,
            account_picker_open: false,
            account_picker_anchor: None,
            account_picker_just_clicked: false,
            date_picker_open: false,
            date_picker_anchor: None,
            date_picker_just_clicked: false,
            picker_year: today.year(),
            picker_month: today.month(),
            drill_parent: None,
            loaded_account_key: String::new(),
            loaded_local_key: String::new(),
            loaded_rev: u64::MAX,
            loaded_nic_slot: -1,
            archive: None,
            local_nic_days: Vec::new(),
            cached_eval_hash: 0,
            cached_report: TrafficStatsReport {
                period_title: format!("{}年{:02}月（本月）· 每天流量", today.year(), today.month()),
                ..Default::default()
            },
            cached_cal_hash: 0,
            cached_cal_day_kb: [0.0; 32],
            cached_cal_month_kb: [0.0; 13],
            auto_synced_span_by_key: HashMap::new(),
        }
    }
}

impl TrafficStatsState {
    pub fn close_popovers(&mut self) {
        self.ip_picker_open = false;
        self.account_picker_open = false;
        self.date_picker_open = false;
    }

    fn ensure_loaded(
        &mut self,
        app_dir: &Path,
        account_key: &str,
        student_id: &str,
        history_rev: u64,
        now_unix: i64,
    ) {
        let local_key = crate::traffic::account_key_of(student_id);
        let nic_slot = now_unix / 15;
        let need_archive = self.loaded_account_key != account_key || self.loaded_rev != history_rev;
        let need_nic =
            need_archive || self.loaded_local_key != local_key || self.loaded_nic_slot != nic_slot;
        if !need_archive && !need_nic {
            return;
        }
        if need_archive {
            self.loaded_account_key = account_key.to_string();
            self.loaded_rev = history_rev;
            self.archive = traffic_history::load_account_archive(app_dir, account_key);
        }
        if need_nic {
            self.loaded_local_key = local_key.clone();
            self.loaded_nic_slot = nic_slot;
            self.local_nic_days = TrafficTracker::read_local_history(app_dir, &local_key);
        }
        self.cached_eval_hash = 0;
        self.cached_cal_hash = 0;
    }
}

/// 去重列出已保存的不同学号代表账号 `(account_id, student_id, display_label)`。
fn unique_student_accounts(saved: &Settings) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    // 优先保证当前活跃学号排在首位
    if let Some(active) = saved.active_account() {
        let sid = active.student_id.trim();
        if !sid.is_empty() {
            let label = if active.remark.trim().is_empty() {
                active.masked_student_id()
            } else {
                format!("{} ({})", active.remark.trim(), active.masked_student_id())
            };
            out.push((active.id.clone(), sid.to_string(), label));
        }
    }
    for acc in &saved.accounts {
        let sid = acc.student_id.trim();
        if sid.is_empty() || out.iter().any(|(_, existing_sid, _)| existing_sid == sid) {
            continue;
        }
        let label = if acc.remark.trim().is_empty() {
            acc.masked_student_id()
        } else {
            format!("{} ({})", acc.remark.trim(), acc.masked_student_id())
        };
        out.push((acc.id.clone(), sid.to_string(), label));
    }
    if out.is_empty() && !saved.student_id.trim().is_empty() {
        let sid = saved.student_id.trim().to_string();
        out.push((
            saved.active_account_id.clone(),
            sid.clone(),
            crate::models::mask_student_id(&sid),
        ));
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn draw_traffic_stats_page(
    ui: &mut egui::Ui,
    p: &Palette,
    state: &mut TrafficStatsState,
    saved: &Settings,
    account_creds: &HashMap<String, bool>,
    self_service: &SelfServiceState,
    local_campus_ip: &str,
    vps_remarks: &HashMap<String, String>,
    app_dir: &Path,
) -> TrafficStatsActions {
    let mut actions = TrafficStatsActions::default();
    state.ip_picker_just_clicked = false;
    state.account_picker_just_clicked = false;
    state.date_picker_just_clicked = false;

    let accounts = unique_student_accounts(saved);
    let (target_acc_id, target_sid, target_acc_label) = accounts
        .iter()
        .find(|(id, _, _)| {
            !state.selected_account_id.is_empty() && id == &state.selected_account_id
        })
        .cloned()
        .or_else(|| accounts.first().cloned())
        .unwrap_or_default();
    if state.selected_account_id != target_acc_id {
        state.selected_account_id = target_acc_id.clone();
    }

    let now_dt = Local::now();
    let now_unix = now_dt.timestamp();
    let today = now_dt.date_naive();

    let acct_key = self_service::account_fingerprint(&target_sid);
    state.ensure_loaded(
        app_dir,
        &acct_key,
        &target_sid,
        self_service.history_rev,
        now_unix,
    );

    // 首次进入本页（或切换到 12 个月跨度）时，若仍有未封存的历史自然月且账号具备凭据，自动静默回溯同步一次
    let desired_months =
        (state.query.month_span as u8).clamp(DEFAULT_SYNC_MONTHS, MAX_RETENTION_MONTHS as u8);
    let has_cred = !target_sid.is_empty()
        && (account_creds.get(&target_acc_id).copied().unwrap_or(false)
            || saved
                .reusable_cred_account_id(&target_sid, |id| {
                    account_creds.get(id).copied().unwrap_or(false)
                })
                .is_some());
    if has_cred && !self_service.history_syncing && !acct_key.is_empty() {
        let prev_span = state
            .auto_synced_span_by_key
            .get(&acct_key)
            .copied()
            .unwrap_or(0);
        let need_backfill = state
            .archive
            .as_ref()
            .is_none_or(|a| a.has_unsynced_past_months(today, desired_months as usize));
        if prev_span < desired_months && need_backfill {
            state
                .auto_synced_span_by_key
                .insert(acct_key.clone(), desired_months);
            let sync_acc_id = saved
                .reusable_cred_account_id(&target_sid, |id| {
                    account_creds.get(id).copied().unwrap_or(false)
                })
                .map(str::to_string)
                .unwrap_or_else(|| target_acc_id.clone());
            actions.sync_history = Some((sync_acc_id, desired_months, false));
        }
    }

    // 匹配同一学号时的实时在线终端列表
    let empty_online = Vec::new();
    let online_devices = self_service
        .data
        .as_ref()
        .filter(|d| !acct_key.is_empty() && d.account_key == acct_key)
        .map(|d| d.online_devices.as_slice())
        .unwrap_or(&empty_online);

    // 仅当查询维度、归档代数、分钟刻度或在线终端列表变化时重算聚合报告（保证 60fps 悬停滑动时 0 重算分配）
    let eval_hash = {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        acct_key.hash(&mut h);
        state.loaded_rev.hash(&mut h);
        state.loaded_nic_slot.hash(&mut h);
        state.query.hash(&mut h);
        (now_unix / 15).hash(&mut h);
        local_campus_ip.hash(&mut h);
        online_devices.len().hash(&mut h);
        for d in online_devices {
            d.ip.hash(&mut h);
            d.campus_flow_kb.hash(&mut h);
        }
        vps_remarks.len().hash(&mut h);
        h.finish()
    };
    if state.cached_eval_hash != eval_hash {
        state.cached_report = traffic_history::evaluate_stats(
            state.archive.as_ref(),
            online_devices,
            vps_remarks,
            local_campus_ip,
            &state.local_nic_days,
            &state.query,
            now_unix,
        );
        state.cached_eval_hash = eval_hash;
    }

    // ── 1. 顶部标题与同步控制栏 ───────────────────────────────────────────
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 28.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 7.0;
            ui.label(bold_text("历史流量统计", 15.0, p.text));

            let (b_lbl, b_fg, b_bg, b_bd, b_tip) = if self_service.history_syncing {
                (
                    "同步中…".to_string(),
                    p.accent,
                    p.accent_soft,
                    p.accent_border,
                    if self_service.history_message.is_empty() {
                        "正在向校园网自助服务拉取多月账单明细".to_string()
                    } else {
                        self_service.history_message.clone()
                    },
                )
            } else {
                match state.cached_report.source {
                    StatsDataSource::SelfServiceArchive => (
                        format!(
                            "已归档 {} 个月",
                            state.cached_report.synced_month_count.max(1)
                        ),
                        p.ok,
                        p.ok_soft,
                        p.ok_border,
                        state
                            .cached_report
                            .last_synced_unix
                            .and_then(|ts| Local.timestamp_opt(ts, 0).single())
                            .map(|dt| {
                                format!(
                                    "数据源自校园网自助服务账单明细（上次同步 {}）",
                                    dt.format("%m-%d %H:%M")
                                )
                            })
                            .unwrap_or_else(|| "数据源自校园网自助服务账单明细".to_string()),
                    ),
                    StatsDataSource::LocalNicFallback => (
                        "本机网卡参考".to_string(),
                        p.warn,
                        p.warn_soft,
                        p.warn_border,
                        "尚未拉取到校园网自助服务账单，当前降级展示本机物理网卡逐日历史"
                            .to_string(),
                    ),
                    StatsDataSource::Empty => (
                        "暂无记录".to_string(),
                        p.neutral,
                        p.neutral_soft,
                        p.neutral_border,
                        "连入师大校园内网后点击右侧「同步账单」即可拉取历史各终端流量".to_string(),
                    ),
                }
            };
            badge(ui, b_fg, b_bg, b_bd, &b_lbl).on_hover_text(b_tip);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let sync_enabled = !self_service.history_syncing && has_cred;
                let btn_resp = ui
                    .add_enabled_ui(sync_enabled, |ui| {
                        secondary_button(
                            ui,
                            p,
                            Some(Icon::Refresh),
                            if self_service.history_syncing {
                                "同步中…"
                            } else {
                                "同步账单"
                            },
                        )
                    })
                    .inner
                    .on_hover_text(if !has_cred {
                        "请先在「校园网账号」中添加并保存账号密码"
                    } else {
                        "立即连接 172.16.4.2 自助服务同步近期与历史月份上网明细"
                    });
                if btn_resp.clicked() {
                    let sync_acc_id = saved
                        .reusable_cred_account_id(&target_sid, |id| {
                            account_creds.get(id).copied().unwrap_or(false)
                        })
                        .map(str::to_string)
                        .unwrap_or_else(|| target_acc_id.clone());
                    actions.sync_history = Some((sync_acc_id, desired_months, true));
                }

                if accounts.len() > 1 {
                    let (rect, resp) = draw_dropdown_pill(
                        ui,
                        p,
                        Icon::User,
                        &target_acc_label,
                        state.account_picker_open,
                        152.0,
                    );
                    state.account_picker_anchor = Some(rect);
                    if resp
                        .on_hover_text("切换查看其他已保存学号的历史流量")
                        .clicked()
                    {
                        state.account_picker_just_clicked = true;
                        state.ip_picker_open = false;
                        state.date_picker_open = false;
                        state.account_picker_open = !state.account_picker_open;
                    }
                }
            });
        },
    );

    ui.add_space(2.0);
    let sub_line = if self_service.history_syncing && !self_service.history_message.is_empty() {
        (self_service.history_message.as_str(), p.accent)
    } else if !self_service.history_message.is_empty() {
        (self_service.history_message.as_str(), p.warn)
    } else if !online_devices.is_empty() {
        (
            "汇总当前学号下所有设备的上下行流量（本机实时更新，其他设备在下线或分段出账后计入）。",
            p.text_muted,
        )
    } else {
        (
            "支持按每月、每天、每小时查看全账号流量，可按终端 IP 筛选；点击某月或某天柱子可展开细看。",
            p.text_muted,
        )
    };
    ui.label(body_text(sub_line.0, 11.2, sub_line.1));
    ui.add_space(10.0);

    // ── 2. 统计粒度、时间窗口与 IP 筛选控制卡 ────────────────────────────
    group_card(ui, p, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;

        // 第一行：每月 / 每天 / 每小时 + 右侧单一清晰的日历时期翻页器
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 28.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let mut gran_idx = state.query.granularity.index();
                if segmented_control(
                    ui,
                    p,
                    "traffic_hist_gran_seg",
                    &mut gran_idx,
                    &["每月", "每天", "每小时"],
                ) {
                    let next_gran = StatsGranularity::from_index(gran_idx);
                    state.query.granularity = next_gran;
                    state.drill_parent = None;
                    state.date_picker_open = false;
                    if next_gran == StatsGranularity::Day
                        && matches!(state.query.day_window, DayWindow::Last30Days)
                    {
                        state.query.day_window = DayWindow::CalendarMonth {
                            year: today.year(),
                            month: today.month(),
                        };
                    } else if next_gran == StatsGranularity::Hour
                        && matches!(state.query.hour_window, HourWindow::Last24Hours)
                    {
                        state.query.hour_window = HourWindow::CalendarDay(today);
                    }
                }

                if let Some(parent) = state.drill_parent {
                    let back_lbl = match parent {
                        StatsGranularity::Month => "返回每月",
                        StatsGranularity::Day => "返回每天",
                        StatsGranularity::Hour => "返回上级",
                    };
                    if draw_mini_chip_btn(ui, p, Some(Icon::ArrowLeft), back_lbl, false)
                        .on_hover_text("回到上一层时间范围")
                        .clicked()
                    {
                        state.query.granularity = parent;
                        state.drill_parent = if parent == StatsGranularity::Day {
                            Some(StatsGranularity::Month)
                        } else {
                            None
                        };
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    draw_period_navigator(ui, p, state, today);
                });
            },
        );

        row_divider(ui, p);

        // 第二行：按终端 IP 筛选（全部终端按钮 + 终端下拉选择 + 输入框关键字过滤）
        let row_w = ui.available_width();
        ui.allocate_ui_with_layout(
            Vec2::new(row_w, 30.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let all_active = state.query.ip_filter.trim().is_empty();
                let known_cnt = state.cached_report.all_known_ips.len();
                let all_lbl = if known_cnt > 0 {
                    format!("全部终端 ({known_cnt})")
                } else {
                    "全部终端".to_string()
                };
                if draw_mini_chip_btn(ui, p, None, &all_lbl, all_active)
                    .on_hover_text("汇总展示当前账号下所有终端 IP 的总流量")
                    .clicked()
                {
                    state.query.ip_filter.clear();
                }

                let picker_lbl = if all_active {
                    "选择 IP".to_string()
                } else {
                    format_ip_with_tag(
                        state.query.ip_filter.trim(),
                        local_campus_ip,
                        vps_remarks,
                        18,
                    )
                };
                let (pick_rect, pick_resp) = draw_dropdown_pill(
                    ui,
                    p,
                    Icon::Router,
                    &picker_lbl,
                    state.ip_picker_open || !all_active,
                    168.0_f32.min((row_w * 0.34).max(118.0)),
                );
                state.ip_picker_anchor = Some(pick_rect);
                if pick_resp
                    .on_hover_text("从历史出现过的终端 IP 与实验室服务器中点选筛选")
                    .clicked()
                {
                    state.ip_picker_just_clicked = true;
                    state.account_picker_open = false;
                    state.date_picker_open = false;
                    state.ip_picker_open = !state.ip_picker_open;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    if !all_active
                        && icon_button(
                            ui,
                            p,
                            Icon::Close,
                            Vec2::splat(24.0),
                            11.0,
                            false,
                            "清除当前 IP 筛选，恢复查看全部终端",
                        )
                        .clicked()
                    {
                        state.query.ip_filter.clear();
                    }
                    let search_w = ui.available_width().clamp(96.0, 196.0);
                    styled_text_box(
                        ui,
                        p,
                        "traffic_ip_filter_input",
                        search_w,
                        Some(Icon::Search),
                        &mut state.query.ip_filter,
                        "输入 IP 或备注筛选…",
                        false,
                        None,
                        &mut state.request_ip_focus,
                    );
                });
            },
        );
    });

    ui.add_space(10.0);

    // ── 3. 四宫格核心指标摘要 ────────────────────────────────────────────
    draw_kpi_summary_strip(ui, p, &state.cached_report, &state.query, today);

    ui.add_space(10.0);

    // ── 4. 上下行堆叠柱状趋势图（鼠标移上即在柱旁浮现完整明细卡，点击某月/某天展开细看）──
    let popovers_open = state.ip_picker_open || state.account_picker_open || state.date_picker_open;
    let mut drilled_month: Option<(i32, u32)> = None;
    let mut drilled_day: Option<NaiveDate> = None;
    group_card(ui, p, |ui| {
        let (dm, dd) = draw_stacked_bar_chart(
            ui,
            p,
            &state.cached_report,
            &state.query,
            local_campus_ip,
            vps_remarks,
            popovers_open,
        );
        drilled_month = dm;
        drilled_day = dd;
    });
    if let Some((y, m)) = drilled_month {
        state.drill_parent = Some(StatsGranularity::Month);
        state.query.granularity = StatsGranularity::Day;
        state.query.day_window = DayWindow::CalendarMonth { year: y, month: m };
    } else if let Some(d) = drilled_day {
        state.drill_parent = Some(StatsGranularity::Day);
        state.query.granularity = StatsGranularity::Hour;
        state.query.hour_window = HourWindow::CalendarDay(d);
    }

    ui.add_space(10.0);

    // ── 5. 终端 IP 流量消耗排行与一键点击过滤 ────────────────────────────
    group_card(ui, p, |ui| {
        draw_ip_ranking_section(
            ui,
            p,
            &state.cached_report,
            &mut state.query.ip_filter,
            local_campus_ip,
            vps_remarks,
        );
    });

    // ── 6. 顶层下拉浮层（日历/月历选择器、IP 选择器 & 多学号切换器）────────
    draw_date_picker_popover(
        ui.ctx(),
        p,
        state,
        &acct_key,
        online_devices,
        vps_remarks,
        local_campus_ip,
        now_unix,
        today,
    );
    draw_ip_picker_popover(ui.ctx(), p, state, local_campus_ip, vps_remarks);
    draw_account_picker_popover(ui.ctx(), p, state, &accounts);

    actions
}

fn weekday_short_cn(wd: chrono::Weekday) -> &'static str {
    use chrono::Weekday::*;
    match wd {
        Mon => "周一",
        Tue => "周二",
        Wed => "周三",
        Thu => "周四",
        Fri => "周五",
        Sat => "周六",
        Sun => "周日",
    }
}

fn period_total_card_title(query: &TrafficStatsQuery, today: NaiveDate) -> String {
    let cur_y = today.year();
    let cur_m = today.month();
    let prev_ym = traffic_history::shift_year_month(cur_y, cur_m, -1);
    let yesterday = today.pred_opt().unwrap_or(today);

    match query.granularity {
        StatsGranularity::Month => {
            if query.month_span >= 12 {
                "近一年总流量".to_string()
            } else {
                "近半年总流量".to_string()
            }
        }
        StatsGranularity::Day => match query.day_window {
            DayWindow::Last30Days => "近 30 天总流量".to_string(),
            DayWindow::CalendarMonth { year, month } => {
                if (year, month) == (cur_y, cur_m) {
                    format!("本月总流量（{month}月）")
                } else if (year, month) == prev_ym {
                    format!("上月总流量（{month}月）")
                } else if year == cur_y {
                    format!("{month}月总流量")
                } else {
                    format!("{year}年{month}月总流量")
                }
            }
        },
        StatsGranularity::Hour => match query.hour_window {
            HourWindow::Last24Hours => "近 24 小时总流量".to_string(),
            HourWindow::CalendarDay(d) => {
                if d == today {
                    "今日总流量".to_string()
                } else if d == yesterday {
                    "昨日总流量".to_string()
                } else if d.year() == cur_y {
                    format!("{}月{}日总流量", d.month(), d.day())
                } else {
                    format!("{}总流量", d.format("%Y-%m-%d"))
                }
            }
        },
    }
}

fn draw_period_picker_btn(
    ui: &mut egui::Ui,
    p: &Palette,
    label: &str,
    open: bool,
    min_width: f32,
) -> (Rect, egui::Response) {
    let font = egui::FontId::new(10.8, crate::ui::theme::bold_family());
    let text_probe_col = if open { p.accent } else { p.text };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), text_probe_col);
    let w = (galley.size().x + 42.0).max(min_width);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 25.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let (bg, stroke, fg, icon_col, chev_col) = if open {
        (
            p.accent_soft,
            Stroke::new(1.15_f32, p.accent),
            p.accent,
            p.accent,
            p.accent,
        )
    } else if resp.hovered() {
        (
            p.card_hover,
            Stroke::new(1.05_f32, p.accent),
            p.text,
            p.accent,
            p.text_secondary,
        )
    } else {
        (
            p.card,
            Stroke::new(1.0_f32, p.border_strong),
            p.text,
            p.accent,
            p.text_muted,
        )
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_SM),
        bg,
        stroke,
        StrokeKind::Inside,
    );
    let cy = rect.center().y;
    let cal_rect = Rect::from_center_size(Pos2::new(rect.left() + 13.0, cy), Vec2::splat(11.5));
    icons::paint(ui.painter(), cal_rect, Icon::Calendar, icon_col);

    let chev_rect = Rect::from_center_size(Pos2::new(rect.right() - 11.0, cy), Vec2::splat(9.5));
    icons::paint(ui.painter(), chev_rect, Icon::ChevronDown, chev_col);

    let text_g = ui.painter().layout_no_wrap(label.to_string(), font, fg);
    let text_area_left = rect.left() + 22.0;
    let text_area_right = rect.right() - 18.0;
    let tx = ((text_area_left + text_area_right - text_g.size().x) * 0.5).max(text_area_left);
    ui.painter()
        .galley(Pos2::new(tx, cy - text_g.size().y * 0.5), text_g, fg);
    (rect, resp)
}

fn draw_period_navigator(
    ui: &mut egui::Ui,
    p: &Palette,
    state: &mut TrafficStatsState,
    today: NaiveDate,
) {
    let cur_y = today.year();
    let cur_m = today.month();
    let min_ym =
        traffic_history::shift_year_month(cur_y, cur_m, -((MAX_RETENTION_MONTHS as i32) - 1));

    match state.query.granularity {
        StatsGranularity::Month => {
            let mut span_idx = usize::from(state.query.month_span >= 12);
            if segmented_control(
                ui,
                p,
                "traffic_month_span_seg",
                &mut span_idx,
                &["近半年", "近一年"],
            ) {
                state.query.month_span = if span_idx == 1 { 12 } else { 6 };
            }
            let span = if state.query.month_span >= 12 { 12 } else { 6 };
            let (sy, sm) = traffic_history::shift_year_month(cur_y, cur_m, -(span - 1));
            ui.add_space(4.0);
            ui.label(body_text(
                format!("{sy:04}.{sm:02} – {cur_y:04}.{cur_m:02}"),
                10.8,
                p.text_muted,
            ));
        }
        StatsGranularity::Day => {
            let prev_ym = traffic_history::shift_year_month(cur_y, cur_m, -1);
            let (sel_y, sel_m) = match state.query.day_window {
                DayWindow::CalendarMonth { year, month } => (year, month),
                DayWindow::Last30Days => (cur_y, cur_m),
            };
            let at_current_month = (sel_y, sel_m) >= (cur_y, cur_m);
            let at_min_month = (sel_y, sel_m) <= min_ym;

            let next_btn = ui
                .add_enabled_ui(!at_current_month, |ui| {
                    icon_button(
                        ui,
                        p,
                        Icon::ChevronRight,
                        Vec2::splat(25.0),
                        11.5,
                        false,
                        "查看下一个月",
                    )
                })
                .inner;
            if next_btn.clicked() {
                let (ny, nm) = traffic_history::shift_year_month(sel_y, sel_m, 1);
                if (ny, nm) <= (cur_y, cur_m) {
                    state.query.day_window = DayWindow::CalendarMonth {
                        year: ny,
                        month: nm,
                    };
                }
            }

            let month_readout = if (sel_y, sel_m) == (cur_y, cur_m) {
                format!("{sel_y}年{sel_m:02}月（本月）")
            } else if (sel_y, sel_m) == prev_ym {
                format!("{sel_y}年{sel_m:02}月（上月）")
            } else {
                format!("{sel_y}年{sel_m:02}月")
            };
            let (pill_rect, pill_resp) =
                draw_period_picker_btn(ui, p, &month_readout, state.date_picker_open, 138.0);
            state.date_picker_anchor = Some(pill_rect);
            if pill_resp
                .on_hover_text("点击展开月历选择月份（仅可点选有实际流量的月份）")
                .clicked()
            {
                state.date_picker_just_clicked = true;
                state.ip_picker_open = false;
                state.account_picker_open = false;
                state.date_picker_open = !state.date_picker_open;
                if state.date_picker_open {
                    state.picker_year = sel_y;
                    state.picker_month = sel_m;
                }
            }

            let prev_btn = ui
                .add_enabled_ui(!at_min_month, |ui| {
                    icon_button(
                        ui,
                        p,
                        Icon::ChevronLeft,
                        Vec2::splat(25.0),
                        11.5,
                        false,
                        "查看上一个月",
                    )
                })
                .inner;
            if prev_btn.clicked() {
                let (py, pm) = traffic_history::shift_year_month(sel_y, sel_m, -1);
                if (py, pm) >= min_ym {
                    state.query.day_window = DayWindow::CalendarMonth {
                        year: py,
                        month: pm,
                    };
                }
            }

            ui.add_space(3.0);

            if draw_mini_chip_btn(ui, p, None, "本月", (sel_y, sel_m) == (cur_y, cur_m))
                .on_hover_text("查看本月每天的流量消耗")
                .clicked()
            {
                state.query.day_window = DayWindow::CalendarMonth {
                    year: cur_y,
                    month: cur_m,
                };
                state.drill_parent = None;
            }

            if draw_mini_chip_btn(ui, p, None, "上月", (sel_y, sel_m) == prev_ym)
                .on_hover_text("查看上个月每天的流量消耗")
                .clicked()
            {
                state.query.day_window = DayWindow::CalendarMonth {
                    year: prev_ym.0,
                    month: prev_ym.1,
                };
                state.drill_parent = None;
            }
        }
        StatsGranularity::Hour => {
            let yesterday = today.pred_opt().unwrap_or(today);
            let min_date = NaiveDate::from_ymd_opt(min_ym.0, min_ym.1, 1).unwrap_or(yesterday);
            let sel_day = match state.query.hour_window {
                HourWindow::CalendarDay(d) => d,
                HourWindow::Last24Hours => today,
            };
            let at_today = sel_day >= today;
            let at_min_day = sel_day <= min_date;

            let next_btn = ui
                .add_enabled_ui(!at_today, |ui| {
                    icon_button(
                        ui,
                        p,
                        Icon::ChevronRight,
                        Vec2::splat(25.0),
                        11.5,
                        false,
                        "查看后一天（00:00–24:00）",
                    )
                })
                .inner;
            if next_btn.clicked() {
                if let Some(nd) = sel_day.succ_opt().filter(|&d| d <= today) {
                    state.query.hour_window = HourWindow::CalendarDay(nd);
                }
            }

            let day_readout = if sel_day == today {
                format!("{}（今天）", sel_day.format("%m月%d日"))
            } else if sel_day == yesterday {
                format!("{}（昨天）", sel_day.format("%m月%d日"))
            } else if sel_day.year() == cur_y {
                format!(
                    "{}（{}）",
                    sel_day.format("%m月%d日"),
                    weekday_short_cn(sel_day.weekday())
                )
            } else {
                format!(
                    "{}（{}）",
                    sel_day.format("%Y-%m-%d"),
                    weekday_short_cn(sel_day.weekday())
                )
            };
            let (pill_rect, pill_resp) =
                draw_period_picker_btn(ui, p, &day_readout, state.date_picker_open, 128.0);
            state.date_picker_anchor = Some(pill_rect);
            if pill_resp
                .on_hover_text(format!(
                    "点击展开日历选择日期（当前：{}，仅有实际流量的日期可点选）",
                    sel_day.format("%Y年%m月%d日")
                ))
                .clicked()
            {
                state.date_picker_just_clicked = true;
                state.ip_picker_open = false;
                state.account_picker_open = false;
                state.date_picker_open = !state.date_picker_open;
                if state.date_picker_open {
                    state.picker_year = sel_day.year();
                    state.picker_month = sel_day.month();
                }
            }

            let prev_btn = ui
                .add_enabled_ui(!at_min_day, |ui| {
                    icon_button(
                        ui,
                        p,
                        Icon::ChevronLeft,
                        Vec2::splat(25.0),
                        11.5,
                        false,
                        "查看前一天（00:00–24:00）",
                    )
                })
                .inner;
            if prev_btn.clicked() {
                if let Some(pd) = sel_day.pred_opt().filter(|&d| d >= min_date) {
                    state.query.hour_window = HourWindow::CalendarDay(pd);
                }
            }

            ui.add_space(3.0);

            if draw_mini_chip_btn(ui, p, None, "今天", sel_day == today)
                .on_hover_text("查看今天 00:00–24:00 每小时流量")
                .clicked()
            {
                state.query.hour_window = HourWindow::CalendarDay(today);
                state.drill_parent = None;
            }

            if draw_mini_chip_btn(ui, p, None, "昨天", sel_day == yesterday)
                .on_hover_text("查看昨天 00:00–24:00 每小时流量")
                .clicked()
            {
                state.query.hour_window = HourWindow::CalendarDay(yesterday);
                state.drill_parent = None;
            }
        }
    }
}

fn draw_kpi_summary_strip(
    ui: &mut egui::Ui,
    p: &Palette,
    report: &TrafficStatsReport,
    query: &TrafficStatsQuery,
    today: NaiveDate,
) {
    let granularity = query.granularity;
    let total_w = ui.available_width().floor();
    let gap = 8.0_f32;
    let card_w = ((total_w - gap * 3.0) / 4.0).floor().max(90.0);
    let card_h = 62.0_f32;

    let tot_title = period_total_card_title(query, today);
    let tot_mb = report.total_kb() / 1024.0;
    let down_mb = report.total_down_mb();
    let up_mb = report.total_up_mb();
    let avg_lbl = match granularity {
        StatsGranularity::Month => "平均每月",
        StatsGranularity::Day => "平均每天",
        StatsGranularity::Hour => "平均每小时",
    };
    let avg_sub = if report.total_campus_kb > 0.0 {
        format!(
            "校园网计费 {}",
            format_mb_compact(report.total_campus_kb / 1024.0)
        )
    } else if report.source == StatsDataSource::LocalNicFallback {
        "物理网卡在线采样".to_string()
    } else {
        "按已过时段均值计算".to_string()
    };

    let (peak_val, peak_sub) =
        if granularity == StatsGranularity::Hour && !report.hour_spans.is_empty() {
            match report
                .hour_spans
                .iter()
                .filter(|s| s.total_kb() > 0.0)
                .max_by(|a, b| {
                    a.total_kb()
                        .partial_cmp(&b.total_kb())
                        .unwrap_or(std::cmp::Ordering::Equal)
                }) {
                Some(s) => (
                    format_mb_compact(s.total_kb() / 1024.0),
                    s.period_label.clone(),
                ),
                None => ("0 MB".to_string(), "当前区间无流量记录".to_string()),
            }
        } else {
            match report
                .peak_bucket_idx
                .and_then(|idx| report.buckets.get(idx))
            {
                Some(b) => (
                    format_mb_compact(b.total_kb() / 1024.0),
                    b.full_label.clone(),
                ),
                None => ("0 MB".to_string(), "当前区间无流量记录".to_string()),
            }
        };

    let term_val = if report.matched_ip_count > 0 {
        format!("{} 台终端", report.matched_ip_count)
    } else {
        "0 台终端".to_string()
    };
    let term_sub = if report.matched_session_count > 0 {
        format!(
            "{} 次会话 · {}",
            report.matched_session_count,
            format_duration_short(report.matched_online_secs)
        )
    } else if report.source == StatsDataSource::LocalNicFallback {
        "待同步门户会话明细".to_string()
    } else {
        "暂无已结算会话".to_string()
    };

    let peak_lbl = match granularity {
        StatsGranularity::Month => "最高月份",
        StatsGranularity::Day => "最高单日",
        StatsGranularity::Hour => "最高时段",
    };

    let cards = [
        (
            tot_title.as_str(),
            format_mb_compact(tot_mb),
            format!(
                "↓ {} · ↑ {}",
                format_mb_compact(down_mb),
                format_mb_compact(up_mb)
            ),
            p.accent,
        ),
        (
            avg_lbl,
            format_mb_compact(report.avg_bucket_kb / 1024.0),
            avg_sub,
            p.ok,
        ),
        (peak_lbl, peak_val, peak_sub, p.text),
        ("终端与连接", term_val, term_sub, p.text),
    ];

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (idx, (title, val, sub, accent_col)) in cards.iter().enumerate() {
            let w = if idx == 3 {
                (total_w - (card_w + gap) * 3.0).max(card_w)
            } else {
                card_w
            };
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, card_h), Sense::hover());
            ui.painter().rect(
                rect,
                CornerRadius::same(8),
                p.card,
                Stroke::new(1.0_f32, p.border),
                StrokeKind::Inside,
            );
            let painter = ui
                .painter()
                .with_clip_rect(rect.shrink2(Vec2::new(9.0, 4.0)));
            let lx = rect.left() + 10.0;
            painter.text(
                Pos2::new(lx, rect.top() + 13.0),
                egui::Align2::LEFT_CENTER,
                *title,
                egui::FontId::proportional(10.3),
                p.text_muted,
            );
            painter.text(
                Pos2::new(lx, rect.top() + 31.5),
                egui::Align2::LEFT_CENTER,
                val,
                egui::FontId::new(14.0, crate::ui::theme::bold_family()),
                if idx == 0 { *accent_col } else { p.text },
            );
            painter.text(
                Pos2::new(lx, rect.bottom() - 11.5),
                egui::Align2::LEFT_CENTER,
                sub,
                egui::FontId::proportional(9.8),
                p.text_muted,
            );
            resp.on_hover_text(format!("{title}：{val}\n{sub}"));
        }
    });
}

trait ReportMbExt {
    fn total_down_mb(&self) -> f64;
    fn total_up_mb(&self) -> f64;
}

impl ReportMbExt for TrafficStatsReport {
    fn total_down_mb(&self) -> f64 {
        self.total_down_kb / 1024.0
    }
    fn total_up_mb(&self) -> f64 {
        self.total_up_kb / 1024.0
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_stacked_bar_chart(
    ui: &mut egui::Ui,
    p: &Palette,
    report: &TrafficStatsReport,
    query: &TrafficStatsQuery,
    local_campus_ip: &str,
    vps_remarks: &HashMap<String, String>,
    popovers_open: bool,
) -> (Option<(i32, u32)>, Option<NaiveDate>) {
    let mut drill_month = None;
    let mut drill_day = None;

    let full_w = ui.available_width();
    // 顶部图例标题行（使用直白人话提示交互，不出现晦涩术语）
    ui.allocate_ui_with_layout(
        Vec2::new(full_w, 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let ic_r = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover()).0;
            icons::paint(ui.painter(), ic_r, Icon::BarChart, p.accent);
            ui.label(bold_text(&report.period_title, 12.2, p.text));
            if !query.ip_filter.trim().is_empty() {
                let tag =
                    format_ip_with_tag(query.ip_filter.trim(), local_campus_ip, vps_remarks, 22);
                badge(
                    ui,
                    p.accent,
                    p.accent_soft,
                    p.accent_border,
                    &format!("筛选：{tag}"),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if full_w >= 430.0 {
                    let tip = match query.granularity {
                        StatsGranularity::Month => "点击某月看每日流量",
                        StatsGranularity::Day => "点击某天看每小时流量",
                        StatsGranularity::Hour => "移到图上看时段明细",
                    };
                    ui.label(body_text(tip, 10.0, p.text_muted));
                }
                draw_legend_dot(ui, p, p.ok, "上行");
                draw_legend_dot(ui, p, p.accent, "下行");
            });
        },
    );

    ui.add_space(6.0);

    let chart_h = 190.0_f32;
    let (canvas, canvas_resp) = ui.allocate_exact_size(Vec2::new(full_w, chart_h), Sense::click());
    let y_label_w = 46.0_f32;
    let bottom_label_h = 20.0_f32;
    // 顶部留出 18px 余量供柱顶直接标注数值而不压住最顶刻度线
    let top_pad = 18.0_f32;
    let plot_rect = Rect::from_min_max(
        Pos2::new(canvas.left() + y_label_w, canvas.top() + top_pad),
        Pos2::new(canvas.right() - 4.0, canvas.bottom() - bottom_label_h),
    );

    let use_hour_spans = query.granularity == StatsGranularity::Hour
        && !report.hour_spans.is_empty()
        && report.buckets.len() == 24;
    let max_bucket_kb = if use_hour_spans {
        report
            .hour_spans
            .iter()
            .map(HourSpanBlock::total_kb)
            .fold(0.0_f64, f64::max)
    } else {
        report
            .buckets
            .iter()
            .map(TrafficBucket::total_kb)
            .fold(0.0_f64, f64::max)
    };
    let step_kb = nice_grid_step_kb(max_bucket_kb);
    let axis_max_kb = (step_kb * 3.0).max(1024.0);

    // 1. 绘制 4 条整刻度水平参考线与左侧自适应单位刻度
    for level in 0..=3 {
        let val_kb = step_kb * level as f64;
        let frac = (val_kb / axis_max_kb) as f32;
        let y = (plot_rect.bottom() - frac * plot_rect.height()).round();
        let line_stroke = if level == 0 {
            Stroke::new(1.0_f32, p.border_strong)
        } else {
            Stroke::new(1.0_f32, with_alpha(p.divider, 180))
        };
        ui.painter().line_segment(
            [
                Pos2::new(plot_rect.left(), y),
                Pos2::new(plot_rect.right(), y),
            ],
            line_stroke,
        );
        let tick_txt = if level == 0 {
            "0".to_string()
        } else {
            format_axis_kb(val_kb)
        };
        ui.painter().text(
            Pos2::new(plot_rect.left() - 6.0, y),
            egui::Align2::RIGHT_CENTER,
            tick_txt,
            egui::FontId::proportional(9.8),
            p.text_muted,
        );
    }

    let n = report.buckets.len();
    if n == 0 {
        return (None, None);
    }

    let slot_w = plot_rect.width() / n as f32;
    let bar_w = (slot_w * 0.62).clamp(4.0, 28.0);
    let bar_radius = ((bar_w * 0.22).round() as u8).clamp(2, 5);
    let mut hovered_idx: Option<usize> = None;
    let mut hover_pointer_x: Option<f32> = None;

    if !popovers_open && ui.rect_contains_pointer(canvas) {
        if let Some(pos) = ui.ctx().pointer_hover_pos() {
            if pos.x >= plot_rect.left() && pos.x <= plot_rect.right() {
                let idx = (((pos.x - plot_rect.left()) / slot_w).floor() as usize).min(n - 1);
                hovered_idx = Some(idx);
                hover_pointer_x = Some(pos.x);
            }
        }
    }

    // X 轴标签抽稀步长（保证 30 天 / 24 小时在紧凑窗口下绝不重叠）
    let label_stride = if n <= 12 {
        1
    } else if n <= 24 {
        if plot_rect.width() >= 480.0 {
            2
        } else {
            3
        }
    } else if plot_rect.width() >= 540.0 {
        3
    } else {
        5
    };

    let mut hovered_bar_anchor: Option<(Rect, f32)> = None;
    let mut hovered_span_idx: Option<usize> = None;
    let current_idx = report.buckets.iter().position(|b| b.is_current);
    let min_current_gap = if slot_w < 16.0 { 2 } else { 1 };

    if use_hour_spans {
        hovered_span_idx = hovered_idx.and_then(|col| {
            report
                .hour_spans
                .iter()
                .position(|s| col >= s.start_hour && col <= s.end_hour)
        });
        let peak_span_idx = report
            .hour_spans
            .iter()
            .enumerate()
            .filter(|(_, s)| s.total_kb() > 0.0)
            .max_by(|(_, a), (_, b)| {
                a.total_kb()
                    .partial_cmp(&b.total_kb())
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(i, _)| i);

        // 2A. 每小时视图：未分时跨多小时账单合并绘制为跨时段宽块，有分时数据的时段按 1 小时单柱绘制
        for (s_idx, span) in report.hour_spans.iter().enumerate() {
            let sh = span.start_hour.min(n - 1);
            let eh = span.end_hour.min(n - 1).max(sh);
            let span_left = plot_rect.left() + sh as f32 * slot_w;
            let span_right = plot_rect.left() + (eh + 1) as f32 * slot_w;
            let span_cx = (span_left + span_right) * 0.5;
            let is_hovered = hovered_span_idx == Some(s_idx);

            if is_hovered {
                let band = Rect::from_min_max(
                    Pos2::new(span_left + 1.0, plot_rect.top()),
                    Pos2::new(span_right - 1.0, plot_rect.bottom()),
                );
                ui.painter().rect_filled(
                    band,
                    CornerRadius::same(5),
                    with_alpha(p.accent, if p.mode == ThemeMode::Dark { 26 } else { 18 }),
                );
            }

            let x0 = (span_left + slot_w * 0.5 - bar_w * 0.5).round();
            let x1 = (span_right - slot_w * 0.5 + bar_w * 0.5)
                .round()
                .max(x0 + bar_w);
            let y_bot = plot_rect.bottom();
            let tot = span.total_kb();

            if tot > 0.0 {
                let max_bar_h = plot_rect.height().max(2.5);
                let total_h =
                    ((tot / axis_max_kb) as f32 * plot_rect.height()).clamp(2.5, max_bar_h);
                let down_ratio = (span.down_kb / tot).clamp(0.0, 1.0) as f32;
                let down_h = (total_h * down_ratio).min(total_h);
                let up_h = (total_h - down_h).max(0.0);
                let y_top = (y_bot - total_h).min(y_bot - 2.0);
                let full_bar_rect = Rect::from_min_max(Pos2::new(x0, y_top), Pos2::new(x1, y_bot));
                let radius = if span.is_merged_period { 6 } else { bar_radius };

                let (down_col, up_col) = if span.is_merged_period {
                    let mix = if is_hovered { 0.80 } else { 0.64 };
                    (
                        lerp_color(p.card, p.accent, mix),
                        lerp_color(p.card, p.ok, mix),
                    )
                } else if is_hovered {
                    (
                        lerp_color(p.accent, Color32::WHITE, 0.16),
                        lerp_color(p.ok, Color32::WHITE, 0.16),
                    )
                } else {
                    (p.accent, p.ok)
                };

                if up_h >= 1.5 && down_h >= 1.5 {
                    let split_y = (y_bot - down_h).round();
                    let down_rect =
                        Rect::from_min_max(Pos2::new(x0, split_y), Pos2::new(x1, y_bot));
                    let up_rect = Rect::from_min_max(Pos2::new(x0, y_top), Pos2::new(x1, split_y));
                    ui.painter()
                        .rect_filled(down_rect, CornerRadius::ZERO, down_col);
                    ui.painter().rect_filled(
                        up_rect,
                        CornerRadius {
                            nw: radius,
                            ne: radius,
                            sw: 0,
                            se: 0,
                        },
                        up_col,
                    );
                } else {
                    let single_col = if span.down_kb >= span.up_kb {
                        down_col
                    } else {
                        up_col
                    };
                    ui.painter().rect_filled(
                        full_bar_rect,
                        CornerRadius {
                            nw: radius,
                            ne: radius,
                            sw: 0,
                            se: 0,
                        },
                        single_col,
                    );
                }

                if span.is_merged_period {
                    let border_col = if is_hovered {
                        if p.mode == ThemeMode::Dark {
                            with_alpha(Color32::WHITE, 200)
                        } else {
                            p.accent
                        }
                    } else {
                        with_alpha(p.accent, 185)
                    };
                    ui.painter().rect_stroke(
                        full_bar_rect,
                        CornerRadius {
                            nw: radius,
                            ne: radius,
                            sw: 0,
                            se: 0,
                        },
                        Stroke::new(if is_hovered { 1.25_f32 } else { 1.0_f32 }, border_col),
                        StrokeKind::Inside,
                    );
                } else if is_hovered {
                    ui.painter().rect_stroke(
                        full_bar_rect.expand(0.8),
                        CornerRadius {
                            nw: radius,
                            ne: radius,
                            sw: 1,
                            se: 1,
                        },
                        Stroke::new(
                            1.1_f32,
                            if p.mode == ThemeMode::Dark {
                                with_alpha(Color32::WHITE, 190)
                            } else {
                                p.accent
                            },
                        ),
                        StrokeKind::Outside,
                    );
                }

                if is_hovered {
                    hovered_bar_anchor = Some((full_bar_rect, y_top));
                }

                let show_top_val = span.is_merged_period
                    || is_hovered
                    || (hovered_span_idx.is_none() && peak_span_idx == Some(s_idx));
                if show_top_val {
                    let val_font = if is_hovered || span.is_merged_period {
                        egui::FontId::new(9.5, crate::ui::theme::bold_family())
                    } else {
                        egui::FontId::proportional(9.2)
                    };
                    let val_col = if is_hovered {
                        p.accent
                    } else if span.is_merged_period {
                        p.text
                    } else {
                        p.text_secondary
                    };
                    let galley = if span.is_merged_period {
                        let avail_w = (span_right - span_left - 6.0).max(20.0);
                        let compact_tot = format_mb_compact(tot / 1024.0);
                        let full_txt = format!("{} · {compact_tot}", span.short_period);
                        let g_full =
                            ui.painter()
                                .layout_no_wrap(full_txt, val_font.clone(), val_col);
                        if g_full.size().x <= avail_w {
                            g_full
                        } else {
                            let g_mid =
                                ui.painter()
                                    .layout_no_wrap(compact_tot, val_font.clone(), val_col);
                            if g_mid.size().x <= avail_w {
                                g_mid
                            } else {
                                ui.painter().layout_no_wrap(
                                    format_bar_callout_kb(tot),
                                    val_font,
                                    val_col,
                                )
                            }
                        }
                    } else {
                        ui.painter()
                            .layout_no_wrap(format_bar_callout_kb(tot), val_font, val_col)
                    };
                    let half_w = galley.size().x * 0.5;
                    let label_min_x = plot_rect.left() + half_w + 2.0;
                    let label_max_x = (plot_rect.right() - half_w - 2.0).max(label_min_x);
                    let label_cx = span_cx.clamp(label_min_x, label_max_x);
                    let label_cy = (y_top - 8.0).max(canvas.top() + 6.5);
                    ui.painter().galley(
                        Pos2::new(label_cx - half_w, label_cy - galley.size().y * 0.5),
                        galley,
                        val_col,
                    );
                }
            } else {
                if span.is_current {
                    let stub = Rect::from_min_max(
                        Pos2::new(span_cx - bar_w * 0.4, plot_rect.bottom() - 2.0),
                        Pos2::new(span_cx + bar_w * 0.4, plot_rect.bottom()),
                    );
                    ui.painter().rect_filled(
                        stub,
                        CornerRadius::same(1),
                        with_alpha(p.accent, 120),
                    );
                }
                if is_hovered {
                    let empty_bar_rect =
                        Rect::from_min_max(Pos2::new(x0, y_bot - 14.0), Pos2::new(x1, y_bot));
                    hovered_bar_anchor = Some((empty_bar_rect, y_bot - 28.0));
                }
            }
        }

        let hovered_span = hovered_span_idx.and_then(|i| report.hour_spans.get(i));
        for (idx, b) in report.buckets.iter().enumerate() {
            let col_cx = plot_rect.left() + (idx as f32 + 0.5) * slot_w;
            let show_tick = idx % label_stride == 0 || idx == n - 1 || b.is_current;
            if show_tick {
                let clash_with_current = !b.is_current
                    && label_stride > 1
                    && current_idx.is_some_and(|ci| idx.abs_diff(ci) <= min_current_gap);
                let clash_with_last = idx < n - 1
                    && label_stride > 1
                    && (n - 1 - idx) < label_stride.saturating_sub(1).max(1)
                    && !b.is_current;
                if !clash_with_current && !clash_with_last {
                    let in_hovered_span =
                        hovered_span.is_some_and(|s| idx >= s.start_hour && idx <= s.end_hour);
                    let lbl_col = if in_hovered_span || b.is_current {
                        p.accent
                    } else {
                        p.text_muted
                    };
                    let lbl_font = if b.is_current || hovered_idx == Some(idx) {
                        egui::FontId::new(9.8, crate::ui::theme::bold_family())
                    } else {
                        egui::FontId::proportional(9.8)
                    };
                    ui.painter().text(
                        Pos2::new(col_cx, canvas.bottom() - 7.0),
                        egui::Align2::CENTER_CENTER,
                        &b.short_label,
                        lbl_font,
                        lbl_col,
                    );
                }
            }
        }
    } else {
        // 2B. 每月 / 每天视图：逐列绘制悬停高亮带、上下行堆叠柱、柱顶数值标签与底部刻度
        for (idx, b) in report.buckets.iter().enumerate() {
            let col_left = plot_rect.left() + idx as f32 * slot_w;
            let col_cx = col_left + slot_w * 0.5;
            let is_hovered = hovered_idx == Some(idx);

            if is_hovered {
                let band = Rect::from_min_max(
                    Pos2::new(col_left + 1.0, plot_rect.top()),
                    Pos2::new(col_left + slot_w - 1.0, plot_rect.bottom()),
                );
                ui.painter().rect_filled(
                    band,
                    CornerRadius::same(4),
                    with_alpha(p.accent, if p.mode == ThemeMode::Dark { 28 } else { 18 }),
                );
            }

            let x0 = (col_cx - bar_w * 0.5).round();
            let x1 = (x0 + bar_w).round();
            let y_bot = plot_rect.bottom();

            let tot = b.total_kb();
            if tot > 0.0 {
                let max_bar_h = plot_rect.height().max(2.5);
                let total_h =
                    ((tot / axis_max_kb) as f32 * plot_rect.height()).clamp(2.5, max_bar_h);
                let down_ratio = (b.down_kb / tot).clamp(0.0, 1.0) as f32;
                let down_h = (total_h * down_ratio).min(total_h);
                let up_h = (total_h - down_h).max(0.0);
                let y_top = (y_bot - total_h).min(y_bot - 2.0);
                let full_bar_rect = Rect::from_min_max(Pos2::new(x0, y_top), Pos2::new(x1, y_bot));

                let down_col = if is_hovered {
                    lerp_color(p.accent, Color32::WHITE, 0.16)
                } else {
                    p.accent
                };
                let up_col = if is_hovered {
                    lerp_color(p.ok, Color32::WHITE, 0.16)
                } else {
                    p.ok
                };

                if up_h >= 1.5 && down_h >= 1.5 {
                    let split_y = (y_bot - down_h).round();
                    let down_rect =
                        Rect::from_min_max(Pos2::new(x0, split_y), Pos2::new(x1, y_bot));
                    let up_rect = Rect::from_min_max(Pos2::new(x0, y_top), Pos2::new(x1, split_y));
                    ui.painter()
                        .rect_filled(down_rect, CornerRadius::ZERO, down_col);
                    ui.painter().rect_filled(
                        up_rect,
                        CornerRadius {
                            nw: bar_radius,
                            ne: bar_radius,
                            sw: 0,
                            se: 0,
                        },
                        up_col,
                    );
                } else {
                    let single_col = if b.down_kb >= b.up_kb {
                        down_col
                    } else {
                        up_col
                    };
                    ui.painter().rect_filled(
                        full_bar_rect,
                        CornerRadius {
                            nw: bar_radius,
                            ne: bar_radius,
                            sw: 0,
                            se: 0,
                        },
                        single_col,
                    );
                }

                if is_hovered {
                    ui.painter().rect_stroke(
                        full_bar_rect.expand(0.8),
                        CornerRadius {
                            nw: bar_radius,
                            ne: bar_radius,
                            sw: 1,
                            se: 1,
                        },
                        Stroke::new(
                            1.1_f32,
                            if p.mode == ThemeMode::Dark {
                                with_alpha(Color32::WHITE, 190)
                            } else {
                                p.accent
                            },
                        ),
                        StrokeKind::Outside,
                    );
                    hovered_bar_anchor = Some((full_bar_rect, y_top));
                }

                let show_top_val = is_hovered
                    || n <= 12
                    || (hovered_idx.is_none() && report.peak_bucket_idx == Some(idx));
                if show_top_val {
                    let val_txt = format_bar_callout_kb(tot);
                    let val_font = if is_hovered {
                        egui::FontId::new(9.6, crate::ui::theme::bold_family())
                    } else {
                        egui::FontId::proportional(9.2)
                    };
                    let val_col = if is_hovered {
                        p.accent
                    } else {
                        p.text_secondary
                    };
                    let label_min_x = plot_rect.left() + 14.0;
                    let label_max_x = (plot_rect.right() - 14.0).max(label_min_x);
                    let label_cx = col_cx.clamp(label_min_x, label_max_x);
                    ui.painter().text(
                        Pos2::new(label_cx, (y_top - 7.5).max(canvas.top() + 6.5)),
                        egui::Align2::CENTER_CENTER,
                        val_txt,
                        val_font,
                        val_col,
                    );
                }
            } else {
                if b.is_current {
                    let stub = Rect::from_min_max(
                        Pos2::new(col_cx - bar_w * 0.4, plot_rect.bottom() - 2.0),
                        Pos2::new(col_cx + bar_w * 0.4, plot_rect.bottom()),
                    );
                    ui.painter().rect_filled(
                        stub,
                        CornerRadius::same(1),
                        with_alpha(p.accent, 120),
                    );
                }
                if is_hovered {
                    let empty_bar_rect =
                        Rect::from_min_max(Pos2::new(x0, y_bot - 14.0), Pos2::new(x1, y_bot));
                    hovered_bar_anchor = Some((empty_bar_rect, y_bot - 28.0));
                }
            }

            let show_tick = idx % label_stride == 0 || idx == n - 1 || b.is_current;
            if show_tick {
                let clash_with_current = !b.is_current
                    && label_stride > 1
                    && current_idx.is_some_and(|ci| idx.abs_diff(ci) <= min_current_gap);
                let clash_with_last = idx < n - 1
                    && label_stride > 1
                    && (n - 1 - idx) < label_stride.saturating_sub(1).max(1)
                    && !b.is_current;
                if !clash_with_current && !clash_with_last {
                    let lbl_col = if is_hovered || b.is_current {
                        p.accent
                    } else {
                        p.text_muted
                    };
                    let lbl_font = if b.is_current || is_hovered {
                        egui::FontId::new(9.8, crate::ui::theme::bold_family())
                    } else {
                        egui::FontId::proportional(9.8)
                    };
                    ui.painter().text(
                        Pos2::new(col_cx, canvas.bottom() - 7.0),
                        egui::Align2::CENTER_CENTER,
                        &b.short_label,
                        lbl_font,
                        lbl_col,
                    );
                }
            }
        }
    }

    // 空数据友好引导浮层
    if max_bucket_kb <= 0.0 {
        let empty_msg = if !query.ip_filter.trim().is_empty() {
            "所选设备在该时间段内没有流量记录"
        } else if report.source == StatsDataSource::Empty {
            "暂无历史流量数据，连入校园网后点击右上角「同步账单」即可自动拉取"
        } else {
            "该时间段内没有流量记录"
        };
        let pill_g = ui.painter().layout_no_wrap(
            empty_msg.to_string(),
            egui::FontId::proportional(10.8),
            p.text_muted,
        );
        let box_r = Rect::from_center_size(
            plot_rect.center(),
            Vec2::new((pill_g.size().x + 24.0).min(plot_rect.width() - 12.0), 30.0),
        );
        ui.painter().rect(
            box_r,
            CornerRadius::same(6),
            p.subtle,
            Stroke::new(1.0_f32, p.divider),
            StrokeKind::Inside,
        );
        ui.painter().with_clip_rect(box_r.shrink(4.0)).galley(
            Pos2::new(
                box_r.center().x - pill_g.size().x * 0.5,
                box_r.center().y - pill_g.size().y * 0.5,
            ),
            pill_g,
            p.text_muted,
        );
    }

    // 3. 零延迟柱旁实时明细卡片（紧贴当前悬停柱或时段块右侧/左侧弹出，不挡柱体、无需静止等待）
    if use_hour_spans {
        if let (Some(s_idx), Some((bar_rect, bar_top_y))) = (hovered_span_idx, hovered_bar_anchor) {
            if let Some(span) = report.hour_spans.get(s_idx) {
                let tot_kb = span.total_kb();
                let avg_hourly_kb = (span.is_merged_period && tot_kb > 0.0)
                    .then(|| tot_kb * 3600.0 / span.wall_secs.max(3600) as f64);
                let footer_note = if span.is_merged_period && tot_kb > 0.0 {
                    Some(("校园网未分时，按该时间段合并统计", p.text_muted, false))
                } else if span.is_averaged && tot_kb > 0.0 {
                    Some(("校园网未分时，按时长折算到该小时", p.text_muted, false))
                } else if span.has_live_local && tot_kb > 0.0 {
                    Some(("含本机实时流量（未出账）", p.ok, false))
                } else {
                    None
                };
                draw_side_detail_card(
                    ui.ctx(),
                    p,
                    &DetailCardData {
                        title: &span.period_label,
                        down_kb: span.down_kb,
                        up_kb: span.up_kb,
                        campus_kb: span.campus_kb,
                        avg_hourly_kb,
                        session_count: span.session_count,
                        online_secs: span.online_secs,
                        top_ip: &span.top_ip,
                        footer_note,
                    },
                    bar_rect,
                    bar_top_y,
                    plot_rect,
                    hover_pointer_x,
                    local_campus_ip,
                    vps_remarks,
                );
            }
        }
    } else if let (Some(idx), Some((bar_rect, bar_top_y))) = (hovered_idx, hovered_bar_anchor) {
        let b = &report.buckets[idx];
        let can_drill = b.drill_month.is_some() || b.drill_day.is_some();
        if can_drill {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if canvas_resp.clicked() {
            drill_month = b.drill_month;
            drill_day = b.drill_day;
        }
        let tot_kb = b.total_kb();
        let footer_note = if b.drill_month.is_some() {
            Some(("点击查看该月每日流量 →", p.accent, true))
        } else if b.drill_day.is_some() {
            Some(("点击查看当天每小时流量 →", p.accent, true))
        } else if b.is_averaged && tot_kb > 0.0 {
            Some(("校园网未分时，按时长折算到该小时", p.text_muted, false))
        } else if b.has_live_local && tot_kb > 0.0 {
            Some(("含本机实时流量（未出账）", p.ok, false))
        } else {
            None
        };
        draw_side_detail_card(
            ui.ctx(),
            p,
            &DetailCardData {
                title: &b.full_label,
                down_kb: b.down_kb,
                up_kb: b.up_kb,
                campus_kb: b.campus_kb,
                avg_hourly_kb: None,
                session_count: b.session_count,
                online_secs: b.online_secs,
                top_ip: &b.top_ip,
                footer_note,
            },
            bar_rect,
            bar_top_y,
            plot_rect,
            hover_pointer_x,
            local_campus_ip,
            vps_remarks,
        );
    }

    (drill_month, drill_day)
}

struct DetailCardData<'a> {
    title: &'a str,
    down_kb: f64,
    up_kb: f64,
    campus_kb: f64,
    avg_hourly_kb: Option<f64>,
    session_count: u32,
    online_secs: u64,
    top_ip: &'a Option<(String, f64)>,
    footer_note: Option<(&'static str, Color32, bool)>,
}

#[allow(clippy::too_many_arguments)]
fn draw_side_detail_card(
    ctx: &egui::Context,
    p: &Palette,
    data: &DetailCardData<'_>,
    bar_rect: Rect,
    bar_top_y: f32,
    plot_rect: Rect,
    pointer_x: Option<f32>,
    local_campus_ip: &str,
    vps_remarks: &HashMap<String, String>,
) {
    let tot_mb = (data.down_kb + data.up_kb) / 1024.0;
    let dl_mb = data.down_kb / 1024.0;
    let ul_mb = data.up_kb / 1024.0;
    let dl_pct = if tot_mb > 0.0001 {
        ((dl_mb / tot_mb) * 100.0).round() as u32
    } else {
        0
    };
    let ul_pct = if tot_mb > 0.0001 {
        100u32.saturating_sub(dl_pct)
    } else {
        0
    };

    let mut rows: Vec<(Option<Color32>, &'static str, String)> = Vec::with_capacity(6);
    rows.push((
        Some(p.accent),
        "下行流量",
        format!("{} ({dl_pct}%)", format_mb_compact(dl_mb)),
    ));
    rows.push((
        Some(p.ok),
        "上行流量",
        format!("{} ({ul_pct}%)", format_mb_compact(ul_mb)),
    ));
    if let Some(avg_h_kb) = data.avg_hourly_kb {
        rows.push((None, "平均每小时", format_mb_compact(avg_h_kb / 1024.0)));
    }
    if data.campus_kb > 0.0 {
        rows.push((
            None,
            "校园网计费",
            format_mb_compact(data.campus_kb / 1024.0),
        ));
    }
    if data.session_count > 0 {
        rows.push((
            None,
            "连接与时长",
            format!(
                "{} 次 · {}",
                data.session_count,
                format_duration_short(data.online_secs)
            ),
        ));
    }
    if let Some((top_ip, top_kb)) = data.top_ip {
        let tag = format_ip_with_tag(top_ip, local_campus_ip, vps_remarks, 15);
        rows.push((
            None,
            "主要终端",
            format!("{tag} · {}", format_mb_compact(*top_kb / 1024.0)),
        ));
    }

    let card_w = 242.0_f32;
    let pad_x = 11.0_f32;
    let pad_y = 9.0_f32;
    let header_h = 19.0_f32;
    let row_h = 17.5_f32;
    let footer_h = if data.footer_note.is_some() {
        23.0
    } else {
        0.0
    };
    let card_h = pad_y * 2.0 + header_h + 9.0 + rows.len() as f32 * row_h + footer_h;

    let gap = 12.0_f32;
    let screen = ctx.screen_rect();
    // 优先紧贴柱体或时段块右侧展示；右侧不足翻到左侧；若超宽时段块两侧均不足则避开鼠标指针就近悬浮
    let fits_right = bar_rect.right() + gap + card_w <= screen.right() - 14.0;
    let fits_left = bar_rect.left() - gap - card_w >= screen.left() + 14.0;
    let (card_x, connector_side) = if fits_right {
        (bar_rect.right() + gap, Some(true))
    } else if fits_left {
        (bar_rect.left() - gap - card_w, Some(false))
    } else {
        let px = pointer_x.unwrap_or_else(|| bar_rect.center().x);
        let cx = if px < plot_rect.center().x {
            (px + 18.0).min(screen.right() - card_w - 14.0)
        } else {
            (px - 18.0 - card_w).max(screen.left() + 14.0)
        };
        (cx, None)
    };
    let min_y = plot_rect.top().max(screen.top() + 42.0);
    let max_y = (screen.bottom() - card_h - 14.0).max(min_y);
    let card_y = (bar_top_y - 10.0).clamp(min_y, max_y);
    let card_rect = Rect::from_min_size(Pos2::new(card_x, card_y), Vec2::new(card_w, card_h));

    // 直接在 Tooltip 图层用 Painter 绘制（规避 egui::Area 首帧隐藏测尺导致的 1 帧闪烁延迟）
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        egui::Id::new("traffic_bar_side_detail_card"),
    ));

    let bar_attach_min = bar_rect.top() + 1.5;
    let bar_attach_max = (bar_rect.bottom() - 1.5).max(bar_attach_min);
    let bar_attach_y = (bar_rect.top() + 8.0).clamp(bar_attach_min, bar_attach_max);
    let card_attach_min = card_rect.top() + 14.0;
    let card_attach_max = (card_rect.bottom() - 14.0).max(card_attach_min);
    let card_attach_y = bar_attach_y.clamp(card_attach_min, card_attach_max);
    if connector_side == Some(true) && card_rect.left() > bar_rect.right() + 2.0 {
        let p0 = Pos2::new(bar_rect.right() + 2.0, bar_attach_y);
        let p1 = Pos2::new(card_rect.left() - 1.0, card_attach_y);
        painter.line_segment([p0, p1], Stroke::new(1.1_f32, p.accent_border));
        painter.circle_filled(p0, 2.2, p.accent);
    } else if connector_side == Some(false) && bar_rect.left() > card_rect.right() + 2.0 {
        let p0 = Pos2::new(bar_rect.left() - 2.0, bar_attach_y);
        let p1 = Pos2::new(card_rect.right() + 1.0, card_attach_y);
        painter.line_segment([p1, p0], Stroke::new(1.1_f32, p.accent_border));
        painter.circle_filled(p0, 2.2, p.accent);
    }

    painter.add(popover_shadow(p).as_shape(card_rect, CornerRadius::same(9)));
    painter.rect(
        card_rect,
        CornerRadius::same(9),
        p.card,
        Stroke::new(1.0_f32, p.accent_border),
        StrokeKind::Inside,
    );

    let left = card_rect.left() + pad_x;
    let right = card_rect.right() - pad_x;
    let mut y = card_rect.top() + pad_y;

    // 标题行：日期/时段 + 右侧总流量胶囊
    let h_cy = y + header_h * 0.5;
    let tot_txt = format_mb_compact(tot_mb);
    let tot_g = painter.layout_no_wrap(
        tot_txt,
        egui::FontId::new(10.0, crate::ui::theme::bold_family()),
        p.accent,
    );
    let pill_w = tot_g.size().x + 12.0;
    let pill_rect = Rect::from_min_size(
        Pos2::new(right - pill_w, h_cy - 8.5),
        Vec2::new(pill_w, 17.0),
    );
    painter.rect(
        pill_rect,
        CornerRadius::same(4),
        p.accent_soft,
        Stroke::new(1.0_f32, p.accent_border),
        StrokeKind::Inside,
    );
    painter.galley(
        Pos2::new(
            pill_rect.center().x - tot_g.size().x * 0.5,
            h_cy - tot_g.size().y * 0.5,
        ),
        tot_g,
        p.accent,
    );

    let title_g = painter.layout_no_wrap(
        data.title.to_string(),
        egui::FontId::new(11.3, crate::ui::theme::bold_family()),
        p.text,
    );
    let title_clip = Rect::from_min_max(
        Pos2::new(left, card_rect.top()),
        Pos2::new(pill_rect.left() - 6.0, card_rect.bottom()),
    );
    painter.with_clip_rect(title_clip).galley(
        Pos2::new(left, h_cy - title_g.size().y * 0.5),
        title_g,
        p.text,
    );

    y += header_h + 4.5;
    painter.line_segment(
        [Pos2::new(left, y), Pos2::new(right, y)],
        Stroke::new(1.0_f32, p.divider),
    );
    y += 4.5;

    for (dot_col, key, val) in &rows {
        let r_cy = y + row_h * 0.5;
        let mut kx = left;
        if let Some(c) = dot_col {
            let dr = Rect::from_center_size(Pos2::new(left + 3.5, r_cy), Vec2::splat(6.5));
            painter.rect_filled(dr, CornerRadius::same(2), *c);
            kx += 11.5;
        }
        let kg = painter.layout_no_wrap(
            (*key).to_string(),
            egui::FontId::proportional(10.3),
            p.text_muted,
        );
        painter.galley(Pos2::new(kx, r_cy - kg.size().y * 0.5), kg, p.text_muted);

        let vg = painter.layout_no_wrap(
            val.clone(),
            egui::FontId::new(10.4, crate::ui::theme::bold_family()),
            p.text,
        );
        painter.galley(
            Pos2::new(right - vg.size().x, r_cy - vg.size().y * 0.5),
            vg,
            p.text,
        );
        y += row_h;
    }

    if let Some((note_txt, note_col, is_bold)) = data.footer_note {
        y += 4.0;
        painter.line_segment(
            [Pos2::new(left, y), Pos2::new(right, y)],
            Stroke::new(1.0_f32, p.divider),
        );
        y += 4.5;
        let font = if is_bold {
            egui::FontId::new(10.1, crate::ui::theme::bold_family())
        } else {
            egui::FontId::proportional(10.0)
        };
        let hg = painter.layout_no_wrap(note_txt.to_string(), font, note_col);
        painter.galley(Pos2::new(left, y), hg, note_col);
    }
}

fn format_bar_callout_kb(kb: f64) -> String {
    const MB: f64 = 1024.0;
    const GB: f64 = 1024.0 * 1024.0;
    const TB: f64 = 1024.0 * 1024.0 * 1024.0;
    if kb >= TB {
        format!("{:.2}T", kb / TB)
    } else if kb >= GB {
        let gb = kb / GB;
        if gb >= 100.0 {
            format!("{gb:.0}G")
        } else {
            format!("{gb:.1}G")
        }
    } else if kb >= MB {
        let mb = kb / MB;
        if mb >= 10.0 {
            format!("{mb:.0}M")
        } else {
            format!("{mb:.1}M")
        }
    } else {
        format!("{kb:.0}K")
    }
}

fn draw_ip_ranking_section(
    ui: &mut egui::Ui,
    p: &Palette,
    report: &TrafficStatsReport,
    ip_filter: &mut String,
    local_campus_ip: &str,
    vps_remarks: &HashMap<String, String>,
) {
    let full_w = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(full_w, 22.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(bold_text("终端 IP 消耗排行", 12.2, p.text));
            ui.label(body_text(
                "点击任意行一键筛选该终端，再点一次恢复全部",
                10.5,
                p.text_muted,
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                badge(
                    ui,
                    p.neutral,
                    p.neutral_soft,
                    p.neutral_border,
                    &format!("{} 台终端", report.ip_ranking.len()),
                );
            });
        },
    );

    ui.add_space(8.0);

    if report.ip_ranking.is_empty() {
        egui::Frame::new()
            .fill(p.subtle)
            .stroke(Stroke::new(1.0_f32, p.divider))
            .corner_radius(CornerRadius::same(RADIUS_SM))
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(body_text(
                    "当前所选时间窗口内暂无终端流量记录；切换至「按月」或点击右上角「同步账单」可查看更多历史终端。",
                    11.0,
                    p.text_muted,
                ));
            });
        return;
    }

    let max_ip_kb = report
        .ip_ranking
        .first()
        .map(IpTrafficRank::total_kb)
        .unwrap_or(0.0)
        .max(1.0);
    let cur_filter = ip_filter.trim().to_string();

    ui.spacing_mut().item_spacing.y = 5.0;
    for item in &report.ip_ranking {
        let is_selected = !cur_filter.is_empty() && cur_filter == item.ip;
        let is_local = !local_campus_ip.is_empty() && item.ip == local_campus_ip;
        let vps_name = vps_remarks
            .get(&item.ip)
            .map(String::as_str)
            .filter(|s| !s.is_empty());
        let is_server = vps_remarks.contains_key(&item.ip);

        let (rect, resp) = ui.allocate_exact_size(Vec2::new(full_w, 34.0), Sense::click());
        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
        let (bg, border) = if is_selected {
            (p.accent_soft, Stroke::new(1.2_f32, p.accent))
        } else if resp.hovered() {
            (p.card_hover, Stroke::new(1.0_f32, p.border_strong))
        } else {
            (p.subtle, Stroke::new(1.0_f32, p.divider))
        };
        ui.painter()
            .rect(rect, CornerRadius::same(6), bg, border, StrokeKind::Inside);

        let cy = rect.center().y;
        let ic = if is_server {
            Icon::Server
        } else if is_local {
            Icon::Monitor
        } else {
            Icon::Router
        };
        let ic_rect = Rect::from_center_size(Pos2::new(rect.left() + 16.0, cy), Vec2::splat(13.0));
        icons::paint(
            ui.painter(),
            ic_rect,
            ic,
            if is_selected {
                p.accent
            } else {
                p.text_secondary
            },
        );

        let ip_font = egui::FontId::new(11.4, crate::ui::theme::bold_family());
        let ip_g = ui
            .painter()
            .layout_no_wrap(item.ip.clone(), ip_font, p.text);
        let mut x = rect.left() + 28.0;
        ui.painter()
            .galley(Pos2::new(x, cy - ip_g.size().y * 0.5), ip_g.clone(), p.text);
        x += ip_g.size().x + 6.0;

        if is_local {
            x = paint_tag_pill(ui.painter(), x, cy, "本机", p.ok, p.ok_soft, p.ok_border) + 5.0;
        } else if let Some(srv) = vps_name {
            let short = truncate_chars(srv, 10);
            x = paint_tag_pill(
                ui.painter(),
                x,
                cy,
                &short,
                p.accent,
                p.accent_soft,
                p.accent_border,
            ) + 5.0;
        }
        if item.is_online_now {
            x = paint_tag_pill(ui.painter(), x, cy, "在线", p.ok, p.ok_soft, p.ok_border) + 5.0;
        }
        if is_selected {
            x = paint_tag_pill(
                ui.painter(),
                x,
                cy,
                "筛选中",
                p.on_accent,
                p.accent,
                p.accent,
            ) + 5.0;
        }

        // 右侧总量与占比文本
        let tot_txt = format_mb_compact(item.total_kb() / 1024.0);
        let pct_txt = format!("{:.1}%", (item.share_ratio * 100.0).clamp(0.0, 100.0));
        let right_txt = format!("{tot_txt}  ({pct_txt})");
        let rg = ui.painter().layout_no_wrap(
            right_txt,
            egui::FontId::new(11.0, crate::ui::theme::bold_family()),
            p.text,
        );
        let right_x = rect.right() - 10.0 - rg.size().x;
        ui.painter()
            .galley(Pos2::new(right_x, cy - rg.size().y * 0.5), rg, p.text);

        // 中部自适应双色进度条（下行蓝 + 上行绿）
        let bar_left = (x + 8.0).max(rect.left() + 195.0);
        let bar_right = right_x - 12.0;
        if bar_right - bar_left >= 48.0 {
            let track = Rect::from_min_max(
                Pos2::new(bar_left, cy - 3.5),
                Pos2::new(bar_right, cy + 3.5),
            );
            ui.painter()
                .rect_filled(track, CornerRadius::same(3), with_alpha(p.border, 150));
            let tot = item.total_kb();
            if tot > 0.0 {
                let fill_w = ((tot / max_ip_kb) as f32 * track.width()).clamp(3.0, track.width());
                let dl_w = (fill_w * (item.down_kb / tot).clamp(0.0, 1.0) as f32).min(fill_w);
                let has_ul = fill_w - dl_w >= 1.5;
                if dl_w >= 1.5 {
                    let dl_r = Rect::from_min_max(
                        track.min,
                        Pos2::new(track.left() + dl_w.max(2.0), track.bottom()),
                    );
                    let dl_rad = if has_ul {
                        CornerRadius {
                            nw: 3,
                            sw: 3,
                            ne: 0,
                            se: 0,
                        }
                    } else {
                        CornerRadius::same(3)
                    };
                    ui.painter().rect_filled(dl_r, dl_rad, p.accent);
                }
                if has_ul {
                    let ul_r = Rect::from_min_max(
                        Pos2::new(track.left() + dl_w, track.top()),
                        Pos2::new(track.left() + fill_w, track.bottom()),
                    );
                    let ul_rad = if dl_w >= 1.5 {
                        CornerRadius {
                            nw: 0,
                            sw: 0,
                            ne: 3,
                            se: 3,
                        }
                    } else {
                        CornerRadius::same(3)
                    };
                    ui.painter().rect_filled(ul_r, ul_rad, p.ok);
                }
            }
        }

        if resp.clicked() {
            if is_selected {
                ip_filter.clear();
            } else {
                *ip_filter = item.ip.clone();
            }
        }

        resp.on_hover_ui(|ui| {
            ui.set_min_width(214.0);
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.label(bold_text(&item.ip, 11.5, p.text));
            if let Some(srv) = vps_name {
                tooltip_kv(ui, p, "服务器备注", srv);
            } else if is_local {
                tooltip_kv(ui, p, "终端身份", "当前本机");
            }
            tooltip_kv(ui, p, "区间总消耗", &tot_txt);
            tooltip_kv(
                ui,
                p,
                "下行 / 上行",
                &format!(
                    "{} / {}",
                    format_mb_compact(item.down_kb / 1024.0),
                    format_mb_compact(item.up_kb / 1024.0)
                ),
            );
            if item.session_count > 0 {
                tooltip_kv(
                    ui,
                    p,
                    "已结算会话",
                    &format!(
                        "{} 次 · {}",
                        item.session_count,
                        format_duration_short(item.online_secs)
                    ),
                );
            }
            ui.label(body_text(
                if is_selected {
                    "点击取消筛选并恢复显示全部终端"
                } else {
                    "点击仅查看该终端 IP 的趋势图表"
                },
                10.0,
                p.accent,
            ));
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_date_picker_popover(
    ctx: &egui::Context,
    p: &Palette,
    state: &mut TrafficStatsState,
    acct_key: &str,
    online_devices: &[OnlineDevice],
    vps_remarks: &HashMap<String, String>,
    local_campus_ip: &str,
    now_unix: i64,
    today: NaiveDate,
) {
    if !state.date_picker_open {
        return;
    }
    if state.query.granularity == StatsGranularity::Month {
        state.date_picker_open = false;
        return;
    }
    let Some(anchor) = state.date_picker_anchor else {
        state.date_picker_open = false;
        return;
    };

    let cur_y = today.year();
    let cur_m = today.month();
    let min_ym =
        traffic_history::shift_year_month(cur_y, cur_m, -((MAX_RETENTION_MONTHS as i32) - 1));

    if state.query.granularity == StatsGranularity::Hour {
        let clamped_ym = (state.picker_year, state.picker_month).clamp(min_ym, (cur_y, cur_m));
        state.picker_year = clamped_ym.0;
        state.picker_month = clamped_ym.1;
    } else {
        state.picker_year = state.picker_year.clamp(min_ym.0, cur_y);
    }

    // 仅在弹窗打开或切换日历年月/筛选条件时计算一次各日/各月流量（悬停滑动帧 0 重算分配）
    let cal_hash = {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        acct_key.hash(&mut h);
        state.loaded_rev.hash(&mut h);
        state.loaded_nic_slot.hash(&mut h);
        state.query.granularity.hash(&mut h);
        state.query.ip_filter.hash(&mut h);
        state.picker_year.hash(&mut h);
        state.picker_month.hash(&mut h);
        today.hash(&mut h);
        local_campus_ip.hash(&mut h);
        online_devices.len().hash(&mut h);
        vps_remarks.len().hash(&mut h);
        h.finish()
    };
    if state.cached_cal_hash != cal_hash {
        state.cached_cal_day_kb = [0.0; 32];
        state.cached_cal_month_kb = [0.0; 13];
        match state.query.granularity {
            StatsGranularity::Hour => {
                let probe_q = TrafficStatsQuery {
                    granularity: StatsGranularity::Day,
                    month_span: DEFAULT_SYNC_MONTHS as usize,
                    day_window: DayWindow::CalendarMonth {
                        year: state.picker_year,
                        month: state.picker_month,
                    },
                    hour_window: HourWindow::CalendarDay(today),
                    ip_filter: state.query.ip_filter.clone(),
                };
                let rep = traffic_history::evaluate_stats(
                    state.archive.as_ref(),
                    online_devices,
                    vps_remarks,
                    local_campus_ip,
                    &state.local_nic_days,
                    &probe_q,
                    now_unix,
                );
                for b in &rep.buckets {
                    if let Some(d) = b.drill_day {
                        let idx = d.day() as usize;
                        if idx < state.cached_cal_day_kb.len() {
                            state.cached_cal_day_kb[idx] = b.total_kb();
                        }
                    }
                }
            }
            StatsGranularity::Day => {
                let probe_q = TrafficStatsQuery {
                    granularity: StatsGranularity::Month,
                    month_span: MAX_RETENTION_MONTHS,
                    day_window: state.query.day_window,
                    hour_window: HourWindow::CalendarDay(today),
                    ip_filter: state.query.ip_filter.clone(),
                };
                let rep = traffic_history::evaluate_stats(
                    state.archive.as_ref(),
                    online_devices,
                    vps_remarks,
                    local_campus_ip,
                    &state.local_nic_days,
                    &probe_q,
                    now_unix,
                );
                for b in &rep.buckets {
                    if let Some((y, m)) = b.drill_month {
                        if y == state.picker_year && (1..=12).contains(&m) {
                            state.cached_cal_month_kb[m as usize] = b.total_kb();
                        }
                    }
                }
            }
            StatsGranularity::Month => {}
        }
        state.cached_cal_hash = cal_hash;
    }

    let pop_w = 270.0_f32;
    let screen = ctx.screen_rect();
    let x = (anchor.center().x - pop_w * 0.5)
        .min(screen.right() - pop_w - 12.0)
        .max(screen.left() + 12.0);
    let y = (anchor.bottom() + 5.0).min(screen.bottom() - 275.0);

    let mut chosen_day: Option<NaiveDate> = None;
    let mut chosen_month: Option<(i32, u32)> = None;

    let area_resp = egui::Area::new(egui::Id::new("traffic_hist_date_picker_pop"))
        .fixed_pos(Pos2::new(x, y))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(p.card)
                .stroke(Stroke::new(1.0_f32, p.border_strong))
                .corner_radius(CornerRadius::same(10))
                .shadow(popover_shadow(p))
                .inner_margin(egui::Margin::symmetric(10, 9))
                .show(ui, |ui| {
                    let inner_w = pop_w - 20.0;
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 6.0;

                    if state.query.granularity == StatsGranularity::Hour {
                        draw_day_calendar_grid(
                            ui,
                            p,
                            state,
                            today,
                            min_ym,
                            inner_w,
                            &mut chosen_day,
                        );
                    } else {
                        draw_month_calendar_grid(
                            ui,
                            p,
                            state,
                            today,
                            min_ym,
                            inner_w,
                            &mut chosen_month,
                        );
                    }
                });
        });

    if let Some(d) = chosen_day {
        state.query.hour_window = HourWindow::CalendarDay(d);
        state.date_picker_open = false;
    } else if let Some((y, m)) = chosen_month {
        state.query.day_window = DayWindow::CalendarMonth { year: y, month: m };
        state.date_picker_open = false;
    } else if !state.date_picker_just_clicked {
        let rect = area_resp.response.rect;
        let dismiss = ctx.input(|i| {
            i.key_pressed(egui::Key::Escape)
                || (i.pointer.primary_pressed()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|pos| !rect.contains(pos) && !anchor.contains(pos)))
        });
        if dismiss {
            state.date_picker_open = false;
        }
    }
}

fn draw_day_calendar_grid(
    ui: &mut egui::Ui,
    p: &Palette,
    state: &mut TrafficStatsState,
    today: NaiveDate,
    min_ym: (i32, u32),
    inner_w: f32,
    chosen_day: &mut Option<NaiveDate>,
) {
    let cur_ym = (today.year(), today.month());
    let view_ym = (state.picker_year, state.picker_month);
    let sel_day = match state.query.hour_window {
        HourWindow::CalendarDay(d) => d,
        HourWindow::Last24Hours => today,
    };

    // 1. 顶部月份切换栏：◀  2026年 12月  ▶
    ui.allocate_ui_with_layout(
        Vec2::new(inner_w, 24.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let can_prev = view_ym > min_ym;
            let prev_resp = ui
                .add_enabled_ui(can_prev, |ui| {
                    icon_button(
                        ui,
                        p,
                        Icon::ChevronLeft,
                        Vec2::splat(23.0),
                        11.0,
                        false,
                        "查看上个月日历",
                    )
                })
                .inner;
            if prev_resp.clicked() {
                let (py, pm) =
                    traffic_history::shift_year_month(state.picker_year, state.picker_month, -1);
                if (py, pm) >= min_ym {
                    state.picker_year = py;
                    state.picker_month = pm;
                }
            }

            let center_w = (inner_w - 58.0).max(80.0);
            let (title_rect, _) = ui.allocate_exact_size(Vec2::new(center_w, 23.0), Sense::hover());
            ui.painter().text(
                title_rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("{}年 {:02}月", state.picker_year, state.picker_month),
                egui::FontId::new(12.0, crate::ui::theme::bold_family()),
                p.text,
            );

            let can_next = view_ym < cur_ym;
            let next_resp = ui
                .add_enabled_ui(can_next, |ui| {
                    icon_button(
                        ui,
                        p,
                        Icon::ChevronRight,
                        Vec2::splat(23.0),
                        11.0,
                        false,
                        "查看下个月日历",
                    )
                })
                .inner;
            if next_resp.clicked() {
                let (ny, nm) =
                    traffic_history::shift_year_month(state.picker_year, state.picker_month, 1);
                if (ny, nm) <= cur_ym {
                    state.picker_year = ny;
                    state.picker_month = nm;
                }
            }
        },
    );

    let col_gap = 3.0_f32;
    let cell_w = ((inner_w - col_gap * 6.0) / 7.0).floor().max(28.0);
    let cell_h = 30.0_f32;

    // 2. 星期表头（周一至周日）
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = col_gap;
        for wd in ["一", "二", "三", "四", "五", "六", "日"] {
            let (r, _) = ui.allocate_exact_size(Vec2::new(cell_w, 17.0), Sense::hover());
            ui.painter().text(
                r.center(),
                egui::Align2::CENTER_CENTER,
                wd,
                egui::FontId::proportional(10.0),
                p.text_muted,
            );
        }
    });

    // 3. 日期网格：有实际流量者高亮可点击，无流量或未来日期灰色禁用
    let Some(first_date) = NaiveDate::from_ymd_opt(state.picker_year, state.picker_month, 1) else {
        return;
    };
    let lead_empty = first_date.weekday().num_days_from_monday() as usize;
    let days_cnt = traffic_history::days_in_month(state.picker_year, state.picker_month) as usize;
    let total_slots = lead_empty + days_cnt;
    let rows = total_slots.div_ceil(7);

    ui.spacing_mut().item_spacing.y = 3.0;
    for row in 0..rows {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = col_gap;
            for col in 0..7 {
                let slot = row * 7 + col;
                if slot < lead_empty || slot >= total_slots {
                    ui.allocate_exact_size(Vec2::new(cell_w, cell_h), Sense::hover());
                    continue;
                }
                let day = (slot - lead_empty + 1) as u32;
                let Some(d) = NaiveDate::from_ymd_opt(state.picker_year, state.picker_month, day)
                else {
                    ui.allocate_exact_size(Vec2::new(cell_w, cell_h), Sense::hover());
                    continue;
                };
                let kb = if d <= today {
                    state
                        .cached_cal_day_kb
                        .get(day as usize)
                        .copied()
                        .unwrap_or(0.0)
                } else {
                    0.0
                };
                let has_traffic = d <= today && kb > 0.0;
                let is_selected = d == sel_day;
                let is_today = d == today;

                if has_traffic {
                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(cell_w, cell_h), Sense::click());
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let (fill, stroke, text_col, dot_col) = if is_selected {
                        (
                            p.accent,
                            Stroke::NONE,
                            p.on_accent,
                            with_alpha(p.on_accent, 220),
                        )
                    } else if resp.hovered() {
                        (
                            p.accent_soft,
                            Stroke::new(1.1_f32, p.accent),
                            p.accent,
                            p.accent,
                        )
                    } else {
                        (
                            p.subtle,
                            Stroke::new(1.0_f32, if is_today { p.accent } else { p.border }),
                            if is_today { p.accent } else { p.text },
                            p.ok,
                        )
                    };
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(6),
                        fill,
                        stroke,
                        StrokeKind::Inside,
                    );
                    ui.painter().text(
                        Pos2::new(rect.center().x, rect.center().y - 2.2),
                        egui::Align2::CENTER_CENTER,
                        day.to_string(),
                        egui::FontId::new(11.2, crate::ui::theme::bold_family()),
                        text_col,
                    );
                    ui.painter().circle_filled(
                        Pos2::new(rect.center().x, rect.bottom() - 4.8),
                        1.8,
                        dot_col,
                    );
                    if resp.clicked() {
                        *chosen_day = Some(d);
                    }
                    resp.on_hover_text(format!(
                        "{} {}\n当日流量：{}\n点击查看当天每小时明细",
                        d.format("%Y-%m-%d"),
                        weekday_short_cn(d.weekday()),
                        format_mb_compact(kb / 1024.0)
                    ));
                } else {
                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(cell_w, cell_h), Sense::hover());
                    if is_selected {
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(6),
                            Stroke::new(1.0_f32, p.divider),
                            StrokeKind::Inside,
                        );
                    }
                    let muted_col = with_alpha(
                        p.text_muted,
                        if p.mode == ThemeMode::Dark { 88 } else { 105 },
                    );
                    ui.painter().text(
                        Pos2::new(rect.center().x, rect.center().y - 1.0),
                        egui::Align2::CENTER_CENTER,
                        day.to_string(),
                        egui::FontId::proportional(10.8),
                        muted_col,
                    );
                    resp.on_hover_text(if d > today {
                        "尚未到达该日期"
                    } else {
                        "当日无实际流量记录"
                    });
                }
            }
        });
    }

    // 4. 底部图例轻提示
    ui.add_space(2.0);
    let (sep_r, _) = ui.allocate_exact_size(Vec2::new(inner_w, 1.0), Sense::hover());
    ui.painter().line_segment(
        [sep_r.left_center(), sep_r.right_center()],
        Stroke::new(1.0_f32, p.divider),
    );
    ui.allocate_ui_with_layout(
        Vec2::new(inner_w, 16.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let (dr, _) = ui.allocate_exact_size(Vec2::splat(7.0), Sense::hover());
            ui.painter().circle_filled(dr.center(), 2.2, p.ok);
            ui.label(body_text("有流量可点选", 9.8, p.text_secondary));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(body_text("灰色为无流量", 9.8, p.text_muted));
            });
        },
    );
}

fn draw_month_calendar_grid(
    ui: &mut egui::Ui,
    p: &Palette,
    state: &mut TrafficStatsState,
    today: NaiveDate,
    min_ym: (i32, u32),
    inner_w: f32,
    chosen_month: &mut Option<(i32, u32)>,
) {
    let cur_y = today.year();
    let cur_m = today.month();
    let cur_ym = (cur_y, cur_m);
    let sel_ym = match state.query.day_window {
        DayWindow::CalendarMonth { year, month } => (year, month),
        DayWindow::Last30Days => cur_ym,
    };

    // 1. 顶部年份切换栏：◀  2026年  ▶
    ui.allocate_ui_with_layout(
        Vec2::new(inner_w, 24.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let can_prev = state.picker_year > min_ym.0;
            let prev_resp = ui
                .add_enabled_ui(can_prev, |ui| {
                    icon_button(
                        ui,
                        p,
                        Icon::ChevronLeft,
                        Vec2::splat(23.0),
                        11.0,
                        false,
                        "查看上一年",
                    )
                })
                .inner;
            if prev_resp.clicked() && state.picker_year > min_ym.0 {
                state.picker_year -= 1;
            }

            let center_w = (inner_w - 58.0).max(80.0);
            let (title_rect, _) = ui.allocate_exact_size(Vec2::new(center_w, 23.0), Sense::hover());
            ui.painter().text(
                title_rect.center(),
                egui::Align2::CENTER_CENTER,
                format!("{}年", state.picker_year),
                egui::FontId::new(12.0, crate::ui::theme::bold_family()),
                p.text,
            );

            let can_next = state.picker_year < cur_y;
            let next_resp = ui
                .add_enabled_ui(can_next, |ui| {
                    icon_button(
                        ui,
                        p,
                        Icon::ChevronRight,
                        Vec2::splat(23.0),
                        11.0,
                        false,
                        "查看下一年",
                    )
                })
                .inner;
            if next_resp.clicked() && state.picker_year < cur_y {
                state.picker_year += 1;
            }
        },
    );

    // 2. 4×3 月份网格：有流量月份显示月总量并可点击，无流量或未来月份置灰禁用
    let col_gap = 5.0_f32;
    let cell_w = ((inner_w - col_gap * 3.0) / 4.0).floor().max(52.0);
    let cell_h = 38.0_f32;

    ui.spacing_mut().item_spacing.y = 5.0;
    for row in 0..3u32 {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = col_gap;
            for col in 0..4u32 {
                let m = row * 4 + col + 1;
                let ym = (state.picker_year, m);
                let in_range = ym >= min_ym && ym <= cur_ym;
                let kb = if in_range {
                    state
                        .cached_cal_month_kb
                        .get(m as usize)
                        .copied()
                        .unwrap_or(0.0)
                } else {
                    0.0
                };
                let has_traffic = in_range && kb > 0.0;
                let is_selected = ym == sel_ym;

                if has_traffic {
                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(cell_w, cell_h), Sense::click());
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let (fill, stroke, title_col, sub_col) = if is_selected {
                        (
                            p.accent,
                            Stroke::NONE,
                            p.on_accent,
                            with_alpha(p.on_accent, 225),
                        )
                    } else if resp.hovered() {
                        (
                            p.accent_soft,
                            Stroke::new(1.1_f32, p.accent),
                            p.accent,
                            p.accent,
                        )
                    } else {
                        (
                            p.subtle,
                            Stroke::new(1.0_f32, if ym == cur_ym { p.accent } else { p.border }),
                            if ym == cur_ym { p.accent } else { p.text },
                            p.text_secondary,
                        )
                    };
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(6),
                        fill,
                        stroke,
                        StrokeKind::Inside,
                    );
                    ui.painter().text(
                        Pos2::new(rect.center().x, rect.top() + 12.5),
                        egui::Align2::CENTER_CENTER,
                        format!("{m}月"),
                        egui::FontId::new(11.3, crate::ui::theme::bold_family()),
                        title_col,
                    );
                    ui.painter().text(
                        Pos2::new(rect.center().x, rect.bottom() - 10.0),
                        egui::Align2::CENTER_CENTER,
                        format_mb_compact(kb / 1024.0),
                        egui::FontId::proportional(9.2),
                        sub_col,
                    );
                    if resp.clicked() {
                        *chosen_month = Some(ym);
                    }
                    resp.on_hover_text(format!(
                        "{}年{:02}月 · 总流量 {}\n点击查看该月每天流量",
                        state.picker_year,
                        m,
                        format_mb_compact(kb / 1024.0)
                    ));
                } else {
                    let (rect, resp) =
                        ui.allocate_exact_size(Vec2::new(cell_w, cell_h), Sense::hover());
                    if is_selected {
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(6),
                            Stroke::new(1.0_f32, p.divider),
                            StrokeKind::Inside,
                        );
                    }
                    let muted_col = with_alpha(
                        p.text_muted,
                        if p.mode == ThemeMode::Dark { 88 } else { 105 },
                    );
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("{m}月"),
                        egui::FontId::proportional(10.8),
                        muted_col,
                    );
                    resp.on_hover_text(if ym > cur_ym {
                        "尚未到达该月份"
                    } else if ym < min_ym {
                        "超出最近 12 个月归档范围"
                    } else {
                        "该月无实际流量记录"
                    });
                }
            }
        });
    }

    ui.add_space(2.0);
    let (sep_r, _) = ui.allocate_exact_size(Vec2::new(inner_w, 1.0), Sense::hover());
    ui.painter().line_segment(
        [sep_r.left_center(), sep_r.right_center()],
        Stroke::new(1.0_f32, p.divider),
    );
    ui.allocate_ui_with_layout(
        Vec2::new(inner_w, 16.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.label(body_text("亮起月份含实际流量", 9.8, p.text_secondary));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(body_text("灰色为无流量", 9.8, p.text_muted));
            });
        },
    );
}

fn draw_ip_picker_popover(
    ctx: &egui::Context,
    p: &Palette,
    state: &mut TrafficStatsState,
    local_campus_ip: &str,
    vps_remarks: &HashMap<String, String>,
) {
    if !state.ip_picker_open {
        return;
    }
    let Some(anchor) = state.ip_picker_anchor else {
        state.ip_picker_open = false;
        return;
    };

    let pop_w = 276.0_f32;
    let screen = ctx.screen_rect();
    let x = anchor
        .left()
        .min(screen.right() - pop_w - 12.0)
        .max(screen.left() + 12.0);
    let y = (anchor.bottom() + 4.0).min(screen.bottom() - 220.0);

    let mut chosen: Option<String> = None;
    let area_resp = egui::Area::new(egui::Id::new("traffic_hist_ip_picker_pop"))
        .fixed_pos(Pos2::new(x, y))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(p.card)
                .stroke(Stroke::new(1.0_f32, p.border_strong))
                .corner_radius(CornerRadius::same(9))
                .shadow(popover_shadow(p))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    let iw = pop_w - 16.0;
                    ui.set_width(iw);
                    ui.spacing_mut().item_spacing.y = 3.0;

                    let cur = state.query.ip_filter.trim();
                    if draw_popover_row(
                        ui,
                        p,
                        iw,
                        "全部终端 IP",
                        "汇总同一学号全部历史终端",
                        cur.is_empty(),
                    ) {
                        chosen = Some(String::new());
                    }

                    let sep = ui.allocate_space(Vec2::new(iw, 1.0)).1;
                    ui.painter().line_segment(
                        [sep.left_center(), sep.right_center()],
                        Stroke::new(1.0_f32, p.divider),
                    );

                    egui::ScrollArea::vertical()
                        .id_salt("traffic_ip_picker_scroll")
                        .max_height(210.0)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.set_width(iw);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for (ip, tot_kb) in &state.cached_report.all_known_ips {
                                let title =
                                    format_ip_with_tag(ip, local_campus_ip, vps_remarks, 24);
                                let sub =
                                    format!("历史累计 {}", format_mb_compact(*tot_kb / 1024.0));
                                if draw_popover_row(ui, p, iw, &title, &sub, cur == ip) {
                                    chosen = Some(ip.clone());
                                }
                            }
                        });
                });
        });

    if let Some(ip) = chosen {
        state.query.ip_filter = ip;
        state.ip_picker_open = false;
    } else if !state.ip_picker_just_clicked {
        let rect = area_resp.response.rect;
        let dismiss = ctx.input(|i| {
            i.key_pressed(egui::Key::Escape)
                || (i.pointer.primary_pressed()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|pos| !rect.contains(pos) && !anchor.contains(pos)))
        });
        if dismiss {
            state.ip_picker_open = false;
        }
    }
}

fn draw_account_picker_popover(
    ctx: &egui::Context,
    p: &Palette,
    state: &mut TrafficStatsState,
    accounts: &[(String, String, String)],
) {
    if !state.account_picker_open || accounts.len() <= 1 {
        state.account_picker_open = false;
        return;
    }
    let Some(anchor) = state.account_picker_anchor else {
        state.account_picker_open = false;
        return;
    };

    let pop_w = 228.0_f32;
    let screen = ctx.screen_rect();
    let x = (anchor.right() - pop_w)
        .min(screen.right() - pop_w - 12.0)
        .max(screen.left() + 12.0);
    let y = anchor.bottom() + 4.0;

    let mut chosen_id: Option<String> = None;
    let area_resp = egui::Area::new(egui::Id::new("traffic_hist_acc_picker_pop"))
        .fixed_pos(Pos2::new(x, y))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(p.card)
                .stroke(Stroke::new(1.0_f32, p.border_strong))
                .corner_radius(CornerRadius::same(9))
                .shadow(popover_shadow(p))
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    let iw = pop_w - 16.0;
                    ui.set_width(iw);
                    ui.spacing_mut().item_spacing.y = 3.0;
                    for (id, sid, label) in accounts {
                        let sel = id == &state.selected_account_id;
                        let sub = format!("学号 {}", crate::models::mask_student_id(sid));
                        if draw_popover_row(ui, p, iw, label, &sub, sel) {
                            chosen_id = Some(id.clone());
                        }
                    }
                });
        });

    if let Some(id) = chosen_id {
        state.selected_account_id = id;
        state.query.ip_filter.clear();
        state.account_picker_open = false;
    } else if !state.account_picker_just_clicked {
        let rect = area_resp.response.rect;
        let dismiss = ctx.input(|i| {
            i.key_pressed(egui::Key::Escape)
                || (i.pointer.primary_pressed()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|pos| !rect.contains(pos) && !anchor.contains(pos)))
        });
        if dismiss {
            state.account_picker_open = false;
        }
    }
}

// ── 轻量绘制组件与刻度算法辅助 ───────────────────────────────────────────

fn nice_grid_step_kb(max_kb: f64) -> f64 {
    const MB: f64 = 1024.0;
    const GB: f64 = 1024.0 * 1024.0;
    const TB: f64 = 1024.0 * 1024.0 * 1024.0;
    // 3 格整刻度（顶线 = 3 * step），保证每条横轴刻度都是人类易读整数
    const NICE_STEPS: &[f64] = &[
        MB,
        2.0 * MB,
        5.0 * MB,
        10.0 * MB,
        20.0 * MB,
        50.0 * MB,
        100.0 * MB,
        200.0 * MB,
        500.0 * MB,
        GB,
        2.0 * GB,
        5.0 * GB,
        10.0 * GB,
        20.0 * GB,
        50.0 * GB,
        100.0 * GB,
        200.0 * GB,
        500.0 * GB,
        TB,
        2.0 * TB,
        5.0 * TB,
    ];
    let target = (max_kb * 1.06) / 3.0;
    for &s in NICE_STEPS {
        if s >= target {
            return s;
        }
    }
    ((target / TB).ceil().max(1.0)) * TB
}

fn format_axis_kb(kb: f64) -> String {
    const MB: f64 = 1024.0;
    const GB: f64 = 1024.0 * 1024.0;
    const TB: f64 = 1024.0 * 1024.0 * 1024.0;
    if kb >= TB {
        let tb = kb / TB;
        if (tb - tb.round()).abs() < 0.05 {
            format!("{:.0}T", tb)
        } else {
            format!("{:.1}T", tb)
        }
    } else if kb >= GB {
        let gb = kb / GB;
        if (gb - gb.round()).abs() < 0.05 {
            format!("{:.0}G", gb)
        } else {
            format!("{:.1}G", gb)
        }
    } else {
        let mb = (kb / MB).max(1.0);
        format!("{:.0}M", mb)
    }
}

fn format_ip_with_tag(
    ip: &str,
    local_campus_ip: &str,
    vps_remarks: &HashMap<String, String>,
    max_chars: usize,
) -> String {
    let full = if !local_campus_ip.is_empty() && ip == local_campus_ip {
        format!("{ip} (本机)")
    } else if let Some(srv) = vps_remarks.get(ip).filter(|s| !s.is_empty()) {
        format!("{ip} ({srv})")
    } else {
        ip.to_string()
    };
    truncate_chars(&full, max_chars)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn draw_legend_dot(ui: &mut egui::Ui, p: &Palette, color: Color32, label: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(body_text(label, 10.2, p.text_secondary));
        let (r, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
        ui.painter()
            .rect_filled(r.shrink(0.5), CornerRadius::same(2), color);
    });
}

fn tooltip_kv(ui: &mut egui::Ui, p: &Palette, k: &str, v: &str) {
    ui.horizontal(|ui| {
        ui.label(body_text(format!("{k}："), 10.5, p.text_muted));
        ui.label(bold_text(v, 10.5, p.text));
    });
}

fn draw_mini_chip_btn(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: Option<Icon>,
    label: &str,
    active: bool,
) -> egui::Response {
    let font = if active {
        egui::FontId::new(10.8, crate::ui::theme::bold_family())
    } else {
        egui::FontId::proportional(10.8)
    };
    let fg = if active { p.accent } else { p.text_secondary };
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, fg);
    let ic_w = if icon.is_some() { 15.0 } else { 0.0 };
    let w = (galley.size().x + ic_w + 16.0).max(40.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 25.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let (bg, stroke, text_col) = if active {
        (p.accent_soft, Stroke::new(1.1_f32, p.accent), p.accent)
    } else if resp.hovered() {
        (p.card_hover, Stroke::new(1.0_f32, p.border_strong), p.text)
    } else {
        (p.subtle, Stroke::new(1.0_f32, p.border), p.text_secondary)
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_SM),
        bg,
        stroke,
        StrokeKind::Inside,
    );
    let cy = rect.center().y;
    let mut tx = rect.left() + 8.0;
    if let Some(ic) = icon {
        let ir = Rect::from_center_size(Pos2::new(tx + 5.0, cy), Vec2::splat(11.0));
        icons::paint(ui.painter(), ir, ic, text_col);
        tx += 15.0;
    }
    ui.painter()
        .galley(Pos2::new(tx, cy - galley.size().y * 0.5), galley, text_col);
    resp
}

fn draw_dropdown_pill(
    ui: &mut egui::Ui,
    p: &Palette,
    leading: Icon,
    label: &str,
    highlighted: bool,
    max_width: f32,
) -> (Rect, egui::Response) {
    let font = egui::FontId::new(10.8, crate::ui::theme::bold_family());
    let g = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, p.text_secondary);
    let w = (g.size().x + 42.0).clamp(88.0, max_width);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 26.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let (bg, stroke, fg) = if highlighted {
        (p.accent_soft, Stroke::new(1.1_f32, p.accent), p.accent)
    } else if resp.hovered() {
        (p.card_hover, Stroke::new(1.0_f32, p.border_strong), p.text)
    } else {
        (p.subtle, Stroke::new(1.0_f32, p.border), p.text_secondary)
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_SM),
        bg,
        stroke,
        StrokeKind::Inside,
    );
    let cy = rect.center().y;
    let lead_r = Rect::from_center_size(Pos2::new(rect.left() + 12.5, cy), Vec2::splat(12.0));
    icons::paint(ui.painter(), lead_r, leading, fg);

    let chev_r = Rect::from_center_size(Pos2::new(rect.right() - 11.0, cy), Vec2::splat(10.0));
    icons::paint(ui.painter(), chev_r, Icon::ChevronDown, p.text_muted);

    let clip = Rect::from_min_max(
        Pos2::new(rect.left() + 22.0, rect.top()),
        Pos2::new(rect.right() - 19.0, rect.bottom()),
    );
    let g_draw = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::new(10.8, crate::ui::theme::bold_family()),
        fg,
    );
    ui.painter().with_clip_rect(clip).galley(
        Pos2::new(rect.left() + 22.0, cy - g_draw.size().y * 0.5),
        g_draw,
        fg,
    );
    (rect, resp)
}

fn draw_popover_row(
    ui: &mut egui::Ui,
    p: &Palette,
    width: f32,
    title: &str,
    sub: &str,
    selected: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 36.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if selected {
        ui.painter().rect(
            rect,
            CornerRadius::same(6),
            p.accent_soft,
            Stroke::new(1.0_f32, p.accent_border),
            StrokeKind::Inside,
        );
    } else if resp.hovered() {
        ui.painter().rect(
            rect,
            CornerRadius::same(6),
            p.card_hover,
            Stroke::new(1.0_f32, p.border),
            StrokeKind::Inside,
        );
    }
    let ic_r = Rect::from_center_size(
        Pos2::new(rect.left() + 13.0, rect.center().y),
        Vec2::splat(11.5),
    );
    icons::paint(
        ui.painter(),
        ic_r,
        if selected { Icon::Check } else { Icon::Router },
        if selected { p.accent } else { p.text_muted },
    );
    ui.painter().text(
        Pos2::new(rect.left() + 26.0, rect.top() + 11.5),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::new(11.2, crate::ui::theme::bold_family()),
        p.text,
    );
    ui.painter().text(
        Pos2::new(rect.left() + 26.0, rect.bottom() - 10.0),
        egui::Align2::LEFT_CENTER,
        sub,
        egui::FontId::proportional(9.8),
        p.text_muted,
    );
    resp.clicked()
}

fn paint_tag_pill(
    painter: &egui::Painter,
    left: f32,
    cy: f32,
    text: &str,
    fg: Color32,
    bg: Color32,
    border: Color32,
) -> f32 {
    let g = painter.layout_no_wrap(
        text.to_string(),
        egui::FontId::new(9.4, crate::ui::theme::bold_family()),
        fg,
    );
    let w = (g.size().x + 10.0).max(28.0);
    let r = Rect::from_min_size(Pos2::new(left, cy - 8.0), Vec2::new(w, 16.0));
    painter.rect(
        r,
        CornerRadius::same(4),
        bg,
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );
    painter.galley(
        Pos2::new(r.center().x - g.size().x * 0.5, cy - g.size().y * 0.5),
        g,
        fg,
    );
    r.right()
}

fn popover_shadow(p: &Palette) -> egui::Shadow {
    match p.mode {
        ThemeMode::Light => egui::Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: with_alpha(Color32::BLACK, 34),
        },
        ThemeMode::Dark => egui::Shadow {
            offset: [0, 8],
            blur: 22,
            spread: 0,
            color: with_alpha(Color32::BLACK, 125),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AccountProfile, RecentSession};
    use crate::traffic_history::ArchivedMonthState;

    fn find_in_shape(shape: &egui::Shape, needle: &str) -> Option<Pos2> {
        match shape {
            egui::Shape::Text(t) if t.galley.text() == needle => {
                Some(t.pos + t.galley.size() * 0.5)
            }
            egui::Shape::Vec(items) => items.iter().find_map(|s| find_in_shape(s, needle)),
            _ => None,
        }
    }

    fn find_text_pos(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<Pos2> {
        shapes.iter().find_map(|c| find_in_shape(&c.shape, needle))
    }

    #[test]
    fn renders_month_day_hour_views_and_toggles_ip_filter_on_row_click() {
        let dir = tempfile::tempdir().unwrap();
        let mut saved = Settings::default();
        saved.upsert_account(
            AccountProfile {
                id: "acc-main".into(),
                remark: "宿舍联通".into(),
                student_id: "2024010615".into(),
                carrier: "2".into(),
                monthly_quota_gb: 0,
            },
            true,
        );
        let mut creds = HashMap::new();
        creds.insert("acc-main".to_string(), true);

        let acct_key = self_service::account_fingerprint("2024010615");
        let now = Local::now();
        let now_unix = now.timestamp();
        let today_start = traffic_history::local_midnight_unix(now.date_naive()).unwrap();
        let base_s = (now_unix - 7200).max(today_start);
        let mut arch = AccountTrafficArchive::new(&acct_key);
        arch.merge_month_sessions(
            now.year(),
            now.month(),
            true,
            &[
                RecentSession {
                    login_unix_ms: base_s * 1000,
                    logout_unix_ms: Some((base_s + 1800) * 1000),
                    ip: "172.18.116.13".into(),
                    duration_secs: 1800,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 1024.0,
                    actual_up_mb: 256.0,
                },
                RecentSession {
                    login_unix_ms: (base_s + 600) * 1000,
                    logout_unix_ms: Some((base_s + 2400) * 1000),
                    ip: "172.16.24.195".into(),
                    duration_secs: 1800,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 512.0,
                    actual_up_mb: 128.0,
                },
            ],
            ArchivedMonthState {
                sealed: false,
                synced_at_unix: now_unix,
                ..Default::default()
            },
            now_unix,
        );
        assert!(traffic_history::upsert_account_archive(dir.path(), arch));

        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        let prop = fonts.families[&egui::FontFamily::Proportional].clone();
        fonts.families.insert(crate::ui::theme::bold_family(), prop);
        ctx.set_fonts(fonts);

        let mut state = TrafficStatsState::default();
        let ss = SelfServiceState {
            history_rev: 1,
            ..Default::default()
        };
        let mut vps_remarks = HashMap::new();
        vps_remarks.insert("172.18.116.13".into(), "4090服务器".into());

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let p = Palette::of(mode);
            for gran in [
                StatsGranularity::Month,
                StatsGranularity::Day,
                StatsGranularity::Hour,
            ] {
                state.query.granularity = gran;
                let out = ctx.run(egui::RawInput::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = draw_traffic_stats_page(
                            ui,
                            &p,
                            &mut state,
                            &saved,
                            &creds,
                            &ss,
                            "172.16.24.195",
                            &vps_remarks,
                            dir.path(),
                        );
                    });
                });
                assert!(find_text_pos(&out.shapes, "历史流量统计").is_some());
                assert!(find_text_pos(&out.shapes, "172.18.116.13").is_some());
            }
        }

        // 模拟点击终端排行中的服务器 IP 行，验证自动写入 IP 过滤条件
        let p = Palette::of(ThemeMode::Dark);
        let out_before = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = draw_traffic_stats_page(
                    ui,
                    &p,
                    &mut state,
                    &saved,
                    &creds,
                    &ss,
                    "172.16.24.195",
                    &vps_remarks,
                    dir.path(),
                );
            });
        });
        let ip_pos = find_text_pos(&out_before.shapes, "172.18.116.13").unwrap();
        for pressed in [true, false] {
            let input = egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(ip_pos),
                    egui::Event::PointerButton {
                        pos: ip_pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = draw_traffic_stats_page(
                        ui,
                        &p,
                        &mut state,
                        &saved,
                        &creds,
                        &ss,
                        "172.16.24.195",
                        &vps_remarks,
                        dir.path(),
                    );
                });
            });
        }
        assert_eq!(state.query.ip_filter, "172.18.116.13");

        // 模拟鼠标移到图表按天柱上方，验证首帧 0 延迟在柱旁弹出上下行明细卡片
        state.query.granularity = StatsGranularity::Day;
        let out_day = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = draw_traffic_stats_page(
                    ui,
                    &p,
                    &mut state,
                    &saved,
                    &creds,
                    &ss,
                    "172.16.24.195",
                    &vps_remarks,
                    dir.path(),
                );
            });
        });
        assert!(find_text_pos(&out_day.shapes, "每月").is_some());
        assert!(find_text_pos(&out_day.shapes, "每天").is_some());
        assert!(find_text_pos(&out_day.shapes, "每小时").is_some());
        assert!(
            find_text_pos(&out_day.shapes, &format!("本月总流量（{}月）", now.month())).is_some()
        );
        assert!(find_text_pos(&out_day.shapes, "点击某天看每小时流量").is_some());
        let today_tick = find_text_pos(&out_day.shapes, &format!("{}日", now.day())).unwrap();
        let hover_pos = Pos2::new(today_tick.x, today_tick.y - 40.0);
        let out_hover = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(hover_pos)],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = draw_traffic_stats_page(
                        ui,
                        &p,
                        &mut state,
                        &saved,
                        &creds,
                        &ss,
                        "172.16.24.195",
                        &vps_remarks,
                        dir.path(),
                    );
                });
            },
        );
        assert!(
            find_text_pos(&out_hover.shapes, "下行流量").is_some(),
            "鼠标移上柱子应立即在柱旁渲染明细卡片"
        );
        assert!(find_text_pos(&out_hover.shapes, "点击查看当天每小时流量 →").is_some());

        // 验证每小时视图默认直达「今天」并动态显示「今日总流量」
        state.query.granularity = StatsGranularity::Hour;
        let out_hour = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = draw_traffic_stats_page(
                    ui,
                    &p,
                    &mut state,
                    &saved,
                    &creds,
                    &ss,
                    "172.16.24.195",
                    &vps_remarks,
                    dir.path(),
                );
            });
        });
        assert!(find_text_pos(&out_hour.shapes, "今日总流量").is_some());
        assert!(find_text_pos(&out_hour.shapes, "今天").is_some());
        assert!(find_text_pos(&out_hour.shapes, "昨天").is_some());
    }

    #[test]
    fn calendar_popover_only_allows_clicking_days_with_actual_traffic() {
        let today = Local::now().date_naive();
        // 跳过每月 1、2 日无法在同月内构造两个更早历史日的极端情况，改测当前日与前几日或仅在 day >= 3 时测同月两日
        if today.day() < 3 {
            return;
        }
        let active_day = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap();
        let empty_day = NaiveDate::from_ymd_opt(today.year(), today.month(), 2).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let mut saved = Settings::default();
        saved.upsert_account(
            AccountProfile {
                id: "acc-cal".into(),
                remark: "日历测试".into(),
                student_id: "2024010615".into(),
                carrier: "2".into(),
                monthly_quota_gb: 0,
            },
            true,
        );
        let mut creds = HashMap::new();
        creds.insert("acc-cal".to_string(), true);

        let acct_key = self_service::account_fingerprint("2024010615");
        let active_start = traffic_history::local_midnight_unix(active_day).unwrap() + 3600;
        let today_start = traffic_history::local_midnight_unix(today).unwrap() + 60;
        let now_unix = Local::now().timestamp().max(today_start + 120);

        let mut arch = AccountTrafficArchive::new(&acct_key);
        arch.merge_month_sessions(
            today.year(),
            today.month(),
            true,
            &[
                // 1 号有流量（512 MB），2 号无流量（0 MB），今天有流量（128 MB）
                RecentSession {
                    login_unix_ms: active_start * 1000,
                    logout_unix_ms: Some((active_start + 1800) * 1000),
                    ip: "172.16.24.195".into(),
                    duration_secs: 1800,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 512.0,
                    actual_up_mb: 0.0,
                },
                RecentSession {
                    login_unix_ms: today_start * 1000,
                    logout_unix_ms: Some((today_start + 60) * 1000),
                    ip: "172.16.24.195".into(),
                    duration_secs: 60,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 128.0,
                    actual_up_mb: 0.0,
                },
            ],
            ArchivedMonthState {
                sealed: false,
                synced_at_unix: now_unix,
                ..Default::default()
            },
            now_unix,
        );
        assert!(traffic_history::upsert_account_archive(dir.path(), arch));

        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        let prop = fonts.families[&egui::FontFamily::Proportional].clone();
        fonts.families.insert(crate::ui::theme::bold_family(), prop);
        ctx.set_fonts(fonts);

        let mut state = TrafficStatsState::default();
        state.query.granularity = StatsGranularity::Hour;
        state.query.hour_window = HourWindow::CalendarDay(today);
        let ss = SelfServiceState {
            history_rev: 1,
            ..Default::default()
        };
        let p = Palette::of(ThemeMode::Dark);
        let vps_remarks = HashMap::new();

        let click_at = |ctx: &egui::Context, state: &mut TrafficStatsState, pos: Pos2| {
            let mut last_out = None;
            for pressed in [true, false] {
                let input = egui::RawInput {
                    events: vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                };
                last_out = Some(ctx.run(input, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let _ = draw_traffic_stats_page(
                            ui,
                            &p,
                            state,
                            &saved,
                            &creds,
                            &ss,
                            "172.16.24.195",
                            &vps_remarks,
                            dir.path(),
                        );
                    });
                }));
            }
            last_out.unwrap()
        };

        // 1. 点击日期胶囊按钮打开日历浮层
        let initial = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = draw_traffic_stats_page(
                    ui,
                    &p,
                    &mut state,
                    &saved,
                    &creds,
                    &ss,
                    "172.16.24.195",
                    &vps_remarks,
                    dir.path(),
                );
            });
        });
        let pill_label = format!("{}（今天）", today.format("%m月%d日"));
        let pill_pos = find_text_pos(&initial.shapes, &pill_label).unwrap();
        let _ = click_at(&ctx, &mut state, pill_pos);
        assert!(state.date_picker_open, "点击日期胶囊应展开日历面板");
        // egui 0.31 新出现的 Area 首帧为透明测量帧，推进一帧完成浮层可见渲染
        let pop_out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = draw_traffic_stats_page(
                    ui,
                    &p,
                    &mut state,
                    &saved,
                    &creds,
                    &ss,
                    "172.16.24.195",
                    &vps_remarks,
                    dir.path(),
                );
            });
        });
        assert!(find_text_pos(&pop_out.shapes, "有流量可点选").is_some());

        // 2. 点击无流量的 2 号（灰色禁用）：日历不关闭，选中日期保持不变
        let empty_pos = find_text_pos(&pop_out.shapes, &empty_day.day().to_string()).unwrap();
        let after_empty = click_at(&ctx, &mut state, empty_pos);
        assert!(
            state.date_picker_open,
            "点击无流量灰色日期不应选中或关闭日历"
        );
        assert_eq!(state.query.hour_window, HourWindow::CalendarDay(today));

        // 3. 点击有实际流量的 1 号：立即切换至 1 号并收起日历
        let active_pos = find_text_pos(&after_empty.shapes, &active_day.day().to_string()).unwrap();
        let _ = click_at(&ctx, &mut state, active_pos);
        assert!(!state.date_picker_open, "点击有流量日期后应自动收起日历");
        assert_eq!(state.query.hour_window, HourWindow::CalendarDay(active_day));
    }

    #[test]
    fn hourly_chart_merges_unsplit_long_session_into_wide_period_block_with_plain_hover_note() {
        let dir = tempfile::tempdir().unwrap();
        let mut saved = Settings::default();
        saved.upsert_account(
            AccountProfile {
                id: "acc-span".into(),
                remark: "时段合并测试".into(),
                student_id: "2024010615".into(),
                carrier: "2".into(),
                monthly_quota_gb: 0,
            },
            true,
        );
        let mut creds = HashMap::new();
        creds.insert("acc-span".to_string(), true);

        let target_day = Local::now().date_naive().pred_opt().unwrap();
        let day_start = traffic_history::local_midnight_unix(target_day).unwrap();
        let now_unix = Local::now().timestamp().max(day_start + 30 * 3600);
        let acct_key = self_service::account_fingerprint("2024010615");
        let mut arch = AccountTrafficArchive::new(&acct_key);
        arch.merge_month_sessions(
            target_day.year(),
            target_day.month(),
            true,
            &[
                RecentSession {
                    login_unix_ms: day_start * 1000,
                    logout_unix_ms: Some((day_start + 60) * 1000),
                    ip: "172.18.116.13".into(),
                    duration_secs: 60,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 4.0,
                    actual_up_mb: 0.0,
                },
                RecentSession {
                    login_unix_ms: (day_start + 60) * 1000,
                    logout_unix_ms: Some((day_start + 8 * 3600 + 61) * 1000),
                    ip: "172.18.116.13".into(),
                    duration_secs: 8 * 3600 + 1,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 1796.0,
                    actual_up_mb: 248.0,
                },
            ],
            ArchivedMonthState {
                sealed: false,
                synced_at_unix: now_unix,
                ..Default::default()
            },
            now_unix,
        );
        assert!(traffic_history::upsert_account_archive(dir.path(), arch));

        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        let prop = fonts.families[&egui::FontFamily::Proportional].clone();
        fonts.families.insert(crate::ui::theme::bold_family(), prop);
        ctx.set_fonts(fonts);

        let mut state = TrafficStatsState::default();
        state.query.granularity = StatsGranularity::Hour;
        state.query.hour_window = HourWindow::CalendarDay(target_day);
        let ss = SelfServiceState {
            history_rev: 1,
            ..Default::default()
        };
        let p = Palette::of(ThemeMode::Dark);
        let vps_remarks = HashMap::new();

        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = draw_traffic_stats_page(
                    ui,
                    &p,
                    &mut state,
                    &saved,
                    &creds,
                    &ss,
                    "172.16.24.195",
                    &vps_remarks,
                    dir.path(),
                );
            });
        });

        assert!(
            find_text_pos(&out.shapes, "00:00–08:01 · 2.00 GB").is_some(),
            "未分时跨多小时账单应在宽块顶部直接标出时间段与总流量"
        );
        let expected_period = format!("{} 00:00–08:01", target_day.format("%Y-%m-%d"));
        assert!(
            find_text_pos(&out.shapes, &expected_period).is_some(),
            "最高时段卡片应同步显示合并后的时间段"
        );

        let tick_2h = find_text_pos(&out.shapes, "2时").unwrap();
        let hover_pos = Pos2::new(tick_2h.x, tick_2h.y - 50.0);
        let hover_out = ctx.run(
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(hover_pos)],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = draw_traffic_stats_page(
                        ui,
                        &p,
                        &mut state,
                        &saved,
                        &creds,
                        &ss,
                        "172.16.24.195",
                        &vps_remarks,
                        dir.path(),
                    );
                });
            },
        );
        assert!(find_text_pos(&hover_out.shapes, "平均每小时").is_some());
        assert!(find_text_pos(&hover_out.shapes, "校园网未分时，按该时间段合并统计").is_some());
    }
}
