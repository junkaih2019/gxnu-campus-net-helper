//! 实验室共享服务器（VPS）管理与一键校园网认证面板。
//!
//! 支持：
//! - 登记多台校园内网 Ubuntu / Linux 服务器（支持粘贴完整 `ssh` 命令自动提取用户名、地址与端口）；
//! - 任选「SSH 免密密钥 / Config」或「Windows 凭据管理器加密保存的 SSH 密码」；
//! - 为每台服务器独立绑定指定校园网账号，一键执行「先测是否已在网 → 未在线再登录」与「防误踢安全注销」。

use std::collections::HashMap;
use std::time::Instant;

use chrono::{Local, TimeZone};
use eframe::egui::{self, CornerRadius, CursorIcon, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};

use crate::models::{
    parse_ssh_target_input, AccountProfile, IpMonthlyUsage, LabVpsProfile, LabVpsStatus,
    OnlineDevice, SelfServiceState, Settings, VpsAuthMode, VpsNetState, VpsSessionOwner,
};
use crate::ssh_config::DiscoveredSshHost;
use crate::ui::charts::{format_duration_short, format_mb_compact};
use crate::ui::icons::{self, Icon};
use crate::ui::settings::{row_divider, styled_text_box};
use crate::ui::theme::{
    body_text, bold_text, carrier_label, lerp_color, mono_text, with_alpha, Palette, ThemeMode,
    RADIUS_MD, RADIUS_SM,
};
use crate::ui::widgets::{
    accent_card, badge, card, icon_button, primary_button, secondary_button, section_heading,
    segmented_control,
};

pub struct LabVpsForm {
    pub open: bool,
    pub auto_opened_empty: bool,
    /// `None` 表示按默认策略（未配置任何服务器时自动展开，已有服务器时默认收起）；`Some(bool)` 为当前会话手动展开/收起。
    pub discovery_override: Option<bool>,
    pub editing_id: Option<String>,
    pub name: String,
    pub host: String,
    pub ssh_user: String,
    pub ssh_port_text: String,
    pub auth_mode_idx: usize,
    pub identity_file: String,
    pub ssh_password: String,
    pub show_password: bool,
    pub preferred_account_id: String,
    pub request_host_focus: bool,
    pub request_password_focus: bool,
    pub test_note: Option<(String, bool)>,
    /// 二次点击确认删除状态 `(vps_id, clicked_at)`。
    pub pending_delete: Option<(String, Instant)>,
    /// 当前打开的账号选择浮层 `(vps_id_or_form, anchor_rect)`。
    pub account_picker: Option<(String, Rect)>,
    pub picker_just_clicked: bool,
}

impl Default for LabVpsForm {
    fn default() -> Self {
        Self {
            open: false,
            auto_opened_empty: false,
            discovery_override: None,
            editing_id: None,
            name: String::new(),
            host: String::new(),
            ssh_user: String::new(),
            ssh_port_text: "22".to_string(),
            auth_mode_idx: 0,
            identity_file: String::new(),
            ssh_password: String::new(),
            show_password: false,
            preferred_account_id: String::new(),
            request_host_focus: false,
            request_password_focus: false,
            test_note: None,
            pending_delete: None,
            account_picker: None,
            picker_just_clicked: false,
        }
    }
}

impl LabVpsForm {
    pub fn start_new(&mut self, default_account_id: &str) {
        self.open = true;
        self.editing_id = None;
        self.name.clear();
        self.host.clear();
        self.ssh_user.clear();
        self.ssh_port_text = "22".to_string();
        self.auth_mode_idx = 0;
        self.identity_file.clear();
        self.ssh_password.clear();
        self.show_password = false;
        self.preferred_account_id = default_account_id.to_string();
        self.request_host_focus = true;
        self.request_password_focus = false;
        self.test_note = None;
    }

    pub fn load_existing(&mut self, vps: &LabVpsProfile) {
        self.open = true;
        self.editing_id = Some(vps.id.clone());
        self.name = vps.name.clone();
        self.host = vps.host.clone();
        self.ssh_user = vps.ssh_user.clone();
        self.ssh_port_text = vps.ssh_port.to_string();
        self.auth_mode_idx = match vps.auth_mode {
            VpsAuthMode::KeyOrConfig => 0,
            VpsAuthMode::Password => 1,
        };
        self.identity_file = vps.identity_file.clone();
        self.ssh_password.clear();
        self.show_password = false;
        self.preferred_account_id = vps.preferred_account_id.clone();
        self.request_host_focus = false;
        self.request_password_focus = false;
        self.test_note = None;
    }

    pub fn load_existing_for_password(&mut self, vps: &LabVpsProfile) {
        self.load_existing(vps);
        self.auth_mode_idx = 1;
        self.request_password_focus = true;
    }

    pub fn auth_mode(&self) -> VpsAuthMode {
        if self.auth_mode_idx == 1 {
            VpsAuthMode::Password
        } else {
            VpsAuthMode::KeyOrConfig
        }
    }

    /// 当用户在地址栏粘贴 `ssh -p 2222 ubuntu@172.16.24.88` 时自动拆解填充用户名与端口。
    pub fn normalize_inline_ssh_command(&mut self) {
        let raw = self.host.trim();
        let looks_composite = raw.contains(' ')
            || raw.contains('@')
            || raw.starts_with("ssh://")
            || raw.starts_with("SSH://")
            || (raw.matches(':').count() == 1 && !raw.starts_with('['));
        if !looks_composite {
            return;
        }
        if let Some((user_opt, clean_host, port_opt)) = parse_ssh_target_input(raw) {
            self.host = clean_host;
            if let Some(u) = user_opt {
                if self.ssh_user.trim().is_empty() {
                    self.ssh_user = u;
                }
            }
            if let Some(port) = port_opt {
                if self.ssh_port_text.trim().is_empty() || self.ssh_port_text.trim() == "22" {
                    self.ssh_port_text = port.to_string();
                }
            }
        }
    }

    pub fn to_draft_profile(&self, id: String) -> Result<LabVpsProfile, String> {
        let mut temp_host = self.host.clone();
        let mut temp_user = self.ssh_user.clone();
        let mut temp_port: Option<u16> = None;
        if let Some((u, h, p)) = parse_ssh_target_input(&self.host) {
            temp_host = h;
            if temp_user.trim().is_empty() {
                if let Some(extracted_u) = u {
                    temp_user = extracted_u;
                }
            }
            temp_port = p;
        }
        if temp_host.trim().is_empty() {
            return Err("请填写实验室服务器的内网 IP 或主机名".to_string());
        }
        let parsed_port = if self.ssh_port_text.trim().is_empty() {
            temp_port.unwrap_or(22)
        } else {
            let p = self
                .ssh_port_text
                .trim()
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| "SSH 端口需为 1 ~ 65535 之间的整数".to_string())?;
            if p == 22 {
                temp_port.unwrap_or(22)
            } else {
                p
            }
        };

        Ok(LabVpsProfile {
            id,
            name: self.name.trim().to_string(),
            host: temp_host,
            ssh_port: parsed_port,
            ssh_user: temp_user,
            auth_mode: self.auth_mode(),
            identity_file: self.identity_file.trim().to_string(),
            preferred_account_id: self.preferred_account_id.trim().to_string(),
        }
        .normalized())
    }
}

#[derive(Default)]
pub struct LabVpsActions {
    pub probe_one: Option<String>,
    pub probe_all: bool,
    pub login_vps: Option<(String, String)>,
    pub logout_vps: Option<String>,
    pub save_vps: bool,
    pub test_draft: bool,
    pub delete_vps: Option<String>,
    pub bind_account: Option<(String, String)>,
    pub open_account_settings: bool,
    /// 用户在服务器账号下拉中选中了尚未保存密码的账号：跳转设置页并定位到该账号补填密码。
    pub need_password_for: Option<String>,
    pub import_ssh_host: Option<DiscoveredSshHost>,
    pub import_all_ssh_hosts: bool,
    pub ignore_ssh_host: Option<String>,
    pub rescan_ssh_config: bool,
    pub copy_ssh_cmd: Option<(String, String)>,
}

