//! APIs do Windows declaradas à mão (sem o crate `windows`: compilação leve e binário estável).
//! Só o que a DLL usa.

#![allow(non_camel_case_types, non_snake_case, dead_code, clippy::upper_case_acronyms)]

use core::ffi::c_void;

pub type Handle = *mut c_void;
pub type Hwnd = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RECT {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct POINT {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SIZE {
    pub cx: i32,
    pub cy: i32,
}

#[repr(C)]
pub struct CWPRETSTRUCT {
    pub lResult: isize,
    pub lParam: isize,
    pub wParam: usize,
    pub message: u32,
    pub hwnd: Hwnd,
}

#[repr(C)]
pub struct WINDOWPOS {
    pub hwnd: Hwnd,
    pub hwndInsertAfter: Hwnd,
    pub x: i32,
    pub y: i32,
    pub cx: i32,
    pub cy: i32,
    pub flags: u32,
}

#[repr(C)]
pub struct MINMAXINFO {
    pub ptReserved: POINT,
    pub ptMaxSize: POINT,
    pub ptMaxPosition: POINT,
    pub ptMinTrackSize: POINT,
    pub ptMaxTrackSize: POINT,
}

#[repr(C)]
#[derive(Default)]
pub struct MONITORINFO {
    pub cbSize: u32,
    pub rcMonitor: RECT,
    pub rcWork: RECT,
    pub dwFlags: u32,
}

#[repr(C)]
pub struct MENUBARINFO {
    pub cbSize: u32,
    pub rcBar: RECT,
    pub hMenu: Handle,
    pub hwndMenu: Hwnd,
    pub flags: u32,
}

#[repr(C)]
pub struct WNDCLASSEXW {
    pub cbSize: u32,
    pub style: u32,
    pub lpfnWndProc: WndProc,
    pub cbClsExtra: i32,
    pub cbWndExtra: i32,
    pub hInstance: Handle,
    pub hIcon: Handle,
    pub hCursor: Handle,
    pub hbrBackground: Handle,
    pub lpszMenuName: *const u16,
    pub lpszClassName: *const u16,
    pub hIconSm: Handle,
}

#[repr(C)]
pub struct BITMAPINFOHEADER {
    pub biSize: u32,
    pub biWidth: i32,
    pub biHeight: i32,
    pub biPlanes: u16,
    pub biBitCount: u16,
    pub biCompression: u32,
    pub biSizeImage: u32,
    pub biXPelsPerMeter: i32,
    pub biYPelsPerMeter: i32,
    pub biClrUsed: u32,
    pub biClrImportant: u32,
}

#[repr(C)]
pub struct BITMAPINFO {
    pub bmiHeader: BITMAPINFOHEADER,
    pub bmiColors: [u32; 1],
}

#[repr(C)]
pub struct BLENDFUNCTION {
    pub BlendOp: u8,
    pub BlendFlags: u8,
    pub SourceConstantAlpha: u8,
    pub AlphaFormat: u8,
}

#[repr(C)]
pub struct TRACKMOUSEEVENT {
    pub cbSize: u32,
    pub dwFlags: u32,
    pub hwndTrack: Hwnd,
    pub dwHoverTime: u32,
}

#[repr(C)]
pub struct STYLESTRUCT {
    pub styleOld: u32,
    pub styleNew: u32,
}

#[repr(C)]
pub struct WTA_OPTIONS {
    pub dwFlags: u32,
    pub dwMask: u32,
}

#[repr(C)]
pub struct MSG {
    pub hwnd: Hwnd,
    pub message: u32,
    pub wParam: usize,
    pub lParam: isize,
    pub time: u32,
    pub pt: POINT,
    pub lPrivate: u32,
}

pub type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;
pub type HookProc = unsafe extern "system" fn(i32, usize, isize) -> isize;
pub type SubclassProc = unsafe extern "system" fn(Hwnd, u32, usize, isize, usize, usize) -> isize;
pub type EnumProc = unsafe extern "system" fn(Hwnd, isize) -> i32;
pub type ThreadProc = unsafe extern "system" fn(*mut c_void) -> u32;

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn GetModuleFileNameW(module: Handle, buf: *mut u16, len: u32) -> u32;
    pub fn GetModuleHandleW(name: *const u16) -> Handle;
    pub fn GetModuleHandleExW(flags: u32, name: *const u16, out: *mut Handle) -> i32;
    pub fn DisableThreadLibraryCalls(module: Handle) -> i32;
    pub fn TlsAlloc() -> u32;
    pub fn TlsGetValue(index: u32) -> *mut c_void;
    pub fn TlsSetValue(index: u32, value: *mut c_void) -> i32;
    pub fn GetTickCount() -> u32;
    pub fn GetCurrentThreadId() -> u32;
    pub fn GetCurrentThread() -> Handle;
    pub fn GetCurrentProcessId() -> u32;
    pub fn GetProcessHeap() -> Handle;
    pub fn HeapAlloc(heap: Handle, flags: u32, bytes: usize) -> *mut c_void;
    pub fn HeapReAlloc(heap: Handle, flags: u32, mem: *mut c_void, bytes: usize) -> *mut c_void;
    pub fn HeapFree(heap: Handle, flags: u32, mem: *mut c_void) -> i32;
    pub fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> Handle;
    pub fn MapViewOfFile(map: Handle, access: u32, high: u32, low: u32, bytes: usize) -> *mut c_void;
    pub fn CloseHandle(h: Handle) -> i32;
    pub fn QueueUserWorkItem(f: ThreadProc, ctx: *mut c_void, flags: u32) -> i32;
    pub fn CreateThread(
        attr: *const c_void,
        stack: usize,
        f: ThreadProc,
        param: *mut c_void,
        flags: u32,
        tid: *mut u32,
    ) -> Handle;
    pub fn Sleep(ms: u32);
    pub fn SetThreadPriority(thread: Handle, priority: i32) -> i32;
    pub fn AcquireSRWLockExclusive(lock: *mut usize);
    pub fn ReleaseSRWLockExclusive(lock: *mut usize);
    pub fn GetLastError() -> u32;
    pub fn LoadLibraryExW(name: *const u16, file: Handle, flags: u32) -> Handle;
    pub fn GetProcAddress(module: Handle, name: *const u8) -> *mut c_void;
    pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
}

#[link(name = "user32")]
unsafe extern "system" {
    pub fn SetWindowsHookExW(id: i32, proc: HookProc, module: Handle, tid: u32) -> Handle;
    pub fn UnhookWindowsHookEx(hook: Handle) -> i32;
    pub fn CallNextHookEx(hook: Handle, code: i32, wp: usize, lp: isize) -> isize;
    pub fn EnumThreadWindows(tid: u32, f: EnumProc, lp: isize) -> i32;
    pub fn GetAncestor(hwnd: Hwnd, flags: u32) -> Hwnd;
    pub fn IsWindowVisible(hwnd: Hwnd) -> i32;
    pub fn IsWindow(hwnd: Hwnd) -> i32;
    pub fn IsIconic(hwnd: Hwnd) -> i32;
    pub fn IsZoomed(hwnd: Hwnd) -> i32;
    pub fn GetWindowLongW(hwnd: Hwnd, index: i32) -> i32;
    pub fn SetWindowLongW(hwnd: Hwnd, index: i32, value: i32) -> i32;
    #[cfg(target_pointer_width = "64")]
    pub fn GetWindowLongPtrW(hwnd: Hwnd, index: i32) -> isize;
    #[cfg(target_pointer_width = "64")]
    pub fn SetWindowLongPtrW(hwnd: Hwnd, index: i32, value: isize) -> isize;
    pub fn GetClassLongW(hwnd: Hwnd, index: i32) -> u32;
    pub fn SetClassLongW(hwnd: Hwnd, index: i32, value: i32) -> u32;
    pub fn GetClassNameW(hwnd: Hwnd, buf: *mut u16, len: i32) -> i32;
    pub fn GetWindow(hwnd: Hwnd, cmd: u32) -> Hwnd;
    pub fn GetWindowRect(hwnd: Hwnd, rect: *mut RECT) -> i32;
    pub fn GetClientRect(hwnd: Hwnd, rect: *mut RECT) -> i32;
    pub fn ClientToScreen(hwnd: Hwnd, pt: *mut POINT) -> i32;
    pub fn GetDpiForWindow(hwnd: Hwnd) -> u32;
    pub fn GetSystemMetricsForDpi(index: i32, dpi: u32) -> i32;
    pub fn SetPropW(hwnd: Hwnd, name: *const u16, data: Handle) -> i32;
    pub fn GetPropW(hwnd: Hwnd, name: *const u16) -> Handle;
    pub fn RemovePropW(hwnd: Hwnd, name: *const u16) -> Handle;
    pub fn RegisterWindowMessageW(name: *const u16) -> u32;
    pub fn SendMessageW(hwnd: Hwnd, msg: u32, wp: usize, lp: isize) -> isize;
    pub fn SendMessageTimeoutW(hwnd: Hwnd, msg: u32, wp: usize, lp: isize, flags: u32, ms: u32, res: *mut usize) -> isize;
    pub fn PostMessageW(hwnd: Hwnd, msg: u32, wp: usize, lp: isize) -> i32;
    pub fn SetWindowPos(hwnd: Hwnd, after: Hwnd, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
    pub fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    pub fn MonitorFromWindow(hwnd: Hwnd, flags: u32) -> Handle;
    pub fn GetMonitorInfoW(monitor: Handle, info: *mut MONITORINFO) -> i32;
    pub fn GetMenu(hwnd: Hwnd) -> Handle;
    pub fn GetMenuBarInfo(hwnd: Hwnd, object: i32, item: i32, info: *mut MENUBARINFO) -> i32;
    pub fn RegisterClassExW(class: *const WNDCLASSEXW) -> u16;
    pub fn CreateWindowExW(
        ex: u32,
        class: *const u16,
        name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: Hwnd,
        menu: Handle,
        instance: Handle,
        param: *mut c_void,
    ) -> Hwnd;
    pub fn DestroyWindow(hwnd: Hwnd) -> i32;
    pub fn DefWindowProcW(hwnd: Hwnd, msg: u32, wp: usize, lp: isize) -> isize;
    pub fn UpdateLayeredWindow(
        hwnd: Hwnd,
        dst: Handle,
        pos: *const POINT,
        size: *const SIZE,
        src: Handle,
        src_pos: *const POINT,
        key: u32,
        blend: *const BLENDFUNCTION,
        flags: u32,
    ) -> i32;
    pub fn GetDC(hwnd: Hwnd) -> Handle;
    pub fn ReleaseDC(hwnd: Hwnd, dc: Handle) -> i32;
    pub fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, len: i32) -> i32;
    pub fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
    pub fn SetCapture(hwnd: Hwnd) -> Hwnd;
    pub fn ReleaseCapture() -> i32;
    pub fn GetCapture() -> Hwnd;
    pub fn TrackMouseEvent(tme: *mut TRACKMOUSEEVENT) -> i32;
    pub fn SetTimer(hwnd: Hwnd, id: usize, ms: u32, f: *const c_void) -> usize;
    pub fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
    pub fn LoadCursorW(instance: Handle, name: *const u16) -> Handle;
    pub fn GetForegroundWindow() -> Hwnd;
    pub fn WindowFromPoint(pt: POINT) -> Hwnd;
    pub fn IsHungAppWindow(hwnd: Hwnd) -> i32;
    pub fn DrawTextW(dc: Handle, text: *const u16, len: i32, rect: *mut RECT, format: u32) -> i32;
    pub fn GetMessageW(msg: *mut MSG, hwnd: Hwnd, min: u32, max: u32) -> i32;
    pub fn TranslateMessage(msg: *const MSG) -> i32;
    pub fn DispatchMessageW(msg: *const MSG) -> isize;
    pub fn PostQuitMessage(code: i32);
    pub fn EnumWindows(f: EnumProc, lp: isize) -> i32;
    pub fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
    pub fn PeekMessageW(msg: *mut MSG, hwnd: Hwnd, min: u32, max: u32, remove: u32) -> i32;
    pub fn MsgWaitForMultipleObjects(count: u32, handles: *const Handle, all: i32, ms: u32, mask: u32) -> u32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    pub fn CreateCompatibleDC(dc: Handle) -> Handle;
    pub fn CreateDIBSection(
        dc: Handle,
        info: *const BITMAPINFO,
        usage: u32,
        bits: *mut *mut c_void,
        section: Handle,
        offset: u32,
    ) -> Handle;
    pub fn SelectObject(dc: Handle, obj: Handle) -> Handle;
    pub fn DeleteObject(obj: Handle) -> i32;
    pub fn DeleteDC(dc: Handle) -> i32;
    pub fn BitBlt(dst: Handle, x: i32, y: i32, w: i32, h: i32, src: Handle, sx: i32, sy: i32, rop: u32) -> i32;
    pub fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strike: u32,
        charset: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch: u32,
        face: *const u16,
    ) -> Handle;
    pub fn SetTextColor(dc: Handle, color: u32) -> u32;
    pub fn SetBkMode(dc: Handle, mode: i32) -> i32;
    pub fn GetTextFaceW(dc: Handle, len: i32, buf: *mut u16) -> i32;
    pub fn GdiFlush() -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    pub fn RegGetValueW(
        key: Handle,
        subkey: *const u16,
        value: *const u16,
        flags: u32,
        kind: *mut u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> i32;
    pub fn RegSetKeyValueW(
        key: Handle,
        subkey: *const u16,
        value: *const u16,
        kind: u32,
        data: *const c_void,
        size: u32,
    ) -> i32;
}

#[link(name = "comctl32")]
unsafe extern "system" {
    pub fn SetWindowSubclass(hwnd: Hwnd, proc: SubclassProc, id: usize, data: usize) -> i32;
    pub fn DefSubclassProc(hwnd: Hwnd, msg: u32, wp: usize, lp: isize) -> isize;
    pub fn RemoveWindowSubclass(hwnd: Hwnd, proc: SubclassProc, id: usize) -> i32;
}

#[link(name = "uxtheme")]
unsafe extern "system" {
    pub fn SetWindowThemeAttribute(hwnd: Hwnd, kind: i32, attr: *const c_void, size: u32) -> i32;
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    pub fn DwmSetWindowAttribute(hwnd: Hwnd, attr: u32, data: *const c_void, size: u32) -> i32;
    pub fn DwmGetWindowAttribute(hwnd: Hwnd, attr: u32, data: *mut c_void, size: u32) -> i32;
}

/// `GWLP_USERDATA` com a largura do ponteiro (em 32 bits a user32 só tem a versão "Long").
pub unsafe fn get_user_data(hwnd: Hwnd) -> isize {
    unsafe {
        #[cfg(target_pointer_width = "64")]
        let v = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
        #[cfg(not(target_pointer_width = "64"))]
        let v = GetWindowLongW(hwnd, GWLP_USERDATA) as isize;
        v
    }
}

pub unsafe fn set_user_data(hwnd: Hwnd, value: isize) {
    unsafe {
        #[cfg(target_pointer_width = "64")]
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, value);
        #[cfg(not(target_pointer_width = "64"))]
        SetWindowLongW(hwnd, GWLP_USERDATA, value as i32);
    }
}

