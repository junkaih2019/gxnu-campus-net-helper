//! OS callbacks, Modern Standby screen/session wake notifications, and process keep-awake guards.
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, NotifyIpInterfaceChange, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE,
};
use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;
use windows_sys::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRegisterSuspendResumeNotification,
    PowerRequestExecutionRequired, PowerRequestSystemRequired, PowerSetRequest,
    PowerSettingRegisterNotification, PowerSettingUnregisterNotification,
    PowerUnregisterSuspendResumeNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS,
    POWERBROADCAST_SETTING,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation,
    POWER_REQUEST_CONTEXT_SIMPLE_STRING, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, REASON_CONTEXT, REASON_CONTEXT_0,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DEVICE_NOTIFY_CALLBACK, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
    PBT_POWERSETTINGCHANGE,
};

const CHANGED: u32 = 0x8000 + 4;

/// 控制台屏幕显示状态（`0` = 息屏，`1` = 亮屏，`2` = 变暗）。
/// Win11 S0 现代待机在屏幕点亮瞬间即回调 `1`，比传统睡眠恢复消息和用户输入密码解锁更早到达。
const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);
/// 当前会话用户活跃状态（`0` = 用户在场/已解锁，`2` = 离开/锁屏空闲）。
const GUID_SESSION_USER_PRESENCE: GUID = GUID::from_u128(0x3c0f4548_c03f_4c4d_b9f2_237ede686376);

const DISPLAY_ON: u32 = 1;
const USER_PRESENT: u32 = 0;
const UNINITIALIZED_STATE: u32 = u32::MAX;
const POWER_REQUEST_CONTEXT_VERSION: u32 = 0;
const KEEP_AWAKE_REASON: &str = "GXNU 校园网守护助手正在后台保持校园网不断线";

const fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1
        && a.data2 == b.data2
        && a.data3 == b.data3
        && a.data4[0] == b.data4[0]
        && a.data4[1] == b.data4[1]
        && a.data4[2] == b.data4[2]
        && a.data4[3] == b.data4[3]
        && a.data4[4] == b.data4[4]
        && a.data4[5] == b.data4[5]
        && a.data4[6] == b.data4[6]
        && a.data4[7] == b.data4[7]
}

/// 守护进程启动时主动退出 Windows 11 后台进程效能限制（EcoQoS）与定时器合并节流，
/// 避免无可见主窗口的托盘守护进程在用户锁屏离开后被系统压低调度优先级或延迟定时器唤醒。
pub fn disable_process_power_throttling() {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

/// 在监控工作线程上同步传统 `SetThreadExecutionState` 标志，与进程级 `PowerSetRequest` 形成双重兜底。
pub fn sync_thread_execution_state(keep_awake: bool) {
    use windows_sys::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
    };
    let flags = if keep_awake {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    unsafe {
        let _ = SetThreadExecutionState(flags);
    }
}

/// 跨线程可控的系统防休眠与防 Win11 现代待机冻结保活接口。
pub trait PowerKeepAlive: Send {
    fn set_keep_awake(&mut self, active: bool);
    fn shutdown(&mut self) {
        self.set_keep_awake(false);
    }
}

pub struct NoopPowerKeepAwake;

impl PowerKeepAlive for NoopPowerKeepAwake {
    fn set_keep_awake(&mut self, _active: bool) {}
}

/// 基于 Win32 `PowerCreateRequest` / `PowerSetRequest` 的进程级防休眠保活句柄：
/// - `PowerRequestSystemRequired`：阻止系统空闲自动进入睡眠（不区分插电或电池）；
/// - `PowerRequestExecutionRequired`：阻止 Win11 现代待机（S0）的 PLM / DAM 冻结本后台进程；
/// - 不申请 `DisplayRequired`，锁屏后显示器照常熄灭省电防烧屏；暂停监控或退出时立即释放。
pub struct Win32PowerKeepAwake {
    handle: HANDLE,
    _reason_utf16: Vec<u16>,
    system_active: bool,
    execution_active: bool,
    log_transitions: bool,
}

// SAFETY: Win32 PowerRequest 内核句柄属于进程级对象，允许在受互斥锁保护的不同线程间调用 PowerSetRequest/PowerClearRequest。
unsafe impl Send for Win32PowerKeepAwake {}

impl Win32PowerKeepAwake {
    pub fn new() -> Self {
        Self::with_logging(true)
    }

    fn with_logging(log_transitions: bool) -> Self {
        let mut reason_utf16: Vec<u16> = KEEP_AWAKE_REASON
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let ctx = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: reason_utf16.as_mut_ptr(),
            },
        };
        let handle = unsafe { PowerCreateRequest(&ctx) };
        if (handle.is_null() || handle == INVALID_HANDLE_VALUE) && log_transitions {
            crate::logging::warn("[POWER_GUARD] 创建系统电源保活请求句柄失败");
        }
        Self {
            handle,
            _reason_utf16: reason_utf16,
            system_active: false,
            execution_active: false,
            log_transitions,
        }
    }

    fn is_valid_handle(&self) -> bool {
        !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE
    }

    fn release_requests(&mut self) -> bool {
        let was_active = self.system_active || self.execution_active;
        if !self.is_valid_handle() {
            self.system_active = false;
            self.execution_active = false;
            return false;
        }
        unsafe {
            if self.execution_active {
                let _ = PowerClearRequest(self.handle, PowerRequestExecutionRequired);
                self.execution_active = false;
            }
            if self.system_active {
                let _ = PowerClearRequest(self.handle, PowerRequestSystemRequired);
                self.system_active = false;
            }
        }
        was_active
    }
}

