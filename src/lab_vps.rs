//! 实验室共享服务器（Ubuntu / Linux VPS）SSH 远程校园网探测、按需认证与安全防误踢注销引擎。
//!
//! 核心安全与工程约束：
//! 1. **VPS 侧零部署、零残留、防 `ps aux` 泄露**：通过本机 `ssh -T ... -- <dest> "sh -c ..."` 执行无状态探测脚本，
//!    学号与校园网密码仅经由 SSH 加密标准输入（`stdin` `fd 0`）传入 `python3` / `curl --config -` 内存读取，
//!    绝不出现在远端服务器进程命令行（`/proc/<pid>/cmdline`、`ps aux`、`htop`）或磁盘历史记录中。
//! 2. **SSH 密码本机零暴露**：当选用 SSH 密码认证时，通过一次性 `127.0.0.1` 随机端口 + 256-bit 令牌配合
//!    OpenSSH `SSH_ASKPASS_REQUIRE=force` 注入密码，不落盘临时文件、不走命令行参数、不弹窗闪烁（`CREATE_NO_WINDOW`）。
//! 3. **登录前先测在网状态**：在 VPS 本机视角查询 Dr.COM `/drcom/chkstatus`（及公网连通性兜底）；若服务器已在线（无论本人或实验室同学登录），
//!    立即停止并跳过登录，绝不重复顶号或打断他人连接。
//! 4. **注销前核对账号归属**：默认通过 `172.16.4.2/Self/` 核对服务器校园网 IP 是否在本人账号在线列表中；
//!    若确认是实验室其他同学的账号在线，拦截并返回 `BlockedOtherUser` 供界面二次确认，防止误踢。

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Local;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::authenticator::parse_drcom_reply_sanitized;
use crate::campus_status::parse_chkstatus_detail;
use crate::credentials::{self, StoredCredential};
use crate::logging;
use crate::models::{
    carrier_display_name, mask_student_id_head_tail, AccountProfile, CampusZone, LabVpsProfile,
    LabVpsStatus, Settings, VpsAuthMode, VpsNetState, VpsSessionOwner,
};
use crate::portal_gateway::{
    is_trusted_gxnu_portal_host, normalize_custom_portal_origin, ResolvedPortal, YANSHAN_IP_ORIGIN,
    YUCAI_HTTPS_ORIGIN, YUCAI_IP_ORIGIN,
};
use crate::self_service;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// SSH 整体超时：OpenSSH 建连（`ConnectTimeout=6`）+ 认证 + 远端脚本 9 秒预算，并留足余量。
const SSH_OVERALL_TIMEOUT: Duration = Duration::from_secs(25);
/// `ssh -G` 只在本机解析配置、不联网，正常毫秒级返回。
const SSH_G_TIMEOUT: Duration = Duration::from_secs(5);
const STDOUT_LIMIT: usize = 64 * 1024;
const STDERR_LIMIT: usize = 16 * 1024;
const SSH_G_LIMIT: usize = 64 * 1024;
const JSON_MARKER: &str = "GXNU_VPS_JSON:";
/// 远端缺少 python3 时由 `sh` 输出的纯 ASCII 标记（命令行中不嵌入中文与引号，兼容任意登录 Shell）。
const NO_PYTHON_MARKER: &str = "GXNU_VPS_NOPY";

pub const ASKPASS_MODE_ENV: &str = "GXNU_SSH_ASKPASS_MODE";
const ASKPASS_PORT_ENV: &str = "GXNU_SSH_ASKPASS_PORT";
const ASKPASS_TOKEN_ENV: &str = "GXNU_SSH_ASKPASS_TOKEN";
/// 期望的密码提问目标（`ssh -G` 解析出的最终 `user@hostname`），askpass 仅在提问与之吻合时应答。
const ASKPASS_EXPECT_ENV: &str = "GXNU_SSH_ASKPASS_EXPECT";

/// 注销拦截原因（供界面弹出防误踢确认框）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VpsLogoutBlockReason {
    /// 自助服务明确确认该 VPS IP 不在本人已保存学号的在线终端中（即其他同学登录）。
    OtherUserOnline,
    /// 自助服务不可达或冷却中，且本轮守护进程未记录由本机登录该服务器，无法确认归属。
    OwnershipUnverified,
}

/// 单次 VPS 操作完成后的回执事件（供界面 Toast 与弹窗交互）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VpsOpFeedback {
    Toast {
        vps_id: String,
        message: String,
        is_error: bool,
    },
    ConfirmForceLogout {
        vps_id: String,
        vps_name: String,
        portal_ip: String,
        #[serde(default)]
        peer_account: String,
        reason: VpsLogoutBlockReason,
    },
}

#[derive(Serialize)]
struct RemoteScriptInput<'a> {
    op: &'a str,
    candidates: Vec<String>,
    sniff_captive: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    student_id: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    password: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    carrier: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    allowed_uids: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    force_logout: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RemoteHttpSample {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    status: u16,
    #[serde(default)]
    body: String,
    #[serde(default)]
    error: String,
    #[serde(default)]
    ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct RemoteScriptOutput {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    portal_origin: String,
    #[serde(default)]
    local_ip: String,
    #[serde(default)]
    used_ip: String,
    #[serde(default)]
    chkstatus: Option<RemoteHttpSample>,
    #[serde(default)]
    msft: Option<RemoteHttpSample>,
    #[serde(default)]
    login_resp: Option<RemoteHttpSample>,
    #[serde(default)]
    logout_resp: Option<RemoteHttpSample>,
    #[serde(default)]
    post_chkstatus: Option<RemoteHttpSample>,
}

/// 远端 Ubuntu/Linux 无状态 Python 探测脚本。
///
/// 投递方式：经 SSH 标准输入首行以 base64 发送，由 [`REMOTE_PY_BOOTSTRAP`] 引导器解码执行；
/// 学号与密码等敏感参数随后从同一 `sys.stdin` 读取，绝不出现在远端命令行。
/// 脚本自带约 9 秒总预算：每个阻塞步骤前计算剩余时间，预算不足时跳过可选复检并始终输出结果。
const REMOTE_PY_SCRIPT: &str = r#"import json, os, queue, socket, ssl, sys, threading, time, urllib.error, urllib.parse, urllib.request

MARKER = "GXNU_VPS_JSON:"
T_START = time.monotonic()
BUDGET_S = 9.0
BODY_CLIP = 4096
CHK_PATH = "/drcom/chkstatus?callback=dr1002&v=4532&lang=zh"

def remaining():
    return BUDGET_S - (time.monotonic() - T_START)

def clip_sample(s):
    c = dict(s)
    for k, lim in (("body", BODY_CLIP), ("error", 512), ("location", 1024)):
        v = c.get(k)
        if isinstance(v, str) and len(v) > lim:
            c[k] = v[:lim]
    return c

def emit(obj):
    out = {}
    for k, v in obj.items():
        out[k] = clip_sample(v) if isinstance(v, dict) else v
    data = (MARKER + json.dumps(out, ensure_ascii=False) + "\n").encode("utf-8", "replace")
    try:
        sys.stdout.buffer.write(data)
        sys.stdout.buffer.flush()
    except Exception:
        pass
    os._exit(0)

class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None

def make_opener():
    ctx = ssl.create_default_context()
    return urllib.request.build_opener(
        urllib.request.ProxyHandler({}),
        NoRedirect(),
        urllib.request.HTTPSHandler(context=ctx),
    )

def fetch(url, timeout=2.5, limit=32768):
    timeout = max(0.2, min(timeout, remaining() - 0.15))
    t0 = time.monotonic()
    opener = make_opener()
    req = urllib.request.Request(url, headers={"User-Agent": "Mozilla/5.0"})
    try:
        with opener.open(req, timeout=timeout) as r:
            raw = r.read(limit + 1)
            ms = max(1, int((time.monotonic() - t0) * 1000))
            loc = r.headers.get("Location") or ""
            if len(raw) > limit:
                return {"ok": False, "status": r.status, "error": "响应超过大小上限", "ms": ms}
            return {"ok": True, "status": r.status, "location": loc, "body": raw.decode("utf-8", "replace"), "ms": ms}
    except urllib.error.HTTPError as e:
        ms = max(1, int((time.monotonic() - t0) * 1000))
        loc = (e.headers.get("Location") or "") if e.headers else ""
        return {"ok": True, "status": int(e.code), "location": loc, "body": "", "ms": ms}
    except Exception as e:
        ms = max(1, int((time.monotonic() - t0) * 1000))
        return {"ok": False, "status": 0, "error": str(e), "ms": ms}

def trusted_host(host):
    h = (host or "").strip().rstrip(".").lower()
    if not h:
        return False
    if h == "gxnu.edu.cn" or h.endswith(".gxnu.edu.cn"):
        return True
    parts = h.split(".")
    if len(parts) == 4 and all(p.isdigit() for p in parts):
        a, b, c, d = [int(p) for p in parts]
        if all(0 <= x <= 255 for x in (a, b, c, d)):
            if a == 192 and b == 168 and c == 125:
                return True
            if a == 172 and 16 <= b <= 31:
                return True
            if a == 10:
                return True
            if a == 202 and b == 193 and 160 <= c <= 175:
                return True
    return False

def extract_origin(url_str):
    try:
        u = urllib.parse.urlsplit(url_str.strip())
        if u.scheme not in ("http", "https") or u.username or u.password or not u.hostname:
            return ""
        if not trusted_host(u.hostname):
            return ""
        return f"{u.scheme}://{u.hostname.lower()}" + (f":{u.port}" if u.port else "")
    except Exception:
        return ""

def sniff_origin(msft):
    if not msft or not msft.get("ok"):
        return ""
    loc = msft.get("location") or ""
    if loc:
        o = extract_origin(loc)
        if o:
            return o
    body = (msft.get("body") or "").strip()
    if not body or "Microsoft Connect Test" in body:
        return ""
    delims = set("\"\x27>< \r\n\t;)")
    for pfx in ("http://", "https://"):
        pos = 0
        while True:
            idx = body.find(pfx, pos)
            if idx < 0:
                break
            end = idx
            while end < len(body) and body[end] not in delims:
                end += 1
            o = extract_origin(body[idx:end])
            if o:
                return o
            pos = idx + len(pfx)
    return ""

def parse_jsonp(text):
    t = (text or "").strip()
    if "(" in t and ")" in t:
        i, j = t.find("("), t.rfind(")")
        if j > i and t[i+1:j].strip().startswith("{"):
            t = t[i+1:j].strip()
    if t.startswith("{"):
        try:
            return json.loads(t)
        except Exception:
            return None
    return None

def valid_chk(sample):
    if not sample or not sample.get("ok") or not (200 <= sample.get("status", 0) < 300):
        return None
    obj = parse_jsonp(sample.get("body", ""))
    if not isinstance(obj, dict) or "result" not in obj:
        return None
    try:
        r = int(str(obj["result"]).strip())
    except Exception:
        return None
    return (r, obj) if r in (0, 1) else None

def route_ip(host_or_url):
    try:
        h = host_or_url.split("://")[-1].split("/")[0].split(":")[0]
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.settimeout(0.6)
        s.connect((h, 80))
        ip = s.getsockname()[0]
        s.close()
        return ip
    except Exception:
        return ""

def valid_v4(ip):
    try:
        parts = [int(x) for x in ip.strip().split(".")]
        if len(parts) != 4 or any(x < 0 or x > 255 for x in parts):
            return False
        if parts[0] in (0, 127) or (parts[0] == 169 and parts[1] == 254):
            return False
        return True
    except Exception:
        return False

def norm_uid(u):
    return str(u or "").strip().split("@", 1)[0].strip().lower()

def main():
    try:
        cfg = json.loads(sys.stdin.read())
    except Exception as e:
        emit({"ok": False, "error": f"解析指令失败: {e}"})

    cands = cfg.get("candidates") or []
    do_sniff = bool(cfg.get("sniff_captive"))
    hits = []
    msft_res = None

    q = queue.Queue()
    total = len(cands) + (1 if do_sniff else 0)
    has_https_cand = any(o.startswith("https://") for o in cands)

    def worker(kind, idx, origin, url, limit):
        q.put((kind, idx, origin, fetch(url, 2.2, limit)))

    for idx, origin in enumerate(cands):
        org = origin.rstrip("/")
        threading.Thread(target=worker, args=("cand", idx, org, org + CHK_PATH, 32768), daemon=True).start()
    if do_sniff:
        threading.Thread(
            target=worker,
            args=("msft", 0, "", "http://www.msftconnecttest.com/connecttest.txt", 8192),
            daemon=True,
        ).start()

    done = 0
    grace_deadline = None
    overall_deadline = time.monotonic() + 2.3
    while done < total:
        now_m = time.monotonic()
        rem = overall_deadline - now_m
        if grace_deadline is not None:
            rem = min(rem, grace_deadline - now_m)
        if rem <= 0:
            break
        try:
            kind, idx, origin, res = q.get(timeout=rem)
        except queue.Empty:
            break
        done += 1
        if kind == "msft":
            msft_res = res
            if not hits:
                sn = sniff_origin(msft_res)
                if sn:
                    extra = fetch(sn + CHK_PATH, 1.8, 32768)
                    pr = valid_chk(extra)
                    if pr is not None:
                        hits.append((0, sn, extra, pr))
                        break
                elif msft_res.get("ok") and msft_res.get("status") == 200 and (msft_res.get("body") or "").strip() == "Microsoft Connect Test":
                    if grace_deadline is None:
                        grace_deadline = time.monotonic() + 0.20
        else:
            parsed = valid_chk(res)
            if parsed is not None:
                hits.append((idx + 1, origin, res, parsed))
                if origin.startswith("https://") or not has_https_cand:
                    break
                if grace_deadline is None:
                    grace_deadline = time.monotonic() + 0.08

    if do_sniff and msft_res and not hits and remaining() > 2.5:
        sniffed = sniff_origin(msft_res)
        if sniffed:
            extra = fetch(sniffed + CHK_PATH, 1.8, 32768)
            parsed = valid_chk(extra)
            if parsed is not None:
                hits.append((0, sniffed, extra, parsed))

    hits.sort(key=lambda item: (not item[1].startswith("https://"), item[0], item[2].get("ms", 9999)))
    best = hits[0] if hits else None
    best_origin = best[1] if best else ""
    best_chk = best[2] if best else None
    best_parsed = best[3] if best else None

    lip = route_ip(best_origin) if best_origin else ""
    if not lip:
        lip = route_ip("172.16.4.2")

    op = cfg.get("op", "probe")
    if op == "probe":
        emit({
            "ok": True,
            "action": "probed",
            "portal_origin": best_origin,
            "chkstatus": best_chk,
            "msft": msft_res,
            "local_ip": lip,
        })

    msft_online = bool(msft_res and msft_res.get("ok") and msft_res.get("status") == 200 and (msft_res.get("body") or "").strip() == "Microsoft Connect Test")

    if op == "login":
        if best_parsed is not None and best_parsed[0] == 1:
            emit({
                "ok": True,
                "action": "already_online",
                "portal_origin": best_origin,
                "chkstatus": best_chk,
                "msft": msft_res,
                "local_ip": lip,
            })
        if best_parsed is None:
            if msft_online:
                emit({
                    "ok": True,
                    "action": "already_online",
                    "portal_origin": "",
                    "msft": msft_res,
                    "local_ip": lip,
                })
            else:
                emit({
                    "ok": True,
                    "action": "no_portal",
                    "msft": msft_res,
                    "local_ip": lip,
                })

        chk_obj = best_parsed[1]
        v4ip = ""
        for k in ("v46ip", "v4ip", "lip", "ss5"):
            val = str(chk_obj.get(k) or "").strip()
            if valid_v4(val):
                v4ip = val
                break
        if not v4ip and valid_v4(lip):
            v4ip = lip

        if remaining() < 1.5:
            emit({"ok": False, "error": "服务器侧网关探测耗时过长，已放弃本次登录（未发送账号密码），请稍后重试"})

        sid = urllib.parse.quote(cfg.get("student_id") or "", safe="")
        pwd = urllib.parse.quote(cfg.get("password") or "", safe="")
        car = cfg.get("carrier") or "2"
        if car not in ("0", "1", "2", "3", "4"):
            car = "2"
        vip = urllib.parse.quote(v4ip, safe="")
        login_url = (
            f"{best_origin}/drcom/login?callback=dr1004&DDDDD={sid}&upass={pwd}"
            f"&0MKKey=123456&R1=0&R2=&R3={car}&R6=0&para=00&v4ip={vip}&v6ip="
            f"&terminal_type=1&lang=zh&jsVersion=4.2.2&v=4532"
        )
        login_res = fetch(login_url, 5.0, 32768)
        post_chk = None
        if login_res.get("ok") and 200 <= login_res.get("status", 0) < 300:
            for delay in (0.15, 0.35):
                if remaining() < delay + 0.5:
                    break
                time.sleep(delay)
                post_chk = fetch(best_origin + CHK_PATH, 2.5, 32768)
                pr = valid_chk(post_chk)
                if pr is not None and pr[0] == 1:
                    if car == "0" or str(pr[1].get("opip") or "").strip():
                        break
        emit({
            "ok": True,
            "action": "login_sent",
            "portal_origin": best_origin,
            "chkstatus": best_chk,
            "login_resp": login_res,
            "post_chkstatus": post_chk,
            "used_ip": v4ip,
            "local_ip": lip,
        })

    if op == "logout":
        if best_parsed is not None and best_parsed[0] == 0:
            emit({
                "ok": True,
                "action": "already_offline",
                "portal_origin": best_origin,
                "chkstatus": best_chk,
                "local_ip": lip,
            })
        if not best_origin:
            emit({
                "ok": True,
                "action": "no_portal",
                "local_ip": lip,
            })
        force = bool(cfg.get("force_logout"))
        uid = ""
        if best_parsed is not None:
            uid = str(best_parsed[1].get("uid") or best_parsed[1].get("AC") or "").strip()
        allowed = set()
        for x in (cfg.get("allowed_uids") or []):
            n = norm_uid(x)
            if n:
                allowed.add(n)
        if uid:
            # 非强制：在线学号不在本人白名单即拦截；强制：仅允许踢用户确认过的学号（或本人学号），防止期间换人后误踢
            if (not force or allowed) and norm_uid(uid) not in allowed:
                emit({
                    "ok": True,
                    "action": "blocked_other_uid",
                    "portal_origin": best_origin,
                    "chkstatus": best_chk,
                    "local_ip": lip,
                })
        elif not force:
            emit({
                "ok": True,
                "action": "need_host_verify",
                "portal_origin": best_origin,
                "chkstatus": best_chk,
                "local_ip": lip,
            })

        if remaining() < 1.5:
            emit({"ok": False, "error": "服务器侧网关探测耗时过长，已放弃本次注销，请稍后重试"})

        logout_url = f"{best_origin}/drcom/logout?callback=dr1005&jsVersion=4.2.2&v=4532&lang=zh"
        logout_res = fetch(logout_url, 5.0, 32768)
        post_chk = None
        for delay in (0.12, 0.30):
            if remaining() < delay + 0.5:
                break
            time.sleep(delay)
            post_chk = fetch(best_origin + CHK_PATH, 2.5, 32768)
            pr = valid_chk(post_chk)
            if pr is not None and pr[0] == 0:
                break
        emit({
            "ok": True,
            "action": "logout_sent",
            "portal_origin": best_origin,
            "chkstatus": best_chk,
            "logout_resp": logout_res,
            "post_chkstatus": post_chk,
            "local_ip": lip,
        })

    emit({"ok": False, "error": "未知的远端指令"})

main()
"#;

/// 远端 `python3 -c` 引导器：从 stdin 首行读取 base64 编码的 [`REMOTE_PY_SCRIPT`] 并执行，
/// 剩余 stdin（JSON 指令）由脚本继续读取。
const REMOTE_PY_BOOTSTRAP: &str = "import base64,sys;exec(base64.b64decode(sys.stdin.readline()))";

/// POSIX `sh` 单引号转义（`'` → `'\''`）；该写法在 bash/zsh/fish/tcsh 下同样按字面量解析。
fn sh_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// 交给远端登录 Shell 的单行命令：无论用户登录 Shell 是 bash/zsh/fish/tcsh，都显式交由 POSIX `sh` 执行。
fn remote_sh_command() -> String {
    let inner = format!(
        "if command -v python3 >/dev/null 2>&1; then exec python3 -c {}; else echo {NO_PYTHON_MARKER}; fi",
        sh_single_quote(REMOTE_PY_BOOTSTRAP)
    );
    format!("sh -c {}", sh_single_quote(&inner))
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(chunk[0]) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        out.push(char::from(TABLE[((n >> 18) & 63) as usize]));
        out.push(char::from(TABLE[((n >> 12) & 63) as usize]));
        out.push(if chunk.len() > 1 {
            char::from(TABLE[((n >> 6) & 63) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(TABLE[(n & 63) as usize])
        } else {
            '='
        });
    }
    out
}

/// 远端 stdin 负载：首行 base64 脚本，第二行 JSON 指令（含敏感参数）。
fn build_remote_stdin(input: &RemoteScriptInput<'_>) -> Result<Vec<u8>, String> {
    let json = serde_json::to_vec(input).map_err(|e| format!("序列化远端指令失败：{e}"))?;
    let mut payload = base64_encode(REMOTE_PY_SCRIPT.as_bytes()).into_bytes();
    payload.push(b'\n');
    payload.extend_from_slice(&json);
    payload.push(b'\n');
    Ok(payload)
}

/// 当 `ssh.exe` 通过 `SSH_ASKPASS` 回调当前 `.exe` 时执行的极简无窗口密码中继模式。
pub fn run_ssh_askpass_helper() -> ExitCode {
    let prompt = std::env::args().nth(1).unwrap_or_default();
    let expected = std::env::var(ASKPASS_EXPECT_ENV).unwrap_or_default();
    // 绝不向主机指纹确认、私钥口令或其他主机（如跳板机）的密码提问输出密码
    if !askpass_prompt_allowed(&prompt, &expected) {
        return ExitCode::FAILURE;
    }

    let Some(port) = std::env::var(ASKPASS_PORT_ENV)
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&p| p > 0)
    else {
        return ExitCode::FAILURE;
    };
    let Some(token) = std::env::var(ASKPASS_TOKEN_ENV)
        .ok()
        .filter(|t| !t.is_empty())
    else {
        return ExitCode::FAILURE;
    };

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(1500)) else {
        return ExitCode::FAILURE;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(1500)));
    if writeln!(stream, "{token}").is_err() || stream.flush().is_err() {
        return ExitCode::FAILURE;
    }

    let mut pwd_bytes = Vec::with_capacity(128);
    if stream
        .take(1024)
        .read_to_end(&mut pwd_bytes)
        .ok()
        .filter(|&n| n > 0)
        .is_none()
    {
        return ExitCode::FAILURE;
    }

    let mut stdout = std::io::stdout().lock();
    let write_ok = stdout.write_all(&pwd_bytes).is_ok()
        && stdout.write_all(b"\n").is_ok()
        && stdout.flush().is_ok();
    pwd_bytes.fill(0);
    if write_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// 判断 ssh 经 askpass 发来的提问能否回答 SSH 密码。
