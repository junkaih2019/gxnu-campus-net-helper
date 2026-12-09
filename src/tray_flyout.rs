//! 现代 Windows 11 Fluent 风格托盘左键快捷浮窗（纯 Win32 GDI + DWM 原生圆角与阴影）。
//!
//! 特点：
//! - 零 OpenGL、零额外字库内存占用，保持轻守护进程 ~5 MB 内存与 < 5ms 瞬时弹出
//! - 竖长方形一屏融合三大核心信息：精简「账号流量」（运营商/校园网可切换）、精简「在线设备」、微缩「连接稳定性」（7h/24h 可切换）
//! - 底部提供「立即检测」「暂停/开始守护」「打开主界面 →」一键操作
//! - 点击浮窗外、按 Esc 或再次单击托盘图标自动收起，自动跟随浅色/深色主题与 Per-Monitor DPI

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect,
    GetMonitorInfoW, InvalidateRect, LineTo, MonitorFromPoint, MoveToEx, RoundRect, SelectObject,
    SetBkMode, SetTextColor, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, FW_BOLD, FW_NORMAL,
    MONITORINFO, MONITOR_DEFAULTTONEAREST, NULL_BRUSH, NULL_PEN, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetWindowLongPtrW,
    IsWindowVisible, LoadCursorW, RegisterClassW, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, CS_DROPSHADOW, CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOREDRAW, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_HIDE, SW_SHOW, WA_INACTIVE, WM_ACTIVATE, WM_CLOSE, WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_WINDOWPOSCHANGED, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::metrics_store::{
    build_health_track, compute_stats, filter_range, outages_in_range, MetricsStore,
    TelemetryPoint, TimeRange, TrackState,
};
use crate::models::{
    DisconnectReason, MonitorSnapshot, MonitorState, OnlineDevice, SelfServiceState,
    SelfServiceStatus, TrafficSummary,
};
use crate::tray::TrayAction;

pub(crate) const FLYOUT_CLASS_NAME: &str = "GXNUGuardFluentTrayFlyout";
const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWA_BORDER_COLOR: u32 = 34;
const DWMWCP_ROUND: u32 = 2;

const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
const TME_LEAVE_FLAG: u32 = 0x0000_0002;
const VK_RETURN: u16 = 0x0D;
const VK_ESCAPE: u16 = 0x1B;
const DT_WORDBREAK_FLAG: u32 = 0x0000_0010;
const DEVICE_KICK_TIMEOUT: Duration = Duration::from_secs(8);

#[repr(C)]
struct TrackMouseEventStruct {
    cb_size: u32,
    dw_flags: u32,
    hwnd_track: HWND,
    dw_hover_time: u32,
}

#[link(name = "user32")]
extern "system" {
    fn GetDpiForWindow(hwnd: HWND) -> u32;
    fn TrackMouseEvent(lpeventtrack: *mut TrackMouseEventStruct) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn GdiFlush() -> i32;
}

/// 浮窗共享只读数据源（直接复用守护进程内存状态，零额外拷贝或轮询）。
pub struct FlyoutDataSources {
    pub app_dir: PathBuf,
    pub latest_snapshot: Arc<Mutex<Option<MonitorSnapshot>>>,
    pub online_since_unix: Arc<Mutex<Option<i64>>>,
    pub latest_traffic: Arc<Mutex<TrafficSummary>>,
    pub latest_self_service: Arc<Mutex<SelfServiceState>>,
    pub active_account_label: Arc<Mutex<String>>,
    pub active_carrier: Arc<Mutex<String>>,
    pub metrics_store: Arc<MetricsStore>,
}

#[derive(Clone, Copy)]
struct FlyoutPalette {
    dark: bool,
    bg: COLORREF,
    subtle: COLORREF,
    border: COLORREF,
    divider: COLORREF,
    text: COLORREF,
    text_sec: COLORREF,
    text_muted: COLORREF,
    accent: COLORREF,
    accent_hover: COLORREF,
    accent_soft: COLORREF,
    accent_border: COLORREF,
    ok: COLORREF,
    ok_soft: COLORREF,
    ok_border: COLORREF,
    warn: COLORREF,
    warn_soft: COLORREF,
    warn_border: COLORREF,
    danger: COLORREF,
    danger_soft: COLORREF,
    danger_border: COLORREF,
    neutral: COLORREF,
    neutral_soft: COLORREF,
    neutral_border: COLORREF,
    pill_bg: COLORREF,
    pill_border: COLORREF,
    btn_bg: COLORREF,
    btn_hover: COLORREF,
    btn_border: COLORREF,
    idle_pill: COLORREF,
}

impl FlyoutPalette {
    fn load(app_dir: &Path) -> Self {
        Self::of(detect_dark_mode(app_dir))
    }

    fn of(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                bg: rgb(0x1B, 0x1F, 0x27),
                subtle: rgb(0x15, 0x18, 0x20),
                border: rgb(0x2F, 0x36, 0x44),
                divider: rgb(0x28, 0x2E, 0x3A),
                text: rgb(0xF1, 0xF5, 0xF9),
                text_sec: rgb(0xB4, 0xBE, 0xCE),
                text_muted: rgb(0x8B, 0x95, 0xA7),
                accent: rgb(0x3B, 0x82, 0xF6),
                accent_hover: rgb(0x60, 0xA5, 0xFA),
                accent_soft: rgb(0x1C, 0x2A, 0x44),
                accent_border: rgb(0x2A, 0x45, 0x75),
                ok: rgb(0x10, 0xB9, 0x81),
                ok_soft: rgb(0x11, 0x2D, 0x26),
                ok_border: rgb(0x19, 0x52, 0x42),
                warn: rgb(0xF5, 0x9E, 0x0B),
                warn_soft: rgb(0x31, 0x25, 0x13),
                warn_border: rgb(0x5C, 0x41, 0x18),
                danger: rgb(0xF8, 0x71, 0x71),
                danger_soft: rgb(0x33, 0x1A, 0x1D),
                danger_border: rgb(0x5E, 0x28, 0x2E),
                neutral: rgb(0x94, 0xA3, 0xB8),
                neutral_soft: rgb(0x25, 0x29, 0x32),
                neutral_border: rgb(0x38, 0x3E, 0x4B),
                pill_bg: rgb(0x23, 0x28, 0x33),
                pill_border: rgb(0x34, 0x3B, 0x49),
                btn_bg: rgb(0x23, 0x28, 0x33),
                btn_hover: rgb(0x2B, 0x32, 0x40),
                btn_border: rgb(0x34, 0x3B, 0x49),
                idle_pill: rgb(0x2D, 0x34, 0x42),
            }
        } else {
            Self {
                dark: false,
                bg: rgb(0xFF, 0xFF, 0xFF),
                subtle: rgb(0xF5, 0xF7, 0xFA),
                border: rgb(0xDC, 0xE2, 0xEC),
                divider: rgb(0xE6, 0xEB, 0xF2),
                text: rgb(0x11, 0x18, 0x27),
                text_sec: rgb(0x4B, 0x55, 0x63),
                text_muted: rgb(0x6B, 0x76, 0x88),
                accent: rgb(0x25, 0x63, 0xEB),
                accent_hover: rgb(0x1D, 0x4E, 0xD8),
                accent_soft: rgb(0xEB, 0xF3, 0xFF),
                accent_border: rgb(0xBF, 0xDB, 0xFE),
                ok: rgb(0x05, 0x96, 0x69),
                ok_soft: rgb(0xEC, 0xFD, 0xF5),
                ok_border: rgb(0xA7, 0xF3, 0xD0),
                warn: rgb(0xD9, 0x77, 0x06),
                warn_soft: rgb(0xFF, 0xFB, 0xEB),
                warn_border: rgb(0xFD, 0xE6, 0x8A),
                danger: rgb(0xDC, 0x26, 0x26),
                danger_soft: rgb(0xFE, 0xF2, 0xF2),
                danger_border: rgb(0xFE, 0xCA, 0xCA),
                neutral: rgb(0x64, 0x74, 0x8B),
                neutral_soft: rgb(0xF1, 0xF5, 0xF9),
                neutral_border: rgb(0xCB, 0xD5, 0xE1),
                pill_bg: rgb(0xFF, 0xFF, 0xFF),
                pill_border: rgb(0xDC, 0xE2, 0xEC),
                btn_bg: rgb(0xF8, 0xFA, 0xFC),
                btn_hover: rgb(0xEE, 0xF2, 0xF7),
                btn_border: rgb(0xDC, 0xE2, 0xEC),
                idle_pill: rgb(0xDC, 0xE2, 0xEB),
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlyoutTrafficMode {
    Carrier,
    Campus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitTarget {
    AccountChip,
    SelectAccount(usize),
    ManageAccounts,
    DismissOverlay,
    ConfirmVpnSwitch,
    CancelVpnSwitch,
    KickDevice(usize),
    ConfirmLocalKick,
    CancelLocalKick,
    TrafficCarrier,
    TrafficCampus,
    Range7h,
    Range24h,
    CheckNow,
    ToggleMonitor,
    OpenMain,
    Exit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FlyoutAccountItem {
    id: String,
    display_name: String,
    masked_student_id: String,
    has_remark: bool,
    carrier: String,
    carrier_label: &'static str,
    is_active: bool,
    has_cred: bool,
}

#[derive(Clone, Copy)]
struct HitBox {
    target: HitTarget,
    rect: RECT,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
enum FlyoutDeviceKind {
    Pc,
    Phone,
    Tablet,
    Router,
    Server,
}

impl FlyoutDeviceKind {
    fn from_portal(terminal_type: &str, is_server: bool) -> Self {
        if is_server {
            return Self::Server;
        }
        match terminal_type.trim() {
            "手机" => Self::Phone,
            "平板" => Self::Tablet,
            "路由" => Self::Router,
            _ => Self::Pc,
        }
    }
}

#[derive(Clone)]
#[cfg_attr(test, derive(Debug, PartialEq))]
struct FlyoutDeviceView {
    kind: FlyoutDeviceKind,
    ip: String,
    vps_label: String,
    is_local: bool,
    is_conflict: bool,
    duration: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug))]
enum SlotKind {
    Online,
    Outage,
    Offline,
    Idle,
}

#[derive(Default)]
#[cfg_attr(test, derive(Clone, Debug, PartialEq))]
struct FlyoutModel {
    // Header
    status_title: &'static str,
    status_dot: COLORREF,
    status_soft: COLORREF,
    has_account: bool,
    chip_name: String,
    chip_carrier: &'static str,
    header_fault_sub: String,
    monitoring_enabled: bool,

    // Traffic
    has_portal_traffic: bool,
    traffic_hero: String,
    traffic_sub: String,
    traffic_sub_color: COLORREF,
    traffic_sub_bold: bool,
    traffic_dual_bar: bool,
    traffic_bar_ratio: f32,
    traffic_bar_color: COLORREF,
    traffic_bar_has_left: bool,
    traffic_bar_has_right: bool,
    traffic_foot_left: String,
    traffic_foot_left_dot: Option<COLORREF>,
    traffic_foot_right: String,
    traffic_foot_right_dot: Option<COLORREF>,

    // Online devices
    devices_badge: String,
    devices_badge_fg: COLORREF,
    devices_badge_bg: COLORREF,
    devices_badge_bd: COLORREF,
    devices: Vec<FlyoutDeviceView>,
    devices_overflow_extra: usize,
    devices_empty_hint: String,

    // Stability
    uptime_text: String,
    uptime_color: COLORREF,
    outage_summary: String,
    slots: Vec<SlotKind>,
    ruler_left: String,
}

struct FlyoutState {
    sources: FlyoutDataSources,
    on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
    palette: FlyoutPalette,
    traffic_mode: FlyoutTrafficMode,
    traffic_user_override: bool,
    last_account_label: String,
    last_carrier: String,
    accounts: Vec<FlyoutAccountItem>,
    vps_labels: std::collections::HashMap<String, String>,
    account_dropdown_open: bool,
    vpn_confirm_target: Option<FlyoutAccountItem>,
    local_kick_confirm_ip: Option<String>,
    kicking_ips: Vec<(String, Instant)>,
    range: TimeRange,
    dpi: u32,
    width_px: i32,
    height_px: i32,
    anchor_x: Option<i32>,
    hovered: Option<HitTarget>,
    tracking_mouse: bool,
    hits: Vec<HitBox>,
    model: FlyoutModel,
    telemetry_cache: Vec<TelemetryPoint>,
    last_shown: Option<Instant>,
    last_deactivated: Option<Instant>,
}

impl FlyoutState {
    fn release_hidden_data(&mut self) {
        self.telemetry_cache = Vec::new();
        self.hits = Vec::new();
        self.accounts = Vec::new();
        self.vps_labels = std::collections::HashMap::new();
        self.model = FlyoutModel::default();
        self.account_dropdown_open = false;
        self.vpn_confirm_target = None;
        self.local_kick_confirm_ip = None;
        self.hovered = None;
        self.tracking_mouse = false;

        // 快速重开时仍须禁止重复注销同一设备。
        self.kicking_ips
            .retain(|(_, started)| started.elapsed() < DEVICE_KICK_TIMEOUT);
        self.kicking_ips.shrink_to_fit();
    }
}

pub struct FluentTrayFlyout {
    hwnd: HWND,
    state_ptr: *mut FlyoutState,
}

impl FluentTrayFlyout {
    pub fn new<F>(sources: FlyoutDataSources, on_action: F) -> Result<Self, String>
    where
        F: Fn(TrayAction) + Send + Sync + 'static,
    {
        unsafe {
            let hinstance = GetModuleHandleW(null());
            let class_w = to_wide(FLYOUT_CLASS_NAME);
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
                lpfnWndProc: Some(flyout_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_w.as_ptr(),
            };
            RegisterClassW(&wc);

            let palette = FlyoutPalette::load(&sources.app_dir);
            let init_acct_label = sources
                .active_account_label
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let init_carrier = sources
                .active_carrier
                .lock()
                .map(|g| g.clone())
                .unwrap_or_else(|_| "2".to_string());
            let init_mode = if init_carrier == "0" {
                FlyoutTrafficMode::Campus
            } else {
                FlyoutTrafficMode::Carrier
            };
            let boxed = Box::new(FlyoutState {
                sources,
                on_action: Arc::new(on_action),
                palette,
                traffic_mode: init_mode,
                traffic_user_override: false,
                last_account_label: init_acct_label,
                last_carrier: init_carrier,
                accounts: Vec::new(),
                vps_labels: std::collections::HashMap::new(),
                account_dropdown_open: false,
                vpn_confirm_target: None,
                local_kick_confirm_ip: None,
                kicking_ips: Vec::new(),
                range: TimeRange::H7,
                dpi: 96,
                width_px: 326,
                height_px: 401,
                anchor_x: None,
                hovered: None,
                tracking_mouse: false,
                hits: Vec::new(),
                model: FlyoutModel::default(),
                telemetry_cache: Vec::new(),
                last_shown: None,
                last_deactivated: None,
            });
            let state_ptr = Box::into_raw(boxed);

            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class_w.as_ptr(),
                class_w.as_ptr(),
                WS_POPUP,
                0,
                0,
                326,
                390,
                null_mut(),
                null_mut(),
                hinstance,
                null_mut(),
            );
            if hwnd.is_null() {
                drop(Box::from_raw(state_ptr));
                return Err("创建托盘快捷浮窗失败".to_string());
            }

            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

            let corner_pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner_pref as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );

            Ok(Self { hwnd, state_ptr })
        }
    }

    /// 左键单击托盘图标：若浮窗已展示或刚因点击图标而失焦收起（< 280ms），则收起不重复弹出；否则弹出刷新。
    pub fn toggle_at_cursor(&mut self) -> bool {
        unsafe {
            let state = &mut *self.state_ptr;
            if IsWindowVisible(self.hwnd) != 0 {
                self.hide();
                return false;
            }
            if state
                .last_deactivated
                .is_some_and(|t| t.elapsed() < Duration::from_millis(280))
            {
                state.last_deactivated = None;
                return false;
            }
            self.show_at_cursor_inner()
        }
    }

    /// 若浮窗当前处于可见状态，则即时同步最新状态并重绘（例如点击「立即检测」或自助服务返回后）。
    pub fn refresh_if_visible(&mut self) {
        unsafe {
            refresh_visible_flyout(self.hwnd, &mut *self.state_ptr, false);
        }
    }

    pub fn hide(&mut self) {
        unsafe {
            hide_flyout_window(self.hwnd);
        }
    }

    unsafe fn show_at_cursor_inner(&mut self) -> bool {
        let palette = FlyoutPalette::load(&(*self.state_ptr).sources.app_dir);
        let dark_val: u32 = if palette.dark { 1 } else { 0 };
        let _ = DwmSetWindowAttribute(
            self.hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        );
        let border_color = palette.border;
        let _ = DwmSetWindowAttribute(
            self.hwnd,
            DWMWA_BORDER_COLOR,
            &border_color as *const COLORREF as *const c_void,
            std::mem::size_of::<COLORREF>() as u32,
        );

        let dpi = GetDpiForWindow(self.hwnd).max(96);
        let state = &mut *self.state_ptr;
        state.palette = palette;
        state.dpi = dpi;
        state.width_px = scale(326, dpi);
        // 先以零尺寸进入可见态。同步读盘并算出最终高度后再呈现首帧。
        if SetWindowPos(
            self.hwnd,
            null_mut(),
            0,
            0,
            0,
            0,
            SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW,
        ) == 0
            || !refresh_visible_flyout(self.hwnd, &mut *self.state_ptr, true)
        {
            return false;
        }
        ShowWindow(self.hwnd, SW_SHOW);
        SetForegroundWindow(self.hwnd);
        true
    }
}

impl Drop for FluentTrayFlyout {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                DestroyWindow(self.hwnd);
                self.hwnd = null_mut();
            }
            if !self.state_ptr.is_null() {
                drop(Box::from_raw(self.state_ptr));
                self.state_ptr = null_mut();
            }
        }
    }
}

