//! 本机 OpenSSH 客户端配置文件（`~/.ssh/config`）只读解析与实验室服务器智能发现。
//!
//! 设计约束：
//! - **有界只读**：单文件最多读取 128 KiB、最多展开 16 个 `Include` 子配置，绝不修改用户 `.ssh` 目录。
//! - **兼容真实语法**：支持空白或 `=` 分隔、双引号路径、多别名 `Host a b`、`~/` 路径展开，
//!   并按 OpenSSH 语义（文件顺序首配优先、`*`/`?` 通配、`!` 否定、`Include` 就地作用域）继承通配块配置。
//! - **精准去噪**：自动剔除通配符（`*`/`?`）、回环地址及 GitHub / GitLab / Gitee 等代码托管域名，优先置顶校园内网与私网服务器。

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use crate::models::{LabVpsProfile, VpsAuthMode};
use crate::portal_gateway::is_trusted_gxnu_portal_host;

const MAX_CONFIG_FILE_BYTES: usize = 128 * 1024;
const MAX_INCLUDE_FILES: usize = 16;
const MAX_INCLUDE_DEPTH: usize = 8;

/// 从 `~/.ssh/config` 探测到的一台可导入 SSH 主机。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSshHost {
    /// `Host` 块中的具体别名（如 `"lab-4090"` 或 `"172.16.24.88"`）。
    pub alias: String,
    /// 解析后的实际目标地址（未配置 `HostName` 时回退为 `alias`）。
    pub hostname: String,
    pub port: u16,
    pub user: String,
    pub identity_file: String,
    /// 含有 `ProxyJump` / `ProxyCommand` 等跳板指令时保留 `alias` 作为连接目标，交由 OpenSSH 处理跳板。
    pub uses_proxy_routing: bool,
    /// 是否属于师大校园网或局域网私网网段（界面优先置顶推荐）。
    pub is_campus_or_lan: bool,
}

impl DiscoveredSshHost {
    /// 生成唯一忽略键（用于持久化「不再提示此项」）。
    pub fn ignore_key(&self) -> String {
        format!(
            "{}|{}|{}",
            self.alias.to_ascii_lowercase(),
            self.hostname.to_ascii_lowercase(),
            self.port
        )
    }

    /// 界面展示标题：若别名与实际 IP 不同则展示 `alias (user@ip:port)`，否则展示 `user@ip:port`。
    pub fn summary_endpoint(&self) -> String {
        let user_prefix = if self.user.is_empty() {
            String::new()
        } else {
            format!("{}@", self.user)
        };
        let port_suffix = if self.port == 22 {
            String::new()
        } else {
            format!(":{}", self.port)
        };
        format!("{user_prefix}{}{port_suffix}", self.hostname)
    }

    /// 转换为本助手的 `LabVpsProfile` 配置项。
    pub fn to_vps_profile(&self, id: String, preferred_account_id: &str) -> LabVpsProfile {
        let connect_host = if self.uses_proxy_routing || self.hostname.trim().is_empty() {
            self.alias.clone()
        } else {
            self.hostname.clone()
        };
        let name = if !self.alias.eq_ignore_ascii_case(&connect_host) {
            self.alias.clone()
        } else {
            String::new()
        };
        let identity_file = if self.uses_proxy_routing {
            String::new()
        } else {
            self.identity_file.clone()
        };
        LabVpsProfile {
            id,
            name,
            host: connect_host,
            ssh_port: if self.port == 0 { 22 } else { self.port },
            ssh_user: self.user.clone(),
            auth_mode: VpsAuthMode::KeyOrConfig,
            identity_file,
            preferred_account_id: preferred_account_id.trim().to_string(),
        }
        .normalized()
    }
}

/// 定位当前用户的 `~/.ssh` 目录。
pub fn user_ssh_dir() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    let ssh_dir = home.join(".ssh");
    ssh_dir.is_dir().then_some(ssh_dir)
}

/// 扫描当前用户本机 `~/.ssh/config`（含一层 `Include`），返回去重排序后的候选服务器列表。
pub fn discover_local_ssh_hosts() -> Vec<DiscoveredSshHost> {
    let Some(ssh_dir) = user_ssh_dir() else {
        return Vec::new();
    };
    let home_dir = ssh_dir.parent().unwrap_or(&ssh_dir);
    discover_from_ssh_dir(&ssh_dir, home_dir)
}

