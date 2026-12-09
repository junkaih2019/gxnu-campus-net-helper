//! GXNU 校园网自助服务（`http://172.16.4.2/Self/`）轻量只读客户端与低频缓存调度器。
//!
//! 设计原则：
//! 1. **零重型依赖**：用严格的轻量 HTML 属性解析替代 `scraper`，保持单文件轻量与快速编译。
//! 2. **只读白名单**：仅反序列化流量、并发上限、在线终端与近期上网记录，绝不落盘密码、`sessionId`、MAC 或 Cookie。
//! 3. **低频防风控**：按学号共享 5 分钟缓存、15 秒手动节流、触发验证码自动进入 30 分钟静默冷却，绝不跟随 10s 巡检轮询。
//! 4. **离线可达**：经实测 `172.16.4.2/Self/` 在未认证校园网状态下仍放行，可在登录被拒时离线定位「流量用尽」或「占线设备」。

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, NaiveDateTime, TimeZone};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use ureq::{Agent, Response};
use url::Url;

use crate::credentials::StoredCredential;
use crate::http;
use crate::logging;
use crate::models::{
    IpMonthlyUsage, OnlineDevice, RecentSession, SelfServiceData, SelfServiceState,
    SelfServiceStatus, SelfServiceTraffic,
};

const ORIGIN: &str = "http://172.16.4.2";
const ENTRY: &str = "http://172.16.4.2/Self/";
const LOGIN: &str = "http://172.16.4.2/Self/login/?302=LI";
const VERIFY: &str = "http://172.16.4.2/Self/login/verify";
const DASHBOARD: &str = "http://172.16.4.2/Self/dashboard";
const SESSION_IMAGE: &str = "http://172.16.4.2/Self/login/randomCode";
const ONLINE_LOG_PAGE: &str = "http://172.16.4.2/Self/bill/userOnlineLog";
const ONLINE_LOG_API: &str = "http://172.16.4.2/Self/bill/getUserOnlineLog";
const PAGE_BODY_LIMIT: usize = 512 * 1024;

pub const CACHE_TTL_SECS: i64 = 5 * 60;
pub const MANUAL_THROTTLE_SECS: i64 = 15;
pub const CAPTCHA_COOLDOWN_SECS: i64 = 30 * 60;
const MANUAL_CAPTCHA_MIN_WAIT_SECS: i64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortalError {
    CaptchaRequired,
    UnsupportedPassword,
    AuthFailed(String),
    Unreachable(String),
    ParseError(PageError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageError {
    Invalid(String),
    TooLarge(String),
}

impl PortalError {
    fn invalid_page(message: impl Into<String>) -> Self {
        Self::ParseError(PageError::Invalid(message.into()))
    }

    pub fn status(&self) -> SelfServiceStatus {
        match self {
            Self::CaptchaRequired => SelfServiceStatus::CaptchaCooldown,
            Self::UnsupportedPassword => SelfServiceStatus::UnsupportedPassword,
            Self::AuthFailed(_) => SelfServiceStatus::AuthFailed,
            Self::Unreachable(_) | Self::ParseError(_) => SelfServiceStatus::Unreachable,
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::CaptchaRequired => "门户要求验证码，已暂停自动同步".to_string(),
            Self::UnsupportedPassword => "密码含非单字节字符，暂不支持自助服务同步".to_string(),
            Self::AuthFailed(msg)
            | Self::Unreachable(msg)
            | Self::ParseError(PageError::Invalid(msg) | PageError::TooLarge(msg)) => msg.clone(),
        }
    }
}

impl std::fmt::Display for PortalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary())
    }
}

/// 仅执行轻量只读登录握手校验（不拉取设备与账单明细，也不留存会话），
/// 用于用户保存新账号密码时的零断网当场验密。
pub fn verify_credentials_only(credential: &StoredCredential) -> Result<(), PortalError> {
    let agent = http::no_redirect_agent(5);
    login_handshake_only(&agent, credential)
}

/// 使用独立直连内存会话执行一次只读自助服务查询（完成后自动释放 Cookie 与连接）。
pub fn fetch_snapshot(credential: &StoredCredential) -> Result<SelfServiceData, PortalError> {
    fetch_snapshot_with_cache(credential, None).map(|(data, _, _)| data)
}

struct HistoryMonthPatch {
    year: i32,
    month: u32,
    replace_month_range: bool,
    sessions: Vec<RecentSession>,
    month_state: crate::traffic_history::ArchivedMonthState,
}

fn fetch_snapshot_with_cache(
    credential: &StoredCredential,
    prior_cache: Option<&AccountBillMonthCache>,
) -> Result<
    (
        SelfServiceData,
        Option<AccountBillMonthCache>,
        Option<HistoryMonthPatch>,
    ),
    PortalError,
> {
    let agent = http::no_redirect_agent(8);
    let dashboard_html = login(&agent, credential)?;
    let (mut traffic_info, max_online) = parse_dashboard_account(&dashboard_html)?;
    let online_devices = fetch_online_devices(&agent)?;
    let now = Local::now();
    let fetched_at_unix = now.timestamp();
    let account_key = account_fingerprint(&credential.username);

    // 优先按增量游标拉取本月上网明细（同月已有本地归档时仅读第 1 页最新记录并自动与历史归档合并）；
    // 若失败绝不用首页 6 条内网流量记录污染月度统计，而是标记 `ip_usage_ready = false` 以保留上一次有效缓存。
    let (recent_sessions, ip_usage, ip_usage_ready, updated_cache, history_patch) =
        match fetch_month_online_log_incremental_ex(
            &agent,
            ONLINE_LOG_PAGE,
            ONLINE_LOG_API,
            DASHBOARD,
            now,
            &account_key,
            &online_devices,
            prior_cache,
        ) {
            Ok((
                (sessions, usage, summary_down, summary_up, summary_count, mut cache_entry),
                patch,
            )) => {
                if let Some(d) = summary_down {
                    if d > traffic_info.month_down_mb {
                        traffic_info.month_down_mb = d;
                    }
                }
                if let Some(u) = summary_up {
                    if u > traffic_info.month_up_mb {
                        traffic_info.month_up_mb = u;
                    }
                }
                traffic_info.month_session_count = summary_count;
                cache_entry.cached_traffic = traffic_info.clone();
                cache_entry.max_online_devices = max_online;
                cache_entry.updated_at_unix = fetched_at_unix;
                (sessions, usage, true, Some(cache_entry), Some(patch))
            }
            Err(err @ PortalError::ParseError(PageError::TooLarge(_))) => return Err(err),
            Err(err) => {
                logging::warn(&format!(
                    "[SELF_SERVICE] 读取月度上网明细未成功，暂保留上次服务器历史流量缓存：{}",
                    err.summary()
                ));
                let fallback =
                    optional_page(fetch_dashboard_history_fallback(&agent))?.unwrap_or_default();
                (fallback, Vec::new(), false, None, None)
            }
        };

    Ok((
        SelfServiceData {
            account_key,
            traffic: traffic_info,
            max_online_devices: max_online,
            online_devices,
            recent_sessions,
            ip_usage,
            ip_usage_ready,
            fetched_at_unix,
            cached_at_unix: None,
        },
        updated_cache,
        history_patch,
    ))
}

fn login(agent: &Agent, credential: &StoredCredential) -> Result<String, PortalError> {
    login_handshake_only(agent, credential)?;
    get_page(agent, DASHBOARD, "读取账户首页")
}

fn login_handshake_only(agent: &Agent, credential: &StoredCredential) -> Result<(), PortalError> {
    login_handshake_with_urls(
        agent,
        credential,
        ORIGIN,
        ENTRY,
        LOGIN,
        VERIFY,
        DASHBOARD,
        SESSION_IMAGE,
    )
}

#[allow(clippy::too_many_arguments)]
fn login_handshake_with_urls(
    agent: &Agent,
    credential: &StoredCredential,
    origin: &str,
    entry_url: &str,
    login_url: &str,
    verify_url: &str,
    dash_url: &str,
    session_image_url: &str,
) -> Result<(), PortalError> {
    let response = checked_response("打开自助服务", agent.get(entry_url).call())?;
    require_entry_redirect(response, dash_url, "打开自助服务")?;
    let response = checked_response("打开账户首页", agent.get(dash_url).call())?;
    require_entry_redirect(response, login_url, "打开账户首页")?;

    let page = get_page(agent, login_url, "打开登录表单")?;
    let checkcode = parse_login_page_for(&page, login_url, verify_url)?;

    // 登录页加载时会请求该资源以绑定服务端会话，验证码字段保持为空。
    let image = checked_response(
        "加载登录表单资源",
        agent
            .get(session_image_url)
            .set("Referer", login_url)
            .call(),
    )?;
    if image.status() != 200 {
        return Err(PortalError::Unreachable(format!(
            "自助服务验证码会话初始化失败（HTTP {}）",
            image.status()
        )));
    }
    http::drain_small_body(image);

    // 兼容用户误在学号栏附带 `@ctc` / `@unicom` 等运营商后缀的情况：自助服务仅识别纯学号
    let clean_account = credential
        .username
        .split('@')
        .next()
        .unwrap_or(&credential.username)
        .trim();

    // 门户旧版 MD5 脚本将 UTF-16 码元按低 8 位装入消息块。
    let password_bytes = credential
        .password
        .encode_utf16()
        .map(u8::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| PortalError::UnsupportedPassword)?;
    let digest = format!("{:x}", md5::compute(password_bytes));

    let response = checked_response(
        "提交登录",
        agent
            .post(verify_url)
            .set("Origin", origin)
            .set("Referer", login_url)
            .send_form(&[
                ("foo", ""),
                ("bar", ""),
                ("checkcode", &checkcode),
                ("account", clean_account),
                ("password", &digest),
                ("code", ""),
            ]),
    )?;
    if matches!(response.status(), 200) {
        let body = read_page_body(response, "提交登录")?;
        return Err(classify_verify_failure_page(&body));
    }
    verify_login_redirect_for(agent, response, dash_url)
}

/// 轻量严格解析登录表单：校验 `action`、确认 `#randomDiv` 隐藏、提取隐藏 `checkcode` 与 `var md5 = true;`。
fn parse_login_page(page: &str) -> Result<String, PortalError> {
    parse_login_page_for(page, LOGIN, VERIFY)
}

fn parse_login_page_for(
    page: &str,
    login_url: &str,
    verify_url: &str,
) -> Result<String, PortalError> {
    let mut form_ok = false;
    let mut random_div_hidden = false;
    let mut checkcode: Option<String> = None;

    for tag in iter_html_tags(page) {
        let name = tag.name;
        if name.eq_ignore_ascii_case("form") {
            let method = tag.attr("method").unwrap_or_default();
            let action = tag.attr("action").unwrap_or_default();
            if method.eq_ignore_ascii_case("post")
                && !action.is_empty()
                && matches_destination(login_url, action, verify_url)
            {
                form_ok = true;
            }
        } else if tag
            .attr("id")
            .is_some_and(|id| id.eq_ignore_ascii_case("randomDiv"))
        {
            if tag
                .attr("class")
                .is_some_and(|cls| cls.split_ascii_whitespace().any(|tok| tok == "hide"))
            {
                random_div_hidden = true;
            }
        } else if name.eq_ignore_ascii_case("input") {
            let typ = tag.attr("type").unwrap_or_default();
            let input_name = tag.attr("name").unwrap_or_default();
            if typ.eq_ignore_ascii_case("hidden") && input_name == "checkcode" {
                if let Some(val) = tag.attr("value").filter(|v| !v.is_empty()) {
                    checkcode = Some(val.to_string());
                }
            }
        }
    }

    if !form_ok {
        return Err(PortalError::invalid_page("自助服务登录表单地址与预期不符"));
    }
    if !random_div_hidden {
        return Err(PortalError::CaptchaRequired);
    }
    let checkcode = checkcode.ok_or_else(|| PortalError::invalid_page("登录表单缺少 checkcode"))?;
    if !page.contains("var md5 = true;") {
        return Err(PortalError::invalid_page("登录页密码处理方式已变化"));
    }
    Ok(checkcode)
}

#[derive(Deserialize)]
struct RawDashboardUserGroup {
    #[serde(rename = "ipMaxCount", default)]
    ip_max_count: Option<u32>,
    #[serde(rename = "userGroupName", default)]
    name: Option<String>,
    #[serde(rename = "userGroupDescription", default)]
    description: Option<String>,
}

#[derive(Deserialize)]
struct RawDashboardAccount {
    #[serde(rename = "useFlow")]
    use_flow: f64,
    #[serde(rename = "leftFlow")]
    left_flow: f64,
    #[serde(rename = "internetDownFlow", default)]
    internet_down_flow: f64,
    #[serde(rename = "internetUpFlow", default)]
    internet_up_flow: f64,
    #[serde(rename = "userGroup", default)]
    user_group: Option<RawDashboardUserGroup>,
}

fn parse_dashboard_account(page: &str) -> Result<(SelfServiceTraffic, Option<u32>), PortalError> {
    for (index, delimiter) in page.match_indices("})(") {
        let json = &page[index + delimiter.len()..];
        let mut values =
            serde_json::Deserializer::from_str(json).into_iter::<RawDashboardAccount>();
        if let Some(Ok(acc)) = values.next() {
            let (max_online, group_name, plan_desc) = match acc.user_group {
                Some(group) => (
                    group.ip_max_count.filter(|&n| n > 0),
                    normalize_user_group_name(group.name.as_deref()),
                    group.description.unwrap_or_default().trim().to_string(),
                ),
                None => (None, String::new(), String::new()),
            };
            let traffic_info = SelfServiceTraffic {
                campus_used_mb: sanitize_flow(acc.use_flow),
                campus_remaining_mb: sanitize_flow(acc.left_flow),
                month_down_mb: sanitize_flow(acc.internet_down_flow),
                month_up_mb: sanitize_flow(acc.internet_up_flow),
                user_group_name: group_name,
                plan_description: plan_desc,
                month_session_count: None,
            };
            return Ok((traffic_info, max_online));
        }
    }
    Err(PortalError::invalid_page(
        "门户首页缺少已用流量或可用流量字段",
    ))
}

#[derive(Deserialize)]
struct RawOnlineSession {
    ip: IpAddr,
    #[serde(rename = "loginTime")]
    login_time: String,
    #[serde(rename = "terminalType", default)]
    terminal_type: Option<String>,
    #[serde(rename = "useTime", default, deserialize_with = "de_opt_u64")]
    use_time: Option<u64>,
    #[serde(rename = "downFlow", default, deserialize_with = "de_opt_u64")]
    down_flow: Option<u64>,
    #[serde(rename = "upFlow", default, deserialize_with = "de_opt_u64")]
    up_flow: Option<u64>,
    #[serde(rename = "sessionId", default)]
    session_id: Option<String>,
    #[serde(default)]
    mac: Option<String>,
}

#[derive(Deserialize)]
struct RawToOfflineReply {
    #[serde(default)]
    success: bool,
}

fn fetch_online_devices(agent: &Agent) -> Result<Vec<OnlineDevice>, PortalError> {
    let raw: Vec<RawOnlineSession> = dashboard_json(agent, "getOnlineList", "读取在线设备")?;
    Ok(dedup_online_sessions(raw))
}

/// 将门户返回的在线会话按相同 IP 合并去重（解决师大双 BRAS 同一秒产生镜像会话导致同 IP 重复显示及 `4/3` 虚高问题）。
fn dedup_online_sessions(raw: Vec<RawOnlineSession>) -> Vec<OnlineDevice> {
    let mut devices: Vec<OnlineDevice> = Vec::with_capacity(raw.len());
    for item in raw {
        let ip_str = item.ip.to_string();
        let login_unix = parse_local_datetime(&item.login_time);
        let term = normalize_terminal_type(item.terminal_type.as_deref());
        let flow_kb = item
            .down_flow
            .unwrap_or(0)
            .saturating_add(item.up_flow.unwrap_or(0));

        if let Some(existing) = devices.iter_mut().find(|d| d.ip == ip_str) {
            if let Some(u) = item.use_time {
                existing.use_time_secs = Some(existing.use_time_secs.unwrap_or(0).max(u));
            }
            if let Some(ts) = login_unix {
                if existing.login_unix.is_none_or(|old| ts < old) {
                    existing.login_unix = Some(ts);
                    existing.login_time = item.login_time;
                }
            }
            if (existing.terminal_type.is_empty() || existing.terminal_type == "终端")
                && !term.is_empty()
            {
                existing.terminal_type = term;
            }
            // 镜像会话汇报同一份流量，取 max 避免翻倍
            existing.campus_flow_kb = existing.campus_flow_kb.max(flow_kb);
        } else {
            devices.push(OnlineDevice {
                ip: ip_str,
                login_time: item.login_time,
                login_unix,
                terminal_type: term,
                use_time_secs: item.use_time,
                campus_flow_kb: flow_kb,
            });
        }
    }
    devices
}