unsafe fn hide_flyout_window(hwnd: HWND) {
    if IsWindowVisible(hwnd) != 0 {
        ShowWindow(hwnd, SW_HIDE);
    }
}

unsafe fn sync_flyout_height(hwnd: HWND, state: &mut FlyoutState) {
    let new_h = compute_height_px(state);
    if new_h != state.height_px {
        state.height_px = new_h;
        position_flyout_window(hwnd, state, false);
    }
}

unsafe fn position_flyout_window(hwnd: HWND, state: &mut FlyoutState, use_cursor: bool) {
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);

    let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let (work_left, work_top, work_right, work_bottom) = if GetMonitorInfoW(monitor, &mut mi) != 0 {
        (
            mi.rcWork.left,
            mi.rcWork.top,
            mi.rcWork.right,
            mi.rcWork.bottom,
        )
    } else {
        (0, 0, 1920, 1040)
    };

    let win_w = state.width_px;
    let win_h = state.height_px;
    let margin = scale(10, state.dpi);

    let mut x = if use_cursor {
        pt.x - win_w / 2
    } else {
        state.anchor_x.unwrap_or(work_right - win_w - margin)
    };
    let mut y = work_bottom - win_h - margin;
    if x + win_w > work_right - margin {
        x = work_right - win_w - margin;
    }
    if x < work_left + margin {
        x = work_left + margin;
    }
    if y < work_top + margin {
        y = work_top + margin;
    }
    if y + win_h > work_bottom - margin {
        y = work_bottom - win_h - margin;
    }
    state.anchor_x = Some(x);

    SetWindowPos(hwnd, HWND_TOPMOST, x, y, win_w, win_h, SWP_NOACTIVATE);
}

fn compute_height_px(state: &FlyoutState) -> i32 {
    let d = state.dpi;
    let dev_rows = state.model.devices.len().clamp(1, 3) as i32;
    let dev_list_h = dev_rows * 26 + (dev_rows - 1) * 5;
    let extra_h = if state.model.devices_overflow_extra > 0 {
        16
    } else {
        0
    };
    // top(13) + hdr(25 or 43) + sep(17) + traffic(84) + sep(17) + dev_hdr(22) + gap(6) + dev_list + extra
    // + sep(17) + stab(56) + footer_top_gap(10) + footer_strip(36)
    let hdr_h = if state.model.header_fault_sub.is_empty() {
        25
    } else {
        43
    };
    let base_logical_h =
        13 + hdr_h + 17 + 84 + 17 + 22 + 6 + dev_list_h + extra_h + 17 + 56 + 10 + 36;
    let logical_h = if state.account_dropdown_open {
        let n = state.accounts.len() as i32;
        let rows_h = if n > 0 { n * 38 + (n - 1) * 3 } else { 0 };
        let drop_card_h = 7 + 22 + 6 + rows_h + 6 + 28 + 7;
        base_logical_h.max(41 + drop_card_h + 12)
    } else {
        base_logical_h
    };
    scale(logical_h, d)
}

fn load_flyout_accounts_and_vps(
    app_dir: &Path,
) -> (
    Vec<FlyoutAccountItem>,
    std::collections::HashMap<String, String>,
) {
    let store = crate::config::SettingsStore {
        app_dir: app_dir.to_path_buf(),
        path: app_dir.join("config.json"),
    };
    let settings = store.load();
    let accounts = settings
        .accounts
        .iter()
        .map(|acc| FlyoutAccountItem {
            id: acc.id.clone(),
            display_name: settings.account_display_name(acc),
            masked_student_id: acc.masked_student_id(),
            has_remark: !acc.remark.trim().is_empty(),
            carrier: acc.carrier.clone(),
            carrier_label: carrier_name(&acc.carrier),
            is_active: acc.id == settings.active_account_id,
            has_cred: crate::credentials::has_credential_for(&acc.id, &acc.student_id),
        })
        .collect();
    let vps_labels = settings.vps_remarks_by_ip(None);
    (accounts, vps_labels)
}

unsafe fn refresh_visible_flyout(hwnd: HWND, state: &mut FlyoutState, opening: bool) -> bool {
    if IsWindowVisible(hwnd) == 0 {
        return false;
    }
    refresh_flyout_state(state, opening, Local::now().timestamp());
    if opening {
        state.height_px = compute_height_px(state);
        state.last_shown = Some(Instant::now());
        position_flyout_window(hwnd, state, true);
    } else {
        sync_flyout_height(hwnd, state);
    }
    InvalidateRect(hwnd, null(), 0);
    true
}

fn refresh_flyout_state(state: &mut FlyoutState, reload_telemetry: bool, now_unix: i64) {
    let snap = state
        .sources
        .latest_snapshot
        .lock()
        .ok()
        .and_then(|g| g.clone());
    let local_traffic = state
        .sources
        .latest_traffic
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let ss = state
        .sources
        .latest_self_service
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let acct_label = state
        .sources
        .active_account_label
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let carrier = state
        .sources
        .active_carrier
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "2".to_string());

    let account_changed = acct_label != state.last_account_label || carrier != state.last_carrier;
    if account_changed {
        state.last_account_label = acct_label.clone();
        state.last_carrier = carrier.clone();
        state.traffic_user_override = false;
    }
    if !state.traffic_user_override {
        state.traffic_mode = if carrier == "0" {
            FlyoutTrafficMode::Campus
        } else {
            FlyoutTrafficMode::Carrier
        };
    }

    if reload_telemetry || account_changed {
        let (accounts, vps_labels) = load_flyout_accounts_and_vps(&state.sources.app_dir);
        state.accounts = accounts;
        state.vps_labels = vps_labels;
    }
    if reload_telemetry || state.telemetry_cache.is_empty() {
        state.telemetry_cache = MetricsStore::history(&state.sources.app_dir);
    }

    state.kicking_ips.retain(|(ip, started)| {
        started.elapsed() < DEVICE_KICK_TIMEOUT
            && ss
                .data
                .as_ref()
                .is_some_and(|d| d.online_devices.iter().any(|dev| &dev.ip == ip))
    });

    state.model = build_flyout_model(
        &state.palette,
        snap.as_ref(),
        now_unix,
        &local_traffic,
        &ss,
        &acct_label,
        &carrier,
        state.traffic_mode,
        &state.telemetry_cache,
        state.range,
        &state.vps_labels,
    );
}

#[allow(clippy::too_many_arguments)]
fn build_flyout_model(
    p: &FlyoutPalette,
    snap: Option<&MonitorSnapshot>,
    now_unix: i64,
    local_traffic: &TrafficSummary,
    ss: &SelfServiceState,
    acct_label: &str,
    carrier: &str,
    traffic_mode: FlyoutTrafficMode,
    telemetry: &[TelemetryPoint],
    range: TimeRange,
    vps_labels: &std::collections::HashMap<String, String>,
) -> FlyoutModel {
    let mon_state = snap.map(|s| s.state).unwrap_or(MonitorState::Paused);
    let monitoring_enabled = snap.is_some_and(|s| s.monitoring_enabled);
    let login_rejected = snap.and_then(|s| s.reason) == Some(DisconnectReason::LoginRejected);

    let (status_title, status_dot, status_soft) = match mon_state {
        MonitorState::Online => ("校园网已连接", p.ok, p.ok_soft),
        MonitorState::Checking => ("正在检测网络", p.accent, p.accent_soft),
        MonitorState::Authenticating | MonitorState::Verifying | MonitorState::Suspect => {
            ("正在自动恢复", p.warn, p.warn_soft)
        }
        MonitorState::Offline => ("网络连接异常", p.danger, p.danger_soft),
        MonitorState::Paused | MonitorState::Stopped => ("守护已暂停", p.neutral, p.neutral_soft),
    };

    let campus_ip = snap
        .map(|s| s.metrics.effective_campus_ip().to_string())
        .filter(|ip| !ip.is_empty())
        .or_else(|| {
            if mon_state == MonitorState::Online {
                ss.data.as_ref().and_then(|d| {
                    (d.online_devices.len() == 1).then(|| d.online_devices[0].ip.clone())
                })
            } else {
                None
            }
        })
        .unwrap_or_default();

    let acct = acct_label.trim();
    let has_account = !acct.is_empty() && acct != "未配置账号";
    let chip_name = if has_account {
        truncate_chars(acct, 8)
    } else {
        "未配置账号".to_string()
    };
    let raw_carrier = carrier_name(carrier);
    let chip_carrier = if has_account && chip_name != raw_carrier {
        raw_carrier
    } else {
        ""
    };

    // 单行极简顶栏：在线/暂停/检测时保持纯粹单行；仅在断网异常或自动恢复时展开一行故障原因
    let header_fault_sub = if matches!(
        mon_state,
        MonitorState::Offline
            | MonitorState::Authenticating
            | MonitorState::Verifying
            | MonitorState::Suspect
    ) {
        snap.map(|s| s.message.trim().to_string())
            .filter(|m| !m.is_empty() && m != status_title)
            .unwrap_or_default()
    } else {
        String::new()
    };

    // ── Section 1: 账号流量 ──────────────────────────────────────────
    let traffic_data = ss.data.as_ref().filter(|d| d.has_traffic_summary());
    let has_portal_traffic = traffic_data.is_some();
    let (
        traffic_hero,
        traffic_sub,
        traffic_sub_color,
        traffic_sub_bold,
        traffic_dual_bar,
        traffic_bar_ratio,
        traffic_bar_color,
        traffic_bar_has_left,
        traffic_bar_has_right,
        traffic_foot_left,
        traffic_foot_left_dot,
        traffic_foot_right,
        traffic_foot_right_dot,
    ) = if let Some(data) = traffic_data {
        let t = &data.traffic;
        let cache_lbl = data.cache_age_label(now_unix);
        match traffic_mode {
            FlyoutTrafficMode::Carrier => {
                let down = t.month_down_mb.max(0.0);
                let up = t.month_up_mb.max(0.0);
                let total = down + up;
                let dl_frac = if total > 0.001 {
                    (down / total) as f32
                } else {
                    0.0
                };
                let dl_pct = (dl_frac * 100.0).round() as u32;
                let ul_pct = 100u32.saturating_sub(dl_pct);
                (
                    format_mb(total),
                    cache_lbl
                        .as_ref()
                        .map(|lbl| format!("{lbl} · 运营商不限量"))
                        .unwrap_or_else(|| "本月实际 · 运营商不限量".to_string()),
                    p.text_muted,
                    false,
                    true,
                    dl_frac,
                    p.accent,
                    down > 0.0,
                    up > 0.0,
                    format!("下行 {} ({dl_pct}%)", format_mb(down)),
                    Some(p.accent),
                    format!("上行 {} ({ul_pct}%)", format_mb(up)),
                    Some(p.ok),
                )
            }
            FlyoutTrafficMode::Campus => {
                let rem = t.campus_remaining_mb.max(0.0);
                let used = t.campus_used_mb.max(0.0);
                let total = t.campus_total_mb().max(0.001);
                let rem_ratio = (rem / total).clamp(0.0, 1.0) as f32;
                let depleted = rem <= 0.1;
                let col = if depleted || rem_ratio <= 0.05 {
                    p.danger
                } else if rem_ratio <= 0.20 {
                    p.warn
                } else {
                    p.ok
                };
                let sub = if depleted {
                    "额度已用尽".to_string()
                } else if used <= 0.01 {
                    "剩余 100%".to_string()
                } else {
                    format!("剩余 {:.1}%", (rem_ratio * 100.0).min(99.9))
                };
                let right_note = if let Some(lbl) = &cache_lbl {
                    lbl.clone()
                } else {
                    match (
                        !t.user_group_name.is_empty(),
                        !t.plan_description.is_empty(),
                    ) {
                        (true, true) => format!("{} · {}", t.user_group_name, t.plan_description),
                        (true, false) => t.user_group_name.clone(),
                        (false, true) => t.plan_description.clone(),
                        (false, false) => "仅校园网计费".to_string(),
                    }
                };
                (
                    if depleted {
                        "已用尽".to_string()
                    } else {
                        format_mb(rem)
                    },
                    sub,
                    col,
                    true,
                    false,
                    if depleted { 0.0 } else { rem_ratio },
                    col,
                    !depleted && rem_ratio > 0.0,
                    false,
                    format!("本月已用 {}", format_mb(used)),
                    None,
                    right_note,
                    None,
                )
            }
        }
    } else {
        let rx = local_traffic.today_rx_bytes;
        let tx = local_traffic.today_tx_bytes;
        let total = rx.saturating_add(tx);
        let dl_frac = if total > 0 {
            rx as f32 / total as f32
        } else {
            0.0
        };
        let sub = match ss.status {
            SelfServiceStatus::Refreshing => "正在同步自助服务…".to_string(),
            SelfServiceStatus::CaptchaCooldown => "门户需验证码 · 本地参考".to_string(),
            SelfServiceStatus::AuthFailed => "自助服务密码有误 · 本地参考".to_string(),
            _ => "本机今日（网卡参考）".to_string(),
        };
        (
            format_bytes(total),
            sub,
            p.text_muted,
            false,
            true,
            dl_frac,
            p.accent,
            rx > 0,
            tx > 0,
            format!("下载 {}", format_bytes(rx)),
            Some(p.accent),
            format!("上传 {}", format_bytes(tx)),
            Some(p.ok),
        )
    };

    // ── Section 2: 在线设备 ──────────────────────────────────────────
    let (
        devices_badge,
        devices_badge_fg,
        devices_badge_bg,
        devices_badge_bd,
        devices,
        overflow,
        empty_hint,
    ) = if let Some(data) = ss.data.as_ref().filter(|d| d.has_live_snapshot()) {
        let mut devs: Vec<(&OnlineDevice, bool)> = data
            .online_devices
            .iter()
            .map(|dev| {
                let is_local = (!campus_ip.is_empty() && dev.ip == campus_ip)
                    || (campus_ip.is_empty()
                        && mon_state == MonitorState::Online
                        && data.online_devices.len() == 1);
                (dev, is_local)
            })
            .collect();
        devs.sort_by_key(|(_, is_local)| !*is_local);

        let count = devs.len();
        let at_limit = data.max_online_devices.is_some_and(|m| count >= m as usize);
        let badge_txt = match data.max_online_devices {
            Some(max) => format!("{count} / {max} 台在线"),
            None => format!("{count} 台在线"),
        };
        let (fg, bg, bd) = if login_rejected && count > 0 {
            (p.danger, p.danger_soft, p.danger_border)
        } else if at_limit {
            (p.warn, p.warn_soft, p.warn_border)
        } else if count > 0 {
            (p.accent, p.accent_soft, p.accent_border)
        } else {
            (p.neutral, p.neutral_soft, p.neutral_border)
        };

        let overflow = count.saturating_sub(3);
        let list = devs
            .into_iter()
            .take(3)
            .map(|(dev, is_local)| {
                let secs = if let Some(u) = dev.use_time_secs {
                    u.saturating_add((now_unix - data.fetched_at_unix).max(0) as u64)
                } else if let Some(ts) = dev.login_unix {
                    (now_unix - ts).max(0) as u64
                } else {
                    0
                };
                let server_entry = if is_local {
                    None
                } else {
                    vps_labels.get(&dev.ip)
                };
                FlyoutDeviceView {
                    kind: FlyoutDeviceKind::from_portal(&dev.terminal_type, server_entry.is_some()),
                    ip: dev.ip.clone(),
                    vps_label: server_entry.cloned().unwrap_or_default(),
                    is_local,
                    is_conflict: !is_local && (at_limit || login_rejected),
                    duration: if secs > 0 {
                        format_duration_short(secs)
                    } else {
                        "在线".to_string()
                    },
                }
            })
            .collect();

        (
            badge_txt,
            fg,
            bg,
            bd,
            list,
            overflow,
            "当前账号暂无在线终端会话".to_string(),
        )
    } else {
        let is_auth_err = ss.status == SelfServiceStatus::AuthFailed;
        let hint = if is_auth_err && !ss.message.is_empty() {
            truncate_chars(&ss.message, 25)
        } else if !campus_ip.is_empty() {
            format!("本机 {campus_ip} · 等待自助服务同步")
        } else if !ss.message.is_empty() {
            truncate_chars(&ss.message, 24)
        } else {
            "连入校园网后自动同步在线终端".to_string()
        };
        let (badge_txt, fg, bg, bd) = if is_auth_err {
            ("登录未过".to_string(), p.warn, p.warn_soft, p.warn_border)
        } else {
            (
                "未同步".to_string(),
                p.neutral,
                p.neutral_soft,
                p.neutral_border,
            )
        };
        (badge_txt, fg, bg, bd, Vec::new(), 0, hint)
    };

    // ── Section 3: 连接稳定性（36 枚竖向细胶囊） ─────────────────────
    let points = filter_range(telemetry, now_unix, range);
    let stats = compute_stats(&points);
    let outages = outages_in_range(telemetry, now_unix, range);
    let track = build_health_track(telemetry, now_unix, range);
    let has_outages = !outages.events.is_empty();

    let (uptime_text, uptime_color) = if let Some(pct) = stats.uptime_pct {
        let text = if !has_outages && pct >= 99.95 {
            "100%".to_string()
        } else {
            format!("{:.1}%", if has_outages { pct.min(99.9) } else { pct })
        };
        let col = if pct >= 98.0 {
            p.text
        } else if pct >= 90.0 {
            p.warn
        } else {
            p.danger
        };
        (text, col)
    } else {
        ("—".to_string(), p.text_muted)
    };

    let outage_summary = if has_outages {
        format!("{} 次断联", outages.events.len())
    } else if stats.check_count > 0 {
        "全程稳定".to_string()
    } else {
        "等待采样".to_string()
    };

    const SLOTS: usize = 36;
    let window_secs = range.secs().max(60);
    let window_start = now_unix - window_secs;
    let slot_secs = window_secs as f64 / SLOTS as f64;
    let mut slots = Vec::with_capacity(SLOTS);
    for idx in 0..SLOTS {
        let s_start = window_start + (idx as f64 * slot_secs).round() as i64;
        let s_end = window_start + ((idx + 1) as f64 * slot_secs).round() as i64;
        let mut has_outage = false;
        let mut has_unrecovered = false;
        for ev in &outages.events {
            let ev_start = ev.start.ts;
            let ev_end = ev.end_ts.unwrap_or(now_unix).max(ev_start + 1);
            if ev_start < s_end && ev_end > s_start {
                has_outage = true;
                if !ev.recovered {
                    has_unrecovered = true;
                }
            }
        }
        if has_outage {
            slots.push(if has_unrecovered {
                SlotKind::Offline
            } else {
                SlotKind::Outage
            });
            continue;
        }
        let online_track = track.iter().any(|seg| {
            seg.state == TrackState::Online && seg.start_ts < s_end && seg.end_ts > s_start
        });
        let online_pt = points
            .iter()
            .any(|pt| pt.event == "check" && pt.online && pt.ts >= s_start && pt.ts < s_end);
        slots.push(if online_track || online_pt {
            SlotKind::Online
        } else {
            SlotKind::Idle
        });
    }

    FlyoutModel {
        status_title,
        status_dot,
        status_soft,
        has_account,
        chip_name,
        chip_carrier,
        header_fault_sub,
        monitoring_enabled,
        has_portal_traffic,
        traffic_hero,
        traffic_sub,
        traffic_sub_color,
        traffic_sub_bold,
        traffic_dual_bar,
        traffic_bar_ratio,
        traffic_bar_color,
        traffic_bar_has_left,
        traffic_bar_has_right,
        traffic_foot_left,
        traffic_foot_left_dot,
        traffic_foot_right,
        traffic_foot_right_dot,
        devices_badge,
        devices_badge_fg,
        devices_badge_bg,
        devices_badge_bd,
        devices,
        devices_overflow_extra: overflow,
        devices_empty_hint: empty_hint,
        uptime_text,
        uptime_color,
        outage_summary,
        slots,
        ruler_left: format_hm(window_start),
    }
}

