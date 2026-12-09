//! 监控、诊断与设置的数据类型。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisconnectReason {
    Online,
    LinkDown,
    NoIp,
    NoGateway,
    GatewayUnreachable,
    DnsFailure,
    AuthExpired,
    InternetTimeout,
    UplinkUnreachable,
    LoginRejected,
    PortalUnavailable,
    CredentialsMissing,
}

impl DisconnectReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Online => "ONLINE",
            Self::LinkDown => "LINK_DOWN",
            Self::NoIp => "NO_IP",
            Self::NoGateway => "NO_GATEWAY",
            Self::GatewayUnreachable => "GATEWAY_UNREACHABLE",
            Self::DnsFailure => "DNS_FAILURE",
            Self::AuthExpired => "AUTH_EXPIRED",
            Self::InternetTimeout => "INTERNET_TIMEOUT",
            Self::UplinkUnreachable => "UPLINK_UNREACHABLE",
            Self::LoginRejected => "LOGIN_REJECTED",
            Self::PortalUnavailable => "PORTAL_UNAVAILABLE",
            Self::CredentialsMissing => "CREDENTIALS_MISSING",
        }
    }

    pub fn needs_account(self) -> bool {
        matches!(self, Self::CredentialsMissing | Self::LoginRejected)
    }

    /// 断网提醒里给人看的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Online => "网络正常",
            Self::LinkDown => "网线断开或 Wi-Fi 断开",
            Self::NoIp => "未获取 IPv4 地址",
            Self::NoGateway => "没有默认网关",
            Self::GatewayUnreachable => "网关无响应",
            Self::DnsFailure => "DNS 解析故障",
            Self::AuthExpired => "校园网认证过期",
            Self::InternetTimeout => "公网探测超时",
            Self::UplinkUnreachable => "公网出口异常",
            Self::LoginRejected => "登录被拒绝",
            Self::PortalUnavailable => "认证服务器不可用",
            Self::CredentialsMissing => "未保存账号密码",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MonitorState {
    Stopped,
    Paused,
    Checking,
    Online,
    Suspect,
    Offline,
    Authenticating,
    Verifying,
}

impl MonitorState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "STOPPED",
            Self::Paused => "PAUSED",
            Self::Checking => "CHECKING",
            Self::Online => "ONLINE",
            Self::Suspect => "SUSPECT",
            Self::Offline => "OFFLINE",
            Self::Authenticating => "AUTHENTICATING",
            Self::Verifying => "VERIFYING",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiagnosticResult {
    pub online: bool,
    pub reason: DisconnectReason,
    pub message: String,
    pub local_ip: String,
    pub gateway: String,
    /// 校园网门户 `chkstatus` 识别到的真实校园网 IPv4（路由器/TUN 环境下优先用作 `v4ip`）。
    pub portal_ip: String,
    /// 本次诊断命中的校园网网关简短标签（如 `"育才网关"` / `"雁山网关"`）。
    pub portal_gateway: String,
    pub can_authenticate: bool,
    /// 有序的 k/v 证据。
    pub evidence: Vec<(String, String)>,
}

impl DiagnosticResult {
    pub fn new(online: bool, reason: DisconnectReason, message: impl Into<String>) -> Self {
        Self {
            online,
            reason,
            message: message.into(),
            local_ip: String::new(),
            gateway: String::new(),
            portal_ip: String::new(),
            portal_gateway: String::new(),
            can_authenticate: false,
            evidence: Vec::new(),
        }
    }

    pub fn with_ip(mut self, local_ip: impl Into<String>, gateway: impl Into<String>) -> Self {
        self.local_ip = local_ip.into();
        self.gateway = gateway.into();
        self
    }

    pub fn with_portal_ip(mut self, portal_ip: Option<String>) -> Self {
        if let Some(ip) = portal_ip {
            self.portal_ip = ip;
        }
        self
    }

    pub fn with_portal_gateway(mut self, gateway_label: Option<String>) -> Self {
        if let Some(gw) = gateway_label {
            self.portal_gateway = gw;
        }
        self
    }

    /// 返回适合提交给 Dr.COM `v4ip` 参数的 IP：
    /// 1) 优先使用门户 `chkstatus` 返回的真实校园网 IP（如 `172.16.x.x`）；
    /// 2) 若 `local_ip` 属于 Mihomo TUN (`198.18.0.0/15`) 或 Tailscale (`100.64.0.0/10`) 虚拟地址，
    ///    返回空串让门户自动取真实请求源 IP，避免传假 IP 被拒。
    pub fn auth_ip(&self) -> &str {
        if !self.portal_ip.is_empty() {
            return &self.portal_ip;
        }
        if is_virtual_tunnel_ip(&self.local_ip) {
            return "";
        }
        &self.local_ip
    }

    pub fn authenticatable(mut self, can: bool) -> Self {
        self.can_authenticate = can;
        self
    }

    pub fn push_evidence(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.evidence.push((key.into(), value.into()));
    }

    pub fn evidence_text(&self) -> String {
        self.evidence
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn is_virtual_tunnel_ip(ip: &str) -> bool {
    let Ok(parsed) = ip.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let [a, b, _, _] = parsed.octets();
    // 198.18.0.0/15 (Mihomo/Clash Fake-IP TUN) 或 100.64.0.0/10 (Tailscale/CGNAT)
    (a == 198 && (b == 18 || b == 19)) || (a == 100 && (64..=127).contains(&b))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorSnapshot {
    pub monitoring_enabled: bool,
    #[serde(default)]
    pub retry_after_secs: Option<u64>,
    pub state: MonitorState,
    pub reason: Option<DisconnectReason>,
    pub message: String,
    pub metrics: MonitorMetrics,
}

/// 单步诊断节点的展示状态（供概览页诊断链路可视化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum StepState {
    #[default]
    Pending,
    Ok,
    Warn,
    Fail,
    Skipped,
}

/// 四层诊断链路快照：网卡链路 → IP 与网关 → 公网探测 → 校园门户。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiagnosticPipeline {
    pub adapter: (StepState, String),
    pub ip_gateway: (StepState, String),
    pub internet: (StepState, String),
    pub portal: (StepState, String),
}

/// 概览页展示的最近一次检测数据。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MonitorMetrics {
    pub local_ip: String,
    pub gateway: String,
    /// 校园网门户 `chkstatus` 识别到的真实校园网 IPv4（穿透 Mihomo/Tailscale TUN）。
    #[serde(default)]
    pub portal_ip: String,
    /// 当前生效的校园网认证网关可读标签（如 `"育才网关"` / `"雁山网关"`）。
    #[serde(default)]
    pub active_portal: String,
    pub last_check_ms: u64,
    pub last_check_text: String,
    pub check_seq: u64,
    pub pipeline: DiagnosticPipeline,
    pub last_point: Option<crate::metrics_store::TelemetryPoint>,
}

impl MonitorMetrics {
    /// 返回最适合展示与匹配在线设备的真实校园网 IPv4（优先 `portal_ip`，跳过虚拟隧道 IP）。
    pub fn effective_campus_ip(&self) -> &str {
        if !self.portal_ip.is_empty() {
            return &self.portal_ip;
        }
        if !self.local_ip.is_empty() && !is_virtual_tunnel_ip(&self.local_ip) {
            return &self.local_ip;
        }
        ""
    }
}

/// 校园网自助服务（172.16.4.2/Self/）同步状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SelfServiceStatus {
    #[default]
    Idle,
    Refreshing,
    Ready,
    CaptchaCooldown,
    Unreachable,
    AuthFailed,
    UnsupportedPassword,
    NoCredentials,
}