// Ganchos
pub const WH_GETMESSAGE: i32 = 3;
pub const WH_CALLWNDPROCRET: i32 = 12;

// Mensagens
pub const WM_NULL: u32 = 0x0000;
pub const WM_DESTROY: u32 = 0x0002;
pub const WM_PAINT: u32 = 0x000F;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_SHOWWINDOW: u32 = 0x0018;
pub const WM_SETTINGCHANGE: u32 = 0x001A;
pub const WM_SETTEXT: u32 = 0x000C;
pub const WM_MOUSEACTIVATE: u32 = 0x0021;
pub const WM_GETMINMAXINFO: u32 = 0x0024;
pub const WM_WINDOWPOSCHANGING: u32 = 0x0046;
pub const WM_WINDOWPOSCHANGED: u32 = 0x0047;
pub const WM_STYLECHANGED: u32 = 0x007D;
pub const WM_NCDESTROY: u32 = 0x0082;
pub const WM_NCHITTEST: u32 = 0x0084;
pub const WM_NCACTIVATE: u32 = 0x0086;
pub const WM_NCLBUTTONDOWN: u32 = 0x00A1;
pub const WM_NCLBUTTONDBLCLK: u32 = 0x00A3;
pub const WM_SYSCOMMAND: u32 = 0x0112;
pub const WM_TIMER: u32 = 0x0113;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDOWN: u32 = 0x0201;
pub const WM_LBUTTONUP: u32 = 0x0202;
pub const WM_CAPTURECHANGED: u32 = 0x0215;
pub const WM_MOUSELEAVE: u32 = 0x02A3;
pub const WM_DPICHANGED: u32 = 0x02E0;
pub const WM_THEMECHANGED: u32 = 0x031A;
pub const WM_APP: u32 = 0x8000;
pub const WM_QUIT: u32 = 0x0012;

