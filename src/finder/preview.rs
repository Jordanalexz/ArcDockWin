//! Pré-visualização rápida (barra de espaço): uma janela escura de vidro centrada sobre o
//! Finder, com o item selecionado. Espaço ou Esc fecham; as setas mudam a seleção no Finder e
//! a prévia acompanha.
//!
//! O conteúdo, nesta ordem: o "preview handler" que o Windows tem para o tipo (o mesmo do
//! painel de visualização do Explorador: PDF, Office, texto...), numa thread própria e com
//! tempo-limite; senão a miniatura grande (fotos, vídeos); senão o ícone com nome, tipo,
//! tamanho e data. Arquivo de nuvem ainda não baixado fica só com o ícone: a prévia não o baixa.
//!
//! A janela nunca é ativada (WS_EX_NOACTIVATE): o teclado continua no Finder, que trata
//! Espaço, Esc e as setas. Assim o modo escolher (diálogos Abrir/Salvar) não perde o foco.

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::SeqCst};
use std::sync::{Arc, Mutex, Once};

use tiny_skia::{FilterQuality, Pixmap, PixmapMut, PixmapPaint, Transform};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateSolidBrush, EndPaint, GetMonitorInfoW, HDC, InvalidateRect, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromWindow, PAINTSTRUCT, SRCCOPY, ScreenToClient,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, CLSIDFromString, COINIT_APARTMENTTHREADED, CoCreateInstance,
    CoInitializeEx, CoUninitialize, STGM_READ, STGM_SHARE_DENY_NONE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::Shell::PropertiesSystem::{IInitializeWithFile, IInitializeWithStream};
use windows::Win32::UI::Shell::{
    ASSOCF, ASSOCF_INIT_DEFAULTTOSTAR, ASSOCSTR, ASSOCSTR_FRIENDLYAPPNAME, ASSOCSTR_SHELLEXTENSION, AssocQueryStringW,
    IInitializeWithItem, IPreviewHandler, IPreviewHandlerVisuals, IShellItem, SHCreateItemFromParsingName, SHCreateStreamOnFileEx,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, GUID, HSTRING, Interface, PCWSTR, PWSTR, w};

use super::items::{self, Entry};
use super::shell::{self, IconDone, IconKey, Want};
use super::view::{fill, op};
use crate::i18n::tr;
use crate::panel::{Buffer, Font, Text, TextOp};

const CLASS: PCWSTR = w!("ArcDockWinFinderPreview");
const HOST_CLASS: PCWSTR = w!("ArcDockWinFinderPreviewHost");
/// Ícone ou miniatura pronta (o ponteiro de `IconDone` vai no LPARAM).
const WM_PV_IMAGE: u32 = WM_APP + 1;
/// O preview handler terminou de abrir: WPARAM = número do pedido, LPARAM = 1 se deu certo.
const WM_PV_READY: u32 = WM_APP + 2;
/// Acorda a thread do handler (mensagem de thread): parar ou mudar de tamanho.
const WM_PV_WAKE: u32 = WM_APP + 3;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_HANDLER: usize = 1;
const TIMER_DESTROY: usize = 2;
/// Tempo para o preview handler mostrar o arquivo; depois disso, vale a miniatura ou o ícone.
const HANDLER_TIMEOUT_MS: u32 = 8000;
/// Interface IPreviewHandler, como o registro a usa para achar o handler do tipo.
const PREVIEW_HANDLER: PCWSTR = w!("{8895b1c6-b41f-4c1c-a562-0d564250836f}");

/// Medidas em px a 96 dpi.
const BAR: f32 = 44.0;
const PAD: f32 = 16.0;
const ICON: f32 = 128.0;
/// Lado máximo da miniatura grande.
const MAX_IMAGE: f32 = 1600.0;

/// Cores fixas: a prévia é sempre escura, como no macOS.
const TINT: [u8; 4] = [18, 18, 20, 150];
const SOLID: [u8; 4] = [30, 30, 32, 255];
const INK: [f32; 4] = [1.0, 1.0, 1.0, 0.95];
const DIM: [f32; 4] = [1.0, 1.0, 1.0, 0.6];
const WARN: [f32; 4] = [1.0, 0.8, 0.4, 0.95];

/// O item mostrado (copiado do Finder: a pasta pode ser relida enquanto isso).
#[derive(Clone)]
pub(super) struct Item {
    path: PathBuf,
    name: String,
    kind: String,
    size: u64,
    modified: u64,
    dir: bool,
    cloud: bool,
}

