//! Obter Informações (Ctrl+I ou o menu de contexto): uma janela pequena por item, como a do
//! Finder do macOS. Pedir de novo o mesmo item traz a janela que já existe; com vários itens
//! selecionados, abre uma por item (até [`MAX`]). Sem nada selecionado, mostra a pasta aberta.
//!
//! No topo ficam o ícone (ou a miniatura), o nome, o tamanho, a data de modificação e a linha
//! das etiquetas. Embaixo, seções que abrem e fecham pelo triângulo: Geral (tipo, tamanho,
//! onde, datas, Somente leitura e Oculto), Nome e extensão (renomear), Abrir com, Prévia e
//! Mais informações (o que o Windows sabe do arquivo: dimensões, duração, autor...). O botão
//! do fim abre a janela de Propriedades do Windows, para o resto (segurança, compartilhamento).
//!
//! Item de nuvem não baixado: só metadados. Datas e atributos vêm de GetFileAttributesEx (não
//! abre o arquivo), a miniatura só do cache e as propriedades só as rápidas.
//!
//! As janelas não têm dona: continuam abertas depois que o Finder fecha, e o processo só
//! termina quando fecha a última janela, do Finder ou de Informações.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Instant;

use tiny_skia::{FillRule, FilterQuality, LineCap, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Stroke, Transform};
use windows::Win32::Foundation::{COLORREF, FILETIME, HWND, LPARAM, LRESULT, POINT, PROPERTYKEY, RECT, SYSTEMTIME, WPARAM};
use windows::Win32::Globalization::{DATE_LONGDATE, GetDateFormatEx, GetTimeFormatEx, TIME_NOSECONDS};
use windows::Win32::Graphics::Dwm::{
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::DirectWrite::{DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_TRAILING};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, DeleteObject, EndPaint, FW_NORMAL, GetMonitorInfoW, HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, ScreenToClient,
    SetBkColor, SetTextColor,
};
use windows::Win32::Storage::EnhancedStorage::{
    PKEY_Author, PKEY_Document_PageCount, PKEY_Image_Dimensions, PKEY_Media_Duration, PKEY_Music_AlbumTitle,
    PKEY_Music_Artist, PKEY_Photo_CameraModel, PKEY_Photo_DateTaken, PKEY_Title, PKEY_Video_FrameHeight,
    PKEY_Video_FrameWidth,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetDiskFreeSpaceExW, GetFileAttributesExW,
    GetFileExInfoStandard, SetFileAttributesW, WIN32_FILE_ATTRIBUTE_DATA, WIN32_FIND_DATAW,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL,
    VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::Shell::PropertiesSystem::{
    GPS_DEFAULT, GPS_FASTPROPERTIESONLY, IPropertyStore, PDFF_DEFAULT, PSFormatForDisplayAlloc,
    SHGetPropertyStoreFromParsingName,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, OAIF_ALLOW_REGISTRATION, OAIF_FORCE_REGISTRATION, OAIF_REGISTER_EXT, OPENASINFO, SHFILEINFOW,
    SHGFI_TYPENAME, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHOP_FILEPATH, SHObjectProperties, SHOpenWithDialog,
    SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};

use super::shell::{self, IconDone, IconKey, Want};
use super::view::{CENTER, LEAD, fill, op, stroke};
use super::{items, preview, tags};
use crate::i18n::tr;
use crate::panel::{Buffer, Font, Palette, Text, TextOp, paint};

const CLASS: PCWSTR = w!("ArcDockWinFinderInfo");
/// Ícone ou miniatura pronta (o ponteiro de `IconDone` vai no LPARAM).
const WM_INFO_IMAGE: u32 = WM_APP + 1;
/// Contagem da pasta: WPARAM = itens (bit [`DONE`] = terminou), LPARAM = bytes.
const WM_INFO_COUNT: u32 = WM_APP + 2;
/// Propriedades do Windows lidas (o ponteiro de `Details` vai no LPARAM).
const WM_INFO_DETAILS: u32 = WM_APP + 3;
/// Enter (WPARAM 1) ou Esc e perda do foco (0) na caixa do nome.
const WM_INFO_NAME: u32 = WM_APP + 4;
const WM_MOUSELEAVE: u32 = 0x02A3;
const NAME_ID: usize = 200;
const DONE: usize = 1 << (usize::BITS - 1);
/// Janelas abertas de uma vez (seleção grande).
const MAX: usize = 10;
/// Item de nuvem que não está no disco.
const REMOTE: u32 = FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 | FILE_ATTRIBUTE_RECALL_ON_OPEN.0 | FILE_ATTRIBUTE_OFFLINE.0;
const TRAIL: DWRITE_TEXT_ALIGNMENT = DWRITE_TEXT_ALIGNMENT_TRAILING;

/// Medidas em px a 96 dpi.
const W: f32 = 300.0;
const BAR: f32 = 36.0;
const M: f32 = 16.0;
const LABEL: f32 = 96.0;
const LINE: f32 = 20.0;
const HEAD: f32 = 26.0;
const ICON: f32 = 48.0;
const THUMB: f32 = 256.0;
const PREVIEW_H: f32 = 200.0;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Sec {
    General,
    Name,
    OpenWith,
    Preview,
    Details,
}

impl Sec {
    fn bit(self) -> u8 {
        1 << self as u8
    }

    fn title(self) -> &'static str {
        match self {
            Sec::General => "Geral",
            Sec::Name => "Nome e extensão",
            Sec::OpenWith => "Abrir com",
            Sec::Preview => "Prévia",
            Sec::Details => "Mais informações",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    /// 0 fechar, 1 minimizar.
    Light(u8),
    Section(Sec),
    Tag(u8),
    CopyPath,
    ReadOnly,
    Hidden,
    ChangeApp,
    Properties,
}

/// O que precisa da janela solta (diálogos do Windows e redesenho das outras janelas).
enum Act {
    OpenWith(PathBuf),
    Properties(PathBuf),
    Tag(PathBuf, u8),
    Rename(PathBuf, String),
}

/// Atributos, tamanho e datas (FILETIME em UTC), sem abrir o arquivo.
#[derive(Clone, Copy, Default)]
struct Facts {
    attrs: u32,
    size: u64,
    created: u64,
    accessed: u64,
    modified: u64,
}

/// Propriedades lidas numa thread: caminho e (rótulo, valor).
type Details = (PathBuf, Vec<(&'static str, String)>);

struct Info {
    hwnd: HWND,
    scale: f32,
    text: Text,
    buf: Option<Buffer>,
    path: PathBuf,
    /// Nome no disco (o que se renomeia).
    file: String,
    /// Nome mostrado (pastas do sistema e unidades traduzidas).
    name: String,
    dir: bool,
    root: bool,
    remote: bool,
    /// None: o item sumiu.
    facts: Option<Facts>,
    kind: String,
    tags: u8,
    app: Option<String>,
    icon: Option<Pixmap>,
    thumb: Option<Pixmap>,
    details: Vec<(&'static str, String)>,
    details_done: bool,
    /// Pasta: itens e bytes contados até agora, e se terminou.
    total: Option<(u64, u64, bool)>,
    /// Unidade: capacidade e espaço livre.
    disk: Option<(u64, u64)>,
    stop: Option<Arc<AtomicBool>>,
    open: u8,
    edit: Option<HWND>,
    font: Option<HFONT>,
    /// Onde a caixa do nome fica no último desenho.
    name_field: Option<[f32; 4]>,
    error: Option<String>,
    zones: Vec<([f32; 4], Hit)>,
    hot: Option<Hit>,
    pressed: Option<Hit>,
    lights_hot: bool,
    tracking: bool,
    active: bool,
    scroll: f32,
    /// Altura do conteúdo no último desenho (a janela segue ela).
    content: f32,
}

impl Drop for Info {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        shell::cancel_icons(self.hwnd);
        if let Some(f) = self.font.take() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(f.0));
            }
        }
    }
}

thread_local! {
    static INFOS: RefCell<HashMap<isize, Rc<RefCell<Info>>>> = RefCell::new(HashMap::new());
    /// Seções abertas: a próxima janela abre como a última foi deixada.
    static OPEN: Cell<u8> = const { Cell::new(0x1F) };
    static EDIT_BRUSH: RefCell<Option<HBRUSH>> = const { RefCell::new(None) };
}

fn with_info<R>(hwnd: HWND, f: impl FnOnce(&mut Info) -> R) -> Option<R> {
    let rc = INFOS.with(|m| m.borrow().get(&(hwnd.0 as isize)).cloned())?;
    let mut guard = rc.try_borrow_mut().ok()?;
    Some(f(&mut guard))
}

/// Janelas de Informações abertas.
pub(super) fn count() -> usize {
    INFOS.with(|m| m.borrow().len())
}

/// As etiquetas mudaram em outra janela: relê as de cada item.
pub(super) fn tags_changed() {
    let all: Vec<Rc<RefCell<Info>>> = INFOS.with(|m| m.borrow().values().cloned().collect());
    for rc in all {
        if let Ok(mut i) = rc.try_borrow_mut() {
            i.tags = tags::read(&i.path);
            i.update();
        }
    }
}

/// Abre (ou traz para a frente) as janelas dos itens `names` da pasta `folder`, ao lado de
/// `near` (a janela do Finder). Sem itens: a própria pasta.
pub(super) fn open(near: HWND, folder: &Path, names: &[String]) {
    let paths: Vec<PathBuf> = if names.is_empty() { vec![folder.to_path_buf()] } else { names.iter().take(MAX).map(|n| folder.join(n)).collect() };
    unsafe {
        let mut r = RECT::default();
        let _ = GetWindowRect(near, &mut r);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(MonitorFromWindow(near, MONITOR_DEFAULTTONEAREST), &mut mi);
        let work = mi.rcWork;
        let s = GetDpiForWindow(near).max(96) as f32 / 96.0;
        let ww = (W * s).round() as i32;
        let step = (24.0 * s).round() as i32;
        // À direita do Finder, se couber; senão por cima da borda direita dele.
        let mut x = if r.right + 8 + ww <= work.right { r.right + 8 } else { (r.right - ww - step).max(work.left) };
        let mut y = (r.top + (40.0 * s) as i32).max(work.top);
        for p in paths {
            if let Some(h) = find(&p) {
                bring(h);
                continue;
            }
            create(&p, x, y, ww);
            x = (x + step).min(work.right - ww);
            y = (y + step).min(work.bottom - 200);
        }
    }
}

fn find(path: &Path) -> Option<HWND> {
    INFOS.with(|m| {
        m.borrow().values().find_map(|rc| rc.try_borrow().ok().filter(|i| items::same_path(&i.path, path)).map(|i| i.hwnd))
    })
}

fn bring(hwnd: HWND) {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let _ = SetForegroundWindow(hwnd);
    }
}

