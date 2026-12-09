//! 历史流量消耗持久化归档与多维统计引擎（按月 / 按日 / 按时 + 按终端 IP 筛选）。
//!
//! 设计要点：
//! 1. **隐私零明文**：按 `HMAC-MD5(MachineGuid, 纯学号)` 脱敏隔离键分桶落盘 `traffic_history.json`，
//!    绝不落盘明文学号、密码、`sessionId` 或 `mac`。
//! 2. **守护进程零常驻内存**：守护进程仅在账单同步落盘瞬间读写归档，平时不常驻内存；
//!    图形界面仅在打开「设置 → 历史流量」时按需加载并按筛选条件缓存聚合结果（零每帧堆分配）。
//! 3. **时间切片守恒**：跨小时/跨天长连接会话（如实验室服务器连续多日在线）按区间重叠时长比例精确切片，
//!    严格保证 `24 小时之和 == 单日总量`、`当月各日之和 == 当月总量`，彻底消除单点脉冲失真。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Weekday};
use serde::{Deserialize, Serialize};

use crate::models::{LocalNicDay, OnlineDevice, RecentSession};

pub const HISTORY_ARCHIVE_FILE: &str = "traffic_history.json";
const ARCHIVE_SCHEMA_VERSION: u32 = 1;
const MAX_ARCHIVED_ACCOUNTS: usize = 8;
pub const MAX_RETENTION_MONTHS: usize = 12;
pub const DEFAULT_SYNC_MONTHS: u8 = 6;
/// 单次会话最大合理跨度保护（31 天），防止异常脏时间戳跨年污染切片。
const MAX_SESSION_SPAN_SECS: i64 = 31 * 86_400;

fn default_archive_version() -> u32 {
    ARCHIVE_SCHEMA_VERSION
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HistoryArchiveDisk {
    #[serde(default = "default_archive_version")]
    pub version: u32,
    #[serde(default)]
    pub accounts: Vec<AccountTrafficArchive>,
}

/// 单个脱敏账号的历史账单归档（IP 字典去重 + 紧凑会话序列）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountTrafficArchive {
    pub account_key: String,
    #[serde(default)]
    pub updated_at_unix: i64,
    /// IP 字典表（`ArchivedSession::ip_idx` 指向此表下标）。
    #[serde(default)]
    pub ips: Vec<String>,
    /// 已同步的自然月状态表（键为 `"YYYY-MM"`）。
    #[serde(default)]
    pub months: BTreeMap<String, ArchivedMonthState>,
    /// 按 `(login_sec, end_sec, ip_idx)` 升序去重的已结算会话列表。
    #[serde(default)]
    pub sessions: Vec<ArchivedSession>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedMonthState {
    /// 历史自然月是否已完整封存（封存后常规打开不再重复请求该月分页）。
    #[serde(default)]
    pub sealed: bool,
    #[serde(default)]
    pub synced_at_unix: i64,
    /// 当前增量游标是否可与门户 `total` 对账复用。
    #[serde(default)]
    pub cursor_valid: bool,
    #[serde(default)]
    pub watermark_ms: i64,
    #[serde(default)]
    pub watermark_sigs: Vec<String>,
    #[serde(default)]
    pub below_watermark_raw: u64,
}

impl ArchivedMonthState {
    pub fn usable_as_cursor(&self) -> bool {
        self.cursor_valid && self.watermark_ms > 0 && self.below_watermark_raw > 0
    }
}

/// 紧凑单条已结算会话（内存固定 48 字节 `Copy`，零堆指针）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedSession {
    /// 会话上线 Unix 秒时间戳。
    #[serde(rename = "s")]
    pub login_sec: i64,
    /// 会话结束 Unix 秒时间戳（`>= login_sec`）。
    #[serde(rename = "e")]
    pub end_sec: i64,
    /// 关联 `AccountTrafficArchive::ips` 的索引。
    #[serde(rename = "i")]
    pub ip_idx: u16,
    /// 实际下行流量（KB）。
    #[serde(rename = "d")]
    pub down_kb: u64,
    /// 实际上行流量（KB）。
    #[serde(rename = "u")]
    pub up_kb: u64,
    /// 校园网出口计费流量（KB）。
    #[serde(rename = "c", default, skip_serializing_if = "is_zero_u64")]
    pub campus_kb: u64,
}

impl ArchivedSession {
    /// 实际消耗总流量（KB）：优先取运营商/校园网实际上下行之和，为 0 时回退计费流量。
    pub fn actual_total_kb(self) -> u64 {
        let carrier = self.down_kb.saturating_add(self.up_kb);
        if carrier > 0 {
            carrier
        } else {
            self.campus_kb
        }
    }

    /// 供图表拆分的 `(下行 KB, 上行 KB)`：若仅有单向计费汇总字段，归入下行展示以保持柱高与总流量一致。
    pub fn display_down_up_kb(self) -> (f64, f64) {
        let carrier = self.down_kb.saturating_add(self.up_kb);
        if carrier > 0 {
            (self.down_kb as f64, self.up_kb as f64)
        } else {
            (self.campus_kb as f64, 0.0)
        }
    }
}

impl AccountTrafficArchive {
    pub fn new(account_key: impl Into<String>) -> Self {
        Self {
            account_key: account_key.into(),
            ..Default::default()
        }
    }

    pub fn ip_of(&self, idx: u16) -> &str {
        self.ips.get(idx as usize).map(String::as_str).unwrap_or("")
    }

    fn intern_ip(&mut self, ip: &str) -> Option<u16> {
        let clean = ip.trim();
        if clean.is_empty() {
            return None;
        }
        if let Some(pos) = self.ips.iter().position(|existing| existing == clean) {
            return u16::try_from(pos).ok();
        }
        let next = u16::try_from(self.ips.len()).ok()?;
        self.ips.push(clean.to_string());
        Some(next)
    }

    /// 判断最近 `months_back` 个自然月中是否仍有未同步或未封存的历史月份（不含当月）。
    pub fn has_unsynced_past_months(&self, now: NaiveDate, months_back: usize) -> bool {
        let span = months_back.clamp(1, MAX_RETENTION_MONTHS);
        for offset in 1..span {
            let (y, m) = shift_year_month(now.year(), now.month(), -(offset as i32));
            let ym = format!("{y:04}-{m:02}");
            let sealed = self.months.get(&ym).is_some_and(|st| st.sealed);
            if !sealed {
                return true;
            }
        }
        false
    }

    /// 合并某个自然月拉取到的会话记录：
    /// - `replace_month_range == true`（全量扫描某月）：先移除上线时间落在该自然月内的旧记录，再写入最新全量记录；
    /// - `replace_month_range == false`（增量水位线追加）：按 `(login_sec, end_sec, ip_idx)` 幂等去重合并。
    pub fn merge_month_sessions(
        &mut self,
        year: i32,
        month: u32,
        replace_month_range: bool,
        incoming: &[RecentSession],
        month_state: ArchivedMonthState,
        now_unix: i64,
    ) {
        let ym = format!("{year:04}-{month:02}");
        if replace_month_range {
            if let Some((m_start, m_end)) = local_month_bounds_unix(year, month) {
                self.sessions
                    .retain(|s| s.login_sec < m_start || s.login_sec >= m_end);
            }
        }

        let mut index_map: HashMap<(i64, i64, u16), usize> =
            HashMap::with_capacity(self.sessions.len() + incoming.len());
        for (idx, item) in self.sessions.iter().enumerate() {
            index_map.insert((item.login_sec, item.end_sec, item.ip_idx), idx);
        }

        for row in incoming {
            // 未下线的活跃占位行（logout_unix_ms 为 None 且流量全 0）等待门户下线结算后再入库，避免存下空壳行
            if row.logout_unix_ms.is_none()
                && row.actual_down_mb <= 0.0
                && row.actual_up_mb <= 0.0
                && row.campus_flow_mb <= 0.0
            {
                continue;
            }
            let Some(ip_idx) = self.intern_ip(&row.ip) else {
                continue;
            };
            let login_sec = row.login_unix_ms.div_euclid(1000);
            let raw_end = row
                .logout_unix_ms
                .map(|ms| ms.div_euclid(1000))
                .unwrap_or_else(|| login_sec.saturating_add(row.duration_secs as i64));
            let end_sec = raw_end
                .max(login_sec)
                .min(login_sec.saturating_add(MAX_SESSION_SPAN_SECS));

            let down_kb = mb_to_kb(row.actual_down_mb);
            let up_kb = mb_to_kb(row.actual_up_mb);
            let campus_kb = mb_to_kb(row.campus_flow_mb);

            let key = (login_sec, end_sec, ip_idx);
            if let Some(&pos) = index_map.get(&key) {
                let existing = &mut self.sessions[pos];
                existing.down_kb = existing.down_kb.max(down_kb);
                existing.up_kb = existing.up_kb.max(up_kb);
                existing.campus_kb = existing.campus_kb.max(campus_kb);
            } else {
                let pos = self.sessions.len();
                self.sessions.push(ArchivedSession {
                    login_sec,
                    end_sec,
                    ip_idx,
                    down_kb,
                    up_kb,
                    campus_kb,
                });
                index_map.insert(key, pos);
            }
        }

        self.sessions
            .sort_by_key(|s| (s.login_sec, s.end_sec, s.ip_idx));
        self.months.insert(ym, month_state);
        self.updated_at_unix = now_unix;
        self.prune_old_months(now_unix);
    }

    /// 清理超出 `MAX_RETENTION_MONTHS`（12 个月）的陈旧会话与无引用 IP。
    pub fn prune_old_months(&mut self, now_unix: i64) {
        let today = Local
            .timestamp_opt(now_unix, 0)
            .single()
            .map(|dt| dt.date_naive())
            .unwrap_or_else(|| Local::now().date_naive());
        let (cut_y, cut_m) = shift_year_month(
            today.year(),
            today.month(),
            -((MAX_RETENTION_MONTHS as i32) - 1),
        );
        let cutoff_ym = format!("{cut_y:04}-{cut_m:02}");
        self.months
            .retain(|ym, _| ym.as_str() >= cutoff_ym.as_str());

        if let Some((cutoff_unix, _)) = local_month_bounds_unix(cut_y, cut_m) {
            self.sessions.retain(|s| s.end_sec >= cutoff_unix);
        }
        self.compact_unused_ips();
    }

    fn compact_unused_ips(&mut self) {
        if self.ips.is_empty() {
            return;
        }
        let mut used = vec![false; self.ips.len()];
        for s in &self.sessions {
            if let Some(slot) = used.get_mut(s.ip_idx as usize) {
                *slot = true;
            }
        }
        if used.iter().all(|&u| u) {
            return;
        }
        let mut remap = vec![0u16; self.ips.len()];
        let mut new_ips = Vec::with_capacity(self.ips.len());
        for (old_idx, ip) in self.ips.drain(..).enumerate() {
            if used[old_idx] {
                remap[old_idx] = new_ips.len() as u16;
                new_ips.push(ip);
            }
        }
        self.ips = new_ips;
        for s in &mut self.sessions {
            s.ip_idx = remap.get(s.ip_idx as usize).copied().unwrap_or(0);
        }
    }
}