impl Item {
    pub(super) fn new(e: &Entry, folder: &Path) -> Self {
        Self {
            path: e.path(folder),
            name: e.name.clone(),
            kind: e.kind.clone(),
            size: e.size,
            modified: e.modified,
            dir: e.dir,
            cloud: e.cloud,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Stage {
    /// Esperando o preview handler (enquanto isso, o ícone e os dados).
    Loading,
    /// O handler desenha na janela-filha.
    Handler,
    /// Esperando a miniatura grande.
    Thumb,
    /// Miniatura grande na tela.
    Image,
    /// Ícone grande, nome, tipo, tamanho e data.
    Info,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Close,
    Open,
}

struct Preview {
    hwnd: HWND,
    owner: HWND,
    scale: f32,
    text: Text,
    buf: Option<Buffer>,
    item: Item,
    stage: Stage,
    /// Preview handler abrindo ou na tela.
    job: Option<Arc<Job>>,
    seq: u64,
    icon: Option<Pixmap>,
    image: Option<Pixmap>,
    /// Programa padrão do tipo, para o botão "Abrir com".
    app: Option<String>,
    /// O usuário mudou o tamanho: a janela não se ajusta mais ao conteúdo.
    user_sized: bool,
    /// Vidro na janela toda (false: só na barra de título, com o handler na tela).
    glass_all: Option<bool>,
    zones: Vec<([f32; 4], Hit)>,
    hot: Option<Hit>,
    pressed: Option<Hit>,
    tracking: bool,
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop_job();
        shell::cancel_icons(self.hwnd);
    }
}

thread_local! {
    static PV: RefCell<Option<Preview>> = const { RefCell::new(None) };
}

fn with_pv<R>(f: impl FnOnce(&mut Preview) -> R) -> Option<R> {
    PV.with(|p| {
        // try_borrow_mut: o Windows pode chamar o wndproc de novo dentro de uma chamada nossa.
        let mut guard = p.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    })
}

/// Como [`with_pv`], só se a prévia aberta é `hwnd` (e não uma que está fechando).
fn with_mine<R>(hwnd: HWND, f: impl FnOnce(&mut Preview) -> R) -> Option<R> {
    with_pv(|p| (p.hwnd == hwnd).then(|| f(p))).flatten()
}

// ---- O que o Finder chama ---------------------------------------------------------------

/// A prévia está aberta sobre esta janela do Finder?
pub(super) fn is_open(owner: HWND) -> bool {
    with_pv(|p| p.owner == owner).unwrap_or(false)
}

/// A prévia já mostra `path`? (o Finder pergunta a cada redesenho)
pub(super) fn showing(path: &Path) -> bool {
    with_pv(|p| p.item.path == path).unwrap_or(true)
}

/// Abre a prévia de `item` centrada sobre `owner`.
pub(super) fn open(owner: HWND, item: Item) {
    close();
    let Some(hwnd) = create(owner) else { return };
    let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
    let Ok(text) = Text::new(scale) else {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return;
    };
    let p = Preview {
        hwnd,
        owner,
        scale,
        text,
        buf: None,
        item: item.clone(),
        stage: Stage::Info,
        job: None,
        seq: 0,
        icon: None,
        image: None,
        app: None,
        user_sized: false,
        glass_all: None,
        zones: Vec::new(),
        hot: None,
        pressed: None,
        tracking: false,
    };
    let placed = PV.with(|s| match s.try_borrow_mut() {
        Ok(mut slot) => {
            *slot = Some(p);
            true
        }
        Err(_) => false,
    });
    if !placed {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return;
    }
    with_pv(|p| p.load(item));
    refit(hwnd);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        // Moldura como ativa desde já (ela nunca recebe o foco).
        SendMessageW(hwnd, WM_NCACTIVATE, Some(WPARAM(1)), Some(LPARAM(0)));
    }
}

/// Troca o item da prévia aberta sobre `owner` (a seleção mudou no Finder).
pub(super) fn show(owner: HWND, item: Item) {
    let Some(hwnd) = with_pv(|p| {
        if p.owner != owner || p.item.path == item.path {
            return None;
        }
        p.load(item);
        Some(p.hwnd)
    })
    .flatten() else {
        return;
    };
    refit(hwnd);
}

/// Fecha a prévia (se houver uma aberta).
pub(super) fn close() {
    let Some(p) = PV.with(|s| s.try_borrow_mut().ok().and_then(|mut slot| slot.take())) else { return };
    let hwnd = p.hwnd;
    // Para o handler: a thread dele descarrega e fecha a janela-filha.
    drop(p);
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
        // Destrói um pouco depois, com a janela ainda de pé enquanto o handler descarrega.
        SetTimer(Some(hwnd), TIMER_DESTROY, 500, None);
    }
}

// ---- Janela -------------------------------------------------------------------------------