/// 校园网自助服务返回的流量汇总（同时区分校园网限额口径与全账号实际流量口径）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SelfServiceTraffic {
    /// 本月校园网出口计费已用流量（MB）。
    pub campus_used_mb: f64,
    /// 校园网累计剩余可用流量（MB，含结转免费额度）。
    pub campus_remaining_mb: f64,
    /// 本月全账号实际下行总流量（MB，含电信/联通/移动运营商出口）。
    pub month_down_mb: f64,
    /// 本月全账号实际上行总流量（MB，含电信/联通/移动运营商出口）。
    pub month_up_mb: f64,
    /// 门户返回的用户身份/用户组名（已去掉内部 `|um|ul|` 标记，如「硕士-计算机」）。
    #[serde(default)]
    pub user_group_name: String,
    /// 门户返回的校园网套餐说明（如「每月免费30G」）。
    #[serde(default)]
    pub plan_description: String,
    /// 本月累计上网会话次数（来自 `getUserOnlineLog` 汇总）。
    #[serde(default)]
    pub month_session_count: Option<u64>,
}

impl SelfServiceTraffic {
    pub fn month_actual_total_mb(&self) -> f64 {
        (self.month_down_mb.max(0.0) + self.month_up_mb.max(0.0)).max(self.campus_used_mb.max(0.0))
    }

    pub fn campus_total_mb(&self) -> f64 {
        self.campus_used_mb.max(0.0) + self.campus_remaining_mb.max(0.0)
    }
}

/// 门户当前在线的一台终端会话（已按同 IP 合并多 BRAS 镜像记录，仅保留非敏感白名单字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnlineDevice {
    pub ip: String,
    /// 门户返回的本地上线时间文本（如 `2026-11-22 05:52:34`）。
    pub login_time: String,
    /// 解析后的 Unix 秒时间戳（用于界面实时计算已在线时长）。
    #[serde(default)]
    pub login_unix: Option<i64>,
    /// 终端类型两字标签（如 `PC`、`手机`、`平板`）。
    #[serde(default)]
    pub terminal_type: String,
    /// 门户服务端返回的当前会话已在线秒数（规避本地时钟偏差）。
    #[serde(default)]
    pub use_time_secs: Option<u64>,
    /// 当前会话已产生的校园网计费流量（KB，源自 `downFlow + upFlow`）。
    #[serde(default)]
    pub campus_flow_kb: u64,
}

/// 门户近期上网记录单条会话（来自 `/Self/bill/getUserOnlineLog`，含真实运营商流量）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecentSession {
    pub login_unix_ms: i64,
    pub logout_unix_ms: Option<i64>,
    pub ip: String,
    /// 真实会话持续秒数（优先由 `logout - login` 计算）。
    pub duration_secs: u64,
    /// 校园网计费流量（MB；运营商出口通常为 0）。
    pub campus_flow_mb: f64,
    /// 实际下行流量（MB，来自 `internetDownFlow`）。
    pub actual_down_mb: f64,
    /// 实际上行流量（MB，来自 `internetUpFlow`）。
    pub actual_up_mb: f64,
}

impl RecentSession {
    pub fn actual_total_mb(&self) -> f64 {
        let actual = self.actual_down_mb.max(0.0) + self.actual_up_mb.max(0.0);
        if actual > 0.0 {
            actual
        } else {
            self.campus_flow_mb.max(0.0)
        }
    }
}

/// 单台终端 IP 在当前自然月内的历史流量与会话统计（聚合自 `/Self/bill/getUserOnlineLog`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IpMonthlyUsage {
    pub ip: String,
    /// 本月累计实际下行流量（MB）。
    #[serde(default)]
    pub down_mb: f64,
    /// 本月累计实际上行流量（MB）。
    #[serde(default)]
    pub up_mb: f64,
    /// 本月累计校园网计费流量（MB，运营商流量为 0 时兜底）。
    #[serde(default)]
    pub campus_mb: f64,
    /// 本月历史会话次数。
    #[serde(default)]
    pub session_count: u32,
    /// 本月历史累计在线秒数。
    #[serde(default)]
    pub total_duration_secs: u64,
    /// 最近一次会话上线时间戳（毫秒）。
    #[serde(default)]
    pub last_seen_unix_ms: i64,
}

impl IpMonthlyUsage {
    pub fn total_mb(&self) -> f64 {
        let carrier = self.down_mb.max(0.0) + self.up_mb.max(0.0);
        if carrier > 0.0 {
            carrier
        } else {
            self.campus_mb.max(0.0)
        }
    }
}

/// 单次自助服务只读查询的完整白名单快照。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SelfServiceData {
    /// 所属学号的脱敏隔离键（同校不同运营商配置共享缓存，不含明文学号）。
    #[serde(default)]
    pub account_key: String,
    pub traffic: SelfServiceTraffic,
    /// 账号允许同时在线的最大终端数（如 `Some(3)`）。
    #[serde(default)]
    pub max_online_devices: Option<u32>,
    #[serde(default)]
    pub online_devices: Vec<OnlineDevice>,
    #[serde(default)]
    pub recent_sessions: Vec<RecentSession>,
    /// 本月按终端 IP 聚合的历史流量消耗与会话统计。
    #[serde(default)]
    pub ip_usage: Vec<IpMonthlyUsage>,
    /// 月度完整上网明细（`/Self/bill/getUserOnlineLog`）是否已成功拉取。
    #[serde(default)]
    pub ip_usage_ready: bool,
    /// 本次快照拉取成功的 Unix 秒时间戳。
    pub fetched_at_unix: i64,
    /// 仅冷启动从本地账单缓存预热时填写：缓存数据最后一次联网同步的 Unix 秒时间戳（实时同步成功后为 `None`）。
    #[serde(default)]
    pub cached_at_unix: Option<i64>,
}

impl SelfServiceData {
    /// 若当前展示的是本地缓存数据，返回「缓存 · 3 小时前」式的时间标签；实时数据返回 `None`。
    pub fn cache_age_label(&self, now_unix: i64) -> Option<String> {
        let at = self.cached_at_unix?;
        if at <= 0 {
            return Some("缓存数据".to_string());
        }
        let secs = (now_unix - at).max(0);
        let age = if secs < 60 {
            "刚刚".to_string()
        } else if secs < 3600 {
            format!("{} 分钟前", secs / 60)
        } else if secs < 86_400 {
            format!("{} 小时前", secs / 3600)
        } else {
            format!("{} 天前", secs / 86_400)
        };
        Some(format!("缓存 · {age}"))
    }

    /// 缓存数据的完整说明文案（用于悬停提示）。
    pub fn cache_hint(&self) -> Option<String> {
        let at = self.cached_at_unix?;
        let when = chrono::TimeZone::timestamp_opt(&chrono::Local, at, 0)
            .single()
            .filter(|_| at > 0)
            .map(|dt| dt.format("%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "上次".to_string());
        Some(format!(
            "暂未连上校园网自助服务，当前显示的是 {when} 同步的本地缓存数据；连入校园网后会自动刷新"
        ))
    }

    /// 当前快照是否已包含本次进程内的实时在线设备同步结果（区别于冷启动仅预热的本地月度账单缓存）。
    pub fn has_live_snapshot(&self) -> bool {
        self.fetched_at_unix > 0
    }

    /// 是否具备有效的账号流量圆环数据（实时同步结果，或本地缓存中非空的套餐/月度流量）。
    pub fn has_traffic_summary(&self) -> bool {
        self.fetched_at_unix > 0
            || self.traffic.month_actual_total_mb() > 0.0
            || self.traffic.campus_total_mb() > 0.0
    }

    pub fn usage_for_ip(&self, ip: &str) -> Option<&IpMonthlyUsage> {
        let clean = ip.trim();
        if clean.is_empty() {
            return None;
        }
        self.ip_usage.iter().find(|u| u.ip == clean)
    }

    pub fn matched_device(&self, ip: &str) -> Option<&OnlineDevice> {
        let clean = ip.trim();
        if clean.is_empty() {
            return None;
        }
        self.online_devices.iter().find(|d| d.ip == clean)
    }

    /// 尝试在当前在线列表中匹配本机终端，返回对应的权威会话上线 Unix 秒时间戳。
    pub fn matched_local_since_unix(&self, local_campus_ip: &str) -> Option<i64> {
        let device = if !local_campus_ip.is_empty() {
            self.online_devices.iter().find(|d| d.ip == local_campus_ip)
        } else if self.online_devices.len() == 1 {
            self.online_devices.first()
        } else {
            None
        }?;
        if let Some(secs) = device.use_time_secs {
            return Some(self.fetched_at_unix.saturating_sub(secs as i64));
        }
        device.login_unix
    }
}

/// 守护进程通过 IPC 推送给界面的自助服务整体状态（保留旧缓存以支持优雅降级）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SelfServiceState {
    pub status: SelfServiceStatus,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub cooldown_until_unix: Option<i64>,
    #[serde(default)]
    pub data: Option<SelfServiceData>,
    /// 是否正在后台回溯同步多月历史流量账单。
    #[serde(default)]
    pub history_syncing: bool,
    /// 多月历史账单同步进度或最近一次提示文本。
    #[serde(default)]
    pub history_message: String,
    /// 本地 `traffic_history.json` 更新代数（每次落盘递增，通知 UI 按需重读归档）。
    #[serde(default)]
    pub history_rev: u64,
}

/// GitHub Release 自动更新状态枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Applying,
    Error,
}

