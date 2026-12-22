//! A click-through red badge in the bottom-right corner of every monitor while a remote session
//! is active and the local screen is not hidden by privacy mode. It is deliberately not excluded
//! from capture: the remote user is the one who has to notice it.

use super::{
    is_current_privacy_mode_impl, is_in_privacy_mode, win_topmost_window,
    PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY,
};
use crate::server::{AuthConnType, AUTHED_CONNS};
use hbb_common::log;
use std::{
    io::Error,
    mem::zeroed,
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        Once,
    },
    time::Duration,
};
use winapi::{
    shared::{
        minwindef::{BOOL, LPARAM, LRESULT, TRUE, UINT, WPARAM},
        windef::{HDC, HMONITOR, HWND, RECT},
    },
    um::{libloaderapi::GetModuleHandleW, wingdi::*, winuser::*},
};

const CLASS_NAME: &str = "RustDeskPrivacyIndicatorClass";
const TEXT: &str = "Режим конфиденциальности выключен";
const POLL_INTERVAL_MILLIS: u32 = 500;
const BASE_DPI: i32 = 96;
const WIDTH: i32 = 400;
const HEIGHT: i32 = 34;
const MARGIN: i32 = 12;
const FONT_HEIGHT: i32 = 18;
const ALPHA: u8 = 235;

static EXPOSED: AtomicBool = AtomicBool::new(false);

pub fn start() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // The state is polled away from the window thread: turning privacy mode on or off holds
        // its lock for seconds and may broadcast to all windows, which must keep responding.
        spawn("privacy-state", || loop {
            let exposed = is_screen_exposed();
            if EXPOSED.swap(exposed, Ordering::Relaxed) != exposed {
                log::info!("Local screen visible during a remote session: {exposed}");
            }
            std::thread::sleep(Duration::from_millis(POLL_INTERVAL_MILLIS as _));
        });
        spawn("privacy-badge", || unsafe { run_windows() });
    });
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(err) = std::thread::Builder::new().name(name.to_owned()).spawn(f) {
        log::error!("Failed to spawn {name}: {err}");
    }
}

fn is_screen_exposed() -> bool {
    let has_remote = AUTHED_CONNS
        .lock()
        .unwrap()
        .iter()
        .any(|c| c.conn_type == AuthConnType::Remote);
    if !has_remote {
        return false;
    }
    if !is_in_privacy_mode() {
        return true;
    }
    // Privacy mode can still be "on" after its overlay process died, so check the overlay itself.
    !is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY)
        && win_topmost_window::wait_find_visible_privacy_hwnds(0).is_err()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn scale(value: i32, dpi: i32) -> i32 {
    value * dpi / BASE_DPI
}

unsafe fn run_windows() {
    let class_name = wide(CLASS_NAME);
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as _,
        lpfnWndProc: Some(wnd_proc),
        hInstance: GetModuleHandleW(null()),
        hbrBackground: CreateSolidBrush(RGB(200, 0, 0)),
        lpszClassName: class_name.as_ptr(),
        ..zeroed()
    };
    if RegisterClassExW(&class) == 0 {
        log::error!("Failed to register the privacy badge: {}", Error::last_os_error());
        return;
    }
    if SetTimer(null_mut(), 0, POLL_INTERVAL_MILLIS, None) == 0 {
        log::error!("Failed to start the privacy badge timer: {}", Error::last_os_error());
        return;
    }

    let mut badges: Vec<(HWND, RECT)> = Vec::new();
    let mut msg: MSG = zeroed();
    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
        if msg.hwnd.is_null() && msg.message == WM_TIMER {
            update_badges(&class, &mut badges);
        } else {
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn update_badges(class: &WNDCLASSEXW, badges: &mut Vec<(HWND, RECT)>) {
    let rects = if EXPOSED.load(Ordering::Relaxed) {
        badge_rects()
    } else {
        Vec::new()
    };
    let unchanged = rects.len() == badges.len()
        && rects.iter().zip(badges.iter()).all(|(a, (_, b))| {
            (a.left, a.top, a.right, a.bottom) == (b.left, b.top, b.right, b.bottom)
        });
    if !unchanged {
        for (hwnd, _) in badges.drain(..) {
            DestroyWindow(hwnd);
        }
        for rect in rects {
            let hwnd = create_badge(class, &rect);
            if hwnd.is_null() {
                hbb_common::throttled_log!(
                    Duration::from_secs(60),
                    warn,
                    "Failed to create the privacy badge: {}",
                    Error::last_os_error()
                );
                continue;
            }
            badges.push((hwnd, rect));
        }
    }
    // Stay above topmost windows that were opened after the badge.
    for (hwnd, _) in badges.iter() {
        SetWindowPos(
            *hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

unsafe fn badge_rects() -> Vec<RECT> {
    let dc = GetDC(null_mut());
    let dpi = GetDeviceCaps(dc, LOGPIXELSY);
    ReleaseDC(null_mut(), dc);
    let mut work_rects: Vec<RECT> = Vec::new();
    EnumDisplayMonitors(
        null_mut(),
        null(),
        Some(collect_work_rect),
        &mut work_rects as *mut Vec<RECT> as LPARAM,
    );
    work_rects
        .iter()
        .map(|work| {
            let right = work.right - scale(MARGIN, dpi);
            let bottom = work.bottom - scale(MARGIN, dpi);
            RECT {
                left: right - scale(WIDTH, dpi),
                top: bottom - scale(HEIGHT, dpi),
                right,
                bottom,
            }
        })
        .collect()
}

unsafe extern "system" fn collect_work_rect(
    monitor: HMONITOR,
    _dc: HDC,
    _rect: *mut RECT,
    work_rects: LPARAM,
) -> BOOL {
    let mut info: MONITORINFO = zeroed();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as _;
    if GetMonitorInfoW(monitor, &mut info) != 0 {
        (*(work_rects as *mut Vec<RECT>)).push(info.rcWork);
    }
    TRUE
}

unsafe fn create_badge(class: &WNDCLASSEXW, rect: &RECT) -> HWND {
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
        class.lpszClassName,
        null(),
        WS_POPUP,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        null_mut(),
        null_mut(),
        class.hInstance,
        null_mut(),
    );
    if !hwnd.is_null() {
        SetLayeredWindowAttributes(hwnd, 0, ALPHA, LWA_ALPHA);
    }
    hwnd
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: UINT, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg != WM_PAINT {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let mut ps: PAINTSTRUCT = zeroed();
    let dc = BeginPaint(hwnd, &mut ps);
    let mut rect: RECT = zeroed();
    GetClientRect(hwnd, &mut rect);
    let face = wide("Segoe UI");
    let font = CreateFontW(
        -scale(FONT_HEIGHT, GetDeviceCaps(dc, LOGPIXELSY)),
        0,
        0,
        0,
        FW_BOLD,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        DEFAULT_PITCH | FF_DONTCARE,
        face.as_ptr(),
    );
    let old_font = SelectObject(dc, font as _);
    SetBkMode(dc, TRANSPARENT as _);
    SetTextColor(dc, RGB(255, 255, 255));
    let text = wide(TEXT);
    DrawTextW(
        dc,
        text.as_ptr(),
        -1,
        &mut rect,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    SelectObject(dc, old_font);
    DeleteObject(font as _);
    EndPaint(hwnd, &ps);
    0
}