/// 轻量核对指定校园网 IP 当前是否在该学号的自助服务在线设备列表中（用于实验室共享 VPS 注销前防误踢他人）。
pub fn is_ip_online_under_account(
    credential: &StoredCredential,
    target_ip: &str,
) -> Result<bool, PortalError> {
    let clean_ip = target_ip.trim();
    if clean_ip.is_empty() {
        return Ok(false);
    }
    let agent = http::no_redirect_agent(6);
    login_handshake_only(&agent, credential)?;
    let devices = fetch_online_devices(&agent)?;
    Ok(devices.iter().any(|d| d.ip == clean_ip))
}

/// 在内存中登录自助服务并将指定 IP 关联的全部活跃 `sessionId`（含双 BRAS 镜像会话）强制注销下线。
/// 绝不落盘任何 `sessionId` 或 `mac`。
pub fn kick_ip_sessions(
    credential: &StoredCredential,
    target_ip: &str,
) -> Result<usize, PortalError> {
    kick_ip_sessions_with_base(ORIGIN, credential, target_ip)
}

fn kick_ip_sessions_with_base(
    origin: &str,
    credential: &StoredCredential,
    target_ip: &str,
) -> Result<usize, PortalError> {
    let agent = http::no_redirect_agent(8);
    let entry_url = format!("{origin}/Self/");
    let login_url = format!("{origin}/Self/login/?302=LI");
    let verify_url = format!("{origin}/Self/login/verify");
    let dash_url = format!("{origin}/Self/dashboard");
    let img_url = format!("{origin}/Self/login/randomCode");

    login_handshake_with_urls(
        &agent,
        credential,
        origin,
        &entry_url,
        &login_url,
        &verify_url,
        &dash_url,
        &img_url,
    )?;

    let clean_ip = target_ip.trim();
    let mut total_kicked = 0usize;
    let mut last_err: Option<String> = None;
    let mut missing_session_id = false;

    // 师大联通/电信等运营商出口存在「校园网 BRAS + 运营商 BRAS」双层会话：
    // 单轮零间隔并发下发 CoA 可能只踢掉其中一层会话，因此最多分 3 轮执行并复查 `getOnlineList` 直至目标 IP 彻底消失。
    for round in 0..3usize {
        let list_body = match get_page(
            &agent,
            &format!("{dash_url}/getOnlineList"),
            "读取待注销设备列表",
        ) {
            Ok(body) => body,
            // 已经成功下发过断开指令时，复查失败不应抹掉「已踢下线」的事实
            Err(_) if total_kicked > 0 => break,
            Err(err) => return Err(err),
        };
        let raw: Vec<RawOnlineSession> = match serde_json::from_str(&list_body) {
            Ok(rows) => rows,
            Err(_) if total_kicked > 0 => break,
            Err(_) => {
                return Err(PortalError::invalid_page(
                    "读取待注销设备列表时收到无法识别的数据",
                ))
            }
        };

        let matched: Vec<RawOnlineSession> = raw
            .into_iter()
            .filter(|s| s.ip.to_string() == clean_ip)
            .collect();
        if matched.is_empty() {
            return Ok(total_kicked);
        }

        let mut round_kicked = 0usize;
        for (idx, s) in matched.into_iter().enumerate() {
            let sid = s.session_id.unwrap_or_default();
            if sid.trim().is_empty() {
                missing_session_id = true;
                continue;
            }
            if idx > 0 {
                // 同 IP 多会话之间留出短暂间隔，防止双 BRAS CoA 下线报文在同毫秒冲突被吞
                std::thread::sleep(Duration::from_millis(150));
            }
            let clean_mac = s.mac.unwrap_or_default().replace(['-', ':'], "");
            let url = Url::parse_with_params(
                &format!("{dash_url}/tooffline"),
                &[
                    ("sessionid", sid.as_str()),
                    ("ip", clean_ip),
                    ("mac", clean_mac.as_str()),
                ],
            )
            .map_err(|e| PortalError::invalid_page(format!("构造注销地址失败：{e}")))?;

            let resp = checked_response(
                "提交设备注销请求",
                agent
                    .get(url.as_str())
                    .set("Referer", &dash_url)
                    .set("X-Requested-With", "XMLHttpRequest")
                    .call(),
            )?;
            if resp.status() != 200 {
                last_err = Some(format!("服务端返回 HTTP {}", resp.status()));
                continue;
            }
            let body = optional_page(read_page_body(resp, "提交设备注销请求"))?.unwrap_or_default();
            match serde_json::from_str::<RawToOfflineReply>(&body) {
                Ok(rep) if rep.success => {
                    round_kicked += 1;
                    total_kicked += 1;
                }
                _ => {
                    last_err = Some("自助服务返回注销失败".into());
                }
            }
        }

        if round_kicked == 0 && round > 0 {
            break;
        }
        // 等待 CoA 下线落账后在下一轮复查 `getOnlineList` 确认会话是否已彻底清空
        std::thread::sleep(Duration::from_millis(320));
    }

    // 3 轮后做最终确认：只有目标 IP 已不在在线列表中才判定注销真正成功
    let final_body = match get_page(
        &agent,
        &format!("{dash_url}/getOnlineList"),
        "复核设备下线状态",
    ) {
        Ok(body) => body,
        Err(_) if total_kicked > 0 => return Ok(total_kicked),
        Err(err) => return Err(err),
    };
    let still_present = serde_json::from_str::<Vec<RawOnlineSession>>(&final_body)
        .map(|rows| rows.iter().any(|s| s.ip.to_string() == clean_ip))
        .unwrap_or(false);

    if !still_present && total_kicked > 0 {
        Ok(total_kicked)
    } else if !still_present {
        Ok(0)
    } else if total_kicked == 0 && missing_session_id && last_err.is_none() {
        Err(PortalError::Unreachable(
            "自助服务未返回该设备的会话编号，暂时无法远程注销".into(),
        ))
    } else {
        Err(PortalError::Unreachable(last_err.unwrap_or_else(|| {
            "自助服务下发了断开指令但双层会话尚未完全释放，请再点一次重试".into()
        })))
    }
}

#[derive(Deserialize)]
struct RawOnlineLogSummary {
    #[serde(rename = "INTERNETDOWNFLOW", default, deserialize_with = "de_opt_f64")]
    internet_down_flow: Option<f64>,
    #[serde(rename = "INTERNETUPFLOW", default, deserialize_with = "de_opt_f64")]
    internet_up_flow: Option<f64>,
    #[serde(rename = "COU", default, deserialize_with = "de_opt_u64")]
    count: Option<u64>,
}

#[derive(Deserialize)]
struct RawOnlineLogResponse {
    #[serde(default)]
    rows: Vec<Value>,
    #[serde(default)]
    summary: Option<RawOnlineLogSummary>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    total: Option<u64>,
}

#[cfg(test)]
type OnlineLogBundle = (
    Vec<RecentSession>,
    Vec<IpMonthlyUsage>,
    Option<f64>,
    Option<f64>,
    Option<u64>,
);

type IncrementalOnlineLogBundle = (
    Vec<RecentSession>,
    Vec<IpMonthlyUsage>,
    Option<f64>,
    Option<f64>,
    Option<u64>,
    AccountBillMonthCache,
);

const ONLINE_LOG_PAGE_SIZE: usize = 100;
const ONLINE_LOG_MAX_PAGES: usize = 40;
const BILL_CACHE_FILE: &str = "bill_usage_cache.json";
/// 本地账单缓存格式版本：低于该版本（含 v17 首版无条数对账字段）的条目仅用于冷启动预热，不再作为增量游标。
const BILL_CACHE_VERSION: u32 = 2;
const MAX_CACHED_ACCOUNTS: usize = 8;
/// 在线设备上线时间戳安全余量（5 分钟）：防止长连接终端下线后回填更早上线时间的结算行被归档水位线漏算。
const ONLINE_OPEN_SKEW_SECS: i64 = 300;
/// 刚结束会话的计费冲正缓冲窗（60 秒）：下线不满 1 分钟的记录只计入展示总流量，满 1 分钟后再永久冻结入库。
const RECENT_SETTLE_BUFFER_SECS: i64 = 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct BillCacheDisk {
    #[serde(default)]
    entries: Vec<AccountBillMonthCache>,
}

/// 单学号在当前自然月的本地轻量增量账单聚合缓存（仅存脱敏 `account_key` 与各 IP 汇总数值，约 1.5 KB）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct AccountBillMonthCache {
    account_key: String,
    month: String,
    /// 缓存格式版本；仅当等于 [`BILL_CACHE_VERSION`] 时才允许作为增量游标使用。
    #[serde(default)]
    cache_version: u32,
    #[serde(default)]
    watermark_ms: i64,
    #[serde(default)]
    watermark_sigs: Vec<String>,
    #[serde(default)]
    archived_session_count: u64,
    /// 水位线及以下的门户原始记录条数（含无法解析 IP 的行），用于每次增量同步时与门户总条数对账。
    #[serde(default)]
    below_watermark_raw: u64,
    #[serde(default)]
    archived_usage: Vec<IpMonthlyUsage>,
    #[serde(default)]
    latest_total_usage: Vec<IpMonthlyUsage>,
    #[serde(default)]
    cached_traffic: SelfServiceTraffic,
    #[serde(default)]
    max_online_devices: Option<u32>,
    #[serde(default)]
    updated_at_unix: i64,
}

impl AccountBillMonthCache {
    fn usable_as_cursor(&self, account_key: &str, month: &str) -> bool {
        self.cache_version == BILL_CACHE_VERSION
            && self.account_key == account_key
            && self.month == month
            && self.watermark_ms > 0
            && self.below_watermark_raw > 0
    }
}

/// 单条门户账单原始行：对账键（上线时间 + IP|下线时间签名）始终保留，解析成功时附带完整会话。
#[derive(Debug, Clone)]
struct FetchedLogRow {
    login_ms: i64,
    sig: String,
    session: Option<RecentSession>,
}

fn fetched_row_from_value(val: &Value) -> Option<FetchedLogRow> {
    let obj = val.as_object()?;
    let login_ms = obj.get("loginTime").and_then(val_as_epoch_ms)?;
    let ip_raw = obj
        .get("userIp")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let logout_ms = obj
        .get("logoutTime")
        .and_then(val_as_epoch_ms)
        .filter(|&ms| ms > 0)
        .unwrap_or(-1);
    Some(FetchedLogRow {
        login_ms,
        sig: format!("{ip_raw}|{logout_ms}"),
        session: parse_online_log_row(val),
    })
}

struct OnlineLogPages {
    rows: Vec<FetchedLogRow>,
    bad_rows: usize,
    summary_down: Option<f64>,
    summary_up: Option<f64>,
    summary_count: Option<u64>,
    expected_total: Option<u64>,
}

fn load_bill_cache(app_dir: &Path, current_month: &str) -> HashMap<String, AccountBillMonthCache> {
    let path = app_dir.join(BILL_CACHE_FILE);
    let Ok(raw) = fs::read_to_string(&path) else {
        return HashMap::new();
    };
    let Ok(disk) = serde_json::from_str::<BillCacheDisk>(&raw) else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for entry in disk.entries {
        if entry.month == current_month && !entry.account_key.trim().is_empty() {
            map.insert(entry.account_key.clone(), entry);
        }
    }
    map
}

fn save_bill_cache(
    app_dir: &Path,
    cache_map: &HashMap<String, AccountBillMonthCache>,
    current_month: &str,
) {
    let mut entries: Vec<AccountBillMonthCache> = cache_map
        .values()
        .filter(|e| e.month == current_month && !e.account_key.trim().is_empty())
        .cloned()
        .collect();
    entries.sort_by(|a, b| {
        b.updated_at_unix
            .cmp(&a.updated_at_unix)
            .then_with(|| a.account_key.cmp(&b.account_key))
    });
    entries.truncate(MAX_CACHED_ACCOUNTS);

    let Ok(json) = serde_json::to_string_pretty(&BillCacheDisk { entries }) else {
        return;
    };
    if fs::create_dir_all(app_dir).is_err() {
        return;
    }
    let path = app_dir.join(BILL_CACHE_FILE);
    let tmp = app_dir.join(format!("{BILL_CACHE_FILE}.tmp"));
    let write_ok = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(json.as_bytes())?;
            f.flush()
        })
        .is_ok();
    if write_ok && fs::rename(&tmp, &path).is_err() {
        let _ = fs::copy(&tmp, &path);
        let _ = fs::remove_file(&tmp);
    }
}

