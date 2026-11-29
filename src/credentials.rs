//! Windows 凭据管理器读写。

use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_NOT_FOUND};
use windows_sys::Win32::Security::Credentials::{
    CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
    CRED_TYPE_GENERIC,
};

/// 旧版单账号凭据目标（读取时自动兼容平滑迁移）。
pub const LEGACY_CREDENTIAL_TARGET: &str = "GXNUCampusLogin/v4";
/// 多账号按 ID 隔离的凭据目标前缀。
pub const ACCOUNT_CREDENTIAL_PREFIX: &str = "GXNUCampusLogin/v5/";
/// 实验室 VPS SSH 密码按服务器 ID 隔离的凭据目标前缀。
pub const VPS_CREDENTIAL_PREFIX: &str = "GXNUCampusLogin/vps/";

/// 生成多账号凭据管理器目标名：`GXNUCampusLogin/v5/<account_id>`。
pub fn target_for_account(account_id: &str) -> String {
    let clean = account_id.trim();
    if clean.is_empty() {
        LEGACY_CREDENTIAL_TARGET.to_string()
    } else {
        format!("{ACCOUNT_CREDENTIAL_PREFIX}{clean}")
    }
}

/// 生成实验室 VPS SSH 凭据目标名：`GXNUCampusLogin/vps/<vps_id>`。
pub fn target_for_vps(vps_id: &str) -> String {
    format!("{VPS_CREDENTIAL_PREFIX}{}", vps_id.trim())
}

/// 生成简短且唯一的随机账号 ID（如 `acc-a3f81c2e`）。
pub fn generate_account_id() -> String {
    random_prefixed_id("acc")
}

/// 生成简短且唯一的随机实验室 VPS ID（如 `vps-a3f81c2e`）。
pub fn generate_vps_id() -> String {
    random_prefixed_id("vps")
}

/// 读取本机 Windows 安装生成的 `MachineGuid`（普通用户只读，仅重装系统变化），用作本地统计与缓存文件的脱敏盐。
fn machine_guid() -> &'static str {
    static GUID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    GUID.get_or_init(|| {
        use winreg::enums::{HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY};
        winreg::RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(
                r"SOFTWARE\Microsoft\Cryptography",
                KEY_READ | KEY_WOW64_64KEY,
            )
            .and_then(|k| k.get_value::<String, _>("MachineGuid"))
            .map(|s| s.trim().to_string())
            .unwrap_or_default()
    })
}

/// 计算带本机盐与业务域隔离的纯学号 `HMAC-MD5` 128 位十六进制指纹（自动剥离 `@unicom` 等后缀；空学号返回 `None`）。
/// 缓存或流量文件即使拷贝到其他电脑，缺少本机 `MachineGuid` 也无法穷举 10 位学号反推身份。
pub fn salted_student_fingerprint(domain: &str, student_id: &str) -> Option<String> {
    let clean = student_id.split('@').next().unwrap_or(student_id).trim();
    if clean.is_empty() {
        return None;
    }
    let key = format!("{domain}|{}", machine_guid());
    Some(hmac_md5_hex(key.as_bytes(), clean.as_bytes()))
}

pub(crate) fn hmac_md5_hex(key: &[u8], msg: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        key_block[..16].copy_from_slice(&md5::compute(key).0);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(BLOCK + msg.len());
    inner.extend(key_block.iter().map(|b| b ^ 0x36));
    inner.extend_from_slice(msg);
    let inner_digest = md5::compute(&inner).0;
    let mut outer = Vec::with_capacity(BLOCK + 16);
    outer.extend(key_block.iter().map(|b| b ^ 0x5c));
    outer.extend_from_slice(&inner_digest);
    format!("{:x}", md5::compute(&outer))
}