fn register() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return };
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(Some(module.into()), PCWSTR(1 as *const u16)).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
}

fn create(path: &Path, x: i32, y: i32, ww: i32) -> Option<HWND> {
    register();
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        // Sem WS_SYSMENU: os botões são os nossos, à esquerda. Sem maximizar.
        let style = WS_OVERLAPPED | WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, w!(""), style, x, y, ww, ww, None, None, Some(module.into()), None).ok()?;
        let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let Ok(text) = Text::new(scale) else {
            let _ = DestroyWindow(hwnd);
            return None;
        };
        super::set_window_aumid(hwnd);
        theme(hwnd);
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        let mut info = Info {
            hwnd,
            scale,
            text,
            buf: None,
            path: path.to_path_buf(),
            file: String::new(),
            name: String::new(),
            dir: false,
            root: false,
            remote: false,
            facts: None,
            kind: String::new(),
            tags: 0,
            app: None,
            icon: None,
            thumb: None,
            details: Vec::new(),
            details_done: true,
            total: None,
            disk: None,
            stop: None,
            open: OPEN.get(),
            edit: None,
            font: None,
            name_field: None,
            error: None,
            zones: Vec::new(),
            hot: None,
            pressed: None,
            lights_hot: false,
            tracking: false,
            active: true,
            scroll: 0.0,
            content: 0.0,
        };
        info.load();
        info.start();
        info.create_edit();
        let rc = Rc::new(RefCell::new(info));
        INFOS.with(|m| m.borrow_mut().insert(hwnd.0 as isize, rc.clone()));
        rc.borrow_mut().update();
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        Some(hwnd)
    }
}

/// Tema escuro da moldura conforme o sistema e cantos arredondados.
fn theme(hwnd: HWND) {
    unsafe {
        let dark = BOOL::from(!crate::light_theme());
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const c_void, 4);
    }
}

fn filetime(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
}

/// Atributos, tamanho e datas pelo GetFileAttributesEx: não abre o arquivo (nem o de nuvem).
fn facts(path: &Path) -> Option<Facts> {
    let mut d = WIN32_FILE_ATTRIBUTE_DATA::default();
    unsafe { GetFileAttributesExW(&HSTRING::from(path.as_os_str()), GetFileExInfoStandard, &mut d as *mut _ as *mut c_void) }.ok()?;
    Some(Facts {
        attrs: d.dwFileAttributes,
        size: ((d.nFileSizeHigh as u64) << 32) | d.nFileSizeLow as u64,
        created: filetime(d.ftCreationTime),
        accessed: filetime(d.ftLastAccessTime),
        modified: filetime(d.ftLastWriteTime),
    })
}

/// Descrição do tipo ("Documento de Texto"). Fora as unidades, só pela extensão e atributos.
fn kind(path: &Path, attrs: u32, root: bool) -> String {
    let mut info = SHFILEINFOW::default();
    let flags = if root { SHGFI_TYPENAME } else { SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES };
    let ok = unsafe { SHGetFileInfoW(&HSTRING::from(path.as_os_str()), FILE_FLAGS_AND_ATTRIBUTES(attrs), Some(&mut info), size_of::<SHFILEINFOW>() as u32, flags) };
    if ok == 0 {
        return String::new();
    }
    let n = info.szTypeName.iter().position(|&c| c == 0).unwrap_or(info.szTypeName.len());
    String::from_utf16_lossy(&info.szTypeName[..n])
}

