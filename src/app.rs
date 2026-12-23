use crate::worker::{DecodeWorkers, WorkerEvent, WM_DECODE_WAKE};
use photolite::{
    normalize_selection, paths_from_multisz, BoundedLru, Frame, CANVAS_BACKGROUND_RGB,
};
use std::{
    collections::HashSet,
    ffi::c_void,
    mem::{size_of, zeroed},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::Arc,
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{
        BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, HDC, HGDIOBJ,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, InvalidateRect, PAINTSTRUCT,
        RGBQUAD, SRCCOPY, StretchDIBits, SetBkMode, SetTextColor, SetBrushOrgEx,
        SetStretchBltMode, TextOutW, TRANSPARENT, UpdateWindow, HALFTONE,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        Input::KeyboardAndMouse::{VK_ADD, VK_HOME, VK_LEFT, VK_OEM_MINUS, VK_OEM_PLUS, VK_RIGHT, VK_SUBTRACT},
        Controls::Dialogs::{
            GetOpenFileNameW, OPENFILENAMEW, OFN_ALLOWMULTISELECT, OFN_EXPLORER,
            OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
        },
        WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetMessageW,
            GetWindowLongPtrW, LoadCursorW, PostQuitMessage, RegisterClassW, SetWindowLongPtrW,
            SetWindowTextW, ShowWindow, TranslateMessage,
            WNDCLASSW, CREATESTRUCTW, MSG, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA,
            IDC_ARROW, SW_SHOW, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_MOUSEWHEEL,
            WM_NCCREATE, WM_NCDESTROY, WM_PAINT, WM_SIZE, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
        },
    },
};

const STATUS_BAR_HEIGHT: i32 = 42;
const CLASS_NAME: &str = "PhotoLite.NativeWindow";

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
            status: "Press O to open images".to_owned(),
        })
    }

    fn set_window(&mut self, hwnd: HWND) {
        self.hwnd = hwnd;
        self.workers.set_window(hwnd);
    }

    fn open_selection(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let paths = normalize_selection(paths);
        if paths.is_empty() {
            return;
        }
        self.files = paths;
        self.index = 0;
        self.zoom = 1.0;
        self.load_current();
    }

    fn load_current(&mut self) {
        self.active_frame = None;
        self.zoom = self.zoom.clamp(0.1, 8.0);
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
        if self.files.len() < 2 {
            return;
        }
        let count = self.files.len();
        let candidates = [
            self.files[(self.index + 1) % count].clone(),
            self.files[(self.index + count - 1) % count].clone(),
        ];
        for path in candidates {
            if self.is_current_path(&path) {
                continue;
            }
            self.enqueue(path, false);
        }
    }

    fn navigate(&mut self, delta: isize) {
        if self.files.is_empty() {
            return;
        }
        let count = self.files.len() as isize;
        self.index = (self.index as isize + delta).rem_euclid(count) as usize;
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

    fn zoom_by(&mut self, factor: f32) {
        self.zoom = (self.zoom * factor).clamp(0.1, 8.0);
        self.invalidate();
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
                "{current}  ·  {} × {}  ·  {position}  ·  {:.0}%  |  ←/→ browse   +/− zoom   O open   Home fit",
                frame.source_width,
                frame.source_height,
                self.zoom * 100.0
            )
        } else {
            format!(
                "{}  |  ←/→ browse   +/− zoom   O open",
                self.status
            )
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
            InvalidateRect(hwnd, null(), 0);
            0
        }
        WM_KEYDOWN if !state_ptr.is_null() => {
            let state = &mut *state_ptr;
            match wparam as u16 {
                VK_LEFT => state.navigate(-1),
                VK_RIGHT => state.navigate(1),
                value if value == b'O' as u16 => {
                    let paths = open_dialog(hwnd);
                    state.open_selection(paths);
                }
                VK_ADD | VK_OEM_PLUS => state.zoom_by(1.2),
                VK_SUBTRACT | VK_OEM_MINUS => state.zoom_by(1.0 / 1.2),
                VK_HOME => {
                    state.zoom = 1.0;
                    state.invalidate();
                }
                _ => return DefWindowProcW(hwnd, message, wparam, lparam),
            }
            0
        }
        WM_MOUSEWHEEL if !state_ptr.is_null() => {
            let delta = ((wparam >> 16) as u16) as i16;
            let state = &mut *state_ptr;
            if delta > 0 {
                state.zoom_by(1.15);
            } else if delta < 0 {
                state.zoom_by(1.0 / 1.15);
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

fn open_dialog(hwnd: HWND) -> Vec<PathBuf> {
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
    if dc.is_null() {
        return;
    }
    let mut client: RECT = zeroed();
    GetClientRect(hwnd, &mut client);
    fill_rect(
        dc,
        &client,
        rgb(
            CANVAS_BACKGROUND_RGB[0],
            CANVAS_BACKGROUND_RGB[1],
            CANVAS_BACKGROUND_RGB[2],
        ),
    );
    SetBkMode(dc, TRANSPARENT as i32);

    let area_width = (client.right - client.left).max(1);
    let area_height = (client.bottom - client.top - STATUS_BAR_HEIGHT).max(1);
    if let Some(frame) = &app.active_frame {
        draw_frame(dc, frame, app.zoom, client.left, client.top, area_width, area_height);
    } else {
        let hint = if app.status == "Press O to open images" {
            "Press O or choose a photo in the Open dialog"
        } else {
            app.status.as_str()
        };
        SetTextColor(dc, rgb(205, 209, 220));
        draw_centered_text(dc, hint, client.left, client.top, area_width, area_height);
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
    EndPaint(hwnd, &paint);
}

unsafe fn draw_frame(
    dc: HDC,
    frame: &Frame,
    zoom: f32,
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
    let image_left = area_left + (area_width - draw_width) / 2;
    let image_top = area_top + (area_height - draw_height) / 2;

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

fn wide_z(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
