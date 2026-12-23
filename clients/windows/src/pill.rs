//! Always-on-top status pill for the real Windows client (`--ui`).
//!
//! Layout and hit-testing are OS-neutral and tested on any OS. The Win32
//! window lives behind `cfg(windows)` and runs on its own thread; the
//! session loop only pushes [`UiState`] and drains [`UiAction`]s.

use freefall_client_core::ui::{UiAction, UiBridge, UiState};

/// Axis-aligned rectangle in pill client coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    None,
    TakeControl,
    GiveBack,
    Disconnect,
    Approve,
    Deny,
}

/// Laid-out pill: size, status line, optional summary, and buttons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub width: i32,
    pub height: i32,
    pub title: String,
    pub summary: String,
    pub buttons: Vec<(Hit, Rect, String)>,
}

const MAX_W: i32 = 480;
const PAD: i32 = 12;
const DOT: i32 = 10;
const BTN_H: i32 = 24;
const LINE: i32 = 18;

fn title_of(state: &UiState) -> String {
    if state.confirm.is_some() {
        "Approval needed".into()
    } else if state.in_control {
        "You have control — Esc Esc disconnects".into()
    } else if state.status == "Working" {
        "Working".into()
    } else {
        "Listening".into()
    }
}

fn wrap_summary(summary: &str, max_chars: usize) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in summary.split_whitespace() {
        if cur.is_empty() {
            cur = word.to_string();
        } else if cur.len() + 1 + word.len() <= max_chars {
            cur.push(' ');
            cur.push_str(word);
        } else {
            lines.push(std::mem::take(&mut cur));
            cur = word.to_string();
            if lines.len() == 3 {
                break;
            }
        }
    }
    if lines.len() < 3 && !cur.is_empty() {
        lines.push(cur);
    }
    if summary.split_whitespace().count() > 0 && lines.len() == 3 {
        let joined: String = lines.join(" ");
        if joined.len() < summary.trim().len() {
            if let Some(last) = lines.last_mut() {
                if !last.ends_with('…') {
                    last.push('…');
                }
            }
        }
    }
    lines.join("\n")
}

/// Size and button rects for the current state. Width grows with the title
/// up to [`MAX_W`].
pub fn layout(state: &UiState) -> Layout {
    let title = title_of(state);
    let summary = state
        .confirm
        .as_ref()
        .map(|c| {
            let left = c.seconds_left.max(0.0).ceil() as i32;
            format!("{}\n{left}s", wrap_summary(&c.summary, 52))
        })
        .unwrap_or_default();
    let buttons: Vec<(Hit, &str)> = if state.confirm.is_some() {
        vec![(Hit::Approve, "Approve"), (Hit::Deny, "Deny")]
    } else if state.in_control {
        vec![(Hit::GiveBack, "Give control back"), (Hit::Disconnect, "Disconnect")]
    } else {
        vec![(Hit::TakeControl, "Take control")]
    };
    let btn_w = |label: &str| (label.len() as i32 * 8 + 16).max(72);
    let buttons_w: i32 = buttons.iter().map(|(_, l)| btn_w(l)).sum::<i32>() + 8 * (buttons.len() as i32 - 1).max(0);
    let text_w = (title.len() as i32 * 7 + PAD * 2 + DOT + 8).max(buttons_w + PAD * 2);
    let width = text_w.clamp(220, MAX_W);
    let summary_lines = if summary.is_empty() {
        0
    } else {
        summary.lines().count() as i32
    };
    let height = PAD + LINE + summary_lines * LINE + 8 + BTN_H + PAD;
    let mut x = width - PAD;
    let y = height - PAD - BTN_H;
    let mut placed = Vec::new();
    for (hit, label) in buttons.into_iter().rev() {
        let w = btn_w(label);
        x -= w;
        placed.push((hit, Rect { x, y, w, h: BTN_H }, label.to_string()));
        x -= 8;
    }
    placed.reverse();
    Layout {
        width,
        height,
        title,
        summary,
        buttons: placed,
    }
}

pub fn hit_test(layout: &Layout, x: i32, y: i32) -> Hit {
    for (hit, rect, _) in &layout.buttons {
        if rect.contains(x, y) {
            return *hit;
        }
    }
    Hit::None
}