/// Data longa do Windows com a hora: "terça-feira, 3 de dezembro de 2026, 10:31".
fn long_date(ft: u64) -> String {
    if ft == 0 {
        return String::new();
    }
    unsafe {
        let ft = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
        let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return String::new();
        }
        let mut buf = [0u16; 128];
        let n = GetDateFormatEx(PCWSTR::null(), DATE_LONGDATE, Some(&local), PCWSTR::null(), Some(&mut buf), PCWSTR::null());
        let date = if n > 0 { String::from_utf16_lossy(&buf[..n as usize - 1]) } else { String::new() };
        let n = GetTimeFormatEx(PCWSTR::null(), TIME_NOSECONDS, Some(&local), PCWSTR::null(), Some(&mut buf));
        let time = if n > 0 { String::from_utf16_lossy(&buf[..n as usize - 1]) } else { String::new() };
        format!("{date}, {time}")
    }
}

/// "1.234.567" (vírgula em inglês, como o separador decimal de `format_size`).
fn grouped(n: u64) -> String {
    let sep = if crate::i18n::is_english() { ',' } else { '.' };
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(sep);
        }
        out.push(ch);
    }
    out
}

/// "1.234.567 bytes (1,2 MB)".
fn bytes_text(b: u64) -> String {
    if b < 1024 { items::format_size(b) } else { format!("{} bytes ({})", grouped(b), items::format_size(b)) }
}

fn wide(t: &str) -> Vec<u16> {
    t.encode_utf16().collect()
}

