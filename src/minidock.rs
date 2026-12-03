//! Janelas minimizadas no dock (como no macOS): ficam antes da Lixeira, na ordem em que foram
//! minimizadas, como miniatura ao vivo do DWM com o ícone do app no canto.
//!
//! A miniatura do DWM é sempre desenhada por cima da janela que a hospeda, então ela vai numa
//! janela própria (a "prateleira") por baixo da janela dos ícones e por cima do vidro. O dock
//! abre um furo na tinta do fundo onde ela aparece; a prateleira é recortada (SetWindowRgn) só
//! nesses retângulos e não fica com o clique: por cima dela o dock tem alfa 1.
//! O espaço abre e fecha em 300 ms. O clique restaura com a animação ao contrário: a miniatura
//! cresce do dock até o lugar da janela, numa janela por cima de tudo, e só então a janela volta.

use std::cell::RefCell;
use std::time::Instant;

use tiny_skia::Pixmap;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_VISIBLE, DwmQueryThumbnailSourceSize,
    DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
};
use windows::Win32::Graphics::Gdi::{
    CombineRgn, CreateRectRgn, CreateRoundRectRgn, DeleteObject, GetMonitorInfoW, HGDIOBJ, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint, MonitorFromRect, RGN_OR, SetWindowRgn,
    ValidateRect,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

/// Abrir/fechar o espaço e o restaurar (segundos).
const GROW: f32 = 0.3;
const RESTORE: f32 = 0.3;

thread_local! {
    /// Janelas minimizadas, na ordem em que foram minimizadas (HWND como número).
    static ORDER: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
    /// Restaurar em andamento.
    static RESTORING: RefCell<Option<Restore>> = const { RefCell::new(None) };
    /// Janela (por cima de tudo) da animação de restaurar.
    static OVERLAY: RefCell<isize> = const { RefCell::new(0) };
}

fn key(h: HWND) -> isize {
    h.0 as isize
}

fn hwnd(k: isize) -> HWND {
    HWND(k as *mut core::ffi::c_void)
}

/// Evento de minimizar (início) ou restaurar (fim) de uma janela.
pub fn on_event(minimized: bool, win: HWND) {
    ORDER.with_borrow_mut(|o| {
        o.retain(|&k| k != key(win));
        if minimized {
            o.push(key(win));
        }
    });
}

/// Janelas minimizadas de `candidates` (as janelas dos apps do dock), na ordem em que foram
/// minimizadas. As que já estavam minimizadas antes (dock aberto depois) entram no fim, na
/// ordem dos apps. `just`: acabou de minimizar (o estado pode ainda não ter mudado).
pub fn ordered(candidates: &[HWND], just: Option<HWND>) -> Vec<HWND> {
    let restoring = RESTORING.with_borrow(|r| r.as_ref().map(|r| r.win));
    let iconic: Vec<HWND> = candidates
        .iter()
        .copied()
        // As escondidas pelo Win+D não entram (seriam todas as janelas de uma vez).
        .filter(|&h| Some(h) != restoring && !crate::desktop::hidden(h))
        .filter(|&h| Some(h) == just || unsafe { IsIconic(h) }.as_bool())
        .collect();
    ORDER.with_borrow_mut(|o| {
        o.retain(|&k| unsafe { IsWindow(Some(hwnd(k))) }.as_bool());
        for h in &iconic {
            if !o.contains(&key(*h)) {
                o.push(key(*h));
            }
        }
        o.iter().map(|&k| hwnd(k)).filter(|h| iconic.contains(h)).collect()
    })
}

/// Monitor onde a janela minimizada volta a aparecer.
pub fn home_monitor(win: HWND) -> HMONITOR {
    let rect = restored_rect(win).unwrap_or_default();
    unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST) }
}