impl PowerKeepAlive for Win32PowerKeepAwake {
    fn set_keep_awake(&mut self, active: bool) {
        if !self.is_valid_handle() {
            return;
        }
        if active {
            let was_active = self.system_active || self.execution_active;
            unsafe {
                if !self.system_active
                    && PowerSetRequest(self.handle, PowerRequestSystemRequired) != 0
                {
                    self.system_active = true;
                }
                if !self.execution_active
                    && PowerSetRequest(self.handle, PowerRequestExecutionRequired) != 0
                {
                    self.execution_active = true;
                }
            }
            let now_active = self.system_active || self.execution_active;
            if !was_active && now_active && self.log_transitions {
                crate::logging::info(
                    "[POWER_GUARD] 锁屏防休眠保活已启用（阻止系统自动休眠与后台冻结，屏幕照常熄灭）",
                );
            }
        } else {
            let was_active = self.release_requests();
            if was_active && self.log_transitions {
                crate::logging::info(
                    "[POWER_GUARD] 锁屏防休眠保活已释放（允许系统按电源计划休眠）",
                );
            }
        }
    }

    fn shutdown(&mut self) {
        let _ = self.release_requests();
    }
}

impl Drop for Win32PowerKeepAwake {
    fn drop(&mut self) {
        let _ = self.release_requests();
        if self.is_valid_handle() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
            self.handle = null_mut();
        }
    }
}

struct PowerCallbackContext {
    tid: u32,
    display_state: AtomicU32,
    user_presence: AtomicU32,
}

impl PowerCallbackContext {
    fn new(tid: u32) -> Self {
        Self {
            tid,
            display_state: AtomicU32::new(UNINITIALIZED_STATE),
            user_presence: AtomicU32::new(UNINITIALIZED_STATE),
        }
    }
}

unsafe extern "system" fn interface_changed(
    context: *const c_void,
    _: *const MIB_IPINTERFACE_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    crate::post_thread_msg(context as usize as u32, CHANGED);
}