pub const SC_MINIMIZE: usize = 0xF020;
pub const SC_MAXIMIZE: usize = 0xF030;
pub const SC_CLOSE: usize = 0xF060;
pub const SC_RESTORE: usize = 0xF120;

pub const HTCLIENT: isize = 1;
pub const HTCAPTION: usize = 2;
pub const HTMINBUTTON: isize = 8;
pub const HTMAXBUTTON: isize = 9;
pub const HTCLOSE: isize = 20;
pub const HTTRANSPARENT: isize = -1;
pub const MA_NOACTIVATE: isize = 3;

// Estilos
pub const GWL_STYLE: i32 = -16;
pub const GWL_EXSTYLE: i32 = -20;
pub const GWLP_USERDATA: i32 = -21;
pub const GCL_STYLE: i32 = -26;
pub const WS_POPUP: u32 = 0x8000_0000;
pub const WS_CHILD: u32 = 0x4000_0000;
pub const WS_CAPTION: u32 = 0x00C0_0000;
pub const WS_SYSMENU: u32 = 0x0008_0000;
pub const WS_THICKFRAME: u32 = 0x0004_0000;
pub const WS_MINIMIZEBOX: u32 = 0x0002_0000;
pub const WS_MAXIMIZEBOX: u32 = 0x0001_0000;
pub const WS_EX_TOPMOST: u32 = 0x0000_0008;
pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
pub const WS_EX_LAYERED: u32 = 0x0008_0000;
pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
pub const WS_EX_NOREDIRECTIONBITMAP: u32 = 0x0020_0000;
pub const CS_DROPSHADOW: u32 = 0x0002_0000;