unsafe extern "system" fn flyout_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut FlyoutState;
    if state_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let state = &mut *state_ptr;

    match msg {
        WM_WINDOWPOSCHANGED if IsWindowVisible(hwnd) == 0 => {
            // ShowWindow 和 SetWindowPos 隐藏窗口后都会走到这里。
            state.release_hidden_data();
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_PAINT | WM_MOUSEMOVE | WM_MOUSELEAVE_MSG | WM_LBUTTONUP | WM_KEYDOWN
            if IsWindowVisible(hwnd) == 0 =>
        {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_flyout(hwnd, state);
            0
        }
        WM_MOUSEMOVE => {
            if !state.tracking_mouse {
                let mut tme = TrackMouseEventStruct {
                    cb_size: std::mem::size_of::<TrackMouseEventStruct>() as u32,
                    dw_flags: TME_LEAVE_FLAG,
                    hwnd_track: hwnd,
                    dw_hover_time: 0,
                };
                TrackMouseEvent(&mut tme);
                state.tracking_mouse = true;
            }
            let x = (lparam as i32 & 0xFFFF) as i16 as i32;
            let y = ((lparam as i32 >> 16) & 0xFFFF) as i16 as i32;
            let next = hit_test(&state.hits, x, y);
            if next != state.hovered {
                state.hovered = next;
                InvalidateRect(hwnd, null(), 0);
            }
            let cursor = if next.is_some() { IDC_HAND } else { IDC_ARROW };
            windows_sys::Win32::UI::WindowsAndMessaging::SetCursor(LoadCursorW(null_mut(), cursor));
            0
        }
        WM_MOUSELEAVE_MSG => {
            state.tracking_mouse = false;
            if state.hovered.is_some() {
                state.hovered = None;
                InvalidateRect(hwnd, null(), 0);
            }
            0
        }
        WM_LBUTTONUP => {
            let x = (lparam as i32 & 0xFFFF) as i16 as i32;
            let y = ((lparam as i32 >> 16) & 0xFFFF) as i16 as i32;
            if let Some(target) = hit_test(&state.hits, x, y) {
                match target {
                    HitTarget::AccountChip => {
                        if state.accounts.is_empty() {
                            let cb = Arc::clone(&state.on_action);
                            hide_flyout_window(hwnd);
                            cb(TrayAction::OpenAccountSettings);
                        } else {
                            state.vpn_confirm_target = None;
                            state.local_kick_confirm_ip = None;
                            state.account_dropdown_open = !state.account_dropdown_open;
                            state.hovered = None;
                            sync_flyout_height(hwnd, state);
                            InvalidateRect(hwnd, null(), 0);
                        }
                    }
                    HitTarget::DismissOverlay => {
                        state.account_dropdown_open = false;
                        state.hovered = None;
                        sync_flyout_height(hwnd, state);
                        InvalidateRect(hwnd, null(), 0);
                    }
                    HitTarget::ManageAccounts => {
                        let cb = Arc::clone(&state.on_action);
                        hide_flyout_window(hwnd);
                        cb(TrayAction::OpenAccountSettings);
                    }
                    HitTarget::SelectAccount(idx) => {
                        if let Some(acc) = state.accounts.get(idx).cloned() {
                            if acc.is_active {
                                state.account_dropdown_open = false;
                                state.hovered = None;
                                sync_flyout_height(hwnd, state);
                                InvalidateRect(hwnd, null(), 0);
                            } else if !acc.has_cred {
                                let cb = Arc::clone(&state.on_action);
                                hide_flyout_window(hwnd);
                                cb(TrayAction::OpenAccountSettings);
                            } else if acc.carrier == "0" {
                                state.account_dropdown_open = false;
                                state.local_kick_confirm_ip = None;
                                state.vpn_confirm_target = Some(acc);
                                state.hovered = None;
                                sync_flyout_height(hwnd, state);
                                InvalidateRect(hwnd, null(), 0);
                            } else {
                                execute_flyout_account_switch(hwnd, state, acc);
                            }
                        }
                    }
                    HitTarget::CancelVpnSwitch => {
                        state.vpn_confirm_target = None;
                        state.hovered = None;
                        InvalidateRect(hwnd, null(), 0);
                    }
                    HitTarget::ConfirmVpnSwitch => {
                        if let Some(acc) = state.vpn_confirm_target.take() {
                            execute_flyout_account_switch(hwnd, state, acc);
                        }
                    }
                    HitTarget::KickDevice(idx) => {
                        if let Some(dev) = state.model.devices.get(idx).cloned() {
                            if dev.is_local {
                                state.account_dropdown_open = false;
                                state.vpn_confirm_target = None;
                                state.local_kick_confirm_ip = Some(dev.ip);
                                state.hovered = None;
                                sync_flyout_height(hwnd, state);
                                InvalidateRect(hwnd, null(), 0);
                            } else {
                                if !state.kicking_ips.iter().any(|(ip, _)| ip == &dev.ip) {
                                    state.kicking_ips.push((dev.ip.clone(), Instant::now()));
                                }
                                state.hovered = None;
                                InvalidateRect(hwnd, null(), 0);
                                let cb = Arc::clone(&state.on_action);
                                cb(TrayAction::KickDevice {
                                    ip: dev.ip,
                                    is_local: false,
                                });
                            }
                        }
                    }
                    HitTarget::CancelLocalKick => {
                        state.local_kick_confirm_ip = None;
                        state.hovered = None;
                        InvalidateRect(hwnd, null(), 0);
                    }
                    HitTarget::ConfirmLocalKick => {
                        if let Some(ip) = state.local_kick_confirm_ip.take() {
                            if !state.kicking_ips.iter().any(|(k, _)| k == &ip) {
                                state.kicking_ips.push((ip.clone(), Instant::now()));
                            }
                            state.hovered = None;
                            InvalidateRect(hwnd, null(), 0);
                            let cb = Arc::clone(&state.on_action);
                            cb(TrayAction::KickDevice { ip, is_local: true });
                        }
                    }
                    HitTarget::TrafficCarrier => {
                        state.traffic_mode = FlyoutTrafficMode::Carrier;
                        state.traffic_user_override = true;
                        refresh_visible_flyout(hwnd, state, false);
                    }
                    HitTarget::TrafficCampus => {
                        state.traffic_mode = FlyoutTrafficMode::Campus;
                        state.traffic_user_override = true;
                        refresh_visible_flyout(hwnd, state, false);
                    }
                    HitTarget::Range7h => {
                        state.range = TimeRange::H7;
                        refresh_visible_flyout(hwnd, state, false);
                    }
                    HitTarget::Range24h => {
                        state.range = TimeRange::H24;
                        refresh_visible_flyout(hwnd, state, false);
                    }
                    HitTarget::CheckNow => {
                        let cb = Arc::clone(&state.on_action);
                        cb(TrayAction::Check);
                    }
                    HitTarget::ToggleMonitor => {
                        let action = if state.model.monitoring_enabled {
                            TrayAction::Pause
                        } else {
                            TrayAction::Start
                        };
                        let cb = Arc::clone(&state.on_action);
                        cb(action);
                    }
                    HitTarget::OpenMain => {
                        let cb = Arc::clone(&state.on_action);
                        hide_flyout_window(hwnd);
                        cb(TrayAction::Show);
                    }
                    HitTarget::Exit => {
                        let cb = Arc::clone(&state.on_action);
                        hide_flyout_window(hwnd);
                        cb(TrayAction::Exit);
                    }
                }
            }
            0
        }
        WM_CLOSE | WM_RBUTTONUP => {
            hide_flyout_window(hwnd);
            0
        }
        WM_KEYDOWN => {
            let key = wparam as u16;
            if key == VK_ESCAPE {
                if state.local_kick_confirm_ip.is_some() {
                    state.local_kick_confirm_ip = None;
                    state.hovered = None;
                    InvalidateRect(hwnd, null(), 0);
                } else if state.vpn_confirm_target.is_some() {
                    state.vpn_confirm_target = None;
                    state.hovered = None;
                    InvalidateRect(hwnd, null(), 0);
                } else if state.account_dropdown_open {
                    state.account_dropdown_open = false;
                    state.hovered = None;
                    sync_flyout_height(hwnd, state);
                    InvalidateRect(hwnd, null(), 0);
                } else {
                    hide_flyout_window(hwnd);
                }
            } else if key == VK_RETURN {
                if let Some(ip) = state.local_kick_confirm_ip.take() {
                    if !state.kicking_ips.iter().any(|(k, _)| k == &ip) {
                        state.kicking_ips.push((ip.clone(), Instant::now()));
                    }
                    state.hovered = None;
                    InvalidateRect(hwnd, null(), 0);
                    let cb = Arc::clone(&state.on_action);
                    cb(TrayAction::KickDevice { ip, is_local: true });
                } else if let Some(acc) = state.vpn_confirm_target.take() {
                    execute_flyout_account_switch(hwnd, state, acc);
                }
            }
            0
        }
        WM_ACTIVATE => {
            if (wparam & 0xFFFF) as u32 == WA_INACTIVE
                && state
                    .last_shown
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(120))
            {
                state.last_deactivated = Some(Instant::now());
                hide_flyout_window(hwnd);
            }
            0
        }
        WM_KILLFOCUS => {
            if state
                .last_shown
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(120))
            {
                state.last_deactivated = Some(Instant::now());
                hide_flyout_window(hwnd);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn execute_flyout_account_switch(
    hwnd: HWND,
    state: &mut FlyoutState,
    acc: FlyoutAccountItem,
) {
    state.account_dropdown_open = false;
    state.vpn_confirm_target = None;
    state.local_kick_confirm_ip = None;
    state.hovered = None;
    state.traffic_user_override = false;
    state.traffic_mode = if acc.carrier == "0" {
        FlyoutTrafficMode::Campus
    } else {
        FlyoutTrafficMode::Carrier
    };
    for item in &mut state.accounts {
        item.is_active = item.id == acc.id;
    }
    if let Ok(mut g) = state.sources.active_account_label.lock() {
        *g = acc.display_name.clone();
    }
    if let Ok(mut g) = state.sources.active_carrier.lock() {
        *g = acc.carrier.clone();
    }
    state.last_account_label = acc.display_name;
    state.last_carrier = acc.carrier;
    let cb = Arc::clone(&state.on_action);
    refresh_visible_flyout(hwnd, state, false);
    cb(TrayAction::SwitchAccount(acc.id));
}

fn hit_test(hits: &[HitBox], x: i32, y: i32) -> Option<HitTarget> {
    hits.iter()
        .find(|h| x >= h.rect.left && x < h.rect.right && y >= h.rect.top && y < h.rect.bottom)
        .map(|h| h.target)
}

unsafe fn paint_flyout(hwnd: HWND, state: &mut FlyoutState) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    if hdc.is_null() {
        return;
    }

    let w = state.width_px.max(1);
    let h = state.height_px.max(1);

    let mem_dc = CreateCompatibleDC(hdc);
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = w;
    bmi.bmiHeader.biHeight = -h; // top-down BGRA
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;

    let mut bits: *mut c_void = null_mut();
    let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if !dib.is_null() && !bits.is_null() {
        let old_bmp = SelectObject(mem_dc, dib);
        let byte_len = (w * h * 4) as usize;
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, byte_len);
        draw_flyout_contents(mem_dc, Some(pixels), state, w, h);
        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(dib);
    } else {
        let mem_bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem_dc, mem_bmp);
        draw_flyout_contents(mem_dc, None, state, w, h);
        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(mem_bmp);
    }
    DeleteDC(mem_dc);
    EndPaint(hwnd, &ps);
}