pub fn action_of(hit: Hit) -> Option<UiAction> {
    match hit {
        Hit::TakeControl => Some(UiAction::TakeControl),
        Hit::GiveBack => Some(UiAction::GiveBack),
        Hit::Disconnect => Some(UiAction::Disconnect),
        Hit::Approve => Some(UiAction::Approve),
        Hit::Deny => Some(UiAction::Deny),
        Hit::None => None,
    }
}

/// Status-dot colour: green Listening, amber Working, blue in control,
/// orange waiting for approval.
pub fn dot_rgb(state: &UiState) -> (u8, u8, u8) {
    if state.confirm.is_some() {
        (230, 140, 40)
    } else if state.in_control {
        (70, 140, 230)
    } else if state.status == "Working" {
        (220, 170, 40)
    } else {
        (70, 180, 90)
    }
}

/// Open the pill. On Windows this starts the window thread; elsewhere it
/// is an error (`--ui` is rejected before this on non-Windows).
pub fn start() -> Result<Box<dyn UiBridge>, String> {
    #[cfg(windows)]
    {
        win::Pill::start().map(|p| Box::new(p) as Box<dyn UiBridge>)
    }
    #[cfg(not(windows))]
    {
        Err("--ui is only for the real Windows client".into())
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DT_LEFT, DT_NOPREFIX, DT_WORDBREAK, DeleteObject, DrawTextW, EndPaint, FillRect,
        HBRUSH, HGDIOBJ, InvalidateRect, PAINTSTRUCT, SetBkMode, SetTextColor, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, GetWindowLongPtrW, HWND_TOPMOST, IDC_ARROW, KillTimer, LoadCursorW, MA_NOACTIVATE, MSG,
        PostMessageW, PostQuitMessage, RegisterClassW, SM_CXSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_SHOWWINDOW,
        SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
        WINDOW_DISPLAY_AFFINITY, WM_CLOSE, WM_DESTROY, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_PAINT, WM_TIMER, WNDCLASSW,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    };
    use windows::core::PCWSTR;

    const TIMER_MS: u32 = 50;
    const CLASS: &str = "FreefallPill";

    struct Shared {
        state: Mutex<UiState>,
        actions: Mutex<Vec<UiAction>>,
        hwnd: Mutex<isize>,
    }

    pub struct Pill {
        shared: Arc<Shared>,
        thread: Option<JoinHandle<()>>,
    }

    impl Pill {
        pub fn start() -> Result<Pill, String> {
            let shared = Arc::new(Shared {
                state: Mutex::new(UiState {
                    status: "Listening".into(),
                    in_control: false,
                    confirm: None,
                }),
                actions: Mutex::new(Vec::new()),
                hwnd: Mutex::new(0),
            });
            let thread_shared = shared.clone();
            let thread = std::thread::Builder::new()
                .name("freefall-pill".into())
                .spawn(move || run_loop(thread_shared))
                .map_err(|e| format!("pill: {e}"))?;
            // Wait until the window exists (or the thread died).
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if *shared.hwnd.lock().unwrap() != 0 {
                    return Ok(Pill {
                        shared,
                        thread: Some(thread),
                    });
                }
                if thread.is_finished() {
                    return Err("pill: window thread exited".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err("pill: window did not start".into())
        }
    }

    impl UiBridge for Pill {
        fn show(&self, state: &UiState) {
            if let Ok(mut g) = self.shared.state.lock() {
                *g = state.clone();
            }
            let hwnd = *self.shared.hwnd.lock().unwrap();
            if hwnd != 0 {
                // SAFETY: hwnd is the pill window; InvalidateRect is thread-safe enough
                // to request a paint. Failures are ignored.
                unsafe {
                    let _ = InvalidateRect(Some(HWND(hwnd as *mut _)), None, true);
                }
            }
        }
        fn actions(&self) -> Vec<UiAction> {
            self.shared
                .actions
                .lock()
                .map(|mut a| std::mem::take(&mut *a))
                .unwrap_or_default()
        }
    }

    impl Drop for Pill {
        fn drop(&mut self) {
            let hwnd = *self.shared.hwnd.lock().unwrap();
            if hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn run_loop(shared: Arc<Shared>) {
        unsafe {
            let class = wide(CLASS);
            let module = GetModuleHandleW(None).ok();
            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wndproc),
                hInstance: module.map(|m| m.into()).unwrap_or_default(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: PCWSTR(class.as_ptr()),
                hbrBackground: HBRUSH::default(),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let state = shared.state.lock().unwrap().clone();
            let lay = layout(&state);
            let screen = GetSystemMetrics(SM_CXSCREEN);
            let x = ((screen - lay.width) / 2).max(0);
            let title = wide("Freefall");
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_POPUP,
                x,
                8,
                lay.width,
                lay.height,
                None,
                None,
                Some(wc.hInstance),
                None,
            );
            let Ok(hwnd) = hwnd else {
                return;
            };
            let boxed = Box::into_raw(Box::new(shared.clone()));
            SetWindowLongPtrW(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                boxed as isize,
            );
            let pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &pref as *const _ as *const core::ffi::c_void,
                std::mem::size_of_val(&pref) as u32,
            );
            let _ = SetWindowDisplayAffinity(hwnd, WINDOW_DISPLAY_AFFINITY(0x11));
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetTimer(Some(hwnd), 1, TIMER_MS, None);
            *shared.hwnd.lock().unwrap() = hwnd.0 as isize;
            let mut msg = MSG::default();
            loop {
                let r = GetMessageW(&mut msg, None, 0, 0).0;
                if r == 0 || r == -1 {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = KillTimer(Some(hwnd), 1);
            let _ = DestroyWindow(hwnd);
            drop(Box::from_raw(boxed));
            *shared.hwnd.lock().unwrap() = 0;
        }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        unsafe {
            let ptr =
                GetWindowLongPtrW(hwnd, windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA) as *mut Arc<Shared>;
            if ptr.is_null() {
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }
            let shared = &*ptr;
            match msg {
                WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
                WM_TIMER => {
                    paint_and_place(hwnd, shared);
                    LRESULT(0)
                }
                WM_PAINT => {
                    paint(hwnd, shared);
                    LRESULT(0)
                }
                WM_LBUTTONUP => {
                    let x = (lparam.0 as u32 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 as u32 >> 16) & 0xFFFF) as i16 as i32;
                    let state = shared.state.lock().unwrap().clone();
                    let lay = layout(&state);
                    if let Some(action) = action_of(hit_test(&lay, x, y)) {
                        if let Ok(mut q) = shared.actions.lock() {
                            q.push(action);
                        }
                    }
                    LRESULT(0)
                }
                WM_CLOSE => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                WM_DESTROY => {
                    PostQuitMessage(0);
                    LRESULT(0)
                }
                _ => DefWindowProcW(hwnd, msg, wparam, lparam),
            }
        }
    }

    fn paint_and_place(hwnd: HWND, shared: &Shared) {
        let state = shared.state.lock().unwrap().clone();
        let lay = layout(&state);
        unsafe {
            let screen = GetSystemMetrics(SM_CXSCREEN);
            let x = ((screen - lay.width) / 2).max(0);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                8,
                lay.width,
                lay.height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
    }

    fn paint(hwnd: HWND, shared: &Shared) {
        let state = shared.state.lock().unwrap().clone();
        let lay = layout(&state);
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let bg = CreateSolidBrush(COLORREF(0x0020_2020));
            let client = RECT {
                left: 0,
                top: 0,
                right: lay.width,
                bottom: lay.height,
            };
            let _ = FillRect(hdc, &client, bg);
            let _ = DeleteObject(HGDIOBJ(bg.0));
            let (r, g, b) = dot_rgb(&state);
            let dot = CreateSolidBrush(COLORREF((b as u32) << 16 | (g as u32) << 8 | r as u32));
            let dot_rc = RECT {
                left: PAD,
                top: PAD + 4,
                right: PAD + DOT,
                bottom: PAD + 4 + DOT,
            };
            let _ = FillRect(hdc, &dot_rc, dot);
            let _ = DeleteObject(HGDIOBJ(dot.0));
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, COLORREF(0x00F0_F0F0));
            let mut title: Vec<u16> = lay.title.encode_utf16().collect();
            let mut title_rc = RECT {
                left: PAD + DOT + 8,
                top: PAD,
                right: lay.width - PAD,
                bottom: PAD + LINE,
            };
            let _ = DrawTextW(hdc, &mut title, &mut title_rc as *mut RECT, DT_LEFT | DT_NOPREFIX);
            if !lay.summary.is_empty() {
                let mut summary: Vec<u16> = lay.summary.encode_utf16().collect();
                let mut sum_rc = RECT {
                    left: PAD,
                    top: PAD + LINE,
                    right: lay.width - PAD,
                    bottom: PAD + LINE + 3 * LINE + LINE,
                };
                let _ = DrawTextW(
                    hdc,
                    &mut summary,
                    &mut sum_rc as *mut RECT,
                    DT_LEFT | DT_NOPREFIX | DT_WORDBREAK,
                );
            }
            for (_, rect, label) in &lay.buttons {
                let btn = CreateSolidBrush(COLORREF(0x0040_4040));
                let rc = RECT {
                    left: rect.x,
                    top: rect.y,
                    right: rect.x + rect.w,
                    bottom: rect.y + rect.h,
                };
                let _ = FillRect(hdc, &rc, btn);
                let _ = DeleteObject(HGDIOBJ(btn.0));
                let mut text: Vec<u16> = label.encode_utf16().collect();
                let mut tr = rc;
                tr.left += 6;
                tr.top += 3;
                let _ = DrawTextW(hdc, &mut text, &mut tr as *mut RECT, DT_LEFT | DT_NOPREFIX);
            }
            let _ = EndPaint(hwnd, &ps);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::ui::UiConfirm;

    fn listening() -> UiState {
        UiState {
            status: "Listening".into(),
            in_control: false,
            confirm: None,
        }
    }

    #[test]
    fn listening_offers_take_control() {
        let lay = layout(&listening());
        assert!(lay.width <= 480);
        assert_eq!(lay.buttons.len(), 1);
        assert_eq!(lay.buttons[0].0, Hit::TakeControl);
        let r = lay.buttons[0].1;
        assert_eq!(hit_test(&lay, r.x + 2, r.y + 2), Hit::TakeControl);
        assert_eq!(hit_test(&lay, 0, 0), Hit::None);
        assert_eq!(dot_rgb(&listening()), (70, 180, 90));
    }

    #[test]
    fn in_control_offers_give_back_and_disconnect() {
        let state = UiState {
            status: "You have control".into(),
            in_control: true,
            confirm: None,
        };
        let lay = layout(&state);
        assert!(lay.title.contains("Esc Esc disconnects"));
        assert_eq!(
            lay.buttons.iter().map(|b| b.0).collect::<Vec<_>>(),
            [Hit::GiveBack, Hit::Disconnect]
        );
        assert_eq!(dot_rgb(&state), (70, 140, 230));
    }

    #[test]
    fn pending_confirm_offers_approve_and_deny() {
        let state = UiState {
            status: "Waiting for approval".into(),
            in_control: false,
            confirm: Some(UiConfirm {
                summary: "Send the message to the team and archive the thread afterwards please".into(),
                seconds_left: 12.2,
            }),
        };
        let lay = layout(&state);
        assert_eq!(lay.title, "Approval needed");
        assert!(lay.summary.contains("13s") || lay.summary.contains("12s"));
        assert!(lay.summary.lines().count() <= 4);
        let approve = lay.buttons.iter().find(|b| b.0 == Hit::Approve).unwrap().1;
        assert_eq!(hit_test(&lay, approve.x + 1, approve.y + 1), Hit::Approve);
        assert_eq!(action_of(Hit::Deny), Some(UiAction::Deny));
        assert_eq!(dot_rgb(&state), (230, 140, 40));
    }

    #[test]
    fn working_uses_the_amber_dot() {
        let state = UiState {
            status: "Working".into(),
            in_control: false,
            confirm: None,
        };
        assert_eq!(layout(&state).title, "Working");
        assert_eq!(dot_rgb(&state), (220, 170, 40));
    }
}