#[allow(clippy::too_many_arguments)]
pub fn draw_vps_view(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    p: &Palette,
    form: &mut LabVpsForm,
    saved: &Settings,
    statuses: &HashMap<String, LabVpsStatus>,
    vps_creds: &HashMap<String, bool>,
    account_creds: &HashMap<String, bool>,
    self_service: &SelfServiceState,
    unregistered_ssh: &[DiscoveredSshHost],
    testing_draft: bool,
) -> LabVpsActions {
    let mut actions = LabVpsActions::default();
    form.picker_just_clicked = false;

    if let Some((_, at)) = &form.pending_delete {
        if at.elapsed().as_secs() >= 4 {
            form.pending_delete = None;
        }
    }

    if saved.lab_vps_list.is_empty()
        && !unregistered_ssh.is_empty()
        && form.discovery_override.is_none()
    {
        // 仅在尚未登记任何服务器时默认展开一次，方便首次连续挑选多台内网服务器加入
        form.discovery_override = Some(true);
    }
    let show_discovery = !unregistered_ssh.is_empty() && form.discovery_override == Some(true);
    if saved.lab_vps_list.is_empty() && !show_discovery && !form.open && !form.auto_opened_empty {
        form.auto_opened_empty = true;
        form.start_new(&saved.active_account_id);
    }

    let online_count = saved
        .lab_vps_list
        .iter()
        .filter(|v| {
            statuses
                .get(&v.id)
                .is_some_and(|s| s.state == VpsNetState::Online)
        })
        .count();
    let any_busy = saved
        .lab_vps_list
        .iter()
        .any(|v| statuses.get(&v.id).is_some_and(|s| s.state.is_busy()));

    // 1. 顶部概览与快捷操作栏（先分配右侧按钮宽度，再渲染左侧标题与截断副标题，彻底杜绝文字与按钮重叠）
    card(ui, p, |ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 38.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                if !form.open {
                    if primary_button(ui, p, Some(Icon::Plus), "登记服务器").clicked() {
                        form.start_new(&saved.active_account_id);
                    }
                } else if (!saved.lab_vps_list.is_empty() || show_discovery)
                    && secondary_button(ui, p, Some(Icon::Close), "收起表单").clicked()
                {
                    form.open = false;
                    form.editing_id = None;
                    form.test_note = None;
                }

                if !saved.lab_vps_list.is_empty()
                    && ui
                        .add_enabled_ui(!any_busy, |ui| {
                            secondary_button(ui, p, Some(Icon::Refresh), "全部检测").clicked()
                        })
                        .inner
                {
                    actions.probe_all = true;
                }

                let left_w = (ui.available_width() - 8.0).max(120.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(left_w, 38.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            section_heading(
                                ui,
                                Icon::Server,
                                p.accent,
                                "实验室共享服务器",
                                p.text,
                                22.0,
                            );
                            if !saved.lab_vps_list.is_empty() {
                                badge(
                                    ui,
                                    if online_count > 0 { p.ok } else { p.neutral },
                                    if online_count > 0 {
                                        p.ok_soft
                                    } else {
                                        p.neutral_soft
                                    },
                                    if online_count > 0 {
                                        p.ok_border
                                    } else {
                                        p.neutral_border
                                    },
                                    &format!("{online_count} / {} 台在线", saved.lab_vps_list.len()),
                                );
                            }
                            if let Some(data) =
                                self_service.data.as_ref().filter(|d| d.has_live_snapshot())
                            {
                                if let Some(max) = data.max_online_devices {
                                    let used = data.online_devices.len();
                                    let at_cap = used >= max as usize;
                                    badge(
                                        ui,
                                        if at_cap { p.warn } else { p.accent },
                                        if at_cap { p.warn_soft } else { p.accent_soft },
                                        if at_cap {
                                            p.warn_border
                                        } else {
                                            p.accent_border
                                        },
                                        &format!("当前账号并发 {used} / {max}"),
                                    )
                                    .on_hover_text("当前活跃校园网学号已占用的并发在线终端数");
                                }
                            }
                        });
                        let total_srv_mb: f64 = saved
                            .lab_vps_list
                            .iter()
                            .filter_map(|v| {
                                lookup_vps_portal_metrics(self_service, v, statuses.get(&v.id))
                                    .0
                                    .map(IpMonthlyUsage::total_mb)
                            })
                            .sum();
                        let srv_cache_lbl = self_service
                            .data
                            .as_ref()
                            .and_then(|d| d.cache_age_label(Local::now().timestamp()));
                        let sub_desc = match (total_srv_mb > 0.05, &srv_cache_lbl) {
                            (true, Some(lbl)) => format!(
                                "已登记服务器本月累计消耗 {}（{lbl}，连入校园网后自动刷新）",
                                format_mb_compact(total_srv_mb)
                            ),
                            (true, None) => format!(
                                "已登记服务器本月累计消耗 {} · 登录前自动验在线防重登，注销前核对学号防误踢",
                                format_mb_compact(total_srv_mb)
                            ),
                            (false, _) => {
                                "SSH 直连检测校园网状态 · 已在线自动跳过不重登，注销前核对账号归属防误踢"
                                    .to_string()
                            }
                        };
                        ui.add(
                            egui::Label::new(body_text(&sub_desc, 10.8, p.text_muted)).truncate(),
                        );
                    },
                );
            },
        );
    });

    ui.add_space(10.0);

    // 2. 主滚动区：新增/编辑表单 + 按需展开的 SSH 配置候选列表 + 已登记服务器卡片列表
    egui::ScrollArea::vertical()
        .id_salt("lab_vps_scroll_area")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;

            if form.open {
                draw_vps_editor_card(
                    ui,
                    p,
                    form,
                    saved,
                    vps_creds,
                    unregistered_ssh,
                    show_discovery,
                    testing_draft,
                    &mut actions,
                );
            }

            if show_discovery {
                draw_ssh_discovery_card(ui, p, form, unregistered_ssh, &mut actions);
            }

            if saved.lab_vps_list.is_empty() && !show_discovery {
                card(ui, p, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(8.0);
                        ui.label(bold_text("尚未登记实验室服务器", 13.0, p.text_secondary));
                        ui.add_space(2.0);
                        ui.label(body_text(
                            "在上方填写实验室 Ubuntu 服务器的内网 IP 与 SSH 账号后保存，即可随时一键检测与登录校园网",
                            11.2,
                            p.text_muted,
                        ));
                        ui.add_space(8.0);
                    });
                });
            } else {
                let grid_w = ui.available_width();
                let gap = 10.0_f32;
                let now_unix = Local::now().timestamp();
                if grid_w >= 540.0 {
                    let col_w = ((grid_w - gap) * 0.5).floor();
                    for pair in saved.lab_vps_list.chunks(2) {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for vps in pair {
                                let st = statuses.get(&vps.id);
                                let has_ssh_pwd = vps_creds.get(&vps.id).copied().unwrap_or(false);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(col_w, 10.0),
                                    egui::Layout::top_down(egui::Align::LEFT),
                                    |ui| {
                                        draw_bento_vps_card(
                                            ctx,
                                            ui,
                                            p,
                                            vps,
                                            st,
                                            has_ssh_pwd,
                                            saved,
                                            account_creds,
                                            self_service,
                                            now_unix,
                                            col_w,
                                            form,
                                            &mut actions,
                                        );
                                    },
                                );
                            }
                        });
                    }
                } else {
                    for vps in &saved.lab_vps_list {
                        let st = statuses.get(&vps.id);
                        let has_ssh_pwd = vps_creds.get(&vps.id).copied().unwrap_or(false);
                        draw_bento_vps_card(
                            ctx,
                            ui,
                            p,
                            vps,
                            st,
                            has_ssh_pwd,
                            saved,
                            account_creds,
                            self_service,
                            now_unix,
                            grid_w,
                            form,
                            &mut actions,
                        );
                    }
                }
            }
        });

    draw_vps_account_picker_popover(ctx, p, form, saved, statuses, account_creds, &mut actions);
    actions
}