// SetWindowPos / ShowWindow
pub const SWP_NOSIZE: u32 = 0x0001;
pub const SWP_NOMOVE: u32 = 0x0002;
pub const SWP_NOZORDER: u32 = 0x0004;
pub const SWP_NOACTIVATE: u32 = 0x0010;
pub const SWP_FRAMECHANGED: u32 = 0x0020;
pub const SWP_SHOWWINDOW: u32 = 0x0040;
pub const SWP_NOOWNERZORDER: u32 = 0x0200;
pub const SW_HIDE: i32 = 0;
pub const SW_MAXIMIZE: i32 = 3;
pub const SW_SHOWNOACTIVATE: i32 = 4;
pub const SW_MINIMIZE: i32 = 6;
pub const SW_RESTORE: i32 = 9;
pub const HWND_TOP: Hwnd = core::ptr::null_mut();
pub const HWND_MESSAGE: Hwnd = -3isize as Hwnd;
pub const PM_REMOVE: u32 = 1;
pub const QS_ALLINPUT: u32 = 0x04FF;
pub const INFINITE: u32 = 0xFFFF_FFFF;
pub const WAIT_OBJECT_0: u32 = 0;
pub const SYNCHRONIZE: u32 = 0x0010_0000;
pub const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x100;
pub const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;