/// GitHub Release 远端新版本元数据。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    /// 去掉前导 `v` 的规范化版本号（如 `"0.2.3"` 或 `"0.2.2.3"`）。
    pub version: String,
    /// Git 标签名（如 `"v0.2.3"`）。
    pub tag: String,
    /// Release 附件文件名（如 `"gxnu-campus-net-helper-v0.2.3.exe"`）。
    pub asset_name: String,
    /// `.exe` 附件直链下载地址。
    pub download_url: String,
    /// 浏览器可查看的 Release 详情页地址。
    pub html_url: String,
    /// 可选 SHA-256 十六进制摘要（来自 `latest.json` 或 GitHub Asset `digest`）。
    #[serde(default)]
    pub sha256: Option<String>,
    /// 可选附件字节大小。
    #[serde(default)]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub published_at: String,
    /// Release 更新说明正文。
    #[serde(default)]
    pub notes: String,
}

/// 守护进程与界面同步的自动更新整体状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateState {
    pub status: UpdateStatus,
    #[serde(default)]
    pub current_version: String,
    #[serde(default)]
    pub release: Option<ReleaseInfo>,
    #[serde(default)]
    pub downloaded_bytes: u64,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub last_checked_unix: Option<i64>,
    #[serde(default)]
    pub message: String,
}

impl UpdateState {
    /// 是否存在未被用户手动跳过的新版本（或正在下载更新中）。
    pub fn has_visible_update(&self, skipped_version: &str) -> bool {
        match self.status {
            UpdateStatus::Downloading | UpdateStatus::Applying => true,
            UpdateStatus::Available => self
                .release
                .as_ref()
                .is_some_and(|r| r.version != skipped_version.trim()),
            _ => false,
        }
    }

    pub fn progress_ratio(&self) -> Option<f32> {
        let total = self.total_bytes.filter(|&t| t > 0)?;
        Some((self.downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0) as f32)
    }
}

impl MonitorSnapshot {
    pub fn new(
        state: MonitorState,
        reason: Option<DisconnectReason>,
        message: impl Into<String>,
        monitoring_enabled: bool,
    ) -> Self {
        Self {
            monitoring_enabled,
            retry_after_secs: None,
            state,
            reason,
            message: message.into(),
            metrics: MonitorMetrics::default(),
        }
    }

    pub fn with_metrics(mut self, metrics: MonitorMetrics) -> Self {
        self.metrics = metrics;
        self
    }
}

/// 单日校园网本机流量统计（字节）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyTraffic {
    /// 本地日期 `YYYY-MM-DD`。
    pub date: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

impl DailyTraffic {
    pub fn total_bytes(&self) -> u64 {
        self.rx_bytes.saturating_add(self.tx_bytes)
    }
}

/// 供「总流量统计」读取的本机物理网卡单日及可选 24 小时分时上下行记录。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalNicDay {
    pub date: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub hourly: Option<[[u64; 2]; 24]>,
}

/// 守护进程推送给界面的本机流量摘要。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrafficSummary {
    pub today_rx_bytes: u64,
    pub today_tx_bytes: u64,
    pub month_rx_bytes: u64,
    pub month_tx_bytes: u64,
    /// 按时间正序（含今日）的近 7 天统计。
    #[serde(default)]
    pub last_7_days: Vec<DailyTraffic>,
}

impl TrafficSummary {
    pub fn today_total_bytes(&self) -> u64 {
        self.today_rx_bytes.saturating_add(self.today_tx_bytes)
    }

    pub fn month_total_bytes(&self) -> u64 {
        self.month_rx_bytes.saturating_add(self.month_tx_bytes)
    }
}

/// 单个校园网账号配置（支持自定义备注名与独立月流量上限）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountProfile {
    /// 稳定唯一标识（如 `default` 或 `acc-a1b2c3d4`，用作凭据目标后缀与活跃索引）。
    pub id: String,
    /// 用户自定义备注（如「宿舍联通」「实验室电信」），界面优先显示备注。
    pub remark: String,
    pub student_id: String,
    /// 运营商编码：`"0"` 校园网 / `"1"` 电信 / `"2"` 联通 / `"3"` 移动 / `"4"` 广电网络。
    pub carrier: String,
    /// 可选月流量提醒上限（GB）；`0` 表示不限制（默认，适合运营商免计费出口）。
    pub monthly_quota_gb: i64,
}

impl Default for AccountProfile {
    fn default() -> Self {
        Self {
            id: "default".to_string(),
            remark: String::new(),
            student_id: String::new(),
            carrier: "2".to_string(),
            monthly_quota_gb: 0,
        }
    }
}

impl AccountProfile {
    pub fn normalized(&self) -> Self {
        let carrier = normalize_carrier(&self.carrier);
        Self {
            id: self.id.trim().to_string(),
            remark: self.remark.trim().to_string(),
            student_id: self.student_id.trim().to_string(),
            carrier,
            monthly_quota_gb: self.monthly_quota_gb.clamp(0, 2000),
        }
    }

    /// 脱敏学号（保留前 4 位，后接 `***`）。
    pub fn masked_student_id(&self) -> String {
        mask_student_id(&self.student_id)
    }

    /// 界面优先展示备注名；备注为空时回退为脱敏学号。
    pub fn display_name(&self) -> String {
        let remark = self.remark.trim();
        if !remark.is_empty() {
            return remark.to_string();
        }
        let sid = self.student_id.trim();
        if !sid.is_empty() {
            return mask_student_id(sid);
        }
        "未命名账号".to_string()
    }

    /// 按账号隔离的 Windows 凭据管理器目标名。
    pub fn credential_target(&self) -> String {
        crate::credentials::target_for_account(&self.id)
    }
}

pub fn mask_student_id(id: &str) -> String {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return "未填学号".to_string();
    }
    if trimmed.chars().count() <= 4 {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(4).collect();
        format!("{head}***")
    }
}

/// 他人学号脱敏：只保留前 2 位与后 2 位（如 `2024010615` → `20******15`），
/// 既便于实验室多人共享服务器时辨认同学，又不暴露年级与专业编码等可推断身份的中间段。
pub fn mask_student_id_head_tail(id: &str) -> String {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    let n = chars.len();
    if n <= 3 {
        return "*".repeat(n.max(3));
    }
    let keep = if n >= 8 { 2 } else { 1 };
    let head: String = chars[..keep].iter().collect();
    let tail: String = chars[n - keep..].iter().collect();
    format!("{head}{}{tail}", "*".repeat(n - keep * 2))
}

/// 运营商编码转标准中文名称（与师大认证门户 `ISP_select` 严格一致）。
pub fn carrier_display_name(carrier: &str) -> &'static str {
    match carrier {
        "0" => "校园网",
        "1" => "中国电信",
        "2" => "中国联通",
        "3" => "中国移动",
        "4" => "广电网络",
        _ => "中国联通",
    }
}

fn normalize_carrier(raw: &str) -> String {
    if matches!(raw, "0" | "1" | "2" | "3" | "4") {
        raw.to_string()
    } else {
        "2".to_string()
    }
}

fn default_auto_check_updates() -> bool {
    true
}