fn random_prefixed_id(prefix: &str) -> String {
    let mut bytes = [0u8; 4];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(1) as u32;
        bytes = nanos.to_le_bytes();
    }
    format!(
        "{prefix}-{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

/// 按账号读取 Windows 凭据：优先查 `GXNUCampusLogin/v5/<id>`，
/// 若不存在则自动回退读取旧版 `GXNUCampusLogin/v4`（仅在学号匹配时采用，绝不串号）。
pub fn load_for_account(
    account_id: &str,
    student_id: &str,
) -> Result<Option<StoredCredential>, String> {
    let target = target_for_account(account_id);
    if target != LEGACY_CREDENTIAL_TARGET {
        if let Some(cred) = load(&target)? {
            if cred.matches_account(student_id) {
                return Ok(Some(cred));
            }
        }
    }
    if let Some(legacy) = load(LEGACY_CREDENTIAL_TARGET)? {
        if legacy.matches_account(student_id) {
            return Ok(Some(legacy));
        }
    }
    Ok(None)
}

pub fn save_for_account(account_id: &str, student_id: &str, password: &str) -> Result<(), String> {
    save(&target_for_account(account_id), student_id, password)
}

pub fn delete_for_account(account_id: &str) -> Result<(), String> {
    let target = target_for_account(account_id);
    if target != LEGACY_CREDENTIAL_TARGET {
        delete(&target)?;
    }
    Ok(())
}

pub fn has_credential_for(account_id: &str, student_id: &str) -> bool {
    !student_id.trim().is_empty()
        && load_for_account(account_id, student_id)
            .ok()
            .flatten()
            .is_some()
}

pub fn load_for_vps(vps_id: &str, ssh_user: &str) -> Result<Option<StoredCredential>, String> {
    let clean_id = vps_id.trim();
    if clean_id.is_empty() {
        return Ok(None);
    }
    let user = ssh_user.trim();
    if let Some(cred) = load(&target_for_vps(clean_id))? {
        if !cred.password.is_empty() && (user.is_empty() || cred.username == user) {
            return Ok(Some(cred));
        }
    }
    Ok(None)
}

pub fn save_for_vps(vps_id: &str, ssh_user: &str, password: &str) -> Result<(), String> {
    let clean_id = vps_id.trim();
    if clean_id.is_empty() {
        return Err("缺少服务器配置标识".to_string());
    }
    let stored_user = if ssh_user.trim().is_empty() {
        "ssh"
    } else {
        ssh_user.trim()
    };
    save(&target_for_vps(clean_id), stored_user, password)
}

pub fn delete_for_vps(vps_id: &str) -> Result<(), String> {
    let clean_id = vps_id.trim();
    if !clean_id.is_empty() {
        delete(&target_for_vps(clean_id))?;
    }
    Ok(())
}

pub fn has_vps_credential(vps_id: &str, ssh_user: &str) -> bool {
    !vps_id.trim().is_empty()
        && load_for_vps(vps_id, ssh_user)
            .ok()
            .flatten()
            .is_some_and(|c| !c.password.is_empty())
}

/// Win32 的 `CRED_MAX_CREDENTIAL_BLOB_SIZE`（固定 5 × 512 字节）。
const CRED_MAX_CREDENTIAL_BLOB_SIZE: usize = 5 * 512;
// This marker identifies credentials encoded as UTF-16LE.
const UTF16_COMMENT: &str = "GXNU campus network login tool";

/// 把 &str 转成以 NUL 结尾的 UTF-16。
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[derive(Clone)]
pub struct StoredCredential {
    pub username: String,
    pub password: String,
}

impl StoredCredential {
    pub fn matches_account(&self, configured_id: &str) -> bool {
        !self.username.is_empty()
            && !self.password.is_empty()
            && (configured_id.is_empty() || self.username == configured_id)
    }
}

/// 读取凭据；不存在返回 `Ok(None)`，其它错误返回 `Err`。
pub fn load(target: &str) -> Result<Option<StoredCredential>, String> {
    let target_w = wide(target);
    let mut credential_ptr: *mut CREDENTIALW = null_mut();
    // SAFETY: 指针与长度由我们提供，成功后必须 CredFree。
    let ok = unsafe { CredReadW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential_ptr) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_NOT_FOUND {
            return Ok(None);
        }
        return Err(format!("CredReadW 失败（错误码 {err}）"));
    }
    let credential = unsafe { &*credential_ptr };
    let username = unsafe { from_wide(credential.UserName) };
    let marked_utf16 = unsafe { from_wide(credential.Comment) } == UTF16_COMMENT;
    let size = credential.CredentialBlobSize as usize;
    let blob = if credential.CredentialBlob.is_null() || size == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(credential.CredentialBlob, size) }.to_vec()
    };
    unsafe { CredFree(credential_ptr as *const _) };
    let password = decode_credential_blob(&blob, marked_utf16)?;
    Ok(Some(StoredCredential { username, password }))
}