///
/// - 主机指纹确认（yes/no）、私钥口令（passphrase）一律拒绝；
/// - 提问中带 `@`（如 `user@host's password:`、`(user@host) Password:`）时，必须精确包含期望的 `user@hostname`；
/// - 不含主机信息的裸 `Password:` 仅在已确认未经跳板（发起前已用 `ssh -G` 校验）时应答。
fn askpass_prompt_allowed(prompt: &str, expected_dest: &str) -> bool {
    let lower = prompt.to_lowercase();
    if lower.contains("yes/no")
        || lower.contains("continue connecting")
        || lower.contains("authenticity")
        || lower.contains("fingerprint")
        || lower.contains("passphrase")
    {
        return false;
    }
    let expected = expected_dest.trim().to_lowercase();
    let Some((user, host)) = expected.rsplit_once('@') else {
        return false;
    };
    if user.is_empty() || host.is_empty() {
        return false;
    }
    if lower.contains('@') {
        return contains_dest_token(&lower, &expected);
    }
    lower.contains("password") || lower.contains("密码")
}

/// 在提问文本中查找完整的 `user@host` 片段（前后均不能紧邻主机名字符，防止 `1.2.3.4` 误配 `1.2.3.45`）。
fn contains_dest_token(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let is_name_char = |c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '@');
    let mut from = 0;
    while let Some(pos) = hay[from..].find(needle) {
        let start = from + pos;
        let end = start + needle.len();
        let before_ok = !matches!(hay[..start].chars().next_back(), Some(c) if is_name_char(c));
        let after_ok = !matches!(hay[end..].chars().next(), Some(c) if is_name_char(c));
        if before_ok && after_ok {
            return true;
        }
        from = start + needle.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// 一次性本地回环密码分发器（仅响应首个携带正确 256-bit 随机令牌的连接，析构时立即唤醒退出）。
struct OneTimeAskpassServer {
    port: u16,
    token: String,
    done: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl OneTimeAskpassServer {
    fn start(password: String) -> Result<Self, String> {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("创建本地密码通道失败：{e}"))?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let mut rnd = [0u8; 32];
        getrandom::getrandom(&mut rnd).map_err(|e| format!("生成随机令牌失败：{e}"))?;
        let token: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let expected_token = token.clone();
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_flag = Arc::clone(&done);

        let handle = std::thread::Builder::new()
            .name("ssh-askpass-once".to_string())
            .spawn(move || {
                let mut secret = password.into_bytes();
                if let Ok((mut stream, _)) = listener.accept() {
                    if !done_flag.load(std::sync::atomic::Ordering::Acquire) {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(1200)));
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(1200)));
                        let mut reader = BufReader::new(&mut stream);
                        let mut line = String::new();
                        if reader.by_ref().take(128).read_line(&mut line).is_ok()
                            && line.trim() == expected_token
                        {
                            let _ = stream.write_all(&secret);
                            let _ = stream.flush();
                        }
                        let _ = stream.shutdown(Shutdown::Both);
                    }
                }
                secret.fill(0);
            })
            .map_err(|e| format!("启动密码辅助线程失败：{e}"))?;

        Ok(Self {
            port,
            token,
            done,
            handle: Some(handle),
        })
    }
}

impl Drop for OneTimeAskpassServer {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Release);
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(80));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn resolve_ssh_binary() -> PathBuf {
    if let Some(sys_root) = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR")) {
        let candidate = PathBuf::from(sys_root)
            .join("System32")
            .join("OpenSSH")
            .join("ssh.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("ssh")
}

fn candidate_origins_for(zone: CampusZone, custom_portal_url: &str) -> (Vec<String>, bool) {
    match zone {
        CampusZone::Custom => {
            let custom = normalize_custom_portal_origin(custom_portal_url)
                .into_iter()
                .collect();
            (custom, false)
        }
        CampusZone::Yucai => (
            vec![YUCAI_HTTPS_ORIGIN.into(), YUCAI_IP_ORIGIN.into()],
            false,
        ),
        CampusZone::Yanshan => (
            vec![
                YANSHAN_IP_ORIGIN.into(),
                YUCAI_HTTPS_ORIGIN.into(),
                YUCAI_IP_ORIGIN.into(),
            ],
            true,
        ),
        CampusZone::Auto | CampusZone::Wangcheng => (
            vec![
                YUCAI_HTTPS_ORIGIN.into(),
                YUCAI_IP_ORIGIN.into(),
                YANSHAN_IP_ORIGIN.into(),
            ],
            true,
        ),
    }
}

/// 将 OpenSSH 常见英文报错翻译为可读的中文排障提示。
pub fn translate_ssh_error(stderr: &str) -> String {
    let clean = stderr.trim();
    if clean.is_empty() {
        return "SSH 远程命令执行失败（未返回错误详情）".to_string();
    }
    let lower = clean.to_ascii_lowercase();
    if lower.contains("remote host identification has changed")
        || lower.contains("host key verification failed")
    {
        return "服务器 SSH 主机密钥发生变化（可能重装过系统），请在终端执行 ssh-keygen -R <服务器地址> 后重试".to_string();
    }
    if lower.contains("permission denied (publickey") && !lower.contains("password") {
        return "SSH 免密认证被拒绝：服务器未配置本机公钥，请添加公钥或切换为「密码认证」"
            .to_string();
    }
    if lower.contains("permission denied") {
        return "SSH 身份验证未通过，请核对 SSH 用户名或密码是否正确".to_string();
    }
    if lower.contains("connection timed out") || lower.contains("operation timed out") {
        return "SSH 连接超时：请确认本机在校园内网、服务器已开机且地址与端口无误".to_string();
    }
    if lower.contains("connection refused") {
        return "SSH 连接被拒绝：请确认服务器已开启 sshd 服务且端口号正确".to_string();
    }
    if lower.contains("no route to host") || lower.contains("network is unreachable") {
        return "无法连通服务器内网网段：请确认已连入校园网（若开了代理 TUN 请放行校园内网直连）"
            .to_string();
    }
    if lower.contains("could not resolve hostname") || lower.contains("name or service not known") {
        return "无法解析服务器主机名，请检查地址拼写或 ~/.ssh/config 配置".to_string();
    }
    if lower.contains("load key") || lower.contains("no such file") && lower.contains("identity") {
        return "无法读取指定的 SSH 私钥文件，请检查私钥路径是否正确".to_string();
    }
    let first_line = clean
        .lines()
        .rfind(|l| !l.trim().is_empty())
        .unwrap_or(clean)
        .trim();
    let capped: String = first_line.chars().take(160).collect();
    format!("SSH 连接失败：{capped}")
}

/// 仅在端口非默认值时显式传 `-p`，避免覆盖 `~/.ssh/config` 中为该主机配置的 `Port`。
fn explicit_port_arg(port: u16) -> Option<String> {
    (port != 0 && port != 22).then(|| port.to_string())
}

/// 持续读取子进程管道直到 EOF（防止管道写满阻塞 `ssh.exe`），只保留末尾 `limit` 字节（结果标记行总在末尾）。
fn drain_pipe_keep_tail<R: Read>(mut pipe: R, limit: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > limit {
                    let excess = buf.len() - limit;
                    buf.drain(..excess);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    buf
}

fn spawn_drain<R: Read + Send + 'static>(
    pipe: Option<R>,
    limit: usize,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        pipe.map(|p| drain_pipe_keep_tail(p, limit))
            .unwrap_or_default()
    })
}