/// 过滤掉已在 `lab_vps_list` 中登记过或已被用户点击「忽略」的主机。
pub fn filter_unregistered_hosts(
    discovered: &[DiscoveredSshHost],
    existing: &[LabVpsProfile],
    ignored_keys: &[String],
) -> Vec<DiscoveredSshHost> {
    let ignored_set: HashSet<&str> = ignored_keys.iter().map(String::as_str).collect();
    discovered
        .iter()
        .filter(|cand| {
            if ignored_set.contains(cand.ignore_key().as_str()) {
                return false;
            }
            !existing.iter().any(|reg| is_same_server(cand, reg))
        })
        .cloned()
        .collect()
}

fn is_same_server(cand: &DiscoveredSshHost, reg: &LabVpsProfile) -> bool {
    let reg_port = if reg.ssh_port == 0 { 22 } else { reg.ssh_port };
    let cand_port = if cand.port == 0 { 22 } else { cand.port };
    if reg_port != cand_port {
        return false;
    }
    let host_matches =
        reg.host.eq_ignore_ascii_case(&cand.hostname) || reg.host.eq_ignore_ascii_case(&cand.alias);
    if !host_matches {
        return false;
    }
    cand.user.is_empty() || reg.ssh_user.is_empty() || reg.ssh_user.eq_ignore_ascii_case(&cand.user)
}

pub fn discover_from_ssh_dir(ssh_dir: &Path, home_dir: &Path) -> Vec<DiscoveredSshHost> {
    let main_cfg = ssh_dir.join("config");
    let Some(main_text) = read_bounded_utf8(&main_cfg) else {
        return Vec::new();
    };

    let mut blocks = Vec::new();
    let mut include_budget = MAX_INCLUDE_FILES;
    collect_config_blocks(
        &main_text,
        Some(ssh_dir),
        &[],
        false,
        0,
        &mut include_budget,
        &mut blocks,
    );
    resolve_discovered_hosts(&blocks, home_dir)
}

