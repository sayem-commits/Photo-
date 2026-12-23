use crate::worker::{DecodeWorkers, WorkerEvent, WM_DECODE_WAKE};
use photolite::{
    normalize_selection, paths_from_multisz, BoundedLru, Frame, CANVAS_BACKGROUND_RGB,
};
use std::{
    collections::HashSet,
    ffi::c_void,
    fs,
    mem::{size_of, zeroed},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::Arc,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush,
        DeleteDC, DeleteObject, EndPaint, FillRect, FrameRect, HDC, HGDIOBJ, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, InvalidateRect, PAINTSTRUCT, RGBQUAD,
        SRCCOPY, ScreenToClient, StretchDIBits, SetBkMode, SetTextColor, SetBrushOrgEx,
        SetStretchBltMode,
        SelectObject, TextOutW, TRANSPARENT, UpdateWindow, HALFTONE,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{
            ReleaseCapture, SetCapture, VK_ADD, VK_HOME, VK_LEFT, VK_OEM_MINUS, VK_OEM_PLUS,
            VK_RIGHT, VK_SUBTRACT,
        },
        Controls::Dialogs::{
            GetOpenFileNameW, OPENFILENAMEW, OFN_ALLOWMULTISELECT, OFN_EXPLORER,
            OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
        },
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetMessageW,
            GetWindowLongPtrW, LoadCursorW, PostQuitMessage, RegisterClassW, SetWindowLongPtrW,
            SetWindowTextW, ShowWindow, TranslateMessage, WNDCLASSW,
            CREATESTRUCTW, MSG, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA, IDC_ARROW,
            SW_SHOW, WM_CAPTURECHANGED, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
            WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_NCDESTROY, WM_PAINT,
            WM_SIZE, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
        },
    },
};

const TOOLBAR_HEIGHT: i32 = 62;
const STATUS_BAR_HEIGHT: i32 = 42;
const TOOLBAR_BUTTON_HEIGHT: i32 = 38;
const MAX_BACKBUFFER_PIXELS: u64 = 16_000_000;
const MAX_DIRECTORY_NAVIGATION_ITEMS: usize = 10_000;
const CLASS_NAME: &str = "PhotoLite.NativeWindow";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ToolbarAction {
    Open,
    Previous,
    Next,
    ZoomOut,
    ZoomIn,
    Fit,
}

struct ToolbarButton {
    action: ToolbarAction,
    label: &'static str,
    rect: RECT,
}

struct PanDrag {
    start_x: i32,
    start_y: i32,
    pan_x: f32,
    pan_y: f32,
}

struct AppState {
    hwnd: HWND,
    workers: DecodeWorkers,
    cache: BoundedLru,
    files: Vec<PathBuf>,
    index: usize,
    next_job_id: u64,
    active_frame: Option<Arc<Frame>>,
    pending: HashSet<PathBuf>,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    dragging: Option<PanDrag>,
    pressed_toolbar: Option<ToolbarAction>,
    status: String,
}

impl AppState {
    fn new() -> Result<Self, String> {
        Ok(Self {
            hwnd: null_mut(),
            workers: DecodeWorkers::new()?,
            cache: BoundedLru::default(),
            files: Vec::new(),
            index: 0,
            next_job_id: 1,
            active_frame: None,
            pending: HashSet::new(),
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            dragging: None,
            pressed_toolbar: None,
            status: "Press O to open images".to_owned(),
        })
    }

    fn set_window(&mut self, hwnd: HWND) {
        self.hwnd = hwnd;
        self.workers.set_window(hwnd);
    }

    fn open_selection(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut paths = normalize_selection(paths);
        if paths.is_empty() {
            return;
        }
        let (files, index) = if paths.len() == 1 {
            files_for_single_selection(paths.pop().unwrap())
        } else {
            (paths, 0)
        };
        self.files = files;
        self.index = index;
        self.zoom = 1.0;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.dragging = None;
        self.pressed_toolbar = None;
        self.load_current();
    }

    fn load_current(&mut self) {
        self.active_frame = None;
        self.zoom = self.zoom.clamp(0.1, 8.0);
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.dragging = None;
        self.pressed_toolbar = None;
        let Some(path) = self.files.get(self.index).cloned() else {
            self.status = "Press O to open images".to_owned();
            self.update_title();
            self.invalidate();
            return;
        };

        if let Some(frame) = self.cache.get(&path) {
            self.active_frame = Some(frame);
            self.status = "Ready".to_owned();
            self.update_title();
            self.schedule_neighbors();
            self.invalidate();
            return;
        }

        self.status = format!("Opening {}…", file_name(&path));
        self.update_title();
        self.enqueue(path, true);
        self.invalidate();
    }