/// Retângulo da janela restaurada, na tela (a posição guardada vem em coordenadas da área de
/// trabalho do monitor principal; maximizada, ocupa a área de trabalho do monitor dela).
fn restored_rect(win: HWND) -> Option<RECT> {
    unsafe {
        let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        GetWindowPlacement(win, &mut wp).ok()?;
        let main = info(MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY))?;
        let (dx, dy) = (main.rcWork.left - main.rcMonitor.left, main.rcWork.top - main.rcMonitor.top);
        let r = wp.rcNormalPosition;
        let r = RECT { left: r.left + dx, top: r.top + dy, right: r.right + dx, bottom: r.bottom + dy };
        if wp.flags.contains(WPF_RESTORETOMAXIMIZED) {
            return info(MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST)).map(|m| m.rcWork);
        }
        Some(r)
    }
}

/// Largura / altura da janela restaurada.
pub fn aspect(win: HWND) -> f32 {
    let r = restored_rect(win).unwrap_or(RECT { left: 0, top: 0, right: 16, bottom: 10 });
    ((r.right - r.left).max(1) as f32 / (r.bottom - r.top).max(1) as f32).clamp(0.4, 3.0)
}

/// Título da janela (balão sobre a miniatura).
pub fn title(win: HWND) -> String {
    let mut buf = [0u16; 512];
    let len = unsafe { GetWindowTextW(win, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..len])
}

fn info(mon: HMONITOR) -> Option<MONITORINFO> {
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool().then_some(mi)
}

// --- Prateleira (uma por dock) ----------------------------------------------------------

/// Uma janela minimizada no dock.
pub struct Mini {
    pub win: HWND,
    /// Ícone do app, no canto da miniatura.
    pub icon: Option<Pixmap>,
    /// Largura / altura da janela.
    pub aspect: f32,
    thumb: isize,
    /// Quanto o espaço está aberto (0..1), animado de `from` até `target`.
    pub grow: f32,
    from: f32,
    pub target: f32,
    start: Instant,
}

impl Mini {
    fn set_target(&mut self, target: f32) {
        if target != self.target {
            self.from = self.grow;
            self.target = target;
            self.start = Instant::now();
        }
    }
}

impl Drop for Mini {
    fn drop(&mut self) {
        if self.thumb != 0 {
            unsafe {
                let _ = DwmUnregisterThumbnail(self.thumb);
            }
        }
    }
}

pub struct Shelf {
    /// Janela das miniaturas (por baixo do dock).
    pub host: HWND,
    pub items: Vec<Mini>,
    /// Último lugar aplicado: posição da janela e retângulos das miniaturas.
    last: Option<(POINT, SIZE, Vec<RECT>)>,
    visible: bool,
}

impl Shelf {
    /// Cria a prateleira dona de `owner` (o vidro do dock: fica acima dele).
    pub fn new(owner: HWND) -> Self {
        Self { host: create_window(w!("ArcDockWinShelf"), Some(owner)), items: Vec::new(), last: None, visible: false }
    }

    /// Acerta as janelas com a lista `wanted` (na ordem): as novas entram no fim abrindo o
    /// espaço, as que saíram fecham o espaço. `icon_for`: ícone do app da janela.
    /// Retorna true se alguma coisa mudou (precisa animar).
    pub fn sync(&mut self, wanted: &[HWND], icon_for: impl Fn(HWND) -> Option<Pixmap>) -> bool {
        let mut changed = false;
        for m in &mut self.items {
            let target = if wanted.contains(&m.win) { 1.0 } else { 0.0 };
            changed |= target != m.target;
            m.set_target(target);
        }
        for &win in wanted {
            if self.items.iter().any(|m| m.win == win) || self.host.is_invalid() {
                continue;
            }
            let Ok(thumb) = (unsafe { DwmRegisterThumbnail(self.host, win) }) else { continue };
            let src = unsafe { DwmQueryThumbnailSourceSize(thumb) }.unwrap_or_default();
            let aspect = if src.cx > 0 && src.cy > 0 {
                src.cx as f32 / src.cy as f32
            } else {
                restored_rect(win).map_or(1.6, |r| (r.right - r.left).max(1) as f32 / (r.bottom - r.top).max(1) as f32)
            };
            self.items.push(Mini {
                win,
                icon: icon_for(win),
                aspect: aspect.clamp(0.4, 3.0),
                thumb,
                grow: 0.0,
                from: 0.0,
                target: 1.0,
                start: Instant::now(),
            });
            changed = true;
        }
        changed
    }