/// 实验室 VPS 的 SSH 身份认证模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VpsAuthMode {
    /// 使用本机 SSH 免密密钥或 `~/.ssh/config` 配置（可选指定私钥路径）。
    #[default]
    KeyOrConfig,
    /// 使用保存在 Windows 凭据管理器中的 SSH 登录密码。
    Password,
}

impl VpsAuthMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::KeyOrConfig => "免密密钥",
            Self::Password => "密码认证",
        }
    }
}

fn default_ssh_port() -> u16 {
    22
}

/// 实验室共享服务器（VPS）登记配置（不含 SSH 密码明文，密码独立存于 Windows 凭据管理器）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LabVpsProfile {
    pub id: String,
    /// 服务器备注名（如「4090 服务器」「A100 节点」）。
    pub name: String,
    /// 校园内网 IPv4、域名或 `~/.ssh/config` Host 别名。
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub ssh_port: u16,
    /// SSH 登录用户名（走 `~/.ssh/config` Host 别名时允许留空）。
    pub ssh_user: String,
    pub auth_mode: VpsAuthMode,
    /// 可选 SSH 私钥文件路径（仅 `KeyOrConfig` 模式下使用，留空走系统默认密钥）。
    pub identity_file: String,
    /// 该服务器默认选用的校园网账号 `AccountProfile::id`（为空或失效时回退到当前活跃账号）。
    pub preferred_account_id: String,
}

impl Default for LabVpsProfile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            host: String::new(),
            ssh_port: 22,
            ssh_user: String::new(),
            auth_mode: VpsAuthMode::KeyOrConfig,
            identity_file: String::new(),
            preferred_account_id: String::new(),
        }
    }
}

impl LabVpsProfile {
    pub fn normalized(&self) -> Self {
        let (parsed_user, parsed_host, parsed_port) = parse_ssh_target_input(&self.host)
            .unwrap_or_else(|| (None, sanitize_ssh_host_token(&self.host), None));
        let ssh_user = if !self.ssh_user.trim().is_empty() {
            sanitize_ssh_user_token(&self.ssh_user)
        } else {
            parsed_user.unwrap_or_default()
        };
        let raw_port = if self.ssh_port == 0 || self.ssh_port == 22 {
            parsed_port.unwrap_or(22)
        } else {
            self.ssh_port
        };
        Self {
            id: self.id.trim().to_string(),
            name: self.name.trim().to_string(),
            host: parsed_host,
            ssh_port: if raw_port == 0 { 22 } else { raw_port },
            ssh_user,
            auth_mode: self.auth_mode,
            identity_file: self
                .identity_file
                .trim()
                .trim_matches('"')
                .trim()
                .to_string(),
            preferred_account_id: self.preferred_account_id.trim().to_string(),
        }
    }

    pub fn ssh_destination(&self) -> String {
        let user = self.ssh_user.trim();
        let host = self.host.trim();
        if user.is_empty() {
            host.to_string()
        } else {
            format!("{user}@{host}")
        }
    }

    pub fn ssh_endpoint_label(&self) -> String {
        let dest = self.ssh_destination();
        if self.ssh_port == 22 || self.ssh_port == 0 {
            dest
        } else {
            format!("{dest}:{}", self.ssh_port)
        }
    }

    /// 生成可直接粘贴到终端执行的 `ssh` 登录命令。
    pub fn ssh_cli_command(&self) -> String {
        let mut parts = vec!["ssh".to_string()];
        if self.ssh_port != 0 && self.ssh_port != 22 {
            parts.push("-p".to_string());
            parts.push(self.ssh_port.to_string());
        }
        let key = self.identity_file.trim();
        if self.auth_mode == VpsAuthMode::KeyOrConfig && !key.is_empty() {
            parts.push("-i".to_string());
            if key.contains(' ') {
                parts.push(format!("\"{key}\""));
            } else {
                parts.push(key.to_string());
            }
        }
        parts.push(self.ssh_destination());
        parts.join(" ")
    }

    pub fn display_name(&self) -> String {
        let name = self.name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
        let ep = self.ssh_endpoint_label();
        if !ep.is_empty() {
            ep
        } else {
            "未命名服务器".to_string()
        }
    }
}

fn sanitize_ssh_host_token(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('-');
    trimmed
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect()
}

fn sanitize_ssh_user_token(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('-');
    trimmed
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control() && *c != '@')
        .collect()
}

/// 智能解析用户输入的服务器地址或粘贴的完整 `ssh` 命令，如：
/// - `172.16.24.88`
/// - `ubuntu@172.16.24.88:2222`
/// - `ssh -p 2222 ubuntu@172.16.24.88`
pub fn parse_ssh_target_input(raw: &str) -> Option<(Option<String>, String, Option<u16>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut port_opt: Option<u16> = None;
    let mut user_opt: Option<String> = None;
    let mut target_tok: Option<&str> = None;

    let mut idx = 0usize;
    if tokens
        .first()
        .is_some_and(|t| t.eq_ignore_ascii_case("ssh") || t.eq_ignore_ascii_case("ssh.exe"))
    {
        idx = 1;
    }

    while idx < tokens.len() {
        let tok = tokens[idx];
        if tok == "-p" {
            if let Some(next) = tokens.get(idx + 1) {
                if let Ok(p) = next.parse::<u16>() {
                    if p > 0 {
                        port_opt = Some(p);
                    }
                }
                idx += 2;
                continue;
            }
        } else if let Some(rest) = tok.strip_prefix("-p") {
            if let Ok(p) = rest.parse::<u16>() {
                if p > 0 {
                    port_opt = Some(p);
                }
                idx += 1;
                continue;
            }
        } else if tok == "-l" {
            if let Some(next) = tokens.get(idx + 1) {
                let u = sanitize_ssh_user_token(next);
                if !u.is_empty() {
                    user_opt = Some(u);
                }
                idx += 2;
                continue;
            }
        } else if matches!(tok, "-i" | "-o" | "-J" | "-F") {
            idx += 2;
            continue;
        } else if tok.starts_with('-') {
            idx += 1;
            continue;
        } else if target_tok.is_none() {
            target_tok = Some(tok);
        }
        idx += 1;
    }

    let raw_target = target_tok?;
    let without_scheme = raw_target
        .strip_prefix("ssh://")
        .or_else(|| raw_target.strip_prefix("SSH://"))
        .unwrap_or(raw_target)
        .trim_end_matches('/');

    let (maybe_user, host_port) = match without_scheme.rsplit_once('@') {
        Some((u, hp)) => {
            let clean_u = sanitize_ssh_user_token(u);
            (
                if clean_u.is_empty() {
                    None
                } else {
                    Some(clean_u)
                },
                hp,
            )
        }
        None => (None, without_scheme),
    };
    if maybe_user.is_some() {
        user_opt = maybe_user;
    }

    let (host_part, inline_port) = if let Some(bracketed) = host_port.strip_prefix('[') {
        if let Some((ipv6, rest)) = bracketed.split_once(']') {
            let p = rest
                .strip_prefix(':')
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|&p| p > 0);
            (format!("[{ipv6}]"), p)
        } else {
            (host_port.to_string(), None)
        }
    } else if host_port.matches(':').count() == 1 {
        let (h, p_str) = host_port.rsplit_once(':').unwrap();
        if let Ok(p) = p_str.parse::<u16>() {
            (h.to_string(), (p > 0).then_some(p))
        } else {
            (host_port.to_string(), None)
        }
    } else {
        (host_port.to_string(), None)
    };

    if inline_port.is_some() && port_opt.is_none() {
        port_opt = inline_port;
    }

    let clean_host = sanitize_ssh_host_token(&host_part);
    if clean_host.is_empty() {
        return None;
    }
    Some((user_opt, clean_host, port_opt))
}

/// 实验室 VPS 校园网实时运行状态枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VpsNetState {
    #[default]
    Unknown,
    Checking,
    Authenticating,
    LoggingOut,
    Online,
    Offline,
    SshError,
}

impl VpsNetState {
    pub const fn is_busy(self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Authenticating | Self::LoggingOut
        )
    }
}