fn preloaded_state_from_cache(cache: &AccountBillMonthCache) -> SelfServiceState {
    SelfServiceState {
        status: SelfServiceStatus::Idle,
        message: String::new(),
        cooldown_until_unix: None,
        data: Some(SelfServiceData {
            account_key: cache.account_key.clone(),
            traffic: cache.cached_traffic.clone(),
            max_online_devices: cache.max_online_devices,
            online_devices: Vec::new(),
            recent_sessions: Vec::new(),
            ip_usage: cache.latest_total_usage.clone(),
            ip_usage_ready: true,
            // 0 标识仅从本地账单缓存完成冷启动预热（服务器 GB 历史流量秒开，且 UiOpen 仍会立即拉取实时在线设备）
            fetched_at_unix: 0,
            cached_at_unix: Some(cache.updated_at_unix),
        }),
        ..Default::default()
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn fetch_month_online_log_incremental(
    agent: &Agent,
    online_log_page_url: &str,
    online_log_api_url: &str,
    dashboard_url: &str,
    now: chrono::DateTime<Local>,
    account_key: &str,
    online_devices: &[OnlineDevice],
    prior_cache: Option<&AccountBillMonthCache>,
) -> Result<IncrementalOnlineLogBundle, PortalError> {
    fetch_month_online_log_incremental_ex(
        agent,
        online_log_page_url,
        online_log_api_url,
        dashboard_url,
        now,
        account_key,
        online_devices,
        prior_cache,
    )
    .map(|(bundle, _)| bundle)
}

#[allow(clippy::too_many_arguments)]
fn fetch_month_online_log_incremental_ex(
    agent: &Agent,
    online_log_page_url: &str,
    online_log_api_url: &str,
    dashboard_url: &str,
    now: chrono::DateTime<Local>,
    account_key: &str,
    online_devices: &[OnlineDevice],
    prior_cache: Option<&AccountBillMonthCache>,
) -> Result<(IncrementalOnlineLogBundle, HistoryMonthPatch), PortalError> {
    // 先轻量访问一次账单页以初始化服务端会话上下文（失败不阻断后续接口请求）
    if let Ok(resp) = agent
        .get(online_log_page_url)
        .set("Referer", dashboard_url)
        .call()
    {
        http::drain_small_body(resp);
    }

    let current_month = now.format("%Y-%m").to_string();
    let month_start = now.format("%Y-%m-01").to_string();
    let today = now.format("%Y-%m-%d").to_string();
    let now_unix = now.timestamp();

    let mut active_cache = prior_cache.filter(|c| c.usable_as_cursor(account_key, &current_month));

    let fetch_pages = |stop_watermark: Option<i64>| {
        fetch_online_log_pages(
            agent,
            online_log_page_url,
            online_log_api_url,
            &month_start,
            &today,
            stop_watermark,
        )
    };

    let mut pages = fetch_pages(active_cache.map(|c| c.watermark_ms))?;
    // 门户未返回总条数或存在无法解析时间的行时无法对账：放弃增量游标，按全量分页重新统计
    if active_cache.is_some() && (pages.expected_total.is_none() || pages.bad_rows > 0) {
        active_cache = None;
        pages = fetch_pages(None)?;
    }

    let merged = merge_incremental_online_log(
        pages.rows.clone(),
        pages.expected_total,
        pages.bad_rows,
        &current_month,
        account_key,
        now_unix,
        online_devices,
        active_cache,
    );
    let (used_incremental, (recent_sessions, ip_usage, updated_cache)) = match merged {
        Some(result) => (active_cache.is_some(), result),
        None => {
            // 条数对账失败（如服务器下线后门户延迟补录了更早上线时间的结算行）：丢弃水位线全量重扫自愈
            pages = fetch_pages(None)?;
            let full = merge_incremental_online_log(
                pages.rows.clone(),
                pages.expected_total,
                pages.bad_rows,
                &current_month,
                account_key,
                now_unix,
                online_devices,
                None,
            )
            .ok_or_else(|| PortalError::invalid_page("上网记录明细对账失败"))?;
            (false, full)
        }
    };

    let history_sessions = collect_unique_sessions(
        &pages.rows,
        if used_incremental { active_cache } else { None },
    );
    let patch = HistoryMonthPatch {
        year: now.year(),
        month: now.month(),
        replace_month_range: !used_incremental,
        sessions: history_sessions,
        month_state: crate::traffic_history::ArchivedMonthState {
            sealed: false,
            synced_at_unix: now_unix,
            cursor_valid: updated_cache.cache_version == BILL_CACHE_VERSION,
            watermark_ms: updated_cache.watermark_ms,
            watermark_sigs: updated_cache.watermark_sigs.clone(),
            below_watermark_raw: updated_cache.below_watermark_raw,
        },
    };

    Ok((
        (
            recent_sessions,
            ip_usage,
            pages.summary_down,
            pages.summary_up,
            pages.summary_count,
            updated_cache,
        ),
        patch,
    ))
}

fn collect_unique_sessions(
    rows: &[FetchedLogRow],
    active_cache: Option<&AccountBillMonthCache>,
) -> Vec<RecentSession> {
    let wm_ms = active_cache.map(|c| c.watermark_ms).unwrap_or(0);
    let wm_sigs: HashSet<&str> = active_cache
        .map(|c| c.watermark_sigs.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let mut seen: HashSet<(i64, &str)> = HashSet::with_capacity(rows.len());
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let above = active_cache.is_none()
            || r.login_ms > wm_ms
            || (r.login_ms == wm_ms && !wm_sigs.contains(r.sig.as_str()));
        if !above {
            continue;
        }
        if let Some(s) = &r.session {
            if seen.insert((r.login_ms, r.sig.as_str())) {
                out.push(s.clone());
            }
        }
    }
    out
}

/// 分页拉取本月上网明细：
/// - `stop_watermark` 为 `Some(W)` 时，一旦当前页最早记录严格早于 `W` 即停止翻页（增量模式通常只需 1 页）；
/// - 门户未返回总条数时持续翻页直到某页不足 `limit` 条，绝不把首页误当作整月数据。
fn fetch_online_log_pages(
    agent: &Agent,
    online_log_page_url: &str,
    online_log_api_url: &str,
    month_start: &str,
    today: &str,
    stop_watermark: Option<i64>,
) -> Result<OnlineLogPages, PortalError> {
    let mut out = OnlineLogPages {
        rows: Vec::new(),
        bad_rows: 0,
        summary_down: None,
        summary_up: None,
        summary_count: None,
        expected_total: None,
    };
    let mut offset = 0usize;
    let mut prev_first_sig: Option<(i64, String)> = None;

    for page_idx in 0..ONLINE_LOG_MAX_PAGES {
        let page_num = page_idx + 1;
        let url = format!(
            "{online_log_api_url}?startTime={month_start}&endTime={today}&order=desc&limit={ONLINE_LOG_PAGE_SIZE}&offset={offset}&pageSize={ONLINE_LOG_PAGE_SIZE}&pageNumber={page_num}"
        );
        let response = checked_response(
            "读取上网记录明细",
            agent
                .get(&url)
                .set("Referer", online_log_page_url)
                .set("X-Requested-With", "XMLHttpRequest")
                .call(),
        )?;
        if response.status() != 200 {
            let code = response.status();
            http::drain_small_body(response);
            return Err(PortalError::Unreachable(format!(
                "读取上网记录明细返回 HTTP {code}"
            )));
        }
        let body = read_page_body(response, "读取上网记录明细")?;
        let parsed: RawOnlineLogResponse = serde_json::from_str(&body)
            .map_err(|_| PortalError::invalid_page("上网记录明细 JSON 格式无法识别"))?;

        if page_idx == 0 {
            if let Some(s) = &parsed.summary {
                out.summary_down = s.internet_down_flow.map(sanitize_flow);
                out.summary_up = s.internet_up_flow.map(sanitize_flow);
                out.summary_count = s.count.or(parsed.total);
            } else {
                out.summary_count = parsed.total;
            }
            out.expected_total = out.summary_count.or(parsed.total);
        }

        let raw_len = parsed.rows.len();
        if raw_len == 0 {
            break;
        }
        let page_first_sig = parsed
            .rows
            .first()
            .and_then(fetched_row_from_value)
            .map(|r| (r.login_ms, r.sig));
        if page_idx > 0 && page_first_sig.is_some() && page_first_sig == prev_first_sig {
            // 防御服务端忽略分页参数重复返回第一页导致死循环
            break;
        }
        prev_first_sig = page_first_sig;

        let mut page_min_login_ms: Option<i64> = None;
        for row_val in &parsed.rows {
            match fetched_row_from_value(row_val) {
                Some(row) => {
                    page_min_login_ms =
                        Some(page_min_login_ms.map_or(row.login_ms, |m| m.min(row.login_ms)));
                    out.rows.push(row);
                }
                None => out.bad_rows += 1,
            }
        }
        offset += raw_len;
        match out.expected_total {
            Some(total) if offset as u64 >= total => break,
            None if raw_len < ONLINE_LOG_PAGE_SIZE => break,
            _ => {}
        }
        // 增量命中：当前页最早一条记录已严格早于本地归档水位线，无需再请求更早的历史分页！
        if let Some(w) = stop_watermark {
            if page_min_login_ms.is_some_and(|min_ms| min_ms < w) {
                break;
            }
        }
    }

    Ok(out)
}

fn add_session_to_usage_map(map: &mut HashMap<String, IpMonthlyUsage>, s: &RecentSession) {
    let ip = s.ip.trim();
    if ip.is_empty() {
        return;
    }
    let entry = map.entry(ip.to_string()).or_insert_with(|| IpMonthlyUsage {
        ip: ip.to_string(),
        ..Default::default()
    });
    entry.down_mb += s.actual_down_mb.max(0.0);
    entry.up_mb += s.actual_up_mb.max(0.0);
    entry.campus_mb += s.campus_flow_mb.max(0.0);
    entry.session_count = entry.session_count.saturating_add(1);
    entry.total_duration_secs = entry.total_duration_secs.saturating_add(s.duration_secs);
    entry.last_seen_unix_ms = entry.last_seen_unix_ms.max(s.login_unix_ms);
}

fn sorted_usage_vec(map: HashMap<String, IpMonthlyUsage>) -> Vec<IpMonthlyUsage> {
    let mut list: Vec<IpMonthlyUsage> = map.into_values().collect();
    list.sort_by(|a, b| {
        b.total_mb()
            .partial_cmp(&a.total_mb())
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.ip.cmp(&b.ip))
    });
    list
}

/// 将本次拉取的原始行与本地归档水位线合并：
/// - 增量模式下先做**条数对账**：`门户总条数 == 水位线以下原始条数 + 本次水位线以上原始条数`，
///   不相等（门户延迟补录了更早上线的结算行 / 分页期间数据移位 / 计费表重建）时返回 `None` 由调用方全量重扫；
/// - 归档必须是「按上线时间的前缀」：只冻结上线早于安全截断线、且下线已满 60 秒的记录，保证水位线以上不残留漏网旧行。
#[allow(clippy::too_many_arguments)]
fn merge_incremental_online_log(
    mut rows: Vec<FetchedLogRow>,
    expected_total: Option<u64>,
    bad_rows: usize,
    current_month: &str,
    account_key: &str,
    now_unix: i64,
    online_devices: &[OnlineDevice],
    active_cache: Option<&AccountBillMonthCache>,
) -> Option<(
    Vec<RecentSession>,
    Vec<IpMonthlyUsage>,
    AccountBillMonthCache,
)> {
    rows.sort_by_key(|r| std::cmp::Reverse(r.login_ms));

    let (
        mut archived_map,
        mut watermark_ms,
        mut watermark_sigs,
        mut archived_session_count,
        mut below_raw,
    ) = if let Some(c) = active_cache {
        let mut m = HashMap::with_capacity(c.archived_usage.len() + 8);
        for u in &c.archived_usage {
            m.insert(u.ip.clone(), u.clone());
        }
        let sigs: HashSet<String> = c.watermark_sigs.iter().cloned().collect();
        (
            m,
            c.watermark_ms,
            sigs,
            c.archived_session_count,
            c.below_watermark_raw,
        )
    } else {
        (HashMap::new(), 0i64, HashSet::new(), 0u64, 0u64)
    };

    // 水位线以上（尚未归档）的原始行：全量模式下即全部行
    let delta_rows: Vec<&FetchedLogRow> = rows
        .iter()
        .filter(|r| {
            active_cache.is_none()
                || r.login_ms > watermark_ms
                || (r.login_ms == watermark_ms && !watermark_sigs.contains(&r.sig))
        })
        .collect();

    if active_cache.is_some() {
        let consistent = expected_total
            .is_some_and(|total| total == below_raw.saturating_add(delta_rows.len() as u64));
        if !consistent || bad_rows > 0 {
            return None;
        }
    }

    // 同一次拉取中按 (上线时间, IP|下线时间) 去重，防止分页期间新记录插入导致的跨页重复行被重复计入流量
    let mut seen_exact: HashSet<(i64, &str)> = HashSet::with_capacity(delta_rows.len());
    let recent_sessions: Vec<RecentSession> = rows
        .iter()
        .filter_map(|r| r.session.clone())
        .take(8)
        .collect();

    // 安全截断线：门户只在会话注销后才插入结算记录，水位线绝不能越过任何当前在线设备 / 未闭合记录的上线时刻
    let now_ms = now_unix.saturating_mul(1000);
    let settle_before_ms = now_unix.saturating_sub(RECENT_SETTLE_BUFFER_SECS) * 1000;
    let mut cutoff_ms = settle_before_ms;
    for dev in online_devices {
        match dev.login_unix {
            Some(sec) => {
                cutoff_ms = cutoff_ms.min(sec.saturating_sub(ONLINE_OPEN_SKEW_SECS) * 1000);
            }
            None => cutoff_ms = 0,
        }
    }
    for r in &delta_rows {
        let logout = r.session.as_ref().and_then(|s| s.logout_unix_ms);
        let settled = logout.is_some_and(|out| out < settle_before_ms && out <= now_ms);
        if !settled && r.session.is_some() {
            // 未下线或刚下线不满 1 分钟：截断线压到其上线时刻之前，确保归档始终是按上线时间排序的严格前缀
            cutoff_ms = cutoff_ms.min(r.login_ms);
        }
    }

    let mut newly_archivable: Vec<&FetchedLogRow> = Vec::new();
    let mut live_tail: Vec<&FetchedLogRow> = Vec::new();
    for r in delta_rows {
        if r.login_ms < cutoff_ms {
            newly_archivable.push(r);
        } else {
            live_tail.push(r);
        }
    }

    if let Some(new_wm) = newly_archivable.iter().map(|r| r.login_ms).max() {
        if new_wm > watermark_ms {
            watermark_ms = new_wm;
            watermark_sigs.clear();
        }
        for r in &newly_archivable {
            below_raw = below_raw.saturating_add(1);
            if r.login_ms == watermark_ms {
                watermark_sigs.insert(r.sig.clone());
            }
            if let Some(s) = &r.session {
                if seen_exact.insert((r.login_ms, r.sig.as_str())) {
                    add_session_to_usage_map(&mut archived_map, s);
                    archived_session_count = archived_session_count.saturating_add(1);
                }
            }
        }
    }

    let mut total_map = archived_map.clone();
    for r in live_tail {
        if let Some(s) = &r.session {
            if seen_exact.insert((r.login_ms, r.sig.as_str())) {
                add_session_to_usage_map(&mut total_map, s);
            }
        }
    }

    let archived_usage = sorted_usage_vec(archived_map);
    let latest_total_usage = sorted_usage_vec(total_map);
    let mut sig_vec: Vec<String> = watermark_sigs.into_iter().collect();
    sig_vec.sort();

    // 门户未返回总条数或存在坏行时无法对账：仍保存汇总值供冷启动预热，但不作为下次增量游标
    let cursor_ok = expected_total.is_some() && bad_rows == 0;
    let updated_cache = AccountBillMonthCache {
        account_key: account_key.to_string(),
        month: current_month.to_string(),
        cache_version: if cursor_ok { BILL_CACHE_VERSION } else { 0 },
        watermark_ms,
        watermark_sigs: sig_vec,
        archived_session_count,
        below_watermark_raw: below_raw,
        archived_usage,
        latest_total_usage: latest_total_usage.clone(),
        cached_traffic: active_cache
            .map(|c| c.cached_traffic.clone())
            .unwrap_or_default(),
        max_online_devices: active_cache.and_then(|c| c.max_online_devices),
        updated_at_unix: now_unix,
    };

    Some((recent_sessions, latest_total_usage, updated_cache))
}

#[cfg(test)]
fn parse_month_online_log(body: &str) -> Result<OnlineLogBundle, PortalError> {
    let parsed: RawOnlineLogResponse = serde_json::from_str(body)
        .map_err(|_| PortalError::invalid_page("上网记录明细 JSON 格式无法识别"))?;
    let mut sessions: Vec<RecentSession> = parsed
        .rows
        .iter()
        .filter_map(parse_online_log_row)
        .collect();
    sessions.sort_by_key(|a| std::cmp::Reverse(a.login_unix_ms));
    let ip_usage = aggregate_ip_usage(&sessions);
    sessions.truncate(8);

    let (summary_down, summary_up, summary_count) = match parsed.summary {
        Some(s) => (
            s.internet_down_flow.map(sanitize_flow),
            s.internet_up_flow.map(sanitize_flow),
            s.count.or(parsed.total),
        ),
        None => (None, None, parsed.total),
    };
    Ok((sessions, ip_usage, summary_down, summary_up, summary_count))
}

/// 宽松解析单条上网明细（兼容在线未结算会话中 `logoutTime`/`time`/`flow`/`internetDownFlow` 为 `null` 或字符串数值）。
fn parse_online_log_row(val: &Value) -> Option<RecentSession> {
    let obj = val.as_object()?;
    let ip_str = obj.get("userIp")?.as_str()?.trim();
    let user_ip: IpAddr = ip_str.parse().ok()?;
    let login_ms = val_as_epoch_ms(obj.get("loginTime")?)?;
    let logout_ms = obj
        .get("logoutTime")
        .and_then(val_as_epoch_ms)
        .filter(|&ms| ms > 0);
    let time_minutes = obj.get("time").and_then(val_as_f64).unwrap_or(0.0);
    let campus_flow = obj.get("flow").and_then(val_as_f64).unwrap_or(0.0);
    let down_flow = obj
        .get("internetDownFlow")
        .and_then(val_as_f64)
        .unwrap_or(0.0);
    let up_flow = obj
        .get("internetUpFlow")
        .and_then(val_as_f64)
        .unwrap_or(0.0);

    let duration_secs = logout_ms
        .and_then(|out| out.checked_sub(login_ms))
        .filter(|&ms| ms > 0)
        .map(|ms| (ms / 1000) as u64)
        .unwrap_or_else(|| (time_minutes.max(0.0) * 60.0).round() as u64);

    Some(RecentSession {
        login_unix_ms: login_ms,
        logout_unix_ms: logout_ms,
        ip: user_ip.to_string(),
        duration_secs,
        campus_flow_mb: sanitize_flow(campus_flow),
        actual_down_mb: sanitize_flow(down_flow),
        actual_up_mb: sanitize_flow(up_flow),
    })
}

fn val_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn val_as_epoch_ms(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else if let Ok(ms) = trimmed.parse::<i64>() {
                Some(ms)
            } else {
                parse_local_datetime(trimmed).map(|sec| sec * 1000)
            }
        }
        _ => None,
    }
}

#[cfg(test)]
fn aggregate_ip_usage(sessions: &[RecentSession]) -> Vec<IpMonthlyUsage> {
    let mut seen_exact: HashSet<(&str, i64, Option<i64>)> = HashSet::with_capacity(sessions.len());
    let mut by_ip: HashMap<String, IpMonthlyUsage> = HashMap::new();

    for s in sessions {
        let ip = s.ip.trim();
        if ip.is_empty() || !seen_exact.insert((ip, s.login_unix_ms, s.logout_unix_ms)) {
            continue;
        }
        add_session_to_usage_map(&mut by_ip, s);
    }

    sorted_usage_vec(by_ip)
}

fn fetch_dashboard_history_fallback(agent: &Agent) -> Result<Vec<RecentSession>, PortalError> {
    let rows: Vec<Vec<Value>> = dashboard_json(agent, "getLoginHistory", "读取首页近期记录")?;
    let mut sessions: Vec<RecentSession> = rows
        .iter()
        .filter_map(|row| {
            let [login, logout, ip, _mac, duration, traffic, ..] = row.as_slice() else {
                return None;
            };
            let login_ms = login.as_i64()?;
            let logout_ms = if logout.is_null() {
                None
            } else {
                Some(logout.as_i64()?)
            };
            let ip_addr: IpAddr = ip.as_str()?.parse().ok()?;
            let duration_minutes = duration.as_f64().unwrap_or(0.0);
            let campus_flow = sanitize_flow(traffic.as_f64().unwrap_or(0.0));
            let duration_secs = logout_ms
                .and_then(|out| out.checked_sub(login_ms))
                .filter(|&ms| ms > 0)
                .map(|ms| (ms / 1000) as u64)
                .unwrap_or_else(|| (duration_minutes.max(0.0) * 60.0).round() as u64);
            Some(RecentSession {
                login_unix_ms: login_ms,
                logout_unix_ms: logout_ms,
                ip: ip_addr.to_string(),
                duration_secs,
                campus_flow_mb: campus_flow,
                actual_down_mb: 0.0,
                actual_up_mb: 0.0,
            })
        })
        .collect();
    sessions.sort_by_key(|a| std::cmp::Reverse(a.login_unix_ms));
    sessions.truncate(6);
    Ok(sessions)
}

