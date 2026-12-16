use hbb_common::log;
use std::{
    ffi::OsString,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStringExt,
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, AtomicIsize, Ordering},
};
use winapi::{
    shared::{
        minwindef::{DWORD, FALSE, LPARAM, LRESULT, TRUE, UINT, WPARAM},
        windef::{HFONT, HGDIOBJ, HWND, POINT, RECT},
    },
    um::{
        libloaderapi::GetModuleHandleW,
        shellapi::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP},
        wingdi::{
            CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush, DeleteObject,
            GetDeviceCaps, RoundRect, SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY,
            CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, FF_SWISS, FW_MEDIUM, LOGPIXELSX,
            OUT_DEFAULT_PRECIS, PS_SOLID, RGB, TRANSPARENT,
        },
        winuser::{
            BeginPaint, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW,
            DispatchMessageW, DrawTextW, EndPaint, FindWindowW, GetAncestor, GetAsyncKeyState,
            GetClassNameW, GetClientRect, GetCursorPos, GetDC, GetForegroundWindow,
            GetGUIThreadInfo, GetMessageW, GetMonitorInfoW, GetSystemMetrics, GetWindowRect,
            InvalidateRect, IsWindowVisible, KillTimer, LoadCursorW, MonitorFromPoint,
            PostMessageW, PtInRect, RegisterClassW, ReleaseDC, SetTimer, SetWindowPos,
            SetWindowRgn, ShowWindow, TranslateMessage, UpdateWindow, WindowFromPoint, CS_HREDRAW,
            CS_VREDRAW, DT_CENTER, DT_SINGLELINE, DT_VCENTER, GA_ROOT, GUITHREADINFO,
            GUI_INMENUMODE, GUI_INMOVESIZE, GUI_POPUPMENUMODE, GUI_SYSTEMMENUMODE, HWND_TOPMOST,
            IDC_ARROW, MONITORINFO, MONITOR_DEFAULTTONEAREST, MSG, PAINTSTRUCT, SM_SWAPBUTTON,
            SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, VK_LBUTTON, VK_RBUTTON,
            WM_COPYDATA, WM_DESTROY, WM_DROPFILES, WM_ERASEBKGND, WM_PAINT, WM_TIMER, WM_USER,
            WNDCLASSW, WS_EX_ACCEPTFILES, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_POPUP,
        },
    },
};

const PILL_BASE_WIDTH: i32 = 316;
const PILL_BASE_HEIGHT: i32 = 46;
const PILL_BASE_MARGIN: i32 = 24;
const TIMER_ID: usize = 1;
const TIMER_INTERVAL_MS: UINT = 100;
const WM_SYNC_ENABLED: UINT = WM_USER + 41;
const WM_COPYGLOBALDATA: UINT = 0x0049;
const MSGFLT_ALLOW: DWORD = 1;

static ENABLED: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
static WINDOW_HWND: AtomicIsize = AtomicIsize::new(0);

struct DragWatchState {
    timer_running: bool,
    visible: bool,
    hovered: bool,
    was_down: bool,
    press_pos: POINT,
    press_hwnd: HWND,
    press_root: HWND,
    release_ticks: u8,
    pill_width: i32,
    pill_height: i32,
    font: HFONT,
}

impl DragWatchState {
    fn new() -> Self {
        Self {
            timer_running: false,
            visible: false,
            hovered: false,
            was_down: false,
            press_pos: POINT { x: 0, y: 0 },
            press_hwnd: null_mut(),
            press_root: null_mut(),
            release_ticks: 0,
            pill_width: PILL_BASE_WIDTH,
            pill_height: PILL_BASE_HEIGHT,
            font: null_mut(),
        }
    }
}