fn draw_ssh_discovery_card(
    ui: &mut egui::Ui,
    p: &Palette,
    form: &mut LabVpsForm,
    unregistered_ssh: &[DiscoveredSshHost],
    actions: &mut LabVpsActions,
) {
    accent_card(ui, p, p.accent, |ui| {
        ui.spacing_mut().item_spacing.y = 6.0;

        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 28.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if icon_button(
                    ui,
                    p,
                    Icon::Close,
                    Vec2::splat(24.0),
                    11.5,
                    false,
                    "收起此 SSH 候选列表（后续可在「登记服务器」内随时再次展开）",
                )
                .clicked()
                {
                    form.discovery_override = Some(false);
                }
                if icon_button(
                    ui,
                    p,
                    Icon::Refresh,
                    Vec2::splat(24.0),
                    11.5,
                    false,
                    "重新读取 ~/.ssh/config 并恢复已忽略的候选主机",
                )
                .clicked()
                {
                    actions.rescan_ssh_config = true;
                }
                if unregistered_ssh.len() > 1
                    && primary_button(
                        ui,
                        p,
                        Some(Icon::Plus),
                        &format!("一键全部加入 ({})", unregistered_ssh.len()),
                    )
                    .clicked()
                {
                    actions.import_all_ssh_hosts = true;
                }

                let rem_w = ui.available_width().max(120.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(rem_w, 24.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        section_heading(
                            ui,
                            Icon::Terminal,
                            p.accent,
                            "检测到本机 SSH 配置文件",
                            p.text,
                            24.0,
                        );
                        badge(
                            ui,
                            p.accent,
                            p.accent_soft,
                            p.accent_border,
                            &format!("发现 {} 台未加入", unregistered_ssh.len()),
                        );
                        ui.label(body_text("源自 ~/.ssh/config", 10.8, p.text_muted));
                    },
                );
            },
        );

        for cand in unregistered_ssh {
            let row_w = ui.available_width();
            let (row_rect, _) = ui.allocate_exact_size(Vec2::new(row_w, 38.0), Sense::hover());
            let hovered = ui.rect_contains_pointer(row_rect);
            ui.painter().rect(
                row_rect,
                CornerRadius::same(RADIUS_SM),
                if hovered { p.card_hover } else { p.subtle },
                Stroke::new(1.0_f32, if hovered { p.border_strong } else { p.divider }),
                StrokeKind::Inside,
            );

            let inner = row_rect.shrink2(Vec2::new(10.0, 4.0));
            let mut row_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(inner)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            row_ui.spacing_mut().item_spacing.x = 7.0;

            let ic_r = Rect::from_center_size(
                Pos2::new(inner.left() + 8.0, inner.center().y),
                Vec2::splat(13.5),
            );
            icons::paint(row_ui.painter(), ic_r, Icon::Server, p.accent);
            row_ui.add_space(16.0);

            let has_distinct_alias = !cand.alias.eq_ignore_ascii_case(&cand.hostname);
            let primary_name = if has_distinct_alias {
                cand.alias.as_str()
            } else {
                cand.hostname.as_str()
            };
            row_ui.label(bold_text(primary_name, 12.2, p.text));
            row_ui.label(mono_text(
                format!("({})", cand.summary_endpoint()),
                10.8,
                p.text_muted,
            ));

            if cand.is_campus_or_lan {
                badge(&mut row_ui, p.ok, p.ok_soft, p.ok_border, "校园/内网");
            }
            if !cand.identity_file.is_empty() {
                badge(
                    &mut row_ui,
                    p.neutral,
                    p.neutral_soft,
                    p.neutral_border,
                    "含密钥",
                );
            }
            if cand.uses_proxy_routing {
                badge(
                    &mut row_ui,
                    p.neutral,
                    p.neutral_soft,
                    p.neutral_border,
                    "跳板路由",
                );
            }

            row_ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                if icon_button(
                    ui,
                    p,
                    Icon::Close,
                    Vec2::splat(24.0),
                    11.0,
                    false,
                    "忽略该主机（后续不再在候选列表中展示）",
                )
                .clicked()
                {
                    actions.ignore_ssh_host = Some(cand.ignore_key());
                }

                let join_clicked = if unregistered_ssh.len() == 1 {
                    primary_button(ui, p, Some(Icon::Plus), "一键加入").clicked()
                } else {
                    secondary_button(ui, p, Some(Icon::Plus), "加入").clicked()
                };
                if join_clicked {
                    actions.import_ssh_host = Some(cand.clone());
                }
            });
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_vps_editor_card(
    ui: &mut egui::Ui,
    p: &Palette,
    form: &mut LabVpsForm,
    saved: &Settings,
    vps_creds: &HashMap<String, bool>,
    unregistered_ssh: &[DiscoveredSshHost],
    show_discovery: bool,
    testing_draft: bool,
    actions: &mut LabVpsActions,
) {
    let is_editing = form.editing_id.is_some();
    let editing_has_pwd = form
        .editing_id
        .as_ref()
        .and_then(|id| vps_creds.get(id).copied())
        .unwrap_or(false);

    card(ui, p, |ui| {
        ui.spacing_mut().item_spacing.y = 6.0;

        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 26.0),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if !is_editing {
                    if show_discovery {
                        if secondary_button(ui, p, Some(Icon::Close), "收起 SSH 候选").clicked()
                        {
                            form.discovery_override = Some(false);
                        }
                    } else if !unregistered_ssh.is_empty() {
                        if secondary_button(
                            ui,
                            p,
                            Some(Icon::Terminal),
                            &format!("从 SSH 配置导入 ({})", unregistered_ssh.len()),
                        )
                        .on_hover_text("展开本机 ~/.ssh/config 中尚未加入的服务器候选列表")
                        .clicked()
                        {
                            form.discovery_override = Some(true);
                        }
                    } else if secondary_button(ui, p, Some(Icon::Refresh), "扫描 ~/.ssh/config")
                        .on_hover_text("重新读取本机 ~/.ssh/config 并恢复已忽略的候选主机")
                        .clicked()
                    {
                        form.discovery_override = Some(true);
                        actions.rescan_ssh_config = true;
                    }
                }

                let rem_w = ui.available_width().max(120.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(rem_w, 24.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        let heading = if is_editing {
                            "编辑实验室服务器"
                        } else {
                            "登记新的实验室服务器"
                        };
                        section_heading(ui, Icon::Terminal, p.accent, heading, p.text, 22.0);
                        badge(
                            ui,
                            p.accent,
                            p.accent_soft,
                            p.accent_border,
                            "Ubuntu / Linux SSH",
                        );
                    },
                );
            },
        );

        let total_w = ui.available_width();
        let sep_pad = 12.0_f32;
        let left_w = ((total_w - sep_pad * 2.0 - 1.0) * 0.48).floor().max(180.0);
        let right_w = (total_w - left_w - sep_pad * 2.0 - 1.0).max(180.0);
        let cols_h = 108.0_f32;
        let mut no_focus = false;

        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;

            // 左栏：服务器地址 + SSH 用户名与端口
            ui.allocate_ui_with_layout(
                Vec2::new(left_w, cols_h),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.label(body_text("内网地址或 SSH 连接串", 11.2, p.text_secondary));
                    let host_resp = styled_text_box(
                        ui,
                        p,
                        "vps_form_host",
                        left_w,
                        Some(Icon::Globe),
                        &mut form.host,
                        "如 172.16.24.88 或 ssh -p 22 ubuntu@...",
                        false,
                        None,
                        &mut form.request_host_focus,
                    );
                    if host_resp.lost_focus() {
                        form.normalize_inline_ssh_command();
                    }

                    ui.add_space(6.0);
                    let port_w = 78.0_f32;
                    let gap = 8.0_f32;
                    let user_w = (left_w - port_w - gap).max(90.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.label(body_text("SSH 用户名", 11.2, p.text_secondary));
                            styled_text_box(
                                ui,
                                p,
                                "vps_form_user",
                                user_w,
                                Some(Icon::User),
                                &mut form.ssh_user,
                                "如 ubuntu / lab",
                                false,
                                None,
                                &mut no_focus,
                            );
                        });
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.label(body_text("端口", 11.2, p.text_secondary));
                            styled_text_box(
                                ui,
                                p,
                                "vps_form_port",
                                port_w,
                                None,
                                &mut form.ssh_port_text,
                                "22",
                                false,
                                None,
                                &mut no_focus,
                            );
                        });
                    });
                },
            );

            let (sep_r, _) =
                ui.allocate_exact_size(Vec2::new(sep_pad * 2.0 + 1.0, cols_h), Sense::hover());
            ui.painter().line_segment(
                [
                    Pos2::new(sep_r.center().x, sep_r.top() + 2.0),
                    Pos2::new(sep_r.center().x, sep_r.bottom() - 2.0),
                ],
                Stroke::new(1.0_f32, p.divider),
            );

            // 右栏：认证方式 + 密钥路径/密码 + 备注名
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, cols_h),
                egui::Layout::top_down(egui::Align::LEFT),
                |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    let name_w = (right_w * 0.44).floor().max(100.0);
                    let mode_gap = 8.0_f32;
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = mode_gap;
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.label(body_text("SSH 认证方式", 11.2, p.text_secondary));
                            segmented_control(
                                ui,
                                p,
                                "vps_auth_mode_seg",
                                &mut form.auth_mode_idx,
                                &["免密密钥", "密码认证"],
                            );
                        });
                        let rem_w = ui.available_width().max(name_w * 0.6);
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.label(body_text("服务器备注（选填）", 11.2, p.text_secondary));
                            styled_text_box(
                                ui,
                                p,
                                "vps_form_name",
                                rem_w,
                                None,
                                &mut form.name,
                                "如：4090 训练机",
                                false,
                                None,
                                &mut no_focus,
                            );
                        });
                    });

                    ui.add_space(6.0);
                    if form.auth_mode() == VpsAuthMode::KeyOrConfig {
                        ui.label(body_text(
                            "私钥路径（选填，留空自动使用 ~/.ssh 默认密钥与 config）",
                            11.2,
                            p.text_secondary,
                        ));
                        styled_text_box(
                            ui,
                            p,
                            "vps_form_identity",
                            right_w,
                            Some(Icon::Key),
                            &mut form.identity_file,
                            "如 C:\\Users\\你的用户名\\.ssh\\id_ed25519",
                            false,
                            None,
                            &mut no_focus,
                        );
                    } else {
                        ui.label(body_text(
                            "SSH 登录密码（加密存入 Windows 凭据管理器）",
                            11.2,
                            p.text_secondary,
                        ));
                        let pwd_hint = if is_editing && editing_has_pwd {
                            "已保存 SSH 密码（留空不修改）"
                        } else {
                            "输入该服务器的 SSH 登录密码"
                        };
                        let has_input = !form.ssh_password.is_empty();
                        if !has_input {
                            form.show_password = false;
                        }
                        let mask = !form.show_password;
                        let eye = if has_input {
                            Some(&mut form.show_password)
                        } else {
                            None
                        };
                        styled_text_box(
                            ui,
                            p,
                            "vps_form_password",
                            right_w,
                            Some(Icon::Key),
                            &mut form.ssh_password,
                            pwd_hint,
                            mask,
                            eye,
                            &mut form.request_password_focus,
                        );
                    }
                },
            );
        });

        if let Some((note, is_err)) = &form.test_note {
            let (fg, bg, bd) = if *is_err {
                (p.danger, p.danger_soft, p.danger_border)
            } else {
                (p.ok, p.ok_soft, p.ok_border)
            };
            egui::Frame::new()
                .fill(bg)
                .stroke(Stroke::new(1.0_f32, bd))
                .corner_radius(CornerRadius::same(RADIUS_SM))
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.add(egui::Label::new(body_text(note, 11.0, fg)).wrap());
                });
        }

        row_divider(ui, p);

        // 底栏：左侧默认校园网账号选择，右侧 [取消] [测试连接] [保存服务器]
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 30.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(body_text("默认登录账号：", 11.2, p.text_secondary));
                let resolved_acc = resolve_account_by_id(saved, &form.preferred_account_id);
                let (clicked, rect) = draw_vps_account_chip(ui, p, saved, resolved_acc, 186.0);
                if clicked {
                    form.picker_just_clicked = true;
                    let key = "__form__".to_string();
                    if form.account_picker.as_ref().is_some_and(|(k, _)| k == &key) {
                        form.account_picker = None;
                    } else if saved.accounts.is_empty() {
                        actions.open_account_settings = true;
                    } else {
                        form.account_picker = Some((key, rect));
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let save_lbl = if is_editing {
                        "保存修改"
                    } else {
                        "保存服务器"
                    };
                    if primary_button(ui, p, Some(Icon::Check), save_lbl).clicked() {
                        form.normalize_inline_ssh_command();
                        actions.save_vps = true;
                    }

                    let test_lbl = if testing_draft {
                        "测试连接中…"
                    } else {
                        "测试连接"
                    };
                    if ui
                        .add_enabled_ui(!testing_draft, |ui| {
                            secondary_button(ui, p, Some(Icon::Refresh), test_lbl).clicked()
                        })
                        .inner
                    {
                        form.normalize_inline_ssh_command();
                        actions.test_draft = true;
                    }

                    if !saved.lab_vps_list.is_empty()
                        && secondary_button(ui, p, None, "取消").clicked()
                    {
                        form.open = false;
                        form.editing_id = None;
                        form.test_note = None;
                    }
                });
            },
        );
    });
}