/// 共享 VPS 当前在线会话的账号归属判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VpsSessionOwner {
    #[default]
    Unknown,
    /// 已由校园网自助服务确认属于本人保存的学号（或本次刚由本助手登录）。
    CurrentUser,
    /// 自助服务确认不在本人已保存学号的在线设备中，即实验室其他同学已登录。
    OtherUser,
}

/// 单台实验室 VPS 的最近一次检测/操作状态快照（由守护进程通过 IPC 推送）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabVpsStatus {
    pub vps_id: String,
    pub state: VpsNetState,
    #[serde(default)]
    pub portal_ip: String,
    #[serde(default)]
    pub gateway_label: String,
    #[serde(default)]
    pub rtt_ms: Option<u64>,
    #[serde(default)]
    pub owner: VpsSessionOwner,
    #[serde(default)]
    pub owner_account_label: String,
    /// 门户 `chkstatus` 直接返回的当前在线脱敏学号（如 `"20******15"`）。
    #[serde(default)]
    pub online_uid_masked: String,
    /// 门户 `chkstatus` 直接返回的当前在线出口中文名（如 `"中国联通"`、`"校园网"`）。
    #[serde(default)]
    pub online_carrier: String,
    /// 门户 `chkstatus` 返回的当前公网出口 IPv4（如 `"182.91.186.17"`）。
    #[serde(default)]
    pub public_ip: String,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub updated_at_unix: Option<i64>,
}

impl LabVpsStatus {
    /// 提取在线状态下的「账号 · 运营商」展示标签（如 `"联通宽带 · 联通"`、`"科研号 · 电信"`、`"20******15 · 联通"`）。
    pub fn online_account_carrier_tag(&self) -> String {
        let (acct_raw, suffix_car) = split_account_and_carrier_hint(&self.owner_account_label);
        let car = short_carrier_tag_opt(&self.online_carrier)
            .or_else(|| suffix_car.and_then(short_carrier_tag_opt))
            .unwrap_or("");
        let uid = self.online_uid_masked.trim();

        match self.owner {
            VpsSessionOwner::CurrentUser => {
                if !acct_raw.is_empty() && !is_carrier_only_label(acct_raw) {
                    if car.is_empty() {
                        acct_raw.to_string()
                    } else {
                        format!("{acct_raw} · {car}")
                    }
                } else if !uid.is_empty() && !car.is_empty() {
                    format!("{uid} · {car}")
                } else if !car.is_empty() {
                    format!("本人 · {car}")
                } else if !uid.is_empty() {
                    uid.to_string()
                } else {
                    "本人在线".to_string()
                }
            }
            VpsSessionOwner::OtherUser => {
                if !uid.is_empty() && !car.is_empty() {
                    format!("{uid} · {car}")
                } else if !uid.is_empty() {
                    format!("同学 {uid}")
                } else if !car.is_empty() {
                    format!("同学 · {car}")
                } else {
                    "同学已登".to_string()
                }
            }
            VpsSessionOwner::Unknown => {
                if !uid.is_empty() && !car.is_empty() {
                    format!("{uid} · {car}")
                } else if !car.is_empty() {
                    format!("在线 · {car}")
                } else if !uid.is_empty() {
                    uid.to_string()
                } else {
                    "校园网在线".to_string()
                }
            }
        }
    }
}

fn split_account_and_carrier_hint(raw: &str) -> (&str, Option<&str>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ("", None);
    }
    let (left, hint) = if let Some((l, r)) = trimmed.rsplit_once('（') {
        (l.trim(), Some(r.trim_end_matches('）').trim()))
    } else if let Some((l, r)) = trimmed.split_once(" · ") {
        (l.trim(), Some(r.trim()))
    } else {
        (trimmed, None)
    };
    let acct_base = left.split_once(" (").map(|(a, _)| a.trim()).unwrap_or(left);
    (acct_base, hint.filter(|s| !s.is_empty()))
}

fn short_carrier_tag_opt(raw: &str) -> Option<&str> {
    match raw.trim() {
        "" => None,
        "1" | "中国电信" | "电信" => Some("电信"),
        "2" | "中国联通" | "联通" => Some("联通"),
        "3" | "中国移动" | "移动" => Some("移动"),
        "4" | "广电网络" | "广电" => Some("广电"),
        "0" | "校园网" => Some("校园网"),
        other => Some(other),
    }
}

fn is_carrier_only_label(s: &str) -> bool {
    matches!(
        s.trim(),
        "中国电信"
            | "中国联通"
            | "中国移动"
            | "广电网络"
            | "校园网"
            | "电信"
            | "联通"
            | "移动"
            | "广电"
    )
}

/// 规范化用户手动输入的自定义网关地址（支持直接输 `192.168.125.21`、`http://192.168.125.21` 或粘贴完整 `/drcom/login?...` 链接）。
pub fn normalize_custom_portal_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = url::Url::parse(&with_scheme).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?;
    if host.is_empty() || host.contains(' ') {
        return None;
    }
    let host_fmt = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_ascii_lowercase()
    };
    Some(match parsed.port() {
        Some(port) => format!("{}://{}:{}", parsed.scheme(), host_fmt, port),
        None => format!("{}://{}", parsed.scheme(), host_fmt),
    })
}

/// 校区 / 认证网关选择模式（默认 `Auto` 自动识别育才、雁山、王城三校区网关）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampusZone {
    #[default]
    Auto,
    Yucai,
    Yanshan,
    Wangcheng,
    Custom,
}

impl CampusZone {
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::Yucai,
        Self::Yanshan,
        Self::Wangcheng,
        Self::Custom,
    ];

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Auto => "自动探测",
            Self::Yucai => "育才校区",
            Self::Yanshan => "雁山校区",
            Self::Wangcheng => "王城校区",
            Self::Custom => "自定义",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Auto => "自动竞速探测育才/雁山网关并嗅探王城/内网强制门户，跨校区移动无感切换",
            Self::Yucai => "优先连接育才校区网关（yc.gxnu.edu.cn / 192.168.125.13）",
            Self::Yanshan => "优先连接雁山校区网关（192.168.125.21），不可达时自动回退探测",
            Self::Wangcheng => "优先嗅探王城校区强制门户网关并与校内主网关竞速匹配",
            Self::Custom => "仅使用下方手动填写的自定义 Dr.COM 认证网关地址",
        }
    }
}

fn default_prevent_sleep() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// 活跃账号的学号镜像字段（向后兼容旧版配置与只读访问）。
    pub student_id: String,
    /// 活跃账号的运营商镜像字段。
    pub carrier: String,
    /// 所属校区 / 认证网关选路策略（默认 `Auto` 自动探测）。
    #[serde(default)]
    pub campus_zone: CampusZone,
    /// 当 `campus_zone == CampusZone::Custom` 时使用的自定义网关地址（如 `http://192.168.125.21`）。
    #[serde(default)]
    pub custom_portal_url: String,
    pub check_interval: i64,
    pub heartbeat_interval: i64,
    pub offline_interval: i64,
    pub confirm_failures: i64,
    pub auto_start_monitoring: bool,
    pub auto_boot: bool,
    /// 监控开启时默认阻止系统进入自动睡眠及 Win11 后台冻结（不区分交直流电源，屏幕仍正常熄灭；暂停监控时自动释放）。
    #[serde(default = "default_prevent_sleep")]
    pub prevent_sleep: bool,
    pub notify_toast: bool,
    pub notify_wechat: bool,
    pub notify_quiet_minutes: i64,
    /// 活跃账号的可选月流量提醒上限（GB）；`0` 表示不限制。
    pub monthly_quota_gb: i64,
    /// 是否在联网状态下定期后台静默检查 GitHub Release 新版本（默认开启）。
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    /// 用户主动选择「跳过此版本」的版本号；为空表示不跳过任何版本。
    #[serde(default)]
    pub skipped_update_version: String,
    /// 多账号配置列表（为空且旧版 `student_id` 非空时自动平滑迁移）。
    #[serde(default)]
    pub accounts: Vec<AccountProfile>,
    /// 当前活跃账号的 `AccountProfile::id`。
    #[serde(default)]
    pub active_account_id: String,
    /// 登记的实验室共享 VPS 服务器列表。
    #[serde(default)]
    pub lab_vps_list: Vec<LabVpsProfile>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            student_id: String::new(),
            carrier: "2".to_string(),
            campus_zone: CampusZone::Auto,
            custom_portal_url: String::new(),
            check_interval: 30,
            heartbeat_interval: 600,
            offline_interval: 15,
            confirm_failures: 2,
            auto_start_monitoring: false,
            auto_boot: false,
            prevent_sleep: true,
            notify_toast: true,
            notify_wechat: false,
            notify_quiet_minutes: 3,
            monthly_quota_gb: 0,
            auto_check_updates: true,
            skipped_update_version: String::new(),
            accounts: Vec::new(),
            active_account_id: String::new(),
            lab_vps_list: Vec::new(),
        }
    }
}