pub fn save(target: &str, username: &str, password: &str) -> Result<(), String> {
    let target_w = wide(target);
    let username_w = wide(username);
    let comment = wide(UTF16_COMMENT);
    // 使用 UTF-16-LE 编码写入。
    let mut blob = encode_credential_blob(password);
    if blob.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE {
        return Err("密码过长".to_string());
    }
    let mut credential: CREDENTIALW = unsafe { std::mem::zeroed() };
    credential.Type = CRED_TYPE_GENERIC;
    credential.TargetName = target_w.as_ptr() as *mut u16;
    credential.Comment = comment.as_ptr() as *mut u16;
    credential.UserName = username_w.as_ptr() as *mut u16;
    credential.CredentialBlobSize = blob.len() as u32;
    credential.CredentialBlob = blob.as_mut_ptr();
    credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
    let ok = unsafe { CredWriteW(&credential, 0) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return Err(format!("CredWriteW 失败（错误码 {err}）"));
    }
    Ok(())
}

fn encode_credential_blob(password: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(password.len() * 2);
    for unit in password.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// 优先按 UTF-16-LE 解码，
/// 同时兼容旧版 Rust 误按 UTF-8 写入的凭据。
fn decode_credential_blob(blob: &[u8], marked_utf16: bool) -> Result<String, String> {
    // Older Rust builds wrote unmarked UTF-8 and UTF-16. Preserve their legacy
    // decoding rule only for blobs without the encoding marker.
    if !marked_utf16 && !blob.contains(&0) {
        if let Ok(legacy) = std::str::from_utf8(blob) {
            return Ok(legacy.to_owned());
        }
    }
    let (pairs, remainder) = blob.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err("保存的密码编码无效，请重新保存密码".into());
    }
    let units: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
    String::from_utf16(&units)
        .map(|text| text.trim_end_matches('\0').to_owned())
        .map_err(|_| "保存的密码编码无效，请重新保存密码".into())
}

pub fn delete(target: &str) -> Result<(), String> {
    let target_w = wide(target);
    let ok = unsafe { CredDeleteW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_NOT_FOUND {
            return Ok(());
        }
        return Err(format!("CredDeleteW 失败（错误码 {err}）"));
    }
    Ok(())
}

unsafe fn from_wide(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while unsafe { *ptr.add(len) } != 0 {
        len += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf16_lossy(slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16le_credentials_roundtrip() {
        let blob = encode_credential_blob("Abc@123456!");
        assert_eq!(blob.len(), 22);
        assert!(blob.contains(&0));
        assert_eq!(decode_credential_blob(&blob, true).unwrap(), "Abc@123456!");
    }

    #[test]
    fn utf16le_handles_unicode_and_trailing_nul() {
        let mut blob = encode_credential_blob("密码123");
        blob.extend_from_slice(&[0, 0]);
        assert_eq!(decode_credential_blob(&blob, true).unwrap(), "密码123");
    }

    #[test]
    fn legacy_utf8_blob_is_still_readable() {
        let legacy = b"OldUtf8Pass!".to_vec();
        assert_eq!(
            decode_credential_blob(&legacy, false).unwrap(),
            "OldUtf8Pass!"
        );
    }

    #[test]
    fn marked_unicode_roundtrips_even_when_bytes_are_valid_ascii() {
        let blob = encode_credential_blob("中山");
        assert!(std::str::from_utf8(&blob).is_ok());
        assert_eq!(decode_credential_blob(&blob, true).unwrap(), "中山");
    }

    #[test]
    fn account_targets_and_ids_are_isolated_and_well_formed() {
        assert_eq!(target_for_account("default"), "GXNUCampusLogin/v5/default");
        assert_eq!(target_for_account(""), LEGACY_CREDENTIAL_TARGET);
        let id = generate_account_id();
        assert!(id.starts_with("acc-") && id.len() == 12);

        assert_eq!(target_for_vps("vps-lab1"), "GXNUCampusLogin/vps/vps-lab1");
        let vps_id = generate_vps_id();
        assert!(vps_id.starts_with("vps-") && vps_id.len() == 12);
    }
}