unsafe extern "system" fn power_event(
    context: *const c_void,
    event: u32,
    setting_data: *const c_void,
) -> u32 {
    if context.is_null() {
        return 0;
    }
    let ctx = &*(context as *const PowerCallbackContext);
    if matches!(event, PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND) {
        crate::post_thread_msg(ctx.tid, CHANGED);
        return 0;
    }
    if event == PBT_POWERSETTINGCHANGE && !setting_data.is_null() {
        let pbs = &*(setting_data as *const POWERBROADCAST_SETTING);
        if pbs.DataLength >= 4 {
            let raw = std::slice::from_raw_parts(pbs.Data.as_ptr(), 4);
            let value = u32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]);
            if guid_eq(&pbs.PowerSetting, &GUID_CONSOLE_DISPLAY_STATE) {
                let prev = ctx.display_state.swap(value, Ordering::AcqRel);
                // 忽略首次注册时的当前状态回放；仅在屏幕由熄灭/变暗重新点亮时抢先唤醒重连。
                if prev != UNINITIALIZED_STATE && prev != DISPLAY_ON && value == DISPLAY_ON {
                    crate::post_thread_msg(ctx.tid, CHANGED);
                }
            } else if guid_eq(&pbs.PowerSetting, &GUID_SESSION_USER_PRESENCE) {
                let prev = ctx.user_presence.swap(value, Ordering::AcqRel);
                // 用户从离开/锁屏空闲重新回到电脑前（含未关屏仅锁屏后解锁）时立即触发复查。
                if prev != UNINITIALIZED_STATE && prev != USER_PRESENT && value == USER_PRESENT {
                    crate::post_thread_msg(ctx.tid, CHANGED);
                }
            }
        }
    }
    0
}

pub struct NetworkEvents {
    interface: HANDLE,
    power: HANDLE,
    display_power: HANDLE,
    presence_power: HANDLE,
    _callback_ctx: Box<PowerCallbackContext>,
    power_params: Box<DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS>,
}

impl NetworkEvents {
    pub fn register(tid: u32) -> Self {
        let tid_context = tid as usize as *mut c_void;
        let mut callback_ctx = Box::new(PowerCallbackContext::new(tid));
        let cb_ctx_ptr: *mut c_void = (&raw mut *callback_ctx).cast();
        let mut events = Self {
            interface: null_mut(),
            power: null_mut(),
            display_power: null_mut(),
            presence_power: null_mut(),
            _callback_ctx: callback_ctx,
            power_params: Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(power_event),
                Context: cb_ctx_ptr,
            }),
        };
        unsafe {
            let err = NotifyIpInterfaceChange(
                AF_UNSPEC,
                Some(interface_changed),
                tid_context,
                0,
                &mut events.interface,
            );
            if err != 0 {
                crate::logging::warn(&format!("[NETWORK_EVENT_ERROR] 监听接口变化失败：{err}"));
            }
            let params_handle: HANDLE = (&raw mut *events.power_params).cast();
            let err = PowerRegisterSuspendResumeNotification(
                DEVICE_NOTIFY_CALLBACK,
                params_handle,
                &mut events.power,
            );
            if err != 0 {
                crate::logging::warn(&format!("[NETWORK_EVENT_ERROR] 监听系统恢复失败：{err}"));
            }
            let err = PowerSettingRegisterNotification(
                &GUID_CONSOLE_DISPLAY_STATE,
                DEVICE_NOTIFY_CALLBACK,
                params_handle,
                &mut events.display_power,
            );
            if err != 0 {
                crate::logging::warn(&format!(
                    "[NETWORK_EVENT_ERROR] 监听屏幕唤醒状态失败：{err}"
                ));
            }
            let err = PowerSettingRegisterNotification(
                &GUID_SESSION_USER_PRESENCE,
                DEVICE_NOTIFY_CALLBACK,
                params_handle,
                &mut events.presence_power,
            );
            if err != 0 {
                crate::logging::warn(&format!(
                    "[NETWORK_EVENT_ERROR] 监听用户会话在场状态失败：{err}"
                ));
            }
        }
        events
    }

    pub fn handle(&self, msg: &MSG, control: &crate::monitor::MonitorControl) -> bool {
        if msg.hwnd.is_null() && msg.message == CHANGED {
            control.network_changed();
            return true;
        }
        false
    }
}