fn wait_with_deadline(
    child: &mut std::process::Child,
    timeout: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// `ssh -G` 解析出的最终连接目标（已应用 `~/.ssh/config` 全部规则）。
#[derive(Debug, Default, PartialEq, Eq)]
struct SshEffectiveTarget {
    user: String,
    hostname: String,
    /// 是否经由 `ProxyJump` / `ProxyCommand` 跳板连接。
    proxied: bool,
}

fn parse_ssh_g_output(text: &str) -> SshEffectiveTarget {
    let mut t = SshEffectiveTarget::default();
    for line in text.lines() {
        let Some((key, val)) = line.trim().split_once(char::is_whitespace) else {
            continue;
        };
        let val = val.trim();
        match key.to_ascii_lowercase().as_str() {
            "user" if t.user.is_empty() => t.user = val.to_string(),
            "hostname" if t.hostname.is_empty() => t.hostname = val.to_string(),
            "proxyjump" | "proxycommand"
                if !val.is_empty() && !val.eq_ignore_ascii_case("none") =>
            {
                t.proxied = true;
            }
            _ => {}
        }
    }
    t
}

fn resolve_effective_ssh_target(vps: &LabVpsProfile) -> Result<SshEffectiveTarget, String> {
    let mut cmd = Command::new(resolve_ssh_binary());
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg("-G");
    if let Some(port) = explicit_port_arg(vps.ssh_port) {
        cmd.arg("-p").arg(port);
    }
    cmd.arg("--").arg(vps.ssh_destination());
    let mut child = cmd.spawn().map_err(|e| {
        format!("无法启动系统 OpenSSH 客户端（ssh.exe）：{e}。请确认 Windows 已启用 OpenSSH 客户端")
    })?;
    let out_handle = spawn_drain(child.stdout.take(), SSH_G_LIMIT);
    let err_handle = spawn_drain(child.stderr.take(), STDERR_LIMIT);
    let status = wait_with_deadline(&mut child, SSH_G_TIMEOUT);
    let stdout_bytes = out_handle.join().unwrap_or_default();
    let _ = err_handle.join();
    if !status.is_some_and(|s| s.success()) {
        return Err(
            "无法解析本机 SSH 配置（ssh -G 执行失败），为安全起见未使用密码登录".to_string(),
        );
    }
    let target = parse_ssh_g_output(&String::from_utf8_lossy(&stdout_bytes));
    if target.user.is_empty() || target.hostname.is_empty() {
        return Err(
            "无法解析本机 SSH 配置中的目标用户或主机，为安全起见未使用密码登录".to_string(),
        );
    }
    Ok(target)
}

fn execute_ssh_json(
    vps: &LabVpsProfile,
    ssh_password: Option<&str>,
    input: &RemoteScriptInput<'_>,
) -> Result<RemoteScriptOutput, String> {
    let vps = vps.normalized();
    if vps.host.is_empty() {
        return Err("服务器地址不能为空".to_string());
    }
    if vps.host.starts_with('-') || vps.ssh_user.starts_with('-') {
        return Err("服务器地址或用户名格式非法".to_string());
    }

    let (askpass_guard, askpass_expect) = match vps.auth_mode {
        VpsAuthMode::Password => {
            let pwd = ssh_password.filter(|p| !p.is_empty()).ok_or_else(|| {
                "尚未保存该服务器的 SSH 登录密码，请编辑服务器补充密码".to_string()
            })?;
            let target = resolve_effective_ssh_target(&vps)?;
            if target.proxied {
                return Err(
                    "该服务器在本机 SSH 配置中经由 ProxyJump/ProxyCommand 跳板连接，为防止 SSH 密码误发给跳板机，已停止密码登录，建议改用密钥登录"
                        .to_string(),
                );
            }
            (
                Some(OneTimeAskpassServer::start(pwd.to_string())?),
                format!("{}@{}", target.user, target.hostname),
            )
        }
        VpsAuthMode::KeyOrConfig => (None, String::new()),
    };

    let mut cmd = Command::new(resolve_ssh_binary());
    cmd.creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg("-T");
    if let Some(port) = explicit_port_arg(vps.ssh_port) {
        cmd.arg("-p").arg(port);
    }
    cmd.args([
        "-o",
        "ConnectTimeout=6",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=1",
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        "LogLevel=ERROR",
    ]);

    match vps.auth_mode {
        VpsAuthMode::KeyOrConfig => {
            cmd.args(["-o", "BatchMode=yes"]);
            if !vps.identity_file.is_empty() {
                cmd.arg("-i").arg(&vps.identity_file);
            }
        }
        VpsAuthMode::Password => {
            let exe = std::env::current_exe()
                .map_err(|e| format!("无法定位当前程序以提供 SSH 密码辅助：{e}"))?;
            let guard = askpass_guard.as_ref().expect("askpass initialized");
            cmd.args([
                "-o",
                "BatchMode=no",
                "-o",
                "PreferredAuthentications=keyboard-interactive,password,publickey",
                "-o",
                "NumberOfPasswordPrompts=1",
            ])
            .env("SSH_ASKPASS", exe)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .env("DISPLAY", "gxnu-vps:0")
            .env(ASKPASS_MODE_ENV, "1")
            .env(ASKPASS_PORT_ENV, guard.port.to_string())
            .env(ASKPASS_TOKEN_ENV, &guard.token)
            .env(ASKPASS_EXPECT_ENV, &askpass_expect);
        }
    }

    cmd.arg("--")
        .arg(vps.ssh_destination())
        .arg(remote_sh_command());

    let mut payload = build_remote_stdin(input)?;
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            payload.fill(0);
            return Err(format!(
                "无法启动系统 OpenSSH 客户端（ssh.exe）：{e}。请确认 Windows 已启用 OpenSSH 客户端"
            ));
        }
    };

    let out_handle = spawn_drain(child.stdout.take(), STDOUT_LIMIT);
    let err_handle = spawn_drain(child.stderr.take(), STDERR_LIMIT);
    // 独立线程写 stdin：认证阶段 ssh 尚未读取 stdin，主线程不能阻塞在写入上而错过超时中止
    let stdin_handle = match child.stdin.take() {
        Some(mut stdin) => Some(std::thread::spawn(move || {
            let _ = stdin.write_all(&payload);
            let _ = stdin.flush();
            payload.fill(0);
            drop(stdin);
        })),
        None => {
            payload.fill(0);
            None
        }
    };

    let status = wait_with_deadline(&mut child, SSH_OVERALL_TIMEOUT);
    drop(askpass_guard);
    if let Some(h) = stdin_handle {
        let _ = h.join();
    }

    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    let stdout_text = String::from_utf8_lossy(&stdout_bytes);
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);

    let Some(exit_status) = status else {
        return Err(format!(
            "SSH 远程执行超时（超过 {} 秒未响应），已中止连接",
            SSH_OVERALL_TIMEOUT.as_secs()
        ));
    };

    if let Some(parsed) = extract_marked_json(&stdout_text) {
        if !parsed.ok {
            return Err(if parsed.error.is_empty() {
                "远端探测脚本返回失败".to_string()
            } else {
                parsed.error
            });
        }
        return Ok(parsed);
    }

    if stdout_text.lines().any(|l| l.trim() == NO_PYTHON_MARKER) {
        return Err("远端服务器未安装 python3，无法执行无痕探测".to_string());
    }

    if !exit_status.success() {
        return Err(translate_ssh_error(&stderr_text));
    }
    Err("服务器未返回有效的校园网探测数据".to_string())
}

fn extract_marked_json(stdout_text: &str) -> Option<RemoteScriptOutput> {
    stdout_text
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(JSON_MARKER))
        .and_then(|json_part| serde_json::from_str::<RemoteScriptOutput>(json_part).ok())
}

fn effective_vps_ip(vps: &LabVpsProfile, portal_ip: Option<&str>, local_ip: &str) -> String {
    if let Some(pip) = portal_ip.map(str::trim).filter(|s| !s.is_empty()) {
        return pip.to_string();
    }
    if vps.host.trim().parse::<Ipv4Addr>().is_ok() {
        return vps.host.trim().to_string();
    }
    let lip = local_ip.trim();
    if lip.parse::<Ipv4Addr>().is_ok() {
        return lip.to_string();
    }
    String::new()
}

fn verified_gateway_info(origin: &str, zone: CampusZone) -> Option<ResolvedPortal> {
    let trimmed = origin.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    let host = parsed.host_str()?;
    if zone != CampusZone::Custom && !is_trusted_gxnu_portal_host(host) {
        return None;
    }
    let hint = if zone == CampusZone::Auto {
        None
    } else {
        Some(zone)
    };
    Some(ResolvedPortal::from_origin(trimmed, hint))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccountOwnershipCheck {
    OwnedByCurrent { account_idx: usize },
    OwnedByOther,
    Unverified,
}

/// 通过 `172.16.4.2/Self/` 核对某台 VPS 的校园网 IP 是否在用户已保存的任意学号下在线。
fn verify_ip_ownership(
    vps_ip: &str,
    preferred_cred: Option<(&StoredCredential, String)>,
    other_creds: &[(StoredCredential, String)],
) -> (AccountOwnershipCheck, String) {
    if vps_ip.trim().is_empty() {
        return (AccountOwnershipCheck::Unverified, String::new());
    }
    let mut all_checked_ok = false;

    if let Some((cred, ref label)) = preferred_cred {
        match self_service::is_ip_online_under_account(cred, vps_ip) {
            Ok(true) => {
                return (
                    AccountOwnershipCheck::OwnedByCurrent { account_idx: 0 },
                    label.clone(),
                )
            }
            Ok(false) => all_checked_ok = true,
            Err(_) => return (AccountOwnershipCheck::Unverified, String::new()),
        }
    }

    let mut seen_sids = HashSet::new();
    if let Some((cred, _)) = preferred_cred {
        seen_sids.insert(cred.username.trim().to_string());
    }

    for (idx, (cred, label)) in other_creds.iter().enumerate() {
        let sid = cred.username.trim().to_string();
        if !seen_sids.insert(sid) {
            continue;
        }
        match self_service::is_ip_online_under_account(cred, vps_ip) {
            Ok(true) => {
                return (
                    AccountOwnershipCheck::OwnedByCurrent {
                        account_idx: idx + 1,
                    },
                    label.clone(),
                )
            }
            Ok(false) => all_checked_ok = true,
            Err(_) => return (AccountOwnershipCheck::Unverified, String::new()),
        }
    }

    if all_checked_ok {
        (AccountOwnershipCheck::OwnedByOther, String::new())
    } else {
        (AccountOwnershipCheck::Unverified, String::new())
    }
}

/// 供界面在「添加/编辑服务器」未落盘前直接测试一次 SSH 与校园网门户探测。
pub fn test_vps_connection_once(
    draft: &LabVpsProfile,
    ssh_password: Option<&str>,
    campus_zone: CampusZone,
    custom_portal_url: &str,
) -> Result<String, String> {
    let (candidates, sniff_captive) = candidate_origins_for(campus_zone, custom_portal_url);
    let req = RemoteScriptInput {
        op: "probe",
        candidates,
        sniff_captive,
        student_id: "",
        password: "",
        carrier: "",
        allowed_uids: Vec::new(),
        force_logout: false,
    };
    let out = execute_ssh_json(draft, ssh_password, &req)?;
    let status = interpret_probe_output(&draft.id, draft, campus_zone, &out);
    let gw_part = if status.gateway_label.is_empty() {
        String::new()
    } else {
        format!(" · {}", status.gateway_label)
    };
    let ip_part = if status.portal_ip.is_empty() {
        String::new()
    } else {
        format!(" · 校园网 IP {}", status.portal_ip)
    };
    let net_str = match status.state {
        VpsNetState::Online => "当前校园网已在线",
        VpsNetState::Offline => "当前校园网未认证（可正常发起登录）",
        _ => status.message.as_str(),
    };
    Ok(format!("SSH 连通正常：{net_str}{gw_part}{ip_part}"))
}

fn interpret_probe_output(
    vps_id: &str,
    vps: &LabVpsProfile,
    campus_zone: CampusZone,
    out: &RemoteScriptOutput,
) -> LabVpsStatus {
    let now = Local::now().timestamp();
    let gw = verified_gateway_info(&out.portal_origin, campus_zone);
    let gw_short = gw
        .as_ref()
        .map(|g| g.short_name.clone())
        .unwrap_or_default();

    if let Some(chk) = &out.chkstatus {
        if chk.ok && (200..300).contains(&chk.status) {
            if let Some(detail) = parse_chkstatus_detail(&chk.body) {
                let ip = effective_vps_ip(vps, detail.portal_ip.as_deref(), &out.local_ip);
                let online_uid_masked = detail
                    .portal_uid
                    .as_deref()
                    .map(mask_student_id_head_tail)
                    .unwrap_or_default();
                let online_carrier = detail
                    .portal_carrier
                    .as_deref()
                    .map(carrier_display_name)
                    .unwrap_or("")
                    .to_string();
                let public_ip = detail.public_ip.unwrap_or_default();
                return LabVpsStatus {
                    vps_id: vps_id.to_string(),
                    state: if detail.online {
                        VpsNetState::Online
                    } else {
                        VpsNetState::Offline
                    },
                    portal_ip: ip,
                    gateway_label: gw_short,
                    rtt_ms: Some(chk.ms.max(1)),
                    owner: VpsSessionOwner::Unknown,
                    owner_account_label: String::new(),
                    online_uid_masked,
                    online_carrier,
                    public_ip,
                    message: if detail.online {
                        "校园网已在线".to_string()
                    } else {
                        "校园网未登录".to_string()
                    },
                    updated_at_unix: Some(now),
                };
            }
        }
    }

    if let Some(msft) = &out.msft {
        if msft.ok && msft.status == 200 && msft.body.trim() == crate::http::CONNECT_TEST_BODY {
            let ip = effective_vps_ip(vps, None, &out.local_ip);
            return LabVpsStatus {
                vps_id: vps_id.to_string(),
                state: VpsNetState::Online,
                portal_ip: ip,
                gateway_label: gw_short,
                rtt_ms: Some(msft.ms.max(1)),
                owner: VpsSessionOwner::Unknown,
                owner_account_label: String::new(),
                online_uid_masked: String::new(),
                online_carrier: String::new(),
                public_ip: String::new(),
                message: "公网探测已连通".to_string(),
                updated_at_unix: Some(now),
            };
        }
    }

    // 未探测到任何门户：可能只是网络波动或网关暂不可达，不能据此判定「已下线」
    let ip = effective_vps_ip(vps, None, &out.local_ip);
    LabVpsStatus {
        vps_id: vps_id.to_string(),
        state: VpsNetState::Unknown,
        portal_ip: ip,
        gateway_label: gw_short,
        rtt_ms: None,
        owner: VpsSessionOwner::Unknown,
        owner_account_label: String::new(),
        online_uid_masked: String::new(),
        online_carrier: String::new(),
        public_ip: String::new(),
        message: "未探测到校园网门户（可能网络波动）".to_string(),
        updated_at_unix: Some(now),
    }
}

/// 服务器登录/注销完成后的自助服务联动事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VpsAuthEvent {
    /// 服务器刚完成登录上线，触发后台重拉自助服务在线设备列表。
    LoggedIn,
    /// 服务器刚在门户成功下线，0ms 立即从内存「在线设备」列表中剔除该 IP。
    LoggedOutOptimistic { ip: String },
    /// 后台残留会话清理已完成，重新向自助服务同步最新在线终端与刚结算的月度流量。
    RefreshSelfService,
}