fn dashboard_json<T: DeserializeOwned>(
    agent: &Agent,
    endpoint: &str,
    stage: &str,
) -> Result<T, PortalError> {
    let body = get_page(agent, &format!("{DASHBOARD}/{endpoint}"), stage)?;
    serde_json::from_str(&body)
        .map_err(|_| PortalError::invalid_page(format!("{stage}时收到无法识别的数据")))
}

fn checked_response(
    stage: &str,
    result: Result<Response, ureq::Error>,
) -> Result<Response, PortalError> {
    match result {
        Ok(response) => Ok(response),
        Err(ureq::Error::Status(status, _)) => Err(PortalError::Unreachable(format!(
            "{stage}返回 HTTP {status}"
        ))),
        Err(ureq::Error::Transport(error)) => Err(PortalError::Unreachable(format!(
            "{stage}连接失败（{:?}）",
            error.kind()
        ))),
    }
}

fn get_page(agent: &Agent, url: &str, stage: &str) -> Result<String, PortalError> {
    let response = checked_response(stage, agent.get(url).call())?;
    if response.status() != 200 {
        return Err(PortalError::Unreachable(format!(
            "{stage}返回 HTTP {}",
            response.status()
        )));
    }
    read_page_body(response, stage)
}

fn read_page_body(response: Response, stage: &str) -> Result<String, PortalError> {
    http::read_text(response, PAGE_BODY_LIMIT).map_err(|err| match err {
        http::HttpError::BodyTooLarge(_) => {
            PortalError::ParseError(PageError::TooLarge(format!("{stage}：{err}")))
        }
        _ => PortalError::invalid_page(format!("{stage}无法读取响应正文（{err}）")),
    })
}

/// 可选页面读取失败时沿用已有回退，超限时将具体阶段和上限交给调用方。
fn optional_page<T>(result: Result<T, PortalError>) -> Result<Option<T>, PortalError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err @ PortalError::ParseError(PageError::TooLarge(_))) => Err(err),
        Err(_) => Ok(None),
    }
}

fn matches_destination(base: &str, destination: &str, expected: &str) -> bool {
    let actual = Url::parse(base).and_then(|url| url.join(destination));
    let expected = Url::parse(expected).expect("静态门户地址");
    actual.is_ok_and(|url| {
        url.origin() == expected.origin()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path().split(';').next() == Some(expected.path())
    })
}

fn require_entry_redirect(
    response: Response,
    expected: &str,
    stage: &str,
) -> Result<(), PortalError> {
    let destination = response.header("Location").unwrap_or_default();
    if !matches!(response.status(), 302 | 303)
        || !matches_destination(response.get_url(), destination, expected)
    {
        return Err(PortalError::Unreachable(format!(
            "{stage}被重定向到非预期地址，请确认已连入师大校园内网且未开全局代理"
        )));
    }
    http::drain_small_body(response);
    Ok(())
}

/// 校验 `POST /Self/login/verify` 后的重定向目标，将跳回登录页、强制改密页等场景直接翻译为大白话中文。
fn verify_login_redirect_for(
    agent: &Agent,
    response: Response,
    dash_url: &str,
) -> Result<(), PortalError> {
    let status = response.status();
    let destination = response.header("Location").unwrap_or_default();
    if matches!(status, 302 | 303) && matches_destination(response.get_url(), destination, dash_url)
    {
        http::drain_small_body(response);
        return Ok(());
    }

    if matches!(status, 302 | 303) {
        // 1. 服务端在学号/密码错误或触发验证码时，会 302 跳回 `/Self/login/...` 并在页面内写入 `#errorTip`
        if is_login_page_destination(response.get_url(), destination) {
            if let Ok(login_url) = Url::parse(response.get_url()).and_then(|u| u.join(destination))
            {
                http::drain_small_body(response);
                if let Some(login_html) =
                    optional_page(get_page(agent, login_url.as_str(), "读取登录失败原因"))?
                {
                    return Err(classify_verify_failure_page(&login_html));
                }
            }
            return Err(PortalError::AuthFailed(
                "自助服务登录失败：学号或密码错误，请在设置中核对密码".into(),
            ));
        }

        // 2. 初始弱密码或新开户账号可能被 302 引导至修改密码页
        let lower_dest = destination.to_ascii_lowercase();
        if ["password", "pwd", "modify", "change", "reset", "init"]
            .iter()
            .any(|kw| lower_dest.contains(kw))
        {
            return Err(PortalError::AuthFailed(
                "自助服务要求先修改初始密码，请用浏览器打开 172.16.4.2/Self 登录后完成改密".into(),
            ));
        }
    }

    Err(PortalError::AuthFailed(
        "自助服务登录未通过：学号或密码可能不正确，请在设置中核对".into(),
    ))
}

fn is_login_page_destination(base: &str, destination: &str) -> bool {
    Url::parse(base)
        .and_then(|url| url.join(destination))
        .is_ok_and(|url| {
            let clean_path = url.path().split(';').next().unwrap_or("");
            clean_path.eq_ignore_ascii_case("/Self/login")
                || clean_path.eq_ignore_ascii_case("/Self/login/")
        })
}

/// 从跳回的登录页 HTML 中识别是否触发图形验证码，或提取 `#errorTip` 中的服务端中文报错。
fn classify_verify_failure_page(html: &str) -> PortalError {
    for tag in iter_html_tags(html) {
        if tag
            .attr("id")
            .is_some_and(|id| id.eq_ignore_ascii_case("randomDiv"))
        {
            let hidden = tag
                .attr("class")
                .is_some_and(|cls| cls.split_ascii_whitespace().any(|tok| tok == "hide"));
            if !hidden {
                return PortalError::CaptchaRequired;
            }
        }
    }

    if let Some(tip) = extract_login_error_tip(html) {
        let lower = tip.to_ascii_lowercase();
        if tip.contains("验证码") || lower.contains("captcha") || lower.contains("checkcode") {
            return PortalError::CaptchaRequired;
        }
        return PortalError::AuthFailed(translate_self_service_tip(&tip));
    }

    PortalError::AuthFailed("自助服务登录失败：学号或密码错误，请在设置中核对密码".into())
}

/// 提取 `/Self/login/` 底部 `$(html).appendTo("#errorTip"); } })('...');` 中的提示文本。
fn extract_login_error_tip(html: &str) -> Option<String> {
    let marker_pos = html.find("#errorTip")?;
    let tail = &html[marker_pos..];
    let iife_pos = tail.find("})(")?;
    let rest = tail[iife_pos + 3..].trim_start();
    let quote = rest.chars().next().filter(|&c| c == '\'' || c == '"')?;
    let content = &rest[quote.len_utf8()..];
    let end = content.find(quote)?;
    let tip = content[..end].trim();
    if tip.is_empty() {
        None
    } else {
        Some(tip.to_string())
    }
}

fn translate_self_service_tip(tip: &str) -> String {
    let cleaned = tip.trim();
    if cleaned.contains("密码") || cleaned.contains("账号") || cleaned.contains("不存在") {
        format!("自助服务登录失败：{cleaned}（请在设置中核对学号与密码）")
    } else if cleaned.contains("锁定") {
        format!("自助服务账号暂时锁定：{cleaned}，请稍后再试")
    } else {
        format!("自助服务登录失败：{cleaned}")
    }
}

/// 学号脱敏隔离键：`HMAC-MD5(本机盐, 纯学号)` 的 128 位十六进制摘要。
/// 仅用于内存与本地缓存的账号隔离，绝不暴露明文学号，也无法脱离本机离线穷举还原。
pub fn account_fingerprint(student_id: &str) -> String {
    crate::credentials::salted_student_fingerprint("gxnu-self-service-fp-v2", student_id)
        .unwrap_or_default()
}

fn sanitize_flow(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        0.0
    }
}

fn normalize_user_group_name(raw: Option<&str>) -> String {
    raw.unwrap_or("")
        .split('|')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('-')
        .trim()
        .to_string()
}

/// 将门户终端类型统一精简为最多 2 个字符（如 `#移动终端` → `手机`），杜绝压盖 IP 列。
fn normalize_terminal_type(raw: Option<&str>) -> String {
    let trimmed = raw.unwrap_or("").trim().trim_start_matches('#').trim();
    if trimmed.is_empty() {
        return "终端".to_string();
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper.contains("PAD") || upper.contains("TABLET") || trimmed.contains("平板") {
        "平板".to_string()
    } else if upper.contains("PHONE")
        || upper.contains("MOBILE")
        || upper.contains("ANDROID")
        || upper.contains("IOS")
        || trimmed.contains("移动")
        || trimmed.contains("手机")
    {
        "手机".to_string()
    } else if upper.contains("ROUTER") || upper.contains("OPENWRT") || trimmed.contains("路由") {
        "路由".to_string()
    } else if upper.contains("PC")
        || upper.contains("WIN")
        || upper.contains("MAC")
        || upper.contains("LINUX")
        || trimmed.contains("电脑")
        || trimmed.contains("桌面")
    {
        "PC".to_string()
    } else {
        trimmed.chars().take(2).collect()
    }
}

fn parse_local_datetime(text: &str) -> Option<i64> {
    let naive = NaiveDateTime::parse_from_str(text.trim(), "%Y-%m-%d %H:%M:%S").ok()?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.timestamp())
}

fn de_opt_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                // 门户偶发返回 "--" 等占位文本：按缺失处理，绝不让单个汇总字段拖垮整份账单解析
                Ok(trimmed.parse::<f64>().ok().filter(|f| f.is_finite()))
            }
        }
        _ => Ok(None),
    }
}

fn de_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(trimmed.parse::<u64>().ok().or_else(|| {
                    trimmed
                        .parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite())
                        .map(|f| f.max(0.0) as u64)
                }))
            }
        }
        _ => Ok(None),
    }
}

/// 极简无依赖 HTML 起始标签迭代器（跳过 `<script>` 内容与 `<!--` 注释，支持单/双引号与无引号属性）。
struct HtmlTag<'a> {
    name: &'a str,
    attrs: &'a str,
}

impl<'a> HtmlTag<'a> {
    fn attr(&self, key: &str) -> Option<&'a str> {
        let mut s = self.attrs;
        loop {
            s = s.trim_start();
            if s.is_empty() || s.starts_with('/') {
                return None;
            }
            let name_end = s
                .find(|c: char| c.is_ascii_whitespace() || c == '=' || c == '/')
                .unwrap_or(s.len());
            if name_end == 0 {
                s = &s[1..];
                continue;
            }
            let attr_name = &s[..name_end];
            s = s[name_end..].trim_start();
            let value = if let Some(after_eq) = s.strip_prefix('=') {
                let v = after_eq.trim_start();
                if let Some(rest) = v.strip_prefix('"') {
                    let end = rest.find('"').unwrap_or(rest.len());
                    let val = &rest[..end];
                    s = rest.get(end + 1..).unwrap_or("");
                    val
                } else if let Some(rest) = v.strip_prefix('\'') {
                    let end = rest.find('\'').unwrap_or(rest.len());
                    let val = &rest[..end];
                    s = rest.get(end + 1..).unwrap_or("");
                    val
                } else {
                    let end = v
                        .find(|c: char| c.is_ascii_whitespace() || c == '>')
                        .unwrap_or(v.len());
                    let val = &v[..end];
                    s = &v[end..];
                    val
                }
            } else {
                ""
            };
            if attr_name.eq_ignore_ascii_case(key) {
                return Some(value);
            }
        }
    }
}

fn iter_html_tags(html: &str) -> Vec<HtmlTag<'_>> {
    let mut tags = Vec::new();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let Some(rel_lt) = html[i..].find('<') else {
            break;
        };
        i += rel_lt;
        if html[i..].starts_with("<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i += 4 + end + 3;
                continue;
            }
            break;
        }
        let start = i + 1;
        if start >= bytes.len() || matches!(bytes[start], b'/' | b'!') {
            i = start;
            continue;
        }
        // 查找闭合 `>`，注意跳过引号内的 `>`
        let mut j = start;
        let mut quote: Option<u8> = None;
        while j < bytes.len() {
            let b = bytes[j];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                break;
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
        let inner = html[start..j].trim();
        let name_end = inner
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(inner.len());
        let name = &inner[..name_end];
        let attrs = inner.get(name_end..).unwrap_or("");
        if !name.is_empty() {
            tags.push(HtmlTag { name, attrs });
        }
        i = j + 1;
        // 跳过 <script>...</script> 正文，避免把 JS 字符串误当作 HTML 标签
        if name.eq_ignore_ascii_case("script") {
            let lower_rest = html[i..].to_ascii_lowercase();
            if let Some(end) = lower_rest.find("</script") {
                i += end + 8;
            } else {
                break;
            }
        }
    }
    tags
}

// ── 守护进程侧低频按需调度器 ─────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum FetchTrigger {
    /// 打开主窗口时的常规同步（遵守 5 分钟缓存 TTL 与 30 分钟验证码冷却）。
    UiOpen,
    /// 用户主动点击刷新按钮（遵守 15 秒最小防抖；验证码冷却期满 60 秒后允许手动重试）。
    Manual,
    /// 主动切换账号/出口或新会话刚认证上线后的即时刷新（绕过 5 分钟旧会话缓存，同步最新在线设备与流量）。
    SessionEstablished,
    /// `AUTH_EXPIRED` 自动重连成功后的异步归因复核（绕过 5 分钟 TTL，不拖慢重连）。
    PostReconnect {
        dropped_at_unix: i64,
        local_campus_ip: String,
    },
    /// `LOGIN_REJECTED` 重连被拒后的离线精准诊断（利用 172.16.4.2 离线放行特性）。
    LoginRejected { local_campus_ip: String },
}

#[derive(Debug, Clone)]
struct HistorySyncReq {
    account_id: String,
    student_id: String,
    months: u8,
    force: bool,
}

#[derive(Debug, Clone)]
enum WorkerJob {
    Snapshot(FetchTrigger),
    HistorySync(HistorySyncReq),
}

#[derive(Clone)]
struct ActiveTarget {
    account_id: String,
    student_id: String,
    account_key: String,
    carrier: String,
}

struct ManagerState {
    target: ActiveTarget,
    public: SelfServiceState,
    in_flight: bool,
    pending_session_sync: bool,
    pending_history_sync: Option<HistorySyncReq>,
    last_attempt_mono: Option<Instant>,
    captcha_until_unix: Option<i64>,
    last_captcha_at_unix: Option<i64>,
    cache_dir: Option<PathBuf>,
    bill_cache: HashMap<String, AccountBillMonthCache>,
}

type StateBroadcast = Arc<dyn Fn(SelfServiceState) + Send + Sync>;
type CredLookup = Arc<dyn Fn(&str, &str) -> Option<StoredCredential> + Send + Sync>;

/// 守护进程侧自助服务管理器：按学号缓存、防风控节流、单后台工作线程。
pub struct SelfServiceManager {
    inner: Arc<Mutex<ManagerState>>,
    tx: mpsc::Sender<WorkerJob>,
    cred_lookup: CredLookup,
    broadcast: StateBroadcast,
}