unsafe fn draw_flyout_contents(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    mut pixels: Option<&mut [u8]>,
    state: &mut FlyoutState,
    w: i32,
    h: i32,
) {
    let d = state.dpi;
    let p = state.palette;
    state.hits.clear();

    // 背景
    let bg_brush = CreateSolidBrush(p.bg);
    let full_rect = RECT {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    FillRect(hdc, &full_rect, bg_brush);
    DeleteObject(bg_brush);
    SetBkMode(hdc, TRANSPARENT as i32);

    let f_title = make_font(14, FW_BOLD, d);
    let f_sec = make_font(12, FW_BOLD, d);
    let f_hero = make_font(19, FW_BOLD, d);
    let f_ip = make_font(11, FW_BOLD, d);
    let f_body = make_font(11, FW_NORMAL, d);
    let f_bold_sm = make_font(10, FW_BOLD, d);
    let f_sm = make_font(10, FW_NORMAL, d);
    let f_xs = make_font(9, FW_NORMAL, d);

    let pad_x = scale(14, d);
    let left = pad_x;
    let right = w - pad_x;
    let content_w = right - left;
    let mut y = scale(13, d);

    // ── 1. 顶部单行极简状态头（左状态标题 + 右一键切号胶囊，仅异常时展开故障副行） ──
    let top_row_h = scale(23, d);
    let dot_cy = y + top_row_h / 2;
    let dot_cx = left + scale(6, d);
    fill_circle(
        hdc,
        dot_cx,
        dot_cy,
        scale(7, d),
        p.bg,
        state.model.status_soft,
    );
    fill_circle(
        hdc,
        dot_cx,
        dot_cy,
        scale(4, d),
        state.model.status_dot,
        state.model.status_dot,
    );

    let title_x = left + scale(17, d);
    let title_w = measure_text_width(hdc, f_title, state.model.status_title);

    let chip_h = top_row_h;
    let chip_cy = dot_cy;
    let carrier_seg = if state.model.has_account && !state.model.chip_carrier.is_empty() {
        format!(" · {}", state.model.chip_carrier)
    } else {
        String::new()
    };
    let name_w = measure_text_width(hdc, f_ip, &state.model.chip_name);
    let carrier_w = if carrier_seg.is_empty() {
        0
    } else {
        measure_text_width(hdc, f_body, &carrier_seg)
    };
    let max_chip_w = (right - (title_x + title_w + scale(10, d))).max(scale(112, d));
    let raw_chip_w = scale(22, d) + name_w + carrier_w + scale(20, d);
    let chip_w = raw_chip_w.clamp(scale(64, d), max_chip_w);
    let chip_rect = RECT {
        left: right - chip_w,
        top: y,
        right,
        bottom: y + chip_h,
    };

    draw_text_line(
        hdc,
        f_title,
        state.model.status_title,
        RECT {
            left: title_x,
            top: y,
            right: chip_rect.left - scale(8, d),
            bottom: y + top_row_h,
        },
        p.text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );

    let chip_hovered = state.hovered == Some(HitTarget::AccountChip)
        && state.vpn_confirm_target.is_none()
        && state.local_kick_confirm_ip.is_none();
    let (chip_bg, chip_bd) = if state.account_dropdown_open {
        (p.accent_soft, p.accent)
    } else if chip_hovered {
        (p.btn_hover, p.accent)
    } else {
        (p.subtle, p.pill_border)
    };
    fill_round_rect(hdc, chip_rect, scale(10, d), chip_bg, chip_bd);

    let icon_fg = if state.account_dropdown_open {
        p.accent
    } else if state.model.has_account {
        p.text_sec
    } else {
        p.warn
    };
    draw_user_icon(hdc, chip_rect.left + scale(12, d), chip_cy, d, icon_fg);

    let text_left = chip_rect.left + scale(22, d);
    let text_right = chip_rect.right - scale(18, d);
    let avail_name_w = (text_right - text_left - carrier_w).max(scale(36, d));
    let drawn_name_w = name_w.min(avail_name_w);
    draw_text_line(
        hdc,
        f_ip,
        &state.model.chip_name,
        RECT {
            left: text_left,
            top: chip_rect.top,
            right: text_left + drawn_name_w,
            bottom: chip_rect.bottom,
        },
        if state.model.has_account {
            p.text
        } else {
            p.warn
        },
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    if !carrier_seg.is_empty() && text_left + drawn_name_w < text_right {
        draw_text_line(
            hdc,
            f_body,
            &carrier_seg,
            RECT {
                left: text_left + drawn_name_w,
                top: chip_rect.top,
                right: text_right,
                bottom: chip_rect.bottom,
            },
            p.text_muted,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
    }
    draw_chevron_icon(
        hdc,
        chip_rect.right - scale(10, d),
        chip_cy,
        state.account_dropdown_open,
        d,
        p.accent,
    );
    state.hits.push(HitBox {
        target: HitTarget::AccountChip,
        rect: chip_rect,
    });

    if state.model.header_fault_sub.is_empty() {
        y += scale(25, d);
    } else {
        let fault_y = y + scale(26, d);
        draw_text_line(
            hdc,
            f_sm,
            &state.model.header_fault_sub,
            RECT {
                left,
                top: fault_y,
                right,
                bottom: fault_y + scale(15, d),
            },
            p.text_muted,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        y += scale(43, d);
    }

    let below_header_y = y + scale(8, d);
    y = draw_divider(hdc, left, right, y, p.divider, d);

    // ── 2. 区块一：账号流量（84px） ───────────────────────────────────
    let sec_h = scale(22, d);
    draw_text_line(
        hdc,
        f_sec,
        "账号流量",
        RECT {
            left,
            top: y,
            right: left + scale(90, d),
            bottom: y + sec_h,
        },
        p.text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );

    if state.model.has_portal_traffic {
        draw_segmented_pair(
            hdc,
            f_sm,
            f_bold_sm,
            right,
            y + sec_h / 2,
            ("运营商", HitTarget::TrafficCarrier),
            ("校园网", HitTarget::TrafficCampus),
            state.traffic_mode == FlyoutTrafficMode::Carrier,
            state.hovered,
            &mut state.hits,
            &p,
            d,
        );
    }
    y += scale(24, d);

    // Hero 数字 + 右侧简短说明
    let hero_h = scale(24, d);
    draw_text_line(
        hdc,
        f_hero,
        &state.model.traffic_hero,
        RECT {
            left,
            top: y,
            right: left + content_w * 55 / 100,
            bottom: y + hero_h,
        },
        if state.model.traffic_hero == "已用尽" {
            p.danger
        } else {
            p.text
        },
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    draw_text_line(
        hdc,
        if state.model.traffic_sub_bold {
            f_bold_sm
        } else {
            f_sm
        },
        &state.model.traffic_sub,
        RECT {
            left: left + content_w * 42 / 100,
            top: y + scale(4, d),
            right,
            bottom: y + hero_h,
        },
        state.model.traffic_sub_color,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    y += scale(29, d);

    // 6px 细比例条
    let bar_h = scale(6, d);
    let bar_r = bar_h;
    fill_round_rect(
        hdc,
        RECT {
            left,
            top: y,
            right,
            bottom: y + bar_h,
        },
        bar_r,
        p.subtle,
        p.subtle,
    );
    if state.model.traffic_dual_bar {
        let has_l = state.model.traffic_bar_has_left;
        let has_r = state.model.traffic_bar_has_right;
        if has_l || has_r {
            let gap = if has_l && has_r { scale(2, d) } else { 0 };
            let usable = (content_w - gap).max(4);
            let lw = if has_l && has_r {
                ((usable as f32) * state.model.traffic_bar_ratio.clamp(0.08, 0.92)).round() as i32
            } else if has_l {
                usable
            } else {
                0
            };
            let rw = if has_r { (usable - lw).max(0) } else { 0 };
            if lw > 1 {
                fill_round_rect(
                    hdc,
                    RECT {
                        left,
                        top: y,
                        right: left + lw,
                        bottom: y + bar_h,
                    },
                    bar_r,
                    p.accent,
                    p.accent,
                );
            }
            if rw > 1 {
                fill_round_rect(
                    hdc,
                    RECT {
                        left: left + lw + gap,
                        top: y,
                        right,
                        bottom: y + bar_h,
                    },
                    bar_r,
                    p.ok,
                    p.ok,
                );
            }
        }
    } else if state.model.traffic_bar_has_left {
        let fw = ((content_w as f32) * state.model.traffic_bar_ratio.clamp(0.0, 1.0))
            .round()
            .max(scale(8, d) as f32) as i32;
        fill_round_rect(
            hdc,
            RECT {
                left,
                top: y,
                right: (left + fw).min(right),
                bottom: y + bar_h,
            },
            bar_r,
            state.model.traffic_bar_color,
            state.model.traffic_bar_color,
        );
    }
    y += bar_h + scale(8, d);

    // 底部 1 行指标对照
    let foot_h = scale(16, d);
    let mut lx = left;
    if let Some(dot_c) = state.model.traffic_foot_left_dot {
        fill_circle(
            hdc,
            lx + scale(3, d),
            y + foot_h / 2,
            scale(3, d),
            dot_c,
            dot_c,
        );
        lx += scale(10, d);
    }
    draw_text_line(
        hdc,
        f_sm,
        &state.model.traffic_foot_left,
        RECT {
            left: lx,
            top: y,
            right: left + content_w * 54 / 100,
            bottom: y + foot_h,
        },
        p.text_sec,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );

    if !state.model.traffic_foot_right.is_empty() {
        let right_txt_w = measure_text_width(hdc, f_sm, &state.model.traffic_foot_right);
        let max_rw = content_w * 48 / 100;
        let clamped_rw = right_txt_w.min(max_rw);
        if let Some(dot_c) = state.model.traffic_foot_right_dot {
            let dot_x = right - clamped_rw - scale(7, d);
            fill_circle(hdc, dot_x, y + foot_h / 2, scale(3, d), dot_c, dot_c);
        }
        draw_text_line(
            hdc,
            f_sm,
            &state.model.traffic_foot_right,
            RECT {
                left: right - max_rw,
                top: y,
                right,
                bottom: y + foot_h,
            },
            if state.model.traffic_foot_right_dot.is_some() {
                p.text_sec
            } else {
                p.text_muted
            },
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
    }
    y += scale(17, d);

    y = draw_divider(hdc, left, right, y, p.divider, d);

    // ── 3. 区块二：在线设备 ──────────────────────────────────────────
    draw_text_line(
        hdc,
        f_sec,
        "在线设备",
        RECT {
            left,
            top: y,
            right: left + scale(100, d),
            bottom: y + sec_h,
        },
        p.text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    let badge_w = measure_text_width(hdc, f_bold_sm, &state.model.devices_badge) + scale(14, d);
    draw_pill_badge(
        hdc,
        f_bold_sm,
        &state.model.devices_badge,
        right - badge_w,
        y + sec_h / 2,
        scale(18, d),
        scale(14, d),
        state.model.devices_badge_fg,
        state.model.devices_badge_bg,
        state.model.devices_badge_bd,
        d,
    );
    y += sec_h + scale(6, d);

    if state.model.devices.is_empty() {
        let row_h = scale(26, d);
        let r = RECT {
            left,
            top: y,
            right,
            bottom: y + row_h,
        };
        fill_round_rect(hdc, r, scale(6, d), p.subtle, p.divider);
        draw_text_line(
            hdc,
            f_sm,
            &state.model.devices_empty_hint,
            RECT {
                left: left + scale(10, d),
                top: y,
                right: right - scale(10, d),
                bottom: y + row_h,
            },
            p.text_muted,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        y += row_h;
    } else {
        let row_h = scale(26, d);
        let row_gap = scale(5, d);
        let overlay_active = state.account_dropdown_open
            || state.vpn_confirm_target.is_some()
            || state.local_kick_confirm_ip.is_some();
        for (idx, dev) in state.model.devices.iter().enumerate() {
            if idx > 0 {
                y += row_gap;
            }
            let r = RECT {
                left,
                top: y,
                right,
                bottom: y + row_h,
            };
            fill_round_rect(hdc, r, scale(6, d), p.subtle, p.divider);

            let cy = y + row_h / 2;
            let dot_c = if dev.is_local {
                p.ok
            } else if dev.is_conflict {
                p.warn
            } else {
                p.accent
            };
            fill_circle(hdc, left + scale(11, d), cy, scale(3, d), dot_c, dot_c);

            // 固定 22px 终端矢量图标徽章（PC / 手机 / 平板 / 路由 / 服务器）
            let term_x = left + scale(20, d);
            let term_w = scale(22, d);
            let term_r = RECT {
                left: term_x,
                top: cy - scale(8, d),
                right: term_x + term_w,
                bottom: cy + scale(8, d),
            };
            fill_round_rect(hdc, term_r, scale(4, d), p.pill_bg, p.pill_border);
            draw_device_type_icon(
                hdc,
                (term_r.left + term_r.right) / 2,
                cy,
                dev.kind,
                d,
                p.text_sec,
            );

            // IP 列 + 紧贴 IP 右侧的「本机」绿标（非本机行留白，不再正中悬空徽章）
            let ip_x = term_x + term_w + scale(7, d);
            let ip_actual_w = measure_text_width(hdc, f_ip, &dev.ip).min(scale(96, d));
            draw_text_line(
                hdc,
                f_ip,
                &dev.ip,
                RECT {
                    left: ip_x,
                    top: y,
                    right: ip_x + ip_actual_w + scale(2, d),
                    bottom: y + row_h,
                },
                p.text,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );

            let mut left_end_x = ip_x + ip_actual_w;
            if dev.is_local {
                let id_x = left_end_x + scale(6, d);
                let id_w = scale(32, d);
                let id_r = RECT {
                    left: id_x,
                    top: cy - scale(8, d),
                    right: id_x + id_w,
                    bottom: cy + scale(8, d),
                };
                fill_round_rect(hdc, id_r, scale(4, d), p.ok_soft, p.ok_border);
                draw_text_line(
                    hdc,
                    f_bold_sm,
                    "本机",
                    id_r,
                    p.ok,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
                left_end_x = id_r.right;
            } else if !dev.vps_label.is_empty() {
                let short_lbl = truncate_chars(&dev.vps_label, 8);
                let id_x = left_end_x + scale(6, d);
                let id_w = (measure_text_width(hdc, f_bold_sm, &short_lbl) + scale(10, d))
                    .clamp(scale(28, d), scale(72, d));
                let max_right = right - scale(6, d) - scale(36, d) - scale(6, d);
                if id_x + id_w <= max_right {
                    let id_r = RECT {
                        left: id_x,
                        top: cy - scale(8, d),
                        right: id_x + id_w,
                        bottom: cy + scale(8, d),
                    };
                    fill_round_rect(hdc, id_r, scale(4, d), p.accent_soft, p.accent_border);
                    draw_text_line(
                        hdc,
                        f_bold_sm,
                        &short_lbl,
                        id_r,
                        p.accent,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );
                    left_end_x = id_r.right;
                }
            }

            // 最右端统一灰底「注销」按钮（仅鼠标悬停时泛红）
            let is_kicking = state.kicking_ips.iter().any(|(ip, _)| ip == &dev.ip);
            let kick_w = scale(36, d);
            let kick_h = scale(18, d);
            let kick_r = RECT {
                left: right - scale(6, d) - kick_w,
                top: cy - kick_h / 2,
                right: right - scale(6, d),
                bottom: cy + kick_h / 2,
            };
            let kick_hov =
                !is_kicking && !overlay_active && state.hovered == Some(HitTarget::KickDevice(idx));
            let (kick_lbl, kick_fg, kick_bg, kick_bd) = if is_kicking {
                ("注销…", p.text_muted, p.pill_bg, p.pill_border)
            } else if kick_hov {
                ("注销", p.danger, p.danger_soft, p.danger_border)
            } else {
                ("注销", p.text_sec, p.pill_bg, p.pill_border)
            };
            fill_round_rect(hdc, kick_r, scale(4, d), kick_bg, kick_bd);
            draw_text_line(
                hdc,
                f_bold_sm,
                kick_lbl,
                kick_r,
                kick_fg,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            if !is_kicking {
                state.hits.push(HitBox {
                    target: HitTarget::KickDevice(idx),
                    rect: kick_r,
                });
            }

            // 紧贴「注销」按钮左缘对齐在线时长
            let dur_left = left_end_x + scale(6, d);
            let dur_right = kick_r.left - scale(7, d);
            if dur_right > dur_left + scale(18, d) {
                draw_text_line(
                    hdc,
                    f_sm,
                    &dev.duration,
                    RECT {
                        left: dur_left,
                        top: y,
                        right: dur_right,
                        bottom: y + row_h,
                    },
                    p.text_muted,
                    DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                );
            }

            y += row_h;
        }
        if state.model.devices_overflow_extra > 0 {
            y += scale(3, d);
            draw_text_line(
                hdc,
                f_xs,
                &format!(
                    "另有 {} 台在线终端，点击下方打开主界面查看",
                    state.model.devices_overflow_extra
                ),
                RECT {
                    left: left + scale(2, d),
                    top: y,
                    right,
                    bottom: y + scale(13, d),
                },
                p.text_muted,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            y += scale(13, d);
        }
    }

    y = draw_divider(hdc, left, right, y, p.divider, d);

    // ── 4. 区块三：连接稳定性（微缩 36 枚竖向细胶囊） ────────────────
    let stab_title_w = measure_or_draw_text(
        hdc,
        f_sec,
        "连接稳定性",
        RECT {
            left,
            top: y,
            right: left + scale(80, d),
            bottom: y + sec_h,
        },
        p.text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    draw_text_line(
        hdc,
        f_title,
        &state.model.uptime_text,
        RECT {
            left: left + stab_title_w + scale(6, d),
            top: y,
            right: left + stab_title_w + scale(62, d),
            bottom: y + sec_h,
        },
        state.model.uptime_color,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );

    let seg_left = draw_segmented_pair(
        hdc,
        f_sm,
        f_bold_sm,
        right,
        y + sec_h / 2,
        ("7h", HitTarget::Range7h),
        ("24h", HitTarget::Range24h),
        state.range == TimeRange::H7,
        state.hovered,
        &mut state.hits,
        &p,
        d,
    );
    draw_text_line(
        hdc,
        f_sm,
        &state.model.outage_summary,
        RECT {
            left: left + stab_title_w + scale(54, d),
            top: y,
            right: seg_left - scale(6, d),
            bottom: y + sec_h,
        },
        p.text_muted,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    y += sec_h + scale(6, d);

    // 36 枚竖向细胶囊（14px 高）
    let pill_area_h = scale(14, d);
    let slot_n = state.model.slots.len().max(1) as i32;
    let gap = scale(2, d).max(2);
    let total_gap = gap * (slot_n - 1);
    let slot_w = ((content_w - total_gap) / slot_n).max(3);
    let used_w = slot_w * slot_n + total_gap;
    let start_x = left + (content_w - used_w) / 2;
    let pill_r = scale(3, d).min(slot_w);

    for (idx, kind) in state.model.slots.iter().enumerate() {
        let x0 = start_x + idx as i32 * (slot_w + gap);
        let (top_y, color) = match kind {
            SlotKind::Online => (y + scale(1, d), p.ok),
            SlotKind::Outage => (y, p.warn),
            SlotKind::Offline => (y, p.danger),
            SlotKind::Idle => (y + pill_area_h - scale(5, d), p.idle_pill),
        };
        fill_round_rect(
            hdc,
            RECT {
                left: x0,
                top: top_y,
                right: x0 + slot_w,
                bottom: y + pill_area_h,
            },
            pill_r,
            color,
            color,
        );
    }
    y += pill_area_h + scale(3, d);

    // 首尾极简时刻标尺
    let ruler_h = scale(11, d);
    draw_text_line(
        hdc,
        f_xs,
        &state.model.ruler_left,
        RECT {
            left,
            top: y,
            right: left + scale(60, d),
            bottom: y + ruler_h,
        },
        p.text_muted,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    draw_text_line(
        hdc,
        f_xs,
        "现在",
        RECT {
            left: right - scale(50, d),
            top: y,
            right,
            bottom: y + ruler_h,
        },
        p.text_sec,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    y += ruler_h + scale(10, d);

    // ── 5. 底部静谧幽灵文字栏（无框纯文字，悬停浮现柔和圆角矩形轮廓） ──
    let sep_pen = CreatePen(PS_SOLID, 1, p.divider);
    let old_pen = SelectObject(hdc, sep_pen);
    MoveToEx(hdc, 0, y, null_mut());
    LineTo(hdc, w, y);
    SelectObject(hdc, old_pen);
    DeleteObject(sep_pen);

    let foot_h = h - y;
    let foot_cy = y + foot_h / 2;
    let pill_h = scale(24, d);
    let pad_h = scale(8, d);
    let btn_gap = scale(4, d);

    // 左侧：立即检测 · 暂停守护
    let check_lbl = "立即检测";
    let check_w = measure_text_width(hdc, f_body, check_lbl) + pad_h * 2;
    let r_check = RECT {
        left: left - pad_h / 2,
        top: foot_cy - pill_h / 2,
        right: left - pad_h / 2 + check_w,
        bottom: foot_cy + pill_h / 2,
    };
    draw_ghost_footer_btn(
        hdc,
        f_body,
        r_check,
        check_lbl,
        false,
        state.hovered == Some(HitTarget::CheckNow),
        &p,
        d,
    );
    state.hits.push(HitBox {
        target: HitTarget::CheckNow,
        rect: r_check,
    });

    let toggle_lbl = if state.model.monitoring_enabled {
        "暂停守护"
    } else {
        "开始守护"
    };
    let toggle_w = measure_text_width(hdc, f_body, toggle_lbl) + pad_h * 2;
    let r_toggle = RECT {
        left: r_check.right + btn_gap,
        top: foot_cy - pill_h / 2,
        right: r_check.right + btn_gap + toggle_w,
        bottom: foot_cy + pill_h / 2,
    };
    draw_ghost_footer_btn(
        hdc,
        f_body,
        r_toggle,
        toggle_lbl,
        false,
        state.hovered == Some(HitTarget::ToggleMonitor),
        &p,
        d,
    );
    state.hits.push(HitBox {
        target: HitTarget::ToggleMonitor,
        rect: r_toggle,
    });

    // 右侧：打开主窗口 · 退出
    let exit_lbl = "退出";
    let exit_w = measure_text_width(hdc, f_body, exit_lbl) + pad_h * 2;
    let r_exit = RECT {
        left: right + pad_h / 2 - exit_w,
        top: foot_cy - pill_h / 2,
        right: right + pad_h / 2,
        bottom: foot_cy + pill_h / 2,
    };
    draw_ghost_footer_btn(
        hdc,
        f_body,
        r_exit,
        exit_lbl,
        true,
        state.hovered == Some(HitTarget::Exit),
        &p,
        d,
    );
    state.hits.push(HitBox {
        target: HitTarget::Exit,
        rect: r_exit,
    });

    let open_lbl = "打开主窗口";
    let open_w = measure_text_width(hdc, f_body, open_lbl) + pad_h * 2;
    let r_open = RECT {
        left: r_exit.left - btn_gap - open_w,
        top: foot_cy - pill_h / 2,
        right: r_exit.left - btn_gap,
        bottom: foot_cy + pill_h / 2,
    };
    draw_ghost_footer_btn(
        hdc,
        f_body,
        r_open,
        open_lbl,
        false,
        state.hovered == Some(HitTarget::OpenMain),
        &p,
        d,
    );
    state.hits.push(HitBox {
        target: HitTarget::OpenMain,
        rect: r_open,
    });

    // ── 6. 顶层交互叠层：一键切号下拉面板 / 校园网 VPN 防封确认 / 本机注销二次确认 ───
    if state.account_dropdown_open
        && state.vpn_confirm_target.is_none()
        && state.local_kick_confirm_ip.is_none()
    {
        draw_account_dropdown_overlay(
            hdc,
            pixels.as_deref_mut(),
            state,
            w,
            h,
            chip_rect,
            below_header_y,
            f_ip,
            f_bold_sm,
            f_sm,
        );
    }
    if state.vpn_confirm_target.is_some() {
        draw_campus_vpn_modal_overlay(
            hdc,
            pixels.as_deref_mut(),
            state,
            w,
            h,
            f_sec,
            f_body,
            f_bold_sm,
        );
    }
    if state.local_kick_confirm_ip.is_some() {
        draw_local_kick_modal_overlay(hdc, pixels, state, w, h, f_sec, f_body, f_bold_sm);
    }

    DeleteObject(f_title);
    DeleteObject(f_sec);
    DeleteObject(f_hero);
    DeleteObject(f_ip);
    DeleteObject(f_body);
    DeleteObject(f_bold_sm);
    DeleteObject(f_sm);
    DeleteObject(f_xs);
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_account_dropdown_overlay(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    mut pixels: Option<&mut [u8]>,
    state: &mut FlyoutState,
    w: i32,
    h: i32,
    chip_rect: RECT,
    scrim_top: i32,
    f_name: windows_sys::Win32::Graphics::Gdi::HFONT,
    f_bold_sm: windows_sys::Win32::Graphics::Gdi::HFONT,
    f_sm: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    let d = state.dpi;
    let p = state.palette;
    let left = scale(14, d);
    let right = w - scale(14, d);

    // 轻微压暗下方数据区域，让下拉卡片具备原生浮层景深
    dim_bgra_rect(
        pixels.as_deref_mut(),
        w,
        h,
        RECT {
            left: 0,
            top: scrim_top,
            right: w,
            bottom: h,
        },
        if p.dark { 150 } else { 214 },
    );

    let pad = scale(7, d);
    let hdr_h = scale(22, d);
    let row_h = scale(38, d);
    let row_gap = scale(3, d);
    let manage_h = scale(28, d);
    let sep_space = scale(6, d);
    let n = state.accounts.len() as i32;
    let list_h = if n > 0 {
        n * row_h + (n - 1) * row_gap
    } else {
        0
    };
    let card_top = chip_rect.bottom + scale(4, d);
    let card_h = pad + hdr_h + sep_space + list_h + sep_space + manage_h + pad;
    let card_rect = RECT {
        left,
        top: card_top,
        right,
        bottom: (card_top + card_h).min(h - scale(6, d)),
    };

    // 柔和双层投影
    draw_soft_shadow(pixels, w, h, card_rect, d, p.dark);

    let card_bg = if p.dark {
        rgb(0x20, 0x25, 0x30)
    } else {
        rgb(0xFF, 0xFF, 0xFF)
    };
    fill_round_rect(hdc, card_rect, scale(12, d), card_bg, p.accent_border);

    // 覆盖命中表：仅响应胶囊收起、账号项、管理入口与外部空白点击收起
    state.hits.clear();
    state.hits.push(HitBox {
        target: HitTarget::AccountChip,
        rect: chip_rect,
    });

    let inner_l = card_rect.left + pad;
    let inner_r = card_rect.right - pad;
    let mut cy_top = card_rect.top + pad;

    draw_text_line(
        hdc,
        f_bold_sm,
        "切换校园网账号",
        RECT {
            left: inner_l + scale(4, d),
            top: cy_top,
            right: inner_r - scale(64, d),
            bottom: cy_top + hdr_h,
        },
        p.text_sec,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    draw_text_line(
        hdc,
        f_sm,
        &format!("共 {} 个", state.accounts.len()),
        RECT {
            left: inner_r - scale(64, d),
            top: cy_top,
            right: inner_r - scale(4, d),
            bottom: cy_top + hdr_h,
        },
        p.text_muted,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    cy_top += hdr_h;

    draw_thin_line(
        hdc,
        inner_l + scale(2, d),
        inner_r - scale(2, d),
        cy_top + sep_space / 2,
        p.divider,
    );
    cy_top += sep_space;

    for (idx, acc) in state.accounts.iter().enumerate() {
        if idx > 0 {
            cy_top += row_gap;
        }
        let r_row = RECT {
            left: inner_l,
            top: cy_top,
            right: inner_r,
            bottom: cy_top + row_h,
        };
        let is_hov = state.hovered == Some(HitTarget::SelectAccount(idx));
        if acc.is_active {
            fill_round_rect(hdc, r_row, scale(8, d), p.accent_soft, p.accent_border);
        } else if is_hov {
            fill_round_rect(hdc, r_row, scale(8, d), p.btn_hover, p.pill_border);
        }

        let row_cy = (r_row.top + r_row.bottom) / 2;
        let ic_cx = r_row.left + scale(14, d);
        if acc.is_active {
            draw_check_icon(hdc, ic_cx, row_cy, d, p.ok);
        } else {
            draw_user_icon(
                hdc,
                ic_cx,
                row_cy,
                d,
                if is_hov { p.accent } else { p.text_muted },
            );
        }

        let badge_spec = if acc.is_active {
            Some(("当前", p.ok, p.ok_soft, p.ok_border))
        } else if !acc.has_cred {
            Some(("缺密码", p.warn, p.warn_soft, p.warn_border))
        } else if is_hov {
            Some(("切换", p.accent, p.accent_soft, p.accent_border))
        } else {
            None
        };
        let badge_reserve = if let Some((lbl, fg, bg, bd)) = badge_spec {
            let bw = measure_text_width(hdc, f_bold_sm, lbl) + scale(12, d);
            draw_pill_badge(
                hdc,
                f_bold_sm,
                lbl,
                r_row.right - scale(7, d) - bw,
                row_cy,
                scale(18, d),
                scale(12, d),
                fg,
                bg,
                bd,
                d,
            );
            bw + scale(12, d)
        } else {
            scale(8, d)
        };

        let tx_l = r_row.left + scale(27, d);
        let tx_r = r_row.right - badge_reserve;
        draw_text_line(
            hdc,
            f_name,
            &acc.display_name,
            RECT {
                left: tx_l,
                top: r_row.top + scale(3, d),
                right: tx_r,
                bottom: r_row.top + scale(20, d),
            },
            p.text,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        let sub_txt = if acc.has_remark {
            format!("{} · {}", acc.masked_student_id, acc.carrier_label)
        } else if acc.display_name == acc.carrier_label {
            acc.masked_student_id.clone()
        } else {
            acc.carrier_label.to_string()
        };
        draw_text_line(
            hdc,
            f_sm,
            &sub_txt,
            RECT {
                left: tx_l,
                top: r_row.top + scale(19, d),
                right: tx_r,
                bottom: r_row.bottom - scale(3, d),
            },
            p.text_muted,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        state.hits.push(HitBox {
            target: HitTarget::SelectAccount(idx),
            rect: r_row,
        });
        cy_top += row_h;
    }

    draw_thin_line(
        hdc,
        inner_l + scale(2, d),
        inner_r - scale(2, d),
        cy_top + sep_space / 2,
        p.divider,
    );
    cy_top += sep_space;

    let r_manage = RECT {
        left: inner_l,
        top: cy_top,
        right: inner_r,
        bottom: cy_top + manage_h,
    };
    let manage_hov = state.hovered == Some(HitTarget::ManageAccounts);
    if manage_hov {
        fill_round_rect(hdc, r_manage, scale(8, d), p.btn_hover, p.btn_hover);
    }
    let m_cy = (r_manage.top + r_manage.bottom) / 2;
    let m_fg = if manage_hov { p.accent } else { p.text_sec };
    draw_plus_icon(hdc, r_manage.left + scale(14, d), m_cy, d, m_fg);
    draw_text_line(
        hdc,
        f_bold_sm,
        "管理 / 添加账号…",
        RECT {
            left: r_manage.left + scale(27, d),
            top: r_manage.top,
            right: r_manage.right - scale(8, d),
            bottom: r_manage.bottom,
        },
        m_fg,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    state.hits.push(HitBox {
        target: HitTarget::ManageAccounts,
        rect: r_manage,
    });

    state.hits.push(HitBox {
        target: HitTarget::DismissOverlay,
        rect: RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        },
    });
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_campus_vpn_modal_overlay(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    mut pixels: Option<&mut [u8]>,
    state: &mut FlyoutState,
    w: i32,
    h: i32,
    f_title: windows_sys::Win32::Graphics::Gdi::HFONT,
    f_body: windows_sys::Win32::Graphics::Gdi::HFONT,
    f_bold_sm: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    let Some(target) = state.vpn_confirm_target.clone() else {
        return;
    };
    let d = state.dpi;
    let p = state.palette;

    // 全幅压暗背景遮罩
    dim_bgra_rect(
        pixels.as_deref_mut(),
        w,
        h,
        RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        },
        if p.dark { 72 } else { 142 },
    );

    let card_l = scale(14, d);
    let card_r = w - scale(14, d);
    let pad_x = scale(14, d);
    let pad_y = scale(13, d);
    let body_w = (card_r - card_l) - pad_x * 2;
    let target_desc = if target.display_name.trim() == "校园网" {
        "「校园网」出口".to_string()
    } else {
        format!("「{}」（校园网出口）", target.display_name)
    };
    let body_text = format!(
        "即将切换至{target_desc}。切换前请务必先关闭本机 VPN、代理软件（如 Clash / Mihomo / v2rayN）或游戏加速器，避免触发校园网安全监测导致账号被封禁！"
    );
    let body_h = measure_wrapped_height(hdc, f_body, &body_text, body_w).max(scale(52, d));
    let hdr_h = scale(26, d);
    let btn_h = scale(28, d);
    let card_h = pad_y + hdr_h + scale(8, d) + body_h + scale(12, d) + btn_h + pad_y;
    let card_top = ((h - card_h) / 2).max(scale(12, d));
    let card_rect = RECT {
        left: card_l,
        top: card_top,
        right: card_r,
        bottom: (card_top + card_h).min(h - scale(12, d)),
    };

    draw_soft_shadow(pixels, w, h, card_rect, d, p.dark);

    let card_bg = if p.dark {
        rgb(0x21, 0x26, 0x31)
    } else {
        rgb(0xFF, 0xFF, 0xFF)
    };
    fill_round_rect(hdc, card_rect, scale(14, d), card_bg, p.warn_border);

    let inner_l = card_rect.left + pad_x;
    let inner_r = card_rect.right - pad_x;
    let mut cy = card_rect.top + pad_y;

    let badge_s = scale(26, d);
    let badge_r = RECT {
        left: inner_l,
        top: cy,
        right: inner_l + badge_s,
        bottom: cy + badge_s,
    };
    fill_round_rect(hdc, badge_r, scale(8, d), p.warn_soft, p.warn_border);
    draw_shield_alert_icon(hdc, inner_l + badge_s / 2, cy + badge_s / 2, d, p.warn);
    draw_text_line(
        hdc,
        f_title,
        "切换至校园网出口安全提醒",
        RECT {
            left: badge_r.right + scale(9, d),
            top: cy,
            right: inner_r,
            bottom: cy + badge_s,
        },
        p.text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    cy += hdr_h + scale(8, d);

    draw_text_line(
        hdc,
        f_body,
        &body_text,
        RECT {
            left: inner_l,
            top: cy,
            right: inner_r,
            bottom: cy + body_h + scale(4, d),
        },
        p.text_sec,
        DT_LEFT | DT_WORDBREAK_FLAG | DT_NOPREFIX,
    );

    let btn_y = card_rect.bottom - pad_y - btn_h;
    let confirm_lbl = "已关闭 VPN，继续切换";
    let confirm_w = measure_text_width(hdc, f_bold_sm, confirm_lbl) + scale(22, d);
    let r_confirm = RECT {
        left: inner_r - confirm_w,
        top: btn_y,
        right: inner_r,
        bottom: btn_y + btn_h,
    };
    let confirm_hov = state.hovered == Some(HitTarget::ConfirmVpnSwitch);
    let confirm_bg = if confirm_hov {
        p.accent_hover
    } else {
        p.accent
    };
    fill_round_rect(hdc, r_confirm, scale(8, d), confirm_bg, confirm_bg);
    draw_text_line(
        hdc,
        f_bold_sm,
        confirm_lbl,
        r_confirm,
        rgb(0xFF, 0xFF, 0xFF),
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );

    let cancel_lbl = "取消";
    let cancel_w = measure_text_width(hdc, f_body, cancel_lbl) + scale(22, d);
    let r_cancel = RECT {
        left: r_confirm.left - scale(8, d) - cancel_w,
        top: btn_y,
        right: r_confirm.left - scale(8, d),
        bottom: btn_y + btn_h,
    };
    let cancel_hov = state.hovered == Some(HitTarget::CancelVpnSwitch);
    fill_round_rect(
        hdc,
        r_cancel,
        scale(8, d),
        if cancel_hov { p.btn_hover } else { p.btn_bg },
        p.btn_border,
    );
    draw_text_line(
        hdc,
        f_body,
        cancel_lbl,
        r_cancel,
        if cancel_hov { p.text } else { p.text_sec },
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );

    state.hits.clear();
    state.hits.push(HitBox {
        target: HitTarget::ConfirmVpnSwitch,
        rect: r_confirm,
    });
    state.hits.push(HitBox {
        target: HitTarget::CancelVpnSwitch,
        rect: r_cancel,
    });
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_local_kick_modal_overlay(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    mut pixels: Option<&mut [u8]>,
    state: &mut FlyoutState,
    w: i32,
    h: i32,
    f_title: windows_sys::Win32::Graphics::Gdi::HFONT,
    f_body: windows_sys::Win32::Graphics::Gdi::HFONT,
    f_bold_sm: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    let Some(ip) = state.local_kick_confirm_ip.clone() else {
        return;
    };
    let d = state.dpi;
    let p = state.palette;

    dim_bgra_rect(
        pixels.as_deref_mut(),
        w,
        h,
        RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        },
        if p.dark { 72 } else { 142 },
    );

    let card_l = scale(14, d);
    let card_r = w - scale(14, d);
    let pad_x = scale(14, d);
    let pad_y = scale(13, d);
    let body_w = (card_r - card_l) - pad_x * 2;
    let body_text = format!(
        "即将下线本机校园网会话（{ip}）。为避免几秒后又被自动重连回来，注销将同时暂停自动重连守护；需要恢复联网时点击「恢复守护」或「立即检测」即可。"
    );
    let body_h = measure_wrapped_height(hdc, f_body, &body_text, body_w).max(scale(50, d));
    let hdr_h = scale(26, d);
    let btn_h = scale(28, d);
    let card_h = pad_y + hdr_h + scale(8, d) + body_h + scale(12, d) + btn_h + pad_y;
    let card_top = ((h - card_h) / 2).max(scale(12, d));
    let card_rect = RECT {
        left: card_l,
        top: card_top,
        right: card_r,
        bottom: (card_top + card_h).min(h - scale(12, d)),
    };

    draw_soft_shadow(pixels, w, h, card_rect, d, p.dark);

    let card_bg = if p.dark {
        rgb(0x21, 0x26, 0x31)
    } else {
        rgb(0xFF, 0xFF, 0xFF)
    };
    fill_round_rect(hdc, card_rect, scale(14, d), card_bg, p.danger_border);

    let inner_l = card_rect.left + pad_x;
    let inner_r = card_rect.right - pad_x;
    let mut cy = card_rect.top + pad_y;

    let badge_s = scale(26, d);
    let badge_r = RECT {
        left: inner_l,
        top: cy,
        right: inner_l + badge_s,
        bottom: cy + badge_s,
    };
    fill_round_rect(hdc, badge_r, scale(8, d), p.danger_soft, p.danger_border);
    draw_shield_alert_icon(hdc, inner_l + badge_s / 2, cy + badge_s / 2, d, p.danger);
    draw_text_line(
        hdc,
        f_title,
        "确认注销本机校园网连接？",
        RECT {
            left: badge_r.right + scale(9, d),
            top: cy,
            right: inner_r,
            bottom: cy + badge_s,
        },
        p.text,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
    cy += hdr_h + scale(8, d);

    draw_text_line(
        hdc,
        f_body,
        &body_text,
        RECT {
            left: inner_l,
            top: cy,
            right: inner_r,
            bottom: cy + body_h + scale(4, d),
        },
        p.text_sec,
        DT_LEFT | DT_WORDBREAK_FLAG | DT_NOPREFIX,
    );

    let btn_y = card_rect.bottom - pad_y - btn_h;
    let confirm_lbl = "暂停守护并注销";
    let confirm_w = measure_text_width(hdc, f_bold_sm, confirm_lbl) + scale(22, d);
    let r_confirm = RECT {
        left: inner_r - confirm_w,
        top: btn_y,
        right: inner_r,
        bottom: btn_y + btn_h,
    };
    let confirm_hov = state.hovered == Some(HitTarget::ConfirmLocalKick);
    let confirm_bg = if confirm_hov {
        rgb(0xDC, 0x26, 0x26)
    } else {
        p.danger
    };
    fill_round_rect(hdc, r_confirm, scale(8, d), confirm_bg, confirm_bg);
    draw_text_line(
        hdc,
        f_bold_sm,
        confirm_lbl,
        r_confirm,
        rgb(0xFF, 0xFF, 0xFF),
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );

    let cancel_lbl = "取消";
    let cancel_w = measure_text_width(hdc, f_body, cancel_lbl) + scale(22, d);
    let r_cancel = RECT {
        left: r_confirm.left - scale(8, d) - cancel_w,
        top: btn_y,
        right: r_confirm.left - scale(8, d),
        bottom: btn_y + btn_h,
    };
    let cancel_hov = state.hovered == Some(HitTarget::CancelLocalKick);
    fill_round_rect(
        hdc,
        r_cancel,
        scale(8, d),
        if cancel_hov { p.btn_hover } else { p.btn_bg },
        p.btn_border,
    );
    draw_text_line(
        hdc,
        f_body,
        cancel_lbl,
        r_cancel,
        if cancel_hov { p.text } else { p.text_sec },
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );

    state.hits.clear();
    state.hits.push(HitBox {
        target: HitTarget::ConfirmLocalKick,
        rect: r_confirm,
    });
    state.hits.push(HitBox {
        target: HitTarget::CancelLocalKick,
        rect: r_cancel,
    });
}

fn dim_bgra_rect(pixels: Option<&mut [u8]>, w: i32, h: i32, rect: RECT, factor: u32) {
    let Some(buf) = pixels else {
        return;
    };
    unsafe {
        GdiFlush();
    }
    let x0 = rect.left.clamp(0, w);
    let x1 = rect.right.clamp(0, w);
    let y0 = rect.top.clamp(0, h);
    let y1 = rect.bottom.clamp(0, h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let stride = (w as usize) * 4;
    for py in y0 as usize..y1 as usize {
        let row = &mut buf[py * stride..(py + 1) * stride];
        for px in x0 as usize..x1 as usize {
            let i = px * 4;
            row[i] = ((row[i] as u32 * factor) >> 8) as u8;
            row[i + 1] = ((row[i + 1] as u32 * factor) >> 8) as u8;
            row[i + 2] = ((row[i + 2] as u32 * factor) >> 8) as u8;
            row[i + 3] = 255;
        }
    }
}

fn dim_bgra_round_rect(
    pixels: Option<&mut [u8]>,
    w: i32,
    h: i32,
    rect: RECT,
    radius: i32,
    factor: u32,
) {
    let Some(buf) = pixels else {
        return;
    };
    unsafe {
        GdiFlush();
    }
    let x0 = rect.left.clamp(0, w);
    let x1 = rect.right.clamp(0, w);
    let y0 = rect.top.clamp(0, h);
    let y1 = rect.bottom.clamp(0, h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let rad = radius.max(0);
    let r2 = rad * rad;
    let stride = (w as usize) * 4;
    for py in y0..y1 {
        let dy = if py < rect.top + rad {
            rect.top + rad - py
        } else if py >= rect.bottom - rad {
            py - (rect.bottom - rad - 1)
        } else {
            0
        };
        let row = &mut buf[(py as usize) * stride..((py as usize) + 1) * stride];
        for px in x0..x1 {
            if dy > 0 {
                let dx = if px < rect.left + rad {
                    rect.left + rad - px
                } else if px >= rect.right - rad {
                    px - (rect.right - rad - 1)
                } else {
                    0
                };
                if dx > 0 && dx * dx + dy * dy > r2 {
                    continue;
                }
            }
            let i = (px as usize) * 4;
            row[i] = ((row[i] as u32 * factor) >> 8) as u8;
            row[i + 1] = ((row[i + 1] as u32 * factor) >> 8) as u8;
            row[i + 2] = ((row[i + 2] as u32 * factor) >> 8) as u8;
            row[i + 3] = 255;
        }
    }
}

fn draw_soft_shadow(mut pixels: Option<&mut [u8]>, w: i32, h: i32, r: RECT, d: u32, dark: bool) {
    let outer = RECT {
        left: r.left - scale(3, d),
        top: r.top + scale(2, d),
        right: r.right + scale(3, d),
        bottom: r.bottom + scale(6, d),
    };
    let inner = RECT {
        left: r.left - scale(1, d),
        top: r.top + scale(1, d),
        right: r.right + scale(1, d),
        bottom: r.bottom + scale(3, d),
    };
    dim_bgra_round_rect(
        pixels.as_deref_mut(),
        w,
        h,
        outer,
        scale(9, d),
        if dark { 165 } else { 222 },
    );
    dim_bgra_round_rect(
        pixels,
        w,
        h,
        inner,
        scale(7, d),
        if dark { 135 } else { 205 },
    );
}

unsafe fn draw_thin_line(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    left: i32,
    right: i32,
    y: i32,
    color: COLORREF,
) {
    let pen = CreatePen(PS_SOLID, 1, color);
    let old = SelectObject(hdc, pen);
    MoveToEx(hdc, left, y, null_mut());
    LineTo(hdc, right, y);
    SelectObject(hdc, old);
    DeleteObject(pen);
}

unsafe fn draw_user_icon(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    cx: i32,
    cy: i32,
    d: u32,
    color: COLORREF,
) {
    let stroke = scale(1, d).max(1);
    let pen = CreatePen(PS_SOLID, stroke, color);
    let null_b = windows_sys::Win32::Graphics::Gdi::GetStockObject(NULL_BRUSH);
    let old_p = SelectObject(hdc, pen);
    let old_b = SelectObject(hdc, null_b);

    let hr = scale(2, d).max(2);
    let hcy = cy - scale(2, d) - stroke / 2;
    Ellipse(hdc, cx - hr, hcy - hr, cx + hr + 1, hcy + hr + 1);

    let sx = scale(5, d);
    let sy_bot = cy + scale(4, d);
    let sy_mid = cy + scale(2, d);
    let sy_top = cy + scale(1, d);
    MoveToEx(hdc, cx - sx, sy_bot, null_mut());
    LineTo(hdc, cx - scale(3, d), sy_mid);
    LineTo(hdc, cx - scale(1, d), sy_top);
    LineTo(hdc, cx + scale(1, d), sy_top);
    LineTo(hdc, cx + scale(3, d), sy_mid);
    LineTo(hdc, cx + sx, sy_bot);

    SelectObject(hdc, old_b);
    SelectObject(hdc, old_p);
    DeleteObject(pen);
}

unsafe fn draw_chevron_icon(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    cx: i32,
    cy: i32,
    up: bool,
    d: u32,
    color: COLORREF,
) {
    let stroke = scale(1, d).max(1);
    let pen = CreatePen(PS_SOLID, stroke, color);
    let old_p = SelectObject(hdc, pen);
    let dx = scale(3, d).max(3);
    let dy = scale(2, d).max(2);
    if up {
        MoveToEx(hdc, cx - dx, cy + dy / 2, null_mut());
        LineTo(hdc, cx, cy - dy);
        LineTo(hdc, cx + dx + 1, cy + dy / 2 + 1);
    } else {
        MoveToEx(hdc, cx - dx, cy - dy / 2, null_mut());
        LineTo(hdc, cx, cy + dy);
        LineTo(hdc, cx + dx + 1, cy - dy / 2 - 1);
    }
    SelectObject(hdc, old_p);
    DeleteObject(pen);
}

unsafe fn draw_check_icon(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    cx: i32,
    cy: i32,
    d: u32,
    color: COLORREF,
) {
    let stroke = scale(2, d).max(1);
    let pen = CreatePen(PS_SOLID, stroke, color);
    let old_p = SelectObject(hdc, pen);
    MoveToEx(hdc, cx - scale(4, d), cy, null_mut());
    LineTo(hdc, cx - scale(1, d), cy + scale(3, d));
    LineTo(hdc, cx + scale(5, d), cy - scale(3, d));
    SelectObject(hdc, old_p);
    DeleteObject(pen);
}

unsafe fn draw_plus_icon(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    cx: i32,
    cy: i32,
    d: u32,
    color: COLORREF,
) {
    let stroke = scale(1, d).max(1);
    let pen = CreatePen(PS_SOLID, stroke, color);
    let old_p = SelectObject(hdc, pen);
    let r = scale(4, d).max(3);
    MoveToEx(hdc, cx - r, cy, null_mut());
    LineTo(hdc, cx + r + 1, cy);
    MoveToEx(hdc, cx, cy - r, null_mut());
    LineTo(hdc, cx, cy + r + 1);
    SelectObject(hdc, old_p);
    DeleteObject(pen);
}

unsafe fn draw_device_type_icon(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    cx: i32,
    cy: i32,
    kind: FlyoutDeviceKind,
    d: u32,
    color: COLORREF,
) {
    let stroke = scale(1, d).max(1);
    let pen = CreatePen(PS_SOLID, stroke, color);
    let null_b = windows_sys::Win32::Graphics::Gdi::GetStockObject(NULL_BRUSH);
    let old_p = SelectObject(hdc, pen);
    let old_b = SelectObject(hdc, null_b);
    let rr = scale(2, d).max(2);

    match kind {
        FlyoutDeviceKind::Pc => {
            // 横向显示器 + 支架底座
            let scr_bot = cy + scale(2, d);
            let base_y = cy + scale(4, d);
            RoundRect(
                hdc,
                cx - scale(5, d),
                cy - scale(5, d),
                cx + scale(6, d),
                scr_bot,
                rr,
                rr,
            );
            MoveToEx(hdc, cx, scr_bot - 1, null_mut());
            LineTo(hdc, cx, base_y + 1);
            MoveToEx(hdc, cx - scale(3, d), base_y, null_mut());
            LineTo(hdc, cx + scale(4, d), base_y);
        }
        FlyoutDeviceKind::Server => {
            // 双层机架式服务器机箱 + 分隔线 + 双层指示灯与散热槽
            let top = cy - scale(5, d);
            let bot = cy + scale(6, d);
            RoundRect(hdc, cx - scale(6, d), top, cx + scale(6, d), bot, rr, rr);
            MoveToEx(hdc, cx - scale(5, d), cy, null_mut());
            LineTo(hdc, cx + scale(5, d), cy);
            let top_cy = (top + cy) / 2;
            let bot_cy = (cy + bot - 1) / 2;
            for by in [top_cy, bot_cy] {
                MoveToEx(hdc, cx - scale(3, d), by, null_mut());
                LineTo(hdc, cx - scale(2, d) + 1, by);
                MoveToEx(hdc, cx, by, null_mut());
                LineTo(hdc, cx + scale(3, d) + 1, by);
            }
        }
        FlyoutDeviceKind::Phone => {
            // 竖屏窄手机 + 底部触控横条
            RoundRect(
                hdc,
                cx - scale(3, d),
                cy - scale(5, d),
                cx + scale(4, d),
                cy + scale(6, d),
                rr,
                rr,
            );
            let bar_y = cy + scale(3, d);
            MoveToEx(hdc, cx - scale(1, d), bar_y, null_mut());
            LineTo(hdc, cx + scale(2, d), bar_y);
        }
        FlyoutDeviceKind::Tablet => {
            // 平板电脑机身 + 底部圆点
            RoundRect(
                hdc,
                cx - scale(5, d),
                cy - scale(5, d),
                cx + scale(5, d),
                cy + scale(6, d),
                rr,
                rr,
            );
            let dot_y = cy + scale(3, d);
            MoveToEx(hdc, cx - scale(1, d), dot_y, null_mut());
            LineTo(hdc, cx + scale(1, d), dot_y);
        }
        FlyoutDeviceKind::Router => {
            // 路由器机身 + 双天线
            RoundRect(
                hdc,
                cx - scale(6, d),
                cy,
                cx + scale(6, d),
                cy + scale(5, d),
                rr,
                rr,
            );
            MoveToEx(hdc, cx - scale(3, d), cy, null_mut());
            LineTo(hdc, cx - scale(4, d), cy - scale(5, d));
            MoveToEx(hdc, cx + scale(2, d), cy, null_mut());
            LineTo(hdc, cx + scale(3, d), cy - scale(5, d));
            let led_y = cy + scale(2, d);
            MoveToEx(hdc, cx - scale(3, d), led_y, null_mut());
            LineTo(hdc, cx + scale(1, d), led_y);
        }
    }

    SelectObject(hdc, old_b);
    SelectObject(hdc, old_p);
    DeleteObject(pen);
}

unsafe fn draw_shield_alert_icon(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    cx: i32,
    cy: i32,
    d: u32,
    color: COLORREF,
) {
    let stroke = scale(1, d).max(1);
    let pen = CreatePen(PS_SOLID, stroke, color);
    let old_p = SelectObject(hdc, pen);
    let top = cy - scale(6, d);
    let sh_y = cy - scale(4, d);
    let mid_y = cy + scale(1, d);
    let low_y = cy + scale(4, d);
    let bot = cy + scale(7, d);
    let w_top = scale(5, d);
    let w_mid = scale(5, d);
    let w_low = scale(3, d);

    MoveToEx(hdc, cx, top, null_mut());
    LineTo(hdc, cx + w_top, sh_y);
    LineTo(hdc, cx + w_mid, mid_y);
    LineTo(hdc, cx + w_low, low_y);
    LineTo(hdc, cx, bot);
    LineTo(hdc, cx - w_low, low_y);
    LineTo(hdc, cx - w_mid, mid_y);
    LineTo(hdc, cx - w_top, sh_y);
    LineTo(hdc, cx, top);

    // 盾牌中心感叹号
    MoveToEx(hdc, cx, cy - scale(3, d), null_mut());
    LineTo(hdc, cx, cy + scale(2, d));
    SelectObject(hdc, old_p);
    DeleteObject(pen);
    fill_circle(hdc, cx, cy + scale(4, d) - 1, stroke.max(1), color, color);
}

unsafe fn measure_wrapped_height(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    font: windows_sys::Win32::Graphics::Gdi::HFONT,
    text: &str,
    width: i32,
) -> i32 {
    const DT_CALCRECT: u32 = 0x0000_0400;
    let old = SelectObject(hdc, font);
    let mut r = RECT {
        left: 0,
        top: 0,
        right: width.max(40),
        bottom: 0,
    };
    let wide: Vec<u16> = text.encode_utf16().collect();
    DrawTextW(
        hdc,
        wide.as_ptr(),
        wide.len() as i32,
        &mut r,
        DT_CALCRECT | DT_WORDBREAK_FLAG | DT_NOPREFIX,
    );
    SelectObject(hdc, old);
    r.bottom - r.top
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_segmented_pair(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    font_normal: windows_sys::Win32::Graphics::Gdi::HFONT,
    font_bold: windows_sys::Win32::Graphics::Gdi::HFONT,
    right_edge: i32,
    cy: i32,
    left_opt: (&str, HitTarget),
    right_opt: (&str, HitTarget),
    left_active: bool,
    hovered: Option<HitTarget>,
    hits: &mut Vec<HitBox>,
    p: &FlyoutPalette,
    dpi: u32,
) -> i32 {
    let pad = scale(2, dpi);
    let gap = scale(2, dpi);
    let total_h = scale(22, dpi);
    let item_h = total_h - pad * 2;
    let w_l = (measure_text_width(hdc, font_bold, left_opt.0) + scale(14, dpi)).max(scale(30, dpi));
    let w_r =
        (measure_text_width(hdc, font_bold, right_opt.0) + scale(14, dpi)).max(scale(30, dpi));
    let total_w = w_l + w_r + gap + pad * 2;

    let outer = RECT {
        left: right_edge - total_w,
        top: cy - total_h / 2,
        right: right_edge,
        bottom: cy + total_h / 2,
    };
    fill_round_rect(hdc, outer, scale(6, dpi), p.subtle, p.divider);

    let rl = RECT {
        left: outer.left + pad,
        top: outer.top + pad,
        right: outer.left + pad + w_l,
        bottom: outer.top + pad + item_h,
    };
    let rr = RECT {
        left: rl.right + gap,
        top: outer.top + pad,
        right: rl.right + gap + w_r,
        bottom: outer.top + pad + item_h,
    };

    for (rect, (lbl, target), active) in
        [(rl, left_opt, left_active), (rr, right_opt, !left_active)]
    {
        let is_hov = hovered == Some(target);
        if active {
            fill_round_rect(hdc, rect, scale(4, dpi), p.pill_bg, p.pill_border);
        } else if is_hov {
            fill_round_rect(hdc, rect, scale(4, dpi), p.btn_hover, p.btn_hover);
        }
        draw_text_line(
            hdc,
            if active { font_bold } else { font_normal },
            lbl,
            rect,
            if active { p.text } else { p.text_muted },
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        hits.push(HitBox { target, rect });
    }

    outer.left
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_ghost_footer_btn(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    font: windows_sys::Win32::Graphics::Gdi::HFONT,
    rect: RECT,
    label: &str,
    danger: bool,
    hovered: bool,
    p: &FlyoutPalette,
    dpi: u32,
) {
    let fg = if hovered {
        if danger {
            fill_round_rect(hdc, rect, scale(6, dpi), p.danger_soft, p.danger_border);
            p.danger
        } else {
            fill_round_rect(hdc, rect, scale(6, dpi), p.btn_hover, p.btn_hover);
            p.text
        }
    } else {
        p.text_sec
    };
    draw_text_line(
        hdc,
        font,
        label,
        rect,
        fg,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_pill_badge(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    font: windows_sys::Win32::Graphics::Gdi::HFONT,
    text: &str,
    left: i32,
    cy: i32,
    height: i32,
    pad_h: i32,
    fg: COLORREF,
    bg: COLORREF,
    border: COLORREF,
    dpi: u32,
) {
    let tw = measure_text_width(hdc, font, text);
    let w = tw + pad_h;
    let r = RECT {
        left,
        top: cy - height / 2,
        right: left + w,
        bottom: cy + height / 2,
    };
    fill_round_rect(hdc, r, scale(5, dpi), bg, border);
    draw_text_line(
        hdc,
        font,
        text,
        r,
        fg,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
    );
}

unsafe fn draw_divider(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    left: i32,
    right: i32,
    y: i32,
    color: COLORREF,
    dpi: u32,
) -> i32 {
    let line_y = y + scale(8, dpi);
    let pen = CreatePen(PS_SOLID, 1, color);
    let old = SelectObject(hdc, pen);
    MoveToEx(hdc, left, line_y, null_mut());
    LineTo(hdc, right, line_y);
    SelectObject(hdc, old);
    DeleteObject(pen);
    y + scale(17, dpi)
}

unsafe fn fill_round_rect(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    r: RECT,
    radius: i32,
    fill: COLORREF,
    border: COLORREF,
) {
    let brush = CreateSolidBrush(fill);
    let pen = if border == fill {
        windows_sys::Win32::Graphics::Gdi::GetStockObject(NULL_PEN)
    } else {
        CreatePen(PS_SOLID, 1, border)
    };
    let old_b = SelectObject(hdc, brush);
    let old_p = SelectObject(hdc, pen);
    RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
    SelectObject(hdc, old_b);
    SelectObject(hdc, old_p);
    DeleteObject(brush);
    if border != fill {
        DeleteObject(pen);
    }
}

unsafe fn fill_circle(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    cx: i32,
    cy: i32,
    r: i32,
    border: COLORREF,
    fill: COLORREF,
) {
    let brush = CreateSolidBrush(fill);
    let pen = if border == fill {
        windows_sys::Win32::Graphics::Gdi::GetStockObject(NULL_PEN)
    } else {
        CreatePen(PS_SOLID, 1, border)
    };
    let old_b = SelectObject(hdc, brush);
    let old_p = SelectObject(hdc, pen);
    Ellipse(hdc, cx - r, cy - r, cx + r, cy + r);
    SelectObject(hdc, old_b);
    SelectObject(hdc, old_p);
    DeleteObject(brush);
    if border != fill {
        DeleteObject(pen);
    }
}

unsafe fn make_font(pt_px: i32, weight: u32, dpi: u32) -> windows_sys::Win32::Graphics::Gdi::HFONT {
    let face = to_wide("Microsoft YaHei UI");
    let mut face_buf = [0u16; 32];
    let n = face.len().min(31);
    face_buf[..n].copy_from_slice(&face[..n]);
    CreateFontW(
        -scale(pt_px, dpi),
        0,
        0,
        0,
        weight as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        DEFAULT_PITCH as u32,
        face_buf.as_ptr(),
    )
}

unsafe fn draw_text_line(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    font: windows_sys::Win32::Graphics::Gdi::HFONT,
    text: &str,
    mut rect: RECT,
    color: COLORREF,
    flags: u32,
) {
    let old = SelectObject(hdc, font);
    SetTextColor(hdc, color);
    let wide: Vec<u16> = text.encode_utf16().collect();
    DrawTextW(hdc, wide.as_ptr(), wide.len() as i32, &mut rect, flags);
    SelectObject(hdc, old);
}

unsafe fn measure_or_draw_text(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    font: windows_sys::Win32::Graphics::Gdi::HFONT,
    text: &str,
    rect: RECT,
    color: COLORREF,
    flags: u32,
) -> i32 {
    draw_text_line(hdc, font, text, rect, color, flags);
    measure_text_width(hdc, font, text)
}

unsafe fn measure_text_width(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    font: windows_sys::Win32::Graphics::Gdi::HFONT,
    text: &str,
) -> i32 {
    const DT_CALCRECT: u32 = 0x0000_0400;
    let old = SelectObject(hdc, font);
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let wide: Vec<u16> = text.encode_utf16().collect();
    DrawTextW(
        hdc,
        wide.as_ptr(),
        wide.len() as i32,
        &mut r,
        DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
    );
    SelectObject(hdc, old);
    r.right - r.left
}

fn scale(px: i32, dpi: u32) -> i32 {
    ((px as i64 * dpi as i64 + 48) / 96) as i32
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn detect_dark_mode(app_dir: &Path) -> bool {
    let prefs_path = app_dir.join("ui_prefs.json");
    if let Ok(text) = std::fs::read_to_string(&prefs_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(theme) = v.get("theme").and_then(|t| t.as_str()) {
                return theme.eq_ignore_ascii_case("dark");
            }
        }
    }
    let key = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    if let Ok(subkey) = key {
        if let Ok(val) = subkey.get_value::<u32, _>("AppsUseLightTheme") {
            return val == 0;
        }
    }
    false
}

fn carrier_name(carrier: &str) -> &'static str {
    match carrier {
        "0" => "校园网",
        "1" => "中国电信",
        "2" => "中国联通",
        "3" => "中国移动",
        "4" => "广电网络",
        _ => "中国联通",
    }
}

fn format_ms(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms} ms")
    }
}

fn format_uptime_compact(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn format_duration_short(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn format_mb(mb: f64) -> String {
    let mb = if mb.is_finite() && mb > 0.0 { mb } else { 0.0 };
    if mb >= 1024.0 * 1024.0 {
        format!("{:.2} TB", mb / (1024.0 * 1024.0))
    } else if mb >= 1024.0 {
        let gb = mb / 1024.0;
        if gb >= 100.0 {
            format!("{gb:.1} GB")
        } else {
            format!("{gb:.2} GB")
        }
    } else if mb >= 100.0 {
        format!("{mb:.0} MB")
    } else if mb >= 1.0 {
        format!("{mb:.1} MB")
    } else if mb > 0.0 {
        format!("{:.0} KB", mb * 1024.0)
    } else {
        "0 MB".to_string()
    }
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        let m = b / MB;
        if m >= 100.0 {
            format!("{m:.0} MB")
        } else {
            format!("{m:.1} MB")
        }
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else if bytes == 0 {
        "0 MB".to_string()
    } else {
        format!("{bytes} B")
    }
}

fn format_hm(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%H:%M").to_string())
        .unwrap_or_else(|| "--:--".to_string())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{MonitorMetrics, SelfServiceData, SelfServiceTraffic};

    fn sample_snapshot(now: i64) -> MonitorSnapshot {
        MonitorSnapshot {
            monitoring_enabled: true,
            retry_after_secs: None,
            state: MonitorState::Online,
            reason: Some(DisconnectReason::Online),
            message: "公网连接正常".into(),
            metrics: MonitorMetrics {
                portal_ip: "172.16.24.100".into(),
                last_check_ms: 48,
                ..Default::default()
            },
        }
        .tap_ts(now)
    }

    trait TapTs: Sized {
        fn tap_ts(self, _now: i64) -> Self {
            self
        }
    }
    impl TapTs for MonitorSnapshot {}

    fn sample_self_service(now: i64, two_devices: bool) -> SelfServiceState {
        let mut devices = vec![OnlineDevice {
            ip: "172.16.24.100".into(),
            login_time: "2026-11-22 05:52:00".into(),
            login_unix: Some(now - 6960),
            terminal_type: "PC".into(),
            use_time_secs: Some(6960),
            campus_flow_kb: 0,
        }];
        if two_devices {
            devices.push(OnlineDevice {
                ip: "172.16.25.102".into(),
                login_time: "2026-11-22 06:20:00".into(),
                login_unix: Some(now - 5400),
                terminal_type: "手机".into(),
                use_time_secs: Some(5400),
                campus_flow_kb: 0,
            });
        }
        SelfServiceState {
            status: SelfServiceStatus::Ready,
            message: String::new(),
            cooldown_until_unix: None,
            data: Some(SelfServiceData {
                account_key: "demo".into(),
                traffic: SelfServiceTraffic {
                    campus_used_mb: 535.2,
                    campus_remaining_mb: 553_035.5,
                    month_down_mb: 285_804.0,
                    month_up_mb: 80_081.6,
                    user_group_name: "本科-计科".into(),
                    plan_description: "每月免费30G".into(),
                    month_session_count: Some(236),
                },
                max_online_devices: Some(3),
                online_devices: devices,
                recent_sessions: Vec::new(),
                ip_usage: Vec::new(),
                ip_usage_ready: false,
                fetched_at_unix: now - 30,
                cached_at_unix: None,
            }),
            ..Default::default()
        }
    }

    fn sample_telemetry(now: i64) -> Vec<TelemetryPoint> {
        let mut pts = Vec::new();
        let start = now - 7 * 3600;
        let outages = [now - 5 * 3600, now - 3 * 3600, now - 2400];
        let mut t = start;
        while t <= now {
            let in_out = outages.iter().any(|&o| t >= o && t <= o + 15);
            pts.push(TelemetryPoint {
                ts: t,
                ms: if in_out { 0 } else { 51 },
                online: !in_out,
                reason: if in_out {
                    "AUTH_EXPIRED".into()
                } else {
                    "ONLINE".into()
                },
                event: "check".into(),
                confirmed_offline: Some(in_out),
                sample_id: None,
            });
            t += 300;
        }
        for o in outages {
            pts.push(TelemetryPoint {
                ts: o,
                ms: 0,
                online: false,
                reason: "AUTH_EXPIRED".into(),
                event: "check".into(),
                confirmed_offline: Some(true),
                sample_id: None,
            });
            pts.push(TelemetryPoint {
                ts: o + 3,
                ms: 48,
                online: true,
                reason: "ONLINE".into(),
                event: "auth_ok".into(),
                confirmed_offline: Some(false),
                sample_id: None,
            });
        }
        pts.sort_by_key(|p| p.ts);
        pts
    }

    #[test]
    fn flyout_model_builds_carrier_campus_and_degraded_views() {
        let now = Local::now().timestamp();
        let snap = sample_snapshot(now);
        let ss = sample_self_service(now, true);
        let pts = sample_telemetry(now);
        let pal = FlyoutPalette::of(true);

        let empty_vps = std::collections::HashMap::new();
        let carrier_m = build_flyout_model(
            &pal,
            Some(&snap),
            now,
            &TrafficSummary::default(),
            &ss,
            "联通宽带",
            "2",
            FlyoutTrafficMode::Carrier,
            &pts,
            TimeRange::H7,
            &empty_vps,
        );
        assert_eq!(carrier_m.status_title, "校园网已连接");
        assert!(carrier_m.has_account);
        assert_eq!(carrier_m.chip_name, "联通宽带");
        assert_eq!(carrier_m.chip_carrier, "中国联通");
        assert!(carrier_m.header_fault_sub.is_empty());
        assert!(carrier_m.traffic_hero.contains("GB"));
        assert_eq!(carrier_m.devices.len(), 2);
        assert_eq!(carrier_m.slots.len(), 36);

        let campus_m = build_flyout_model(
            &pal,
            Some(&snap),
            now,
            &TrafficSummary::default(),
            &ss,
            "DEMO",
            "0",
            FlyoutTrafficMode::Campus,
            &pts,
            TimeRange::H7,
            &empty_vps,
        );
        assert_eq!(campus_m.chip_carrier, "校园网");
        assert_eq!(campus_m.traffic_hero, "540.1 GB");
        assert!(campus_m.traffic_sub.contains("99.9%"));
        assert!(campus_m.traffic_foot_right.contains("本科-计科"));

        let same_name_m = build_flyout_model(
            &pal,
            Some(&snap),
            now,
            &TrafficSummary::default(),
            &ss,
            "校园网",
            "0",
            FlyoutTrafficMode::Campus,
            &pts,
            TimeRange::H7,
            &empty_vps,
        );
        assert_eq!(same_name_m.chip_name, "校园网");
        assert_eq!(same_name_m.chip_carrier, "");

        // Optional GDI visual QA dump when GXNU_FLYOUT_QA_DIR is set
        if let Ok(dir) = std::env::var("GXNU_FLYOUT_QA_DIR") {
            let out_dir = PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&out_dir);
            render_gdi_snapshot(
                &out_dir.join("flyout-dark.bgra"),
                true,
                FlyoutTrafficMode::Carrier,
                true,
                SnapshotOverlay::None,
            );
            render_gdi_snapshot(
                &out_dir.join("flyout-dropdown.bgra"),
                true,
                FlyoutTrafficMode::Carrier,
                true,
                SnapshotOverlay::Dropdown,
            );
            render_gdi_snapshot(
                &out_dir.join("flyout-vpn-modal.bgra"),
                true,
                FlyoutTrafficMode::Carrier,
                true,
                SnapshotOverlay::VpnModal,
            );
            render_gdi_snapshot(
                &out_dir.join("flyout-local-kick-modal.bgra"),
                true,
                FlyoutTrafficMode::Carrier,
                true,
                SnapshotOverlay::LocalKickModal,
            );
            render_gdi_snapshot(
                &out_dir.join("flyout-light.bgra"),
                false,
                FlyoutTrafficMode::Campus,
                true,
                SnapshotOverlay::None,
            );
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SnapshotOverlay {
        None,
        Dropdown,
        VpnModal,
        LocalKickModal,
    }

    #[test]
    fn hide_releases_buffers_and_preserves_preferences_for_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let now = Local::now().timestamp();
        let mut state = sample_flyout_state(
            dir.path(),
            now,
            true,
            FlyoutTrafficMode::Carrier,
            true,
            SnapshotOverlay::VpnModal,
        );
        state.range = TimeRange::H24;
        state.traffic_mode = FlyoutTrafficMode::Campus;
        state.tracking_mouse = true;
        state.hits.push(HitBox {
            target: HitTarget::ConfirmVpnSwitch,
            rect: RECT {
                left: 0,
                top: 0,
                right: 1,
                bottom: 1,
            },
        });
        let deactivated = Instant::now();
        state.last_deactivated = Some(deactivated);
        for point in &state.telemetry_cache {
            state.sources.metrics_store.append(point);
        }
        refresh_flyout_state(&mut state, false, now);
        state
            .kicking_ips
            .push(("expired".into(), deactivated - Duration::from_secs(9)));
        let model = state.model.clone();
        let height = compute_height_px(&state);
        assert!(!state.accounts.is_empty() && !state.hits.is_empty());
        assert!(!model.devices.is_empty() && model.slots.contains(&SlotKind::Outage));

        state.release_hidden_data();
        assert_eq!(state.telemetry_cache.capacity(), 0);
        assert_eq!(state.hits.capacity(), 0);
        assert_eq!(state.accounts.capacity(), 0);
        assert_eq!(state.vps_labels.capacity(), 0);
        assert_eq!(state.kicking_ips.capacity(), 0);
        assert_eq!(state.model, FlyoutModel::default());
        assert_eq!(state.model.devices.capacity(), 0);
        assert_eq!(state.model.slots.capacity(), 0);
        assert!(state.vpn_confirm_target.is_none() && state.hovered.is_none());
        assert!(!state.account_dropdown_open && !state.tracking_mouse);
        assert_eq!(state.range, TimeRange::H24);
        assert!(state.traffic_mode == FlyoutTrafficMode::Campus && state.traffic_user_override);
        assert_eq!(state.last_deactivated, Some(deactivated));

        refresh_flyout_state(&mut state, true, now);
        assert_eq!(state.model, model);
        assert_eq!(compute_height_px(&state), height);
        let pending = ("172.16.24.100".to_owned(), Instant::now());
        state.kicking_ips.push(pending.clone());
        state.release_hidden_data();
        assert_eq!(state.kicking_ips, [pending]);
    }

    #[test]
    fn vps_remarks_label_non_local_online_devices_in_flyout() {
        let now = Local::now().timestamp();
        let snap = sample_snapshot(now);
        let ss = sample_self_service(now, true);
        let pts = sample_telemetry(now);
        let pal = FlyoutPalette::of(true);
        let local_ip = snap.metrics.effective_campus_ip();
        let peer_ip = ss
            .data
            .as_ref()
            .unwrap()
            .online_devices
            .iter()
            .find(|d| d.ip != local_ip)
            .unwrap()
            .ip
            .clone();
        let mut settings = crate::models::Settings::default();
        settings.upsert_vps(crate::models::LabVpsProfile {
            id: "vps-1".into(),
            name: "laba800".into(),
            host: peer_ip,
            ssh_port: 22,
            ssh_user: "root".into(),
            auth_mode: crate::models::VpsAuthMode::KeyOrConfig,
            identity_file: String::new(),
            preferred_account_id: String::new(),
        });
        let vps_labels = settings.vps_remarks_by_ip(None);
        let model = build_flyout_model(
            &pal,
            Some(&snap),
            now,
            &TrafficSummary::default(),
            &ss,
            "联通宽带",
            "2",
            FlyoutTrafficMode::Carrier,
            &pts,
            TimeRange::H7,
            &vps_labels,
        );
        assert_eq!(model.devices.len(), 2);
        assert!(model.devices[0].is_local);
        assert_eq!(model.devices[0].kind, FlyoutDeviceKind::Pc);
        assert_eq!(model.devices[0].vps_label, "");
        assert!(!model.devices[1].is_local);
        assert_eq!(model.devices[1].kind, FlyoutDeviceKind::Server);
        assert_eq!(model.devices[1].vps_label, "laba800");
    }

    #[test]
    fn hidden_window_ignores_refresh_and_queued_input_and_paint() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_TIMER};

        let dir = tempfile::tempdir().unwrap();
        let now = Local::now().timestamp();
        let sources = sample_flyout_state(
            dir.path(),
            now,
            false,
            FlyoutTrafficMode::Campus,
            true,
            SnapshotOverlay::None,
        )
        .sources;
        let point = TelemetryPoint::check(now, 48, true, "ONLINE");
        sources.metrics_store.append(&point);
        let mut flyout = FluentTrayFlyout::new(sources, |_| {}).unwrap();
        let hwnd = flyout.hwnd;
        unsafe {
            // Test the hide notification using a zero-sized, non-activating window.
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_SHOWWINDOW | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW,
            );
            assert_ne!(IsWindowVisible(hwnd), 0);
            refresh_flyout_state(&mut *flyout.state_ptr, true, now);
            assert_eq!((*flyout.state_ptr).telemetry_cache, [point]);
            SendMessageW(hwnd, WM_CLOSE, 0, 0);
            assert_eq!(IsWindowVisible(hwnd), 0);
            flyout.refresh_if_visible();
            for msg in [WM_MOUSEMOVE, WM_LBUTTONUP, WM_KEYDOWN, WM_TIMER, WM_PAINT] {
                SendMessageW(hwnd, msg, 0, 0);
            }
            let state = &*flyout.state_ptr;
            assert_eq!(state.telemetry_cache.capacity(), 0);
            assert_eq!(state.hits.capacity(), 0);
            assert_eq!(state.model, FlyoutModel::default());
            assert!(!state.tracking_mouse);
        }
    }

    fn sample_flyout_state(
        app_dir: &Path,
        now: i64,
        dark: bool,
        mode: FlyoutTrafficMode,
        two_devices: bool,
        overlay: SnapshotOverlay,
    ) -> FlyoutState {
        let snap = sample_snapshot(now);
        let ss = sample_self_service(now, two_devices);
        let pts = sample_telemetry(now);
        let pal = FlyoutPalette::of(dark);
        let acct_name = if mode == FlyoutTrafficMode::Campus {
            "校园网"
        } else {
            "联通宽带"
        };
        let carrier_code = if mode == FlyoutTrafficMode::Campus {
            "0"
        } else {
            "2"
        };
        let empty_vps = std::collections::HashMap::new();
        let model = build_flyout_model(
            &pal,
            Some(&snap),
            now,
            &TrafficSummary::default(),
            &ss,
            acct_name,
            carrier_code,
            mode,
            &pts,
            TimeRange::H7,
            &empty_vps,
        );
        let mock_accounts = vec![
            FlyoutAccountItem {
                id: "acc-unicom".into(),
                display_name: "联通宽带".into(),
                masked_student_id: "2024***".into(),
                has_remark: true,
                carrier: "2".into(),
                carrier_label: "中国联通",
                is_active: mode == FlyoutTrafficMode::Carrier,
                has_cred: true,
            },
            FlyoutAccountItem {
                id: "acc-campus".into(),
                display_name: "校园网备用".into(),
                masked_student_id: "2024***".into(),
                has_remark: true,
                carrier: "0".into(),
                carrier_label: "校园网",
                is_active: mode == FlyoutTrafficMode::Campus,
                has_cred: true,
            },
            FlyoutAccountItem {
                id: "acc-lab".into(),
                display_name: "实验室电信".into(),
                masked_student_id: "2023***".into(),
                has_remark: true,
                carrier: "1".into(),
                carrier_label: "中国电信",
                is_active: false,
                has_cred: false,
            },
        ];
        let vpn_target = (overlay == SnapshotOverlay::VpnModal).then(|| mock_accounts[1].clone());
        let local_kick_ip =
            (overlay == SnapshotOverlay::LocalKickModal).then(|| "172.16.24.100".to_string());
        let dpi: u32 = 144;
        FlyoutState {
            sources: FlyoutDataSources {
                app_dir: app_dir.to_path_buf(),
                latest_snapshot: Arc::new(Mutex::new(Some(snap))),
                online_since_unix: Arc::new(Mutex::new(Some(now - 6960))),
                latest_traffic: Arc::new(Mutex::new(TrafficSummary::default())),
                latest_self_service: Arc::new(Mutex::new(ss)),
                active_account_label: Arc::new(Mutex::new(acct_name.into())),
                active_carrier: Arc::new(Mutex::new(carrier_code.into())),
                metrics_store: Arc::new(MetricsStore::new(app_dir)),
            },
            on_action: Arc::new(|_| {}),
            palette: pal,
            traffic_mode: mode,
            traffic_user_override: true,
            last_account_label: acct_name.into(),
            last_carrier: carrier_code.into(),
            accounts: mock_accounts,
            vps_labels: std::collections::HashMap::new(),
            account_dropdown_open: overlay == SnapshotOverlay::Dropdown,
            vpn_confirm_target: vpn_target,
            local_kick_confirm_ip: local_kick_ip,
            kicking_ips: Vec::new(),
            range: TimeRange::H7,
            dpi,
            width_px: scale(326, dpi),
            height_px: 0,
            anchor_x: None,
            hovered: match overlay {
                SnapshotOverlay::Dropdown => Some(HitTarget::SelectAccount(1)),
                SnapshotOverlay::VpnModal => Some(HitTarget::ConfirmVpnSwitch),
                SnapshotOverlay::LocalKickModal => Some(HitTarget::ConfirmLocalKick),
                SnapshotOverlay::None => None,
            },
            tracking_mouse: false,
            hits: Vec::new(),
            model,
            telemetry_cache: pts,
            last_shown: None,
            last_deactivated: None,
        }
    }

    fn render_gdi_snapshot(
        out_path: &Path,
        dark: bool,
        mode: FlyoutTrafficMode,
        two_devices: bool,
        overlay: SnapshotOverlay,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut state = sample_flyout_state(
            dir.path(),
            Local::now().timestamp(),
            dark,
            mode,
            two_devices,
            overlay,
        );
        state.height_px = compute_height_px(&state);
        let w = state.width_px;
        let h = state.height_px;

        unsafe {
            let mem_dc = CreateCompatibleDC(null_mut());
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h; // top-down
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut c_void = null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if !dib.is_null() && !bits.is_null() {
                let old = SelectObject(mem_dc, dib);
                let byte_len = (w * h * 4) as usize;
                let pixels = std::slice::from_raw_parts_mut(bits as *mut u8, byte_len);
                draw_flyout_contents(mem_dc, Some(pixels), &mut state, w, h);
                let mut buf = Vec::with_capacity(8 + byte_len);
                buf.extend_from_slice(&(w as u32).to_le_bytes());
                buf.extend_from_slice(&(h as u32).to_le_bytes());
                buf.extend_from_slice(pixels);
                let _ = std::fs::write(out_path, buf);
                SelectObject(mem_dc, old);
                DeleteObject(dib);
            }
            DeleteDC(mem_dc);
        }
    }
}