fn register() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        // Fundo da janela-filha do handler: escuro, para não piscar branco enquanto ele desenha.
        let host = WNDCLASSW {
            lpfnWndProc: Some(host_proc),
            hInstance: module.into(),
            lpszClassName: HOST_CLASS,
            hbrBackground: CreateSolidBrush(COLORREF(0x0020_1E1E)),
            ..Default::default()
        };
        RegisterClassW(&host);
    });
}

fn create(owner: HWND) -> Option<HWND> {
    register();
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let mut r = RECT::default();
        GetWindowRect(owner, &mut r).ok()?;
        let (cx, cy) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
        // Sem WS_SYSMENU: nada de botões do Windows. Dona: o Finder (fica por cima dele).
        let style = WS_OVERLAPPED | WS_CAPTION | WS_THICKFRAME;
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            CLASS,
            w!(""),
            style | WS_CLIPCHILDREN,
            cx - 50,
            cy - 50,
            100,
            100,
            Some(owner),
            None,
            Some(module.into()),
            None,
        )
        .ok()?;
        let dark = BOOL(1);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        let backdrop = DWMSBT_TRANSIENTWINDOW;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &backdrop as *const _ as *const c_void, 4);
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const c_void, 4);
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        Some(hwnd)
    }
}

/// Ajusta a janela ao conteúdo (mantendo o centro) e redesenha.
fn refit(hwnd: HWND) {
    if let Some(Some((w, h))) = with_pv(|p| p.wanted_size()) {
        unsafe {
            let mut r = RECT::default();
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if GetWindowRect(hwnd, &mut r).is_ok() && GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
                let work = mi.rcWork;
                let x = ((r.left + r.right) / 2 - w / 2).clamp(work.left, (work.right - w).max(work.left));
                let y = ((r.top + r.bottom) / 2 - h / 2).clamp(work.top, (work.bottom - h).max(work.top));
                if (x, y, w, h) != (r.left, r.top, r.right - r.left, r.bottom - r.top) {
                    let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                }
            }
        }
    }
    with_pv(|p| p.layout());
}