    /// Um quadro da animação de abrir/fechar. Retorna true enquanto alguma está se mexendo.
    pub fn step(&mut self) -> bool {
        let now = Instant::now();
        let mut moving = false;
        for m in &mut self.items {
            let t = (now.saturating_duration_since(m.start).as_secs_f32() / GROW).min(1.0);
            m.grow = m.from + (m.target - m.from) * ease(t);
            moving |= t < 1.0;
        }
        self.items.retain(|m| m.target > 0.0 || m.grow > 0.0);
        moving
    }

    /// Fecha o espaço da janela `win` já (o clique vai restaurá-la).
    pub fn close(&mut self, win: HWND) {
        if let Some(m) = self.items.iter_mut().find(|m| m.win == win) {
            m.set_target(0.0);
        }
    }

    /// Põe a prateleira por baixo do dock `dock`, em `pos` com o tamanho `size`, e as miniaturas
    /// nos retângulos `rects` (coordenadas da janela, um por item) com cantos de raio `radius`.
    pub fn place(&mut self, dock: HWND, pos: POINT, size: SIZE, rects: &[RECT], radius: i32) {
        if self.host.is_invalid() {
            return;
        }
        let any = rects.iter().any(|r| r.right - r.left >= 2 && r.bottom - r.top >= 2);
        if !any {
            self.hide();
            return;
        }
        let same = self.last.as_ref().is_some_and(|(p, s, r)| *p == pos && *s == size && r == rects);
        if same && self.visible {
            return;
        }
        unsafe {
            for (m, r) in self.items.iter().zip(rects) {
                let props = DWM_THUMBNAIL_PROPERTIES {
                    dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY,
                    rcDestination: *r,
                    fVisible: (r.right - r.left >= 2).into(),
                    opacity: 255,
                    ..Default::default()
                };
                let _ = DwmUpdateThumbnailProperties(m.thumb, &props);
            }
            set_region(self.host, rects, radius);
            // Logo abaixo do dock (e, dona do vidro, acima dele).
            let _ = SetWindowPos(self.host, Some(dock), pos.x, pos.y, size.cx, size.cy, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
        self.visible = true;
        self.last = Some((pos, size, rects.to_vec()));
    }

    pub fn hide(&mut self) {
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.host, SW_HIDE);
            }
            self.visible = false;
        }
    }

    /// Libera as miniaturas e a janela (ao desmontar o dock).
    pub fn destroy(&mut self) {
        self.items.clear();
        unsafe {
            let _ = DestroyWindow(self.host);
        }
    }
}

/// Recorta a janela nos retângulos dados, com cantos arredondados.
unsafe fn set_region(win: HWND, rects: &[RECT], radius: i32) {
    unsafe {
        let rgn = CreateRectRgn(0, 0, 0, 0);
        for r in rects.iter().filter(|r| r.right - r.left >= 2) {
            let d = (2 * radius).max(1);
            let part = CreateRoundRectRgn(r.left, r.top, r.right + 1, r.bottom + 1, d, d);
            CombineRgn(Some(rgn), Some(rgn), Some(part), RGN_OR);
            let _ = DeleteObject(HGDIOBJ(part.0));
        }
        // A janela fica com a região (não apagar).
        SetWindowRgn(win, Some(rgn), true);
    }
}

fn ease(t: f32) -> f32 {
    // Ease-in-out cúbica.
    if t < 0.5 { 4.0 * t * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(3) / 2.0 }
}

// --- Restaurar com a animação ao contrário ------------------------------------------------

struct Restore {
    win: HWND,
    thumb: isize,
    /// Da miniatura no dock até a janela, na tela.
    from: RECT,
    to: RECT,
    /// Canto da janela da animação (monitor de destino).
    origin: POINT,
    start: Instant,
    /// Quando a janela foi mandada voltar (fim do movimento).
    shown: Option<Instant>,
}

impl Drop for Restore {
    fn drop(&mut self) {
        unsafe {
            let _ = DwmUnregisterThumbnail(self.thumb);
            let _ = ShowWindow(overlay(), SW_HIDE);
        }
    }
}