pub const GA_ROOT: u32 = 2;
pub const GA_ROOTOWNER: u32 = 3;
pub const GW_OWNER: u32 = 4;
pub const GW_CHILD: u32 = 5;
pub const GW_HWNDNEXT: u32 = 2;
pub const SMTO_ABORTIFHUNG: u32 = 2;
pub const GW_HWNDPREV: u32 = 3;
pub const MONITOR_DEFAULTTONEAREST: u32 = 2;
pub const OBJID_MENU: i32 = -3;
pub const SM_CXFRAME: i32 = 32;
pub const SM_CYFRAME: i32 = 33;
pub const SM_CXPADDEDBORDER: i32 = 92;
pub const TME_LEAVE: u32 = 2;
pub const IDC_ARROW: usize = 32512;

// DWM e tema
pub const DWMWA_TRANSITIONS_FORCEDISABLED: u32 = 3;
pub const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
pub const DWMWA_CLOAK: u32 = 13;
pub const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
pub const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
pub const DWMWA_BORDER_COLOR: u32 = 34;
pub const DWMWA_CAPTION_COLOR: u32 = 35;
pub const DWMWCP_DEFAULT: u32 = 0;
pub const DWMWCP_DONOTROUND: u32 = 1;
pub const DWMWCP_ROUND: u32 = 2;
pub const DWMWA_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;
pub const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
pub const WTA_NONCLIENT: i32 = 1;
/// `WTNCA_NODRAWCAPTION | WTNCA_NODRAWICON | WTNCA_NOSYSMENU`.
pub const WTNCA_HIDE: u32 = 0x1 | 0x2 | 0x4;