std::thread_local! {
    static WATCH_STATE: std::cell::RefCell<DragWatchState> =
        std::cell::RefCell::new(DragWatchState::new());
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn is_ole_drag_capture_class(cls: &str) -> bool {
    matches!(cls, "CLIPBRDWNDCLASS" | "OleMainThreadWndClass")
}

fn is_file_source_window_class(cls: &str) -> bool {
    matches!(
        cls,
        "CabinetWClass"
            | "ExploreWClass"
            | "Progman"
            | "WorkerW"
            | "#32770"
            | "SysListView32"
            | "DirectUIHWND"
            | "SHELLDLL_DefView"
            | "UIItemsView"
            | "Microsoft.UI.Content.DesktopChildSiteBridge"
            | "DesktopWindowXamlSource"
    )
}

unsafe fn window_class_name(hwnd: HWND) -> Option<String> {
    if hwnd.is_null() {
        return None;
    }
    let mut buf = [0u16; 128];
    let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    if len <= 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

unsafe fn current_dpi_scale() -> f32 {
    let hdc = GetDC(null_mut());
    let dpi = if !hdc.is_null() {
        let d = GetDeviceCaps(hdc, LOGPIXELSX);
        ReleaseDC(null_mut(), hdc);
        d
    } else {
        96
    };
    (dpi as f32 / 96.0).clamp(1.0, 3.0)
}

unsafe fn is_primary_mouse_down() -> bool {
    let vk = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
        VK_RBUTTON
    } else {
        VK_LBUTTON
    };
    (GetAsyncKeyState(vk) as u16 & 0x8000) != 0
}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
    if enabled
        && STARTED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        std::thread::spawn(run_window_thread);
        return;
    }
    let hwnd = WINDOW_HWND.load(Ordering::SeqCst) as HWND;
    if !hwnd.is_null() {
        unsafe {
            PostMessageW(hwnd, WM_SYNC_ENABLED, enabled as WPARAM, 0);
        }
    }
}

fn run_window_thread() {
    unsafe {
        let scale = current_dpi_scale();
        let pill_w = (PILL_BASE_WIDTH as f32 * scale).round() as i32;
        let pill_h = (PILL_BASE_HEIGHT as f32 * scale).round() as i32;
        let radius = pill_h;
        let font_height = -(14.0 * scale).round() as i32;

        let hinstance = GetModuleHandleW(null());
        let class_name = to_wide("RustDeskRemoteDropSenderPill");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: null_mut(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_ACCEPTFILES,
            class_name.as_ptr(),
            class_name.as_ptr(),
            WS_POPUP,
            0,
            0,
            pill_w,
            pill_h,
            null_mut(),
            null_mut(),
            hinstance,
            null_mut(),
        );
        if hwnd.is_null() {
            log::warn!(
                "Failed to create remote drop sender pill window: {}",
                std::io::Error::last_os_error()
            );
            STARTED.store(false, Ordering::SeqCst);
            return;
        }

        DragAcceptFiles(hwnd, TRUE);
        ChangeWindowMessageFilterEx(hwnd, WM_DROPFILES, MSGFLT_ALLOW, null_mut());
        ChangeWindowMessageFilterEx(hwnd, WM_COPYDATA, MSGFLT_ALLOW, null_mut());
        ChangeWindowMessageFilterEx(hwnd, WM_COPYGLOBALDATA, MSGFLT_ALLOW, null_mut());

        let rgn = CreateRoundRectRgn(0, 0, pill_w + 1, pill_h + 1, radius, radius);
        if !rgn.is_null() {
            SetWindowRgn(hwnd, rgn, TRUE);
        }

        let face = to_wide("Microsoft YaHei UI");
        let font = CreateFontW(
            font_height,
            0,
            0,
            0,
            FW_MEDIUM,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            DEFAULT_PITCH | FF_SWISS,
            face.as_ptr(),
        );
        WATCH_STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.pill_width = pill_w;
            st.pill_height = pill_h;
            st.font = font;
        });

        WINDOW_HWND.store(hwnd as isize, Ordering::SeqCst);
        sync_timer(hwnd, ENABLED.load(Ordering::SeqCst));

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        WINDOW_HWND.store(0, Ordering::SeqCst);
        STARTED.store(false, Ordering::SeqCst);
    }
}

unsafe fn sync_timer(hwnd: HWND, enabled: bool) {
    WATCH_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if enabled {
            if !st.timer_running {
                SetTimer(hwnd, TIMER_ID, TIMER_INTERVAL_MS, None);
                st.timer_running = true;
            }
        } else {
            if st.timer_running {
                KillTimer(hwnd, TIMER_ID);
                st.timer_running = false;
            }
            if st.visible {
                ShowWindow(hwnd, SW_HIDE);
                st.visible = false;
                st.hovered = false;
            }
            st.was_down = false;
            st.press_hwnd = null_mut();
            st.press_root = null_mut();
            st.release_ticks = 0;
        }
    });
}