fn overlay() -> HWND {
    let k = OVERLAY.with_borrow_mut(|o| {
        if *o == 0 {
            *o = key(create_window(w!("ArcDockWinRestore"), None));
        }
        *o
    });
    hwnd(k)
}

/// Restaurar em andamento: o laço principal chama `frame` a cada quadro.
pub fn busy() -> bool {
    RESTORING.with_borrow(|r| r.is_some())
}

/// Restaura `win` crescendo a miniatura de `from` (na tela) até o lugar da janela.
/// Sem miniatura possível, só restaura.
pub fn restore(win: HWND, from: RECT) {
    RESTORING.with_borrow_mut(|r| r.take());
    let host = overlay();
    let to = restored_rect(win);
    let thumb = (!host.is_invalid()).then(|| unsafe { DwmRegisterThumbnail(host, win) }.ok()).flatten();
    let (Some(to), Some(thumb)) = (to, thumb) else {
        crate::apps::focus_window(win);
        return;
    };
    let mon = info(unsafe { MonitorFromRect(&to, MONITOR_DEFAULTTONEAREST) });
    let area = mon.map_or(to, |m| m.rcMonitor);
    let origin = POINT { x: area.left.min(from.left), y: area.top.min(from.top) };
    let (w, h) = (area.right.max(from.right) - origin.x, area.bottom.max(from.bottom) - origin.y);
    // Sem a animação do Windows ao restaurar: a nossa já levou a janela até o lugar.
    crate::minimize::native_off_for(1500);
    let r = Restore { win, thumb, from, to, origin, start: Instant::now(), shown: None };
    r.apply(0.0);
    unsafe {
        let _ = SetWindowPos(host, Some(HWND_TOPMOST), origin.x, origin.y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }
    RESTORING.with_borrow_mut(|slot| *slot = Some(r));
}

impl Restore {
    fn apply(&self, t: f32) {
        let e = ease(t);
        let lerp = |a: i32, b: i32| (a as f32 + (b - a) as f32 * e).round() as i32;
        let (f, g, o) = (self.from, self.to, self.origin);
        let r = RECT {
            left: lerp(f.left, g.left) - o.x,
            top: lerp(f.top, g.top) - o.y,
            right: lerp(f.right, g.right) - o.x,
            bottom: lerp(f.bottom, g.bottom) - o.y,
        };
        let props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_OPACITY,
            rcDestination: r,
            fVisible: true.into(),
            opacity: 255,
            ..Default::default()
        };
        unsafe {
            let _ = DwmUpdateThumbnailProperties(self.thumb, &props);
            set_region(overlay(), &[r], 0);
        }
    }
}

/// Um quadro do restaurar.
pub fn frame() {
    // (fim do movimento: janela a restaurar, terminou)
    let (show, done) = RESTORING.with_borrow_mut(|slot| {
        let Some(r) = slot.as_mut() else { return (None, false) };
        match r.shown {
            None => {
                let t = (r.start.elapsed().as_secs_f32() / RESTORE).min(1.0);
                r.apply(t);
                if t < 1.0 {
                    return (None, false);
                }
                r.shown = Some(Instant::now());
                (Some(r.win), false)
            }
            // A miniatura fica no lugar até a janela aparecer de fato (ou meio segundo).
            Some(at) => {
                let ms = at.elapsed().as_millis();
                (None, (ms > 60 && !unsafe { IsIconic(r.win) }.as_bool()) || ms > 500)
            }
        }
    });
    // Fora do empréstimo: trazer a janela pode disparar eventos que olham o restaurar.
    if let Some(win) = show {
        crate::apps::focus_window(win);
    }
    if done {
        let r = RESTORING.with_borrow_mut(|slot| slot.take());
        drop(r);
    }
}

// --- Janelas ------------------------------------------------------------------------------

fn create_window(class: windows::core::PCWSTR, owner: Option<HWND>) -> HWND {
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return HWND::default() };
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: module.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let ex = WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP;
        CreateWindowExW(ex, class, class, WS_POPUP, 0, 0, 1, 1, owner, None, Some(module.into()), None).unwrap_or_default()
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            // O clique é do dock (por cima) ou de quem está atrás.
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                let _ = ValidateRect(Some(hwnd), None);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