impl Info {
    /// Lê de novo o que é barato: atributos, datas, tipo, app padrão, etiquetas.
    fn load(&mut self) {
        self.facts = facts(&self.path);
        let attrs = self.facts.map_or(0, |f| f.attrs);
        self.dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
        self.remote = attrs & REMOTE != 0;
        self.root = self.path.parent().is_none();
        self.file = self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        // Pasta personalizada (desktop.ini) e unidade: o nome que o Windows mostra.
        let custom = self.dir && attrs & (FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_SYSTEM.0) != 0;
        self.name = if self.root || custom { items::display_name(&self.path) } else { None }
            .unwrap_or_else(|| if self.file.is_empty() { self.path.to_string_lossy().into_owned() } else { self.file.clone() });
        self.kind = kind(&self.path, attrs, self.root);
        self.app = if self.dir { None } else { preview::default_app(&self.path) };
        self.tags = tags::read(&self.path);
        self.disk = if self.root { disk(&self.path) } else { None };
        let title = tr("Informações de {name}").replace("{name}", &self.name);
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &HSTRING::from(title));
        }
    }

    /// Pede o que demora: ícone e miniatura, tamanho da pasta e propriedades do Windows.
    fn start(&mut self) {
        shell::cancel_icons(self.hwnd);
        self.icon = None;
        self.thumb = None;
        // Arquivo de nuvem: só a miniatura do cache (gerar uma baixaria o arquivo).
        let want = if self.dir {
            Want::Icon
        } else if self.remote {
            Want::Cached
        } else {
            Want::Thumb
        };
        for px in [ICON, THUMB] {
            let key = IconKey { path: self.path.clone(), px: (px * self.scale).round() as u32, want };
            shell::request_icon(self.hwnd, WM_INFO_IMAGE, key);
        }
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.total = None;
        let hwnd = self.hwnd.0 as isize;
        if self.dir && !self.root && self.facts.is_some() {
            let stop = Arc::new(AtomicBool::new(false));
            let (flag, root) = (stop.clone(), self.path.clone());
            if std::thread::Builder::new().name("finder-info-size".into()).spawn(move || measure(root, hwnd, flag)).is_ok() {
                self.total = Some((0, 0, false));
                self.stop = Some(stop);
            }
        }
        self.details.clear();
        self.details_done = self.dir || self.facts.is_none();
        if !self.details_done {
            let (path, fast) = (self.path.clone(), self.remote);
            let spawned = std::thread::Builder::new().name("finder-info-props".into()).spawn(move || unsafe {
                let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                let found = details(&path, fast);
                if com.is_ok() {
                    CoUninitialize();
                }
                let payload: *mut Details = Box::into_raw(Box::new((path, found)));
                if PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_INFO_DETAILS, WPARAM(0), LPARAM(payload as isize)).is_err() {
                    drop(Box::from_raw(payload));
                }
            });
            self.details_done = spawned.is_err();
        }
    }

    fn sections(&self) -> Vec<Sec> {
        let mut out = vec![Sec::General];
        if !self.root {
            out.push(Sec::Name);
        }
        if !self.dir && !preview::is_program(&self.path) {
            out.push(Sec::OpenWith);
        }
        out.push(Sec::Preview);
        if !self.details_done || !self.details.is_empty() {
            out.push(Sec::Details);
        }
        out
    }

    // ---- Caixa do nome ----------------------------------------------------------------------

    fn font(&mut self) -> HFONT {
        let s = self.scale;
        *self.font.get_or_insert_with(|| unsafe {
            CreateFontW(
                -(13.0 * s).round() as i32,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                DEFAULT_PITCH.0 as u32,
                w!("Segoe UI"),
            )
        })
    }

    fn create_edit(&mut self) {
        if self.root {
            return;
        }
        let font = self.font();
        unsafe {
            let Ok(edit) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                &HSTRING::from(self.file.as_str()),
                WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                0,
                0,
                10,
                10,
                Some(self.hwnd),
                Some(HMENU(NAME_ID as *mut c_void)),
                None,
                None,
            ) else {
                return;
            };
            SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            let _ = SetWindowSubclass(edit, Some(name_proc), 1, self.hwnd.0 as usize);
            self.edit = Some(edit);
        }
    }

    /// Volta a caixa para o nome atual.
    fn reset_edit(&self) {
        if let Some(e) = self.edit {
            unsafe {
                let _ = SetWindowTextW(e, &HSTRING::from(self.file.as_str()));
            }
        }
    }

    fn edit_text(&self) -> String {
        let Some(e) = self.edit else { return String::new() };
        let mut buf = [0u16; 512];
        let n = unsafe { GetWindowTextW(e, &mut buf) }.max(0) as usize;
        String::from_utf16_lossy(&buf[..n]).trim().to_string()
    }

    /// Põe a caixa do nome no campo desenhado (escondida com a seção fechada ou fora da tela).
    fn place_edit(&self) {
        let Some(edit) = self.edit else { return };
        let s = self.scale;
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
            match self.name_field {
                Some(f) if f[1] >= BAR * s && f[1] + f[3] <= rc.bottom as f32 => {
                    let h = (19.0 * s).round();
                    let (x, y) = (f[0] + 7.0 * s, f[1] + (f[3] - h) / 2.0);
                    let flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW;
                    let _ = SetWindowPos(edit, None, x as i32, y as i32, (f[2] - 14.0 * s) as i32, h as i32, flags);
                }
                _ => {
                    let _ = ShowWindow(edit, SW_HIDE);
                }
            }
        }
    }

    // ---- Ações --------------------------------------------------------------------------------

    /// Liga ou desliga um atributo (Somente leitura, Oculto).
    fn flip(&mut self, bit: u32) {
        let Some(f) = facts(&self.path) else {
            self.error = Some(tr("O item não existe mais."));
            return;
        };
        // Só os que SetFileAttributes aceita (os de nuvem, pasta e afins ele recusaria).
        const SETTABLE: u32 = 0x1 | 0x2 | 0x4 | 0x20 | 0x100 | 0x1000 | 0x2000 | 0x8_0000 | 0x10_0000;
        let mut new = (f.attrs ^ bit) & SETTABLE;
        if new == 0 {
            new = FILE_ATTRIBUTE_NORMAL.0;
        }
        self.error = match unsafe { SetFileAttributesW(&HSTRING::from(self.path.as_os_str()), FILE_FLAGS_AND_ATTRIBUTES(new)) } {
            Ok(()) => None,
            Err(e) => Some(format!("{} {}", tr("Não foi possível mudar o atributo:"), e.message().trim())),
        };
        self.facts = facts(&self.path);
    }

    fn act(&mut self, hit: Hit) -> Option<Act> {
        match hit {
            Hit::Light(0) => unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            },
            Hit::Light(_) => unsafe {
                let _ = PostMessageW(Some(self.hwnd), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
            },
            Hit::Section(sec) => {
                self.open ^= sec.bit();
                OPEN.set(self.open);
            }
            Hit::Tag(i) => return Some(Act::Tag(self.path.clone(), i)),
            Hit::CopyPath => crate::launcher::copy_text(&self.path.to_string_lossy()),
            Hit::ReadOnly => self.flip(FILE_ATTRIBUTE_READONLY.0),
            Hit::Hidden => self.flip(FILE_ATTRIBUTE_HIDDEN.0),
            Hit::ChangeApp => return Some(Act::OpenWith(self.path.clone())),
            Hit::Properties => return Some(Act::Properties(self.path.clone())),
        }
        None
    }

    fn zone_at(&self, x: f32, y: f32) -> Option<Hit> {
        self.zones.iter().rev().find(|(r, _)| x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]).map(|z| z.1)
    }

    // ---- Desenho e tamanho ----------------------------------------------------------------------

    /// Redesenha, ajusta a altura da janela ao conteúdo e posiciona a caixa do nome.
    fn update(&mut self) {
        self.content = self.draw();
        unsafe {
            let (mut wr, mut cr) = (RECT::default(), RECT::default());
            let _ = GetWindowRect(self.hwnd, &mut wr);
            let _ = GetClientRect(self.hwnd, &mut cr);
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
            let work = mi.rcWork;
            let (dw, dh) = ((wr.right - wr.left) - cr.right, (wr.bottom - wr.top) - cr.bottom);
            let w = (W * self.scale).round() as i32 + dw;
            let h = (self.content.round() as i32 + dh).min(work.bottom - work.top);
            if (w, h) != (wr.right - wr.left, wr.bottom - wr.top) && !IsIconic(self.hwnd).as_bool() {
                // A base não passa do fim da tela: sobe a janela se precisar.
                let top = wr.top.min(work.bottom - h).max(work.top);
                let _ = SetWindowPos(self.hwnd, None, wr.left, top, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                self.clamp_scroll();
                self.content = self.draw();
            }
            self.place_edit();
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn clamp_scroll(&mut self) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        self.scroll = self.scroll.clamp(0.0, (self.content - rc.bottom as f32).max(0.0));
    }

    /// Tamanho curto para o topo.
    fn short_size(&self) -> String {
        if let Some((_, free)) = self.disk {
            return format!("{} {}", items::format_size(free), tr("disponíveis"));
        }
        if self.dir {
            return match self.total {
                Some((_, b, done)) => format!("{}{}", items::format_size(b), if done { "" } else { "\u{2026}" }),
                None => String::from("--"),
            };
        }
        self.facts.map(|f| items::format_size(f.size)).unwrap_or_default()
    }

    /// Tamanho completo para a seção Geral.
    fn size_text(&self) -> String {
        if !self.dir {
            return self.facts.map(|f| bytes_text(f.size)).unwrap_or_default();
        }
        let Some((n, b, done)) = self.total else { return String::from("--") };
        let count = if n == 1 { format!("1 {}", tr("item")) } else { format!("{} {}", grouped(n), tr("itens")) };
        let text = format!("{}, {count}", bytes_text(b));
        if done { text } else { format!("{} {text}", tr("Calculando…")) }
    }

    /// Desenha a janela. Devolve a altura do conteúdo (com a barra de título).
    fn draw(&mut self) -> f32 {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let (bw, bh) = (rc.right, rc.bottom);
        if bw <= 0 || bh <= 0 {
            return self.content;
        }
        if self.buf.as_ref().is_none_or(|b| b.w != bw || b.h != bh) {
            self.buf = None;
            self.buf = Buffer::new(bw, bh);
        }
        let Some(buf) = &self.buf else { return self.content };
        let (memdc, bits) = (buf.memdc, buf.bits);
        let len = (bw * bh * 4) as usize;
        let Some(pm) = PixmapMut::from_bytes(unsafe { std::slice::from_raw_parts_mut(bits, len) }, bw as u32, bh as u32) else {
            return self.content;
        };
        let pal = Palette::new();
        let light = crate::light_theme();
        let bg = if light { [242, 242, 244, 255] } else { [38, 38, 40, 255] };
        let mut c = Canvas { pm, texts: Vec::new(), zones: Vec::new(), name_field: None, pal, light };
        let (w, h) = (bw as f32, bh as f32);
        let s = self.scale;
        fill(&mut c.pm, [0.0, 0.0, w, h], 0.0, bg);
        let bar = (BAR * s).round();
        let y = self.body(&mut c, w, bar - self.scroll);
        self.text.draw(memdc, bw, bh, &c.texts);

        // Barra de título por cima do que rolou.
        let Some(mut pm) = PixmapMut::from_bytes(unsafe { std::slice::from_raw_parts_mut(bits, len) }, bw as u32, bh as u32) else {
            return self.content;
        };
        let mut texts = Vec::new();
        fill(&mut pm, [0.0, 0.0, w, bar], 0.0, bg);
        fill(&mut pm, [0.0, bar - 1.0, w, 1.0], 0.0, c.pal.line);
        // Fechar e minimizar; o verde fica apagado (a janela não amplia).
        const LIGHTS: [[u8; 4]; 2] = [[255, 95, 87, 255], [254, 188, 46, 255]];
        let off = if light { [208, 208, 212, 255] } else { [84, 84, 88, 255] };
        let (d, cy) = (12.0 * s, bar / 2.0);
        for i in 0..3 {
            let cx = (20.0 + i as f32 * 20.0) * s;
            let on = i < 2 && (self.active || self.lights_hot);
            fill(&mut pm, [cx - d / 2.0, cy - d / 2.0, d, d], d / 2.0, if on { LIGHTS[i] } else { off });
            stroke(&mut pm, [cx - d / 2.0 + 0.5, cy - d / 2.0 + 0.5, d - 1.0, d - 1.0], d / 2.0, [0, 0, 0, 30], 0.8);
            if i < 2 {
                if self.lights_hot {
                    super::view::symbol(&mut pm, i, cx, cy, s);
                }
                c.zones.push(([cx - d / 2.0 - 3.0 * s, cy - d / 2.0 - 3.0 * s, d + 6.0 * s, d + 6.0 * s], Hit::Light(i as u8)));
            }
        }
        let title = tr("Informações de {name}").replace("{name}", &self.name);
        texts.push(op(&title, Font::Bold, [76.0 * s, 0.0, (w - 152.0 * s).max(0.0), bar], CENTER, c.pal.ink, None));
        self.text.draw(memdc, bw, bh, &texts);
        self.zones = c.zones;
        self.name_field = c.name_field;
        y + self.scroll
    }

    /// Tudo abaixo da barra de título, a partir de `y`. Devolve onde terminou.
    fn body(&self, c: &mut Canvas, w: f32, mut y: f32) -> f32 {
        let s = self.scale;
        let m = M * s;
        let ink = c.pal.ink;
        let dim = c.pal.dim;
        y += 12.0 * s;

        // Topo: ícone, nome, tamanho e data.
        let ib = ICON * s;
        match &self.icon {
            Some(img) => picture(&mut c.pm, img, [m, y, ib, ib]),
            None => {
                let glyph = if self.dir { 0xE8B7u16 } else { 0xE7C3 };
                c.texts.push(TextOp { text: vec![glyph], font: Font::IconLarge, rect: [m, y, ib, ib], align: CENTER, color: dim, wrap: false, clip: None });
            }
        }
        let tx = m + ib + 12.0 * s;
        let tw = (w - tx - m).max(10.0);
        c.texts.push(op(&self.name, Font::Bold, [tx, y + 1.0 * s, tw, 18.0 * s], LEAD, ink, None));
        c.texts.push(op(&self.short_size(), Font::Body, [tx, y + 19.0 * s, tw, 17.0 * s], LEAD, dim, None));
        if let Some(f) = self.facts {
            let line = format!("{} {}", tr("Modificado:"), items::format_date(f.modified));
            c.texts.push(op(&line, Font::Small, [tx, y + 36.0 * s, tw, 15.0 * s], LEAD, dim, None));
        }
        y += ib.max(52.0 * s) + 10.0 * s;

        let Some(f) = self.facts else {
            let t = tr("O item não existe mais.");
            c.texts.push(op(&t, Font::Body, [m, y, w - 2.0 * m, LINE * s], LEAD, red(c.light), None));
            return y + LINE * s + 16.0 * s;
        };

        // Etiquetas: as sete cores; clique liga e desliga. Com o mouse em cima, o nome da cor.
        let d = 16.0 * s;
        let step = 24.0 * s;
        for i in 0..tags::COLORS.len() {
            let (cx, cy) = (m + d / 2.0 + i as f32 * step, y + 12.0 * s);
            let hit = Hit::Tag(i as u8);
            if self.hot == Some(hit) {
                let r = d / 2.0 + 3.0 * s;
                fill(&mut c.pm, [cx - r, cy - r, 2.0 * r, 2.0 * r], r, c.pal.hover);
            }
            tags::draw_tag(&mut c.pm, cx, cy, d, i, self.tags & (1 << i) != 0, s);
            c.zones.push(([cx - step / 2.0, y, step, 24.0 * s], hit));
        }
        if let Some(Hit::Tag(i)) = self.hot {
            let x = m + tags::COLORS.len() as f32 * step;
            c.texts.push(op(&tr(tags::COLORS[i as usize].1), Font::Small, [x, y, (w - x - m).max(0.0), 24.0 * s], LEAD, dim, None));
        }
        y += 24.0 * s + 8.0 * s;
        fill(&mut c.pm, [0.0, y, w, 1.0], 0.0, c.pal.line);
        y += 4.0 * s;

        for sec in self.sections() {
            let open = self.open & sec.bit() != 0;
            let hit = Hit::Section(sec);
            let hh = HEAD * s;
            if self.hot == Some(hit) {
                fill(&mut c.pm, [6.0 * s, y + 2.0 * s, w - 12.0 * s, hh - 4.0 * s], 5.0 * s, c.pal.hover);
            }
            triangle(&mut c.pm, m + 3.0 * s, y + hh / 2.0, open, s, c.light);
            c.texts.push(op(&tr(sec.title()), Font::Bold, [m + 14.0 * s, y, w - 2.0 * m - 14.0 * s, hh], LEAD, ink, None));
            c.zones.push(([0.0, y, w, hh], hit));
            y += hh;
            if open {
                y = self.section(c, sec, &f, w, y) + 6.0 * s;
            }
        }

        if let Some(e) = &self.error {
            let tw = w - 2.0 * m;
            let (_, th) = self.text.measure(&wide(e), Font::Body, tw, true);
            c.texts.push(TextOp { text: wide(e), font: Font::Body, rect: [m, y + 4.0 * s, tw, th], align: LEAD, color: red(c.light), wrap: true, clip: None });
            y += th + 8.0 * s;
        }

        let b = [m, y + 6.0 * s, w - 2.0 * m, 28.0 * s];
        self.button(c, b, &tr("Propriedades do Windows…"), Hit::Properties);
        y + 6.0 * s + 28.0 * s + 14.0 * s
    }

    fn section(&self, c: &mut Canvas, sec: Sec, f: &Facts, w: f32, mut y: f32) -> f32 {
        let s = self.scale;
        let m = M * s;
        let vx = m + LABEL * s + 8.0 * s;
        let vw = (w - vx - m).max(20.0);
        match sec {
            Sec::General => {
                y = self.row(c, y, "Tipo:", &self.kind, vw);
                match self.disk {
                    Some((total, free)) => {
                        y = self.row(c, y, "Capacidade:", &bytes_text(total), vw);
                        y = self.row(c, y, "Disponível:", &bytes_text(free), vw);
                    }
                    None => y = self.row(c, y, "Tamanho:", &self.size_text(), vw),
                }
                // Onde: a pasta do item, com o botão de copiar o caminho completo.
                let place = self.path.parent().unwrap_or(&self.path).to_string_lossy().into_owned();
                let copy = [w - m - 22.0 * s, y, 22.0 * s, LINE * s];
                if self.hot == Some(Hit::CopyPath) || self.pressed == Some(Hit::CopyPath) {
                    fill(&mut c.pm, copy, 5.0 * s, c.pal.hover);
                }
                c.texts.push(op("\u{E8C8}", Font::Icon, copy, CENTER, c.pal.dim, None));
                c.zones.push((copy, Hit::CopyPath));
                y = self.row(c, y, "Onde:", &place, vw - 26.0 * s);
                y = self.row(c, y, "Criado:", &long_date(f.created), vw);
                y = self.row(c, y, "Modificado:", &long_date(f.modified), vw);
                y = self.row(c, y, "Último acesso:", &long_date(f.accessed), vw);
                if self.remote {
                    let t = tr("Arquivo na nuvem, ainda não baixado: abra para baixar.");
                    let (_, th) = self.text.measure(&wide(&t), Font::Small, vw, true);
                    let warn = if c.light { [0.6, 0.38, 0.0, 1.0] } else { [1.0, 0.8, 0.4, 0.95] };
                    c.texts.push(TextOp { text: wide(&t), font: Font::Small, rect: [vx, y + 2.0 * s, vw, th], align: LEAD, color: warn, wrap: true, clip: None });
                    y += th + 6.0 * s;
                }
                y += 4.0 * s;
                // "Somente leitura" numa pasta o Windows usa para outra coisa (pasta personalizada).
                if !self.dir {
                    y = self.checkbox(c, vx, y, &tr("Somente leitura"), f.attrs & FILE_ATTRIBUTE_READONLY.0 != 0, Hit::ReadOnly);
                }
                y = self.checkbox(c, vx, y, &tr("Oculto"), f.attrs & FILE_ATTRIBUTE_HIDDEN.0 != 0, Hit::Hidden);
                y
            }
            Sec::Name => {
                let field = [m, y + 2.0 * s, w - 2.0 * m, 26.0 * s];
                let back = if c.light { [255, 255, 255, 255] } else { [45, 45, 48, 255] };
                fill(&mut c.pm, field, 5.0 * s, back);
                stroke(&mut c.pm, [field[0] + 0.5, field[1] + 0.5, field[2] - 1.0, field[3] - 1.0], 5.0 * s, c.pal.line, 1.0 * s);
                c.name_field = Some(field);
                y + 2.0 * s + 26.0 * s
            }
            Sec::OpenWith => {
                let bw = 92.0 * s;
                let b = [w - m - bw, y + 2.0 * s, bw, 26.0 * s];
                let app = self.app.clone().unwrap_or_else(|| tr("Nenhum app padrão"));
                c.texts.push(op(&app, Font::Body, [m, b[1], (b[0] - m - 8.0 * s).max(0.0), b[3]], LEAD, c.pal.ink, None));
                self.button(c, b, &tr("Alterar…"), Hit::ChangeApp);
                y + 2.0 * s + 26.0 * s
            }
            Sec::Preview => {
                let bw = w - 2.0 * m;
                let max_h = PREVIEW_H * s;
                match self.thumb.as_ref().or(self.icon.as_ref()) {
                    Some(img) => {
                        let (iw, ih) = (img.width() as f32, img.height() as f32);
                        let k = (bw / iw).min(max_h / ih).min(1.0);
                        picture(&mut c.pm, img, [m, y + 4.0 * s, bw, ih * k]);
                        y + 4.0 * s + ih * k + 4.0 * s
                    }
                    None => y + 4.0 * s + 128.0 * s,
                }
            }
            Sec::Details => {
                if self.details.is_empty() {
                    c.texts.push(op(&tr("Carregando…"), Font::Body, [vx, y, vw, LINE * s], LEAD, c.pal.dim, None));
                    return y + LINE * s + 2.0 * s;
                }
                for (label, value) in &self.details {
                    y = self.row(c, y, label, value, vw);
                }
                y
            }
        }
    }

    /// Rótulo à direita da coluna, valor à esquerda (quebrado em linhas se não couber).
    fn row(&self, c: &mut Canvas, y: f32, label: &str, value: &str, vw: f32) -> f32 {
        let s = self.scale;
        let m = M * s;
        let vx = m + LABEL * s + 8.0 * s;
        let lh = LINE * s;
        let text = wide(value);
        let (_, th) = self.text.measure(&text, Font::Body, vw, true);
        let hh = th.max(lh);
        c.texts.push(op(&tr(label), Font::Body, [m, y, LABEL * s, lh], TRAIL, c.pal.dim, None));
        c.texts.push(TextOp { text, font: Font::Body, rect: [vx, y, vw, hh], align: LEAD, color: c.pal.ink, wrap: true, clip: None });
        y + hh + 2.0 * s
    }

    fn checkbox(&self, c: &mut Canvas, x: f32, y: f32, label: &str, on: bool, hit: Hit) -> f32 {
        let s = self.scale;
        let (b, rh) = (14.0 * s, 22.0 * s);
        let by = y + (rh - b) / 2.0;
        let r = [x, by, b, b];
        if on {
            fill(&mut c.pm, r, 3.5 * s, c.pal.accent);
            let mut pb = PathBuilder::new();
            pb.move_to(x + 0.24 * b, by + 0.52 * b);
            pb.line_to(x + 0.43 * b, by + 0.7 * b);
            pb.line_to(x + 0.77 * b, by + 0.3 * b);
            if let Some(p) = pb.finish() {
                let st = Stroke { width: 1.6 * s, line_cap: LineCap::Round, ..Default::default() };
                c.pm.stroke_path(&p, &paint([255, 255, 255, 255]), &st, Transform::identity(), None);
            }
        } else {
            let back = if c.light { [255, 255, 255, 255] } else { [255, 255, 255, 20] };
            fill(&mut c.pm, r, 3.5 * s, back);
            stroke(&mut c.pm, [r[0] + 0.5, r[1] + 0.5, b - 1.0, b - 1.0], 3.5 * s, c.pal.strong, 1.0 * s);
        }
        let tw = self.text.measure(&wide(label), Font::Body, 10_000.0, false).0;
        c.texts.push(op(label, Font::Body, [x + b + 8.0 * s, y, tw + 4.0 * s, rh], LEAD, c.pal.ink, None));
        c.zones.push(([x - 2.0 * s, y, b + 12.0 * s + tw, rh], hit));
        y + rh
    }

    fn button(&self, c: &mut Canvas, b: [f32; 4], label: &str, hit: Hit) {
        let s = self.scale;
        let back = if self.pressed == Some(hit) {
            c.pal.strong
        } else if self.hot == Some(hit) {
            c.pal.hover
        } else {
            c.pal.control
        };
        let base = if c.light { [255, 255, 255, 255] } else { [255, 255, 255, 14] };
        fill(&mut c.pm, b, 6.0 * s, base);
        fill(&mut c.pm, b, 6.0 * s, back);
        stroke(&mut c.pm, [b[0] + 0.5, b[1] + 0.5, b[2] - 1.0, b[3] - 1.0], 6.0 * s, c.pal.line, 1.0 * s);
        c.texts.push(op(label, Font::Body, b, CENTER, c.pal.ink, None));
        c.zones.push((b, hit));
    }
}

/// O que um desenho vai juntando.
struct Canvas<'a> {
    pm: PixmapMut<'a>,
    texts: Vec<TextOp>,
    zones: Vec<([f32; 4], Hit)>,
    name_field: Option<[f32; 4]>,
    pal: Palette,
    light: bool,
}