impl SelfServiceManager {
    pub fn new(
        account_id: String,
        student_id: String,
        carrier: String,
        cred_lookup: CredLookup,
        broadcast: StateBroadcast,
    ) -> Self {
        let target = ActiveTarget {
            account_id,
            account_key: account_fingerprint(&student_id),
            student_id,
            carrier,
        };
        let inner = Arc::new(Mutex::new(ManagerState {
            target,
            public: SelfServiceState::default(),
            in_flight: false,
            pending_session_sync: false,
            pending_history_sync: None,
            last_attempt_mono: None,
            captcha_until_unix: None,
            last_captcha_at_unix: None,
            cache_dir: None,
            bill_cache: HashMap::new(),
        }));
        let (tx, rx) = mpsc::channel::<WorkerJob>();

        let worker_inner = Arc::clone(&inner);
        let worker_cred = Arc::clone(&cred_lookup);
        let worker_broadcast = Arc::clone(&broadcast);
        let _ = std::thread::Builder::new()
            .name("self-service-worker".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    run_worker_job(&worker_inner, &worker_cred, &worker_broadcast, job);
                }
            });

        Self {
            inner,
            tx,
            cred_lookup,
            broadcast,
        }
    }

    /// 绑定应用本地缓存目录（`bill_usage_cache.json`）：
    /// 启动即预热当月历史各 IP 流量实现 0ms 秒开，并供后续增量分页游标持久化。
    pub fn with_cache_dir(self, app_dir: PathBuf) -> Self {
        let cur_month = Local::now().format("%Y-%m").to_string();
        let loaded = load_bill_cache(&app_dir, &cur_month);
        if let Ok(mut guard) = self.inner.lock() {
            if guard.public.data.is_none() && !guard.target.student_id.trim().is_empty() {
                if let Some(cached) = loaded
                    .get(&guard.target.account_key)
                    .filter(|c| c.month == cur_month)
                {
                    guard.public = preloaded_state_from_cache(cached);
                }
            }
            guard.cache_dir = Some(app_dir);
            guard.bill_cache = loaded;
        }
        self
    }

    pub fn current_state(&self) -> SelfServiceState {
        self.inner
            .lock()
            .map(|g| g.public.clone())
            .unwrap_or_default()
    }

    /// 同步最新活跃账号配置。
    /// 同一个学号下切换运营商（如宿舍联通 ↔ 教室校园网）直接复用已有缓存，不重复登录门户！
    pub fn sync_account(&self, account_id: &str, student_id: &str, carrier: &str) {
        let new_key = account_fingerprint(student_id);
        let cur_month = Local::now().format("%Y-%m").to_string();
        let mut guard = self.inner.lock().unwrap();
        let student_changed = guard.target.account_key != new_key;
        guard.target = ActiveTarget {
            account_id: account_id.to_string(),
            student_id: student_id.to_string(),
            account_key: new_key.clone(),
            carrier: carrier.to_string(),
        };
        if student_changed {
            guard.public = if !student_id.trim().is_empty() {
                guard
                    .bill_cache
                    .get(&new_key)
                    .filter(|c| c.month == cur_month)
                    .map(preloaded_state_from_cache)
                    .unwrap_or_default()
            } else {
                SelfServiceState::default()
            };
            guard.pending_session_sync = false;
            guard.last_attempt_mono = None;
            guard.captcha_until_unix = None;
            guard.last_captcha_at_unix = None;
            let state = guard.public.clone();
            drop(guard);
            (self.broadcast)(state);
        }
    }

    /// 用户在设置中重新修改并保存了当前账号密码时调用：清除 15s 防抖与旧报错，允许立即重新同步。
    pub fn notify_credential_updated(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.last_attempt_mono = None;
        guard.captcha_until_unix = None;
        guard.last_captcha_at_unix = None;
    }

    /// 主动发起切号前调用：清除上一次打开窗口时的 15s 防抖时间戳，确保切号重连成功后可立即重拉新会话状态。
    pub fn notify_account_switching(&self) {
        let mut guard = self.inner.lock().unwrap();
        guard.last_attempt_mono = None;
    }

    /// 服务器刚从门户注销成功时调用：0ms 立即从内存「在线设备」列表剔除该 IP 并广播刷新界面。
    pub fn optimistic_remove_online_ip(&self, ip: &str) {
        let trimmed = ip.trim();
        if trimmed.is_empty() {
            return;
        }
        let updated = {
            let mut guard = self.inner.lock().unwrap();
            let mut changed = false;
            if let Some(data) = guard.public.data.as_mut() {
                let before = data.online_devices.len();
                data.online_devices.retain(|d| d.ip != trimmed);
                changed = data.online_devices.len() != before;
            }
            changed.then(|| guard.public.clone())
        };
        if let Some(st) = updated {
            (self.broadcast)(st);
        }
    }

    /// 每次登录或注销成功后调用：
    /// - 若为注销且已知目标 `removed_ip`，立即从内存「在线设备」列表乐观剔除并广播；
    /// - 重置 15s 防抖并异步触发 `SessionEstablished` 重新向自助服务同步在线设备与最新账单流量；
    /// - 若此刻恰有旧请求在途（`in_flight`），自动挂载 `pending_session_sync` 确保旧请求结束后紧跟补拉一次最新状态。
    pub fn sync_after_auth_change(&self, removed_ip: Option<&str>) {
        if let Some(ip) = removed_ip {
            self.optimistic_remove_online_ip(ip);
        }
        {
            let mut guard = self.inner.lock().unwrap();
            guard.last_attempt_mono = None;
            if guard.in_flight {
                guard.pending_session_sync = true;
            }
        }
        self.trigger(FetchTrigger::SessionEstablished);
    }

    /// 强制将当前学号下的指定在线 IP 注销下线（支持同 IP 多 BRAS 镜像会话一并清理），
    /// 成功后立即从内存列表移除并广播，同时安排一次后台状态复核。
    pub fn kick_device(&self, target_ip: &str) -> Result<usize, String> {
        let ip = target_ip.trim();
        if ip.is_empty() {
            return Err("目标 IP 不能为空".to_string());
        }
        let target = {
            let guard = self.inner.lock().unwrap();
            if guard.target.student_id.trim().is_empty() {
                return Err("请先保存校园网学号与密码".to_string());
            }
            guard.target.clone()
        };

        let Some(cred) = (self.cred_lookup)(&target.account_id, &target.student_id)
            .filter(|c| c.matches_account(&target.student_id))
        else {
            return Err("当前账号尚未保存密码".to_string());
        };

        match kick_ip_sessions(&cred, ip) {
            Ok(kicked_count) => {
                let updated_state = {
                    let mut guard = self.inner.lock().unwrap();
                    guard.last_attempt_mono = None;
                    if let Some(data) = guard.public.data.as_mut() {
                        data.online_devices.retain(|d| d.ip != ip);
                    }
                    guard.public.clone()
                };
                (self.broadcast)(updated_state);
                self.trigger(FetchTrigger::SessionEstablished);
                Ok(kicked_count)
            }
            Err(err) => {
                if err == PortalError::CaptchaRequired {
                    let now_unix = Local::now().timestamp();
                    let until = now_unix + CAPTCHA_COOLDOWN_SECS;
                    let mut guard = self.inner.lock().unwrap();
                    guard.captcha_until_unix = Some(until);
                    guard.last_captcha_at_unix = Some(now_unix);
                    guard.public.status = SelfServiceStatus::CaptchaCooldown;
                    guard.public.cooldown_until_unix = Some(until);
                    guard.public.message = "门户要求验证码，已静默冷却 30 分钟".to_string();
                    let st = guard.public.clone();
                    drop(guard);
                    (self.broadcast)(st);
                } else {
                    // 部分会话可能已被断开：失败时同样立即复核在线设备，避免界面停留在过期列表
                    if let Ok(mut guard) = self.inner.lock() {
                        guard.last_attempt_mono = None;
                    }
                    self.trigger(FetchTrigger::SessionEstablished);
                }
                Err(err.summary())
            }
        }
    }

    /// 按触发策略决定是否发起异步同步；返回给调用方的提示文案（手动刷新被节流时返回 Ok，不报错）。
    pub fn trigger(&self, trigger: FetchTrigger) {
        let now_unix = Local::now().timestamp();
        let now_mono = Instant::now();
        let mut guard = self.inner.lock().unwrap();

        let is_session_event = matches!(
            trigger,
            FetchTrigger::SessionEstablished | FetchTrigger::PostReconnect { .. }
        );
        if guard.in_flight {
            if is_session_event {
                guard.pending_session_sync = true;
            }
            return;
        }

        if guard.target.student_id.trim().is_empty() {
            guard.public.status = SelfServiceStatus::NoCredentials;
            guard.public.message = "请先保存校园网学号与密码".to_string();
            let state = guard.public.clone();
            drop(guard);
            (self.broadcast)(state);
            return;
        }

        let is_manual = matches!(trigger, FetchTrigger::Manual);
        let bypass_cache = !matches!(trigger, FetchTrigger::UiOpen);

        // 1. 验证码静默冷却保护
        if let Some(until) = guard.captcha_until_unix {
            if now_unix < until {
                let allow_manual_retry = is_manual
                    && guard
                        .last_captcha_at_unix
                        .is_some_and(|at| now_unix - at >= MANUAL_CAPTCHA_MIN_WAIT_SECS);
                if !allow_manual_retry {
                    let rem_mins = ((until - now_unix + 59) / 60).max(1);
                    guard.public.status = SelfServiceStatus::CaptchaCooldown;
                    guard.public.cooldown_until_unix = Some(until);
                    guard.public.message = format!("门户需验证码，冷却中（约 {rem_mins} 分钟）");
                    let state = guard.public.clone();
                    drop(guard);
                    (self.broadcast)(state);
                    return;
                }
            } else {
                guard.captcha_until_unix = None;
            }
        }

        // 2. 请求防抖：常规/手动触发遵守 15 秒节流；真实登录/注销/重连事件仅做 1 秒合并防连击，绝不被刚打开窗口时的 UiOpen 吞掉
        if let Some(last) = guard.last_attempt_mono {
            let min_gap = if is_session_event {
                Duration::from_secs(1)
            } else {
                Duration::from_secs(MANUAL_THROTTLE_SECS as u64)
            };
            if last.elapsed() < min_gap {
                return;
            }
        }

        // 3. 常规 UI 打开复用 5 分钟缓存（按学号共享）
        if !bypass_cache {
            if let Some(data) = &guard.public.data {
                if data.account_key == guard.target.account_key
                    && now_unix - data.fetched_at_unix < CACHE_TTL_SECS
                {
                    return;
                }
            }
        }

        guard.in_flight = true;
        guard.last_attempt_mono = Some(now_mono);
        guard.public.status = SelfServiceStatus::Refreshing;
        guard.public.message = "正在同步自助服务…".to_string();
        let state = guard.public.clone();
        drop(guard);

        (self.broadcast)(state);
        let _ = self.tx.send(WorkerJob::Snapshot(trigger));
    }

    /// 按需回溯同步多月历史流量账单（走同一单线程串行通道防并发触发验证码，平时不占守护进程常驻内存）。
    pub fn request_history_sync(
        &self,
        account_id: String,
        student_id: String,
        months: u8,
        force: bool,
    ) {
        let now_unix = Local::now().timestamp();
        let req = HistorySyncReq {
            account_id,
            student_id,
            months: months.clamp(1, crate::traffic_history::MAX_RETENTION_MONTHS as u8),
            force,
        };
        let mut guard = self.inner.lock().unwrap();

        if req.student_id.trim().is_empty() {
            guard.public.history_syncing = false;
            guard.public.history_message = "请先在账号管理中保存学号与密码".to_string();
            let st = guard.public.clone();
            drop(guard);
            (self.broadcast)(st);
            return;
        }

        if let Some(until) = guard.captcha_until_unix {
            if now_unix < until {
                let allow_retry = force
                    && guard
                        .last_captcha_at_unix
                        .is_some_and(|at| now_unix - at >= MANUAL_CAPTCHA_MIN_WAIT_SECS);
                if !allow_retry {
                    let rem_mins = ((until - now_unix + 59) / 60).max(1);
                    guard.public.history_syncing = false;
                    guard.public.history_message =
                        format!("门户需验证码，冷却中（约 {rem_mins} 分钟）");
                    let st = guard.public.clone();
                    drop(guard);
                    (self.broadcast)(st);
                    return;
                }
            } else {
                guard.captcha_until_unix = None;
            }
        }

        if guard.in_flight {
            guard.pending_history_sync = Some(req);
            guard.public.history_syncing = true;
            guard.public.history_message = "等待当前同步完成后拉取历史账单…".to_string();
            let st = guard.public.clone();
            drop(guard);
            (self.broadcast)(st);
            return;
        }

        guard.in_flight = true;
        guard.public.history_syncing = true;
        guard.public.history_message = "正在连接自助服务拉取历史账单…".to_string();
        let st = guard.public.clone();
        drop(guard);

        (self.broadcast)(st);
        let _ = self.tx.send(WorkerJob::HistorySync(req));
    }
}

fn run_worker_job(
    inner: &Arc<Mutex<ManagerState>>,
    cred_lookup: &CredLookup,
    broadcast: &StateBroadcast,
    initial_job: WorkerJob,
) {
    let mut next_job = Some(initial_job);
    while let Some(job) = next_job.take() {
        match job {
            WorkerJob::Snapshot(trigger) => {
                run_single_fetch(inner, cred_lookup, broadcast, trigger);
            }
            WorkerJob::HistorySync(req) => {
                run_history_backfill(inner, cred_lookup, broadcast, req);
            }
        }
        let queued = {
            let mut guard = inner.lock().unwrap();
            if guard.captcha_until_unix.is_some() {
                guard.pending_session_sync = false;
                guard.pending_history_sync = None;
                guard.public.history_syncing = false;
                guard.in_flight = false;
                None
            } else if guard.pending_session_sync && !guard.target.student_id.trim().is_empty() {
                guard.pending_session_sync = false;
                guard.in_flight = true;
                guard.last_attempt_mono = Some(Instant::now());
                guard.public.status = SelfServiceStatus::Refreshing;
                guard.public.message = "正在同步自助服务…".to_string();
                let st = guard.public.clone();
                drop(guard);
                broadcast(st);
                Some(WorkerJob::Snapshot(FetchTrigger::SessionEstablished))
            } else if let Some(hreq) = guard.pending_history_sync.take() {
                guard.in_flight = true;
                guard.public.history_syncing = true;
                guard.public.history_message = "正在连接自助服务拉取历史账单…".to_string();
                let st = guard.public.clone();
                drop(guard);
                broadcast(st);
                Some(WorkerJob::HistorySync(hreq))
            } else {
                guard.in_flight = false;
                None
            }
        };
        next_job = queued;
    }
}