impl Settings {
    /// 将配置值限制在支持的范围内，自动完成旧版单账号迁移并同步活跃账号镜像字段。
    pub fn normalized(&self) -> Self {
        let legacy_sid = self.student_id.trim().to_string();
        let legacy_carrier = normalize_carrier(&self.carrier);
        let legacy_quota = self.monthly_quota_gb.clamp(0, 2000);

        let mut accounts: Vec<AccountProfile> = Vec::new();
        let mut seen_ids = std::collections::HashSet::new();
        if self.accounts.is_empty() {
            if !legacy_sid.is_empty() {
                accounts.push(AccountProfile {
                    id: "default".to_string(),
                    remark: String::new(),
                    student_id: legacy_sid.clone(),
                    carrier: legacy_carrier.clone(),
                    monthly_quota_gb: legacy_quota,
                });
            }
        } else {
            for (idx, raw) in self.accounts.iter().enumerate() {
                let mut p = raw.normalized();
                if p.id.is_empty() || seen_ids.contains(&p.id) {
                    let mut n = idx + 1;
                    loop {
                        let candidate = format!("acc-{n}");
                        if !seen_ids.contains(&candidate) {
                            p.id = candidate;
                            break;
                        }
                        n += 1;
                    }
                }
                seen_ids.insert(p.id.clone());
                accounts.push(p);
            }
        }

        let active_id = self.active_account_id.trim().to_string();
        let active_account_id = if accounts.iter().any(|a| a.id == active_id) {
            active_id
        } else {
            accounts.first().map(|a| a.id.clone()).unwrap_or_default()
        };

        let (student_id, carrier, monthly_quota_gb) = accounts
            .iter()
            .find(|a| a.id == active_account_id)
            .map(|a| (a.student_id.clone(), a.carrier.clone(), a.monthly_quota_gb))
            .unwrap_or((legacy_sid, legacy_carrier, legacy_quota));

        let campus_zone = match self.campus_zone {
            CampusZone::Custom => CampusZone::Custom,
            _ => CampusZone::Auto,
        };
        let custom_portal_url = normalize_custom_portal_origin(&self.custom_portal_url)
            .unwrap_or_else(|| self.custom_portal_url.trim().to_string());

        let mut lab_vps_list: Vec<LabVpsProfile> = Vec::with_capacity(self.lab_vps_list.len());
        let mut seen_vps_ids = std::collections::HashSet::new();
        for (idx, raw_vps) in self.lab_vps_list.iter().enumerate() {
            let mut v = raw_vps.normalized();
            if v.host.is_empty() {
                continue;
            }
            if v.id.is_empty() || seen_vps_ids.contains(&v.id) {
                let mut n = idx + 1;
                loop {
                    let candidate = format!("vps-{n}");
                    if !seen_vps_ids.contains(&candidate) {
                        v.id = candidate;
                        break;
                    }
                    n += 1;
                }
            }
            if !v.preferred_account_id.is_empty()
                && !accounts.iter().any(|a| a.id == v.preferred_account_id)
            {
                v.preferred_account_id.clear();
            }
            seen_vps_ids.insert(v.id.clone());
            lab_vps_list.push(v);
        }

        Self {
            student_id,
            carrier,
            campus_zone,
            custom_portal_url,
            check_interval: self.check_interval.clamp(10, 3600),
            heartbeat_interval: self.heartbeat_interval.clamp(60, 86400),
            offline_interval: self.offline_interval.clamp(5, 300),
            confirm_failures: self.confirm_failures.clamp(1, 5),
            auto_start_monitoring: self.auto_start_monitoring,
            auto_boot: self.auto_boot,
            prevent_sleep: self.prevent_sleep,
            notify_toast: self.notify_toast,
            notify_wechat: self.notify_wechat,
            notify_quiet_minutes: self.notify_quiet_minutes.clamp(1, 60),
            monthly_quota_gb,
            auto_check_updates: self.auto_check_updates,
            skipped_update_version: self
                .skipped_update_version
                .trim()
                .trim_start_matches(['v', 'V'])
                .to_string(),
            accounts,
            active_account_id,
            lab_vps_list,
        }
    }

    pub fn find_vps(&self, id: &str) -> Option<&LabVpsProfile> {
        self.lab_vps_list.iter().find(|v| v.id == id)
    }

    pub fn upsert_vps(&mut self, profile: LabVpsProfile) {
        let profile = profile.normalized();
        if let Some(existing) = self.lab_vps_list.iter_mut().find(|v| v.id == profile.id) {
            *existing = profile;
        } else {
            self.lab_vps_list.push(profile);
        }
        *self = self.normalized();
    }

    pub fn remove_vps(&mut self, vps_id: &str) -> Option<LabVpsProfile> {
        let pos = self.lab_vps_list.iter().position(|v| v.id == vps_id)?;
        let removed = self.lab_vps_list.remove(pos);
        *self = self.normalized();
        Some(removed)
    }

    /// 构建已登记实验室服务器的 `IP -> 服务器备注` 映射表（同时覆盖 `host` 与运行时探测到的校园网 `portal_ip`；若未填备注则值为空串，仍标记该 IP 属于已登记服务器）。
    pub fn vps_remarks_by_ip(
        &self,
        statuses: Option<&std::collections::HashMap<String, LabVpsStatus>>,
    ) -> std::collections::HashMap<String, String> {
        let mut map = std::collections::HashMap::new();
        for vps in &self.lab_vps_list {
            let remark = vps.name.trim();
            let host = vps.host.trim();
            let label_for = |ip: &str| -> String {
                if !remark.is_empty() {
                    remark.to_string()
                } else if !host.is_empty() && host != ip {
                    host.to_string()
                } else {
                    String::new()
                }
            };
            if !host.is_empty() {
                map.entry(host.to_string())
                    .or_insert_with(|| label_for(host));
            }
            if let Some(st) = statuses.and_then(|m| m.get(&vps.id)) {
                let pip = st.portal_ip.trim();
                if !pip.is_empty() {
                    map.insert(pip.to_string(), label_for(pip));
                }
            }
        }
        map
    }

    /// 返回某台实验室 VPS 应当使用的校园网账号（优先其绑定的指定账号，未绑定或已删时回退当前活跃账号）。
    pub fn resolve_vps_account(&self, vps: &LabVpsProfile) -> Option<&AccountProfile> {
        let pref = vps.preferred_account_id.trim();
        if !pref.is_empty() {
            if let Some(found) = self.find_account(pref) {
                return Some(found);
            }
        }
        self.active_account()
    }

    pub fn active_account(&self) -> Option<&AccountProfile> {
        self.accounts
            .iter()
            .find(|a| a.id == self.active_account_id)
            .or_else(|| self.accounts.first())
    }

    pub fn find_account(&self, id: &str) -> Option<&AccountProfile> {
        self.accounts.iter().find(|a| a.id == id)
    }

    /// 判断同一学号在配置列表中是否拥有多个不同出口条目（如「联通 + 校园网」）。
    pub fn has_same_student_id_peers(&self, acc: &AccountProfile) -> bool {
        let sid = acc.student_id.trim();
        !sid.is_empty()
            && self
                .accounts
                .iter()
                .filter(|a| a.student_id.trim() == sid)
                .count()
                > 1
    }

