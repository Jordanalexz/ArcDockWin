//! Clique no papel de parede perto do dock mostra a área de trabalho (Win+D); outro clique
//! no mesmo lugar traz as janelas de volta.
//!
//! O gancho de mouse só anota onde o botão desceu e subiu: nada de `WindowFromPoint` ou UI
//! Automation dentro dele, que travaria o ponteiro do sistema inteiro enquanto responde. A
//! conferência (é a área de trabalho? perto do dock? fora dos ícones?) roda noutra thread.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::mpsc::{Sender, channel};

use crate::side::Side;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, PtInRect};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, UIA_ListItemControlTypeId};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, FindWindowExW, GA_ROOT, GW_OWNER, GetWindow, GetAncestor, GetClassNameW, GetMessageW, GetWindowRect, HC_ACTION,
    IsWindowVisible, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_QUIT, WindowFromPoint,
};
use windows::core::w;

/// Faixa acima do dock (em pixels a 96 dpi) onde o clique conta.
const BAND: i32 = 100;
/// Folga em volta do vidro do dock: clicar rente a ele não esconde as janelas.
const DOCK_MARGIN: i32 = 12;
/// Movimento máximo entre descer e subir o botão: mais que isso é arrastar (seleção na mesa).
const MAX_MOVE: i32 = 4;

/// Thread do gancho (0: desligado; `u32::MAX`: subindo).
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
static DOWN_X: AtomicI32 = AtomicI32::new(0);
static DOWN_Y: AtomicI32 = AtomicI32::new(0);
static DOWN: AtomicBool = AtomicBool::new(false);
/// Fila para a thread que confere o clique.
static CLICKS: OnceLock<Sender<POINT>> = OnceLock::new();

/// Liga ou desliga o gancho conforme a opção (no início e quando a opção muda).
pub fn config_changed() {
    // No modo jogo o gancho global de mouse sai, como o da animação de minimizar.
    if !crate::config::desktop_click() || crate::gamemode::active() {
        stop();
    } else if HOOK_THREAD.compare_exchange(0, u32::MAX, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        CLICKS.get_or_init(|| {
            let (tx, rx) = channel::<POINT>();
            std::thread::spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let uia: Option<IUIAutomation> =
                    unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok() };
                for pt in rx {
                    if unsafe { should_show_desktop(pt, uia.as_ref()) } {
                        crate::apps::show_desktop();
                    }
                }
            });
            tx
        });
        std::thread::spawn(hook_thread);
    }
}