fn read_bounded_utf8(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    let n = file
        .take((MAX_CONFIG_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if n == 0 || n > MAX_CONFIG_FILE_BYTES {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// 一段连续的配置指令及其生效条件（按文件顺序排列，`Include` 已就地展开）。
#[derive(Debug, Clone, Default)]
struct ConfigBlock {
    /// 逐层条件：`Include` 所在的外层 `Host` 块模式列表 + 本块自身的 `Host` 模式列表，需全部匹配才生效。
    conds: Vec<Vec<String>>,
    /// `Match` 块（及其中 `Include` 的内容）：不做条件求值，整体跳过。
    never: bool,
    /// 由 `Host` 行开启时的模式列表（用于收集具体别名）；`Include` 之后的续段为空。
    host_patterns: Vec<String>,
    /// `(小写关键字, 原始值)`。
    directives: Vec<(String, String)>,
}

/// 按 OpenSSH 语义把配置文本切分为有序指令块：
/// - `Include` 的内容在当前块上下文中求值，返回后剩余指令仍属于原块（不会被改写到 `Host *` 下）；
/// - `Match` 块内容整体跳过，但不影响其后 `Host` 块的解析。
fn collect_config_blocks(
    text: &str,
    ssh_dir: Option<&Path>,
    parent_conds: &[Vec<String>],
    parent_never: bool,
    depth: usize,
    budget: &mut usize,
    out: &mut Vec<ConfigBlock>,
) {
    let mut current = ConfigBlock {
        conds: parent_conds.to_vec(),
        never: parent_never,
        ..Default::default()
    };
    for raw_line in text.lines() {
        let Some((key, val)) = split_directive(raw_line) else {
            continue;
        };
        if key.eq_ignore_ascii_case("Host") {
            let patterns = split_ssh_tokens(val);
            out.push(std::mem::take(&mut current));
            let mut conds = parent_conds.to_vec();
            conds.push(patterns.clone());
            current = ConfigBlock {
                conds,
                never: parent_never,
                host_patterns: patterns,
                directives: Vec::new(),
            };
            continue;
        }
        if key.eq_ignore_ascii_case("Match") {
            out.push(std::mem::take(&mut current));
            current = ConfigBlock {
                conds: parent_conds.to_vec(),
                never: true,
                ..Default::default()
            };
            continue;
        }
        if key.eq_ignore_ascii_case("Include") {
            let ctx_conds = current.conds.clone();
            let ctx_never = current.never;
            out.push(std::mem::take(&mut current));
            if let Some(dir) = ssh_dir.filter(|_| depth < MAX_INCLUDE_DEPTH) {
                'patterns: for pattern in split_ssh_tokens(val) {
                    for path in resolve_include_pattern(dir, &pattern) {
                        if *budget == 0 {
                            break 'patterns;
                        }
                        if let Some(inc_text) = read_bounded_utf8(&path) {
                            *budget -= 1;
                            collect_config_blocks(
                                &inc_text,
                                Some(dir),
                                &ctx_conds,
                                ctx_never,
                                depth + 1,
                                budget,
                                out,
                            );
                        }
                    }
                }
            }
            // Include 返回后，剩余指令仍属于原块
            current = ConfigBlock {
                conds: ctx_conds,
                never: ctx_never,
                ..Default::default()
            };
            continue;
        }
        current
            .directives
            .push((key.to_ascii_lowercase(), val.to_string()));
    }
    out.push(current);
}

fn resolve_include_pattern(ssh_dir: &Path, raw_pattern: &str) -> Vec<PathBuf> {
    let expanded = if let Some(rest) = raw_pattern
        .strip_prefix("~/")
        .or_else(|| raw_pattern.strip_prefix("~\\"))
    {
        ssh_dir.parent().unwrap_or(ssh_dir).join(rest)
    } else {
        let p = Path::new(raw_pattern);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            ssh_dir.join(p)
        }
    };

    let file_name = expanded
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if file_name.contains('*') || file_name.contains('?') {
        let Some(parent) = expanded.parent() else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(parent) else {
            return Vec::new();
        };
        let mut matched: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.file_name()
                        .map(|n| wildcard_match(&file_name, &n.to_string_lossy()))
                        .unwrap_or(false)
            })
            .collect();
        matched.sort();
        matched
    } else if expanded.is_file() {
        vec![expanded]
    } else {
        Vec::new()
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// OpenSSH `Host` 模式列表匹配：任一正向模式匹配且没有否定模式（`!pattern`）匹配；大小写不敏感。
fn host_patterns_match(patterns: &[String], alias: &str) -> bool {
    let mut positive = false;
    for raw in patterns {
        let p = raw.trim();
        if let Some(neg) = p.strip_prefix('!') {
            if wildcard_match(neg, alias) {
                return false;
            }
        } else if wildcard_match(p, alias) {
            positive = true;
        }
    }
    positive
}

fn block_applies(block: &ConfigBlock, alias: &str) -> bool {
    !block.never && block.conds.iter().all(|c| host_patterns_match(c, alias))
}

/// 对任意主机都生效的全局块（文件开头无 `Host` 的部分或 `Host *`）。
fn is_global_block(block: &ConfigBlock) -> bool {
    block
        .conds
        .iter()
        .all(|c| c.iter().any(|p| p.trim() == "*"))
}

#[derive(Default)]
struct EffectiveHostOptions {
    hostname: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity_file: Option<String>,
    /// `ProxyJump` / `ProxyCommand` 二者竞争，先出现者生效（`none` 表示显式不走跳板）。
    proxy: Option<bool>,
}

/// 按文件顺序遍历全部匹配块，每个关键字取首次出现的值（OpenSSH first-match-wins）。
fn effective_options_for(
    blocks: &[ConfigBlock],
    alias: &str,
    home_dir: &Path,
) -> EffectiveHostOptions {
    let mut eff = EffectiveHostOptions::default();
    for block in blocks.iter().filter(|b| block_applies(b, alias)) {
        let global = is_global_block(block);
        for (key, val) in &block.directives {
            match key.as_str() {
                "hostname" if eff.hostname.is_none() => {
                    let v = unquote_single_value(val);
                    if !v.is_empty() && !v.starts_with('-') {
                        eff.hostname = Some(v);
                    }
                }
                "user" if eff.user.is_none() => {
                    let v = unquote_single_value(val);
                    if !v.is_empty() && !v.starts_with('-') {
                        eff.user = Some(v);
                    }
                }
                "port" if eff.port.is_none() => {
                    if let Ok(p) = unquote_single_value(val).parse::<u16>() {
                        if p > 0 {
                            eff.port = Some(p);
                        }
                    }
                }
                // 全局块（`Host *`）的私钥 OpenSSH 连接任何主机都会自动应用，无需复制进每台服务器配置
                "identityfile" if eff.identity_file.is_none() && !global => {
                    let v = unquote_single_value(val);
                    if let Some(resolved) = normalize_identity_file(&v, home_dir) {
                        eff.identity_file = Some(resolved);
                    }
                }
                "proxyjump" | "proxycommand" if eff.proxy.is_none() => {
                    let v = unquote_single_value(val);
                    if !v.is_empty() {
                        eff.proxy = Some(!v.eq_ignore_ascii_case("none"));
                    }
                }
                _ => {}
            }
        }
    }
    eff
}

/// 解析不含 `Include` 展开的配置文本（`Include` 行被忽略）。
pub fn parse_ssh_config_text(text: &str, home_dir: &Path) -> Vec<DiscoveredSshHost> {
    let mut blocks = Vec::new();
    let mut budget = 0usize;
    collect_config_blocks(text, None, &[], false, 0, &mut budget, &mut blocks);
    resolve_discovered_hosts(&blocks, home_dir)
}

fn resolve_discovered_hosts(blocks: &[ConfigBlock], home_dir: &Path) -> Vec<DiscoveredSshHost> {
    let mut aliases: Vec<&str> = Vec::new();
    let mut seen_alias: HashSet<String> = HashSet::new();
    for block in blocks {
        for pat in &block.host_patterns {
            if is_concrete_host_alias(pat)
                && block_applies(block, pat)
                && seen_alias.insert(pat.to_ascii_lowercase())
            {
                aliases.push(pat.as_str());
            }
        }
    }

    let mut results: Vec<DiscoveredSshHost> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    for alias in aliases {
        let eff = effective_options_for(blocks, alias, home_dir);
        let raw_hostname = eff.hostname.as_deref().unwrap_or(alias);
        let hostname = expand_host_token(raw_hostname, alias);
        if hostname.is_empty() || hostname.starts_with('-') {
            continue;
        }
        let user = eff.user.unwrap_or_default();
        let port = eff.port.unwrap_or(22);

        if is_excluded_non_vps_host(alias, &hostname, &user) {
            continue;
        }

        let is_campus_or_lan =
            is_campus_or_private_host(&hostname) || is_campus_or_private_host(alias);

        let item = DiscoveredSshHost {
            alias: alias.to_string(),
            hostname,
            port,
            user,
            identity_file: eff.identity_file.unwrap_or_default(),
            uses_proxy_routing: eff.proxy.unwrap_or(false),
            is_campus_or_lan,
        };
        let dedup_key = format!("{}|{}", item.hostname.to_ascii_lowercase(), item.port);
        if seen_keys.insert(dedup_key) {
            results.push(item);
        }
    }

    results.sort_by_key(|h| (!h.is_campus_or_lan, h.alias.to_ascii_lowercase()));
    results
}

fn split_directive(raw_line: &str) -> Option<(&str, &str)> {
    let trimmed = strip_inline_comment(raw_line).trim();
    if trimmed.is_empty() {
        return None;
    }
    let end_key = trimmed.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = trimmed[..end_key].trim();
    let mut rest = trimmed[end_key..].trim_start();
    if let Some(after_eq) = rest.strip_prefix('=') {
        rest = after_eq.trim_start();
    }
    if key.is_empty() || rest.is_empty() {
        return None;
    }
    Some((key, rest))
}

fn strip_inline_comment(line: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in line.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch == '#' && !in_quotes {
            return &line[..idx];
        }
    }
    line
}

fn split_ssh_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if ch.is_whitespace() && !in_quotes {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else if !ch.is_control() {
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn unquote_single_value(raw: &str) -> String {
    split_ssh_tokens(raw).into_iter().next().unwrap_or_default()
}

fn expand_host_token(raw_hostname: &str, alias: &str) -> String {
    let replaced = raw_hostname.replace("%h", alias);
    if replaced.contains('%') {
        alias.to_string()
    } else {
        replaced.trim().to_string()
    }
}

fn normalize_identity_file(raw: &str, home_dir: &Path) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_home = if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let mut p = home_dir.to_path_buf();
        for seg in rest.split(['/', '\\']).filter(|s| !s.is_empty()) {
            p.push(seg);
        }
        p.to_string_lossy().into_owned()
    } else if trimmed.contains("%d") {
        trimmed.replace("%d", &home_dir.to_string_lossy())
    } else {
        trimmed.to_string()
    };
    // 若包含 `%h`/`%r` 等动态令牌，交由 OpenSSH 自行按 config 解析，不写入单机路径字段
    if with_home.contains('%') {
        return None;
    }
    Some(with_home)
}

fn is_concrete_host_alias(pat: &str) -> bool {
    let p = pat.trim();
    !p.is_empty()
        && !p.starts_with('!')
        && !p.starts_with('-')
        && !p.contains('*')
        && !p.contains('?')
}

fn is_excluded_non_vps_host(alias: &str, hostname: &str, user: &str) -> bool {
    for target in [alias, hostname] {
        let lower = target.trim().trim_end_matches('.').to_ascii_lowercase();
        if matches!(lower.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]") {
            return true;
        }
        if [
            "github.com",
            "gitlab.com",
            "gitee.com",
            "bitbucket.org",
            "huggingface.co",
            "hf.co",
            "gitcode.com",
            "coding.net",
            "visualstudio.com",
            "azure.com",
            "codeup.aliyun.com",
        ]
        .iter()
        .any(|dom| lower == *dom || lower.ends_with(&format!(".{dom}")))
        {
            return true;
        }
    }
    // 典型自建 Git 仓库（`git@git.xxx`）但非服务器 Shell 登录
    user.eq_ignore_ascii_case("git")
        && (hostname.to_ascii_lowercase().starts_with("git.")
            || alias.to_ascii_lowercase().starts_with("git."))
}