type StatusBroadcast = Arc<dyn Fn(Vec<LabVpsStatus>, Option<VpsOpFeedback>) + Send + Sync>;
type AuthEventHook = Arc<dyn Fn(VpsAuthEvent) + Send + Sync>;

const IDLE_STATUS_HINT: &str = "点击「检测」或「一键登录」查询服务器状态";

struct ManagerInner {
    statuses: HashMap<String, LabVpsStatus>,
    busy_ids: HashSet<String>,
    /// 记录本守护进程生命周期内由本机成功登录的 `vps_id -> (portal_ip, account_label)`。
    logged_in_by_us: HashMap<String, (String, String)>,
    /// 缓存每台服务器最近一次验证通过的认证网关源（加速后续登录/注销竞速）。
    known_origins: HashMap<String, String>,
    /// 最近一次同步的已登记服务器列表（决定广播顺序；不在列表中的 id 视为已删除）。
    configured: Vec<LabVpsProfile>,
    /// 弹出「强制注销确认」时门户显示的在线学号原值：用户确认后的强制注销只允许踢该学号（或本人学号），
    /// 防止确认期间服务器换人登录后被误踢。
    pending_force_uid: HashMap<String, String>,
}

impl ManagerInner {
    fn sync_configured(&mut self, configured: &[LabVpsProfile]) {
        self.configured = configured.to_vec();
        let valid: HashSet<&str> = configured.iter().map(|v| v.id.as_str()).collect();
        self.statuses.retain(|k, _| valid.contains(k.as_str()));
        self.logged_in_by_us
            .retain(|k, _| valid.contains(k.as_str()));
        self.known_origins.retain(|k, _| valid.contains(k.as_str()));
        self.pending_force_uid
            .retain(|k, _| valid.contains(k.as_str()));
    }

    fn is_configured(&self, vps_id: &str) -> bool {
        self.configured.iter().any(|v| v.id == vps_id)
    }

    fn forget(&mut self, vps_id: &str) {
        self.statuses.remove(vps_id);
        self.logged_in_by_us.remove(vps_id);
        self.known_origins.remove(vps_id);
        self.pending_force_uid.remove(vps_id);
    }

    fn ordered(&self) -> Vec<LabVpsStatus> {
        collect_ordered(&self.statuses, &self.configured)
    }
}

/// 守护进程侧超轻量实验室 VPS 状态与异步操作管理器（闲置时 0 后台线程、近 0 内存）。
pub struct LabVpsManager {
    inner: Mutex<ManagerInner>,
    broadcast: StatusBroadcast,
    auth_hook: Option<AuthEventHook>,
}

impl LabVpsManager {
    pub fn new(broadcast: StatusBroadcast) -> Self {
        Self {
            inner: Mutex::new(ManagerInner {
                statuses: HashMap::new(),
                busy_ids: HashSet::new(),
                logged_in_by_us: HashMap::new(),
                known_origins: HashMap::new(),
                configured: Vec::new(),
                pending_force_uid: HashMap::new(),
            }),
            broadcast,
            auth_hook: None,
        }
    }

    pub fn with_auth_event_hook(mut self, hook: AuthEventHook) -> Self {
        self.auth_hook = Some(hook);
        self
    }

    fn emit_auth_event(&self, ev: VpsAuthEvent) {
        if let Some(cb) = &self.auth_hook {
            cb(ev);
        }
    }

    /// 在持有 `inner` 锁期间广播：保证多线程并发完成时界面收到的状态序列与内部状态严格同序，
    /// 不会出现旧列表晚于新列表送达、服务器卡在「检测中」的情况。
    /// 广播回调（main.rs）只写入 `latest_lab_vps` 并投递 IPC，绝不回调本管理器，因此不会死锁。
    fn broadcast_locked(&self, guard: &ManagerInner, feedback: Option<VpsOpFeedback>) {
        (self.broadcast)(guard.ordered(), feedback);
    }

    fn remember_origin(&self, vps_id: &str, origin: &str, zone: CampusZone) {
        if verified_gateway_info(origin, zone).is_some() {
            self.inner
                .lock()
                .unwrap()
                .known_origins
                .insert(vps_id.to_string(), origin.trim().to_string());
        }
    }

    fn candidates_for_vps(&self, vps_id: &str, settings: &Settings) -> (Vec<String>, bool) {
        let (mut cands, sniff) =
            candidate_origins_for(settings.campus_zone, &settings.custom_portal_url);
        if let Some(known) = self
            .inner
            .lock()
            .unwrap()
            .known_origins
            .get(vps_id)
            .cloned()
        {
            if !known.is_empty() && !cands.iter().any(|c| c == &known) {
                cands.insert(0, known);
            } else if let Some(pos) = cands.iter().position(|c| c == &known) {
                // 若已知源本身是 HTTPS（或列表中无同主机 HTTPS），将其提前到首位直接秒命中
                if known.starts_with("https://") || pos > 0 && known.contains("192.168.125.21") {
                    cands.remove(pos);
                    cands.insert(0, known);
                }
            }
        }
        (cands, sniff)
    }

    /// 同步最新已登记服务器列表并返回按配置顺序排列的状态快照。
    pub fn snapshot(&self, configured: &[LabVpsProfile]) -> Vec<LabVpsStatus> {
        let mut guard = self.inner.lock().unwrap();
        guard.sync_configured(configured);
        guard.ordered()
    }

    /// 同步最新已登记服务器列表，并在持锁状态下向界面广播当前完整状态（供设置重载调用）。
    pub fn broadcast_current(&self, configured: &[LabVpsProfile]) {
        let mut guard = self.inner.lock().unwrap();
        guard.sync_configured(configured);
        self.broadcast_locked(&guard, None);
    }

    fn try_begin_op(
        &self,
        settings: &Settings,
        vps_id: &str,
        busy_state: VpsNetState,
        busy_msg: &str,
    ) -> Result<LabVpsProfile, String> {
        let vps = settings
            .find_vps(vps_id)
            .cloned()
            .ok_or_else(|| "未找到目标服务器配置".to_string())?;
        let mut guard = self.inner.lock().unwrap();
        if !guard.is_configured(&vps.id) {
            // 调用方的设置快照比管理器缓存更新（例如刚新增服务器、尚未收到设置重载）
            guard.sync_configured(&settings.lab_vps_list);
        }
        if !guard.busy_ids.insert(vps.id.clone()) {
            return Err(format!(
                "服务器「{}」正在执行操作，请稍候",
                vps.display_name()
            ));
        }
        let mut next_status =
            guard
                .statuses
                .get(&vps.id)
                .cloned()
                .unwrap_or_else(|| LabVpsStatus {
                    vps_id: vps.id.clone(),
                    ..Default::default()
                });
        next_status.state = busy_state;
        next_status.message = busy_msg.to_string();
        guard.statuses.insert(vps.id.clone(), next_status);
        self.broadcast_locked(&guard, None);
        Ok(vps)
    }

    fn finish_op(&self, vps_id: &str, status: LabVpsStatus, feedback: Option<VpsOpFeedback>) {
        let mut guard = self.inner.lock().unwrap();
        guard.busy_ids.remove(vps_id);
        let feedback = if guard.is_configured(vps_id) {
            guard.statuses.insert(vps_id.to_string(), status);
            feedback
        } else {
            // 操作期间该服务器已被删除：丢弃结果，避免已删除的服务器重新出现在界面
            guard.forget(vps_id);
            feedback.filter(|fb| matches!(fb, VpsOpFeedback::Toast { .. }))
        };
        self.broadcast_locked(&guard, feedback);
    }

    /// 后台线程创建失败时撤销 `try_begin_op` 的忙碌标记并恢复为可操作状态，返回错误文案。
    fn abort_spawn(&self, vps_id: &str, err: String) -> String {
        self.finish_op(
            vps_id,
            LabVpsStatus {
                vps_id: vps_id.to_string(),
                state: VpsNetState::Unknown,
                message: err.clone(),
                updated_at_unix: Some(Local::now().timestamp()),
                ..Default::default()
            },
            None,
        );
        err
    }

    fn finish_ssh_error(&self, vps: &LabVpsProfile, err: &str, portal_ip: String) {
        let status = LabVpsStatus {
            vps_id: vps.id.clone(),
            state: VpsNetState::SshError,
            portal_ip,
            message: err.to_string(),
            updated_at_unix: Some(Local::now().timestamp()),
            ..Default::default()
        };
        self.finish_op(
            &vps.id,
            status,
            Some(VpsOpFeedback::Toast {
                vps_id: vps.id.clone(),
                message: format!("{}：{err}", vps.display_name()),
                is_error: true,
            }),
        );
    }

    /// 异步检测单台实验室 VPS 的校园网在线状态与账号归属。
    pub fn spawn_probe(
        self: &Arc<Self>,
        settings: Settings,
        vps_id: String,
        silent_toast: bool,
    ) -> Result<(), String> {
        let vps = self.try_begin_op(
            &settings,
            &vps_id,
            VpsNetState::Checking,
            "正在通过 SSH 检测服务器校园网状态…",
        )?;
        let mgr = Arc::clone(self);
        let op_id = vps.id.clone();
        std::thread::Builder::new()
            .name("vps-probe".to_string())
            .spawn(move || mgr.run_probe(&settings, &vps, silent_toast))
            .map_err(|e| self.abort_spawn(&op_id, format!("启动服务器检测线程失败：{e}")))?;
        Ok(())
    }

    fn run_probe(&self, settings: &Settings, vps: &LabVpsProfile, silent_toast: bool) {
        let ssh_pwd = load_vps_ssh_password(vps);
        let (candidates, sniff_captive) = self.candidates_for_vps(&vps.id, settings);
        let req = RemoteScriptInput {
            op: "probe",
            candidates,
            sniff_captive,
            student_id: "",
            password: "",
            carrier: "",
            allowed_uids: Vec::new(),
            force_logout: false,
        };
        match execute_ssh_json(vps, ssh_pwd.as_deref(), &req) {
            Ok(out) => {
                self.remember_origin(&vps.id, &out.portal_origin, settings.campus_zone);
                let mut status = interpret_probe_output(&vps.id, vps, settings.campus_zone, &out);
                match status.state {
                    VpsNetState::Online => {
                        let raw_chk_uid = extract_chkstatus_uid(&out);
                        let raw_chk_carrier = extract_chkstatus_carrier(&out);
                        enrich_online_owner(
                            self,
                            settings,
                            vps,
                            raw_chk_uid.as_deref(),
                            raw_chk_carrier.as_deref(),
                            &mut status,
                        );
                    }
                    VpsNetState::Offline => {
                        self.inner.lock().unwrap().logged_in_by_us.remove(&vps.id);
                    }
                    // 未探测到门户（可能网络波动）：保留本机登录记忆，不当作已下线
                    _ => {}
                }
                logging::info(&format!(
                    "[LAB_VPS] 检测「{}」（{}）：{}",
                    vps.display_name(),
                    if status.portal_ip.is_empty() {
                        vps.host.as_str()
                    } else {
                        status.portal_ip.as_str()
                    },
                    status.message
                ));
                let fb = (!silent_toast).then(|| VpsOpFeedback::Toast {
                    vps_id: vps.id.clone(),
                    message: format!("{}：{}", vps.display_name(), status.message),
                    is_error: false,
                });
                self.finish_op(&vps.id, status, fb);
            }
            Err(err) => {
                logging::warn(&format!(
                    "[LAB_VPS] 检测「{}」失败：{err}",
                    vps.display_name()
                ));
                let status = LabVpsStatus {
                    vps_id: vps.id.clone(),
                    state: VpsNetState::SshError,
                    message: err.clone(),
                    updated_at_unix: Some(Local::now().timestamp()),
                    ..Default::default()
                };
                let fb = (!silent_toast).then(|| VpsOpFeedback::Toast {
                    vps_id: vps.id.clone(),
                    message: format!("{}：{err}", vps.display_name()),
                    is_error: true,
                });
                self.finish_op(&vps.id, status, fb);
            }
        }
    }