fn mb_to_kb(mb: f64) -> u64 {
    if mb.is_finite() && mb > 0.0 {
        (mb * 1024.0).round() as u64
    } else {
        0
    }
}

// ── 磁盘读写（供守护进程同步更新与 UI 进程只读按需加载）────────────────────

pub fn load_archive_disk(app_dir: &Path) -> HistoryArchiveDisk {
    let path = app_dir.join(HISTORY_ARCHIVE_FILE);
    let Ok(raw) = fs::read_to_string(&path) else {
        return HistoryArchiveDisk::default();
    };
    let Ok(disk) = serde_json::from_str::<HistoryArchiveDisk>(&raw) else {
        return HistoryArchiveDisk::default();
    };
    if disk.version != ARCHIVE_SCHEMA_VERSION {
        return HistoryArchiveDisk::default();
    }
    disk
}

pub fn load_account_archive(app_dir: &Path, account_key: &str) -> Option<AccountTrafficArchive> {
    let clean = account_key.trim();
    if clean.is_empty() {
        return None;
    }
    load_archive_disk(app_dir)
        .accounts
        .into_iter()
        .find(|a| a.account_key == clean)
}

pub fn upsert_account_archive(app_dir: &Path, updated: AccountTrafficArchive) -> bool {
    if updated.account_key.trim().is_empty() {
        return false;
    }
    let mut disk = load_archive_disk(app_dir);
    disk.version = ARCHIVE_SCHEMA_VERSION;
    if let Some(slot) = disk
        .accounts
        .iter_mut()
        .find(|a| a.account_key == updated.account_key)
    {
        *slot = updated;
    } else {
        disk.accounts.push(updated);
    }
    disk.accounts.sort_by(|a, b| {
        b.updated_at_unix
            .cmp(&a.updated_at_unix)
            .then_with(|| a.account_key.cmp(&b.account_key))
    });
    disk.accounts.truncate(MAX_ARCHIVED_ACCOUNTS);
    save_archive_disk(app_dir, &disk)
}

pub fn save_archive_disk(app_dir: &Path, disk: &HistoryArchiveDisk) -> bool {
    let Ok(json) = serde_json::to_vec(disk) else {
        return false;
    };
    if fs::create_dir_all(app_dir).is_err() {
        return false;
    }
    let path = app_dir.join(HISTORY_ARCHIVE_FILE);
    let tmp = app_dir.join(format!("{HISTORY_ARCHIVE_FILE}.tmp"));
    let write_ok = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(&json)?;
            f.flush()
        })
        .is_ok();
    if !write_ok {
        return false;
    }
    if fs::rename(&tmp, &path).is_err() {
        let copied = fs::copy(&tmp, &path).is_ok();
        let _ = fs::remove_file(&tmp);
        return copied;
    }
    true
}

// ── 日历与本地时区边界计算辅助 ────────────────────────────────────────────

/// 年月偏移计算（如 `(2026, 1, -2)` -> `(2025, 11)`）。
pub fn shift_year_month(year: i32, month: u32, delta_months: i32) -> (i32, u32) {
    let total = year * 12 + (month as i32 - 1) + delta_months;
    let new_year = total.div_euclid(12);
    let new_month = (total.rem_euclid(12) + 1) as u32;
    (new_year, new_month)
}

pub fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = shift_year_month(year, month, 1);
    let next_first = NaiveDate::from_ymd_opt(ny, nm, 1)
        .unwrap_or_else(|| NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
    next_first.pred_opt().map(|d| d.day()).unwrap_or(30)
}

pub fn local_midnight_unix(date: NaiveDate) -> Option<i64> {
    let dt = NaiveDateTime::new(date, NaiveTime::from_hms_opt(0, 0, 0)?);
    Local
        .from_local_datetime(&dt)
        .earliest()
        .or_else(|| Local.from_local_datetime(&dt).latest())
        .map(|z| z.timestamp())
}

pub fn local_month_bounds_unix(year: i32, month: u32) -> Option<(i64, i64)> {
    let start_date = NaiveDate::from_ymd_opt(year, month, 1)?;
    let (ny, nm) = shift_year_month(year, month, 1);
    let end_date = NaiveDate::from_ymd_opt(ny, nm, 1)?;
    Some((
        local_midnight_unix(start_date)?,
        local_midnight_unix(end_date)?,
    ))
}

fn weekday_cn(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    }
}

// ── 多维统计查询与聚合模型（月 / 日 / 时 + 按 IP 筛选）──────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StatsGranularity {
    /// 按自然月统计（近 6 个月 / 近 12 个月）。
    Month,
    /// 按日统计（近 30 天 或 指定自然月逐日）。
    #[default]
    Day,
    /// 按小时统计（近 24 小时 或 指定日期 00:00–23:00）。
    Hour,
}

impl StatsGranularity {
    pub const fn index(self) -> usize {
        match self {
            Self::Month => 0,
            Self::Day => 1,
            Self::Hour => 2,
        }
    }