unsafe fn is_shell_drag_active(
    pill_hwnd: HWND,
    press_pos: POINT,
    cur_pos: POINT,
    press_hwnd: HWND,
    press_root: HWND,
) -> bool {
    if press_hwnd == pill_hwnd || press_root == pill_hwnd {
        return false;
    }

    let mut gti: GUITHREADINFO = zeroed();
    gti.cbSize = size_of::<GUITHREADINFO>() as DWORD;
    if GetGUIThreadInfo(0, &mut gti) != FALSE {
        if (gti.flags
            & (GUI_INMOVESIZE | GUI_INMENUMODE | GUI_SYSTEMMENUMODE | GUI_POPUPMENUMODE))
            != 0
        {
            return false;
        }
        if let Some(cls) = window_class_name(gti.hwndCapture) {
            if is_ole_drag_capture_class(&cls) {
                return true;
            }
        }
    }

    for drag_class in ["SysDragImage", "DragWindow"] {
        let wide = to_wide(drag_class);
        let h = FindWindowW(wide.as_ptr(), null());
        if !h.is_null() && IsWindowVisible(h) != FALSE {
            return true;
        }
    }

    let dx = (cur_pos.x - press_pos.x).abs();
    let dy = (cur_pos.y - press_pos.y).abs();
    if dx < 12 && dy < 12 {
        return false;
    }

    for candidate in [press_hwnd, press_root, GetForegroundWindow()] {
        if candidate.is_null() || candidate == pill_hwnd {
            continue;
        }
        if let Some(cls) = window_class_name(candidate) {
            if is_file_source_window_class(&cls) {
                return true;
            }
        }
    }
    false
}

unsafe fn show_pill_near_bottom_right(hwnd: HWND, pt: POINT, pill_w: i32, pill_h: i32) {
    let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as DWORD;
    let work = if !monitor.is_null() && GetMonitorInfoW(monitor, &mut mi) != FALSE {
        mi.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        }
    };
    let margin = (PILL_BASE_MARGIN as f32 * current_dpi_scale()).round() as i32;
    let x = work.right - pill_w - margin;
    let y = work.bottom - pill_h - margin;
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        x,
        y,
        pill_w,
        pill_h,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    InvalidateRect(hwnd, null(), TRUE);
    UpdateWindow(hwnd);
}

unsafe fn on_timer(hwnd: HWND) {
    if !ENABLED.load(Ordering::SeqCst) {
        sync_timer(hwnd, false);
        return;
    }
    let is_down = is_primary_mouse_down();
    let mut cur_pos: POINT = zeroed();
    GetCursorPos(&mut cur_pos);

    WATCH_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.visible {
            let mut rect: RECT = zeroed();
            let now_hovered =
                GetWindowRect(hwnd, &mut rect) != FALSE && PtInRect(&rect, cur_pos) != FALSE;
            if now_hovered != st.hovered {
                st.hovered = now_hovered;
                InvalidateRect(hwnd, null(), TRUE);
            }
        }
        if is_down {
            st.release_ticks = 0;
            if !st.was_down {
                st.was_down = true;
                st.press_pos = cur_pos;
                st.press_hwnd = WindowFromPoint(cur_pos);
                st.press_root = if !st.press_hwnd.is_null() {
                    GetAncestor(st.press_hwnd, GA_ROOT)
                } else {
                    null_mut()
                };
            } else if !st.visible
                && is_shell_drag_active(hwnd, st.press_pos, cur_pos, st.press_hwnd, st.press_root)
            {
                show_pill_near_bottom_right(hwnd, cur_pos, st.pill_width, st.pill_height);
                st.visible = true;
            }
        } else {
            st.was_down = false;
            st.press_hwnd = null_mut();
            st.press_root = null_mut();
            if st.visible {
                st.release_ticks = st.release_ticks.saturating_add(1);
                if st.release_ticks >= 4 {
                    ShowWindow(hwnd, SW_HIDE);
                    st.visible = false;
                    st.hovered = false;
                    st.release_ticks = 0;
                }
            }
        }
    });
}