    /// 批量并行静默刷新全部已登记 VPS 的在线状态。
    pub fn probe_all(self: &Arc<Self>, settings: Settings, silent_toast: bool) {
        for vps in &settings.lab_vps_list {
            let _ = self.spawn_probe(settings.clone(), vps.id.clone(), silent_toast);
        }
    }

    /// 核心功能：先检测 VPS 当前是否已有校园网在线，若已在线则跳过登录，未在线再用指定账号登录。
    pub fn spawn_login(
        self: &Arc<Self>,
        settings: Settings,
        vps_id: String,
        account_id: String,
    ) -> Result<(), String> {
        let target_acc: AccountProfile = if !account_id.trim().is_empty() {
            settings
                .find_account(&account_id)
                .cloned()
                .ok_or_else(|| "未找到所选的校园网账号".to_string())?
        } else {
            let vps_ref = settings
                .find_vps(&vps_id)
                .ok_or_else(|| "未找到目标服务器配置".to_string())?;
            settings
                .resolve_vps_account(vps_ref)
                .cloned()
                .ok_or_else(|| "请先在设置中添加至少一个校园网账号".to_string())?
        };

        let campus_cred = credentials::load_for_account(&target_acc.id, &target_acc.student_id)?
            .filter(|c| c.matches_account(&target_acc.student_id))
            .ok_or_else(|| {
                format!(
                    "校园网账号「{}」尚未保存密码，请先在设置中补充密码",
                    settings.account_display_name(&target_acc)
                )
            })?;

        let acc_label = format!(
            "{}（{}）",
            settings.account_display_name(&target_acc),
            carrier_display_name(&target_acc.carrier)
        );
        let vps = self.try_begin_op(
            &settings,
            &vps_id,
            VpsNetState::Authenticating,
            &format!("正在检测在网状态并准备使用「{acc_label}」登录…"),
        )?;

        let mgr = Arc::clone(self);
        let op_id = vps.id.clone();
        std::thread::Builder::new()
            .name("vps-login".to_string())
            .spawn(move || mgr.run_login(&settings, &vps, &target_acc, &campus_cred, &acc_label))
            .map_err(|e| self.abort_spawn(&op_id, format!("启动服务器登录线程失败：{e}")))?;
        Ok(())
    }

    fn run_login(
        &self,
        settings: &Settings,
        vps: &LabVpsProfile,
        target_acc: &AccountProfile,
        campus_cred: &StoredCredential,
        acc_label: &str,
    ) {
        let ssh_pwd = load_vps_ssh_password(vps);
        let (candidates, sniff_captive) = self.candidates_for_vps(&vps.id, settings);
        let req = RemoteScriptInput {
            op: "login",
            candidates,
            sniff_captive,
            student_id: &target_acc.student_id,
            password: &campus_cred.password,
            carrier: &target_acc.carrier,
            allowed_uids: Vec::new(),
            force_logout: false,
        };

        match execute_ssh_json(vps, ssh_pwd.as_deref(), &req) {
            Ok(out) => {
                self.remember_origin(&vps.id, &out.portal_origin, settings.campus_zone);
                let (status, toast_msg, is_err) = handle_login_output(
                    self,
                    settings,
                    vps,
                    target_acc,
                    campus_cred,
                    acc_label,
                    &out,
                );
                let became_online = status.state == VpsNetState::Online;
                if is_err {
                    logging::warn(&format!("[LAB_VPS] {toast_msg}"));
                } else {
                    logging::info(&format!("[LAB_VPS] {toast_msg}"));
                }
                self.finish_op(
                    &vps.id,
                    status,
                    Some(VpsOpFeedback::Toast {
                        vps_id: vps.id.clone(),
                        message: toast_msg,
                        is_error: is_err,
                    }),
                );
                if became_online {
                    self.emit_auth_event(VpsAuthEvent::LoggedIn);
                }
            }
            Err(err) => {
                logging::warn(&format!(
                    "[LAB_VPS] 服务器「{}」SSH 登录执行失败：{err}",
                    vps.display_name()
                ));
                self.finish_ssh_error(vps, &err, String::new());
            }
        }
    }

    /// 注销实验室 VPS 的校园网连接（`force == false` 时自动执行防误踢他人校验）。
    pub fn spawn_logout(
        self: &Arc<Self>,
        settings: Settings,
        vps_id: String,
        force: bool,
    ) -> Result<(), String> {
        let vps = self.try_begin_op(
            &settings,
            &vps_id,
            VpsNetState::LoggingOut,
            if force {
                "正在强制注销服务器校园网连接…"
            } else {
                "正在核对在线归属并安全注销服务器校园网…"
            },
        )?;
        // 强制注销只在用户确认过的那次拦截基础上生效：带上当时门户显示的在线学号
        let confirmed_uid = if force {
            self.inner.lock().unwrap().pending_force_uid.remove(&vps.id)
        } else {
            None
        };

        let mgr = Arc::clone(self);
        let op_id = vps.id.clone();
        std::thread::Builder::new()
            .name("vps-logout".to_string())
            .spawn(move || mgr.run_logout(&settings, &vps, force, confirmed_uid))
            .map_err(|e| self.abort_spawn(&op_id, format!("启动服务器注销线程失败：{e}")))?;
        Ok(())
    }

    fn finish_confirm_force(
        &self,
        vps: &LabVpsProfile,
        current: LabVpsStatus,
        peer_account: String,
        reason: VpsLogoutBlockReason,
        shown_uid: Option<&str>,
    ) {
        {
            let mut g = self.inner.lock().unwrap();
            match shown_uid.map(str::trim).filter(|u| !u.is_empty()) {
                Some(uid) => {
                    g.pending_force_uid.insert(vps.id.clone(), uid.to_string());
                }
                None => {
                    g.pending_force_uid.remove(&vps.id);
                }
            }
        }
        let ip_copy = current.portal_ip.clone();
        self.finish_op(
            &vps.id,
            current,
            Some(VpsOpFeedback::ConfirmForceLogout {
                vps_id: vps.id.clone(),
                vps_name: vps.display_name(),
                portal_ip: ip_copy,
                peer_account,
                reason,
            }),
        );
    }

    fn run_logout(
        &self,
        settings: &Settings,
        vps: &LabVpsProfile,
        force: bool,
        confirmed_uid: Option<String>,
    ) {
        let ssh_pwd = load_vps_ssh_password(vps);
        let (candidates, sniff_captive) = self.candidates_for_vps(&vps.id, settings);
        let all_creds = collect_saved_credentials(settings, vps);
        let mut allowed_uids = own_account_uids(settings);
        if let Some(uid) = confirmed_uid
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            push_unique(&mut allowed_uids, uid);
        }
        let mut force_flag = force;
        let mut retried_own_uid = false;
        let mut attempts = 0u8;

        // 单次 SSH 内一次性完成：竞速探测网关 + 核对学号归属（防误踢同学）+ 发送门户注销 + 校验掉线；
        // 仅在「本人学号变体被拦截」或「需二次核对归属」时再发起一次
        let (out, current, chk_uid) = loop {
            attempts += 1;
            if attempts > 3 {
                let status = LabVpsStatus {
                    vps_id: vps.id.clone(),
                    state: VpsNetState::Unknown,
                    message: "注销流程未能完成归属核对，请稍后重试".to_string(),
                    updated_at_unix: Some(Local::now().timestamp()),
                    ..Default::default()
                };
                self.finish_op(
                    &vps.id,
                    status,
                    Some(VpsOpFeedback::Toast {
                        vps_id: vps.id.clone(),
                        message: format!(
                            "{}：注销流程未能完成归属核对，请稍后重试",
                            vps.display_name()
                        ),
                        is_error: true,
                    }),
                );
                return;
            }
            let req = RemoteScriptInput {
                op: "logout",
                candidates: candidates.clone(),
                sniff_captive,
                student_id: "",
                password: "",
                carrier: "",
                allowed_uids: allowed_uids.clone(),
                force_logout: force_flag,
            };
            let out = match execute_ssh_json(vps, ssh_pwd.as_deref(), &req) {
                Ok(o) => o,
                Err(err) => {
                    logging::warn(&format!(
                        "[LAB_VPS] 注销服务器「{}」失败：{err}",
                        vps.display_name()
                    ));
                    self.finish_ssh_error(vps, &err, String::new());
                    return;
                }
            };
            self.remember_origin(&vps.id, &out.portal_origin, settings.campus_zone);

            let mut current = interpret_probe_output(&vps.id, vps, settings.campus_zone, &out);
            let chk_uid = extract_chkstatus_uid(&out);
            let chk_carrier = extract_chkstatus_carrier(&out);

            match out.action.as_str() {
                "already_offline" => {
                    {
                        let mut g = self.inner.lock().unwrap();
                        g.logged_in_by_us.remove(&vps.id);
                        g.pending_force_uid.remove(&vps.id);
                    }
                    current.state = VpsNetState::Offline;
                    current.message = "服务器当前本就处于未登录状态".to_string();
                    let msg = format!("{}：当前未登录校园网，无需注销", vps.display_name());
                    self.finish_op(
                        &vps.id,
                        current,
                        Some(VpsOpFeedback::Toast {
                            vps_id: vps.id.clone(),
                            message: msg,
                            is_error: false,
                        }),
                    );
                    return;
                }
                "no_portal" => {
                    // 门户不可达 ≠ 已下线：保留本机登录记忆，明确告知注销未执行
                    current.state = VpsNetState::Unknown;
                    current.message = "未能连接校园网门户，注销未执行（可能网络波动）".to_string();
                    let msg = format!("{}：未能连接校园网门户，注销未执行", vps.display_name());
                    logging::warn(&format!("[LAB_VPS] {msg}"));
                    self.finish_op(
                        &vps.id,
                        current,
                        Some(VpsOpFeedback::Toast {
                            vps_id: vps.id.clone(),
                            message: msg,
                            is_error: true,
                        }),
                    );
                    return;
                }
                "blocked_other_uid" => {
                    let classified = classify_uid_against_settings(
                        settings,
                        chk_uid.as_deref(),
                        chk_carrier.as_deref(),
                    );
                    if let (Some((true, _)), Some(raw)) = (classified.as_ref(), chk_uid.as_deref())
                    {
                        if !retried_own_uid {
                            // 门户回传的其实是本人学号（如带运营商后缀的变体）：补入白名单后重新发起，不弹防误踢确认
                            retried_own_uid = true;
                            push_unique(&mut allowed_uids, raw.trim());
                            continue;
                        }
                    }
                    let peer_label = classified.map(|(_, lbl)| lbl).unwrap_or_default();
                    current.owner = VpsSessionOwner::OtherUser;
                    current.owner_account_label = peer_label.clone();
                    current.message = if peer_label.is_empty() {
                        "当前由实验室其他同学账号在线（已拦截自动注销）".to_string()
                    } else {
                        format!("当前由其他同学（{peer_label}）在线（已拦截自动注销）")
                    };
                    logging::info(&format!(
                        "[LAB_VPS] 拦截注销「{}」（{}）：检测到非本人账号在线 {}",
                        vps.display_name(),
                        current.portal_ip,
                        peer_label
                    ));
                    self.finish_confirm_force(
                        vps,
                        current,
                        peer_label,
                        VpsLogoutBlockReason::OtherUserOnline,
                        chk_uid.as_deref(),
                    );
                    return;
                }
                "need_host_verify" => {
                    // 极少数未回传 uid 的网关兜底：查自助服务或本轮已记录会话核对归属
                    let remembered_ours = self
                        .inner
                        .lock()
                        .unwrap()
                        .logged_in_by_us
                        .get(&vps.id)
                        .is_some_and(|(ip, _)| !ip.is_empty() && *ip == current.portal_ip);
                    let pref_pair = all_creds.first().map(|(c, l)| (c, l.clone()));
                    let rest = if all_creds.len() > 1 {
                        &all_creds[1..]
                    } else {
                        &[]
                    };
                    let (ownership, matched_label) =
                        verify_ip_ownership(&current.portal_ip, pref_pair, rest);
                    match ownership {
                        AccountOwnershipCheck::OwnedByCurrent { .. } => {}
                        AccountOwnershipCheck::OwnedByOther => {
                            current.owner = VpsSessionOwner::OtherUser;
                            current.owner_account_label = matched_label.clone();
                            current.message =
                                "当前由实验室其他同学账号在线（已拦截自动注销）".to_string();
                            self.finish_confirm_force(
                                vps,
                                current,
                                matched_label,
                                VpsLogoutBlockReason::OtherUserOnline,
                                None,
                            );
                            return;
                        }
                        AccountOwnershipCheck::Unverified if !remembered_ours => {
                            current.owner = VpsSessionOwner::Unknown;
                            current.message = "暂无法核对在线账号归属，待确认后注销".to_string();
                            self.finish_confirm_force(
                                vps,
                                current,
                                String::new(),
                                VpsLogoutBlockReason::OwnershipUnverified,
                                None,
                            );
                            return;
                        }
                        AccountOwnershipCheck::Unverified => {}
                    }
                    // 归属核对通过：仍携带本人学号白名单发起强制注销，若期间门户出现他人学号，脚本照样拒绝
                    force_flag = true;
                    continue;
                }
                _ => break (out, current, chk_uid),
            }
        };

        let still_online = out
            .post_chkstatus
            .as_ref()
            .filter(|s| s.ok && (200..300).contains(&s.status))
            .and_then(|s| parse_chkstatus_detail(&s.body))
            .is_some_and(|d| d.online);
        let gw_short = verified_gateway_info(&out.portal_origin, settings.campus_zone)
            .map(|g| g.short_name)
            .unwrap_or(current.gateway_label);

        let matched_cred = chk_uid
            .as_deref()
            .map(norm_uid)
            .filter(|u| !u.is_empty())
            .and_then(|u| all_creds.iter().find(|(c, _)| norm_uid(&c.username) == u))
            .or_else(|| (!force).then(|| all_creds.first()).flatten())
            .map(|(c, _)| c.clone());