    pub const fn from_index(idx: usize) -> Self {
        match idx {
            0 => Self::Month,
            2 => Self::Hour,
            _ => Self::Day,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DayWindow {
    Last30Days,
    CalendarMonth { year: i32, month: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HourWindow {
    Last24Hours,
    CalendarDay(NaiveDate),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TrafficStatsQuery {
    pub granularity: StatsGranularity,
    /// `Month` 粒度下的展示月数（`6` 或 `12`）。
    pub month_span: usize,
    pub day_window: DayWindow,
    pub hour_window: HourWindow,
    /// IP 筛选文本：空串表示全部终端；支持精确 IP 或前缀/子串/服务器备注关键字过滤。
    pub ip_filter: String,
}

/// 跨多小时长连接会话判定阈值（1.5 小时）：无本机分时网卡权重时按时间段合并统计并在悬浮卡给出简短说明。
const AVERAGED_SESSION_MIN_SECS: i64 = 5400;

/// 校园网 BRAS 跨小时切账边界尾差吸附阈值（5 分钟）：
/// 例如 `00:01:00–08:01:01` 超出 `08:00` 仅 61 秒，在每小时视图中吸附回 `0..=7` 时，避免在 `8时` 漏出碎柱。
const BOUNDARY_TAIL_SNAP_SECS: i64 = 300;

#[derive(Debug, Clone, Default)]
pub struct HourSpanBlock {
    /// 覆盖的起始小时槽下标（`0..24`）。
    pub start_hour: usize,
    /// 覆盖的结束小时槽下标（`0..24`，含端点，`end_hour >= start_hour`）。
    pub end_hour: usize,
    /// 是否由校园网未分时的跨多小时账单合并而成（`true` 时在图表渲染为跨时段宽块并直标总流量）。
    pub is_merged_period: bool,
    /// 单小时槽但流量主要由跨边界未分时账单按时长折算而来（仅在 `!is_merged_period` 时可能为 `true`）。
    pub is_averaged: bool,
    /// 该时间段包含尚未出账的本机实时物理网卡流量。
    pub has_live_local: bool,
    /// 是否包含当前正在进行的小时槽。
    pub is_current: bool,
    /// 紧凑时段标注（如 `"00:00–08:01"`），供宽块顶部直接展示。
    pub short_period: String,
    /// 完整日期与时段标题（如 `"2026-12-09 00:00–08:01"`），供悬浮明细卡与「最高时段」卡片展示。
    pub period_label: String,
    /// 该时间段覆盖的实际墙钟秒数（至少 3600 秒，用于计算该时段平均每小时流量）。
    pub wall_secs: u64,
    pub down_kb: f64,
    pub up_kb: f64,
    pub campus_kb: f64,
    pub online_secs: u64,
    pub session_count: u32,
    pub active_ip_count: usize,
    pub top_ip: Option<(String, f64)>,
}

impl HourSpanBlock {
    pub fn total_kb(&self) -> f64 {
        self.down_kb + self.up_kb
    }

    pub fn span_hours(&self) -> usize {
        self.end_hour.saturating_sub(self.start_hour) + 1
    }
}

#[derive(Debug, Clone, Default)]
pub struct TrafficBucket {
    pub short_label: String,
    pub full_label: String,
    pub down_kb: f64,
    pub up_kb: f64,
    pub campus_kb: f64,
    pub online_secs: u64,
    pub session_count: u32,
    pub active_ip_count: usize,
    pub top_ip: Option<(String, f64)>,
    pub is_current: bool,
    /// 该小时流量主要由校园网未分时的长账单按小时平分而来（用于在悬浮卡给出直白短提示）。
    pub is_averaged: bool,
    /// 该时间桶包含尚未出账的本机实时物理网卡流量。
    pub has_live_local: bool,
    /// 点击柱体下钻目标（月 -> 指定自然月按日；日 -> 指定日期按时）。
    pub drill_month: Option<(i32, u32)>,
    pub drill_day: Option<NaiveDate>,
}

impl TrafficBucket {
    pub fn total_kb(&self) -> f64 {
        self.down_kb + self.up_kb
    }
}

#[derive(Debug, Clone, Default)]
pub struct IpTrafficRank {
    pub ip: String,
    pub down_kb: f64,
    pub up_kb: f64,
    pub campus_kb: f64,
    pub online_secs: u64,
    pub session_count: u32,
    pub share_ratio: f32,
    pub is_online_now: bool,
}

impl IpTrafficRank {
    pub fn total_kb(&self) -> f64 {
        self.down_kb + self.up_kb
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatsDataSource {
    #[default]
    Empty,
    /// 校园网自助服务多终端账单归档（完整支持月/日/时 + 多终端 IP 筛选）。
    SelfServiceArchive,
    /// 尚未同步自助服务账单时的本机物理网卡按日历史参考（支持按月/按日）。
    LocalNicFallback,
}

#[derive(Debug, Clone, Default)]
pub struct TrafficStatsReport {
    pub source: StatsDataSource,
    pub period_title: String,
    pub buckets: Vec<TrafficBucket>,
    /// `StatsGranularity::Hour` 下的时段块序列：未分时的跨多小时账单自动合并为单个跨时段宽块，有分时数据的时段保持 1 小时单柱。
    pub hour_spans: Vec<HourSpanBlock>,
    pub total_down_kb: f64,
    pub total_up_kb: f64,
    pub total_campus_kb: f64,
    pub avg_bucket_kb: f64,
    pub peak_bucket_idx: Option<usize>,
    pub matched_session_count: u32,
    pub matched_online_secs: u64,
    pub matched_ip_count: usize,
    /// 当前时间窗口内全部活跃终端的流量排行（不受 `ip_filter` 隐藏，方便单点切换对比）。
    pub ip_ranking: Vec<IpTrafficRank>,
    /// 归档库中出现过的全部历史终端 IP（按历史总流量降序，供筛选下拉框选择）。
    pub all_known_ips: Vec<(String, f64)>,
    pub synced_month_count: usize,
    pub last_synced_unix: Option<i64>,
}

impl TrafficStatsReport {
    pub fn total_kb(&self) -> f64 {
        self.total_down_kb + self.total_up_kb
    }
}

struct RawSlotSpec {
    start_unix: i64,
    end_unix: i64,
    short_label: String,
    full_label: String,
    is_current: bool,
    drill_month: Option<(i32, u32)>,
    drill_day: Option<NaiveDate>,
}

struct LocalHourlyLookup<'a> {
    by_date: HashMap<NaiveDate, &'a [[u64; 2]; 24]>,
}

impl<'a> LocalHourlyLookup<'a> {
    fn new(days: &'a [LocalNicDay]) -> Self {
        let mut by_date = HashMap::new();
        for d in days {
            if let Some(h) = &d.hourly {
                if let Ok(date) = NaiveDate::parse_from_str(&d.date, "%Y-%m-%d") {
                    by_date.insert(date, h);
                }
            }
        }
        Self { by_date }
    }

    fn is_empty(&self) -> bool {
        self.by_date.is_empty()
    }

    fn get_date(&self, date: &NaiveDate) -> Option<&'a [[u64; 2]; 24]> {
        self.by_date.get(date).copied()
    }

    fn hour_kb_at(&self, hour_start_unix: i64) -> (f64, f64) {
        let Some(dt) = Local.timestamp_opt(hour_start_unix, 0).single() else {
            return (0.0, 0.0);
        };
        let Some(arr) = self.by_date.get(&dt.date_naive()) else {
            return (0.0, 0.0);
        };
        let slot = arr[(dt.hour().min(23)) as usize];
        (slot[0] as f64 / 1024.0, slot[1] as f64 / 1024.0)
    }
}

/// 执行一次多维流量聚合查询（在筛选参数未变化时由 UI 缓存结果，每帧 0 分配）。
pub fn evaluate_stats(
    archive: Option<&AccountTrafficArchive>,
    online_devices: &[OnlineDevice],
    vps_remarks: &HashMap<String, String>,
    local_campus_ip: &str,
    local_nic_days: &[LocalNicDay],
    query: &TrafficStatsQuery,
    now_unix: i64,
) -> TrafficStatsReport {
    let now_dt = Local
        .timestamp_opt(now_unix, 0)
        .single()
        .unwrap_or_else(Local::now);
    let today = now_dt.date_naive();

    let (period_title, specs) = build_slot_specs(query, now_dt, today);
    let has_archive_data = archive.is_some_and(|a| !a.sessions.is_empty() || !a.months.is_empty());

    if !has_archive_data && !local_nic_days.is_empty() {
        return evaluate_local_nic_fallback(
            local_nic_days,
            query,
            period_title,
            specs,
            local_campus_ip,
            now_unix,
        );
    }

    let Some(arch) = archive else {
        let buckets: Vec<TrafficBucket> = specs
            .iter()
            .map(|s| TrafficBucket {
                short_label: s.short_label.clone(),
                full_label: s.full_label.clone(),
                is_current: s.is_current,
                drill_month: s.drill_month,
                drill_day: s.drill_day,
                ..Default::default()
            })
            .collect();
        let hour_spans = if query.granularity == StatsGranularity::Hour {
            single_hour_spans_from_buckets(&buckets, &specs)
        } else {
            Vec::new()
        };
        return TrafficStatsReport {
            source: StatsDataSource::Empty,
            period_title,
            buckets,
            hour_spans,
            ..Default::default()
        };
    };

    // 1. 统计全库历史已知 IP 总量（供下拉菜单随时点选任意历史终端）
    let mut all_ip_totals: Vec<f64> = vec![0.0; arch.ips.len()];
    for s in &arch.sessions {
        if let Some(slot) = all_ip_totals.get_mut(s.ip_idx as usize) {
            let (d, u) = s.display_down_up_kb();
            *slot += d + u;
        }
    }
    let mut all_known_ips: Vec<(String, f64)> = arch
        .ips
        .iter()
        .enumerate()
        .map(|(i, ip)| (ip.clone(), all_ip_totals[i]))
        .collect();
    for dev in online_devices {
        let clean = dev.ip.trim();
        if !clean.is_empty() && !all_known_ips.iter().any(|(ip, _)| ip == clean) {
            all_known_ips.push((clean.to_string(), dev.campus_flow_kb as f64));
        }
    }
    all_known_ips.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    // 2. 预判每个字典 IP 是否匹配当前的 `ip_filter`（支持精确 IP、前缀/子串、`"本机"` 或服务器备注名）
    let filter_trimmed = query.ip_filter.trim();
    let ip_matches: Vec<bool> = arch
        .ips
        .iter()
        .map(|ip| matches_ip_filter(ip, filter_trimmed, local_campus_ip, vps_remarks))
        .collect();

    let online_ip_set: HashSet<&str> = online_devices.iter().map(|d| d.ip.trim()).collect();

    let mut buckets: Vec<TrafficBucket> = specs
        .iter()
        .map(|s| TrafficBucket {
            short_label: s.short_label.clone(),
            full_label: s.full_label.clone(),
            is_current: s.is_current,
            drill_month: s.drill_month,
            drill_day: s.drill_day,
            ..Default::default()
        })
        .collect();

    if specs.is_empty() {
        return TrafficStatsReport {
            source: StatsDataSource::SelfServiceArchive,
            period_title,
            buckets,
            all_known_ips,
            synced_month_count: arch.months.len(),
            last_synced_unix: (arch.updated_at_unix > 0).then_some(arch.updated_at_unix),
            ..Default::default()
        };
    }

    let win_start = specs.first().map(|s| s.start_unix).unwrap_or(0);
    let win_end = specs.last().map(|s| s.end_unix).unwrap_or(0);
    let ends: Vec<i64> = specs.iter().map(|s| s.end_unix).collect();

    let hourly_lookup = LocalHourlyLookup::new(local_nic_days);
    let clean_local_ip = local_campus_ip.trim();
    let local_ip_idx: Option<u16> = (!clean_local_ip.is_empty())
        .then(|| {
            arch.ips
                .iter()
                .position(|ip| ip == clean_local_ip)
                .map(|i| i as u16)
        })
        .flatten();
    let today_start_unix = local_midnight_unix(today).unwrap_or(0);
    let today_end_unix = today
        .succ_opt()
        .and_then(local_midnight_unix)
        .unwrap_or(today_start_unix + 86_400);
    let mut local_last_settled_end: i64 = 0;
    let mut settled_today_local_hour = [(0.0_f64, 0.0_f64); 24];

    let is_hour_view = query.granularity == StatsGranularity::Hour && specs.len() == 24;
    let mut per_bucket_ips: Vec<HashMap<String, f64>> = vec![HashMap::new(); specs.len()];
    let mut averaged_kb_by_bucket: Vec<f64> = vec![0.0; specs.len()];
    let mut unsplit_kb_by_hour: Vec<f64> = vec![0.0; specs.len()];
    let mut split_kb_by_hour: Vec<f64> = vec![0.0; specs.len()];
    let mut unsplit_groups_by_hour: Vec<Vec<(usize, usize, usize)>> = vec![Vec::new(); specs.len()];
    let mut intervals_by_hour: Vec<Vec<HourSessInterval>> = vec![Vec::new(); specs.len()];
    let mut window_ip_agg: HashMap<String, (f64, f64, f64, u64, u32)> = HashMap::new();
    let mut matched_ip_set: HashSet<String> = HashSet::new();
    let mut matched_session_count = 0u32;
    let mut matched_online_secs = 0u64;

    for (sess_uid, s) in arch.sessions.iter().enumerate() {
        let is_local_sess = local_ip_idx == Some(s.ip_idx);
        let sess_ip_str = arch.ip_of(s.ip_idx);
        let (sess_down, sess_up) = s.display_down_up_kb();
        let sess_campus = s.campus_kb as f64;
        let is_long_sess = (s.end_sec - s.login_sec) >= AVERAGED_SESSION_MIN_SECS;
        let nic_segments = if is_local_sess && is_long_sess && !hourly_lookup.is_empty() {
            compute_session_nic_segments(s, sess_down, sess_up, &hourly_lookup)
        } else {
            None
        };

        if is_local_sess {
            local_last_settled_end = local_last_settled_end.max(s.end_sec.max(s.login_sec));
            if s.end_sec > today_start_unix && s.login_sec < today_end_unix {
                if let Some(segs) = &nic_segments {
                    for &(seg_s, seg_e, seg_d, seg_u) in segs {
                        accumulate_today_local_hours(
                            &mut settled_today_local_hour,
                            today_start_unix,
                            seg_s,
                            seg_e,
                            seg_d,
                            seg_u,
                        );
                    }
                } else if s.end_sec > s.login_sec {
                    accumulate_today_local_hours(
                        &mut settled_today_local_hour,
                        today_start_unix,
                        s.login_sec,
                        s.end_sec,
                        sess_down,
                        sess_up,
                    );
                } else if s.login_sec >= today_start_unix && s.login_sec < today_end_unix {
                    let h = (((s.login_sec - today_start_unix) / 3600).clamp(0, 23)) as usize;
                    settled_today_local_hour[h].0 += sess_down;
                    settled_today_local_hour[h].1 += sess_up;
                }
            }
        }

        if s.end_sec < win_start || s.login_sec >= win_end || sess_ip_str.is_empty() {
            continue;
        }
        let ip_ok = ip_matches.get(s.ip_idx as usize).copied().unwrap_or(false);

        if s.end_sec <= s.login_sec {
            if s.login_sec < win_start || s.login_sec >= win_end {
                continue;
            }
            let idx = ends.partition_point(|&e| e <= s.login_sec);
            if let Some(spec) = specs.get(idx) {
                if s.login_sec >= spec.start_unix && s.login_sec < spec.end_unix {
                    let rank_entry = window_ip_agg.entry(sess_ip_str.to_string()).or_default();
                    rank_entry.0 += sess_down;
                    rank_entry.1 += sess_up;
                    rank_entry.2 += sess_campus;
                    rank_entry.4 = rank_entry.4.saturating_add(1);

                    if ip_ok {
                        matched_ip_set.insert(sess_ip_str.to_string());
                        matched_session_count = matched_session_count.saturating_add(1);
                        let b = &mut buckets[idx];
                        b.down_kb += sess_down;
                        b.up_kb += sess_up;
                        b.campus_kb += sess_campus;
                        b.session_count = b.session_count.saturating_add(1);
                        *per_bucket_ips[idx]
                            .entry(sess_ip_str.to_string())
                            .or_insert(0.0) += sess_down + sess_up;
                        if is_hour_view {
                            split_kb_by_hour[idx] += sess_down + sess_up;
                            intervals_by_hour[idx].push(HourSessInterval {
                                sess_uid,
                                start_h: idx,
                                end_h: idx,
                                actual_start: s.login_sec,
                                actual_end: s.login_sec,
                            });
                        }
                    }
                }
            }
            continue;
        }

        let span = (s.end_sec - s.login_sec) as f64;
        let first_idx = ends.partition_point(|&e| e <= s.login_sec);
        let mut overlaps: Vec<(usize, i64, i64)> = Vec::new();
        let mut win_overlap_secs = 0u64;
        let mut win_down = 0.0;
        let mut win_up = 0.0;
        let mut win_campus = 0.0;

        for (idx, spec) in specs.iter().enumerate().skip(first_idx) {
            if spec.start_unix >= s.end_sec {
                break;
            }
            let ov_start = s.login_sec.max(spec.start_unix);
            let ov_end = s.end_sec.min(spec.end_unix);
            if ov_end <= ov_start {
                continue;
            }
            overlaps.push((idx, ov_start, ov_end));
            let ov_secs = (ov_end - ov_start) as u64;
            let time_ratio = (ov_end - ov_start) as f64 / span;
            let c = sess_campus * time_ratio;
            let (d, u) = if let Some(segs) = &nic_segments {
                sum_segment_overlap(segs, ov_start, ov_end)
            } else {
                (sess_down * time_ratio, sess_up * time_ratio)
            };

            win_overlap_secs = win_overlap_secs.saturating_add(ov_secs);
            win_down += d;
            win_up += u;
            win_campus += c;
        }

        if overlaps.is_empty() {
            continue;
        }

        let rank_entry = window_ip_agg.entry(sess_ip_str.to_string()).or_default();
        rank_entry.0 += win_down;
        rank_entry.1 += win_up;
        rank_entry.2 += win_campus;
        rank_entry.3 = rank_entry.3.saturating_add(win_overlap_secs);
        rank_entry.4 = rank_entry.4.saturating_add(1);

        if ip_ok {
            matched_ip_set.insert(sess_ip_str.to_string());
            matched_session_count = matched_session_count.saturating_add(1);
            matched_online_secs = matched_online_secs.saturating_add(win_overlap_secs);

            let mut snapped_multi_hour: Option<(usize, usize)> = None;
            if is_hour_view && nic_segments.is_none() && is_long_sess && overlaps.len() >= 2 {
                let mut lo = 0usize;
                let mut hi = overlaps.len() - 1;
                if hi > lo && (overlaps[hi].2 - overlaps[hi].1) <= BOUNDARY_TAIL_SNAP_SECS {
                    hi -= 1;
                }
                if hi > lo && (overlaps[lo].2 - overlaps[lo].1) <= BOUNDARY_TAIL_SNAP_SECS {
                    lo += 1;
                }
                if hi > lo {
                    snapped_multi_hour = Some((lo, hi));
                }
            }

            if let Some((lo, hi)) = snapped_multi_hour {
                let sh = overlaps[lo].0;
                let eh = overlaps[hi].0;
                let act_s = overlaps.first().map(|o| o.1).unwrap_or(s.login_sec);
                let act_e = overlaps.last().map(|o| o.2).unwrap_or(s.end_sec);
                let snapped_slice = &overlaps[lo..=hi];
                let snapped_secs_sum: i64 = snapped_slice.iter().map(|&(_, os, oe)| oe - os).sum();
                let mut rem_secs = win_overlap_secs;

                for (k, &(idx, os, oe)) in snapped_slice.iter().enumerate() {
                    let w = if snapped_secs_sum > 0 {
                        (oe - os) as f64 / snapped_secs_sum as f64
                    } else {
                        1.0 / snapped_slice.len() as f64
                    };
                    let d = win_down * w;
                    let u = win_up * w;
                    let c = win_campus * w;
                    let ov_secs = if k + 1 == snapped_slice.len() {
                        rem_secs
                    } else {
                        let part = ((win_overlap_secs as f64) * w).round() as u64;
                        let clamped = part.min(rem_secs);
                        rem_secs -= clamped;
                        clamped
                    };

                    let b = &mut buckets[idx];
                    b.down_kb += d;
                    b.up_kb += u;
                    b.campus_kb += c;
                    b.online_secs = b.online_secs.saturating_add(ov_secs);
                    b.session_count = b.session_count.saturating_add(1);
                    averaged_kb_by_bucket[idx] += d + u;
                    *per_bucket_ips[idx]
                        .entry(sess_ip_str.to_string())
                        .or_insert(0.0) += d + u;
                    unsplit_kb_by_hour[idx] += d + u;
                    unsplit_groups_by_hour[idx].push((sh, eh, sess_uid));
                    intervals_by_hour[idx].push(HourSessInterval {
                        sess_uid,
                        start_h: sh,
                        end_h: eh,
                        actual_start: act_s,
                        actual_end: act_e,
                    });
                }
            } else {
                for &(idx, ov_start, ov_end) in &overlaps {
                    let ov_secs = (ov_end - ov_start) as u64;
                    let time_ratio = (ov_end - ov_start) as f64 / span;
                    let c = sess_campus * time_ratio;
                    let (d, u, used_time_average) = if let Some(segs) = &nic_segments {
                        let (sd, su) = sum_segment_overlap(segs, ov_start, ov_end);
                        (sd, su, false)
                    } else {
                        (sess_down * time_ratio, sess_up * time_ratio, is_long_sess)
                    };

                    let b = &mut buckets[idx];
                    b.down_kb += d;
                    b.up_kb += u;
                    b.campus_kb += c;
                    b.online_secs = b.online_secs.saturating_add(ov_secs);
                    b.session_count = b.session_count.saturating_add(1);
                    if used_time_average && query.granularity == StatsGranularity::Hour {
                        averaged_kb_by_bucket[idx] += d + u;
                    }
                    *per_bucket_ips[idx]
                        .entry(sess_ip_str.to_string())
                        .or_insert(0.0) += d + u;
                    if is_hour_view {
                        split_kb_by_hour[idx] += d + u;
                        intervals_by_hour[idx].push(HourSessInterval {
                            sess_uid,
                            start_h: idx,
                            end_h: idx,
                            actual_start: ov_start,
                            actual_end: ov_end,
                        });
                    }
                }
            }
        }
    }

    // 3. 补入本机今日尚未结算（晚于门户最后结算时间点）的实时每小时物理网卡流量，消除在线未切账空窗期
    if !clean_local_ip.is_empty() {
        if let Some(today_h) = hourly_lookup.get_date(&today) {
            let local_ip_ok =
                matches_ip_filter(clean_local_ip, filter_trimmed, local_campus_ip, vps_remarks);
            let mut extra_all_today_kb = 0.0;
            for (h, raw_slot) in today_h.iter().enumerate() {
                let h_start = today_start_unix + (h as i64) * 3600;
                let h_end = h_start + 3600;
                if h_start > now_unix || h_end <= local_last_settled_end {
                    continue;
                }
                let nic_d = raw_slot[0] as f64 / 1024.0;
                let nic_u = raw_slot[1] as f64 / 1024.0;
                let (set_d, set_u) = settled_today_local_hour[h];
                let extra_d = (nic_d - set_d).max(0.0);
                let extra_u = (nic_u - set_u).max(0.0);
                if extra_d + extra_u <= 0.0 {
                    continue;
                }
                extra_all_today_kb += extra_d + extra_u;

                if h_start >= win_start && h_start < win_end {
                    let idx = ends.partition_point(|&e| e <= h_start);
                    if let Some(spec) = specs.get(idx) {
                        if h_start >= spec.start_unix && h_start < spec.end_unix {
                            let rank_entry =
                                window_ip_agg.entry(clean_local_ip.to_string()).or_default();
                            rank_entry.0 += extra_d;
                            rank_entry.1 += extra_u;

                            if local_ip_ok {
                                matched_ip_set.insert(clean_local_ip.to_string());
                                let b = &mut buckets[idx];
                                b.down_kb += extra_d;
                                b.up_kb += extra_u;
                                b.has_live_local = true;
                                *per_bucket_ips[idx]
                                    .entry(clean_local_ip.to_string())
                                    .or_insert(0.0) += extra_d + extra_u;
                                if is_hour_view {
                                    split_kb_by_hour[idx] += extra_d + extra_u;
                                }
                            }
                        }
                    }
                }
            }
            if extra_all_today_kb > 0.0 {
                if let Some(entry) = all_known_ips
                    .iter_mut()
                    .find(|(ip, _)| ip == clean_local_ip)
                {
                    entry.1 += extra_all_today_kb;
                } else {
                    all_known_ips.push((clean_local_ip.to_string(), extra_all_today_kb));
                }
                all_known_ips.sort_by(|a, b| {
                    b.1.partial_cmp(&a.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| a.0.cmp(&b.0))
                });
            }
        }
    }

    for (idx, ip_map) in per_bucket_ips.iter().enumerate() {
        buckets[idx].active_ip_count = ip_map.len();
        let tot_b = buckets[idx].total_kb();
        buckets[idx].is_averaged = query.granularity == StatsGranularity::Hour
            && tot_b > 0.0
            && averaged_kb_by_bucket[idx] >= 0.5 * tot_b;
        buckets[idx].top_ip = ip_map
            .iter()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
            .filter(|(ip, kb)| !ip.is_empty() && **kb > 0.0)
            .map(|(ip, kb)| (ip.clone(), *kb));
    }

    let hour_spans = if is_hour_view {
        build_merged_hour_spans(
            &buckets,
            &specs,
            &per_bucket_ips,
            &unsplit_kb_by_hour,
            &split_kb_by_hour,
            &mut unsplit_groups_by_hour,
            &intervals_by_hour,
        )
    } else if query.granularity == StatsGranularity::Hour {
        single_hour_spans_from_buckets(&buckets, &specs)
    } else {
        Vec::new()
    };

    let grand_all_ips_kb: f64 = window_ip_agg.values().map(|v| v.0 + v.1).sum();
    let mut ip_ranking: Vec<IpTrafficRank> = window_ip_agg
        .into_iter()
        .filter_map(
            |(ip, (down_kb, up_kb, campus_kb, online_secs, session_count))| {
                if ip.is_empty() {
                    return None;
                }
                let tot = down_kb + up_kb;
                let share_ratio = if grand_all_ips_kb > 0.0 {
                    (tot / grand_all_ips_kb).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                Some(IpTrafficRank {
                    is_online_now: online_ip_set.contains(ip.as_str()),
                    ip,
                    down_kb,
                    up_kb,
                    campus_kb,
                    online_secs,
                    session_count,
                    share_ratio,
                })
            },
        )
        .collect();

    // 若有当前在线但本窗口尚无已结算记录的设备，也补入排行底部标注「在线」以便用户感知与点击
    for dev in online_devices {
        let clean = dev.ip.trim();
        if !clean.is_empty() && !ip_ranking.iter().any(|r| r.ip == clean) {
            ip_ranking.push(IpTrafficRank {
                ip: clean.to_string(),
                down_kb: 0.0,
                up_kb: 0.0,
                campus_kb: dev.campus_flow_kb as f64,
                online_secs: dev.use_time_secs.unwrap_or(0),
                session_count: 0,
                share_ratio: 0.0,
                is_online_now: true,
            });
        }
    }

    ip_ranking.sort_by(|a, b| {
        b.total_kb()
            .partial_cmp(&a.total_kb())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.is_online_now.cmp(&a.is_online_now))
            .then_with(|| a.ip.cmp(&b.ip))
    });

    let total_down_kb: f64 = buckets.iter().map(|b| b.down_kb).sum();
    let total_up_kb: f64 = buckets.iter().map(|b| b.up_kb).sum();
    let total_campus_kb: f64 = buckets.iter().map(|b| b.campus_kb).sum();
    let elapsed_slots = specs
        .iter()
        .filter(|s| s.start_unix <= now_unix)
        .count()
        .max(1);
    let avg_bucket_kb = (total_down_kb + total_up_kb) / elapsed_slots as f64;
    let peak_bucket_idx = buckets
        .iter()
        .enumerate()
        .filter(|(_, b)| b.total_kb() > 0.0)
        .max_by(|(_, a), (_, b)| {
            a.total_kb()
                .partial_cmp(&b.total_kb())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(idx, _)| idx);

    TrafficStatsReport {
        source: StatsDataSource::SelfServiceArchive,
        period_title,
        buckets,
        hour_spans,
        total_down_kb,
        total_up_kb,
        total_campus_kb,
        avg_bucket_kb,
        peak_bucket_idx,
        matched_session_count,
        matched_online_secs,
        matched_ip_count: matched_ip_set.len(),
        ip_ranking,
        all_known_ips,
        synced_month_count: arch.months.len(),
        last_synced_unix: (arch.updated_at_unix > 0).then_some(arch.updated_at_unix),
    }
}

#[derive(Clone, Copy)]
struct HourSessInterval {
    sess_uid: usize,
    start_h: usize,
    end_h: usize,
    actual_start: i64,
    actual_end: i64,
}

fn single_hour_span_at(b: &TrafficBucket, spec: &RawSlotSpec, idx: usize) -> HourSpanBlock {
    let wall_secs = (spec.end_unix - spec.start_unix).max(3600) as u64;
    let short_period = Local
        .timestamp_opt(spec.start_unix, 0)
        .single()
        .map(|dt| {
            let h = dt.hour();
            format!("{h:02}:00–{:02}:00", (h + 1) % 24)
        })
        .unwrap_or_else(|| b.short_label.clone());
    HourSpanBlock {
        start_hour: idx,
        end_hour: idx,
        is_merged_period: false,
        is_averaged: b.is_averaged,
        has_live_local: b.has_live_local,
        is_current: b.is_current,
        short_period,
        period_label: b.full_label.clone(),
        wall_secs,
        down_kb: b.down_kb,
        up_kb: b.up_kb,
        campus_kb: b.campus_kb,
        online_secs: b.online_secs,
        session_count: b.session_count,
        active_ip_count: b.active_ip_count,
        top_ip: b.top_ip.clone(),
    }
}

fn single_hour_spans_from_buckets(
    buckets: &[TrafficBucket],
    specs: &[RawSlotSpec],
) -> Vec<HourSpanBlock> {
    buckets
        .iter()
        .zip(specs.iter())
        .enumerate()
        .map(|(idx, (b, spec))| single_hour_span_at(b, spec, idx))
        .collect()
}

type SpanGroupKey = (usize, usize, usize);

fn build_merged_hour_spans(
    buckets: &[TrafficBucket],
    specs: &[RawSlotSpec],
    per_bucket_ips: &[HashMap<String, f64>],
    unsplit_kb_by_hour: &[f64],
    split_kb_by_hour: &[f64],
    unsplit_groups_by_hour: &mut [Vec<SpanGroupKey>],
    intervals_by_hour: &[Vec<HourSessInterval>],
) -> Vec<HourSpanBlock> {
    let n = buckets.len().min(specs.len());
    for grp in unsplit_groups_by_hour.iter_mut().take(n) {
        grp.sort_unstable();
        grp.dedup();
    }

    let hour_group: Vec<Option<&[SpanGroupKey]>> = (0..n)
        .map(|h| {
            let u_kb = unsplit_kb_by_hour[h];
            let s_kb = split_kb_by_hour[h];
            if u_kb > 0.0 && u_kb >= s_kb && !unsplit_groups_by_hour[h].is_empty() {
                Some(unsplit_groups_by_hour[h].as_slice())
            } else {
                None
            }
        })
        .collect();

    let mut out = Vec::with_capacity(n);
    let mut h = 0usize;
    while h < n {
        let Some(sig) = hour_group[h] else {
            out.push(single_hour_span_at(&buckets[h], &specs[h], h));
            h += 1;
            continue;
        };

        let mut eh = h;
        while eh + 1 < n && hour_group[eh + 1] == Some(sig) {
            eh += 1;
        }

        if eh == h {
            out.push(single_hour_span_at(&buckets[h], &specs[h], h));
            h += 1;
            continue;
        }

        let mut down_kb = 0.0;
        let mut up_kb = 0.0;
        let mut campus_kb = 0.0;
        let mut online_secs = 0u64;
        let mut has_live_local = false;
        let mut is_current = false;
        let mut merged_ips: HashMap<String, f64> = HashMap::new();
        let mut seen_uids: HashSet<usize> = HashSet::new();
        let mut min_start: Option<i64> = None;
        let mut max_end: Option<i64> = None;

        for idx in h..=eh {
            let b = &buckets[idx];
            down_kb += b.down_kb;
            up_kb += b.up_kb;
            campus_kb += b.campus_kb;
            online_secs = online_secs.saturating_add(b.online_secs);
            has_live_local |= b.has_live_local;
            is_current |= b.is_current;
            for (ip, kb) in &per_bucket_ips[idx] {
                *merged_ips.entry(ip.clone()).or_insert(0.0) += *kb;
            }
            for iv in &intervals_by_hour[idx] {
                seen_uids.insert(iv.sess_uid);
                let eff_s = if iv.start_h < h {
                    specs[h].start_unix
                } else {
                    iv.actual_start
                };
                let eff_e = if iv.end_h > eh {
                    specs[eh].end_unix
                } else {
                    iv.actual_end
                };
                min_start = Some(min_start.map_or(eff_s, |cur| cur.min(eff_s)));
                max_end = Some(max_end.map_or(eff_e, |cur| cur.max(eff_e)));
            }
        }

        let s_unix = min_start.unwrap_or(specs[h].start_unix);
        let e_unix = max_end.unwrap_or(specs[eh].end_unix).max(s_unix);
        let (short_period, period_label) = format_merged_period_labels(s_unix, e_unix);
        let wall_secs = (e_unix - s_unix).max(3600) as u64;
        let active_ip_count = merged_ips.len();
        let top_ip = merged_ips
            .into_iter()
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .filter(|(ip, kb)| !ip.is_empty() && *kb > 0.0);

        out.push(HourSpanBlock {
            start_hour: h,
            end_hour: eh,
            is_merged_period: true,
            is_averaged: false,
            has_live_local,
            is_current,
            short_period,
            period_label,
            wall_secs,
            down_kb,
            up_kb,
            campus_kb,
            online_secs,
            session_count: seen_uids.len() as u32,
            active_ip_count,
            top_ip,
        });

        h = eh + 1;
    }

    out
}

fn format_merged_period_labels(start_unix: i64, end_unix: i64) -> (String, String) {
    let Some(s_dt) = Local.timestamp_opt(start_unix, 0).single() else {
        return ("00:00–24:00".to_string(), "00:00–24:00".to_string());
    };
    let e_dt = Local.timestamp_opt(end_unix, 0).single().unwrap_or(s_dt);
    let start_hm = format!("{:02}:{:02}", s_dt.hour(), s_dt.minute());
    let s_date = s_dt.date_naive();
    let e_date = e_dt.date_naive();
    let is_next_midnight = Some(e_date) == s_date.succ_opt()
        && e_dt.hour() == 0
        && e_dt.minute() == 0
        && e_dt.second() == 0;
    let end_hm = if is_next_midnight {
        "24:00".to_string()
    } else {
        format!("{:02}:{:02}", e_dt.hour(), e_dt.minute())
    };
    let short_period = format!("{start_hm}–{end_hm}");
    let period_label = if e_date == s_date || is_next_midnight {
        format!("{} {short_period}", s_date.format("%Y-%m-%d"))
    } else {
        format!(
            "{} {start_hm} – {} {end_hm}",
            s_date.format("%Y-%m-%d"),
            e_date.format("%m-%d")
        )
    };
    (short_period, period_label)
}

fn compute_session_nic_segments(
    s: &ArchivedSession,
    sess_down: f64,
    sess_up: f64,
    hourly_lookup: &LocalHourlyLookup<'_>,
) -> Option<Vec<(i64, i64, f64, f64)>> {
    if s.end_sec <= s.login_sec {
        return None;
    }
    let mut raw: Vec<(i64, i64, f64, f64)> = Vec::new();
    let mut sum_rx = 0.0_f64;
    let mut sum_tx = 0.0_f64;
    let mut h_start = s.login_sec.div_euclid(3600) * 3600;
    while h_start < s.end_sec {
        let h_end = h_start + 3600;
        let seg_s = s.login_sec.max(h_start);
        let seg_e = s.end_sec.min(h_end);
        if seg_e > seg_s {
            let frac = (seg_e - seg_s) as f64 / 3600.0;
            let (nic_rx, nic_tx) = hourly_lookup.hour_kb_at(h_start);
            let wrx = nic_rx * frac;
            let wtx = nic_tx * frac;
            sum_rx += wrx;
            sum_tx += wtx;
            raw.push((seg_s, seg_e, wrx, wtx));
        }
        h_start = h_end;
    }
    let sum_tot = sum_rx + sum_tx;
    if sum_tot <= 0.0 || sum_tot < 0.25 * (sess_down + sess_up) {
        return None;
    }
    Some(
        raw.into_iter()
            .map(|(seg_s, seg_e, wrx, wtx)| {
                let d = if sum_rx > 0.0 {
                    sess_down * (wrx / sum_rx)
                } else {
                    sess_down * ((wrx + wtx) / sum_tot)
                };
                let u = if sum_tx > 0.0 {
                    sess_up * (wtx / sum_tx)
                } else {
                    sess_up * ((wrx + wtx) / sum_tot)
                };
                (seg_s, seg_e, d, u)
            })
            .collect(),
    )
}

fn sum_segment_overlap(segs: &[(i64, i64, f64, f64)], ov_start: i64, ov_end: i64) -> (f64, f64) {
    let mut d = 0.0;
    let mut u = 0.0;
    for &(seg_s, seg_e, seg_d, seg_u) in segs {
        if seg_e <= ov_start {
            continue;
        }
        if seg_s >= ov_end {
            break;
        }
        let s = seg_s.max(ov_start);
        let e = seg_e.min(ov_end);
        if e > s {
            let ratio = (e - s) as f64 / (seg_e - seg_s) as f64;
            d += seg_d * ratio;
            u += seg_u * ratio;
        }
    }
    (d, u)
}

fn accumulate_today_local_hours(
    out: &mut [(f64, f64); 24],
    today_start_unix: i64,
    seg_s: i64,
    seg_e: i64,
    seg_d: f64,
    seg_u: f64,
) {
    if seg_e <= seg_s {
        return;
    }
    let span = (seg_e - seg_s) as f64;
    for (h, slot) in out.iter_mut().enumerate() {
        let hs = today_start_unix + (h as i64) * 3600;
        let he = hs + 3600;
        let os = seg_s.max(hs);
        let oe = seg_e.min(he);
        if oe > os {
            let ratio = (oe - os) as f64 / span;
            slot.0 += seg_d * ratio;
            slot.1 += seg_u * ratio;
        }
    }
}

pub fn matches_ip_filter(
    ip: &str,
    filter: &str,
    local_campus_ip: &str,
    vps_remarks: &HashMap<String, String>,
) -> bool {
    let q = filter.trim();
    if q.is_empty() {
        return true;
    }
    let q_low = q.to_ascii_lowercase();
    if ip.to_ascii_lowercase().contains(&q_low) {
        return true;
    }
    if !local_campus_ip.is_empty() && ip == local_campus_ip && "本机".contains(q) {
        return true;
    }
    if let Some(remark) = vps_remarks.get(ip) {
        if remark.to_lowercase().contains(&q.to_lowercase()) || "服务器".contains(q) {
            return true;
        }
    }
    false
}

fn build_slot_specs(
    query: &TrafficStatsQuery,
    now_dt: chrono::DateTime<Local>,
    today: NaiveDate,
) -> (String, Vec<RawSlotSpec>) {
    match query.granularity {
        StatsGranularity::Month => {
            let span = query.month_span.clamp(3, MAX_RETENTION_MONTHS);
            let mut specs = Vec::with_capacity(span);
            let cur_y = today.year();
            let cur_m = today.month();
            let (start_y, start_m) = shift_year_month(cur_y, cur_m, -((span as i32) - 1));
            for i in (0..span).rev() {
                let (y, m) = shift_year_month(cur_y, cur_m, -(i as i32));
                let Some((start_unix, end_unix)) = local_month_bounds_unix(y, m) else {
                    continue;
                };
                let short_label = if span > 8 && (m == 1 || i == span - 1) {
                    format!("{:02}年{m}月", y % 100)
                } else {
                    format!("{m}月")
                };
                specs.push(RawSlotSpec {
                    start_unix,
                    end_unix,
                    short_label,
                    full_label: format!("{y}年{m:02}月"),
                    is_current: y == cur_y && m == cur_m,
                    drill_month: Some((y, m)),
                    drill_day: None,
                });
            }
            (
                format!("{start_y}年{start_m:02}月 – {cur_y}年{cur_m:02}月 · 每月流量"),
                specs,
            )
        }
        StatsGranularity::Day => match query.day_window {
            DayWindow::Last30Days => {
                let mut specs = Vec::with_capacity(30);
                for offset in (0..30i64).rev() {
                    let d = today - chrono::Duration::days(offset);
                    let Some(start_unix) = local_midnight_unix(d) else {
                        continue;
                    };
                    let end_unix = d
                        .succ_opt()
                        .and_then(local_midnight_unix)
                        .unwrap_or(start_unix + 86_400);
                    specs.push(RawSlotSpec {
                        start_unix,
                        end_unix,
                        short_label: d.format("%m-%d").to_string(),
                        full_label: format!("{} {}", d.format("%Y-%m-%d"), weekday_cn(d.weekday())),
                        is_current: d == today,
                        drill_month: None,
                        drill_day: Some(d),
                    });
                }
                ("近 30 天逐日消耗".to_string(), specs)
            }
            DayWindow::CalendarMonth { year, month } => {
                let days = days_in_month(year, month);
                let mut specs = Vec::with_capacity(days as usize);
                for day in 1..=days {
                    let Some(d) = NaiveDate::from_ymd_opt(year, month, day) else {
                        continue;
                    };
                    let Some(start_unix) = local_midnight_unix(d) else {
                        continue;
                    };
                    let end_unix = d
                        .succ_opt()
                        .and_then(local_midnight_unix)
                        .unwrap_or(start_unix + 86_400);
                    specs.push(RawSlotSpec {
                        start_unix,
                        end_unix,
                        short_label: format!("{day}日"),
                        full_label: format!("{} {}", d.format("%Y-%m-%d"), weekday_cn(d.weekday())),
                        is_current: d == today,
                        drill_month: None,
                        drill_day: Some(d),
                    });
                }
                let cur_ym = (today.year(), today.month());
                let prev_ym = shift_year_month(cur_ym.0, cur_ym.1, -1);
                let title = if (year, month) == cur_ym {
                    format!("{year}年{month:02}月（本月）· 每天流量")
                } else if (year, month) == prev_ym {
                    format!("{year}年{month:02}月（上月）· 每天流量")
                } else {
                    format!("{year}年{month:02}月 · 每天流量")
                };
                (title, specs)
            }
        },
        StatsGranularity::Hour => match query.hour_window {
            HourWindow::Last24Hours => {
                let cur_hour_start = now_dt
                    .with_minute(0)
                    .and_then(|dt| dt.with_second(0))
                    .and_then(|dt| dt.with_nanosecond(0))
                    .map(|dt| dt.timestamp())
                    .unwrap_or_else(|| now_dt.timestamp().div_euclid(3600) * 3600);
                let mut specs = Vec::with_capacity(24);
                for offset in (0..24i64).rev() {
                    let start_unix = cur_hour_start - offset * 3600;
                    let end_unix = start_unix + 3600;
                    let slot_dt = Local
                        .timestamp_opt(start_unix, 0)
                        .single()
                        .unwrap_or(now_dt);
                    let h = slot_dt.hour();
                    specs.push(RawSlotSpec {
                        start_unix,
                        end_unix,
                        short_label: format!("{h:02}"),
                        full_label: format!(
                            "{} {:02}:00–{:02}:00",
                            slot_dt.format("%Y-%m-%d"),
                            h,
                            (h + 1) % 24
                        ),
                        is_current: offset == 0,
                        drill_month: None,
                        drill_day: None,
                    });
                }
                ("近 24 小时逐时消耗".to_string(), specs)
            }
            HourWindow::CalendarDay(date) => {
                let mut specs = Vec::with_capacity(24);
                for h in 0..24u32 {
                    let Some(naive_t) = NaiveTime::from_hms_opt(h, 0, 0) else {
                        continue;
                    };
                    let dt = NaiveDateTime::new(date, naive_t);
                    let Some(start_unix) = Local
                        .from_local_datetime(&dt)
                        .earliest()
                        .or_else(|| Local.from_local_datetime(&dt).latest())
                        .map(|z| z.timestamp())
                    else {
                        continue;
                    };
                    let end_unix = start_unix + 3600;
                    let is_current = date == today && now_dt.hour() == h;
                    specs.push(RawSlotSpec {
                        start_unix,
                        end_unix,
                        short_label: format!("{h}时"),
                        full_label: format!(
                            "{} {:02}:00–{:02}:00",
                            date.format("%Y-%m-%d"),
                            h,
                            (h + 1) % 24
                        ),
                        is_current,
                        drill_month: None,
                        drill_day: None,
                    });
                }
                let yesterday = today.pred_opt().unwrap_or(today);
                let day_tag = if date == today {
                    "（今天）"
                } else if date == yesterday {
                    "（昨天）"
                } else {
                    ""
                };
                (
                    format!(
                        "{} {}{} · 每小时流量",
                        date.format("%Y年%m月%d日"),
                        weekday_cn(date.weekday()),
                        day_tag
                    ),
                    specs,
                )
            }
        },
    }
}

fn evaluate_local_nic_fallback(
    local_nic_days: &[LocalNicDay],
    query: &TrafficStatsQuery,
    period_title: String,
    specs: Vec<RawSlotSpec>,
    local_campus_ip: &str,
    now_unix: i64,
) -> TrafficStatsReport {
    let day_map: HashMap<&str, &LocalNicDay> = local_nic_days
        .iter()
        .map(|d| (d.date.as_str(), d))
        .collect();
    let hourly_lookup = LocalHourlyLookup::new(local_nic_days);
    let local_label = if local_campus_ip.trim().is_empty() {
        "本机网卡".to_string()
    } else {
        local_campus_ip.trim().to_string()
    };
    let ip_ok = query.ip_filter.trim().is_empty()
        || matches_ip_filter(
            &local_label,
            &query.ip_filter,
            local_campus_ip,
            &HashMap::new(),
        );

    let mut buckets: Vec<TrafficBucket> = specs
        .iter()
        .map(|s| TrafficBucket {
            short_label: s.short_label.clone(),
            full_label: s.full_label.clone(),
            is_current: s.is_current,
            drill_month: s.drill_month,
            drill_day: s.drill_day,
            ..Default::default()
        })
        .collect();

    let mut win_rx_kb = 0.0;
    let mut win_tx_kb = 0.0;

    for (idx, spec) in specs.iter().enumerate() {
        let mut rx_kb = 0.0;
        let mut tx_kb = 0.0;
        if query.granularity == StatsGranularity::Hour {
            let (hrx, htx) = hourly_lookup.hour_kb_at(spec.start_unix);
            rx_kb = hrx;
            tx_kb = htx;
        } else if let Some((y, m)) = spec.drill_month {
            let prefix = format!("{y:04}-{m:02}-");
            for d in local_nic_days {
                if d.date.starts_with(&prefix) {
                    rx_kb += d.rx_bytes as f64 / 1024.0;
                    tx_kb += d.tx_bytes as f64 / 1024.0;
                }
            }
        } else if let Some(date) = spec.drill_day {
            let key = date.format("%Y-%m-%d").to_string();
            if let Some(d) = day_map.get(key.as_str()) {
                rx_kb = d.rx_bytes as f64 / 1024.0;
                tx_kb = d.tx_bytes as f64 / 1024.0;
            }
        }
        win_rx_kb += rx_kb;
        win_tx_kb += tx_kb;
        if ip_ok && (rx_kb > 0.0 || tx_kb > 0.0) {
            buckets[idx].down_kb = rx_kb;
            buckets[idx].up_kb = tx_kb;
            buckets[idx].active_ip_count = 1;
            buckets[idx].top_ip = Some((local_label.clone(), rx_kb + tx_kb));
        }
    }

    let total_down_kb: f64 = buckets.iter().map(|b| b.down_kb).sum();
    let total_up_kb: f64 = buckets.iter().map(|b| b.up_kb).sum();
    let elapsed_slots = specs
        .iter()
        .filter(|s| s.start_unix <= now_unix)
        .count()
        .max(1);
    let peak_bucket_idx = buckets
        .iter()
        .enumerate()
        .filter(|(_, b)| b.total_kb() > 0.0)
        .max_by(|(_, a), (_, b)| {
            a.total_kb()
                .partial_cmp(&b.total_kb())
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(i, _)| i);

    let mut ip_ranking = Vec::new();
    if win_rx_kb + win_tx_kb > 0.0 {
        ip_ranking.push(IpTrafficRank {
            ip: local_label.clone(),
            down_kb: win_rx_kb,
            up_kb: win_tx_kb,
            campus_kb: 0.0,
            online_secs: 0,
            session_count: 0,
            share_ratio: 1.0,
            is_online_now: !local_campus_ip.is_empty(),
        });
    }
    let all_known_kb: f64 = local_nic_days
        .iter()
        .map(|d| (d.rx_bytes + d.tx_bytes) as f64 / 1024.0)
        .sum();

    let hour_spans = if query.granularity == StatsGranularity::Hour {
        single_hour_spans_from_buckets(&buckets, &specs)
    } else {
        Vec::new()
    };

    TrafficStatsReport {
        source: StatsDataSource::LocalNicFallback,
        period_title,
        buckets,
        hour_spans,
        total_down_kb,
        total_up_kb,
        total_campus_kb: 0.0,
        avg_bucket_kb: (total_down_kb + total_up_kb) / elapsed_slots as f64,
        peak_bucket_idx,
        matched_session_count: 0,
        matched_online_secs: 0,
        matched_ip_count: usize::from(total_down_kb + total_up_kb > 0.0),
        ip_ranking,
        all_known_ips: vec![(local_label, all_known_kb)],
        synced_month_count: 0,
        last_synced_unix: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proportional_time_slicing_conserves_hourly_daily_and_monthly_totals() {
        let mut arch = AccountTrafficArchive::new("fp_test_key");
        let base_date = NaiveDate::from_ymd_opt(2026, 11, 28).unwrap();
        // 构造一条跨 4 小时（22:00 -> 次日 02:00）的 400 MB 下行 + 80 MB 上行服务器长会话
        let start_dt = NaiveDateTime::new(base_date, NaiveTime::from_hms_opt(22, 0, 0).unwrap());
        let start_unix = Local
            .from_local_datetime(&start_dt)
            .earliest()
            .unwrap()
            .timestamp();
        let end_unix = start_unix + 4 * 3600;

        let sessions = vec![
            RecentSession {
                login_unix_ms: start_unix * 1000,
                logout_unix_ms: Some(end_unix * 1000),
                ip: "172.18.116.13".into(),
                duration_secs: 4 * 3600,
                campus_flow_mb: 0.0,
                actual_down_mb: 400.0,
                actual_up_mb: 80.0,
            },
            // 另一台终端在 11-28 10:15 -> 10:45 消耗 100 MB 下行
            RecentSession {
                login_unix_ms: (start_unix - 12 * 3600 + 900) * 1000,
                logout_unix_ms: Some((start_unix - 12 * 3600 + 2700) * 1000),
                ip: "172.16.24.195".into(),
                duration_secs: 1800,
                campus_flow_mb: 0.0,
                actual_down_mb: 100.0,
                actual_up_mb: 20.0,
            },
        ];

        arch.merge_month_sessions(
            2026,
            11,
            true,
            &sessions,
            ArchivedMonthState {
                sealed: true,
                synced_at_unix: end_unix + 3600,
                ..Default::default()
            },
            end_unix + 3600,
        );
        // 重复增量合并相同记录必须 100% 幂等不翻倍
        arch.merge_month_sessions(
            2026,
            11,
            false,
            &sessions,
            ArchivedMonthState {
                sealed: true,
                synced_at_unix: end_unix + 3600,
                ..Default::default()
            },
            end_unix + 3600,
        );
        assert_eq!(arch.sessions.len(), 2);
        assert_eq!(arch.ips.len(), 2);

        let now_unix = end_unix + 7200;

        // 1. 按月统计（2026-11）：两笔会话完整落在 11 月内，总计 (480 + 120) MB = 600 MB
        let q_month = TrafficStatsQuery {
            granularity: StatsGranularity::Month,
            month_span: 6,
            day_window: DayWindow::CalendarMonth {
                year: 2026,
                month: 11,
            },
            hour_window: HourWindow::CalendarDay(base_date),
            ip_filter: String::new(),
        };
        let rep_month = evaluate_stats(
            Some(&arch),
            &[],
            &HashMap::new(),
            "172.16.24.195",
            &[],
            &q_month,
            now_unix,
        );
        assert!((rep_month.total_kb() - 600.0 * 1024.0).abs() < 1.0);
        assert_eq!(rep_month.ip_ranking.len(), 2);
        assert_eq!(rep_month.ip_ranking[0].ip, "172.18.116.13");

        // 2. 按日统计（2026-11）：11-28 占 2h 服务器（240 MB）+ 本机（120 MB）= 360 MB；11-29 占 2h 服务器 = 240 MB
        let q_day = TrafficStatsQuery {
            granularity: StatsGranularity::Day,
            ..q_month.clone()
        };
        let rep_day = evaluate_stats(
            Some(&arch),
            &[],
            &HashMap::new(),
            "172.16.24.195",
            &[],
            &q_day,
            now_unix,
        );
        assert!((rep_day.total_kb() - rep_month.total_kb()).abs() < 1.0);
        assert!((rep_day.buckets[27].total_kb() - 360.0 * 1024.0).abs() < 1.0);
        assert!((rep_day.buckets[28].total_kb() - 240.0 * 1024.0).abs() < 1.0);

        // 3. 按时统计（2026-11-28 全部 IP）：24 小时之和严格等于 11-28 当日总量 360 MB
        let q_hour = TrafficStatsQuery {
            granularity: StatsGranularity::Hour,
            ..q_month.clone()
        };
        let rep_hour = evaluate_stats(
            Some(&arch),
            &[],
            &HashMap::new(),
            "172.16.24.195",
            &[],
            &q_hour,
            now_unix,
        );
        assert!((rep_hour.total_kb() - 360.0 * 1024.0).abs() < 1.0);
        assert!((rep_hour.buckets[10].total_kb() - 120.0 * 1024.0).abs() < 1.0);
        assert!((rep_hour.buckets[22].total_kb() - 120.0 * 1024.0).abs() < 1.0);
        assert!((rep_hour.buckets[23].total_kb() - 120.0 * 1024.0).abs() < 1.0);

        // 4. 按 IP 筛选（仅看服务器 `172.18.116.13`）：11-28 仅剩 22:00 与 23:00 共 240 MB，但排行仍保留两台终端供切换
        let q_srv = TrafficStatsQuery {
            ip_filter: "172.18.116.13".into(),
            ..q_hour
        };
        let rep_srv = evaluate_stats(
            Some(&arch),
            &[],
            &HashMap::new(),
            "172.16.24.195",
            &[],
            &q_srv,
            now_unix,
        );
        assert!((rep_srv.total_kb() - 240.0 * 1024.0).abs() < 1.0);
        assert_eq!(rep_srv.buckets[10].total_kb(), 0.0);
        assert_eq!(rep_srv.matched_ip_count, 1);
        assert_eq!(rep_srv.ip_ranking.len(), 2);
    }

    #[test]
    fn disk_persistence_never_leaks_plaintext_and_compacts_pruned_ips() {
        let dir = tempfile::tempdir().unwrap();
        let acct_key =
            crate::credentials::salted_student_fingerprint("gxnu-self-service-fp-v2", "2024010615")
                .unwrap();
        let mut arch = AccountTrafficArchive::new(&acct_key);

        // 1 条两年前的过期会话（IP `10.0.0.1`）+ 1 条近期会话（IP `172.18.116.13`）
        let now = Local::now().timestamp();
        let two_years_ago = now - 730 * 86_400;
        arch.merge_month_sessions(
            2024,
            1,
            true,
            &[RecentSession {
                login_unix_ms: two_years_ago * 1000,
                logout_unix_ms: Some((two_years_ago + 600) * 1000),
                ip: "10.0.0.1".into(),
                duration_secs: 600,
                campus_flow_mb: 5.0,
                actual_down_mb: 0.0,
                actual_up_mb: 0.0,
            }],
            ArchivedMonthState {
                sealed: true,
                synced_at_unix: now,
                ..Default::default()
            },
            now,
        );
        arch.merge_month_sessions(
            Local::now().year(),
            Local::now().month(),
            true,
            &[RecentSession {
                login_unix_ms: (now - 3600) * 1000,
                logout_unix_ms: Some((now - 1800) * 1000),
                ip: "172.18.116.13".into(),
                duration_secs: 1800,
                campus_flow_mb: 0.0,
                actual_down_mb: 256.0,
                actual_up_mb: 64.0,
            }],
            ArchivedMonthState {
                sealed: false,
                synced_at_unix: now,
                ..Default::default()
            },
            now,
        );

        assert!(upsert_account_archive(dir.path(), arch));
        let raw_json = fs::read_to_string(dir.path().join(HISTORY_ARCHIVE_FILE)).unwrap();
        assert!(!raw_json.contains("2024010615"));
        assert!(
            !raw_json.contains("10.0.0.1"),
            "超期会话及无引用 IP 应被同步回收"
        );

        let reloaded = load_account_archive(dir.path(), &acct_key).unwrap();
        assert_eq!(reloaded.sessions.len(), 1);
        assert_eq!(reloaded.ips, vec!["172.18.116.13".to_string()]);
    }

    #[test]
    fn ip_filter_supports_local_tag_vps_remarks_and_local_nic_fallback() {
        let mut remarks = HashMap::new();
        remarks.insert("172.18.116.13".to_string(), "4090服务器".to_string());
        assert!(matches_ip_filter(
            "172.18.116.13",
            "4090",
            "172.16.24.195",
            &remarks
        ));
        assert!(matches_ip_filter(
            "172.16.24.195",
            "本机",
            "172.16.24.195",
            &remarks
        ));
        assert!(!matches_ip_filter(
            "172.18.121.35",
            "4090",
            "172.16.24.195",
            &remarks
        ));

        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let now_dt = NaiveDateTime::new(today, NaiveTime::from_hms_opt(14, 0, 0).unwrap());
        let now_unix = Local
            .from_local_datetime(&now_dt)
            .earliest()
            .unwrap()
            .timestamp();
        let nic_days = vec![
            LocalNicDay {
                date: "2026-11-30".into(),
                rx_bytes: 200 * 1024 * 1024,
                tx_bytes: 50 * 1024 * 1024,
                hourly: None,
            },
            LocalNicDay {
                date: "2026-12-01".into(),
                rx_bytes: 100 * 1024 * 1024,
                tx_bytes: 20 * 1024 * 1024,
                hourly: None,
            },
        ];
        let q = TrafficStatsQuery {
            granularity: StatsGranularity::Day,
            month_span: 6,
            day_window: DayWindow::Last30Days,
            hour_window: HourWindow::Last24Hours,
            ip_filter: String::new(),
        };
        let rep = evaluate_stats(
            None,
            &[],
            &remarks,
            "172.16.24.195",
            &nic_days,
            &q,
            now_unix,
        );
        assert_eq!(rep.source, StatsDataSource::LocalNicFallback);
        assert!((rep.total_kb() - 370.0 * 1024.0).abs() < 1.0);
        assert_eq!(rep.ip_ranking.len(), 1);
        assert_eq!(rep.ip_ranking[0].ip, "172.16.24.195");
    }

    #[test]
    fn local_hourly_nic_shapes_long_sessions_fills_live_hours_and_never_double_counts() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
        let day_start = local_midnight_unix(day).unwrap();
        let now_unix = day_start + 15 * 3600 + 1800; // 15:30

        let mut arch = AccountTrafficArchive::new("fp-local-fusion");
        // 1. 本机 00:00..08:00 单笔 8 小时合并账单（800 MB 下行）+ 服务器 00:00..04:00 账单（400 MB 下行）
        arch.merge_month_sessions(
            2026,
            12,
            true,
            &[
                RecentSession {
                    login_unix_ms: day_start * 1000,
                    logout_unix_ms: Some((day_start + 8 * 3600) * 1000),
                    ip: "172.16.24.195".into(),
                    duration_secs: 8 * 3600,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 800.0,
                    actual_up_mb: 0.0,
                },
                RecentSession {
                    login_unix_ms: day_start * 1000,
                    logout_unix_ms: Some((day_start + 4 * 3600) * 1000),
                    ip: "172.18.116.13".into(),
                    duration_secs: 4 * 3600,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 400.0,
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

        let q_local_hour = TrafficStatsQuery {
            granularity: StatsGranularity::Hour,
            month_span: 6,
            day_window: DayWindow::CalendarMonth {
                year: 2026,
                month: 12,
            },
            hour_window: HourWindow::CalendarDay(day),
            ip_filter: "172.16.24.195".into(),
        };

        // A. 无本机分时网卡采样时：00..07 按小时平分为 100 MB/h，且标记 is_averaged = true
        let rep_flat = evaluate_stats(
            Some(&arch),
            &[],
            &HashMap::new(),
            "172.16.24.195",
            &[],
            &q_local_hour,
            now_unix,
        );
        assert!((rep_flat.buckets[1].down_kb - 100.0 * 1024.0).abs() < 1.0);
        assert!(rep_flat.buckets[1].is_averaged);
        assert_eq!(rep_flat.buckets[14].down_kb, 0.0);

        // B. 有本机分时网卡采样（01:00 下载 600MB、02:00 下载 200MB，外加未出账的 14:00 实时下载 300MB）：
        //    00..07 按真实网卡比例分配（1时=600MB、2时=200MB，is_averaged=false），14时实时显现 300MB（has_live_local=true）
        let mut h = [[0u64; 2]; 24];
        h[1] = [600 * 1024 * 1024, 0];
        h[2] = [200 * 1024 * 1024, 0];
        h[14] = [300 * 1024 * 1024, 0];
        let nic = vec![LocalNicDay {
            date: "2026-12-09".into(),
            rx_bytes: 1100 * 1024 * 1024,
            tx_bytes: 0,
            hourly: Some(h),
        }];
        let rep_shaped = evaluate_stats(
            Some(&arch),
            &[],
            &HashMap::new(),
            "172.16.24.195",
            &nic,
            &q_local_hour,
            now_unix,
        );
        assert!((rep_shaped.buckets[1].down_kb - 600.0 * 1024.0).abs() < 1.0);
        assert!((rep_shaped.buckets[2].down_kb - 200.0 * 1024.0).abs() < 1.0);
        assert_eq!(rep_shaped.buckets[0].down_kb, 0.0);
        assert!(!rep_shaped.buckets[1].is_averaged);
        assert!((rep_shaped.buckets[14].down_kb - 300.0 * 1024.0).abs() < 1.0);
        assert!(rep_shaped.buckets[14].has_live_local);
        assert!((rep_shaped.total_kb() - 1100.0 * 1024.0).abs() < 1.0);

        // C. 远程服务器（172.18.116.13）不受本机网卡干扰，仍标记 is_averaged = true
        let q_srv = TrafficStatsQuery {
            ip_filter: "172.18.116.13".into(),
            ..q_local_hour.clone()
        };
        let rep_srv = evaluate_stats(
            Some(&arch),
            &[],
            &HashMap::new(),
            "172.16.24.195",
            &nic,
            &q_srv,
            now_unix,
        );
        assert!(rep_srv.buckets[0].is_averaged);
        assert!((rep_srv.buckets[0].down_kb - 100.0 * 1024.0).abs() < 1.0);

        // D. 当 08:00..16:00 门户账单随后结算（300 MB）后，14:00 转为正式账单且绝不与实时网卡双倍累加
        arch.merge_month_sessions(
            2026,
            12,
            false,
            &[RecentSession {
                login_unix_ms: (day_start + 8 * 3600) * 1000,
                logout_unix_ms: Some((day_start + 16 * 3600) * 1000),
                ip: "172.16.24.195".into(),
                duration_secs: 8 * 3600,
                campus_flow_mb: 0.0,
                actual_down_mb: 300.0,
                actual_up_mb: 0.0,
            }],
            ArchivedMonthState {
                sealed: false,
                synced_at_unix: day_start + 16 * 3600 + 60,
                ..Default::default()
            },
            day_start + 16 * 3600 + 60,
        );
        let rep_after_settle = evaluate_stats(
            Some(&arch),
            &[],
            &HashMap::new(),
            "172.16.24.195",
            &nic,
            &q_local_hour,
            day_start + 16 * 3600 + 60,
        );
        assert!((rep_after_settle.total_kb() - 1100.0 * 1024.0).abs() < 1.0);
        assert!((rep_after_settle.buckets[14].down_kb - 300.0 * 1024.0).abs() < 1.0);
        assert!(!rep_after_settle.buckets[14].has_live_local);
    }

    #[test]
    fn unsplit_multi_hour_sessions_merge_into_period_spans_snap_bras_tail_and_keep_distinct_blocks()
    {
        let day = NaiveDate::from_ymd_opt(2026, 12, 9).unwrap();
        let day_start = local_midnight_unix(day).unwrap();
        let now_unix = day_start + 18 * 3600 + 1800; // 18:30

        let mut arch = AccountTrafficArchive::new("fp-period-merge");
        arch.merge_month_sessions(
            2026,
            12,
            true,
            &[
                // 凌晨跨日切账的 1 分钟短片（00:00:00 -> 00:01:00，6 MB）
                RecentSession {
                    login_unix_ms: day_start * 1000,
                    logout_unix_ms: Some((day_start + 60) * 1000),
                    ip: "172.16.24.195".into(),
                    duration_secs: 60,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 5.0,
                    actual_up_mb: 1.0,
                },
                // 第一段 8 小时未分时 BRAS 切片（00:01:00 -> 08:01:01，尾端超出 08:00 仅 61 秒，2100 MB）
                RecentSession {
                    login_unix_ms: (day_start + 60) * 1000,
                    logout_unix_ms: Some((day_start + 8 * 3600 + 61) * 1000),
                    ip: "172.16.24.195".into(),
                    duration_secs: 8 * 3600 + 1,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 1800.0,
                    actual_up_mb: 300.0,
                },
                // 紧接其后的第二段 8 小时未分时 BRAS 切片（08:01:01 -> 16:01:01，900 MB）
                RecentSession {
                    login_unix_ms: (day_start + 8 * 3600 + 61) * 1000,
                    logout_unix_ms: Some((day_start + 16 * 3600 + 61) * 1000),
                    ip: "172.16.24.195".into(),
                    duration_secs: 8 * 3600,
                    campus_flow_mb: 0.0,
                    actual_down_mb: 800.0,
                    actual_up_mb: 100.0,
                },
            ],
            ArchivedMonthState {
                sealed: false,
                synced_at_unix: now_unix,
                ..Default::default()
            },
            now_unix,
        );

        // 18:00 另有本机未出账实时流量 300 MB（仅 18 时有网卡记录，不覆盖早间已结算会话）
        let mut h = [[0u64; 2]; 24];
        h[18] = [250 * 1024 * 1024, 50 * 1024 * 1024];
        let nic = vec![LocalNicDay {
            date: "2026-12-09".into(),
            rx_bytes: 250 * 1024 * 1024,
            tx_bytes: 50 * 1024 * 1024,
            hourly: Some(h),
        }];

        let q = TrafficStatsQuery {
            granularity: StatsGranularity::Hour,
            month_span: 6,
            day_window: DayWindow::CalendarMonth {
                year: 2026,
                month: 12,
            },
            hour_window: HourWindow::CalendarDay(day),
            ip_filter: String::new(),
        };
        let rep = evaluate_stats(
            Some(&arch),
            &[],
            &HashMap::new(),
            "172.16.24.195",
            &nic,
            &q,
            now_unix,
        );

        // 1. 第一块：0..=7 合并为一个时段块（含 00:00–00:01 短片共 2106 MB，会话数去重为 2）
        let span0 = &rep.hour_spans[0];
        assert_eq!((span0.start_hour, span0.end_hour), (0, 7));
        assert!(span0.is_merged_period);
        assert_eq!(span0.short_period, "00:00–08:01");
        assert_eq!(span0.period_label, "2026-12-09 00:00–08:01");
        assert_eq!(span0.session_count, 2);
        assert!((span0.total_kb() - 2106.0 * 1024.0).abs() < 1.0);

        // 2. 第二块：8..=15 独立合并为第二个时段块（不与 0..=7 糊成一整块，且 16 时无 61 秒碎柱泄漏）
        let span1 = &rep.hour_spans[1];
        assert_eq!((span1.start_hour, span1.end_hour), (8, 15));
        assert!(span1.is_merged_period);
        assert_eq!(span1.short_period, "08:01–16:01");
        assert_eq!(span1.session_count, 1);
        assert!((span1.total_kb() - 900.0 * 1024.0).abs() < 1.0);
        assert_eq!(rep.buckets[16].total_kb(), 0.0);

        // 3. 18 时实时网卡流量保持独立 1 小时单柱
        let span18 = rep
            .hour_spans
            .iter()
            .find(|s| s.start_hour == 18 && s.end_hour == 18)
            .expect("18 时应保持 1 小时独立柱");
        assert!(!span18.is_merged_period);
        assert!(span18.has_live_local);
        assert!((span18.total_kb() - 300.0 * 1024.0).abs() < 1.0);

        // 4. 所有时段块之和严格守恒等于当日总流量
        let spans_sum_kb: f64 = rep.hour_spans.iter().map(HourSpanBlock::total_kb).sum();
        assert!((spans_sum_kb - rep.total_kb()).abs() < 1.0);
        assert!((rep.total_kb() - 3306.0 * 1024.0).abs() < 1.0);
    }
}