fn lookup_vps_portal_metrics<'a>(
    self_service: &'a SelfServiceState,
    vps: &LabVpsProfile,
    status: Option<&LabVpsStatus>,
) -> (Option<&'a IpMonthlyUsage>, Option<&'a OnlineDevice>, i64) {
    let Some(data) = &self_service.data else {
        return (None, None, 0);
    };
    let pip = status.map(|s| s.portal_ip.trim()).unwrap_or("");
    let host = vps.host.trim();
    let usage = (!pip.is_empty())
        .then(|| data.usage_for_ip(pip))
        .flatten()
        .or_else(|| data.usage_for_ip(host));
    let online_dev = (!pip.is_empty())
        .then(|| data.matched_device(pip))
        .flatten()
        .or_else(|| data.matched_device(host));
    (usage, online_dev, data.fetched_at_unix)
}

#[allow(clippy::too_many_arguments)]
fn draw_bento_vps_card(
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    p: &Palette,
    vps: &LabVpsProfile,
    status: Option<&LabVpsStatus>,
    has_ssh_pwd: bool,
    saved: &Settings,
    account_creds: &HashMap<String, bool>,
    self_service: &SelfServiceState,
    now_unix: i64,
    card_w: f32,
    form: &mut LabVpsForm,
    actions: &mut LabVpsActions,
) {
    let state = status.map(|s| s.state).unwrap_or(VpsNetState::Unknown);
    let owner = status.map(|s| s.owner).unwrap_or_default();
    let busy = state.is_busy();
    if busy {
        ctx.request_repaint_after(std::time::Duration::from_millis(250));
    }

    let _ = account_creds;
    let (tile_fg, tile_bg, tile_bd, badge_fg, badge_bg, badge_bd, state_label, card_bd) =
        match state {
            VpsNetState::Online => {
                let lbl = status
                    .map(|s| s.online_account_carrier_tag())
                    .unwrap_or_else(|| "校园网在线".to_string());
                match owner {
                    VpsSessionOwner::CurrentUser => (
                        p.ok,
                        p.ok_soft,
                        p.ok_border,
                        p.ok,
                        p.ok_soft,
                        p.ok_border,
                        lbl,
                        lerp_color(p.border, p.ok, 0.48),
                    ),
                    VpsSessionOwner::OtherUser => (
                        p.accent,
                        p.accent_soft,
                        p.accent_border,
                        p.accent,
                        p.accent_soft,
                        p.accent_border,
                        lbl,
                        lerp_color(p.border, p.accent, 0.42),
                    ),
                    VpsSessionOwner::Unknown => (
                        p.ok,
                        p.ok_soft,
                        p.ok_border,
                        p.ok,
                        p.ok_soft,
                        p.ok_border,
                        lbl,
                        lerp_color(p.border, p.ok, 0.40),
                    ),
                }
            }
            VpsNetState::Offline => (
                p.text_secondary,
                p.subtle,
                p.border,
                p.warn,
                p.warn_soft,
                p.warn_border,
                "未登录".to_string(),
                p.border,
            ),
            VpsNetState::Checking => (
                p.accent,
                p.accent_soft,
                p.accent_border,
                p.accent,
                p.accent_soft,
                p.accent_border,
                "检测中…".to_string(),
                p.accent_border,
            ),
            VpsNetState::Authenticating => (
                p.accent,
                p.accent_soft,
                p.accent_border,
                p.accent,
                p.accent_soft,
                p.accent_border,
                "登录中…".to_string(),
                p.accent_border,
            ),
            VpsNetState::LoggingOut => (
                p.accent,
                p.accent_soft,
                p.accent_border,
                p.accent,
                p.accent_soft,
                p.accent_border,
                "注销中…".to_string(),
                p.accent_border,
            ),
            VpsNetState::SshError => (
                p.danger,
                p.danger_soft,
                p.danger_border,
                p.danger,
                p.danger_soft,
                p.danger_border,
                "SSH 异常".to_string(),
                p.danger_border,
            ),
            VpsNetState::Unknown => (
                p.text_secondary,
                p.subtle,
                p.border,
                p.neutral,
                p.neutral_soft,
                p.neutral_border,
                if status.is_some_and(|s| s.message.contains("未探测到校园网门户")) {
                    "门户不可达".to_string()
                } else {
                    "待检测".to_string()
                },
                p.border,
            ),
        };

    let (usage, online_dev, fetched_at_unix) = lookup_vps_portal_metrics(self_service, vps, status);

    egui::Frame::new()
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, card_bd))
        .corner_radius(CornerRadius::same(RADIUS_MD))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            let inner_w = (card_w - 24.0).max(200.0);
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            ui.spacing_mut().item_spacing.y = 9.0;

            // ── 1. 顶部身份区：着色硬件图标座 + 名称/状态徽章/SSH串 + 右上角复制SSH/编辑/删除 ──
            ui.allocate_ui_with_layout(
                Vec2::new(inner_w, 36.0),
                egui::Layout::right_to_left(egui::Align::TOP),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    // 检测 / 登录 / 注销进行中禁止删除：否则远端操作仍会完成，服务器却从列表消失、无法一键注销
                    let op_busy = status.is_some_and(|s| s.state.is_busy());
                    let confirm_del = !op_busy
                        && form
                            .pending_delete
                            .as_ref()
                            .is_some_and(|(id, _)| id == &vps.id);
                    if op_busy {
                        ui.add_enabled_ui(false, |ui| {
                            let _ = icon_button(
                                ui,
                                p,
                                Icon::Trash,
                                Vec2::splat(22.0),
                                11.8,
                                true,
                                "",
                            );
                        })
                        .response
                        .on_disabled_hover_text("正在执行操作，完成后再删除该服务器");
                    } else if confirm_del {
                        if secondary_button(ui, p, Some(Icon::Trash), "确认")
                            .on_hover_text("再次点击立即删除该服务器配置")
                            .clicked()
                        {
                            form.pending_delete = None;
                            actions.delete_vps = Some(vps.id.clone());
                        }
                    } else if icon_button(
                        ui,
                        p,
                        Icon::Trash,
                        Vec2::splat(22.0),
                        11.8,
                        true,
                        "删除该服务器配置",
                    )
                    .clicked()
                    {
                        form.pending_delete = Some((vps.id.clone(), Instant::now()));
                    }

                    if icon_button(
                        ui,
                        p,
                        Icon::Sliders,
                        Vec2::splat(22.0),
                        11.8,
                        false,
                        "编辑服务器 SSH 参数",
                    )
                    .clicked()
                    {
                        form.load_existing(vps);
                    }

                    let ssh_cmd = vps.ssh_cli_command();
                    if icon_button(
                        ui,
                        p,
                        Icon::Copy,
                        Vec2::splat(22.0),
                        11.8,
                        false,
                        &format!("复制终端登录命令：{ssh_cmd}"),
                    )
                    .clicked()
                    {
                        actions.copy_ssh_cmd = Some((vps.display_name(), ssh_cmd));
                    }

                    let head_left_w = (ui.available_width() - 4.0).max(110.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(head_left_w, 36.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 9.0;
                            let (tile_r, _) =
                                ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
                            ui.painter().rect(
                                tile_r,
                                CornerRadius::same(8),
                                tile_bg,
                                Stroke::new(1.0_f32, tile_bd),
                                StrokeKind::Inside,
                            );
                            icons::paint(ui.painter(), tile_r.shrink(8.5), Icon::Server, tile_fg);

                            let title_col_w = ui.available_width().max(70.0);
                            ui.allocate_ui_with_layout(
                                Vec2::new(title_col_w, 36.0),
                                egui::Layout::top_down(egui::Align::LEFT),
                                |ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        ui.label(bold_text(vps.display_name(), 13.5, p.text));
                                        badge(ui, badge_fg, badge_bg, badge_bd, &state_label);
                                        if vps.auth_mode == VpsAuthMode::Password && !has_ssh_pwd {
                                            badge(ui, p.warn, p.warn_soft, p.warn_border, "缺密码");
                                        }
                                    });
                                    let ep = vps.ssh_endpoint_label();
                                    let mut ep_job = egui::text::LayoutJob::single_section(
                                        ep,
                                        egui::TextFormat {
                                            font_id: egui::FontId::monospace(10.5),
                                            color: p.text_muted,
                                            ..Default::default()
                                        },
                                    );
                                    ep_job.wrap.max_width = title_col_w;
                                    ep_job.wrap.max_rows = 1;
                                    ep_job.wrap.break_anywhere = true;
                                    let ep_g = ui.painter().layout_job(ep_job);
                                    let (ep_r, _) = ui.allocate_exact_size(
                                        Vec2::new(title_col_w, 14.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().galley(ep_r.min, ep_g, p.text_muted);
                                },
                            );
                        },
                    );
                },
            );

            // ── 2. 中段双格数据内嵌框：左格「本月历史流量消耗」，右格「实时时长 / 在线归属 / 月度频次」 ──
            let metric_gap = 8.0_f32;
            let cell_w = ((inner_w - metric_gap) * 0.5).floor().max(90.0);
            let cell_h = 44.0_f32;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = metric_gap;

                // 左格：本月历史流量消耗（来自自助服务 /Self/bill/getUserOnlineLog）
                let usage_ready = self_service
                    .data
                    .as_ref()
                    .is_some_and(|d| d.ip_usage_ready);
                let (flow_val, flow_col, flow_tip) = if let Some(u) = usage.filter(|_| usage_ready)
                {
                    let tot = u.total_mb();
                    let tip = format!(
                        "当前校园网账号本月在该服务器（{}）产生的历史流量：\n下行 {} · 上行 {}（共 {} 次会话）",
                        u.ip,
                        format_mb_compact(u.down_mb),
                        format_mb_compact(u.up_mb),
                        u.session_count
                    );
                    (format_mb_compact(tot), p.text, tip)
                } else if usage_ready {
                    (
                        "0 MB".to_string(),
                        p.text_secondary,
                        "当前账号本月暂无该服务器的历史已结算流量（新登录会话在下线结算后计入明细）"
                            .to_string(),
                    )
                } else {
                    (
                        "待同步".to_string(),
                        p.text_muted,
                        "连入校园网同步自助服务后，自动统计该服务器本月历史流量消耗".to_string(),
                    )
                };
                draw_metric_tile(
                    ui,
                    p,
                    Vec2::new(cell_w, cell_h),
                    "本月历史流量",
                    &flow_val,
                    flow_col,
                    &flow_tip,
                );

                // 右格：按状态展示最具参考价值的会话指标
                let (right_lbl, right_val, right_col, right_tip) = match state {
                    VpsNetState::Online if owner == VpsSessionOwner::CurrentUser => {
                        if let Some(dev) = online_dev {
                            let secs = if let Some(u) = dev.use_time_secs {
                                u.saturating_add((now_unix - fetched_at_unix).max(0) as u64)
                            } else if let Some(ts) = dev.login_unix {
                                (now_unix - ts).max(0) as u64
                            } else {
                                0
                            };
                            let val = if secs > 0 {
                                format_duration_short(secs)
                            } else {
                                "刚刚上线".to_string()
                            };
                            (
                                "本次已在线",
                                val,
                                p.ok,
                                format!("在线账号：{state_label}\n上线时间：{}", dev.login_time),
                            )
                        } else if let Some(pub_ip) = status
                            .map(|s| s.public_ip.trim())
                            .filter(|ip| !ip.is_empty())
                        {
                            (
                                "出口公网 IP",
                                pub_ip.to_string(),
                                p.ok,
                                format!("当前登录账号：{state_label}\n公网出口 IP：{pub_ip}"),
                            )
                        } else {
                            (
                                "当前登录账号",
                                state_label.clone(),
                                p.ok,
                                "服务器已通过本人校园网账号认证联网".to_string(),
                            )
                        }
                    }
                    VpsNetState::Online if owner == VpsSessionOwner::OtherUser => {
                        let peer = status
                            .and_then(|s| {
                                (!s.online_uid_masked.is_empty())
                                    .then_some(s.online_uid_masked.as_str())
                                    .or_else(|| {
                                        (!s.owner_account_label.is_empty())
                                            .then_some(s.owner_account_label.as_str())
                                    })
                            })
                            .unwrap_or("其他同学");
                        (
                            "在线同学学号",
                            peer.to_string(),
                            p.accent,
                            "当前正由实验室其他同学账号联网，无需重复登录且不占你的并发名额"
                                .to_string(),
                        )
                    }
                    VpsNetState::SshError => {
                        let msg = status
                            .map(|s| s.message.as_str())
                            .filter(|m| !m.is_empty())
                            .unwrap_or("连接失败");
                        (
                            "SSH 诊断",
                            short_ssh_diag(msg),
                            p.danger,
                            msg.to_string(),
                        )
                    }
                    _ => {
                        if let Some(u) = usage.filter(|u| u.session_count > 0) {
                            (
                                "本月累计使用",
                                format!(
                                    "{} 次 · {}",
                                    u.session_count,
                                    format_duration_short(u.total_duration_secs)
                                ),
                                p.text,
                                format!(
                                    "当前账号本月已在该服务器登录 {} 次，累计联网 {}",
                                    u.session_count,
                                    format_duration_short(u.total_duration_secs)
                                ),
                            )
                        } else if busy {
                            (
                                "当前进度",
                                status
                                    .map(|s| s.message.clone())
                                    .filter(|m| !m.is_empty())
                                    .unwrap_or_else(|| "正在执行…".to_string()),
                                p.accent,
                                "正在通过 SSH 与远端服务器通信".to_string(),
                            )
                        } else {
                            let check_hm = status
                                .and_then(|s| s.updated_at_unix)
                                .and_then(|ts| Local.timestamp_opt(ts, 0).single())
                                .map(|dt| format!("{} 已检", dt.format("%H:%M")));
                            (
                                "当前状态",
                                check_hm.unwrap_or_else(|| "门户待认证".to_string()),
                                p.text_secondary,
                                status
                                    .map(|s| s.message.clone())
                                    .unwrap_or_else(|| "点击下方「检测」或「一键登录」".to_string()),
                            )
                        }
                    }
                };
                draw_metric_tile(
                    ui,
                    p,
                    Vec2::new(cell_w, cell_h),
                    right_lbl,
                    &right_val,
                    right_col,
                    &right_tip,
                );
            });

            // ── 3. 底部状态自适应操作栏（点击「登录 ▾」展开每台服务器独立的账号选择下拉框） ──
            ui.allocate_ui_with_layout(
                Vec2::new(inner_w, 28.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;

                    let menu_open = form
                        .account_picker
                        .as_ref()
                        .is_some_and(|(k, _)| k == &vps.id);

                    if busy {
                        ui.add_enabled_ui(false, |ui| {
                            let _ = secondary_button(ui, p, Some(Icon::Refresh), &state_label);
                        });
                    } else if state == VpsNetState::Online {
                        if owner == VpsSessionOwner::OtherUser {
                            if secondary_button(ui, p, Some(Icon::Pause), "强退")
                                .on_hover_text("该服务器当前由其他同学登录，点击将弹出二次确认框防止误断他人任务")
                                .clicked()
                            {
                                actions.logout_vps = Some(vps.id.clone());
                            }
                            if secondary_button(ui, p, Some(Icon::Refresh), "复检")
                                .on_hover_text("重新查询服务器当前在线状态")
                                .clicked()
                            {
                                actions.probe_one = Some(vps.id.clone());
                            }
                        } else {
                            if secondary_button(ui, p, Some(Icon::Pause), "注销下线")
                                .on_hover_text("注销该服务器上的校园网会话并释放你的并发名额")
                                .clicked()
                            {
                                actions.logout_vps = Some(vps.id.clone());
                            }
                            if secondary_button(ui, p, Some(Icon::Refresh), "复检")
                                .on_hover_text("重新查询服务器当前在线状态")
                                .clicked()
                            {
                                actions.probe_one = Some(vps.id.clone());
                            }
                        }
                    } else {
                        let (login_clicked, login_rect) =
                            draw_vps_login_dropdown_btn(ui, p, menu_open);
                        if menu_open {
                            form.account_picker = Some((vps.id.clone(), login_rect));
                        }
                        if login_clicked {
                            form.picker_just_clicked = true;
                            if menu_open {
                                form.account_picker = None;
                            } else if saved.accounts.is_empty() {
                                actions.open_account_settings = true;
                            } else {
                                form.account_picker = Some((vps.id.clone(), login_rect));
                            }
                        }

                        let needs_pwd_switch = (state == VpsNetState::SshError
                            && status.is_some_and(|s| s.message.contains("免密认证被拒绝")))
                            || (vps.auth_mode == VpsAuthMode::Password && !has_ssh_pwd);
                        if needs_pwd_switch
                            && secondary_button(ui, p, Some(Icon::Key), "填密码")
                                .on_hover_text("点击补充并加密保存该服务器的 SSH 登录密码")
                                .clicked()
                        {
                            form.load_existing_for_password(vps);
                        } else if secondary_button(ui, p, Some(Icon::Refresh), "检测")
                            .on_hover_text("通过 SSH 查询服务器本机校园网门户状态")
                            .clicked()
                        {
                            actions.probe_one = Some(vps.id.clone());
                        }
                    }

                    // 左下角静谧展示公网出口 IP 或内网网关信息
                    let foot_w = (ui.available_width() - 4.0).max(40.0);
                    let foot_note = if state == VpsNetState::Online {
                        let pub_ip = status.map(|s| s.public_ip.trim()).unwrap_or("");
                        let pip = status.map(|s| s.portal_ip.trim()).unwrap_or("");
                        let gw = status.map(|s| s.gateway_label.trim()).unwrap_or("");
                        if !pub_ip.is_empty() {
                            format!("公网 {pub_ip}")
                        } else if !pip.is_empty() && !gw.is_empty() {
                            format!("{gw} · {pip}")
                        } else if !pip.is_empty() {
                            format!("内网 {pip}")
                        } else {
                            "校园网连接正常".to_string()
                        }
                    } else {
                        let pip = status.map(|s| s.portal_ip.trim()).unwrap_or("");
                        let gw = status.map(|s| s.gateway_label.trim()).unwrap_or("");
                        if !gw.is_empty() && !pip.is_empty() {
                            format!("{gw} · {pip}")
                        } else if !gw.is_empty() {
                            gw.to_string()
                        } else {
                            format!("内网 {}", vps.host)
                        }
                    };
                    let mut foot_job = egui::text::LayoutJob::single_section(
                        foot_note,
                        egui::TextFormat {
                            font_id: egui::FontId::proportional(10.3),
                            color: p.text_muted,
                            ..Default::default()
                        },
                    );
                    foot_job.wrap.max_width = foot_w;
                    foot_job.wrap.max_rows = 1;
                    foot_job.wrap.break_anywhere = true;
                    let foot_g = ui.painter().layout_job(foot_job);
                    let (foot_r, _) =
                        ui.allocate_exact_size(Vec2::new(foot_w, 24.0), Sense::hover());
                    ui.painter().galley(
                        Pos2::new(foot_r.left(), foot_r.center().y - foot_g.size().y * 0.5),
                        foot_g,
                        p.text_muted,
                    );
                },
            );
        });
}