fn red(light: bool) -> [f32; 4] {
    if light { [0.8, 0.16, 0.1, 1.0] } else { [1.0, 0.47, 0.42, 1.0] }
}

/// Triângulo da seção: para a direita (fechada) ou para baixo (aberta).
fn triangle(pm: &mut PixmapMut, cx: f32, cy: f32, open: bool, s: f32, light: bool) {
    let k = 3.5 * s;
    let mut pb = PathBuilder::new();
    if open {
        pb.move_to(cx - k, cy - k * 0.6);
        pb.line_to(cx + k, cy - k * 0.6);
        pb.line_to(cx, cy + k * 0.8);
    } else {
        pb.move_to(cx - k * 0.6, cy - k);
        pb.line_to(cx + k * 0.8, cy);
        pb.line_to(cx - k * 0.6, cy + k);
    }
    pb.close();
    if let Some(p) = pb.finish() {
        let c = if light { [0, 0, 0, 140] } else { [255, 255, 255, 150] };
        pm.fill_path(&p, &paint(c), FillRule::Winding, Transform::identity(), None);
    }
}

/// `img` ajustada dentro de `area` (sem ampliar), centrada.
fn picture(pm: &mut PixmapMut, img: &Pixmap, [x, y, w, h]: [f32; 4]) {
    let (iw, ih) = (img.width() as f32, img.height() as f32);
    let k = (w / iw).min(h / ih).min(1.0);
    if k <= 0.0 {
        return;
    }
    let (dx, dy) = ((x + (w - iw * k) / 2.0).round(), (y + (h - ih * k) / 2.0).round());
    let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
    pm.draw_pixmap(0, 0, img.as_ref(), &paint, Transform::from_row(k, 0.0, 0.0, k, dx, dy), None);
}