impl Preview {
    /// Começa a mostrar `item`: handler, miniatura ou dados, nessa ordem.
    fn load(&mut self, item: Item) {
        self.stop_job();
        shell::cancel_icons(self.hwnd);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_HANDLER);
            let _ = SetWindowTextW(self.hwnd, &HSTRING::from(item.name.as_str()));
        }
        self.seq += 1;
        self.icon = None;
        self.image = None;
        self.app = if item.dir { None } else { default_app(&item.path) };
        // Arquivo de nuvem: a miniatura só se já estiver no cache (não baixa); senão o ícone.
        let px = (ICON * self.scale).round() as u32;
        let want = if item.cloud { Want::Cached } else { Want::Icon };
        shell::request_icon(self.hwnd, WM_PV_IMAGE, IconKey { path: item.path.clone(), px, want });
        // Pasta e arquivo de nuvem não baixado: só os dados (abrir o arquivo o baixaria).
        let simple = item.dir || item.cloud;
        let handler = if simple { None } else { handler_for(&item.path) };
        self.item = item;
        self.stage = match handler {
            _ if simple => Stage::Info,
            Some(clsid) if self.start_job(clsid) => Stage::Loading,
            _ => self.request_image(),
        };
    }

    /// Abre o preview handler numa thread própria (pode demorar ou travar).
    fn start_job(&mut self, clsid: GUID) -> bool {
        let job = Arc::new(Job {
            seq: self.seq,
            parent: self.hwnd.0 as isize,
            path: self.item.path.clone(),
            clsid,
            tid: AtomicU32::new(0),
            host: AtomicIsize::new(0),
            quit: AtomicBool::new(false),
            rect: Mutex::new((self.content_rect(), false)),
        });
        let worker = job.clone();
        if std::thread::Builder::new().name("finder-preview".into()).spawn(move || handler_thread(worker)).is_err() {
            return false;
        }
        self.job = Some(job);
        unsafe {
            SetTimer(Some(self.hwnd), TIMER_HANDLER, HANDLER_TIMEOUT_MS, None);
        }
        true
    }

    fn stop_job(&mut self) {
        if let Some(job) = self.job.take() {
            job.stop();
        }
    }

    /// Pede a miniatura grande (sem cair no ícone: sem miniatura, ficam os dados).
    fn request_image(&mut self) -> Stage {
        let work = self.work_area();
        let side = ((work.right - work.left).max(work.bottom - work.top) as f32).min(MAX_IMAGE).max(256.0);
        shell::request_icon(self.hwnd, WM_PV_IMAGE, IconKey { path: self.item.path.clone(), px: side as u32, want: Want::Large });
        Stage::Thumb
    }

    /// Resposta do handler. Devolve true se a janela deve se ajustar ao novo conteúdo.
    fn ready(&mut self, seq: u64, ok: bool) -> bool {
        if self.stage != Stage::Loading || self.job.as_ref().is_none_or(|j| j.seq != seq) {
            return false;
        }
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_HANDLER);
        }
        if ok {
            self.stage = Stage::Handler;
            // Primeiro o vidro sai de baixo da área do handler, depois a janela-filha aparece.
            self.layout();
            if let Some(host) = self.job.as_ref().map(|j| j.host.load(SeqCst)).filter(|&h| h != 0) {
                unsafe {
                    let _ = ShowWindowAsync(HWND(host as *mut c_void), SW_SHOWNA);
                }
            }
            false
        } else {
            self.fallback();
            true
        }
    }

    /// O handler falhou ou demorou demais: miniatura, senão os dados.
    fn fallback(&mut self) {
        self.stop_job();
        self.stage = self.request_image();
    }

    fn image_done(&mut self, key: IconKey, pixmap: Option<Pixmap>) -> bool {
        if key.path != self.item.path {
            return false;
        }
        if key.want != Want::Large {
            self.icon = pixmap;
            return false;
        }
        if self.stage != Stage::Thumb {
            return false;
        }
        self.stage = if pixmap.is_some() { Stage::Image } else { Stage::Info };
        self.image = pixmap;
        true
    }

    fn work_area(&self) -> RECT {
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        unsafe {
            let _ = GetMonitorInfoW(MonitorFromWindow(self.owner, MONITOR_DEFAULTTONEAREST), &mut mi);
        }
        mi.rcWork
    }

    /// Tamanho da janela para o conteúdo (None: fica como está).
    fn wanted_size(&self) -> Option<(i32, i32)> {
        if self.user_sized || self.stage == Stage::Thumb {
            return None;
        }
        let s = self.scale;
        let work = self.work_area();
        let (mw, mh) = ((work.right - work.left) as f32 * 0.85, (work.bottom - work.top) as f32 * 0.85);
        let (bar, pad) = (BAR * s, PAD * s);
        let (w, h) = match (&self.stage, &self.image) {
            (Stage::Image, Some(img)) => {
                let (iw, ih) = (img.width() as f32, img.height() as f32);
                let k = ((mw - 2.0 * pad) / iw).min((mh - bar - 2.0 * pad) / ih).min(1.0);
                ((iw * k + 2.0 * pad).max(380.0 * s), ih * k + bar + 2.0 * pad)
            }
            // Documento (PDF, Office, texto): o tamanho não se sabe antes; um retrato largo.
            (Stage::Loading | Stage::Handler, _) => (860.0 * s, 680.0 * s),
            _ => (600.0 * s, 300.0 * s),
        };
        Some((w.min(mw).round() as i32, h.min(mh).max(200.0 * s).round() as i32))
    }

    /// Área do conteúdo, abaixo da barra de título (coordenadas da janela).
    fn content_rect(&self) -> RECT {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        rc.top = ((BAR * self.scale).round() as i32).min(rc.bottom);
        rc
    }

    /// Depois de mudar o tamanho ou o conteúdo: vidro, janela do handler e desenho.
    fn layout(&mut self) {
        let rc = self.content_rect();
        if let Some(job) = &self.job {
            job.resize(rc);
        }
        // O vidro deixa transparente o que é desenhado sem alfa (o GDI dos handlers): com o
        // handler na tela, só a barra de título fica de vidro.
        let all = self.stage != Stage::Handler;
        if self.glass_all != Some(all) {
            self.glass_all = Some(all);
            let m = if all { MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 } } else { MARGINS { cyTopHeight: rc.top, ..Default::default() } };
            unsafe {
                let _ = DwmExtendFrameIntoClientArea(self.hwnd, &m);
            }
        }
        self.redraw();
    }

    fn redraw(&mut self) {
        draw(self);
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    fn zone_at(&self, x: f32, y: f32) -> Option<Hit> {
        self.zones.iter().rev().find(|(r, _)| x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]).map(|z| z.1)
    }
}

/// Programa ou atalho: se abre sozinho, sem app padrão.
pub(super) fn is_program(path: &Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    ["exe", "lnk", "bat", "cmd", "com", "msi", "url", "appref-ms"].contains(&ext.as_str())
}

/// Programa que abre o tipo ("Fotos", "Microsoft Edge"), para o botão.
pub(super) fn default_app(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_string_lossy().to_lowercase();
    // Programas e atalhos se abrem sozinhos: o botão fica só "Abrir".
    if is_program(path) {
        return None;
    }
    assoc(ASSOCF(0), ASSOCSTR_FRIENDLYAPPNAME, &format!(".{ext}"), PCWSTR::null())
}