fn draw_vps_login_dropdown_btn(ui: &mut egui::Ui, p: &Palette, menu_open: bool) -> (bool, Rect) {
    let fg = p.on_accent;
    let font = egui::FontId::new(11.5, crate::ui::theme::bold_family());
    let g = ui.painter().layout_no_wrap("登录".to_string(), font, fg);
    let total_w = (12.0 + 11.5 + 5.0 + g.size().x + 4.0 + 9.5 + 10.0).ceil();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, 26.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let resp = if menu_open {
        resp
    } else {
        resp.on_hover_text("点击选择校园网账号并登录该服务器（登录前自动检测是否已有校园网在线）")
    };

    let bg = if menu_open || resp.hovered() {
        lerp_color(p.accent, egui::Color32::WHITE, 0.12)
    } else {
        p.accent
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_SM),
        bg,
        Stroke::new(1.0_f32, bg),
        StrokeKind::Inside,
    );

    let play_r = Rect::from_center_size(
        Pos2::new(rect.left() + 15.0, rect.center().y),
        Vec2::splat(11.0),
    );
    icons::paint(ui.painter(), play_r, Icon::Play, fg);

    let text_x = rect.left() + 25.0;
    ui.painter().galley(
        Pos2::new(text_x, rect.center().y - g.size().y * 0.5),
        g.clone(),
        fg,
    );

    let chev_r = Rect::from_center_size(
        Pos2::new(text_x + g.size().x + 8.5, rect.center().y + 0.5),
        Vec2::splat(9.5),
    );
    icons::paint(ui.painter(), chev_r, Icon::ChevronDown, fg);

    (resp.clicked(), rect)
}