    fn enqueue(&mut self, path: PathBuf, foreground: bool) {
        if self.pending.contains(&path) || self.cache.get(&path).is_some() {
            return;
        }
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1).max(1);
        self.pending.insert(path.clone());
        if self.workers.request(id, path.clone(), foreground).is_err() {
            self.pending.remove(&path);
            if foreground {
                self.status = "Decoder queue is full; press an arrow key to retry".to_owned();
            }
        }
    }

    fn schedule_neighbors(&mut self) {
        let mut candidates = Vec::with_capacity(2);
        if self.index > 0 {
            candidates.push(self.files[self.index - 1].clone());
        }
        if self.index + 1 < self.files.len() {
            candidates.push(self.files[self.index + 1].clone());
        }
        for path in candidates {
            self.enqueue(path, false);
        }
    }

    fn navigate(&mut self, delta: isize) {
        if self.files.is_empty() {
            return;
        }
        let next = self.index as isize + delta;
        if next < 0 || next >= self.files.len() as isize {
            return;
        }
        self.index = next as usize;
        self.load_current();
    }

    fn is_current_path(&self, path: &Path) -> bool {
        self.files
            .get(self.index)
            .map(|current| current == path)
            .unwrap_or(false)
    }

    fn process_worker_events(&mut self) {
        for event in self.workers.drain() {
            match event {
                WorkerEvent::Preview { id: _, path, frame } => {
                    if self.is_current_path(&path) {
                        self.active_frame = Some(Arc::new(frame));
                        self.clamp_pan();
                        self.status = "Preview ready · preparing tiled fit image".to_owned();
                        self.invalidate();
                    }
                }
                WorkerEvent::Ready { id: _, path, frame } => {
                    self.pending.remove(&path);
                    let frame = Arc::new(frame);
                    self.cache.insert(path.clone(), Arc::clone(&frame));
                    if self.is_current_path(&path) {
                        self.active_frame = Some(frame);
                        self.clamp_pan();
                        self.status = "Ready".to_owned();
                        self.schedule_neighbors();
                        self.invalidate();
                    }
                }
                WorkerEvent::Failed {
                    id: _,
                    path,
                    message,
                } => {
                    self.pending.remove(&path);
                    if self.is_current_path(&path) {
                        self.status = format!("Could not open {}: {message}", file_name(&path));
                        self.active_frame = None;
                        self.invalidate();
                    }
                }
            }
        }
    }

    fn viewport_metrics(&self) -> (i32, i32, i32, i32) {
        if self.hwnd.is_null() {
            return (1, 1, 0, TOOLBAR_HEIGHT);
        }
        let mut client: RECT = unsafe { zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut client) };
        let width = (client.right - client.left).max(1);
        let height = (client.bottom - client.top - TOOLBAR_HEIGHT - STATUS_BAR_HEIGHT).max(1);
        let center_x = client.left + width / 2;
        let center_y = client.top + TOOLBAR_HEIGHT + height / 2;
        (width, height, center_x, center_y)
    }

    fn zoom_by(&mut self, factor: f32) {
        let (_, _, center_x, center_y) = self.viewport_metrics();
        self.zoom_at(factor, center_x, center_y);
    }

    fn zoom_at(&mut self, factor: f32, anchor_x: i32, anchor_y: i32) {
        if self.active_frame.is_none() {
            return;
        }
        let old_zoom = self.zoom;
        let new_zoom = (old_zoom * factor).clamp(0.1, 8.0);
        if (new_zoom - old_zoom).abs() < f32::EPSILON {
            return;
        }
        let (area_width, area_height, center_x, center_y) = self.viewport_metrics();
        let ratio = new_zoom / old_zoom;
        let (anchor_x, anchor_y) = if (0..area_width).contains(&anchor_x)
            && anchor_y >= TOOLBAR_HEIGHT
            && anchor_y < TOOLBAR_HEIGHT + area_height
        {
            (anchor_x as f32, anchor_y as f32)
        } else {
            (center_x as f32, center_y as f32)
        };
        self.pan_x += (anchor_x - center_x as f32 - self.pan_x) * (1.0 - ratio);
        self.pan_y += (anchor_y - center_y as f32 - self.pan_y) * (1.0 - ratio);
        self.zoom = new_zoom;
        if self.zoom <= 1.0 {
            self.pan_x = 0.0;
            self.pan_y = 0.0;
        }
        self.clamp_pan();
        self.invalidate();
    }

    fn clamp_pan(&mut self) {
        let Some(frame) = self.active_frame.as_ref() else {
            self.pan_x = 0.0;
            self.pan_y = 0.0;
            return;
        };
        let (area_width, area_height, _, _) = self.viewport_metrics();
        let fit = (area_width as f32 / frame.width as f32)
            .min(area_height as f32 / frame.height as f32)
            .max(0.001);
        let scaled_width = frame.width as f32 * fit * self.zoom;
        let scaled_height = frame.height as f32 * fit * self.zoom;
        let max_x = ((scaled_width - area_width as f32) / 2.0).max(0.0);
        let max_y = ((scaled_height - area_height as f32) / 2.0).max(0.0);
        self.pan_x = self.pan_x.clamp(-max_x, max_x);
        self.pan_y = self.pan_y.clamp(-max_y, max_y);
    }

    fn begin_pan(&mut self, x: i32, y: i32) -> bool {
        if self.zoom <= 1.0 || self.active_frame.is_none() {
            return false;
        }
        self.dragging = Some(PanDrag {
            start_x: x,
            start_y: y,
            pan_x: self.pan_x,
            pan_y: self.pan_y,
        });
        true
    }

    fn pan_to(&mut self, x: i32, y: i32) {
        let Some(drag) = self.dragging.as_ref() else {
            return;
        };
        self.pan_x = drag.pan_x + (x - drag.start_x) as f32;
        self.pan_y = drag.pan_y + (y - drag.start_y) as f32;
        self.clamp_pan();
        self.invalidate();
    }

    fn end_pan(&mut self) {
        self.dragging = None;
    }

    fn fit_to_window(&mut self) {
        self.zoom = 1.0;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.invalidate();
    }

    fn can_go_previous(&self) -> bool {
        self.index > 0
    }

    fn can_go_next(&self) -> bool {
        self.index + 1 < self.files.len()
    }

    fn handle_toolbar_action(&mut self, action: ToolbarAction, hwnd: HWND) {
        match action {
            ToolbarAction::Open => self.open_selection(open_dialog(hwnd)),
            ToolbarAction::Previous if self.can_go_previous() => self.navigate(-1),
            ToolbarAction::Next if self.can_go_next() => self.navigate(1),
            ToolbarAction::ZoomOut if self.active_frame.is_some() => self.zoom_by(1.0 / 1.2),
            ToolbarAction::ZoomIn if self.active_frame.is_some() => self.zoom_by(1.2),
            ToolbarAction::Fit => self.fit_to_window(),
            _ => {}
        }
    }

    fn update_title(&self) {
        if self.hwnd.is_null() {
            return;
        }
        let title = self
            .files
            .get(self.index)
            .map(|path| format!("{} — PhotoLite Viewer", file_name(path)))
            .unwrap_or_else(|| "PhotoLite Viewer".to_owned());
        let wide = wide_z(&title);
        unsafe {
            SetWindowTextW(self.hwnd, wide.as_ptr());
        }
    }

    fn status_line(&self) -> String {
        if let Some(frame) = &self.active_frame {
            let current = if self.status.starts_with("Preview") {
                "Preview"
            } else {
                "Ready"
            };
            let position = if self.files.is_empty() {
                "0 / 0".to_owned()
            } else {
                format!("{} / {}", self.index + 1, self.files.len())
            };
            format!(
                "{current}  ·  {} × {}  ·  {position}  ·  {:.0}%  |  Scroll to zoom · drag to pan · ←/→ browse · Home fit",
                frame.source_width,
                frame.source_height,
                self.zoom * 100.0
            )
        } else {
            format!("{}  |  Choose a photo with Open or press O", self.status)
        }
    }

    fn invalidate(&self) {
        if !self.hwnd.is_null() {
            unsafe {
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }
}

pub fn run() -> Result<(), String> {
    let class_name = wide_z(CLASS_NAME);
    let window_title = wide_z("PhotoLite Viewer");
    let instance = unsafe { GetModuleHandleW(null()) };
    if instance.is_null() {
        return Err("Could not get the Windows application handle".to_owned());
    }

    let window_class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(window_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: null_mut(),
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name.as_ptr(),
    };
    if unsafe { RegisterClassW(&window_class) } == 0 {
        return Err("Could not register the PhotoLite window class".to_owned());
    }

    let mut app = Box::new(AppState::new()?);
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_title.as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1080,
            760,
            null_mut(),
            null_mut(),
            instance,
            (&mut *app as *mut AppState).cast::<c_void>(),
        )
    };
    if hwnd.is_null() {
        return Err("Could not create the PhotoLite window".to_owned());
    }
    app.set_window(hwnd);

    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);
    }

    let command_line_paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if command_line_paths.is_empty() {
        app.invalidate();
    } else {
        app.open_selection(command_line_paths);
    }

    let mut message: MSG = unsafe { zeroed() };
    loop {
        let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
        if result <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = &*(lparam as *const CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }

    let state_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut AppState;
    match message {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            if !state_ptr.is_null() {
                paint(hwnd, &*state_ptr);
                0
            } else {
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
        }
        WM_SIZE => {
            if !state_ptr.is_null() {
                (*state_ptr).clamp_pan();
            }
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_LBUTTONDOWN if !state_ptr.is_null() => {
            let (x, y) = point_from_lparam(lparam);
            let mut client: RECT = zeroed();
            GetClientRect(hwnd, &mut client);
            let width = client.right - client.left;
            let should_capture = {
                let state = &mut *state_ptr;
                state.pressed_toolbar = toolbar_action_at(width, x, y);
                state.pressed_toolbar.is_some()
                    || (y >= TOOLBAR_HEIGHT
                        && y < client.bottom - STATUS_BAR_HEIGHT
                        && state.begin_pan(x, y))
            };
            if should_capture {
                SetCapture(hwnd);
            }
            0
        }
        WM_LBUTTONUP if !state_ptr.is_null() => {
            let (release_capture, action) = {
                let state = &mut *state_ptr;
                if state.dragging.is_some() {
                    state.end_pan();
                    (true, None)
                } else if let Some(pressed) = state.pressed_toolbar.take() {
                    let (x, y) = point_from_lparam(lparam);
                    let mut client: RECT = zeroed();
                    GetClientRect(hwnd, &mut client);
                    let released = toolbar_action_at(client.right - client.left, x, y);
                    (true, (released == Some(pressed)).then_some(pressed))
                } else {
                    (false, None)
                }
            };
            if release_capture {
                ReleaseCapture();
            }
            if let Some(action) = action {
                (*state_ptr).handle_toolbar_action(action, hwnd);
            }
            0
        }
        WM_KEYDOWN if !state_ptr.is_null() => {
            match wparam as u16 {
                VK_LEFT => (*state_ptr).navigate(-1),
                VK_RIGHT => (*state_ptr).navigate(1),
                value if value == b'O' as u16 => {
                    let paths = open_dialog(hwnd);
                    (*state_ptr).open_selection(paths);
                }
                VK_ADD | VK_OEM_PLUS => (*state_ptr).zoom_by(1.2),
                VK_SUBTRACT | VK_OEM_MINUS => (*state_ptr).zoom_by(1.0 / 1.2),
                VK_HOME => (*state_ptr).fit_to_window(),
                _ => return DefWindowProcW(hwnd, message, wparam, lparam),
            }
            0
        }
        WM_MOUSEMOVE if !state_ptr.is_null() => {
            let state = &mut *state_ptr;
            if state.dragging.is_some() {
                let (x, y) = point_from_lparam(lparam);
                state.pan_to(x, y);
                0
            } else {
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
        }
        WM_CAPTURECHANGED if !state_ptr.is_null() => {
            (*state_ptr).end_pan();
            (*state_ptr).pressed_toolbar = None;
            0
        }
        WM_MOUSEWHEEL if !state_ptr.is_null() => {
            let delta = ((wparam >> 16) as u16) as i16;
            let (screen_x, screen_y) = point_from_lparam(lparam);
            let mut point = POINT {
                x: screen_x,
                y: screen_y,
            };
            ScreenToClient(hwnd, &mut point);
            let state = &mut *state_ptr;
            if delta > 0 {
                state.zoom_at(1.15, point.x, point.y);
            } else if delta < 0 {
                state.zoom_at(1.0 / 1.15, point.x, point.y);
            }
            0
        }
        WM_DECODE_WAKE if !state_ptr.is_null() => {
            (*state_ptr).process_worker_events();
            0
        }
        WM_DESTROY => {
            if !state_ptr.is_null() {
                (*state_ptr).workers.set_window(null_mut());
            }
            PostQuitMessage(0);
            0
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

fn toolbar_buttons(width: i32) -> [ToolbarButton; 6] {
    let top = (TOOLBAR_HEIGHT - TOOLBAR_BUTTON_HEIGHT) / 2;
    let bottom = top + TOOLBAR_BUTTON_HEIGHT;
    if width < 620 {
        [
            ToolbarButton {
                action: ToolbarAction::Open,
                label: "Open",
                rect: RECT { left: 12, top, right: 58, bottom },
            },
            ToolbarButton {
                action: ToolbarAction::Previous,
                label: "‹",
                rect: RECT { left: 64, top, right: 96, bottom },
            },
            ToolbarButton {
                action: ToolbarAction::Next,
                label: "›",
                rect: RECT { left: 102, top, right: 134, bottom },
            },
            ToolbarButton {
                action: ToolbarAction::ZoomOut,
                label: "−",
                rect: RECT { left: width - 134, top, right: width - 102, bottom },
            },
            ToolbarButton {
                action: ToolbarAction::ZoomIn,
                label: "+",
                rect: RECT { left: width - 98, top, right: width - 66, bottom },
            },
            ToolbarButton {
                action: ToolbarAction::Fit,
                label: "Fit",
                rect: RECT { left: width - 60, top, right: width - 12, bottom },
            },
        ]
    } else {
        [
            ToolbarButton {
                action: ToolbarAction::Open,
                label: "Open",
                rect: RECT { left: 16, top, right: 84, bottom },
            },
            ToolbarButton {
                action: ToolbarAction::Previous,
                label: "‹ Previous",
                rect: RECT { left: 92, top, right: 170, bottom },
            },
            ToolbarButton {
                action: ToolbarAction::Next,
                label: "Next ›",
                rect: RECT { left: 178, top, right: 250, bottom },
            },
            ToolbarButton {
                action: ToolbarAction::ZoomOut,
                label: "−",
                rect: RECT { left: width - 218, top, right: width - 182, bottom },
            },
            ToolbarButton {
                action: ToolbarAction::ZoomIn,
                label: "+",
                rect: RECT { left: width - 120, top, right: width - 84, bottom },
            },
            ToolbarButton {
                action: ToolbarAction::Fit,
                label: "Fit",
                rect: RECT { left: width - 76, top, right: width - 16, bottom },
            },
        ]
    }
}

fn toolbar_zoom_label_rect(width: i32) -> RECT {
    let top = (TOOLBAR_HEIGHT - TOOLBAR_BUTTON_HEIGHT) / 2;
    RECT {
        left: width - 178,
        top,
        right: width - 126,
        bottom: top + TOOLBAR_BUTTON_HEIGHT,
    }
}

fn toolbar_action_at(width: i32, x: i32, y: i32) -> Option<ToolbarAction> {
    if !(0..TOOLBAR_HEIGHT).contains(&y) {
        return None;
    }
    toolbar_buttons(width)
        .into_iter()
        .find(|button| {
            x >= button.rect.left
                && x < button.rect.right
                && y >= button.rect.top
                && y < button.rect.bottom
        })
        .map(|button| button.action)
}

fn files_for_single_selection(selected: PathBuf) -> (Vec<PathBuf>, usize) {
    let mut files = Vec::new();
    if let Some(parent) = selected.parent() {
        if let Ok(entries) = fs::read_dir(parent) {
            for entry in entries.flatten() {
                if files.len() >= MAX_DIRECTORY_NAVIGATION_ITEMS {
                    break;
                }
                if !entry.file_type().map(|kind| kind.is_file()).unwrap_or(false) {
                    continue;
                }
                let path = entry.path();
                if is_supported_image(&path) {
                    files.push(path);
                }
            }
        }
    }
    if !files.iter().any(|path| path == &selected) {
        files.push(selected.clone());
    }
    files.sort_by(|left, right| {
        let left_name = left
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let right_name = right
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        left_name.cmp(&right_name).then_with(|| left.cmp(right))
    });
    let index = files.iter().position(|path| path == &selected).unwrap_or(0);
    (files, index)
}

fn is_supported_image(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|value| value.to_str()) else {
        return false;
    };
    if ["jpg", "jpeg", "png", "webp", "bmp", "qoi"]
        .iter()
        .any(|item| extension.eq_ignore_ascii_case(item))
    {
        return true;
    }
    #[cfg(feature = "avif")]
    if extension.eq_ignore_ascii_case("avif") {
        return true;
    }
    #[cfg(feature = "heic")]
    if extension.eq_ignore_ascii_case("heic") || extension.eq_ignore_ascii_case("heif") {
        return true;
    }
    #[cfg(feature = "raw")]
    if [
        "3fr", "arw", "cr2", "cr3", "dcr", "dng", "erf", "fff", "iiq", "kdc", "mef",
        "mos", "mrw", "nef", "nrw", "orf", "pef", "raf", "raw", "rw2", "srw", "x3f",
    ]
    .iter()
    .any(|item| extension.eq_ignore_ascii_case(item))
    {
        return true;
    }
    false
}

fn point_from_lparam(value: LPARAM) -> (i32, i32) {
    let packed = value as u32;
    let x = (packed as u16) as i16 as i32;
    let y = ((packed >> 16) as u16) as i16 as i32;
    (x, y)
}

fn open_dialog(hwnd: HWND) -> Vec<PathBuf> {
    #[allow(unused_mut)]
    let mut patterns = vec![
        "*.jpg", "*.jpeg", "*.png", "*.webp", "*.bmp", "*.qoi",
    ];
    #[cfg(feature = "avif")]
    patterns.push("*.avif");
    #[cfg(feature = "heic")]
    {
        patterns.push("*.heic");
        patterns.push("*.heif");
    }
    #[cfg(feature = "raw")]
    {
        patterns.extend([
            "*.3fr", "*.arw", "*.cr2", "*.cr3", "*.dcr", "*.dng", "*.erf", "*.fff",
            "*.iiq", "*.kdc", "*.mef", "*.mos", "*.mrw", "*.nef", "*.nrw", "*.orf",
            "*.pef", "*.raf", "*.raw", "*.rw2", "*.srw", "*.x3f",
        ]);
    }
    let pattern = patterns.join(";");
    let filter_text = format!("PhotoLite images\0{pattern}\0All files\0*.*\0\0");
    let filter: Vec<u16> = filter_text.encode_utf16().collect();
    let title = wide_z("Open photo or photos");
    let mut file_buffer = vec![0u16; 65_536];

    let mut dialog: OPENFILENAMEW = unsafe { zeroed() };
    dialog.lStructSize = size_of::<OPENFILENAMEW>() as u32;
    dialog.hwndOwner = hwnd;
    dialog.lpstrFilter = filter.as_ptr();
    dialog.nFilterIndex = 1;
    dialog.lpstrFile = file_buffer.as_mut_ptr();
    dialog.nMaxFile = file_buffer.len() as u32;
    dialog.lpstrTitle = title.as_ptr();
    dialog.Flags = OFN_EXPLORER
        | OFN_ALLOWMULTISELECT
        | OFN_FILEMUSTEXIST
        | OFN_PATHMUSTEXIST
        | OFN_NOCHANGEDIR
        | OFN_HIDEREADONLY;

    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        return Vec::new();
    }
    paths_from_multisz(&file_buffer)
}

unsafe fn paint(hwnd: HWND, app: &AppState) {
    let mut paint: PAINTSTRUCT = zeroed();
    let dc = BeginPaint(hwnd, &mut paint);
    let mut client: RECT = zeroed();
    if !dc.is_null() {
        GetClientRect(hwnd, &mut client);
    }

    if !dc.is_null() {
        let width = client.right - client.left;
        let height = client.bottom - client.top;
        let pixel_count = u64::try_from(width.max(0)).unwrap_or(0)
            * u64::try_from(height.max(0)).unwrap_or(0);

        if width > 0 && height > 0 && pixel_count <= MAX_BACKBUFFER_PIXELS {
            let memory_dc = CreateCompatibleDC(dc);
            if !memory_dc.is_null() {
                let bitmap = CreateCompatibleBitmap(dc, width, height);
                if !bitmap.is_null() {
                    let previous = SelectObject(memory_dc, bitmap as HGDIOBJ);
                    if !previous.is_null() && previous as isize != -1 {
                        paint_scene(memory_dc, app, &client);
                        let copied = BitBlt(dc, 0, 0, width, height, memory_dc, 0, 0, SRCCOPY);
                        SelectObject(memory_dc, previous);
                        DeleteObject(bitmap as HGDIOBJ);
                        if copied != 0 {
                            DeleteDC(memory_dc);
                            EndPaint(hwnd, &paint);
                            return;
                        }
                    } else {
                        DeleteObject(bitmap as HGDIOBJ);
                    }
                }
                DeleteDC(memory_dc);
            }
        }

        paint_scene(dc, app, &client);
    }
    EndPaint(hwnd, &paint);
}

unsafe fn paint_scene(dc: HDC, app: &AppState, client: &RECT) {
    fill_rect(
        dc,
        client,
        rgb(
            CANVAS_BACKGROUND_RGB[0],
            CANVAS_BACKGROUND_RGB[1],
            CANVAS_BACKGROUND_RGB[2],
        ),
    );
    SetBkMode(dc, TRANSPARENT as i32);
    draw_toolbar(dc, app, client.right - client.left);

    let area_width = (client.right - client.left).max(1);
    let area_height =
        (client.bottom - client.top - TOOLBAR_HEIGHT - STATUS_BAR_HEIGHT).max(1);
    let area_top = client.top + TOOLBAR_HEIGHT;
    if let Some(frame) = &app.active_frame {
        draw_frame(
            dc,
            frame,
            app.zoom,
            app.pan_x,
            app.pan_y,
            client.left,
            area_top,
            area_width,
            area_height,
        );
    } else {
        let hint = if app.status == "Press O to open images" {
            "Choose a photo with Open or press O"
        } else {
            app.status.as_str()
        };
        SetTextColor(dc, rgb(205, 209, 220));
        draw_centered_text(dc, hint, client.left, area_top, area_width, area_height);
    }

    let status_rect = RECT {
        left: client.left,
        top: client.bottom - STATUS_BAR_HEIGHT,
        right: client.right,
        bottom: client.bottom,
    };
    fill_rect(dc, &status_rect, rgb(37, 40, 48));
    SetTextColor(dc, rgb(226, 229, 236));
    draw_text(dc, client.left + 14, client.bottom - 27, &app.status_line());
}

unsafe fn draw_toolbar(dc: HDC, app: &AppState, width: i32) {
    let toolbar = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: TOOLBAR_HEIGHT,
    };
    fill_rect(dc, &toolbar, rgb(29, 32, 39));

    for button in toolbar_buttons(width) {
        let enabled = match button.action {
            ToolbarAction::Open => true,
            ToolbarAction::Previous => app.can_go_previous(),
            ToolbarAction::Next => app.can_go_next(),
            ToolbarAction::ZoomOut | ToolbarAction::ZoomIn | ToolbarAction::Fit => {
                app.active_frame.is_some()
            }
        };
        let is_primary = matches!(button.action, ToolbarAction::Open);
        let fill = if !enabled {
            rgb(38, 41, 48)
        } else if is_primary {
            rgb(46, 105, 190)
        } else {
            rgb(47, 51, 60)
        };
        let border = if !enabled {
            rgb(45, 48, 55)
        } else if is_primary {
            rgb(68, 129, 208)
        } else {
            rgb(68, 73, 84)
        };
        let text = if enabled {
            rgb(240, 242, 246)
        } else {
            rgb(126, 130, 139)
        };
        draw_button(dc, &button.rect, button.label, fill, border, text);
    }

    if width >= 620 {
        let zoom_label = format!("{:.0}%", app.zoom * 100.0);
        let zoom_rect = toolbar_zoom_label_rect(width);
        SetTextColor(dc, rgb(219, 223, 232));
        draw_centered_text(
            dc,
            &zoom_label,
            zoom_rect.left,
            zoom_rect.top,
            zoom_rect.right - zoom_rect.left,
            zoom_rect.bottom - zoom_rect.top,
        );
    }

    let (title_left, title_right) = if width < 620 {
        (142, width - 140)
    } else {
        (266, width - 226)
    };
    if title_right > title_left {
        let title = app
            .files
            .get(app.index)
            .map(|path| file_name(path))
            .unwrap_or_else(|| "PhotoLite".to_owned());
        let max_chars = ((title_right - title_left) / 8).max(0) as usize;
        let title = truncate_text(&title, max_chars);
        SetTextColor(dc, rgb(231, 234, 240));
        draw_centered_text(
            dc,
            &title,
            title_left,
            0,
            title_right - title_left,
            TOOLBAR_HEIGHT,
        );
    }
}

unsafe fn draw_button(
    dc: HDC,
    rect: &RECT,
    label: &str,
    fill: u32,
    border_color: u32,
    text_color: u32,
) {
    fill_rect(dc, rect, fill);
    let border = CreateSolidBrush(border_color);
    if !border.is_null() {
        FrameRect(dc, rect, border);
        DeleteObject(border as HGDIOBJ);
    }
    SetTextColor(dc, text_color);
    draw_centered_text(
        dc,
        label,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    );
}

unsafe fn draw_frame(
    dc: HDC,
    frame: &Frame,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    area_left: i32,
    area_top: i32,
    area_width: i32,
    area_height: i32,
) {
    if frame.width == 0 || frame.height == 0 {
        return;
    }
    let fit = (area_width as f32 / frame.width as f32)
        .min(area_height as f32 / frame.height as f32)
        .max(0.001);
    let scale = fit * zoom;
    let draw_width = (frame.width as f32 * scale).round().max(1.0) as i32;
    let draw_height = (frame.height as f32 * scale).round().max(1.0) as i32;
    let max_pan_x = ((draw_width - area_width).max(0) as f32) / 2.0;
    let max_pan_y = ((draw_height - area_height).max(0) as f32) / 2.0;
    let pan_x = pan_x.clamp(-max_pan_x, max_pan_x).round() as i32;
    let pan_y = pan_y.clamp(-max_pan_y, max_pan_y).round() as i32;
    let image_left = area_left + (area_width - draw_width) / 2 + pan_x;
    let image_top = area_top + (area_height - draw_height) / 2 + pan_y;

    // Use high-quality GDI resampling so fitting or zooming does not leave photos jagged.
    SetStretchBltMode(dc, HALFTONE);
    SetBrushOrgEx(dc, 0, 0, null_mut());

    for tile in &frame.tiles {
        let left = image_left + (tile.x as f32 * scale).floor() as i32;
        let top = image_top + (tile.y as f32 * scale).floor() as i32;
        let right = image_left + ((tile.x + tile.width) as f32 * scale).ceil() as i32;
        let bottom = image_top + ((tile.y + tile.height) as f32 * scale).ceil() as i32;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: tile.width as i32,
                biHeight: -(tile.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: tile.pixels.len() as u32,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD {
                rgbBlue: 0,
                rgbGreen: 0,
                rgbRed: 0,
                rgbReserved: 0,
            }],
        };
        StretchDIBits(
            dc,
            left,
            top,
            (right - left).max(1),
            (bottom - top).max(1),
            0,
            0,
            tile.width as i32,
            tile.height as i32,
            tile.pixels.as_ptr().cast::<c_void>(),
            &info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}

unsafe fn draw_centered_text(
    dc: HDC,
    text: &str,
    left: i32,
    top: i32,
    width: i32,
    height: i32,
) {
    let char_count = text.encode_utf16().count() as i32;
    let x = left + ((width - char_count * 8) / 2).max(12);
    let y = top + height / 2 - 8;
    draw_text(dc, x, y, text);
}

unsafe fn draw_text(dc: HDC, x: i32, y: i32, text: &str) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    if !wide.is_empty() {
        TextOutW(dc, x, y, wide.as_ptr(), wide.len() as i32);
    }
}

unsafe fn fill_rect(dc: HDC, rect: &RECT, color: u32) {
    let brush = CreateSolidBrush(color);
    if !brush.is_null() {
        FillRect(dc, rect, brush);
        DeleteObject(brush as HGDIOBJ);
    }
}

const fn rgb(red: u8, green: u8, blue: u8) -> u32 {
    red as u32 | ((green as u32) << 8) | ((blue as u32) << 16)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

fn truncate_text(value: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if value.chars().count() <= max_chars {
        return value.to_owned();
    }
    let mut truncated: String = value.chars().take(max_chars.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}

fn wide_z(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn single_photo_opens_folder_neighbors_in_sorted_supported_order() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "photolite-navigation-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();

        let first = directory.join("01-first.JPG");
        let selected = directory.join("02-selected.png");
        fs::write(&first, b"placeholder").unwrap();
        fs::write(&selected, b"placeholder").unwrap();
        fs::write(directory.join("notes.txt"), b"not an image").unwrap();

        let (files, index) = files_for_single_selection(selected.clone());
        assert_eq!(files, vec![first, selected]);
        assert_eq!(index, 1);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn toolbar_buttons_hit_test_in_wide_and_compact_layouts() {
        for width in [1080, 480] {
            let button = toolbar_buttons(width)
                .into_iter()
                .find(|button| button.action == ToolbarAction::Next)
                .unwrap();
            let x = (button.rect.left + button.rect.right) / 2;
            let y = (button.rect.top + button.rect.bottom) / 2;
            assert_eq!(toolbar_action_at(width, x, y), Some(ToolbarAction::Next));
        }
        assert_eq!(toolbar_action_at(1080, 300, TOOLBAR_HEIGHT), None);
    }
}