/// CLSID do preview handler registrado para o tipo do arquivo.
fn handler_for(path: &Path) -> Option<GUID> {
    let ext = format!(".{}", path.extension()?.to_string_lossy());
    let clsid = assoc(ASSOCF_INIT_DEFAULTTOSTAR, ASSOCSTR_SHELLEXTENSION, &ext, PREVIEW_HANDLER)?;
    unsafe { CLSIDFromString(&HSTRING::from(clsid)) }.ok()
}

fn assoc(flags: ASSOCF, what: ASSOCSTR, ext: &str, extra: PCWSTR) -> Option<String> {
    let mut buf = [0u16; 260];
    let mut len = buf.len() as u32;
    unsafe { AssocQueryStringW(flags, what, &HSTRING::from(ext), extra, Some(PWSTR(buf.as_mut_ptr())), &mut len) }.ok().ok()?;
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let text = String::from_utf16_lossy(&buf[..n]).trim().to_string();
    (!text.is_empty()).then_some(text)
}

// ---- Preview handler (numa thread por arquivo) ------------------------------------------

/// Um arquivo aberto no preview handler. A thread é dele: um handler que trava não trava o
/// Finder, e o próximo arquivo ganha outra thread.
struct Job {
    seq: u64,
    /// Janela da prévia (mãe da janela-filha do handler).
    parent: isize,
    path: PathBuf,
    clsid: GUID,
    /// Thread do handler, para acordá-la (0 até ela ter fila de mensagens).
    tid: AtomicU32,
    /// Janela-filha onde o handler desenha.
    host: AtomicIsize,
    quit: AtomicBool,
    /// Área do conteúdo e se mudou desde a última vez que a thread olhou.
    rect: Mutex<(RECT, bool)>,
}

impl Job {
    fn stop(&self) {
        self.quit.store(true, SeqCst);
        // Esconde já: a thread pode levar um tempo para fechar a janela-filha.
        let host = self.host.load(SeqCst);
        if host != 0 {
            unsafe {
                let _ = ShowWindowAsync(HWND(host as *mut c_void), SW_HIDE);
            }
        }
        self.wake();
    }

    fn quit(&self) -> bool {
        self.quit.load(SeqCst)
    }