fn draw_metric_tile(
    ui: &mut egui::Ui,
    p: &Palette,
    size: Vec2,
    label: &str,
    value: &str,
    value_col: egui::Color32,
    tooltip: &str,
) {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect(
        rect,
        CornerRadius::same(6),
        p.subtle,
        Stroke::new(1.0_f32, p.divider),
        StrokeKind::Inside,
    );
    let pad_x = 9.0_f32;
    let max_text_w = (rect.width() - pad_x * 2.0).max(40.0);

    let lbl_g = ui.painter().layout_no_wrap(
        label.to_string(),
        egui::FontId::proportional(9.8),
        p.text_muted,
    );
    ui.painter().galley(
        Pos2::new(rect.left() + pad_x, rect.top() + 5.5),
        lbl_g,
        p.text_muted,
    );

    let mut val_job = egui::text::LayoutJob::single_section(
        value.to_string(),
        egui::TextFormat {
            font_id: egui::FontId::new(12.0, crate::ui::theme::bold_family()),
            color: value_col,
            ..Default::default()
        },
    );
    val_job.wrap.max_width = max_text_w;
    val_job.wrap.max_rows = 1;
    val_job.wrap.break_anywhere = true;
    let val_g = ui.painter().layout_job(val_job);
    ui.painter().galley(
        Pos2::new(rect.left() + pad_x, rect.bottom() - 6.0 - val_g.size().y),
        val_g,
        value_col,
    );

    if !tooltip.is_empty() {
        resp.on_hover_text(tooltip);
    }
}