/// Capacidade e espaço livre da unidade.
fn disk(root: &Path) -> Option<(u64, u64)> {
    let (mut free, mut total) = (0u64, 0u64);
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(root.as_os_str()), Some(&mut free), Some(&mut total), None) }.ok()?;
    Some((total, free))
}

// ---- Threads --------------------------------------------------------------------------------

/// Soma o tamanho da pasta e conta os itens (arquivos e pastas, em todos os níveis), avisando
/// a janela a cada 200 ms. Para quando a janela fecha. Junções e links de pasta não são
/// seguidos: contariam de novo o que está em outro lugar, ou entrariam em laço.
fn measure(root: PathBuf, hwnd: isize, stop: Arc<AtomicBool>) {
    let post = |n: u64, bytes: u64, done: bool| -> bool {
        let wp = (n as usize & !DONE) | if done { DONE } else { 0 };
        unsafe { PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_INFO_COUNT, WPARAM(wp), LPARAM(bytes as isize)) }.is_ok()
    };
    let (mut n, mut bytes) = (0u64, 0u64);
    let mut last = Instant::now();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        unsafe {
            let pattern = HSTRING::from(dir.join("*").as_os_str());
            let mut data = WIN32_FIND_DATAW::default();
            let Ok(h) = FindFirstFileExW(&pattern, FindExInfoBasic, &mut data as *mut _ as *mut c_void, FindExSearchNameMatch, None, FIND_FIRST_EX_LARGE_FETCH) else {
                continue;
            };
            loop {
                let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
                let name = &data.cFileName[..len];
                if name != [b'.' as u16] && name != [b'.' as u16, b'.' as u16] {
                    n += 1;
                    let a = data.dwFileAttributes;
                    if a & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
                        bytes += ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64;
                    } else if a & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
                        stack.push(dir.join(OsString::from_wide(name)));
                    }
                }
                if stop.load(Ordering::Relaxed) || FindNextFileW(h, &mut data).is_err() {
                    break;
                }
            }
            let _ = FindClose(h);
        }
        if last.elapsed().as_millis() >= 200 {
            last = Instant::now();
            if !post(n, bytes, false) {
                return;
            }
        }
    }
    post(n, bytes, true);
}