    fn wake(&self) {
        let tid = self.tid.load(SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_PV_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn resize(&self, rc: RECT) {
        let mut r = self.rect.lock().unwrap_or_else(|e| e.into_inner());
        if r.0 != rc {
            *r = (rc, true);
            drop(r);
            self.wake();
        }
    }

    /// Área nova, se mudou desde a última chamada.
    fn take_rect(&self) -> Option<RECT> {
        let mut r = self.rect.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut r.1).then_some(r.0)
    }

    fn current_rect(&self) -> RECT {
        self.rect.lock().unwrap_or_else(|e| e.into_inner()).0
    }
}

fn handler_thread(job: Arc<Job>) {
    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // Cria a fila de mensagens antes de publicar o id da thread (PostThreadMessage precisa
        // dela). Quem para o pedido grava `quit` antes de ler o id; aqui é o contrário: um dos
        // dois sempre vê o outro.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        job.tid.store(GetCurrentThreadId(), SeqCst);
        let parent = HWND(job.parent as *mut c_void);
        let r = job.current_rect();
        // Escondida até o handler terminar: quem mostra é a janela da prévia.
        let host = CreateWindowExW(
            WS_EX_NOPARENTNOTIFY,
            HOST_CLASS,
            w!(""),
            WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            Some(parent),
            None,
            None,
            None,
        )
        .ok();
        if let Some(h) = host {
            job.host.store(h.0 as isize, SeqCst);
        }
        let handler = host.filter(|_| !job.quit()).and_then(|h| start_handler(&job, h));
        let _ = PostMessageW(Some(parent), WM_PV_READY, WPARAM(job.seq as usize), LPARAM(handler.is_some() as isize));
        if let (Some(handler), Some(host)) = (&handler, host) {
            // O handler (quando roda neste processo) precisa das mensagens desta thread para
            // desenhar; por aqui também chegam o pedido de parar e os tamanhos novos.
            loop {
                if let Some(r) = job.take_rect() {
                    let (w, h) = (r.right - r.left, r.bottom - r.top);
                    let _ = SetWindowPos(host, None, r.left, r.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                    let _ = handler.SetRect(&RECT { left: 0, top: 0, right: w, bottom: h });
                }
                if job.quit() || !GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    break;
                }
                if msg.message != WM_PV_WAKE {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            let _ = handler.Unload();
        }
        drop(handler);
        if let Some(h) = host {
            job.host.store(0, SeqCst);
            let _ = DestroyWindow(h);
        }
        if com.is_ok() {
            CoUninitialize();
        }
    }
}

/// Cria o handler (de preferência fora do processo, no hospedeiro do Windows: se ele cair,
/// o Finder fica de pé), entrega o arquivo e manda desenhar em `host`.
unsafe fn start_handler(job: &Job, host: HWND) -> Option<IPreviewHandler> {
    unsafe {
        let handler: IPreviewHandler = CoCreateInstance(&job.clsid, None, CLSCTX_LOCAL_SERVER)
            .or_else(|_| CoCreateInstance(&job.clsid, None, CLSCTX_INPROC_SERVER))
            .ok()?;
        if !initialize(&handler, &job.path) || job.quit() {
            return None;
        }
        // Quem aceita (o de texto, por exemplo) desenha no escuro, como a janela.
        if let Ok(v) = handler.cast::<IPreviewHandlerVisuals>() {
            let _ = v.SetBackgroundColor(COLORREF(0x0020_1E1E));
            let _ = v.SetTextColor(COLORREF(0x00F0_F0F0));
        }
        let mut rc = RECT::default();
        let _ = GetClientRect(host, &mut rc);
        let shown = handler.SetWindow(host, &rc).is_ok() && handler.DoPreview().is_ok();
        if !shown {
            let _ = handler.Unload();
            return None;
        }
        Some(handler)
    }
}

/// Entrega o arquivo ao handler: pelo caminho, senão por um fluxo de leitura, senão pelo item.
unsafe fn initialize(handler: &IPreviewHandler, path: &Path) -> bool {
    let file = HSTRING::from(path.as_os_str());
    unsafe {
        if let Ok(i) = handler.cast::<IInitializeWithFile>()
            && i.Initialize(&file, STGM_READ.0).is_ok()
        {
            return true;
        }
        if let Ok(i) = handler.cast::<IInitializeWithStream>()
            && let Ok(stream) = SHCreateStreamOnFileEx(&file, (STGM_READ.0) | STGM_SHARE_DENY_NONE.0, 0, false, None)
            && i.Initialize(&stream, STGM_READ.0).is_ok()
        {
            return true;
        }
        if let Ok(i) = handler.cast::<IInitializeWithItem>()
            && let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&file, None)
            && i.Initialize(&item, STGM_READ.0).is_ok()
        {
            return true;
        }
    }
    false
}

// ---- Desenho ------------------------------------------------------------------------------

fn draw(p: &mut Preview) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(p.hwnd, &mut rc);
    }
    let (bw, bh) = (rc.right, rc.bottom);
    if bw <= 0 || bh <= 0 {
        return;
    }
    if p.buf.as_ref().is_none_or(|b| b.w != bw || b.h != bh) {
        p.buf = None;
        p.buf = Buffer::new(bw, bh);
    }
    let Some(buf) = &p.buf else { return };
    let (memdc, bits) = (buf.memdc, buf.bits);
    let bytes = unsafe { std::slice::from_raw_parts_mut(bits, (bw * bh * 4) as usize) };
    bytes.fill(0);
    let Some(mut pm) = PixmapMut::from_bytes(bytes, bw as u32, bh as u32) else { return };
    let s = p.scale;
    let (w, h) = (bw as f32, bh as f32);
    let bar = (BAR * s).round();
    let mut texts: Vec<TextOp> = Vec::new();
    let mut zones = Vec::new();

    // Vidro escurecido; com o handler, o conteúdo é opaco (a janela-filha fica por cima).
    fill(&mut pm, [0.0, 0.0, w, h], 0.0, TINT);
    fill(&mut pm, [0.0, 0.0, w, bar], 0.0, [255, 255, 255, 10]);
    fill(&mut pm, [0.0, bar - 1.0, w, 1.0], 0.0, [255, 255, 255, 28]);
    if p.stage == Stage::Handler {
        fill(&mut pm, [0.0, bar, w, h - bar], 0.0, SOLID);
    }

    // Barra de título: fechar, nome e "Abrir com".
    let btn = 28.0 * s;
    let by = (bar - btn) / 2.0;
    let back = |hit: Hit| {
        if p.pressed == Some(hit) {
            [255, 255, 255, 16]
        } else if p.hot == Some(hit) {
            [255, 255, 255, 40]
        } else {
            [255, 255, 255, 0]
        }
    };
    let close = [10.0 * s, by, btn, btn];
    fill(&mut pm, close, 6.0 * s, back(Hit::Close));
    texts.push(op("\u{E711}", Font::Icon, close, super::view::CENTER, INK, None));
    zones.push((close, Hit::Close));
    let mut right = w - 10.0 * s;
    if !p.item.dir {
        let label = match &p.app {
            Some(app) => tr("Abrir com {app}").replace("{app}", app),
            None => tr("Abrir"),
        };
        let tw = p.text.measure(&label.encode_utf16().collect::<Vec<u16>>(), Font::Body, 10_000.0, false).0;
        let ow = (tw + 24.0 * s).min(w * 0.45);
        let open = [right - ow, by, ow, btn];
        let [r, g, b, a] = back(Hit::Open);
        fill(&mut pm, open, 6.0 * s, [r, g, b, a.max(24)]);
        texts.push(op(&label, Font::Body, [open[0] + 10.0 * s, by, ow - 20.0 * s, btn], super::view::CENTER, INK, None));
        zones.push((open, Hit::Open));
        right = open[0];
    }
    let nx = close[0] + btn + 10.0 * s;
    texts.push(op(&p.item.name, Font::Bold, [nx, 0.0, (right - 10.0 * s - nx).max(0.0), bar], super::view::CENTER, INK, None));

    // Conteúdo.
    let area = [PAD * s, bar + PAD * s, w - 2.0 * PAD * s, h - bar - 2.0 * PAD * s];
    match (p.stage, &p.image) {
        (Stage::Handler, _) => {}
        (Stage::Image, Some(img)) => picture(&mut pm, img, area, FilterQuality::Bicubic),
        _ => info(p, &mut pm, &mut texts, area),
    }
    p.text.draw(memdc, bw, bh, &texts);
    p.zones = zones;
}