unsafe fn on_drop_files(hwnd: HWND, hdrop: HDROP) {
    let count = DragQueryFileW(hdrop, 0xFFFFFFFF, null_mut(), 0);
    let mut paths = Vec::with_capacity(count as usize);
    for i in 0..count {
        let len = DragQueryFileW(hdrop, i, null_mut(), 0);
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let written = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), len + 1);
        if written > 0 {
            let os = OsString::from_wide(&buf[..written as usize]);
            if let Some(s) = os.to_str() {
                paths.push(s.to_string());
            }
        }
    }
    DragFinish(hdrop);
    WATCH_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.visible {
            ShowWindow(hwnd, SW_HIDE);
            st.visible = false;
            st.hovered = false;
            st.release_ticks = 0;
        }
    });
    if !paths.is_empty() {
        crate::ui_cm_interface::send_remote_drop_files(0, paths);
    }
}

unsafe fn on_paint(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rect: RECT = zeroed();
    GetClientRect(hwnd, &mut rect);

    let (font, hovered) = WATCH_STATE.with(|s| {
        let st = s.borrow();
        (st.font, st.hovered)
    });
    let border_width = if hovered { 3 } else { 2 };
    let border_color = if hovered {
        RGB(28, 108, 240)
    } else {
        RGB(47, 124, 246)
    };
    let bg_color = if hovered {
        RGB(238, 246, 255)
    } else {
        RGB(252, 253, 255)
    };

    let bg_brush = CreateSolidBrush(bg_color);
    let border_pen = CreatePen(PS_SOLID as i32, border_width, border_color);
    let old_brush = SelectObject(hdc, bg_brush as HGDIOBJ);
    let old_pen = SelectObject(hdc, border_pen as HGDIOBJ);
    let radius = rect.bottom - rect.top;
    RoundRect(hdc, 1, 1, rect.right - 1, rect.bottom - 1, radius, radius);
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    DeleteObject(bg_brush as HGDIOBJ);
    DeleteObject(border_pen as HGDIOBJ);

    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, RGB(31, 35, 41));
    let old_font = if !font.is_null() {
        SelectObject(hdc, font as HGDIOBJ)
    } else {
        null_mut()
    };
    let text = format!(
        "\u{2197}  {}",
        crate::lang::translate("Drop files here to send to controller".to_string())
    );
    let wide = to_wide(&text);
    DrawTextW(
        hdc,
        wide.as_ptr(),
        -1,
        &mut rect,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE,
    );
    if !old_font.is_null() {
        SelectObject(hdc, old_font);
    }
    EndPaint(hwnd, &ps);
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_SYNC_ENABLED => {
            sync_timer(hwnd, wparam != 0);
            0
        }
        WM_TIMER => {
            if wparam == TIMER_ID {
                on_timer(hwnd);
            }
            0
        }
        WM_DROPFILES => {
            on_drop_files(hwnd, wparam as HDROP);
            0
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            on_paint(hwnd);
            0
        }
        WM_DESTROY => {
            WATCH_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if !st.font.is_null() {
                    DeleteObject(st.font as HGDIOBJ);
                    st.font = null_mut();
                }
            });
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::{is_file_source_window_class, is_ole_drag_capture_class};

    #[test]
    fn recognizes_windows_ole_and_shell_drag_classes() {
        assert!(is_ole_drag_capture_class("CLIPBRDWNDCLASS"));
        assert!(is_ole_drag_capture_class("OleMainThreadWndClass"));
        assert!(!is_ole_drag_capture_class("Notepad"));

        assert!(is_file_source_window_class("CabinetWClass"));
        assert!(is_file_source_window_class("WorkerW"));
        assert!(is_file_source_window_class("SysListView32"));
        assert!(is_file_source_window_class("Microsoft.UI.Content.DesktopChildSiteBridge"));
        assert!(!is_file_source_window_class("FLUTTER_RUNNER_WIN32_WINDOW"));
    }
}
