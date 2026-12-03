//! Win+D próprio: minimiza as janelas de app (com botão de minimizar e título) sem a animação.
//! O segundo Win+D traz de volta as que ainda estão minimizadas, na ordem inversa (a de trás
//! primeiro), e devolve o foco à que estava na frente depois de ~150 ms. Se elas já voltaram por
//! outro caminho, o Win+D minimiza de novo.
//!
//! As janelas escondidas assim não entram no dock como janelas minimizadas (minidock.rs).

use std::cell::RefCell;
use std::ffi::c_void;

use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, w};

/// Mensagem para a janela do dock: alternar a mesa (o estado mora na thread do dock).
pub const WM_DESKTOP: u32 = WM_APP + 55;
/// Espera antes de devolver o foco, para as janelas terminarem de voltar.
const FOCUS_MS: u32 = 150;

thread_local! {
    /// Janelas que o Win+D minimizou, da frente para trás (HWND como número).
    static HIDDEN: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
    /// Janela que recebe o foco quando o timer vencer.
    static FOCUS: RefCell<isize> = const { RefCell::new(0) };
}

/// Pede ao dock para alternar a mesa (de qualquer thread: gancho, barra do topo, cantos).
pub fn request() {
    unsafe {
        if let Ok(dock) = FindWindowW(w!("ArcDockWin"), None) {
            let _ = PostMessageW(Some(dock), WM_DESKTOP, Default::default(), Default::default());
        }
    }
}

/// Esconde as janelas ou traz de volta (na thread do dock).
pub fn toggle() {
    let back: Vec<HWND> = HIDDEN.with_borrow_mut(std::mem::take)
        .into_iter()
        .map(|k| HWND(k as *mut c_void))
        .filter(|&h| unsafe { IsWindow(Some(h)).as_bool() && IsIconic(h).as_bool() })
        .collect();
    if back.is_empty() { hide() } else { show(back) }
}

/// Minimizada pelo Win+D (ainda não voltou)?
pub fn hidden(win: HWND) -> bool {
    HIDDEN.with_borrow(|h| h.contains(&(win.0 as isize)))
}

/// A janela voltou por outro caminho: um minimizar depois dele já não é do Win+D.
pub fn forget(win: HWND) {
    HIDDEN.with_borrow_mut(|h| h.retain(|&k| k != win.0 as isize));
}

fn hide() {
    let wins = app_windows();
    if wins.is_empty() {
        return;
    }
    // Sem a animação do Windows: tudo some de uma vez.
    crate::minimize::native_off_for(1000);
    HIDDEN.with_borrow_mut(|h| *h = wins.iter().map(|w| w.0 as isize).collect());
    for &w in &wins {
        unsafe {
            let _ = ShowWindowAsync(w, SW_MINIMIZE);
        }
    }
}

/// `wins`: da frente para trás. Volta a de trás primeiro; a da frente fica por cima e com o foco.
fn show(wins: Vec<HWND>) {
    crate::minimize::native_off_for(1000);
    for &w in wins.iter().rev() {
        unsafe {
            // SW_RESTORE: volta maximizada quem estava maximizada.
            let _ = ShowWindowAsync(w, SW_RESTORE);
        }
    }
    FOCUS.with_borrow_mut(|f| *f = wins[0].0 as isize);
    unsafe {
        SetTimer(None, 0, FOCUS_MS, Some(focus_front));
    }
}

unsafe extern "system" fn focus_front(_: HWND, _: u32, id: usize, _: u32) {
    unsafe {
        let _ = KillTimer(None, id);
        let win = HWND(FOCUS.with_borrow_mut(std::mem::take) as *mut c_void);
        if IsWindow(Some(win)).as_bool() {
            crate::apps::focus_window(win);
        }
    }
}

/// Janelas de app visíveis, da frente para trás: com botão de minimizar e título, fora das
/// ferramentas e das escondidas pelo DWM (outras áreas de trabalho virtuais).
fn app_windows() -> Vec<HWND> {
    unsafe extern "system" fn add(h: HWND, data: LPARAM) -> BOOL {
        unsafe {
            let list = &mut *(data.0 as *mut Vec<HWND>);
            let style = GetWindowLongW(h, GWL_STYLE) as u32;
            let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut c_void, 4);
            if IsWindowVisible(h).as_bool()
                && !IsIconic(h).as_bool()
                && style & WS_MINIMIZEBOX.0 != 0
                && ex & WS_EX_TOOLWINDOW.0 == 0
                && cloaked == 0
                && GetWindowTextLengthW(h) > 0
            {
                list.push(h);
            }
            BOOL(1)
        }
    }
    let mut list: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(add), LPARAM(&mut list as *mut _ as isize));
    }
    list
}