/// `img` ajustada dentro de `area` (sem ampliar), centrada.
fn picture(pm: &mut PixmapMut, img: &Pixmap, [x, y, w, h]: [f32; 4], quality: FilterQuality) {
    let (iw, ih) = (img.width() as f32, img.height() as f32);
    let k = (w / iw).min(h / ih).min(1.0);
    if k <= 0.0 {
        return;
    }
    let (dw, dh) = (iw * k, ih * k);
    let (dx, dy) = ((x + (w - dw) / 2.0).round(), (y + (h - dh) / 2.0).round());
    let paint = PixmapPaint { quality, ..Default::default() };
    pm.draw_pixmap(0, 0, img.as_ref(), &paint, Transform::from_row(k, 0.0, 0.0, k, dx, dy), None);
}

/// Ícone grande à esquerda; nome, tipo e tamanho, data e avisos à direita.
fn info(p: &Preview, pm: &mut PixmapMut, texts: &mut Vec<TextOp>, [x, y, w, h]: [f32; 4]) {
    let s = p.scale;
    let it = &p.item;
    let icon = (ICON * s).min(h).min(w * 0.35);
    let gap = 20.0 * s;
    let mut lines: Vec<(String, Font, [f32; 4])> = vec![(it.name.clone(), Font::Title, INK)];
    let mut kind = it.kind.clone();
    if !it.dir {
        if !kind.is_empty() {
            kind.push_str(" \u{2014} ");
        }
        kind.push_str(&items::format_size(it.size));
    }
    if !kind.is_empty() {
        lines.push((kind, Font::Body, DIM));
    }
    let date = items::format_date(it.modified);
    if !date.is_empty() {
        lines.push((format!("{}: {date}", tr("Data de Modificação")), Font::Body, DIM));
    }
    if it.cloud {
        lines.push((tr("Arquivo na nuvem, ainda não baixado: abra para baixar."), Font::Body, WARN));
    }
    let max_tw = (w - icon - gap).max(40.0 * s);
    let tw = lines
        .iter()
        .map(|(t, f, _)| p.text.measure(&t.encode_utf16().collect::<Vec<u16>>(), *f, 10_000.0, false).0)
        .fold(0.0f32, f32::max)
        .min(max_tw);
    let line_h = 22.0 * s;
    let block_h = line_h * lines.len() as f32 + 4.0 * s;
    let left = x + ((w - icon - gap - tw) / 2.0).max(0.0);
    let cy = y + h / 2.0;
    if let Some(img) = &p.icon {
        picture(pm, img, [left, cy - icon / 2.0, icon, icon], FilterQuality::Bilinear);
    }
    let mut ty = cy - block_h / 2.0;
    for (i, (t, f, c)) in lines.iter().enumerate() {
        texts.push(op(t, *f, [left + icon + gap, ty, tw + 2.0 * s, line_h], super::view::LEAD, *c, None));
        ty += line_h + if i == 0 { 4.0 * s } else { 0.0 };
    }
}

/// Janela-filha do handler: só o comportamento padrão.
unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