        if still_online {
            // 若网关首次 logout 后仍显示在线，尝试通过自助服务补踢一次同 IP 会话
            let mut cleared_via_ss = false;
            if let Some(cred) = &matched_cred {
                if !current.portal_ip.is_empty()
                    && self_service::kick_ip_sessions(cred, &current.portal_ip).is_ok_and(|n| n > 0)
                {
                    cleared_via_ss = true;
                }
            }
            if !cleared_via_ss {
                let msg = "已发送注销请求，但门户仍显示服务器在线，请稍后复检".to_string();
                let status = LabVpsStatus {
                    vps_id: vps.id.clone(),
                    state: VpsNetState::Online,
                    portal_ip: current.portal_ip,
                    gateway_label: gw_short,
                    rtt_ms: None,
                    owner: VpsSessionOwner::Unknown,
                    message: msg.clone(),
                    updated_at_unix: Some(Local::now().timestamp()),
                    ..Default::default()
                };
                self.finish_op(
                    &vps.id,
                    status,
                    Some(VpsOpFeedback::Toast {
                        vps_id: vps.id.clone(),
                        message: format!("{}：{msg}", vps.display_name()),
                        is_error: true,
                    }),
                );
                return;
            }
        }

        // 立即向界面返回离线完成态，并 0ms 乐观剔除「在线设备」列表中的该服务器 IP
        {
            let mut g = self.inner.lock().unwrap();
            g.logged_in_by_us.remove(&vps.id);
            g.pending_force_uid.remove(&vps.id);
        }
        let logged_out_ip = if !current.portal_ip.trim().is_empty() {
            current.portal_ip.trim().to_string()
        } else {
            vps.host.trim().to_string()
        };
        let status = LabVpsStatus {
            vps_id: vps.id.clone(),
            state: VpsNetState::Offline,
            portal_ip: current.portal_ip,
            gateway_label: gw_short,
            rtt_ms: None,
            owner: VpsSessionOwner::Unknown,
            owner_account_label: String::new(),
            message: "已注销校园网连接".to_string(),
            updated_at_unix: Some(Local::now().timestamp()),
            ..Default::default()
        };
        logging::info(&format!(
            "[LAB_VPS] 已注销服务器「{}」（{}）校园网连接",
            vps.display_name(),
            status.portal_ip
        ));
        self.finish_op(
            &vps.id,
            status,
            Some(VpsOpFeedback::Toast {
                vps_id: vps.id.clone(),
                message: format!("已注销服务器「{}」的校园网连接", vps.display_name()),
                is_error: false,
            }),
        );
        self.emit_auth_event(VpsAuthEvent::LoggedOutOptimistic {
            ip: logged_out_ip.clone(),
        });

        // 后台非阻塞清理 172.16.4.2 可能残留的双 BRAS 镜像会话，随后刷新在线设备与最新月度结算流量
        if let Some(cred) = matched_cred {
            if !logged_out_ip.is_empty() {
                let _ = self_service::kick_ip_sessions(&cred, &logged_out_ip);
            }
        }
        self.emit_auth_event(VpsAuthEvent::RefreshSelfService);
    }

    /// 供「在线设备」卡片在踢下线某台已登记服务器时同步联动调用：
    /// 先由服务器本机视角直接向校园网 Dr.COM 网关发送 `/drcom/logout`（与左卡「注销」同等高可靠），
    /// 并静默把左卡状态同步为 `Offline`，返回是否已由网关确认离线。
    pub fn try_direct_drcom_logout(&self, settings: &Settings, vps_id: &str) -> bool {
        let Ok(vps) = self.try_begin_op(
            settings,
            vps_id,
            VpsNetState::LoggingOut,
            "正在同步注销服务器校园网会话…",
        ) else {
            return false;
        };

        let ssh_pwd = load_vps_ssh_password(&vps);
        let (candidates, sniff_captive) = self.candidates_for_vps(&vps.id, settings);
        let req = RemoteScriptInput {
            op: "logout",
            candidates,
            sniff_captive,
            student_id: "",
            password: "",
            carrier: "",
            allowed_uids: own_account_uids(settings),
            force_logout: false,
        };

        match execute_ssh_json(&vps, ssh_pwd.as_deref(), &req) {
            Ok(out) => {
                self.remember_origin(&vps.id, &out.portal_origin, settings.campus_zone);
                let current = interpret_probe_output(&vps.id, &vps, settings.campus_zone, &out);
                let gw_short = verified_gateway_info(&out.portal_origin, settings.campus_zone)
                    .map(|g| g.short_name)
                    .unwrap_or_else(|| current.gateway_label.clone());

                if out.action == "no_portal" {
                    // 门户不可达：注销未执行，保留本机登录记忆
                    let status = LabVpsStatus {
                        vps_id: vps.id.clone(),
                        state: VpsNetState::Unknown,
                        portal_ip: current.portal_ip,
                        gateway_label: gw_short,
                        message: "未能连接校园网门户，注销未执行（可能网络波动）".to_string(),
                        updated_at_unix: Some(Local::now().timestamp()),
                        ..Default::default()
                    };
                    self.finish_op(&vps.id, status, None);
                    return false;
                }

                let confirmed_offline = out.action == "already_offline"
                    || (out.action == "logout_sent"
                        && out
                            .post_chkstatus
                            .as_ref()
                            .filter(|s| s.ok && (200..300).contains(&s.status))
                            .and_then(|s| parse_chkstatus_detail(&s.body))
                            .is_some_and(|d| !d.online));

                if confirmed_offline {
                    {
                        let mut g = self.inner.lock().unwrap();
                        g.logged_in_by_us.remove(&vps.id);
                        g.pending_force_uid.remove(&vps.id);
                    }
                    let status = LabVpsStatus {
                        vps_id: vps.id.clone(),
                        state: VpsNetState::Offline,
                        portal_ip: current.portal_ip,
                        gateway_label: gw_short,
                        message: "已注销校园网连接".to_string(),
                        updated_at_unix: Some(Local::now().timestamp()),
                        ..Default::default()
                    };
                    self.finish_op(&vps.id, status, None);
                    true
                } else {
                    let mut st = current;
                    let chk_uid = extract_chkstatus_uid(&out);
                    let chk_carrier = extract_chkstatus_carrier(&out);
                    if st.state == VpsNetState::Online {
                        enrich_online_owner(
                            self,
                            settings,
                            &vps,
                            chk_uid.as_deref(),
                            chk_carrier.as_deref(),
                            &mut st,
                        );
                    }
                    self.finish_op(&vps.id, st, None);
                    false
                }
            }
            Err(err) => {
                let status = LabVpsStatus {
                    vps_id: vps.id.clone(),
                    state: VpsNetState::SshError,
                    message: err,
                    updated_at_unix: Some(Local::now().timestamp()),
                    ..Default::default()
                };
                self.finish_op(&vps.id, status, None);
                false
            }
        }
    }
}

fn collect_ordered(
    map: &HashMap<String, LabVpsStatus>,
    configured: &[LabVpsProfile],
) -> Vec<LabVpsStatus> {
    configured
        .iter()
        .map(|v| {
            map.get(&v.id).cloned().unwrap_or_else(|| LabVpsStatus {
                vps_id: v.id.clone(),
                state: VpsNetState::Unknown,
                message: IDLE_STATUS_HINT.to_string(),
                ..Default::default()
            })
        })
        .collect()
}

fn load_vps_ssh_password(vps: &LabVpsProfile) -> Option<String> {
    if vps.auth_mode != VpsAuthMode::Password {
        return None;
    }
    credentials::load_for_vps(&vps.id, &vps.ssh_user)
        .ok()
        .flatten()
        .map(|c| c.password)
        .filter(|p| !p.is_empty())
}

fn collect_saved_credentials(
    settings: &Settings,
    vps: &LabVpsProfile,
) -> Vec<(StoredCredential, String)> {
    let mut out = Vec::new();
    if let Some(pref) = settings.resolve_vps_account(vps) {
        if let Ok(Some(cred)) = credentials::load_for_account(&pref.id, &pref.student_id) {
            if cred.matches_account(&pref.student_id) {
                out.push((cred, settings.account_display_name(pref)));
            }
        }
    }
    for acc in &settings.accounts {
        if out.iter().any(|(c, _)| c.username == acc.student_id.trim()) {
            continue;
        }
        if let Ok(Some(cred)) = credentials::load_for_account(&acc.id, &acc.student_id) {
            if cred.matches_account(&acc.student_id) {
                out.push((cred, settings.account_display_name(acc)));
            }
        }
    }
    out
}

fn extract_chkstatus_uid(out: &RemoteScriptOutput) -> Option<String> {
    out.chkstatus
        .as_ref()
        .filter(|s| s.ok && (200..300).contains(&s.status))
        .and_then(|s| parse_chkstatus_detail(&s.body))
        .and_then(|d| d.portal_uid)
}

fn extract_chkstatus_carrier(out: &RemoteScriptOutput) -> Option<String> {
    out.chkstatus
        .as_ref()
        .filter(|s| s.ok && (200..300).contains(&s.status))
        .and_then(|s| parse_chkstatus_detail(&s.body))
        .and_then(|d| d.portal_carrier)
}

/// 学号归一化：去掉门户可能附带的运营商后缀（如 `2024010615@unicom`）、首尾空白并统一小写。
fn norm_uid(raw: &str) -> String {
    raw.trim()
        .split('@')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
}

fn push_unique(list: &mut Vec<String>, value: &str) {
    if !value.is_empty() && !list.iter().any(|x| x == value) {
        list.push(value.to_string());
    }
}

/// 汇总本机已保存的全部本人学号（含去后缀的裸学号），作为远端注销归属白名单。
fn own_account_uids(settings: &Settings) -> Vec<String> {
    let mut out = Vec::new();
    for acc in &settings.accounts {
        let sid = acc.student_id.trim();
        if sid.is_empty() {
            continue;
        }
        push_unique(&mut out, sid);
        if let Some((bare, _)) = sid.split_once('@') {
            push_unique(&mut out, bare.trim());
        }
    }
    out
}

/// 根据门户 `chkstatus` 返回的 `uid` 与本地已保存账号直接比对归属（忽略 `@运营商` 后缀与大小写）：
/// 返回 `Some((true, 本人展示标签))` 或 `Some((false, 他人脱敏学号+出口标签))`。
fn classify_uid_against_settings(
    settings: &Settings,
    raw_uid: Option<&str>,
    raw_carrier: Option<&str>,
) -> Option<(bool, String)> {
    let uid = raw_uid?.trim();
    let uid_norm = norm_uid(uid);
    if uid_norm.is_empty() || settings.accounts.is_empty() {
        return None;
    }
    let bare_uid = uid.split('@').next().unwrap_or(uid).trim();
    let carrier_lbl = raw_carrier.map(carrier_display_name).unwrap_or("");
    if let Some(exact) = raw_carrier.and_then(|car| {
        settings
            .accounts
            .iter()
            .find(|a| norm_uid(&a.student_id) == uid_norm && a.carrier == car)
    }) {
        let disp = settings.account_display_name(exact);
        let full = if disp == carrier_lbl || carrier_lbl.is_empty() {
            disp
        } else {
            format!("{disp} · {carrier_lbl}")
        };
        return Some((true, full));
    }
    if let Some(any_same_sid) = settings
        .accounts
        .iter()
        .find(|a| norm_uid(&a.student_id) == uid_norm)
    {
        let disp = if !any_same_sid.remark.trim().is_empty() {
            any_same_sid.remark.trim().to_string()
        } else {
            mask_student_id_head_tail(bare_uid)
        };
        let full = if carrier_lbl.is_empty() {
            disp
        } else {
            format!("{disp} · {carrier_lbl}")
        };
        return Some((true, full));
    }

    let masked = mask_student_id_head_tail(bare_uid);
    let peer_desc = if carrier_lbl.is_empty() {
        masked
    } else {
        format!("{masked} · {carrier_lbl}")
    };
    Some((false, peer_desc))
}

fn enrich_online_owner(
    mgr: &LabVpsManager,
    settings: &Settings,
    vps: &LabVpsProfile,
    raw_chk_uid: Option<&str>,
    raw_chk_carrier: Option<&str>,
    status: &mut LabVpsStatus,
) {
    if let Some((is_ours, label)) =
        classify_uid_against_settings(settings, raw_chk_uid, raw_chk_carrier)
    {
        if is_ours {
            status.owner = VpsSessionOwner::CurrentUser;
            status.owner_account_label = label.clone();
            status.message = format!("校园网在线（本人：{label}）");
        } else {
            mgr.inner.lock().unwrap().logged_in_by_us.remove(&vps.id);
            status.owner = VpsSessionOwner::OtherUser;
            status.owner_account_label = label.clone();
            status.message = format!("校园网已在线（其他同学：{label}）");
        }
        return;
    }

    let all_creds = collect_saved_credentials(settings, vps);
    let pref_pair = all_creds.first().map(|(c, l)| (c, l.clone()));
    let rest = if all_creds.len() > 1 {
        &all_creds[1..]
    } else {
        &[]
    };
    let (ownership, label) = verify_ip_ownership(&status.portal_ip, pref_pair, rest);
    match ownership {
        AccountOwnershipCheck::OwnedByCurrent { .. } => {
            status.owner = VpsSessionOwner::CurrentUser;
            status.owner_account_label = label.clone();
            status.message = if label.is_empty() {
                "校园网在线（本人账号）".to_string()
            } else {
                format!("校园网在线（本人：{label}）")
            };
        }
        AccountOwnershipCheck::OwnedByOther => {
            mgr.inner.lock().unwrap().logged_in_by_us.remove(&vps.id);
            status.owner = VpsSessionOwner::OtherUser;
            status.owner_account_label.clear();
            status.message = "校园网已在线（由实验室其他同学登录）".to_string();
        }
        AccountOwnershipCheck::Unverified => {
            if let Some((ip, rem_lbl)) = mgr
                .inner
                .lock()
                .unwrap()
                .logged_in_by_us
                .get(&vps.id)
                .cloned()
            {
                if ip.is_empty() || ip == status.portal_ip {
                    status.owner = VpsSessionOwner::CurrentUser;
                    status.owner_account_label = rem_lbl.clone();
                    status.message = format!("校园网在线（{rem_lbl}）");
                }
            }
        }
    }
}