    /// 智能展示名：优先使用用户备注；若未填备注且同一学号下存在多个出口配置，则直接以出口名称（如「中国联通」「校园网」）区分；否则回退为脱敏学号。
    pub fn account_display_name(&self, acc: &AccountProfile) -> String {
        let remark = acc.remark.trim();
        if !remark.is_empty() {
            return remark.to_string();
        }
        if self.has_same_student_id_peers(acc) {
            return carrier_display_name(&acc.carrier).to_string();
        }
        acc.display_name()
    }

    /// 判断指定学号是否已配置某个出口编码（`"0"`..`"4"`）。
    pub fn has_carrier_for_student(&self, student_id: &str, carrier: &str) -> bool {
        let sid = student_id.trim();
        !sid.is_empty()
            && self
                .accounts
                .iter()
                .any(|a| a.student_id.trim() == sid && a.carrier == carrier)
    }

    /// 为同一学号派生新条目时智能推荐下一个尚未配置的出口（优先补齐 `"0"` 校园网，其次按常用运营商顺序挑选）。
    pub fn suggest_next_carrier_for(&self, student_id: &str) -> usize {
        for candidate in [0usize, 2, 1, 3, 4] {
            let code = candidate.to_string();
            if !self.has_carrier_for_student(student_id, &code) {
                return candidate;
            }
        }
        2
    }