fn run_single_fetch(
    inner: &Arc<Mutex<ManagerState>>,
    cred_lookup: &CredLookup,
    broadcast: &StateBroadcast,
    initial_trigger: FetchTrigger,
) {
    let mut cur_trigger = initial_trigger;
    loop {
        if matches!(cur_trigger, FetchTrigger::SessionEstablished) {
            // 留出 400ms 供 Dr.COM 网关向 172.16.4.2 同步最新 RADIUS 上/下线计费状态
            std::thread::sleep(Duration::from_millis(400));
        }

        let cur_month = Local::now().format("%Y-%m").to_string();
        let (target, mut prior_cache, cache_dir) = {
            let guard = inner.lock().unwrap();
            let cached = guard
                .bill_cache
                .get(&guard.target.account_key)
                .filter(|c| c.month == cur_month)
                .cloned();
            (guard.target.clone(), cached, guard.cache_dir.clone())
        };

        // 若从旧版升级首次尚无 `traffic_history.json` 的当月同步游标，自动退回一次全量当月扫描以补齐逐条会话时间戳
        if let (Some(pc), Some(dir)) = (&prior_cache, &cache_dir) {
            let hist_cursor_matches =
                crate::traffic_history::load_account_archive(dir, &target.account_key)
                    .and_then(|a| a.months.get(&cur_month).cloned())
                    .is_some_and(|m| {
                        m.usable_as_cursor()
                            && m.watermark_ms == pc.watermark_ms
                            && m.below_watermark_raw == pc.below_watermark_raw
                    });
            if !hist_cursor_matches {
                prior_cache = None;
            }
        }

        let Some(cred) = cred_lookup(&target.account_id, &target.student_id)
            .filter(|c| c.matches_account(&target.student_id))
        else {
            let state = {
                let mut guard = inner.lock().unwrap();
                guard.in_flight = false;
                guard.pending_session_sync = false;
                guard.public.status = SelfServiceStatus::NoCredentials;
                guard.public.message = "当前账号未保存密码".to_string();
                guard.public.clone()
            };
            broadcast(state);
            return;
        };

        struct PendingBillSave {
            dir: PathBuf,
            map: HashMap<String, AccountBillMonthCache>,
            save_month: String,
            hist_patch: Option<(String, HistoryMonthPatch)>,
        }

        let result = fetch_snapshot_with_cache(&cred, prior_cache.as_ref());
        let now_unix = Local::now().timestamp();
        let mut pending_disk_save: Option<PendingBillSave> = None;

        // 先在锁外落盘更新 `traffic_history.json`，再在锁内递增 `history_rev`，确保 UI 收到通知时文件已就绪
        let (state, maybe_log, follow_up) = 'outcome: {
            let mut guard = inner.lock().unwrap();

            // 若拉取期间用户已切换到其他学号：丢弃过期结果避免串号，并立即为新学号补拉一次（不丢切号后的同步请求）
            if guard.target.account_key != target.account_key {
                guard.pending_session_sync = false;
                guard.in_flight = true;
                guard.last_attempt_mono = Some(Instant::now());
                guard.public.status = SelfServiceStatus::Refreshing;
                guard.public.message = "正在同步自助服务…".to_string();
                break 'outcome (guard.public.clone(), None, true);
            }

            let prev_hist_syncing =
                guard.public.history_syncing || guard.pending_history_sync.is_some();
            let prev_hist_msg = guard.public.history_message.clone();
            let mut next_hist_rev = guard.public.history_rev;

            let (mut pub_state, log_msg) = match result {
                Ok((mut data, maybe_updated_cache, maybe_hist_patch)) => {
                    guard.captcha_until_unix = None;
                    guard.last_captcha_at_unix = None;
                    if let Some(updated_cache) = maybe_updated_cache {
                        let save_month = updated_cache.month.clone();
                        guard
                            .bill_cache
                            .insert(data.account_key.clone(), updated_cache);
                        if let Some(dir) = &guard.cache_dir {
                            if maybe_hist_patch.is_some() {
                                next_hist_rev = next_hist_rev.wrapping_add(1);
                            }
                            pending_disk_save = Some(PendingBillSave {
                                dir: dir.clone(),
                                map: guard.bill_cache.clone(),
                                save_month,
                                hist_patch: maybe_hist_patch.map(|p| (data.account_key.clone(), p)),
                            });
                        }
                    } else if !data.ip_usage_ready {
                        if let Some(prev_usage) = guard
                            .public
                            .data
                            .as_ref()
                            .filter(|p| p.account_key == data.account_key && p.ip_usage_ready)
                            .map(|p| p.ip_usage.clone())
                            .or_else(|| prior_cache.as_ref().map(|c| c.latest_total_usage.clone()))
                        {
                            data.ip_usage = prev_usage;
                            data.ip_usage_ready = true;
                        }
                    }
                    let log_msg = build_trigger_diagnosis(&cur_trigger, &target.carrier, &data);
                    guard.public = SelfServiceState {
                        status: SelfServiceStatus::Ready,
                        message: String::new(),
                        cooldown_until_unix: None,
                        data: Some(data),
                        history_syncing: prev_hist_syncing,
                        history_message: prev_hist_msg,
                        history_rev: next_hist_rev,
                    };
                    (guard.public.clone(), log_msg)
                }
                Err(err) => {
                    let status = err.status();
                    let mut msg = err.summary();
                    if err == PortalError::CaptchaRequired {
                        let until = now_unix + CAPTCHA_COOLDOWN_SECS;
                        guard.captcha_until_unix = Some(until);
                        guard.last_captcha_at_unix = Some(now_unix);
                        guard.public.cooldown_until_unix = Some(until);
                        msg = "门户要求验证码，已静默冷却 30 分钟".to_string();
                    }
                    guard.public.status = status;
                    guard.public.message = msg.clone();
                    let should_log_warn = matches!(cur_trigger, FetchTrigger::Manual)
                        || matches!(
                            err,
                            PortalError::CaptchaRequired
                                | PortalError::AuthFailed(_)
                                | PortalError::UnsupportedPassword
                        );
                    let log_msg = if should_log_warn {
                        Some((true, format!("[SELF_SERVICE] {msg}")))
                    } else {
                        None
                    };
                    (guard.public.clone(), log_msg)
                }
            };

            let should_follow_up = guard.pending_session_sync
                && guard.captcha_until_unix.is_none()
                && !guard.target.student_id.trim().is_empty();
            guard.pending_session_sync = false;
            if should_follow_up {
                guard.in_flight = true;
                guard.last_attempt_mono = Some(Instant::now());
                guard.public.status = SelfServiceStatus::Refreshing;
                guard.public.message = "正在同步自助服务…".to_string();
                pub_state = guard.public.clone();
            } else if guard.pending_history_sync.is_none() {
                guard.in_flight = false;
            }
            (pub_state, log_msg, should_follow_up)
        };

        if let Some(save) = pending_disk_save {
            save_bill_cache(&save.dir, &save.map, &save.save_month);
            if let Some((acct_key, patch)) = save.hist_patch {
                let mut arch = crate::traffic_history::load_account_archive(&save.dir, &acct_key)
                    .unwrap_or_else(|| {
                        crate::traffic_history::AccountTrafficArchive::new(&acct_key)
                    });
                arch.merge_month_sessions(
                    patch.year,
                    patch.month,
                    patch.replace_month_range,
                    &patch.sessions,
                    patch.month_state,
                    now_unix,
                );
                let _ = crate::traffic_history::upsert_account_archive(&save.dir, arch);
            }
        }
        if let Some((is_warn, line)) = maybe_log {
            if is_warn {
                logging::warn(&line);
            } else {
                logging::info(&line);
            }
        }
        broadcast(state);

        if follow_up {
            cur_trigger = FetchTrigger::SessionEstablished;
        } else {
            break;
        }
    }
}

/// 单会话按月回溯同步历史流量明细（已封存的历史月份自动跳过，不重复拉取）。
fn run_history_backfill(
    inner: &Arc<Mutex<ManagerState>>,
    cred_lookup: &CredLookup,
    broadcast: &StateBroadcast,
    req: HistorySyncReq,
) {
    let Some(cache_dir) = inner.lock().ok().and_then(|g| g.cache_dir.clone()) else {
        finish_history_sync(inner, broadcast, "未配置本地数据目录，无法保存历史统计");
        return;
    };
    let acct_key = account_fingerprint(&req.student_id);
    if acct_key.is_empty() {
        finish_history_sync(inner, broadcast, "学号为空，无法同步历史账单");
        return;
    }

    let now = Local::now();
    let now_unix = now.timestamp();
    let cur_y = now.year();
    let cur_m = now.month();
    let mut arch = crate::traffic_history::load_account_archive(&cache_dir, &acct_key)
        .unwrap_or_else(|| crate::traffic_history::AccountTrafficArchive::new(&acct_key));

    let span = (req.months as usize).clamp(1, crate::traffic_history::MAX_RETENTION_MONTHS);
    let mut target_months: Vec<(i32, u32)> = Vec::new();
    for offset in 0..span {
        let (y, m) = crate::traffic_history::shift_year_month(cur_y, cur_m, -(offset as i32));
        let ym = format!("{y:04}-{m:02}");
        let need_fetch = if offset == 0 {
            req.force
                || arch
                    .months
                    .get(&ym)
                    .is_none_or(|st| now_unix - st.synced_at_unix >= 60)
        } else if offset == 1 {
            req.force || !arch.months.get(&ym).is_some_and(|st| st.sealed)
        } else {
            !arch.months.get(&ym).is_some_and(|st| st.sealed)
        };
        if need_fetch {
            target_months.push((y, m));
        }
    }

    if target_months.is_empty() {
        finish_history_sync(inner, broadcast, "");
        return;
    }

    let Some(cred) = cred_lookup(&req.account_id, &req.student_id)
        .filter(|c| c.matches_account(&req.student_id))
    else {
        finish_history_sync(inner, broadcast, "该账号尚未保存密码，请先在账号管理中补充");
        return;
    };

    let agent = http::no_redirect_agent(8);
    if let Err(err) = login_handshake_only(&agent, &cred) {
        handle_history_portal_error(inner, broadcast, err);
        return;
    }
    let online_devices = fetch_online_devices(&agent).unwrap_or_default();
    if let Ok(resp) = agent.get(ONLINE_LOG_PAGE).set("Referer", DASHBOARD).call() {
        http::drain_small_body(resp);
    }

    let total_steps = target_months.len();
    let mut synced_any = false;

    for (idx, &(y, m)) in target_months.iter().enumerate() {
        {
            let mut guard = inner.lock().unwrap();
            guard.public.history_syncing = true;
            guard.public.history_message =
                format!("正在同步 {y:04}-{m:02} 账单（{}/{total_steps}）…", idx + 1);
            let st = guard.public.clone();
            drop(guard);
            broadcast(st);
        }

        if idx > 0 {
            std::thread::sleep(Duration::from_millis(80));
        }

        let start_str = format!("{y:04}-{m:02}-01");
        let is_current_month = y == cur_y && m == cur_m;
        let end_str = if is_current_month {
            now.format("%Y-%m-%d").to_string()
        } else {
            format!(
                "{y:04}-{m:02}-{:02}",
                crate::traffic_history::days_in_month(y, m)
            )
        };

        let pages = match fetch_online_log_pages(
            &agent,
            ONLINE_LOG_PAGE,
            ONLINE_LOG_API,
            &start_str,
            &end_str,
            None,
        ) {
            Ok(p) => p,
            Err(err @ (PortalError::CaptchaRequired | PortalError::AuthFailed(_))) => {
                handle_history_portal_error(inner, broadcast, err);
                return;
            }
            Err(err) => {
                if synced_any && !is_current_month {
                    logging::info(&format!(
                        "[SELF_SERVICE] 历史月份 {y:04}-{m:02} 未返回数据（{}），停止继续向前翻查",
                        err.summary()
                    ));
                    break;
                }
                handle_history_portal_error(inner, broadcast, err);
                return;
            }
        };

        let step_now_unix = Local::now().timestamp();
        let sessions = collect_unique_sessions(&pages.rows, None);

        let sealed = if is_current_month {
            false
        } else if let Some((_, month_end_unix)) =
            crate::traffic_history::local_month_bounds_unix(y, m)
        {
            let grace_ok = step_now_unix >= month_end_unix + 12 * 3600;
            let no_active_spill = online_devices.iter().all(|d| {
                d.login_unix
                    .is_some_and(|ts| ts >= month_end_unix + ONLINE_OPEN_SKEW_SECS)
            });
            let all_closed = pages.bad_rows == 0
                && pages.rows.iter().all(|r| {
                    r.session
                        .as_ref()
                        .is_none_or(|s| s.logout_unix_ms.is_some())
                });
            grace_ok && no_active_spill && all_closed
        } else {
            false
        };

        let month_state = if is_current_month {
            let ym_str = format!("{y:04}-{m:02}");
            merge_incremental_online_log(
                pages.rows,
                pages.expected_total,
                pages.bad_rows,
                &ym_str,
                &acct_key,
                step_now_unix,
                &online_devices,
                None,
            )
            .map(|(_, _, c)| crate::traffic_history::ArchivedMonthState {
                sealed: false,
                synced_at_unix: step_now_unix,
                cursor_valid: c.cache_version == BILL_CACHE_VERSION,
                watermark_ms: c.watermark_ms,
                watermark_sigs: c.watermark_sigs,
                below_watermark_raw: c.below_watermark_raw,
            })
            .unwrap_or(crate::traffic_history::ArchivedMonthState {
                sealed: false,
                synced_at_unix: step_now_unix,
                ..Default::default()
            })
        } else {
            crate::traffic_history::ArchivedMonthState {
                sealed,
                synced_at_unix: step_now_unix,
                ..Default::default()
            }
        };

        arch.merge_month_sessions(y, m, true, &sessions, month_state, step_now_unix);
        let _ = crate::traffic_history::upsert_account_archive(&cache_dir, arch.clone());
        synced_any = true;

        {
            let mut guard = inner.lock().unwrap();
            guard.public.history_rev = guard.public.history_rev.wrapping_add(1);
            let st = guard.public.clone();
            drop(guard);
            broadcast(st);
        }
    }

    finish_history_sync(inner, broadcast, "");
}

fn finish_history_sync(inner: &Arc<Mutex<ManagerState>>, broadcast: &StateBroadcast, msg: &str) {
    let st = {
        let mut guard = inner.lock().unwrap();
        guard.public.history_syncing = false;
        guard.public.history_message = msg.to_string();
        guard.public.history_rev = guard.public.history_rev.wrapping_add(1);
        guard.public.clone()
    };
    broadcast(st);
}

fn handle_history_portal_error(
    inner: &Arc<Mutex<ManagerState>>,
    broadcast: &StateBroadcast,
    err: PortalError,
) {
    let now_unix = Local::now().timestamp();
    let st = {
        let mut guard = inner.lock().unwrap();
        let mut msg = err.summary();
        if err == PortalError::CaptchaRequired {
            let until = now_unix + CAPTCHA_COOLDOWN_SECS;
            guard.captcha_until_unix = Some(until);
            guard.last_captcha_at_unix = Some(now_unix);
            guard.public.cooldown_until_unix = Some(until);
            guard.public.status = SelfServiceStatus::CaptchaCooldown;
            msg = "门户要求验证码，已静默冷却 30 分钟".to_string();
            guard.public.message = msg.clone();
        }
        guard.public.history_syncing = false;
        guard.public.history_message = msg.clone();
        logging::warn(&format!("[SELF_SERVICE] 同步历史流量账单未完成：{msg}"));
        guard.public.clone()
    };
    broadcast(st);
}