// GDI
pub const DIB_RGB_COLORS: u32 = 0;
pub const SRCCOPY: u32 = 0x00CC_0020;
pub const CAPTUREBLT: u32 = 0x4000_0000;
pub const ULW_ALPHA: u32 = 2;
pub const AC_SRC_ALPHA: u8 = 1;
pub const TRANSPARENT: i32 = 1;
pub const ANTIALIASED_QUALITY: u32 = 4;
pub const CLEARTYPE_QUALITY: u32 = 5;
pub const DEFAULT_CHARSET: u32 = 1;
pub const DT_CENTER: u32 = 0x1;
pub const DT_VCENTER: u32 = 0x4;
pub const DT_SINGLELINE: u32 = 0x20;
pub const DT_NOPREFIX: u32 = 0x800;
pub const DT_END_ELLIPSIS: u32 = 0x8000;

// Kernel
pub const FILE_MAP_READ: u32 = 4;
pub const GET_MODULE_HANDLE_EX_FLAG_PIN: u32 = 1;
pub const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 4;
pub const WT_EXECUTELONGFUNCTION: u32 = 0x10;
pub const THREAD_PRIORITY_LOWEST: i32 = -2;
pub const TLS_OUT_OF_INDEXES: u32 = 0xFFFF_FFFF;
/// O Windows estende o sinal: em 64 bits é 0xFFFFFFFF80000001.
pub const HKEY_CURRENT_USER: Handle = (0x8000_0001_u32 as i32) as isize as Handle;
pub const RRF_RT_REG_DWORD: u32 = 0x10;
pub const REG_DWORD: u32 = 4;
pub const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;