impl Drop for NetworkEvents {
    fn drop(&mut self) {
        // Unregister on the tray thread before `_callback_ctx` and `power_params` drop.
        unsafe {
            if !self.presence_power.is_null() {
                PowerSettingUnregisterNotification(self.presence_power as isize);
            }
            if !self.display_power.is_null() {
                PowerSettingUnregisterNotification(self.display_power as isize);
            }
            if !self.power.is_null() {
                PowerUnregisterSuspendResumeNotification(self.power as isize);
            }
            if !self.interface.is_null() {
                CancelMibChangeNotify2(self.interface);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(C)]
    struct TestPowerSettingDword {
        guid: GUID,
        data_len: u32,
        value: u32,
    }

    #[test]
    fn native_callbacks_wake_the_tray_for_resume_display_on_user_presence_and_interface_changes() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            PeekMessageW, PBT_APMSUSPEND, PM_REMOVE,
        };
        let raw_tid = crate::current_thread_id();
        let tid_ptr = raw_tid as usize as *const c_void;
        let ctx = PowerCallbackContext::new(raw_tid);
        let ctx_ptr = (&raw const ctx).cast::<c_void>();
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            // Peek establishes this test thread's Windows message queue.
            while PeekMessageW(&mut msg, null_mut(), CHANGED, CHANGED, PM_REMOVE) != 0 {}

            power_event(ctx_ptr, PBT_APMSUSPEND, std::ptr::null());
            assert_eq!(
                PeekMessageW(&mut msg, null_mut(), CHANGED, CHANGED, PM_REMOVE),
                0
            );

            // 首次注册时的初始亮屏/在场状态回放不应误触发唤醒
            let init_display = TestPowerSettingDword {
                guid: GUID_CONSOLE_DISPLAY_STATE,
                data_len: 4,
                value: DISPLAY_ON,
            };
            power_event(
                ctx_ptr,
                PBT_POWERSETTINGCHANGE,
                (&raw const init_display).cast(),
            );
            let init_presence = TestPowerSettingDword {
                guid: GUID_SESSION_USER_PRESENCE,
                data_len: 4,
                value: USER_PRESENT,
            };
            power_event(
                ctx_ptr,
                PBT_POWERSETTINGCHANGE,
                (&raw const init_presence).cast(),
            );
            assert_eq!(
                PeekMessageW(&mut msg, null_mut(), CHANGED, CHANGED, PM_REMOVE),
                0
            );

            // 锁屏息屏（1 -> 0）与用户离开（0 -> 2）不应触发无谓唤醒
            let display_off = TestPowerSettingDword {
                guid: GUID_CONSOLE_DISPLAY_STATE,
                data_len: 4,
                value: 0,
            };
            power_event(
                ctx_ptr,
                PBT_POWERSETTINGCHANGE,
                (&raw const display_off).cast(),
            );
            let user_away = TestPowerSettingDword {
                guid: GUID_SESSION_USER_PRESENCE,
                data_len: 4,
                value: 2,
            };
            power_event(
                ctx_ptr,
                PBT_POWERSETTINGCHANGE,
                (&raw const user_away).cast(),
            );
            assert_eq!(
                PeekMessageW(&mut msg, null_mut(), CHANGED, CHANGED, PM_REMOVE),
                0
            );

            // 亮屏（0 -> 1）、用户返回解锁（2 -> 0）、传统睡眠恢复、网卡接口变化均应立即投递唤醒消息
            power_event(
                ctx_ptr,
                PBT_POWERSETTINGCHANGE,
                (&raw const init_display).cast(),
            );
            power_event(
                ctx_ptr,
                PBT_POWERSETTINGCHANGE,
                (&raw const init_presence).cast(),
            );
            power_event(ctx_ptr, PBT_APMRESUMEAUTOMATIC, std::ptr::null());
            interface_changed(tid_ptr, std::ptr::null(), 0);

            for _ in 0..4 {
                assert_ne!(
                    PeekMessageW(&mut msg, null_mut(), CHANGED, CHANGED, PM_REMOVE),
                    0
                );
                assert!(msg.hwnd.is_null());
            }
            assert_eq!(
                PeekMessageW(&mut msg, null_mut(), CHANGED, CHANGED, PM_REMOVE),
                0
            );
        }
    }

    #[test]
    fn win32_power_keep_awake_acquires_and_releases_cleanly() {
        let mut guard = Win32PowerKeepAwake::with_logging(false);
        assert!(guard.is_valid_handle());
        guard.set_keep_awake(true);
        assert!(guard.system_active);
        assert!(guard.execution_active);
        // 重复启用幂等，不叠加引用计数
        guard.set_keep_awake(true);
        assert!(guard.system_active);
        guard.set_keep_awake(false);
        assert!(!guard.system_active);
        assert!(!guard.execution_active);
    }
}