/// 根据触发场景（重连后复核 / 离线被拒诊断）生成严谨、不误报的多端归因日志。
fn build_trigger_diagnosis(
    trigger: &FetchTrigger,
    carrier: &str,
    data: &SelfServiceData,
) -> Option<(bool, String)> {
    let count = data.online_devices.len();
    let cap_str = data
        .max_online_devices
        .map(|m| format!("{count}/{m}"))
        .unwrap_or_else(|| format!("{count}"));

    match trigger {
        FetchTrigger::UiOpen | FetchTrigger::Manual | FetchTrigger::SessionEstablished => None,
        FetchTrigger::PostReconnect {
            dropped_at_unix,
            local_campus_ip,
        } => {
            let others: Vec<&OnlineDevice> = data
                .online_devices
                .iter()
                .filter(|d| !local_campus_ip.is_empty() && d.ip != *local_campus_ip)
                .collect();
            let near_drop = others.iter().find(|d| {
                d.login_unix
                    .is_some_and(|ts| (ts - dropped_at_unix).abs() <= 120)
            });
            let at_limit = data
                .max_online_devices
                .is_some_and(|max| count >= max as usize);

            if let Some(peer) = near_drop {
                Some((
                    true,
                    format!(
                        "[SELF_SERVICE] 断联复核：检测到其他终端（{}）同期上线，疑似触发并发挤线（当前 {} 台在线）",
                        peer.ip, cap_str
                    ),
                ))
            } else if at_limit && !others.is_empty() {
                let ips: Vec<&str> = others.iter().map(|d| d.ip.as_str()).collect();
                Some((
                    true,
                    format!(
                        "[SELF_SERVICE] 断联复核：在线终端已达上限（{} 台，其他终端：{}）",
                        cap_str,
                        ips.join("、")
                    ),
                ))
            } else {
                Some((
                    false,
                    format!(
                        "[SELF_SERVICE] 断联复核：当前 {} 台在线，未见并发挤线（多为网关会话超时）",
                        cap_str
                    ),
                ))
            }
        }
        FetchTrigger::LoginRejected { local_campus_ip } => {
            if carrier == "0" && data.traffic.campus_remaining_mb <= 0.1 {
                return Some((
                    true,
                    "[SELF_SERVICE] 离线诊断：校园网套餐剩余流量已用尽（0 MB），请切换运营商出口或充值".to_string(),
                ));
            }
            let others: Vec<&str> = data
                .online_devices
                .iter()
                .filter(|d| local_campus_ip.is_empty() || d.ip != *local_campus_ip)
                .map(|d| d.ip.as_str())
                .collect();
            let at_limit = data
                .max_online_devices
                .is_some_and(|max| count >= max as usize);

            if at_limit && !others.is_empty() {
                Some((
                    true,
                    format!(
                        "[SELF_SERVICE] 离线诊断：在线终端已满（{} 台），占线 IP：{}",
                        cap_str,
                        others.join("、")
                    ),
                ))
            } else if !others.is_empty() {
                Some((
                    true,
                    format!(
                        "[SELF_SERVICE] 离线诊断：当前另有 {} 台终端在线（{}），请核对密码、运营商出口或并发上限",
                        others.len(),
                        others.join("、")
                    ),
                ))
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_dashboard_accepts_the_limit_and_reports_one_extra_byte() {
        use std::io::Write;
        for extra in [0, 1] {
            let (base, server) = http::mock::serve(move |stream| {
                let mut body = br#"<script>(function(){})({"useFlow":1,"leftFlow":8,"userGroup":{"ipMaxCount":3}});</script>"#.to_vec();
                body.resize(PAGE_BODY_LIMIT + extra, b' ');
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(&body).unwrap();
                let _ = stream.write_all(b"\r\n0\r\n\r\n");
            });
            let result = get_page(&http::no_redirect_agent(5), &base, "读取账户首页");
            if extra == 0 {
                let (traffic, devices) = parse_dashboard_account(&result.unwrap()).unwrap();
                assert_eq!((traffic.campus_remaining_mb, devices), (8.0, Some(3)));
            } else {
                let err = optional_page(result).unwrap_err();
                assert_eq!(err.status(), SelfServiceStatus::Unreachable);
                assert_eq!(err.summary(), "读取账户首页：响应正文超过 524288 字节上限");
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn parse_login_page_extracts_checkcode_and_detects_captcha() {
        let valid_html = r#"
        <html><body>
          <form method="post" action="/Self/login/verify">
            <input type="hidden" name="checkcode" value="abc-999" />
            <div id="randomDiv" class="form-group hide"></div>
          </form>
          <script>var md5 = true;</script>
        </body></html>"#;
        assert_eq!(parse_login_page(valid_html).unwrap(), "abc-999");

        let captcha_html = valid_html.replace("class=\"form-group hide\"", "class=\"form-group\"");
        assert_eq!(
            parse_login_page(&captcha_html),
            Err(PortalError::CaptchaRequired)
        );
    }

    #[test]
    fn verify_failure_page_translates_redirect_back_to_login_and_error_tip() {
        let wrong_pwd_html = r##"
        <html><body>
          <div id="errorTip"></div>
          <div id="randomDiv" class="form-group hide"></div>
          <script>
            (function (tip) {
              if (tip) { $(tip).appendTo("#errorTip"); }
            })('账号或密码错误');
          </script>
        </body></html>"##;
        let err = classify_verify_failure_page(wrong_pwd_html);
        assert_eq!(err.status(), SelfServiceStatus::AuthFailed);
        assert!(err.summary().contains("账号或密码错误"));
        assert!(err.summary().contains("核对"));

        let blank_tip_html = wrong_pwd_html.replace("'账号或密码错误'", "''");
        let err2 = classify_verify_failure_page(&blank_tip_html);
        assert_eq!(err2.status(), SelfServiceStatus::AuthFailed);
        assert!(err2.summary().contains("学号或密码错误"));

        assert!(is_login_page_destination(VERIFY, "/Self/login/?302=LI"));
        assert!(is_login_page_destination(
            VERIFY,
            "http://172.16.4.2/Self/login;jsessionid=ABCDEF?302=LI"
        ));
        assert!(!is_login_page_destination(VERIFY, "/Self/dashboard"));
    }

    #[test]
    fn parse_dashboard_account_extracts_whitelist_fields_only() {
        let html = r#"<script>(function (account) {
            showAccount(account);
        })({
            "useFlow": 535.203,
            "leftFlow": 553035.463,
            "internetDownFlow": 285092.923,
            "internetUpFlow": 79914.447,
            "userPassword": "fake-secret-never-read",
            "userGroup": {
                "ipMaxCount": 3,
                "userGroupName": "硕士-计算机|um|ul|",
                "userGroupDescription": "每月免费30G"
            }
        });</script>"#;
        let (traffic, max_online) = parse_dashboard_account(html).unwrap();
        assert!((traffic.campus_used_mb - 535.203).abs() < 0.001);
        assert!((traffic.campus_remaining_mb - 553035.463).abs() < 0.001);
        assert!((traffic.month_down_mb - 285092.923).abs() < 0.001);
        assert!((traffic.month_up_mb - 79914.447).abs() < 0.001);
        assert_eq!(traffic.user_group_name, "硕士-计算机");
        assert_eq!(traffic.plan_description, "每月免费30G");
        assert_eq!(max_online, Some(3));
    }

    #[test]
    fn parse_month_online_log_computes_real_duration_and_carrier_traffic() {
        let body = r#"{
            "total": 236,
            "summary": {
                "COU": 236,
                "INTERNETDOWNFLOW": 285803.96,
                "INTERNETUPFLOW": 80081.606
            },
            "rows": [
                {
                    "loginTime": 1795295793000,
                    "logoutTime": 1795295960000,
                    "userIp": "192.0.2.10",
                    "time": 1,
                    "flow": 0.848,
                    "internetDownFlow": 8.486,
                    "internetUpFlow": 2.72
                },
                {
                    "loginTime": 1795295966000,
                    "logoutTime": 1795297915000,
                    "userIp": "192.0.2.10",
                    "time": 0,
                    "flow": 0,
                    "internetDownFlow": 123.59,
                    "internetUpFlow": 163.191
                },
                {
                    "loginTime": 1795298000000,
                    "logoutTime": null,
                    "userIp": "192.0.2.99",
                    "time": null,
                    "flow": null,
                    "internetDownFlow": null,
                    "internetUpFlow": null
                }
            ]
        }"#;
        let (sessions, usage, down, up, count) = parse_month_online_log(body).unwrap();
        assert_eq!(count, Some(236));
        assert!((down.unwrap() - 285803.96).abs() < 0.01);
        assert!((up.unwrap() - 80081.606).abs() < 0.01);
        assert_eq!(sessions.len(), 3);
        // 按上线时间倒序排列（第 0 条为刚登录尚未结算的 null 行，第 1 条为上一条已结算行）
        assert_eq!(sessions[0].login_unix_ms, 1795298000000);
        assert_eq!(sessions[0].actual_total_mb(), 0.0);
        assert_eq!(sessions[1].login_unix_ms, 1795295966000);
        assert_eq!(sessions[1].duration_secs, 1949);
        assert!((sessions[1].actual_total_mb() - 286.781).abs() < 0.01);
        // 按终端 IP 汇总本月流量消耗与次数（按流量降序排列，第 0 项为 192.0.2.10）
        assert_eq!(usage.len(), 2);
        assert_eq!(usage[0].ip, "192.0.2.10");
        assert_eq!(usage[0].session_count, 2);
        assert_eq!(usage[0].total_duration_secs, 167 + 1949);
        assert!((usage[0].total_mb() - (11.206 + 286.781)).abs() < 0.01);
    }

    #[test]
    fn diagnosis_respects_multi_carrier_and_detects_real_conflicts() {
        let mut data = SelfServiceData {
            account_key: "k".into(),
            traffic: SelfServiceTraffic {
                campus_remaining_mb: 0.0,
                ..Default::default()
            },
            max_online_devices: Some(3),
            online_devices: vec![
                OnlineDevice {
                    ip: "192.0.2.1".into(),
                    login_time: "2026-11-22 05:00:00".into(),
                    login_unix: Some(1_000),
                    terminal_type: "PC".into(),
                    use_time_secs: Some(600),
                    campus_flow_kb: 0,
                },
                OnlineDevice {
                    ip: "192.0.2.2".into(),
                    login_time: "2026-11-22 04:00:00".into(),
                    login_unix: Some(500),
                    terminal_type: "手机".into(),
                    use_time_secs: Some(1100),
                    campus_flow_kb: 0,
                },
            ],
            recent_sessions: Vec::new(),
            ip_usage: Vec::new(),
            ip_usage_ready: false,
            fetched_at_unix: 1_600,
            cached_at_unix: None,
        };

        // 1. 仅 2/3 台且对方早已上线 -> 复核不误判为挤线
        let (_, msg) = build_trigger_diagnosis(
            &FetchTrigger::PostReconnect {
                dropped_at_unix: 1_550,
                local_campus_ip: "192.0.2.1".into(),
            },
            "2",
            &data,
        )
        .unwrap();
        assert!(msg.contains("未见并发挤线"));

        // 2. 校园网出口且剩余流量 0 -> 离线诊断精准报流量耗尽
        let (warn, msg) = build_trigger_diagnosis(
            &FetchTrigger::LoginRejected {
                local_campus_ip: "192.0.2.1".into(),
            },
            "0",
            &data,
        )
        .unwrap();
        assert!(warn && msg.contains("流量已用尽"));

        // 3. 满 3/3 且被拒登 -> 精准列出占线 IP
        data.online_devices.push(OnlineDevice {
            ip: "192.0.2.3".into(),
            login_time: "2026-11-22 05:50:00".into(),
            login_unix: Some(1_540),
            terminal_type: "PC".into(),
            use_time_secs: Some(60),
            campus_flow_kb: 0,
        });
        let (warn, msg) = build_trigger_diagnosis(
            &FetchTrigger::LoginRejected {
                local_campus_ip: "192.0.2.9".into(),
            },
            "2",
            &data,
        )
        .unwrap();
        assert!(warn && msg.contains("在线终端已满") && msg.contains("192.0.2.3"));
    }

    #[test]
    fn account_fingerprint_is_salted_hmac_and_never_contains_the_student_id() {
        // RFC 2104 HMAC-MD5 官方测试向量
        assert_eq!(
            crate::credentials::hmac_md5_hex(&[0x0b; 16], b"Hi There"),
            "9294727a3638bb1c13f48ef8158bfc9d"
        );
        assert_eq!(
            crate::credentials::hmac_md5_hex(b"Jefe", b"what do ya want for nothing?"),
            "750c783e6ab0b503eaa86e310a5db738"
        );
        let a = account_fingerprint("2024010615");
        assert_eq!(a.len(), 32);
        assert_eq!(a, account_fingerprint(" 2024010615@unicom "));
        assert_ne!(a, account_fingerprint("2024010616"));
        assert!(!a.contains("2024010615"));
        assert_eq!(account_fingerprint("  "), "");
    }

    #[test]
    fn terminal_type_shrinks_to_two_chars_and_duplicate_bras_ips_merge() {
        assert_eq!(normalize_terminal_type(Some("#移动终端")), "手机");
        assert_eq!(normalize_terminal_type(Some("#PC")), "PC");
        assert_eq!(normalize_terminal_type(Some("#平板电脑")), "平板");
        assert_eq!(normalize_terminal_type(Some("自定义超长设备")), "自定");
        assert_eq!(normalize_terminal_type(None), "终端");

        let raw_json = r##"[
            {"ip":"172.18.134.16","loginTime":"2026-11-22 20:57:42","terminalType":"#移动终端","useTime":"636","downFlow":"0","upFlow":"0","sessionId":"10001","mac":"aa-bb-cc-dd-ee-01"},
            {"ip":"172.18.116.13","loginTime":"2026-11-22 20:56:01","terminalType":"#PC","useTime":"738","downFlow":"89","upFlow":"0","sessionId":"10002","mac":"aa-bb-cc-dd-ee-02"},
            {"ip":"172.18.116.13","loginTime":"2026-11-22 20:56:01","terminalType":"#PC","useTime":"737","downFlow":"89","upFlow":"0","sessionId":"998","mac":"aa-bb-cc-dd-ee-02"}
        ]"##;
        let raw: Vec<RawOnlineSession> = serde_json::from_str(raw_json).unwrap();
        let merged = dedup_online_sessions(raw);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].terminal_type, "手机");
        assert_eq!(merged[1].ip, "172.18.116.13");
        assert_eq!(merged[1].use_time_secs, Some(738));
        assert_eq!(merged[1].campus_flow_kb, 89);
    }

    #[test]
    fn kick_ip_sessions_calls_tooffline_for_all_sessions_of_target_ip() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");

        let server = std::thread::spawn(move || {
            let mut kicked_reqs = Vec::new();
            let mut s1_alive = true;
            let mut s2_alive = true;
            let mut s2_attempts = 0usize;

            loop {
                let (mut stream, _) = listener.accept().unwrap();
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    if let Some(hdr_end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let body_start = hdr_end + 4;
                        let hdr_str = String::from_utf8_lossy(&data[..hdr_end]);
                        let content_len = hdr_str
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        if data.len() >= body_start + content_len {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&data).to_string();
                let first_line = req.lines().next().unwrap_or("");
                let mut finish_after_reply = false;
                let resp = if first_line.starts_with("GET /Self/ ") {
                    "HTTP/1.1 302 Found\r\nLocation: /Self/dashboard\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        .to_string()
                } else if first_line.starts_with("GET /Self/dashboard ") {
                    "HTTP/1.1 302 Found\r\nLocation: /Self/login/?302=LI\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        .to_string()
                } else if first_line.starts_with("GET /Self/login/?302=LI ") {
                    let body = r#"<html><body><form method="post" action="/Self/login/verify"><input type="hidden" name="checkcode" value="4321"/><div id="randomDiv" class="form-group hide"></div></form><script>var md5 = true;</script></body></html>"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                } else if first_line.starts_with("GET /Self/login/randomCode") {
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nOK"
                        .to_string()
                } else if first_line.starts_with("POST /Self/login/verify ") {
                    "HTTP/1.1 302 Found\r\nLocation: /Self/dashboard\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        .to_string()
                } else if first_line.starts_with("GET /Self/dashboard/getOnlineList ") {
                    let mut items = Vec::new();
                    if s1_alive {
                        items.push(r##"{"ip":"172.18.116.13","loginTime":"2026-11-22 20:56:01","terminalType":"#PC","sessionId":"S1","mac":"AA-BB-CC-11-22-33"}"##);
                    }
                    if s2_alive {
                        items.push(r##"{"ip":"172.18.116.13","loginTime":"2026-11-22 20:56:01","terminalType":"#PC","sessionId":"S2","mac":"AA-BB-CC-11-22-33"}"##);
                    }
                    if items.is_empty() {
                        finish_after_reply = true;
                    }
                    let body = format!("[{}]", items.join(","));
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                } else if first_line.starts_with("GET /Self/dashboard/tooffline?") {
                    kicked_reqs.push(first_line.to_string());
                    // 模拟双 BRAS 第二条会话在首轮 CoA 时未能立刻释放、需第二轮复核补踢的真实场景
                    let ok = if first_line.contains("sessionid=S1") {
                        s1_alive = false;
                        true
                    } else if first_line.contains("sessionid=S2") {
                        s2_attempts += 1;
                        if s2_attempts >= 2 {
                            s2_alive = false;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    let body = if ok {
                        r#"{"success":true}"#
                    } else {
                        r#"{"success":false}"#
                    };
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        .to_string()
                };
                stream.write_all(resp.as_bytes()).unwrap();
                let _ = stream.flush();
                if finish_after_reply {
                    break;
                }
            }
            kicked_reqs
        });

        let cred = StoredCredential {
            username: "20240001".into(),
            password: "secret".into(),
        };
        let count = kick_ip_sessions_with_base(&origin, &cred, "172.18.116.13").unwrap();
        let reqs = server.join().unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            reqs.len(),
            3,
            "S1 + failed S2 in round 1, then S2 in round 2"
        );
        assert!(reqs[0].contains("sessionid=S1&ip=172.18.116.13&mac=AABBCC112233"));
        assert!(reqs[1].contains("sessionid=S2&ip=172.18.116.13&mac=AABBCC112233"));
        assert!(reqs[2].contains("sessionid=S2&ip=172.18.116.13&mac=AABBCC112233"));
    }

    #[test]
    fn sync_after_auth_change_optimistically_removes_ip_and_latches_when_in_flight() {
        let broadcasts: Arc<Mutex<Vec<SelfServiceState>>> = Arc::new(Mutex::new(Vec::new()));
        let b_clone = Arc::clone(&broadcasts);
        let mgr = SelfServiceManager::new(
            "acc-1".into(),
            "20240001".into(),
            "2".into(),
            Arc::new(|_, _| None),
            Arc::new(move |st| {
                b_clone.lock().unwrap().push(st);
            }),
        );

        // 模拟刚打开窗口时已有缓存且处于 15s 防抖窗口 + 正在后台请求中
        {
            let mut g = mgr.inner.lock().unwrap();
            g.in_flight = true;
            g.last_attempt_mono = Some(Instant::now());
            g.public = SelfServiceState {
                status: SelfServiceStatus::Ready,
                message: String::new(),
                cooldown_until_unix: None,
                data: Some(SelfServiceData {
                    account_key: account_fingerprint("20240001"),
                    online_devices: vec![
                        OnlineDevice {
                            ip: "172.18.116.13".into(),
                            login_time: "2026-11-28 15:00:00".into(),
                            login_unix: Some(1_000),
                            terminal_type: "PC".into(),
                            use_time_secs: Some(60),
                            campus_flow_kb: 0,
                        },
                        OnlineDevice {
                            ip: "172.18.121.35".into(),
                            login_time: "2026-11-28 15:01:00".into(),
                            login_unix: Some(1_060),
                            terminal_type: "PC".into(),
                            use_time_secs: Some(30),
                            campus_flow_kb: 0,
                        },
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            };
        }

        mgr.sync_after_auth_change(Some("172.18.116.13"));

        let g = mgr.inner.lock().unwrap();
        assert!(g.pending_session_sync);
        assert!(g.last_attempt_mono.is_none());
        let devs = &g.public.data.as_ref().unwrap().online_devices;
        assert_eq!(devs.len(), 1);
        assert_eq!(devs[0].ip, "172.18.121.35");
        drop(g);

        let history = broadcasts.lock().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(
            history[0].data.as_ref().unwrap().online_devices.len(),
            1,
            "注销后应立即广播剔除目标 IP 后的在线设备列表"
        );
    }

    #[test]
    fn incremental_online_log_stops_at_page_one_and_holds_watermark_below_active_device() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 构造共享状态：模拟 250 条跨 3 页的历史明细 + 后续增量追加与长在线终端下线补录
        let shared_rows: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let base_sec: i64 = 1_795_000_000;
        {
            let mut rows = shared_rows.lock().unwrap();
            for i in 0..250i64 {
                let login_sec = base_sec + i * 600; // 每 10 分钟一条
                let ip = match i % 3 {
                    0 => "172.18.116.13",
                    1 => "172.18.121.35",
                    _ => "172.18.118.42",
                };
                rows.push(serde_json::json!({
                    "loginTime": login_sec * 1000,
                    "logoutTime": (login_sec + 300) * 1000,
                    "userIp": ip,
                    "time": 5,
                    "flow": 0,
                    "internetDownFlow": 10.0,
                    "internetUpFlow": 2.5
                }));
            }
        }

        let api_hits = Arc::new(AtomicUsize::new(0));
        let stop_server = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let page_url = format!("{origin}/Self/bill/userOnlineLog");
        let api_url = format!("{origin}/Self/bill/getUserOnlineLog");
        let dash_url = format!("{origin}/Self/dashboard");

        let rows_srv = Arc::clone(&shared_rows);
        let hits_srv = Arc::clone(&api_hits);
        let stop_srv = Arc::clone(&stop_server);
        let server = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                if stop_srv.load(Ordering::Relaxed) {
                    break;
                }
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let resp = if first_line.starts_with("GET /Self/bill/userOnlineLog ") {
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nOK"
                        .to_string()
                } else if let Some(rest) =
                    first_line.strip_prefix("GET /Self/bill/getUserOnlineLog?")
                {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let query = rest.split_whitespace().next().unwrap_or("");
                    let mut offset = 0usize;
                    let mut limit = 10usize;
                    for kv in query.split('&') {
                        if let Some((k, v)) = kv.split_once('=') {
                            if k == "offset" {
                                offset = v.parse().unwrap_or(0);
                            } else if k == "limit" {
                                limit = v.parse().unwrap_or(10);
                            }
                        }
                    }
                    // 模拟真实中兴门户：仅支持 limit <= 100
                    if limit > 100 {
                        limit = 10;
                    }
                    let mut snapshot = rows_srv.lock().unwrap().clone();
                    snapshot.sort_by_key(|v| {
                        std::cmp::Reverse(v.get("loginTime").and_then(|t| t.as_i64()).unwrap_or(0))
                    });
                    let total = snapshot.len();
                    let total_down: f64 = snapshot
                        .iter()
                        .filter_map(|r| r.get("internetDownFlow").and_then(|x| x.as_f64()))
                        .sum();
                    let total_up: f64 = snapshot
                        .iter()
                        .filter_map(|r| r.get("internetUpFlow").and_then(|x| x.as_f64()))
                        .sum();
                    let slice: Vec<Value> = snapshot.into_iter().skip(offset).take(limit).collect();
                    let payload = serde_json::json!({
                        "total": total,
                        "summary": {
                            "COU": total,
                            "INTERNETDOWNFLOW": total_down,
                            "INTERNETUPFLOW": total_up
                        },
                        "rows": slice
                    });
                    let body = payload.to_string();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                        .to_string()
                };
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let agent = http::no_redirect_agent(5);
        // 设定固定基准时间（落在第 250 条记录之后 1 小时）
        let fake_now = Local
            .timestamp_opt(base_sec + 255 * 600, 0)
            .single()
            .unwrap();
        let acct_key = account_fingerprint("20240099");

        // 模拟一台宿主机 PC 在第 240 条记录时刻（base_sec + 240 * 600）上线且当前仍在线（尚未进入 getUserOnlineLog）
        let active_pc_login_sec = base_sec + 240 * 600;
        let online_with_pc = vec![OnlineDevice {
            ip: "172.16.24.195".into(),
            login_time: "2026-11-28 08:00:00".into(),
            login_unix: Some(active_pc_login_sec),
            terminal_type: "PC".into(),
            use_time_secs: Some(3600),
            campus_flow_kb: 0,
        }];

        // 1. 首次冷同步：应完整拉取 3 页（250 条），且水位线严格停留在在线 PC 上线时间之前！
        api_hits.store(0, Ordering::SeqCst);
        let (_, usage1, _, _, count1, cache1) = fetch_month_online_log_incremental(
            &agent,
            &page_url,
            &api_url,
            &dash_url,
            fake_now,
            &acct_key,
            &online_with_pc,
            None,
        )
        .unwrap();
        assert_eq!(api_hits.load(Ordering::SeqCst), 3, "首轮全量应拉取 3 页");
        assert_eq!(count1, Some(250));
        let sum1: f64 = usage1.iter().map(|u| u.total_mb()).sum();
        assert!((sum1 - 250.0 * 12.5).abs() < 0.01);
        assert!(
            cache1.watermark_ms < active_pc_login_sec * 1000,
            "水位线必须保持在当前在线终端上线时刻之前"
        );
        assert_eq!(cache1.archived_session_count, 240);

        // 2. 第二轮增量同步：两台服务器新产生 2 条会话（共 252 条），仅需请求第 1 页即可精准合并！
        {
            let mut rows = shared_rows.lock().unwrap();
            rows.push(serde_json::json!({
                "loginTime": (base_sec + 251 * 600) * 1000,
                "logoutTime": (base_sec + 251 * 600 + 180) * 1000,
                "userIp": "172.18.116.13",
                "time": 3,
                "flow": 0,
                "internetDownFlow": 200.0,
                "internetUpFlow": 50.0
            }));
            rows.push(serde_json::json!({
                "loginTime": (base_sec + 252 * 600) * 1000,
                "logoutTime": (base_sec + 252 * 600 + 120) * 1000,
                "userIp": "172.18.121.35",
                "time": 2,
                "flow": 0,
                "internetDownFlow": 80.0,
                "internetUpFlow": 20.0
            }));
        }
        api_hits.store(0, Ordering::SeqCst);
        let (_, usage2, _, _, count2, cache2) = fetch_month_online_log_incremental(
            &agent,
            &page_url,
            &api_url,
            &dash_url,
            fake_now,
            &acct_key,
            &online_with_pc,
            Some(&cache1),
        )
        .unwrap();
        assert_eq!(
            api_hits.load(Ordering::SeqCst),
            1,
            "增量刷新命中水位线后必须仅请求第 1 页即停止"
        );
        assert_eq!(count2, Some(252));
        let sum2: f64 = usage2.iter().map(|u| u.total_mb()).sum();
        assert!((sum2 - (250.0 * 12.5 + 250.0 + 100.0)).abs() < 0.01);

        // 3. 第三轮同步：宿主机 PC 下线，门户补录其较早时刻（active_pc_login_sec）的 512 MB 结算记录！
        {
            let mut rows = shared_rows.lock().unwrap();
            rows.push(serde_json::json!({
                "loginTime": active_pc_login_sec * 1000,
                "logoutTime": (base_sec + 254 * 600) * 1000,
                "userIp": "172.16.24.195",
                "time": 140,
                "flow": 0,
                "internetDownFlow": 500.0,
                "internetUpFlow": 12.0
            }));
        }
        api_hits.store(0, Ordering::SeqCst);
        let later_now = Local
            .timestamp_opt(base_sec + 260 * 600, 0)
            .single()
            .unwrap();
        let (_, usage3, _, _, count3, cache3) = fetch_month_online_log_incremental(
            &agent,
            &page_url,
            &api_url,
            &dash_url,
            later_now,
            &acct_key,
            &[],
            Some(&cache2),
        )
        .unwrap();
        assert_eq!(api_hits.load(Ordering::SeqCst), 1, "补录捕获同样仅需 1 页");
        assert_eq!(count3, Some(253));
        let pc_usage = usage3.iter().find(|u| u.ip == "172.16.24.195").unwrap();
        assert!((pc_usage.total_mb() - 512.0).abs() < 0.01);
        let sum3: f64 = usage3.iter().map(|u| u.total_mb()).sum();
        assert!((sum3 - (250.0 * 12.5 + 350.0 + 512.0)).abs() < 0.01);
        assert_eq!(
            cache3.archived_session_count, 253,
            "全部在线会话闭合后水位线应推进归档全量记录"
        );
        assert_eq!(cache3.below_watermark_raw, 253);
        assert_eq!(cache3.cache_version, BILL_CACHE_VERSION);

        // 4. 第四轮：某服务器下线后门户「延迟补录」了一条上线时间远早于水位线的 777 MB 结算行，
        //    条数对账（254 != 253 + 0）必须识别出来并自动全量重扫，绝不能整月漏算！
        {
            let mut rows = shared_rows.lock().unwrap();
            rows.push(serde_json::json!({
                "loginTime": (base_sec + 100 * 600 + 7) * 1000,
                "logoutTime": (base_sec + 258 * 600) * 1000,
                "userIp": "172.18.200.1",
                "time": 2000,
                "flow": 0,
                "internetDownFlow": 700.0,
                "internetUpFlow": 77.0
            }));
        }
        api_hits.store(0, Ordering::SeqCst);
        let (_, usage4, _, _, count4, cache4) = fetch_month_online_log_incremental(
            &agent,
            &page_url,
            &api_url,
            &dash_url,
            later_now,
            &acct_key,
            &[],
            Some(&cache3),
        )
        .unwrap();
        assert_eq!(
            api_hits.load(Ordering::SeqCst),
            1 + 3,
            "对账失败后应追加一次 3 页全量重扫"
        );
        assert_eq!(count4, Some(254));
        let late = usage4.iter().find(|u| u.ip == "172.18.200.1").unwrap();
        assert!((late.total_mb() - 777.0).abs() < 0.01);
        let sum4: f64 = usage4.iter().map(|u| u.total_mb()).sum();
        assert!((sum4 - (250.0 * 12.5 + 350.0 + 512.0 + 777.0)).abs() < 0.01);
        assert_eq!(cache4.below_watermark_raw, 254);

        // 5. 第五轮：没有任何新记录时保持 1 页增量命中，且结果与全量一致
        api_hits.store(0, Ordering::SeqCst);
        let (_, usage5, _, _, _, _) = fetch_month_online_log_incremental(
            &agent,
            &page_url,
            &api_url,
            &dash_url,
            later_now,
            &acct_key,
            &[],
            Some(&cache4),
        )
        .unwrap();
        assert_eq!(api_hits.load(Ordering::SeqCst), 1);
        let sum5: f64 = usage5.iter().map(|u| u.total_mb()).sum();
        assert!((sum5 - sum4).abs() < 0.01);

        // 6. v17 旧格式缓存（无对账字段）不得作为增量游标：必须全量重扫
        let mut legacy = cache4.clone();
        legacy.cache_version = 0;
        legacy.below_watermark_raw = 0;
        api_hits.store(0, Ordering::SeqCst);
        let _ = fetch_month_online_log_incremental(
            &agent,
            &page_url,
            &api_url,
            &dash_url,
            later_now,
            &acct_key,
            &[],
            Some(&legacy),
        )
        .unwrap();
        assert_eq!(api_hits.load(Ordering::SeqCst), 3);

        stop_server.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        let _ = server.join();
    }

    #[test]
    fn online_log_tolerates_placeholder_summary_and_unknown_total_paginates_fully() {
        // 汇总字段出现 "--" 占位文本时不得拖垮整份账单
        let body =
            r#"{"summary":{"COU":"--","INTERNETDOWNFLOW":"--","INTERNETUPFLOW":"1.5"},"rows":[]}"#;
        let parsed: RawOnlineLogResponse = serde_json::from_str(body).unwrap();
        let s = parsed.summary.unwrap();
        assert_eq!(s.count, None);
        assert_eq!(s.internet_down_flow, None);
        assert_eq!(s.internet_up_flow, Some(1.5));

        // 门户未返回总条数时：不得把首页当作整月归档，也不能生成可用的增量游标
        let now_unix = 1_795_900_000i64;
        let rows: Vec<FetchedLogRow> = (0..5i64)
            .map(|i| {
                let v = serde_json::json!({
                    "loginTime": (now_unix - 10_000 + i * 100) * 1000,
                    "logoutTime": (now_unix - 9_000 + i * 100) * 1000,
                    "userIp": "172.18.116.13",
                    "internetDownFlow": 1.0,
                    "internetUpFlow": 1.0
                });
                fetched_row_from_value(&v).unwrap()
            })
            .collect();
        let (_, usage, cache) =
            merge_incremental_online_log(rows, None, 0, "2026-11", "k", now_unix, &[], None)
                .unwrap();
        assert!((usage[0].total_mb() - 10.0).abs() < 0.01);
        assert_eq!(cache.cache_version, 0);
        assert!(!cache.usable_as_cursor("k", "2026-11"));
    }

    #[test]
    fn bill_cache_persists_cold_start_preload_and_prunes_stale_months() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "gxnu_bill_cache_test_{}_{}",
            std::process::id(),
            Local::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let cur_month = Local::now().format("%Y-%m").to_string();
        let key_main = account_fingerprint("20240001");
        let key_stale = account_fingerprint("20239999");

        // 写入一条当月有效缓存 + 一条跨月过期缓存
        let seed_disk = BillCacheDisk {
            entries: vec![
                AccountBillMonthCache {
                    account_key: key_main.clone(),
                    month: cur_month.clone(),
                    watermark_ms: 1_795_800_000_000,
                    watermark_sigs: vec!["172.18.116.13|1795800300000".into()],
                    archived_session_count: 288,
                    cache_version: BILL_CACHE_VERSION,
                    below_watermark_raw: 288,
                    archived_usage: vec![IpMonthlyUsage {
                        ip: "172.18.116.13".into(),
                        down_mb: 1900.0,
                        up_mb: 88.0,
                        campus_mb: 0.0,
                        session_count: 42,
                        total_duration_secs: 86_400,
                        last_seen_unix_ms: 1_795_800_000_000,
                    }],
                    latest_total_usage: vec![IpMonthlyUsage {
                        ip: "172.18.116.13".into(),
                        down_mb: 1900.0,
                        up_mb: 88.0,
                        campus_mb: 0.0,
                        session_count: 42,
                        total_duration_secs: 86_400,
                        last_seen_unix_ms: 1_795_800_000_000,
                    }],
                    cached_traffic: SelfServiceTraffic {
                        month_down_mb: 280_000.0,
                        month_up_mb: 80_000.0,
                        campus_remaining_mb: 500_000.0,
                        ..Default::default()
                    },
                    max_online_devices: Some(3),
                    updated_at_unix: 1_795_800_100,
                },
                AccountBillMonthCache {
                    account_key: key_stale.clone(),
                    month: "2020-01".into(),
                    watermark_ms: 100,
                    ..Default::default()
                },
            ],
        };
        fs::write(
            tmp_dir.join(BILL_CACHE_FILE),
            serde_json::to_string_pretty(&seed_disk).unwrap(),
        )
        .unwrap();

        let mgr = SelfServiceManager::new(
            "acc-1".into(),
            "20240001".into(),
            "2".into(),
            Arc::new(|_, _| None),
            Arc::new(|_| {}),
        )
        .with_cache_dir(tmp_dir.clone());

        let state = mgr.current_state();
        let data = state.data.as_ref().expect("冷启动应 0ms 预热当月历史缓存");
        assert!(data.ip_usage_ready);
        assert!(!data.has_live_snapshot(), "尚未实时同步在线终端列表");
        assert_eq!(
            data.cached_at_unix,
            Some(1_795_800_100),
            "预热数据必须携带缓存时间"
        );
        assert!(data.has_traffic_summary(), "应同时预热账号月度流量摘要");
        assert_eq!(
            data.usage_for_ip("172.18.116.13").unwrap().total_mb(),
            1988.0
        );

        // 重新落盘后验证：过期月份已被清理，且文件绝不含明文学号
        let loaded = load_bill_cache(&tmp_dir, &cur_month);
        assert!(loaded.contains_key(&key_main));
        assert!(!loaded.contains_key(&key_stale));
        save_bill_cache(&tmp_dir, &loaded, &cur_month);
        let saved_raw = fs::read_to_string(tmp_dir.join(BILL_CACHE_FILE)).unwrap();
        assert!(!saved_raw.contains("20240001"));
        assert!(!saved_raw.contains("2020-01"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn history_sync_queues_behind_in_flight_job_and_skips_when_months_already_sealed() {
        let dir = tempfile::tempdir().unwrap();
        let broadcasts: Arc<Mutex<Vec<SelfServiceState>>> = Arc::new(Mutex::new(Vec::new()));
        let b_clone = Arc::clone(&broadcasts);
        let mgr = SelfServiceManager::new(
            "acc-1".into(),
            "2024010615".into(),
            "2".into(),
            Arc::new(|_, _| None),
            Arc::new(move |st| {
                b_clone.lock().unwrap().push(st);
            }),
        )
        .with_cache_dir(dir.path().to_path_buf());

        let acct_key = account_fingerprint("2024010615");
        let now = Local::now();
        let mut arch = crate::traffic_history::AccountTrafficArchive::new(&acct_key);
        for offset in 0..3 {
            let (y, m) = crate::traffic_history::shift_year_month(now.year(), now.month(), -offset);
            arch.months.insert(
                format!("{y:04}-{m:02}"),
                crate::traffic_history::ArchivedMonthState {
                    sealed: offset > 0,
                    synced_at_unix: now.timestamp(),
                    ..Default::default()
                },
            );
        }
        assert!(crate::traffic_history::upsert_account_archive(
            dir.path(),
            arch
        ));

        // 全部目标月份（含当月 60s 内、历史月已封存）均已最新时，不访问网络也无需读取凭据即可秒级收敛完成
        mgr.request_history_sync("acc-1".into(), "2024010615".into(), 3, false);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let st = mgr.current_state();
            if !st.history_syncing && st.history_rev > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let final_st = mgr.current_state();
        assert!(!final_st.history_syncing);
        assert_eq!(final_st.history_message, "");
        assert!(final_st.history_rev >= 1);
    }
}