pub fn stop() {
    let tid = HOOK_THREAD.swap(0, Ordering::AcqRel);
    if tid != 0 && tid != u32::MAX {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn hook_thread() {
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE); // cria a fila antes de publicar o id
        if HOOK_THREAD.compare_exchange(u32::MAX, GetCurrentThreadId(), Ordering::AcqRel, Ordering::Acquire).is_err() {
            return; // desligado enquanto subia
        }
        let module = GetModuleHandleW(None).ok().map(Into::into);
        let hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0);
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
        if let Ok(h) = hook {
            let _ = UnhookWindowsHookEx(h);
        }
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            // Cliques simulados também contam: acesso remoto (AnyDesk, RDP) chega assim.
            let info = &*(lp.0 as *const MSLLHOOKSTRUCT);
            match wp.0 as u32 {
                WM_LBUTTONDOWN => {
                    DOWN_X.store(info.pt.x, Ordering::Relaxed);
                    DOWN_Y.store(info.pt.y, Ordering::Relaxed);
                    DOWN.store(true, Ordering::Relaxed);
                }
                WM_LBUTTONUP if DOWN.swap(false, Ordering::Relaxed) => {
                    let (x, y) = (DOWN_X.load(Ordering::Relaxed), DOWN_Y.load(Ordering::Relaxed));
                    if (info.pt.x - x).abs() <= MAX_MOVE
                        && (info.pt.y - y).abs() <= MAX_MOVE
                        && let Some(tx) = CLICKS.get()
                    {
                        let _ = tx.send(POINT { x, y });
                    }
                }
                _ => {}
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}

/// O clique em `pt` foi no papel de parede, na faixa do lado de dentro de um dock e fora dos ícones?
unsafe fn should_show_desktop(pt: POINT, uia: Option<&IUIAutomation>) -> bool {
    unsafe {
        let root = GetAncestor(WindowFromPoint(pt), GA_ROOT);
        if root.is_invalid() || !is_desktop(root) {
            return false;
        }
        if !near_dock(pt) {
            return false;
        }
        // Ícone da área de trabalho (item da lista do Explorer): o clique é para ele.
        !uia.is_some_and(|uia| on_desktop_icon(uia, pt))
    }
}

/// Janela de fundo da área de trabalho do Explorer (com ou sem papel de parede animado).
unsafe fn is_desktop(hwnd: HWND) -> bool {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    let class = String::from_utf16_lossy(&buf[..n]);
    class == "Progman" || class == "WorkerW"
}

/// `pt` está na faixa do lado de dentro de algum dock (no monitor dele), fora do vidro do dock?
unsafe fn near_dock(pt: POINT) -> bool {
    unsafe {
        // Cada dock é uma janela "ArcDockWin" cuja dona é o vidro (o fundo visível). A barra do
        // topo também tem um vidro da mesma classe: por isso a busca parte do dock.
        let mut dock_hwnd = HWND::default();
        loop {
            dock_hwnd = match FindWindowExW(None, Some(dock_hwnd), w!("ArcDockWin"), None) {
                Ok(h) if !h.is_invalid() => h,
                _ => return false,
            };
            let Ok(glass) = GetWindow(dock_hwnd, GW_OWNER) else { continue };
            if glass.is_invalid() {
                continue;
            }
            let mut dock = RECT::default();
            if GetWindowRect(glass, &mut dock).is_err() {
                continue;
            }
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(MonitorFromWindow(glass, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
                continue;
            }
            let screen = mi.rcMonitor;
            let scale = |v: i32| v * GetDpiForWindow(glass).max(96) as i32 / 96;
            // Dock escondido (ocultar automaticamente: sai da tela pela borda): conta o lugar
            // onde ele aparece, colado na borda.
            let side = crate::side::Side::current();
            let hidden = !IsWindowVisible(dock_hwnd).as_bool();
            let (w, h) = (dock.right - dock.left, dock.bottom - dock.top);
            match side {
                Side::Bottom if hidden || dock.top >= screen.bottom => {
                    dock.bottom = screen.bottom;
                    dock.top = screen.bottom - h;
                }
                Side::Left if hidden || dock.right <= screen.left => {
                    dock.left = screen.left;
                    dock.right = screen.left + w;
                }
                Side::Right if hidden || dock.left >= screen.right => {
                    dock.right = screen.right;
                    dock.left = screen.right - w;
                }
                _ => {}
            }
            // Faixa do lado de dentro do dock, ao longo da borda dele.
            let band = match side {
                Side::Bottom => RECT { left: screen.left, top: dock.top - scale(BAND), right: screen.right, bottom: screen.bottom },
                Side::Left => RECT { left: screen.left, top: screen.top, right: dock.right + scale(BAND), bottom: screen.bottom },
                Side::Right => RECT { left: dock.left - scale(BAND), top: screen.top, right: screen.right, bottom: screen.bottom },
            };
            let keep_out = RECT {
                left: dock.left - scale(DOCK_MARGIN),
                top: dock.top - scale(DOCK_MARGIN),
                right: dock.right + scale(DOCK_MARGIN),
                bottom: dock.bottom + scale(DOCK_MARGIN),
            };
            if PtInRect(&band, pt).as_bool() && !PtInRect(&keep_out, pt).as_bool() {
                return true;
            }
        }
    }
}

/// O elemento sob `pt` (ou um dos 3 acima dele) é um item de lista: um ícone da área de trabalho.
unsafe fn on_desktop_icon(uia: &IUIAutomation, pt: POINT) -> bool {
    unsafe {
        let Ok(walker) = uia.RawViewWalker() else { return false };
        let Ok(mut el) = uia.ElementFromPoint(pt) else { return false };
        for _ in 0..4 {
            if el.CurrentControlType().is_ok_and(|t| t == UIA_ListItemControlTypeId) {
                return true;
            }
            match walker.GetParentElement(&el) {
                Ok(parent) => el = parent,
                Err(_) => return false,
            }
        }
        false
    }
}
