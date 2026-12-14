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
            CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush, DeleteObject, RoundRect,
            SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
            DEFAULT_CHARSET, DEFAULT_PITCH, FF_SWISS, FW_MEDIUM, OUT_DEFAULT_PRECIS, PS_SOLID, RGB,
            TRANSPARENT,
        },
        winuser::{
            BeginPaint, ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW,
            DispatchMessageW, DrawTextW, EndPaint, FindWindowW, GetAsyncKeyState, GetClassNameW,
            GetClientRect, GetCursorPos, GetForegroundWindow, GetMessageW, GetMonitorInfoW,
            InvalidateRect, KillTimer, LoadCursorW, MonitorFromPoint, PostMessageW, RegisterClassW,
            SetTimer, SetWindowPos, SetWindowRgn, ShowWindow, TranslateMessage, CS_HREDRAW,
            CS_VREDRAW, DT_CENTER, DT_SINGLELINE, DT_VCENTER, HWND_TOPMOST, IDC_ARROW, MONITORINFO,
            MONITOR_DEFAULTTONEAREST, MSG, PAINTSTRUCT, SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE,
            VK_LBUTTON, WM_DESTROY, WM_DROPFILES, WM_ERASEBKGND, WM_PAINT, WM_TIMER, WM_USER,
            WNDCLASSW, WS_EX_ACCEPTFILES, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_POPUP,
        },
    },
};

const PILL_WIDTH: i32 = 312;
const PILL_HEIGHT: i32 = 46;
const PILL_MARGIN: i32 = 24;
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
    was_down: bool,
    press_pos: POINT,
    release_ticks: u8,
    font: HFONT,
}

impl DragWatchState {
    fn new() -> Self {
        Self {
            timer_running: false,
            visible: false,
            was_down: false,
            press_pos: POINT { x: 0, y: 0 },
            release_ticks: 0,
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
            PILL_WIDTH,
            PILL_HEIGHT,
            null_mut(),
            null_mut(),
            hinstance,
            null_mut(),
        );
        if hwnd.is_null() {
            STARTED.store(false, Ordering::SeqCst);
            return;
        }

        DragAcceptFiles(hwnd, TRUE);
        ChangeWindowMessageFilterEx(hwnd, WM_DROPFILES, MSGFLT_ALLOW, null_mut());
        ChangeWindowMessageFilterEx(hwnd, WM_COPYGLOBALDATA, MSGFLT_ALLOW, null_mut());

        let rgn = CreateRoundRectRgn(0, 0, PILL_WIDTH + 1, PILL_HEIGHT + 1, 22, 22);
        if !rgn.is_null() {
            SetWindowRgn(hwnd, rgn, TRUE);
        }

        let face = to_wide("Microsoft YaHei UI");
        let font = CreateFontW(
            -14,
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
            s.borrow_mut().font = font;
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
            }
            st.was_down = false;
            st.release_ticks = 0;
        }
    });
}

unsafe fn is_shell_drag_active(press_pos: POINT, cur_pos: POINT) -> bool {
    let sys_drag_class = to_wide("SysDragImage");
    if !FindWindowW(sys_drag_class.as_ptr(), null()).is_null() {
        return true;
    }
    let dx = (cur_pos.x - press_pos.x).abs();
    let dy = (cur_pos.y - press_pos.y).abs();
    if dx < 16 && dy < 16 {
        return false;
    }
    let fg = GetForegroundWindow();
    if fg.is_null() {
        return false;
    }
    let mut buf = [0u16; 64];
    let len = GetClassNameW(fg, buf.as_mut_ptr() as _, buf.len() as i32);
    if len <= 0 {
        return false;
    }
    let cls = String::from_utf16_lossy(&buf[..len as usize]);
    matches!(
        cls.as_str(),
        "CabinetWClass" | "ExploreWClass" | "Progman" | "WorkerW"
    )
}

unsafe fn show_pill_near_bottom_right(hwnd: HWND, pt: POINT) {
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
    let x = work.right - PILL_WIDTH - PILL_MARGIN;
    let y = work.bottom - PILL_HEIGHT - PILL_MARGIN;
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        x,
        y,
        PILL_WIDTH,
        PILL_HEIGHT,
        SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
    InvalidateRect(hwnd, null(), TRUE);
}

unsafe fn on_timer(hwnd: HWND) {
    if !ENABLED.load(Ordering::SeqCst) {
        sync_timer(hwnd, false);
        return;
    }
    let is_down = (GetAsyncKeyState(VK_LBUTTON) as u16 & 0x8000) != 0;
    let mut cur_pos: POINT = zeroed();
    GetCursorPos(&mut cur_pos);

    WATCH_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if is_down {
            st.release_ticks = 0;
            if !st.was_down {
                st.was_down = true;
                st.press_pos = cur_pos;
            } else if !st.visible && is_shell_drag_active(st.press_pos, cur_pos) {
                show_pill_near_bottom_right(hwnd, cur_pos);
                st.visible = true;
            }
        } else {
            st.was_down = false;
            if st.visible {
                st.release_ticks = st.release_ticks.saturating_add(1);
                if st.release_ticks >= 3 {
                    ShowWindow(hwnd, SW_HIDE);
                    st.visible = false;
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

    let bg_brush = CreateSolidBrush(RGB(252, 253, 255));
    let border_pen = CreatePen(PS_SOLID as i32, 2, RGB(47, 124, 246));
    let old_brush = SelectObject(hdc, bg_brush as HGDIOBJ);
    let old_pen = SelectObject(hdc, border_pen as HGDIOBJ);
    RoundRect(hdc, 1, 1, rect.right - 1, rect.bottom - 1, 22, 22);
    SelectObject(hdc, old_brush);
    SelectObject(hdc, old_pen);
    DeleteObject(bg_brush as HGDIOBJ);
    DeleteObject(border_pen as HGDIOBJ);

    SetBkMode(hdc, TRANSPARENT as i32);
    SetTextColor(hdc, RGB(31, 35, 41));
    let font = WATCH_STATE.with(|s| s.borrow().font);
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