fn is_campus_or_private_host(host: &str) -> bool {
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    if is_trusted_gxnu_portal_host(clean) {
        return true;
    }
    if let Ok(ipv4) = clean.parse::<Ipv4Addr>() {
        let [a, b, _, _] = ipv4.octets();
        return ipv4.is_private() || (a == 100 && (64..=127).contains(&b));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(list: &'a [DiscoveredSshHost], alias: &str) -> &'a DiscoveredSshHost {
        list.iter()
            .find(|h| h.alias == alias)
            .unwrap_or_else(|| panic!("alias {alias} not discovered: {list:?}"))
    }

    #[test]
    fn parses_real_world_ssh_config_filters_git_hosts_and_prioritizes_campus_ips() {
        let sample = r#"
# 全局默认配置
Host *
    ServerAliveInterval 60
    IdentityFile ~/.ssh/id_ed25519

Host github.com
    HostName ssh.github.com
    User git
    Port 443

Host cloud-frp
    HostName 47.108.99.10
    User ubuntu
    Port 22

Host lab-4090
    HostName 172.16.24.88
    User lab
    Port 2222
    IdentityFile "~/.ssh/lab key"

Host 172.16.24.90
    HostName=172.16.24.90
    User=dl
"#;
        let home = Path::new(r"C:\Users\student");
        let list = parse_ssh_config_text(sample, home);
        assert_eq!(list.len(), 3);

        // 两台 172.16.x.x 校园网服务器置顶，公网云服务器排在后面，github.com 自动过滤
        assert_eq!(list[0].alias, "172.16.24.90");
        assert!(list[0].is_campus_or_lan);
        assert_eq!(list[0].user, "dl");
        assert_eq!(list[0].port, 22);
        // `Host *` 的全局私钥由 OpenSSH 自动应用，不复制进单台服务器配置
        assert!(list[0].identity_file.is_empty());

        assert_eq!(list[1].alias, "lab-4090");
        assert_eq!(list[1].hostname, "172.16.24.88");
        assert_eq!(list[1].port, 2222);
        assert_eq!(list[1].user, "lab");
        assert!(list[1].is_campus_or_lan);
        assert!(list[1].identity_file.ends_with("lab key"));

        assert_eq!(list[2].alias, "cloud-frp");
        assert!(!list[2].is_campus_or_lan);

        let profile = list[1].to_vps_profile("vps-1".into(), "acc-main");
        assert_eq!(profile.name, "lab-4090");
        assert_eq!(profile.host, "172.16.24.88");
        assert_eq!(profile.ssh_port, 2222);
        assert_eq!(profile.ssh_user, "lab");
    }

    #[test]
    fn wildcard_blocks_are_inherited_including_proxy_jump() {
        let sample = r#"
Host lab-*
    User labuser
    ProxyJump gate@jump.gxnu.edu.cn
    IdentityFile ~/.ssh/lab_ed25519

Host lab-a100
    HostName 172.16.30.5
    User ignored-because-first-match-wins
"#;
        let home = Path::new(r"C:\Users\student");
        let list = parse_ssh_config_text(sample, home);
        let h = find(&list, "lab-a100");
        assert_eq!(h.hostname, "172.16.30.5");
        assert_eq!(h.user, "labuser");
        assert!(h.uses_proxy_routing);
        assert!(h.identity_file.ends_with("lab_ed25519"));

        // 走跳板时保留别名交给 OpenSSH 处理，且不强塞私钥路径
        let profile = h.to_vps_profile("vps-1".into(), "");
        assert_eq!(profile.host, "lab-a100");
        assert!(profile.identity_file.is_empty());
    }

    #[test]
    fn first_match_wins_follows_file_order() {
        let sample = r#"
Host gpu1
    HostName 10.0.0.1
    User alice
Host gpu*
    User bob
    Port 2200
Host *
    User root
Host box
    HostName 10.0.0.2
    User dl
"#;
        let list = parse_ssh_config_text(sample, Path::new(r"C:\Users\s"));
        let gpu1 = find(&list, "gpu1");
        assert_eq!(gpu1.user, "alice");
        assert_eq!(gpu1.port, 2200);
        // `Host *` 出现在 `Host box` 之前，OpenSSH 会采用 root
        let boxed = find(&list, "box");
        assert_eq!(boxed.user, "root");
        assert_eq!(boxed.port, 22);
    }

    #[test]
    fn negated_patterns_exclude_hosts_from_wildcard_blocks() {
        let sample = r#"
Host lab-* !lab-public
    ProxyJump gate
Host lab-public
    HostName 172.16.1.2
Host lab-private
    HostName 172.16.1.3
Host LAB-PUBLIC-ALIAS
    HostName 172.16.1.4
"#;
        let list = parse_ssh_config_text(sample, Path::new(r"C:\Users\s"));
        assert!(!find(&list, "lab-public").uses_proxy_routing);
        assert!(find(&list, "lab-private").uses_proxy_routing);
        // 大小写不敏感匹配 `lab-*`
        assert!(find(&list, "LAB-PUBLIC-ALIAS").uses_proxy_routing);
    }

    #[test]
    fn match_blocks_are_skipped_without_breaking_following_hosts() {
        let sample = r#"
Match host foo exec "true"
    User matched
    ProxyJump gate
Host after-match
    HostName 172.16.5.5
"#;
        let list = parse_ssh_config_text(sample, Path::new(r"C:\Users\s"));
        let h = find(&list, "after-match");
        assert!(h.user.is_empty());
        assert!(!h.uses_proxy_routing);
    }

    #[test]
    fn include_inside_host_block_keeps_parent_scope() {
        let dir = tempfile::tempdir().unwrap();
        let ssh_dir = dir.path().join(".ssh");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::write(
            ssh_dir.join("config"),
            "Host gpu-main\n  HostName 172.16.20.11\n  Include extra.conf\n  User ubuntu\n\nHost other\n  HostName 172.16.20.13\n",
        )
        .unwrap();
        std::fs::write(
            ssh_dir.join("extra.conf"),
            "Port 2222\nHost sub-a100\n  HostName 172.16.20.12\n",
        )
        .unwrap();

        let all = discover_from_ssh_dir(&ssh_dir, dir.path());
        let main = find(&all, "gpu-main");
        assert_eq!(main.port, 2222);
        assert_eq!(main.user, "ubuntu");
        // Include 之后的 `User ubuntu` 仍只属于 gpu-main，不会泄漏到其他主机
        let other = find(&all, "other");
        assert!(other.user.is_empty());
        assert_eq!(other.port, 22);
        // 嵌套在 `Host gpu-main` 下的 `Host sub-a100` 在 OpenSSH 中永不生效，不予导入
        assert!(all.iter().all(|h| h.alias != "sub-a100"));
    }

    #[test]
    fn expands_included_files_and_filters_already_registered_or_ignored_servers() {
        let dir = tempfile::tempdir().unwrap();
        let ssh_dir = dir.path().join(".ssh");
        let sub_dir = ssh_dir.join("conf.d");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(
            ssh_dir.join("config"),
            "Include conf.d/*.conf\n\nHost main-gpu\n  HostName 172.16.20.11\n  User ubuntu\n",
        )
        .unwrap();
        std::fs::write(
            sub_dir.join("lab.conf"),
            "Host sub-a100\n  HostName 172.16.20.12\n  User root\n  Port 6022\n",
        )
        .unwrap();

        let all = discover_from_ssh_dir(&ssh_dir, dir.path());
        assert_eq!(all.len(), 2);

        let existing = vec![LabVpsProfile {
            id: "vps-existing".into(),
            name: "主机1".into(),
            host: "172.16.20.11".into(),
            ssh_port: 22,
            ssh_user: "ubuntu".into(),
            ..Default::default()
        }];
        let remaining = filter_unregistered_hosts(&all, &existing, &[]);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].alias, "sub-a100");

        let ignored = vec![remaining[0].ignore_key()];
        assert!(filter_unregistered_hosts(&all, &existing, &ignored).is_empty());
    }
}