fn handle_login_output(
    mgr: &LabVpsManager,
    settings: &Settings,
    vps: &LabVpsProfile,
    target_acc: &AccountProfile,
    campus_cred: &StoredCredential,
    acc_label: &str,
    out: &RemoteScriptOutput,
) -> (LabVpsStatus, String, bool) {
    let now = Local::now().timestamp();
    let gw_short = verified_gateway_info(&out.portal_origin, settings.campus_zone)
        .map(|g| g.short_name)
        .unwrap_or_default();

    match out.action.as_str() {
        "already_online" => {
            let mut status = interpret_probe_output(&vps.id, vps, settings.campus_zone, out);
            status.state = VpsNetState::Online;
            let chk_uid = extract_chkstatus_uid(out);
            let chk_carrier = extract_chkstatus_carrier(out);
            enrich_online_owner(
                mgr,
                settings,
                vps,
                chk_uid.as_deref(),
                chk_carrier.as_deref(),
                &mut status,
            );
            let toast = match status.owner {
                VpsSessionOwner::CurrentUser => {
                    let who = if status.owner_account_label.is_empty() {
                        "本人账号".to_string()
                    } else {
                        format!("本人：{}", status.owner_account_label)
                    };
                    status.message = format!("已有校园网在线（{who}），无需重复登录");
                    if status.owner_account_label.is_empty() {
                        format!("{}：已在你的账号下联网，无需重复登录", vps.display_name())
                    } else {
                        format!(
                            "{}：已在你的账号（{}）下联网，无需重复登录",
                            vps.display_name(),
                            status.owner_account_label
                        )
                    }
                }
                VpsSessionOwner::OtherUser => {
                    let who = if status.owner_account_label.is_empty() {
                        "其他同学已登录".to_string()
                    } else {
                        format!("其他同学：{}", status.owner_account_label)
                    };
                    status.message = format!("已有校园网在线（{who}），已跳过登录");
                    if status.owner_account_label.is_empty() {
                        format!(
                            "{}：当前已有其他同学登录校园网，无需重复登录",
                            vps.display_name()
                        )
                    } else {
                        format!(
                            "{}：当前已有其他同学（{}）在线，无需重复登录",
                            vps.display_name(),
                            status.owner_account_label
                        )
                    }
                }
                VpsSessionOwner::Unknown => {
                    status.message = "已有校园网在线，已跳过重复登录".to_string();
                    format!("{}：当前已有校园网在线，无需重复登录", vps.display_name())
                }
            };
            (status, toast, false)
        }
        "no_portal" => {
            // 门户不可达不等于离线：标记为未知态，交由用户稍后重试
            let ip = effective_vps_ip(vps, None, &out.local_ip);
            let msg = "服务器未探测到可达的师大校园网认证网关（可能网络波动）".to_string();
            let status = LabVpsStatus {
                vps_id: vps.id.clone(),
                state: VpsNetState::Unknown,
                portal_ip: ip,
                gateway_label: gw_short,
                rtt_ms: None,
                owner: VpsSessionOwner::Unknown,
                owner_account_label: String::new(),
                message: msg.clone(),
                updated_at_unix: Some(now),
                ..Default::default()
            };
            (status, format!("{}：{msg}", vps.display_name()), true)
        }
        _ => {
            let ip = effective_vps_ip(
                vps,
                (!out.used_ip.is_empty()).then_some(out.used_ip.as_str()),
                &out.local_ip,
            );
            let Some(login_resp) = &out.login_resp else {
                let msg = "认证请求未收到网关响应".to_string();
                let status = LabVpsStatus {
                    vps_id: vps.id.clone(),
                    state: VpsNetState::Offline,
                    portal_ip: ip,
                    gateway_label: gw_short,
                    rtt_ms: None,
                    owner: VpsSessionOwner::Unknown,
                    owner_account_label: String::new(),
                    message: msg.clone(),
                    updated_at_unix: Some(now),
                    ..Default::default()
                };
                return (status, format!("{}：{msg}", vps.display_name()), true);
            };

            if !login_resp.ok {
                let msg = format!("请求校园网网关失败：{}", login_resp.error);
                let status = LabVpsStatus {
                    vps_id: vps.id.clone(),
                    state: VpsNetState::Offline,
                    portal_ip: ip,
                    gateway_label: gw_short,
                    rtt_ms: None,
                    owner: VpsSessionOwner::Unknown,
                    owner_account_label: String::new(),
                    message: msg.clone(),
                    updated_at_unix: Some(now),
                    ..Default::default()
                };
                return (status, format!("{}：{msg}", vps.display_name()), true);
            }

            let parsed_reply = (200..300)
                .contains(&login_resp.status)
                .then(|| {
                    parse_drcom_reply_sanitized(
                        &login_resp.body,
                        &[&target_acc.student_id, &campus_cred.password],
                    )
                })
                .flatten();

            match parsed_reply {
                Some((true, _, _)) => {
                    let post_detail = out
                        .post_chkstatus
                        .as_ref()
                        .filter(|s| s.ok && (200..300).contains(&s.status))
                        .and_then(|s| parse_chkstatus_detail(&s.body));
                    let final_ip = post_detail
                        .as_ref()
                        .and_then(|d| d.portal_ip.clone())
                        .unwrap_or(ip);
                    let online_uid_masked = post_detail
                        .as_ref()
                        .and_then(|d| d.portal_uid.as_deref())
                        .map(mask_student_id_head_tail)
                        .unwrap_or_else(|| mask_student_id_head_tail(&target_acc.student_id));
                    let online_carrier = post_detail
                        .as_ref()
                        .and_then(|d| d.portal_carrier.as_deref())
                        .or(Some(target_acc.carrier.as_str()))
                        .map(carrier_display_name)
                        .unwrap_or("")
                        .to_string();
                    let public_ip = post_detail
                        .as_ref()
                        .and_then(|d| d.public_ip.clone())
                        .unwrap_or_default();
                    let rtt = out
                        .post_chkstatus
                        .as_ref()
                        .map(|s| s.ms.max(1))
                        .or(Some(login_resp.ms.max(1)));

                    mgr.inner
                        .lock()
                        .unwrap()
                        .logged_in_by_us
                        .insert(vps.id.clone(), (final_ip.clone(), acc_label.to_string()));

                    let msg = format!("已使用「{acc_label}」登录成功");
                    let status = LabVpsStatus {
                        vps_id: vps.id.clone(),
                        state: VpsNetState::Online,
                        portal_ip: final_ip,
                        gateway_label: gw_short,
                        rtt_ms: rtt,
                        owner: VpsSessionOwner::CurrentUser,
                        owner_account_label: acc_label.to_string(),
                        online_uid_masked,
                        online_carrier,
                        public_ip,
                        message: msg.clone(),
                        updated_at_unix: Some(now),
                    };
                    (status, format!("{}：{msg}", vps.display_name()), false)
                }
                Some((false, err_msg, _)) => {
                    let status = LabVpsStatus {
                        vps_id: vps.id.clone(),
                        state: VpsNetState::Offline,
                        portal_ip: ip,
                        gateway_label: gw_short,
                        rtt_ms: Some(login_resp.ms.max(1)),
                        owner: VpsSessionOwner::Unknown,
                        owner_account_label: String::new(),
                        message: format!("登录被拒：{err_msg}"),
                        updated_at_unix: Some(now),
                        ..Default::default()
                    };
                    (
                        status,
                        format!("{} 登录失败：{err_msg}", vps.display_name()),
                        true,
                    )
                }
                None => {
                    let msg = format!("无法识别门户认证响应（HTTP {}）", login_resp.status);
                    let status = LabVpsStatus {
                        vps_id: vps.id.clone(),
                        state: VpsNetState::Offline,
                        portal_ip: ip,
                        gateway_label: gw_short,
                        rtt_ms: None,
                        owner: VpsSessionOwner::Unknown,
                        owner_account_label: String::new(),
                        message: msg.clone(),
                        updated_at_unix: Some(now),
                        ..Default::default()
                    };
                    (status, format!("{}：{msg}", vps.display_name()), true)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 极简 POSIX `sh` 分词器（单引号、双引号、反斜杠与 `;`），用于验证远端命令的转义往返。
    fn posix_words(s: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut cur = String::new();
        let mut has = false;
        let mut it = s.chars().peekable();
        while let Some(c) = it.next() {
            match c {
                '\'' => {
                    has = true;
                    for q in it.by_ref() {
                        if q == '\'' {
                            break;
                        }
                        cur.push(q);
                    }
                }
                '"' => {
                    has = true;
                    while let Some(q) = it.next() {
                        match q {
                            '"' => break,
                            '\\' => match it.peek() {
                                Some(&n) if matches!(n, '"' | '\\' | '$' | '`') => {
                                    cur.push(n);
                                    it.next();
                                }
                                _ => cur.push('\\'),
                            },
                            _ => cur.push(q),
                        }
                    }
                }
                '\\' => {
                    has = true;
                    if let Some(n) = it.next() {
                        cur.push(n);
                    }
                }
                ';' => {
                    if has {
                        words.push(std::mem::take(&mut cur));
                        has = false;
                    }
                    words.push(";".to_string());
                }
                c if c.is_whitespace() => {
                    if has {
                        words.push(std::mem::take(&mut cur));
                        has = false;
                    }
                }
                _ => {
                    has = true;
                    cur.push(c);
                }
            }
        }
        if has {
            words.push(cur);
        }
        words
    }

    #[test]
    fn sh_single_quote_round_trips_strings_with_quotes() {
        for sample in [
            "plain",
            "it's",
            "a'b'c",
            "''",
            "print(\"x\"); exec('y') $HOME `id` \\n",
        ] {
            assert_eq!(
                posix_words(&sh_single_quote(sample)),
                vec![sample.to_string()]
            );
        }
    }

    #[test]
    fn remote_command_runs_under_posix_sh_with_safe_quoting() {
        let cmd = remote_sh_command();
        // 单行、无变量展开、无双引号：bash/zsh/fish/tcsh 登录 Shell 都按字面量把脚本交给 sh
        assert!(!cmd.contains('\n'));
        assert!(!cmd.contains('$'));
        assert!(!cmd.contains('"'));
        assert_eq!(cmd.matches('\\').count(), cmd.matches("'\\''").count());

        let outer = posix_words(&cmd);
        assert_eq!(outer.len(), 3, "{outer:?}");
        assert_eq!(outer[0], "sh");
        assert_eq!(outer[1], "-c");
        let inner = posix_words(&outer[2]);
        let c_pos = inner
            .iter()
            .position(|w| w == "-c")
            .expect("python3 -c present");
        assert_eq!(inner[c_pos - 1], "python3");
        assert_eq!(inner[c_pos + 1], REMOTE_PY_BOOTSTRAP);
        assert!(inner.iter().any(|w| w == NO_PYTHON_MARKER));
    }

    #[test]
    fn base64_encoder_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode("校园".as_bytes()), "5qCh5Zut");
    }

    #[test]
    fn askpass_only_answers_password_prompt_of_expected_destination() {
        let dest = "root@172.18.121.35";
        assert!(askpass_prompt_allowed(
            "root@172.18.121.35's password: ",
            dest
        ));
        assert!(askpass_prompt_allowed(
            "(root@172.18.121.35) Password: ",
            dest
        ));
        assert!(askpass_prompt_allowed(
            "ROOT@172.18.121.35's password:",
            dest
        ));
        assert!(askpass_prompt_allowed("Password: ", dest));
        // 跳板机 / 其他主机 / 前缀相同的其他 IP 一律拒绝
        assert!(!askpass_prompt_allowed(
            "jump@gate.gxnu.edu.cn's password: ",
            dest
        ));
        assert!(!askpass_prompt_allowed(
            "root@172.18.121.3's password: ",
            dest
        ));
        assert!(!askpass_prompt_allowed(
            "root@172.18.121.355's password: ",
            dest
        ));
        assert!(!askpass_prompt_allowed(
            "xroot@172.18.121.35's password: ",
            dest
        ));
        // 主机指纹确认与私钥口令绝不应答
        assert!(!askpass_prompt_allowed(
            "Are you sure you want to continue connecting (yes/no/[fingerprint])?",
            dest
        ));
        assert!(!askpass_prompt_allowed(
            "Enter passphrase for key 'C:\\Users\\a/.ssh/id_ed25519': ",
            dest
        ));
        // 未提供期望目标时拒绝一切
        assert!(!askpass_prompt_allowed("Password: ", ""));
        assert!(!askpass_prompt_allowed("root@h's password: ", "h"));
    }

    #[test]
    fn parses_ssh_g_output_and_detects_proxy_routing() {
        let direct = "user lab\nhostname 172.16.24.88\nport 2222\nproxycommand none\n";
        assert_eq!(
            parse_ssh_g_output(direct),
            SshEffectiveTarget {
                user: "lab".into(),
                hostname: "172.16.24.88".into(),
                proxied: false,
            }
        );
        let jumped = "user root\r\nhostname 10.0.0.5\r\nproxyjump gate@jump.gxnu.edu.cn\r\n";
        let t = parse_ssh_g_output(jumped);
        assert!(t.proxied);
        assert_eq!(t.hostname, "10.0.0.5");
        assert!(parse_ssh_g_output("proxycommand ssh -W %h:%p gate\n").proxied);
    }

    #[test]
    fn pipe_drain_reads_to_eof_and_keeps_only_tail() {
        let mut data = vec![b'x'; 200 * 1024];
        data.extend_from_slice(b"\nGXNU_VPS_JSON:{}\n");
        let total = data.len();
        let tail = drain_pipe_keep_tail(std::io::Cursor::new(data), 1024);
        assert_eq!(tail.len(), 1024);
        assert!(tail.ends_with(b"GXNU_VPS_JSON:{}\n"));
        assert!(total > 1024);
    }

    #[test]
    fn only_passes_port_flag_for_non_default_ports() {
        assert_eq!(explicit_port_arg(22), None);
        assert_eq!(explicit_port_arg(0), None);
        assert_eq!(explicit_port_arg(2222).as_deref(), Some("2222"));
    }

    #[test]
    fn extracts_marked_json_ignoring_motd_banners() {
        let noisy_stdout = "Welcome to Ubuntu 22.04.4 LTS\nLast login: Mon Nov 26\nGXNU_VPS_JSON:{\"ok\":true,\"action\":\"probed\",\"portal_origin\":\"https://yc.gxnu.edu.cn\",\"local_ip\":\"172.16.24.88\"}\n";
        let parsed = extract_marked_json(noisy_stdout).expect("must extract marked json");
        assert!(parsed.ok);
        assert_eq!(parsed.action, "probed");
        assert_eq!(parsed.portal_origin, "https://yc.gxnu.edu.cn");
        assert_eq!(parsed.local_ip, "172.16.24.88");
    }

    #[test]
    fn translates_common_openssh_errors_to_clear_chinese() {
        assert!(translate_ssh_error("Permission denied (publickey).").contains("免密认证被拒绝"));
        assert!(
            translate_ssh_error("Permission denied, please try again.").contains("用户名或密码")
        );
        assert!(translate_ssh_error(
            "ssh: connect to host 172.16.24.88 port 22: Connection timed out"
        )
        .contains("连接超时"));
        assert!(
            translate_ssh_error("WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!")
                .contains("ssh-keygen -R")
        );
    }

    #[test]
    fn one_time_askpass_server_delivers_secret_once_and_rejects_wrong_token() {
        let server = OneTimeAskpassServer::start("LabGpu#2026!".to_string()).unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], server.port));
        let mut client = TcpStream::connect(addr).unwrap();
        writeln!(client, "{}", server.token).unwrap();
        client.flush().unwrap();
        let mut received = String::new();
        client.read_to_string(&mut received).unwrap();
        assert_eq!(received, "LabGpu#2026!");
        drop(server);

        let server2 = OneTimeAskpassServer::start("Secret2".to_string()).unwrap();
        let addr2 = SocketAddr::from(([127, 0, 0, 1], server2.port));
        let mut bad_client = TcpStream::connect(addr2).unwrap();
        writeln!(bad_client, "wrong-token").unwrap();
        bad_client.flush().unwrap();
        let mut empty = String::new();
        bad_client.read_to_string(&mut empty).unwrap();
        assert!(empty.is_empty());
    }

    fn sample_vps(id: &str) -> LabVpsProfile {
        LabVpsProfile {
            id: id.into(),
            name: id.into(),
            host: "172.16.24.88".into(),
            ssh_port: 22,
            ssh_user: "ubuntu".into(),
            auth_mode: VpsAuthMode::KeyOrConfig,
            identity_file: String::new(),
            preferred_account_id: String::new(),
        }
    }

    #[test]
    fn finish_op_drops_results_of_server_deleted_during_operation() {
        let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_cb = Arc::clone(&seen);
        let mgr = LabVpsManager::new(Arc::new(move |list: Vec<LabVpsStatus>, _| {
            seen_cb
                .lock()
                .unwrap()
                .push(list.iter().map(|s| s.vps_id.clone()).collect());
        }));
        let settings = Settings {
            lab_vps_list: vec![sample_vps("vps-a"), sample_vps("vps-b")],
            ..Default::default()
        };
        mgr.snapshot(&settings.lab_vps_list);
        let vps = mgr
            .try_begin_op(&settings, "vps-a", VpsNetState::Checking, "检测中")
            .unwrap();

        // 操作进行期间用户删除了 vps-a
        mgr.broadcast_current(&settings.lab_vps_list[1..]);
        mgr.finish_op(
            &vps.id,
            LabVpsStatus {
                vps_id: vps.id.clone(),
                state: VpsNetState::Online,
                ..Default::default()
            },
            None,
        );
        assert_eq!(
            seen.lock().unwrap().last().cloned().unwrap(),
            vec!["vps-b".to_string()]
        );
        {
            let g = mgr.inner.lock().unwrap();
            assert!(g.busy_ids.is_empty());
            assert!(!g.statuses.contains_key("vps-a"));
        }

        // 后台线程创建失败时撤销忙碌标记并恢复为可操作状态
        let remaining = Settings {
            lab_vps_list: vec![sample_vps("vps-b")],
            ..Default::default()
        };
        mgr.try_begin_op(&remaining, "vps-b", VpsNetState::Checking, "检测中")
            .unwrap();
        let err = mgr.abort_spawn("vps-b", "启动线程失败".into());
        assert_eq!(err, "启动线程失败");
        let g = mgr.inner.lock().unwrap();
        assert!(g.busy_ids.is_empty());
        assert_eq!(g.statuses["vps-b"].state, VpsNetState::Unknown);
    }

    #[test]
    fn unreachable_portal_is_unknown_not_offline() {
        let vps = sample_vps("vps-x");
        let out = RemoteScriptOutput {
            ok: true,
            action: "probed".into(),
            local_ip: "172.16.24.88".into(),
            ..Default::default()
        };
        let st = interpret_probe_output(&vps.id, &vps, CampusZone::Auto, &out);
        assert_eq!(st.state, VpsNetState::Unknown);
        assert!(st.message.contains("未探测到校园网门户"));
    }

    #[test]
    fn uid_with_carrier_suffix_is_recognized_as_own_account() {
        let mut settings = Settings::default();
        settings.upsert_account(
            AccountProfile {
                id: "acc-1".into(),
                remark: String::new(),
                student_id: "2024010615".into(),
                carrier: "2".into(),
                monthly_quota_gb: 0,
            },
            true,
        );
        let (ours, _) =
            classify_uid_against_settings(&settings, Some(" 2024010615@Unicom "), Some("2"))
                .unwrap();
        assert!(ours);
        let (ours, label) =
            classify_uid_against_settings(&settings, Some("2023090088@unicom"), None).unwrap();
        assert!(!ours);
        assert_eq!(label, "20******88");
        assert_eq!(norm_uid(" 2024010615@unicom "), "2024010615");
        assert_eq!(own_account_uids(&settings), vec!["2024010615".to_string()]);
    }

    #[test]
    fn already_online_login_skips_reauthentication_and_preserves_online_state() {
        let mgr = LabVpsManager::new(Arc::new(|_, _| {}));
        let mut settings = Settings::default();
        let acc = AccountProfile {
            id: "acc-1".into(),
            remark: "科研联通".into(),
            student_id: "20240001".into(),
            carrier: "2".into(),
            monthly_quota_gb: 0,
        };
        settings.upsert_account(acc.clone(), true);
        let vps = LabVpsProfile {
            id: "vps-4090".into(),
            name: "4090服务器".into(),
            host: "172.16.24.88".into(),
            ssh_port: 22,
            ssh_user: "ubuntu".into(),
            auth_mode: VpsAuthMode::KeyOrConfig,
            identity_file: String::new(),
            preferred_account_id: "acc-1".into(),
        };
        let cred = StoredCredential {
            username: "20240001".into(),
            password: "pwd".into(),
        };
        let out = RemoteScriptOutput {
            ok: true,
            action: "already_online".into(),
            portal_origin: "https://yc.gxnu.edu.cn".into(),
            local_ip: "172.16.24.88".into(),
            chkstatus: Some(RemoteHttpSample {
                ok: true,
                status: 200,
                body: r#"dr1002({"result":1,"v4ip":"172.16.24.88"});"#.into(),
                error: String::new(),
                ms: 6,
            }),
            ..Default::default()
        };
        let (status, toast, is_err) = handle_login_output(
            &mgr,
            &settings,
            &vps,
            &acc,
            &cred,
            "科研联通（中国联通）",
            &out,
        );
        assert!(!is_err);
        assert_eq!(status.state, VpsNetState::Online);
        assert_eq!(status.portal_ip, "172.16.24.88");
        assert!(toast.contains("无需重复登录"));
    }

    #[test]
    fn chkstatus_uid_distinguishes_self_and_labmate_without_self_service() {
        let mgr = LabVpsManager::new(Arc::new(|_, _| {}));
        let mut settings = Settings::default();
        settings.upsert_account(
            AccountProfile {
                id: "acc-1".into(),
                remark: "联通宽带".into(),
                student_id: "2024010615".into(),
                carrier: "2".into(),
                monthly_quota_gb: 0,
            },
            true,
        );
        let vps = LabVpsProfile {
            id: "vps-a800".into(),
            name: "laba800".into(),
            host: "172.18.121.35".into(),
            ssh_port: 22,
            ssh_user: "root".into(),
            auth_mode: VpsAuthMode::KeyOrConfig,
            identity_file: String::new(),
            preferred_account_id: "acc-1".into(),
        };

        let self_probe = RemoteScriptOutput {
            ok: true,
            action: "probed".into(),
            portal_origin: "https://yc.gxnu.edu.cn".into(),
            local_ip: "172.18.121.35".into(),
            chkstatus: Some(RemoteHttpSample {
                ok: true,
                status: 200,
                body: r#"dr1002({"result":1,"v46ip":"172.18.121.35","uid":"2024010615","ispid":2,"opip":"182.91.186.17"});"#.into(),
                error: String::new(),
                ms: 4,
            }),
            ..Default::default()
        };
        let mut st_self = interpret_probe_output(&vps.id, &vps, settings.campus_zone, &self_probe);
        enrich_online_owner(
            &mgr,
            &settings,
            &vps,
            extract_chkstatus_uid(&self_probe).as_deref(),
            extract_chkstatus_carrier(&self_probe).as_deref(),
            &mut st_self,
        );
        assert_eq!(st_self.owner, VpsSessionOwner::CurrentUser);
        assert_eq!(st_self.online_uid_masked, "20******15");
        assert_eq!(st_self.online_carrier, "中国联通");
        assert_eq!(st_self.public_ip, "182.91.186.17");
        assert!(st_self.owner_account_label.contains("联通宽带"));

        let peer_probe = RemoteScriptOutput {
            ok: true,
            action: "probed".into(),
            portal_origin: "https://yc.gxnu.edu.cn".into(),
            local_ip: "172.18.121.35".into(),
            chkstatus: Some(RemoteHttpSample {
                ok: true,
                status: 200,
                body: r#"dr1002({"result":1,"v46ip":"172.18.121.35","uid":"2023090088","ispid":1,"opip":"202.103.242.11"});"#.into(),
                error: String::new(),
                ms: 5,
            }),
            ..Default::default()
        };
        let mut st_peer = interpret_probe_output(&vps.id, &vps, settings.campus_zone, &peer_probe);
        enrich_online_owner(
            &mgr,
            &settings,
            &vps,
            extract_chkstatus_uid(&peer_probe).as_deref(),
            extract_chkstatus_carrier(&peer_probe).as_deref(),
            &mut st_peer,
        );
        assert_eq!(st_peer.owner, VpsSessionOwner::OtherUser);
        assert_eq!(st_peer.online_uid_masked, "20******88");
        assert_eq!(st_peer.online_carrier, "中国电信");
        assert_eq!(st_peer.owner_account_label, "20******88 · 中国电信");
    }

    #[test]
    fn python_gateway_race_fast_returns_and_enforces_single_shot_logout_ownership() {
        let py_bin = ["python3", "python"].into_iter().find(|bin| {
            Command::new(bin)
                .args(["-c", "import sys; print(sys.version_info[0])"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "3")
        });
        let Some(py) = py_bin else {
            return;
        };

        // 1. 黑洞慢节点（模拟跨校区不通网关，挂起 2.2 秒）
        let slow_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_port = slow_listener.local_addr().unwrap().port();
        let _slow_srv = std::thread::spawn(move || {
            while let Ok((_s, _)) = slow_listener.accept() {
                std::thread::sleep(Duration::from_millis(4000));
            }
        });

        // 2. 快速模拟 Dr.COM 门户（跟踪 logout 是否被调用及当前在线态；在线学号带运营商后缀）
        let fast_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let fast_port = fast_listener.local_addr().unwrap().port();
        let logged_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let logged_out_srv = Arc::clone(&logged_out);
        let _fast_srv = std::thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = fast_listener.accept() else {
                    break;
                };
                let mut req_buf = [0u8; 1024];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let body = if req_str.contains("/drcom/logout") {
                    logged_out_srv.store(true, std::sync::atomic::Ordering::Release);
                    r#"dr1005({"result":1});"#
                } else if logged_out_srv.load(std::sync::atomic::Ordering::Acquire) {
                    r#"dr1002({"result":0,"v46ip":"172.18.116.13"});"#
                } else {
                    r#"dr1002({"result":1,"v46ip":"172.18.116.13","uid":"2024010615@Unicom","ispid":2});"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        // 与真实远端完全一致的投递方式：引导器 + stdin 首行 base64 脚本 + 第二行 JSON 指令
        let run_py = |input: &RemoteScriptInput<'_>| -> (RemoteScriptOutput, Duration) {
            let t0 = Instant::now();
            let mut child = Command::new(py)
                .args(["-c", REMOTE_PY_BOOTSTRAP])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let payload = build_remote_stdin(input).unwrap();
            child.stdin.take().unwrap().write_all(&payload).unwrap();
            let out = child.wait_with_output().unwrap();
            let elapsed = t0.elapsed();
            let parsed =
                extract_marked_json(&String::from_utf8_lossy(&out.stdout)).unwrap_or_else(|| {
                    panic!(
                        "python script must emit marked JSON, stderr: {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                });
            (parsed, elapsed)
        };

        let cands = vec![
            format!("http://127.0.0.1:{slow_port}"),
            format!("http://127.0.0.1:{fast_port}"),
        ];

        // A. 非本人学号请求注销 -> 单次秒判拦截且绝不触发 /drcom/logout，也不等慢节点 4s
        let (blocked_out, blocked_dur) = run_py(&RemoteScriptInput {
            op: "logout",
            candidates: cands.clone(),
            sniff_captive: false,
            student_id: "",
            password: "",
            carrier: "",
            allowed_uids: vec!["2023999999".into()],
            force_logout: false,
        });
        assert_eq!(blocked_out.action, "blocked_other_uid");
        assert!(!logged_out.load(std::sync::atomic::Ordering::Acquire));
        assert!(
            blocked_dur < Duration::from_millis(3000),
            "fast gateway race took too long: {blocked_dur:?}"
        );

        // B. 强制注销但用户确认的学号与当前在线学号不一致 -> 依然拒绝（防止确认期间换人后误踢）
        let (forced_mismatch, _) = run_py(&RemoteScriptInput {
            op: "logout",
            candidates: cands.clone(),
            sniff_captive: false,
            student_id: "",
            password: "",
            carrier: "",
            allowed_uids: vec!["2023999999".into()],
            force_logout: true,
        });
        assert_eq!(forced_mismatch.action, "blocked_other_uid");
        assert!(!logged_out.load(std::sync::atomic::Ordering::Acquire));

        // C. 本人学号（门户带 @Unicom 后缀）请求注销 -> 单次完成归属校验 + logout + 掉线确认
        let (ok_out, ok_dur) = run_py(&RemoteScriptInput {
            op: "logout",
            candidates: cands,
            sniff_captive: false,
            student_id: "",
            password: "",
            carrier: "",
            allowed_uids: vec!["2024010615".into()],
            force_logout: false,
        });
        assert_eq!(ok_out.action, "logout_sent");
        assert!(logged_out.load(std::sync::atomic::Ordering::Acquire));
        assert!(
            ok_dur < Duration::from_millis(3200),
            "single-shot logout took too long: {ok_dur:?}"
        );
    }
}