fn short_ssh_diag(msg: &str) -> String {
    if msg.contains("免密认证被拒绝") {
        "免密认证被拒".to_string()
    } else if msg.contains("用户名或密码") {
        "SSH 密码错误".to_string()
    } else if msg.contains("连接超时") {
        "SSH 连接超时".to_string()
    } else if msg.contains("拒绝连接") {
        "端口拒绝连接".to_string()
    } else if msg.contains("ssh-keygen") {
        "主机指纹变更".to_string()
    } else {
        msg.chars().take(10).collect()
    }
}

fn resolve_account_by_id<'a>(saved: &'a Settings, id: &str) -> Option<&'a AccountProfile> {
    let trimmed = id.trim();
    if !trimmed.is_empty() {
        if let Some(found) = saved.find_account(trimmed) {
            return Some(found);
        }
    }
    saved.active_account()
}

fn draw_vps_account_chip(
    ui: &mut egui::Ui,
    p: &Palette,
    saved: &Settings,
    acc: Option<&AccountProfile>,
    max_w: f32,
) -> (bool, Rect) {
    let text = match acc {
        Some(a) => {
            let disp = saved.account_display_name(a);
            let car = short_carrier_tag(&a.carrier);
            if disp == carrier_label(&a.carrier) || disp == car {
                format!("{disp} ({})", a.masked_student_id())
            } else {
                format!("{disp} · {car}")
            }
        }
        None => "先添加账号".to_string(),
    };
    let fg = if acc.is_some() {
        p.text_secondary
    } else {
        p.warn
    };
    let font = egui::FontId::new(10.8, crate::ui::theme::bold_family());
    let g = ui.painter().layout_no_wrap(text, font, fg);
    let upper_w = max_w.clamp(76.0, 186.0);
    let total_w = (16.0 + g.size().x + 17.0).clamp(76.0, upper_w);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(total_w, 26.0), Sense::click());
    let resp = resp
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text("选择登录该实验室服务器时使用的校园网账号");

    let (bg, bd) = if resp.hovered() {
        (p.card_hover, Stroke::new(1.0_f32, p.border_strong))
    } else {
        (p.subtle, Stroke::new(1.0_f32, p.border))
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(RADIUS_SM),
        bg,
        bd,
        StrokeKind::Inside,
    );

    let ic_r = Rect::from_center_size(
        Pos2::new(rect.left() + 11.0, rect.center().y),
        Vec2::splat(11.5),
    );
    icons::paint(ui.painter(), ic_r, Icon::User, p.accent);

    let clip = Rect::from_min_max(
        Pos2::new(rect.left() + 19.0, rect.top()),
        Pos2::new(rect.right() - 16.0, rect.bottom()),
    );
    ui.painter().with_clip_rect(clip).galley(
        Pos2::new(rect.left() + 20.0, rect.center().y - g.size().y * 0.5),
        g,
        fg,
    );

    let chev_r = Rect::from_center_size(
        Pos2::new(rect.right() - 9.5, rect.center().y + 0.5),
        Vec2::splat(9.5),
    );
    icons::paint(ui.painter(), chev_r, Icon::ChevronDown, p.text_muted);

    (resp.clicked(), rect)
}