/// Propriedades que o Windows conhece do arquivo (rótulo para `tr`, valor já formatado).
/// `fast`: item de nuvem não baixado, só o que não precisa abrir o arquivo.
fn details(path: &Path, fast: bool) -> Vec<(&'static str, String)> {
    let flags = if fast { GPS_FASTPROPERTIESONLY } else { GPS_DEFAULT };
    let Ok(store) = (unsafe { SHGetPropertyStoreFromParsingName::<_, _, IPropertyStore>(&HSTRING::from(path.as_os_str()), None, flags) }) else {
        return Vec::new();
    };
    let text = |key: &PROPERTYKEY| -> Option<String> {
        unsafe {
            let v = store.GetValue(key).ok()?;
            if v.is_empty() {
                return None;
            }
            let p = PSFormatForDisplayAlloc(key, &v, PDFF_DEFAULT).ok()?;
            let t = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            // Sem as marcas de direção que o Windows põe em volta dos números.
            let t = t?.replace(['\u{200e}', '\u{200f}', '\u{202a}', '\u{202c}'], "").trim().to_string();
            (!t.is_empty()).then_some(t)
        }
    };
    let number = |key: &PROPERTYKEY| -> Option<u32> {
        let v = unsafe { store.GetValue(key) }.ok()?;
        u32::try_from(&v).ok().filter(|&n| n > 0)
    };
    let mut out = Vec::new();
    let video = || Some(format!("{} \u{00d7} {}", number(&PKEY_Video_FrameWidth)?, number(&PKEY_Video_FrameHeight)?));
    if let Some(d) = text(&PKEY_Image_Dimensions).or_else(video) {
        out.push(("Dimensões:", d));
    }
    let keys: [(&'static str, &PROPERTYKEY); 8] = [
        ("Duração:", &PKEY_Media_Duration),
        ("Título:", &PKEY_Title),
        ("Autor:", &PKEY_Author),
        ("Artista:", &PKEY_Music_Artist),
        ("Álbum:", &PKEY_Music_AlbumTitle),
        ("Páginas:", &PKEY_Document_PageCount),
        ("Câmera:", &PKEY_Photo_CameraModel),
        ("Data da foto:", &PKEY_Photo_DateTaken),
    ];
    for (label, key) in keys {
        if let Some(t) = text(key) {
            out.push((label, t));
        }
    }
    out
}

// ---- Mensagens ------------------------------------------------------------------------------

/// Faz o que precisa da janela solta.
fn run(hwnd: HWND, act: Act) {
    match act {
        Act::OpenWith(path) => unsafe {
            let file = HSTRING::from(path.as_os_str());
            // "Alterar…" muda o app padrão do tipo (a caixa "Sempre usar" já vem marcada).
            let info = OPENASINFO {
                pcszFile: PCWSTR(file.as_ptr()),
                pcszClass: PCWSTR::null(),
                oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_REGISTER_EXT | OAIF_FORCE_REGISTRATION,
            };
            let _ = SHOpenWithDialog(Some(hwnd), &info);
            with_info(hwnd, |i| {
                i.app = preview::default_app(&i.path);
                i.update();
            });
        },
        Act::Properties(path) => unsafe {
            if !SHObjectProperties(Some(hwnd), SHOP_FILEPATH, &HSTRING::from(path.as_os_str()), PCWSTR::null()).as_bool() {
                crate::log::line(&format!("finder: propriedades de {} não abriram", path.display()));
            }
        },
        Act::Tag(path, color) => {
            let result = tags::toggle(std::slice::from_ref(&path), color);
            with_info(hwnd, |i| {
                i.error = result.err();
                i.tags = tags::read(&i.path);
                i.update();
            });
            super::tags_changed();
        }
        Act::Rename(path, new) => {
            let (Some(parent), Some(old)) = (path.parent(), path.file_name()) else { return };
            let old = old.to_string_lossy().into_owned();
            // O mesmo renomear do Finder (pelo Shell: o Windows avisa se o nome não vale).
            let done = shell::rename(hwnd, parent, &old, &new);
            with_info(hwnd, |i| {
                if let Some(name) = done {
                    i.path = parent.join(name);
                    i.load();
                    i.start();
                }
                i.reset_edit();
                i.update();
            });
        }
    }
}

unsafe extern "system" fn name_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, parent: usize) -> LRESULT {
    unsafe {
        let parent = HWND(parent as *mut c_void);
        match msg {
            WM_GETDLGCODE => return LRESULT(DLGC_WANTALLKEYS as isize),
            WM_KEYDOWN if wp.0 as u16 == VK_RETURN.0 => {
                let _ = PostMessageW(Some(parent), WM_INFO_NAME, WPARAM(1), LPARAM(0));
                return LRESULT(0);
            }
            WM_KEYDOWN if wp.0 as u16 == VK_ESCAPE.0 => {
                let _ = PostMessageW(Some(parent), WM_INFO_NAME, WPARAM(0), LPARAM(0));
                let _ = SetFocus(Some(parent));
                return LRESULT(0);
            }
            // Sem o "bip" do Enter e do Esc.
            WM_CHAR if wp.0 == 13 || wp.0 == 27 => return LRESULT(0),
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            // Sem barra de título do Windows: a área cliente sobe até o topo.
            WM_NCCALCSIZE if wp.0 != 0 => {
                let params = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                let top = params.rgrc[0].top;
                let r = DefWindowProcW(hwnd, msg, wp, lp);
                params.rgrc[0].top = top;
                r
            }
            WM_NCHITTEST => {
                let r = DefWindowProcW(hwnd, msg, wp, lp);
                // Bordas não redimensionam: a altura segue o conteúdo.
                if (HTLEFT..=HTBOTTOMRIGHT).contains(&(r.0 as u32)) {
                    return LRESULT(HTBORDER as isize);
                }
                if r.0 as u32 != HTCLIENT {
                    return r;
                }
                let mut pt = POINT { x: (lp.0 & 0xffff) as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as i16 as i32 };
                let _ = ScreenToClient(hwnd, &mut pt);
                let (x, y) = (pt.x as f32, pt.y as f32);
                let caption = with_info(hwnd, |i| y < BAR * i.scale && i.zone_at(x, y).is_none()).unwrap_or(false);
                LRESULT(if caption { HTCAPTION } else { HTCLIENT } as isize)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc: HDC = BeginPaint(hwnd, &mut ps);
                with_info(hwnd, |i| {
                    if let Some(b) = &i.buf {
                        let _ = BitBlt(hdc, 0, 0, b.w, b.h, Some(b.memdc), 0, 0, SRCCOPY);
                    }
                });
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_SIZE => {
                with_info(hwnd, |i| {
                    i.clamp_scroll();
                    i.content = i.draw();
                    i.place_edit();
                    let _ = InvalidateRect(Some(hwnd), None, false);
                });
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                let edit = with_info(hwnd, |i| {
                    i.scale = (wp.0 & 0xffff) as f32 / 96.0;
                    if let Ok(t) = Text::new(i.scale) {
                        i.text = t;
                    }
                    if let Some(f) = i.font.take() {
                        let _ = DeleteObject(HGDIOBJ(f.0));
                    }
                    let font = i.font();
                    i.edit.map(|e| (e, font))
                })
                .flatten();
                if let Some((e, font)) = edit {
                    SendMessageW(e, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
                }
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                with_info(hwnd, |i| i.update());
                LRESULT(0)
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED | WM_DWMCOLORIZATIONCOLORCHANGED => {
                theme(hwnd);
                with_info(hwnd, |i| i.update());
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_ACTIVATE => {
                let active = (wp.0 & 0xffff) != 0;
                with_info(hwnd, |i| {
                    i.active = active;
                    // De volta à janela: relê o que pode ter mudado por fora (atributos, app
                    // padrão, etiquetas), sem mexer no nome que está sendo digitado.
                    if active {
                        let typing = i.edit.is_some_and(|e| windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() == e);
                        i.load();
                        if !typing {
                            i.reset_edit();
                        }
                    }
                    i.update();
                });
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_MOUSEMOVE => {
                let (x, y) = super::lparam_xy(lp);
                with_info(hwnd, |i| {
                    if !i.tracking {
                        i.tracking = true;
                        let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    let s = i.scale;
                    let hot = i.zone_at(x, y);
                    let lights = x < 72.0 * s && y < BAR * s;
                    if hot != i.hot || lights != i.lights_hot {
                        i.hot = hot;
                        i.lights_hot = lights;
                        i.update();
                    }
                });
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with_info(hwnd, |i| {
                    i.tracking = false;
                    if i.hot.take().is_some() || std::mem::take(&mut i.lights_hot) {
                        i.update();
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let (x, y) = super::lparam_xy(lp);
                // Clique fora da caixa do nome: ela perde o foco (e volta ao nome atual).
                let _ = SetFocus(Some(hwnd));
                with_info(hwnd, |i| {
                    i.pressed = i.zone_at(x, y);
                    if i.pressed.is_some() {
                        SetCapture(hwnd);
                        i.update();
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = super::lparam_xy(lp);
                let _ = ReleaseCapture();
                let act = with_info(hwnd, |i| {
                    let pressed = i.pressed.take();
                    let act = pressed.filter(|&h| i.zone_at(x, y) == Some(h)).and_then(|h| i.act(h));
                    i.update();
                    act
                })
                .flatten();
                if let Some(a) = act {
                    run(hwnd, a);
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
                with_info(hwnd, |i| {
                    i.scroll -= delta * 48.0 * i.scale;
                    i.clamp_scroll();
                    i.update();
                });
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                if wp.0 as u16 == VK_ESCAPE.0 || (ctrl && wp.0 as u16 == b'W' as u16) {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                LRESULT(0)
            }
            WM_INFO_NAME => {
                let act = with_info(hwnd, |i| {
                    let typed = i.edit_text();
                    if wp.0 == 1 && !typed.is_empty() && typed != i.file {
                        Some(Act::Rename(i.path.clone(), typed))
                    } else {
                        i.reset_edit();
                        None
                    }
                })
                .flatten();
                if let Some(a) = act {
                    let _ = SetFocus(Some(hwnd));
                    run(hwnd, a);
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                // A caixa do nome perdeu o foco sem Enter: volta ao nome atual.
                const EN_KILLFOCUS: usize = 0x0200;
                if wp.0 & 0xffff == NAME_ID && (wp.0 >> 16) & 0xffff == EN_KILLFOCUS {
                    let _ = PostMessageW(Some(hwnd), WM_INFO_NAME, WPARAM(0), LPARAM(0));
                }
                LRESULT(0)
            }
            WM_CTLCOLOREDIT => {
                if crate::light_theme() {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                let hdc = HDC(wp.0 as *mut c_void);
                SetTextColor(hdc, COLORREF(0x00F0F0F0));
                SetBkColor(hdc, COLORREF(0x00302D2D));
                let brush = EDIT_BRUSH.with_borrow_mut(|b| *b.get_or_insert_with(|| CreateSolidBrush(COLORREF(0x00302D2D))));
                LRESULT(brush.0 as isize)
            }
            WM_INFO_IMAGE => {
                let done = Box::from_raw(lp.0 as *mut IconDone);
                let IconDone { key, pixmap } = *done;
                with_info(hwnd, |i| {
                    if key.path != i.path {
                        return;
                    }
                    if key.px == (ICON * i.scale).round() as u32 {
                        i.icon = pixmap;
                    } else {
                        i.thumb = pixmap;
                    }
                    i.update();
                });
                LRESULT(0)
            }
            WM_INFO_COUNT => {
                let (n, bytes, done) = ((wp.0 & !DONE) as u64, lp.0 as u64, wp.0 & DONE != 0);
                with_info(hwnd, |i| {
                    if i.stop.is_some() {
                        i.total = Some((n, bytes, done));
                        i.update();
                    }
                });
                LRESULT(0)
            }
            WM_INFO_DETAILS => {
                let payload = Box::from_raw(lp.0 as *mut Details);
                let (path, found) = *payload;
                with_info(hwnd, |i| {
                    if path == i.path {
                        i.details = found;
                        i.details_done = true;
                        i.update();
                    }
                });
                LRESULT(0)
            }
            WM_DESTROY => {
                let old = INFOS.with(|m| m.borrow_mut().remove(&(hwnd.0 as isize)));
                drop(old);
                super::quit_if_idle();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands() {
        let sep = if crate::i18n::is_english() { "," } else { "." };
        assert_eq!(grouped(7), "7");
        assert_eq!(grouped(1234), format!("1{sep}234"));
        assert_eq!(grouped(1234567), format!("1{sep}234{sep}567"));
    }
}