    /// 查找同一学号下已存有加密凭据的已有账号 ID（供新增其他出口时直接免输复用密码）。
    pub fn reusable_cred_account_id<'a>(
        &'a self,
        student_id: &str,
        has_cred: impl Fn(&str) -> bool,
    ) -> Option<&'a str> {
        let sid = student_id.trim();
        if sid.is_empty() {
            return None;
        }
        if let Some(active) = self.active_account() {
            if active.student_id.trim() == sid && has_cred(&active.id) {
                return Some(active.id.as_str());
            }
        }
        self.accounts
            .iter()
            .find(|a| a.student_id.trim() == sid && has_cred(&a.id))
            .map(|a| a.id.as_str())
    }

    /// 返回当前活跃账号的展示名（优先备注，同号多出口次选运营商名，单账号回退脱敏学号）。
    pub fn active_display_name(&self) -> String {
        if let Some(acc) = self.active_account() {
            return self.account_display_name(acc);
        }
        if !self.student_id.trim().is_empty() {
            return mask_student_id(&self.student_id);
        }
        "未配置账号".to_string()
    }

    /// 切换当前活跃账号并同步镜像字段；账号不存在时返回错误。
    pub fn switch_active_account(&mut self, account_id: &str) -> Result<AccountProfile, String> {
        let Some(target) = self.accounts.iter().find(|a| a.id == account_id).cloned() else {
            return Err("未找到要切换的目标账号".to_string());
        };
        self.active_account_id = target.id.clone();
        self.student_id = target.student_id.clone();
        self.carrier = target.carrier.clone();
        self.monthly_quota_gb = target.monthly_quota_gb;
        Ok(target)
    }

    /// 新增或更新账号配置，可选同时设为当前活跃账号。
    pub fn upsert_account(&mut self, profile: AccountProfile, make_active: bool) {
        let profile = profile.normalized();
        if let Some(existing) = self.accounts.iter_mut().find(|a| a.id == profile.id) {
            *existing = profile.clone();
        } else {
            self.accounts.push(profile.clone());
        }
        if make_active || self.active_account_id.is_empty() {
            self.active_account_id = profile.id;
        }
        *self = self.normalized();
    }

    /// 删除指定账号；若删掉了活跃账号则自动切换到剩余第一个账号。
    pub fn remove_account(&mut self, account_id: &str) -> Option<AccountProfile> {
        let pos = self.accounts.iter().position(|a| a.id == account_id)?;
        let removed = self.accounts.remove(pos);
        if self.active_account_id == account_id {
            self.active_account_id = self
                .accounts
                .first()
                .map(|a| a.id.clone())
                .unwrap_or_default();
        }
        if self.accounts.is_empty() {
            self.student_id.clear();
            self.monthly_quota_gb = 0;
        }
        *self = self.normalized();
        Some(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_self_service_data_reports_its_age_and_live_data_does_not() {
        let now = 1_795_900_000i64;
        let mut d = SelfServiceData {
            fetched_at_unix: now,
            ..Default::default()
        };
        assert_eq!(d.cache_age_label(now), None);
        assert!(d.cache_hint().is_none());
        d.fetched_at_unix = 0;
        d.cached_at_unix = Some(now - 3 * 3600 - 5);
        assert_eq!(d.cache_age_label(now).as_deref(), Some("缓存 · 3 小时前"));
        d.cached_at_unix = Some(now - 2 * 86_400);
        assert_eq!(d.cache_age_label(now).as_deref(), Some("缓存 · 2 天前"));
        d.cached_at_unix = Some(now - 20);
        assert_eq!(d.cache_age_label(now).as_deref(), Some("缓存 · 刚刚"));
        assert!(d.cache_hint().unwrap().contains("本地缓存"));
    }

    #[test]
    fn labmate_student_id_mask_hides_grade_and_major_segments() {
        assert_eq!(mask_student_id_head_tail("2024010615"), "20******15");
        assert_eq!(mask_student_id_head_tail(" 20230900887 "), "20*******87");
        assert_eq!(mask_student_id_head_tail("12345"), "1***5");
        assert_eq!(mask_student_id_head_tail("abc"), "***");
        assert_eq!(mask_student_id_head_tail(""), "");
    }

    #[test]
    fn auth_ip_prefers_portal_ip_and_skips_virtual_tunnel_ips() {
        let r1 = DiagnosticResult::new(false, DisconnectReason::AuthExpired, "need auth")
            .with_ip("198.18.0.1", "198.18.0.2")
            .with_portal_ip(Some("192.0.2.42".to_string()));
        assert_eq!(r1.auth_ip(), "192.0.2.42");

        let r2 = DiagnosticResult::new(false, DisconnectReason::AuthExpired, "need auth")
            .with_ip("198.18.0.1", "198.18.0.2");
        assert_eq!(r2.auth_ip(), "");

        let r3 = DiagnosticResult::new(false, DisconnectReason::AuthExpired, "need auth")
            .with_ip("198.51.100.70", "198.51.100.1");
        assert_eq!(r3.auth_ip(), "198.51.100.70");
    }

    #[test]
    fn settings_clamp_to_supported_ranges() {
        let raw = Settings {
            student_id: "  demo-student  ".to_string(),
            carrier: "9".to_string(),
            check_interval: 1,
            heartbeat_interval: 99_999_999,
            offline_interval: 0,
            confirm_failures: 9,
            notify_quiet_minutes: 0,
            ..Default::default()
        }
        .normalized();

        assert_eq!(raw.student_id, "demo-student");
        assert_eq!(raw.carrier, "2");
        assert_eq!(raw.check_interval, 10);
        assert_eq!(raw.heartbeat_interval, 86_400);
        assert_eq!(raw.offline_interval, 5);
        assert_eq!(raw.confirm_failures, 5);
        assert_eq!(raw.notify_quiet_minutes, 1);

        let broadnet = AccountProfile {
            id: "acc-cbn".to_string(),
            remark: "宿舍广电".to_string(),
            student_id: "2024010615".to_string(),
            carrier: "4".to_string(),
            monthly_quota_gb: 0,
        }
        .normalized();
        assert_eq!(broadnet.carrier, "4");
    }

    #[test]
    fn settings_round_trip_through_json() {
        let text = r#"{
            "student_id": "demo-student",
            "carrier": "2",
            "check_interval": 300,
            "heartbeat_interval": 1800,
            "offline_interval": 15,
            "confirm_failures": 2,
            "auto_start_monitoring": true,
            "auto_boot": true,
            "notify_toast": true,
            "notify_wechat": false,
            "notify_quiet_minutes": 3,
            "unknown_future_key": 1
        }"#;
        let parsed: Settings = serde_json::from_str(text).expect("config must parse");
        assert_eq!(parsed.check_interval, 300);
        assert!(parsed.auto_boot);

        let dumped = serde_json::to_string(&parsed).expect("config must serialize");
        assert!(dumped.contains("\"student_id\":\"demo-student\""));
        assert!(!dumped.contains("unknown_future_key"));
    }

    #[test]
    fn legacy_single_account_config_migrates_into_accounts_list() {
        let legacy_json = r#"{
            "student_id": "20240001",
            "carrier": "1",
            "monthly_quota_gb": 50
        }"#;
        let parsed = serde_json::from_str::<Settings>(legacy_json)
            .unwrap()
            .normalized();
        assert_eq!(parsed.accounts.len(), 1);
        assert_eq!(parsed.active_account_id, "default");
        assert_eq!(parsed.accounts[0].student_id, "20240001");
        assert_eq!(parsed.accounts[0].carrier, "1");
        assert_eq!(parsed.accounts[0].monthly_quota_gb, 50);
        assert_eq!(parsed.active_display_name(), "2024***");
    }

    #[test]
    fn multi_account_switch_upsert_remove_and_display_name_priority() {
        let mut settings = Settings::default();
        settings.upsert_account(
            AccountProfile {
                id: "acc-dorm".into(),
                remark: "宿舍联通".into(),
                student_id: "20240001".into(),
                carrier: "2".into(),
                monthly_quota_gb: 0,
            },
            true,
        );
        settings.upsert_account(
            AccountProfile {
                id: "acc-lab".into(),
                remark: String::new(),
                student_id: "20249999".into(),
                carrier: "1".into(),
                monthly_quota_gb: 80,
            },
            false,
        );

        assert_eq!(settings.active_account_id, "acc-dorm");
        assert_eq!(settings.active_display_name(), "宿舍联通");
        assert_eq!(settings.student_id, "20240001");
        assert_eq!(settings.carrier, "2");

        settings.switch_active_account("acc-lab").unwrap();
        assert_eq!(settings.active_account_id, "acc-lab");
        assert_eq!(settings.student_id, "20249999");
        assert_eq!(settings.carrier, "1");
        assert_eq!(settings.monthly_quota_gb, 80);
        assert_eq!(settings.active_display_name(), "2024***");

        assert!(settings.switch_active_account("missing").is_err());

        settings.remove_account("acc-lab").unwrap();
        assert_eq!(settings.accounts.len(), 1);
        assert_eq!(settings.active_account_id, "acc-dorm");
        assert_eq!(settings.student_id, "20240001");
    }

    #[test]
    fn dual_exit_same_student_uses_carrier_names_and_suggests_missing_campus_exit() {
        let mut settings = Settings::default();
        settings.upsert_account(
            AccountProfile {
                id: "acc-isp".into(),
                remark: String::new(),
                student_id: "2024010615".into(),
                carrier: "2".into(),
                monthly_quota_gb: 0,
            },
            true,
        );
        // 仅单个出口且无备注时保持脱敏学号展示，推荐补齐 0（校园网）
        assert_eq!(settings.active_display_name(), "2024***");
        assert_eq!(settings.suggest_next_carrier_for("2024010615"), 0);

        // 新增同学号「校园网」出口且均未填备注时，自动以出口名称区分两条配置
        settings.upsert_account(
            AccountProfile {
                id: "acc-campus".into(),
                remark: String::new(),
                student_id: "2024010615".into(),
                carrier: "0".into(),
                monthly_quota_gb: 0,
            },
            false,
        );
        assert_eq!(settings.active_display_name(), "中国联通");
        let campus_acc = settings.find_account("acc-campus").unwrap();
        assert_eq!(settings.account_display_name(campus_acc), "校园网");
        assert_eq!(settings.suggest_next_carrier_for("2024010615"), 1);
        assert_eq!(
            settings.reusable_cred_account_id("2024010615", |id| id == "acc-isp"),
            Some("acc-isp")
        );
        assert_eq!(
            settings.reusable_cred_account_id("2024888888", |_| true),
            None
        );
    }

    #[test]
    fn parses_ssh_targets_and_preserves_update_check_default() {
        assert_eq!(
            parse_ssh_target_input("ssh -p 2222 ubuntu@172.16.24.88"),
            Some((Some("ubuntu".into()), "172.16.24.88".into(), Some(2222)))
        );
        assert_eq!(
            parse_ssh_target_input("lab@172.16.24.90:6022"),
            Some((Some("lab".into()), "172.16.24.90".into(), Some(6022)))
        );
        assert_eq!(
            parse_ssh_target_input("172.16.24.91"),
            Some((None, "172.16.24.91".into(), None))
        );
        // 拒绝纯选项字符串注入
        assert_eq!(parse_ssh_target_input("-oProxyCommand=calc"), None);

        // 缺省保持开启自动检查更新，显式关闭时完整保留用户选择
        let legacy_cfg = r#"{"student_id":"20240001"}"#;
        let migrated = serde_json::from_str::<Settings>(legacy_cfg)
            .unwrap()
            .normalized();
        assert!(migrated.auto_check_updates);

        let disabled_cfg = r#"{"student_id":"20240001","auto_check_updates":false}"#;
        let disabled = serde_json::from_str::<Settings>(disabled_cfg)
            .unwrap()
            .normalized();
        assert!(!disabled.auto_check_updates);
    }

    #[test]
    fn formats_online_vps_account_and_carrier_tag_cleanly() {
        // 1. 刚由助手点击登录后（括号后缀 + 自定义备注）
        let s1 = LabVpsStatus {
            state: VpsNetState::Online,
            owner: VpsSessionOwner::CurrentUser,
            owner_account_label: "联通宽带（中国联通）".into(),
            online_uid_masked: "20******15".into(),
            online_carrier: "中国联通".into(),
            ..Default::default()
        };
        assert_eq!(s1.online_account_carrier_tag(), "联通宽带 · 联通");

        // 2. 探测归属命中本人其他备注账号（圆点分隔）
        let s2 = LabVpsStatus {
            state: VpsNetState::Online,
            owner: VpsSessionOwner::CurrentUser,
            owner_account_label: "科研号 · 中国电信".into(),
            online_uid_masked: "20******88".into(),
            online_carrier: "中国电信".into(),
            ..Default::default()
        };
        assert_eq!(s2.online_account_carrier_tag(), "科研号 · 电信");

        // 3. 未填备注（名称退化为纯运营商）时自动用脱敏学号 + 运营商，避免「联通 · 联通」重复
        let s3 = LabVpsStatus {
            state: VpsNetState::Online,
            owner: VpsSessionOwner::CurrentUser,
            owner_account_label: "中国联通（中国联通）".into(),
            online_uid_masked: "20******15".into(),
            online_carrier: "中国联通".into(),
            ..Default::default()
        };
        assert_eq!(s3.online_account_carrier_tag(), "20******15 · 联通");

        // 4. 其他同学登录时展示同学脱敏学号 + 运营商
        let s4 = LabVpsStatus {
            state: VpsNetState::Online,
            owner: VpsSessionOwner::OtherUser,
            owner_account_label: "20******66 · 中国移动".into(),
            online_uid_masked: "20******66".into(),
            online_carrier: "中国移动".into(),
            ..Default::default()
        };
        assert_eq!(s4.online_account_carrier_tag(), "20******66 · 移动");

        // 5. 门户未回传 online_carrier 时从 owner_account_label 后缀提取运营商
        let s5 = LabVpsStatus {
            state: VpsNetState::Online,
            owner: VpsSessionOwner::CurrentUser,
            owner_account_label: "备用号（校园网）".into(),
            ..Default::default()
        };
        assert_eq!(s5.online_account_carrier_tag(), "备用号 · 校园网");
    }

    #[test]
    fn prevent_sleep_defaults_to_true_for_legacy_configs_and_preserves_explicit_false() {
        let legacy: Settings = serde_json::from_str(r#"{"student_id":"20240001"}"#).unwrap();
        assert!(legacy.prevent_sleep);
        assert!(legacy.normalized().prevent_sleep);

        let disabled: Settings =
            serde_json::from_str(r#"{"student_id":"20240001","prevent_sleep":false}"#).unwrap();
        assert!(!disabled.prevent_sleep);
        assert!(!disabled.normalized().prevent_sleep);
    }
}