// ---- Mensagens ----------------------------------------------------------------------------

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let mine = || with_mine(hwnd, |_| ()).is_some();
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
                if r.0 as u32 != HTCLIENT {
                    return r;
                }
                let mut pt = POINT { x: (lp.0 & 0xffff) as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as i16 as i32 };
                let _ = ScreenToClient(hwnd, &mut pt);
                let f = super::frame(hwnd);
                if pt.y < f {
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    return LRESULT(if pt.x < 2 * f {
                        HTTOPLEFT
                    } else if pt.x > rc.right - 2 * f {
                        HTTOPRIGHT
                    } else {
                        HTTOP
                    } as isize);
                }
                let (x, y) = (pt.x as f32, pt.y as f32);
                let caption = with_mine(hwnd, |p| y < BAR * p.scale && p.zone_at(x, y).is_none()).unwrap_or(false);
                LRESULT(if caption { HTCAPTION } else { HTCLIENT } as isize)
            }
            // Nunca ativa: o teclado fica no Finder.
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            // A moldura sempre como ativa (o vidro não vira cor lisa), sem repintar a borda.
            WM_NCACTIVATE => DefWindowProcW(hwnd, msg, WPARAM(1), LPARAM(-1)),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc: HDC = BeginPaint(hwnd, &mut ps);
                with_mine(hwnd, |p| {
                    if let Some(b) = &p.buf {
                        let _ = BitBlt(hdc, 0, 0, b.w, b.h, Some(b.memdc), 0, 0, SRCCOPY);
                    }
                });
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_SIZING => {
                with_mine(hwnd, |p| p.user_sized = true);
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_SIZE => {
                if mine() {
                    with_mine(hwnd, |p| p.layout());
                }
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(lp.0 as *mut MINMAXINFO);
                let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
                info.ptMinTrackSize = POINT { x: (360.0 * s) as i32, y: (200.0 * s) as i32 };
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                with_mine(hwnd, |p| {
                    p.scale = (wp.0 & 0xffff) as f32 / 96.0;
                    if let Ok(t) = Text::new(p.scale) {
                        p.text = t;
                    }
                });
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let (x, y) = super::lparam_xy(lp);
                with_mine(hwnd, |p| {
                    if !p.tracking {
                        p.tracking = true;
                        let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    let hot = p.zone_at(x, y);
                    if hot != p.hot {
                        p.hot = hot;
                        p.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with_mine(hwnd, |p| {
                    p.tracking = false;
                    if p.hot.take().is_some() {
                        p.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = super::lparam_xy(lp);
                with_mine(hwnd, |p| {
                    p.pressed = p.zone_at(x, y);
                    if p.pressed.is_some() {
                        SetCapture(hwnd);
                        p.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = super::lparam_xy(lp);
                let _ = ReleaseCapture();
                let act = with_mine(hwnd, |p| {
                    let pressed = p.pressed.take();
                    p.redraw();
                    pressed.filter(|&h| p.zone_at(x, y) == Some(h)).map(|h| (h, p.owner, p.item.path.clone()))
                })
                .flatten();
                match act {
                    Some((Hit::Close, ..)) => close(),
                    Some((Hit::Open, owner, path)) => {
                        close();
                        shell::open(owner, &path);
                    }
                    None => {}
                }
                LRESULT(0)
            }
            WM_PV_IMAGE => {
                let done = Box::from_raw(lp.0 as *mut IconDone);
                let IconDone { key, pixmap } = *done;
                let fit = with_mine(hwnd, |p| {
                    let fit = p.image_done(key, pixmap);
                    if !fit {
                        p.redraw();
                    }
                    fit
                });
                if fit == Some(true) {
                    refit(hwnd);
                }
                LRESULT(0)
            }
            WM_PV_READY => {
                if with_mine(hwnd, |p| p.ready(wp.0 as u64, lp.0 != 0)) == Some(true) {
                    refit(hwnd);
                }
                LRESULT(0)
            }
            WM_TIMER => {
                let _ = KillTimer(Some(hwnd), wp.0);
                if wp.0 == TIMER_DESTROY {
                    if !mine() {
                        let _ = DestroyWindow(hwnd);
                    }
                } else if with_mine(hwnd, |p| {
                    // O handler demorou demais: fica a miniatura ou os dados.
                    let late = p.stage == Stage::Loading;
                    if late {
                        p.fallback();
                    }
                    late
                }) == Some(true)
                {
                    refit(hwnd);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                // Fechada junto com o Finder (janela dona): solta o estado.
                if mine() {
                    let old = PV.with(|s| s.try_borrow_mut().ok().and_then(|mut slot| slot.take()));
                    drop(old);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