fn draw_vps_account_picker_popover(
    ctx: &egui::Context,
    p: &Palette,
    form: &mut LabVpsForm,
    saved: &Settings,
    statuses: &HashMap<String, LabVpsStatus>,
    account_creds: &HashMap<String, bool>,
    actions: &mut LabVpsActions,
) {
    let Some((target_key, anchor)) = form.account_picker.clone() else {
        return;
    };
    if saved.accounts.is_empty() {
        form.account_picker = None;
        return;
    }

    let is_form_picker = target_key == "__form__";
    // 服务器已被删除、正在检测/登录或已在线时立即收起，防止在过期弹层上误触发绑定与登录
    if !is_form_picker
        && (saved.find_vps(&target_key).is_none()
            || statuses
                .get(&target_key)
                .is_some_and(|s| s.state.is_busy() || s.state == VpsNetState::Online))
    {
        form.account_picker = None;
        return;
    }
    // 页面滚动后锚点会与按钮脱离：滚动即收起
    if !form.picker_just_clicked && ctx.input(|i| i.raw_scroll_delta != Vec2::ZERO) {
        form.account_picker = None;
        return;
    }
    let pop_w = 252.0_f32;
    let screen = ctx.screen_rect();
    let x = if is_form_picker {
        anchor
            .left()
            .min(screen.right() - pop_w - 10.0)
            .max(screen.left() + 10.0)
    } else {
        (anchor.right() - pop_w)
            .min(screen.right() - pop_w - 10.0)
            .max(screen.left() + 10.0)
    };
    let est_h = 72.0 + (saved.accounts.len() as f32) * 40.0;
    let y = if anchor.bottom() + 5.0 + est_h <= screen.bottom() - 10.0 {
        anchor.bottom() + 5.0
    } else {
        (anchor.top() - est_h - 5.0).max(screen.top() + 40.0)
    };

    let current_acc_id = if is_form_picker {
        resolve_account_by_id(saved, &form.preferred_account_id)
            .map(|a| a.id.clone())
            .unwrap_or_default()
    } else {
        saved
            .find_vps(&target_key)
            .and_then(|v| saved.resolve_vps_account(v))
            .map(|a| a.id.clone())
            .unwrap_or_default()
    };
    let header_title = if is_form_picker {
        "选择默认登录所用账号".to_string()
    } else {
        let srv_name = saved
            .find_vps(&target_key)
            .map(|v| v.display_name())
            .unwrap_or_else(|| "服务器".to_string());
        format!("选择账号登录「{srv_name}」")
    };

    let shadow = match p.mode {
        ThemeMode::Light => egui::Shadow {
            offset: [0, 6],
            blur: 18,
            spread: 0,
            color: with_alpha(egui::Color32::BLACK, 34),
        },
        ThemeMode::Dark => egui::Shadow {
            offset: [0, 8],
            blur: 22,
            spread: 0,
            color: with_alpha(egui::Color32::BLACK, 120),
        },
    };

    let mut picked: Option<(String, bool)> = None;
    let mut open_manage = false;
    let area_resp = egui::Area::new(egui::Id::new("vps_account_picker_popover"))
        .fixed_pos(Pos2::new(x, y))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(p.card)
                .stroke(Stroke::new(1.0_f32, p.border_strong))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::same(8))
                .shadow(shadow)
                .show(ui, |ui| {
                    let inner_w = pop_w - 16.0;
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.label(bold_text(&header_title, 11.2, p.text_secondary));
                    let sep = ui.allocate_space(Vec2::new(inner_w, 1.0)).1;
                    ui.painter().line_segment(
                        [sep.left_center(), sep.right_center()],
                        Stroke::new(1.0_f32, p.divider),
                    );

                    for acc in &saved.accounts {
                        let is_sel = acc.id == current_acc_id;
                        let has_cred = account_creds.get(&acc.id).copied().unwrap_or(false);
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(inner_w, 38.0), Sense::click());
                        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                        if is_sel {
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
                            Pos2::new(rect.left() + 14.0, rect.center().y),
                            Vec2::splat(12.5),
                        );
                        icons::paint(
                            ui.painter(),
                            ic_r,
                            if is_sel { Icon::Check } else { Icon::User },
                            if is_sel { p.ok } else { p.text_muted },
                        );

                        let disp = saved.account_display_name(acc);
                        let sub = format!(
                            "{} · {}",
                            acc.masked_student_id(),
                            carrier_label(&acc.carrier)
                        );
                        ui.painter().text(
                            Pos2::new(rect.left() + 28.0, rect.top() + 12.0),
                            egui::Align2::LEFT_CENTER,
                            disp,
                            egui::FontId::new(11.6, crate::ui::theme::bold_family()),
                            p.text,
                        );
                        ui.painter().text(
                            Pos2::new(rect.left() + 28.0, rect.bottom() - 10.5),
                            egui::Align2::LEFT_CENTER,
                            sub,
                            egui::FontId::proportional(10.0),
                            if has_cred { p.text_muted } else { p.warn },
                        );

                        if !is_form_picker {
                            let right_tag = if !has_cred {
                                Some(("补密码", p.warn, p.warn_soft, p.warn_border))
                            } else if resp.hovered() {
                                Some(("登录", p.on_accent, p.accent, p.accent))
                            } else if is_sel {
                                Some(("上次", p.accent, p.accent_soft, p.accent_border))
                            } else {
                                None
                            };
                            if let Some((lbl, fg, sbg, sb)) = right_tag {
                                let tf = egui::FontId::new(9.8, crate::ui::theme::bold_family());
                                let g = ui.painter().layout_no_wrap(lbl.to_string(), tf, fg);
                                let pr = Rect::from_center_size(
                                    Pos2::new(
                                        rect.right() - 8.0 - (g.size().x + 10.0) * 0.5,
                                        rect.center().y,
                                    ),
                                    Vec2::new(g.size().x + 10.0, 18.0),
                                );
                                ui.painter().rect(
                                    pr,
                                    CornerRadius::same(4),
                                    sbg,
                                    Stroke::new(1.0_f32, sb),
                                    StrokeKind::Inside,
                                );
                                ui.painter().galley(
                                    Pos2::new(
                                        pr.center().x - g.size().x * 0.5,
                                        pr.center().y - g.size().y * 0.5,
                                    ),
                                    g,
                                    fg,
                                );
                            }
                        }

                        if resp.clicked() {
                            picked = Some((acc.id.clone(), has_cred));
                        }
                    }

                    let sep2 = ui.allocate_space(Vec2::new(inner_w, 1.0)).1;
                    ui.painter().line_segment(
                        [sep2.left_center(), sep2.right_center()],
                        Stroke::new(1.0_f32, p.divider),
                    );
                    let (btn_rect, btn_resp) =
                        ui.allocate_exact_size(Vec2::new(inner_w, 28.0), Sense::click());
                    let btn_resp = btn_resp.on_hover_cursor(CursorIcon::PointingHand);
                    if btn_resp.hovered() {
                        ui.painter()
                            .rect_filled(btn_rect, CornerRadius::same(6), p.subtle);
                    }
                    let plus_r = Rect::from_center_size(
                        Pos2::new(btn_rect.left() + 14.0, btn_rect.center().y),
                        Vec2::splat(11.0),
                    );
                    let lbl_c = if btn_resp.hovered() {
                        p.accent
                    } else {
                        p.text_secondary
                    };
                    icons::paint(ui.painter(), plus_r, Icon::Plus, lbl_c);
                    ui.painter().text(
                        Pos2::new(btn_rect.left() + 28.0, btn_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        "管理 / 添加账号…",
                        egui::FontId::new(11.2, crate::ui::theme::bold_family()),
                        lbl_c,
                    );
                    if btn_resp.clicked() {
                        open_manage = true;
                    }
                });
        });

    if let Some((chosen_acc_id, has_cred)) = picked {
        form.account_picker = None;
        if is_form_picker {
            form.preferred_account_id = chosen_acc_id;
        } else if !has_cred {
            actions.need_password_for = Some(chosen_acc_id);
        } else {
            actions.bind_account = Some((target_key.clone(), chosen_acc_id.clone()));
            actions.login_vps = Some((target_key, chosen_acc_id));
        }
    } else if open_manage {
        form.account_picker = None;
        actions.open_account_settings = true;
    } else if !form.picker_just_clicked {
        let area_rect = area_resp.response.rect;
        let dismiss = ctx.input(|i| {
            i.key_pressed(egui::Key::Escape)
                || (i.pointer.primary_pressed()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|pos| !area_rect.contains(pos) && !anchor.contains(pos)))
        });
        if dismiss {
            form.account_picker = None;
        }
    }
}

fn short_carrier_tag(raw: &str) -> &str {
    match raw.trim() {
        "1" | "中国电信" => "电信",
        "2" | "中国联通" => "联通",
        "3" | "中国移动" => "移动",
        "4" | "广电网络" => "广电",
        "0" | "校园网" => "校园网",
        other => other,
    }
}
