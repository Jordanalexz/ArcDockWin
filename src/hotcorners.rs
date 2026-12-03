//! Cantos ativos: levar o ponteiro a um canto da tela dispara uma ação (mostrar a mesa, abrir o
//! lançador, a Central de Controle, bloquear a tela, desligar o monitor).
//!
//! - Sem janela: um timer da thread principal lê o ponteiro (`GetCursorPos`). Com todos os
//!   cantos em "Nada", o timer nem existe.
//! - O ritmo se adapta: 50 ms perto de um canto (a menos de 240 px nos dois eixos), 150 ms longe.
//! - O ponteiro precisa ficar 120 ms no canto (folga de 2 px). A ação dispara uma vez e só
//!   rearma depois que o ponteiro sai do canto.
//! - Não dispara com um botão do mouse apertado (arrastando algo) nem com um app em tela cheia
//!   na frente (janela sem barra de título cobrindo o monitor).

use std::cell::Cell;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GWL_STYLE, GetClassNameW, GetCursorPos, GetForegroundWindow, GetWindowLongW, GetWindowRect, KillTimer,
    PostMessageW, SC_MONITORPOWER, SetTimer, WM_SYSCOMMAND, WS_CAPTION,
};
use windows::core::w;

use crate::config;

/// Um canto da tela.
#[derive(Clone, Copy, PartialEq)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Corner {
    pub const ALL: [Corner; 4] = [Corner::TopLeft, Corner::TopRight, Corner::BottomLeft, Corner::BottomRight];

    /// Chave no settings.txt (`corner_tl=desktop`).
    pub fn key(self) -> &'static str {
        match self {
            Corner::TopLeft => "tl",
            Corner::TopRight => "tr",
            Corner::BottomLeft => "bl",
            Corner::BottomRight => "br",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Corner::TopLeft => "Canto superior esquerdo",
            Corner::TopRight => "Canto superior direito",
            Corner::BottomLeft => "Canto inferior esquerdo",
            Corner::BottomRight => "Canto inferior direito",
        }
    }
}

/// O que um canto faz.
#[derive(Clone, Copy, PartialEq)]
pub enum Action {
    None,
    Desktop,
    Launcher,
    Control,
    Lock,
    MonitorOff,
}

impl Action {
    pub const ALL: [Action; 6] = [Action::None, Action::Desktop, Action::Launcher, Action::Control, Action::Lock, Action::MonitorOff];

    pub fn key(self) -> &'static str {
        match self {
            Action::None => "none",
            Action::Desktop => "desktop",
            Action::Launcher => "launcher",
            Action::Control => "control",
            Action::Lock => "lock",
            Action::MonitorOff => "monitor",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Action::None => "Nada",
            Action::Desktop => "Mostrar a área de trabalho",
            Action::Launcher => "Abrir o lançador",
            Action::Control => "Abrir a Central de Controle",
            Action::Lock => "Bloquear a tela",
            Action::MonitorOff => "Desligar o monitor",
        }
    }

    fn from_key(key: &str) -> Action {
        Action::ALL.into_iter().find(|a| a.key() == key).unwrap_or(Action::None)
    }
}

/// Ação escolhida para o canto (padrão: nada).
pub fn action(corner: Corner) -> Action {
    Action::from_key(&config::corner_action(corner.key()))
}

pub fn set_action(corner: Corner, action: Action) {
    config::set_corner_action(corner.key(), action.key());
    config_changed();
}

/// Folga até a borda: o canto vale a 2 px dela.
const SLACK: i32 = 2;
/// Tempo parado no canto antes de disparar.
const DWELL: Duration = Duration::from_millis(120);
/// "Perto de um canto": ritmo rápido.
const NEAR: i32 = 240;
const FAST_MS: u32 = 50;
const SLOW_MS: u32 = 150;

thread_local! {
    /// Timer da thread (0 = parado) e o intervalo dele.
    static TIMER: Cell<(usize, u32)> = const { Cell::new((0, 0)) };
    /// Canto onde o ponteiro está e desde quando.
    static ENTERED: Cell<Option<(u8, Instant)>> = const { Cell::new(None) };
    /// Já disparou neste canto (rearma ao sair).
    static FIRED: Cell<bool> = const { Cell::new(false) };
}

/// As opções mudaram (ou o dock começou): liga o timer se algum canto tem ação.
pub fn config_changed() {
    let active = Corner::ALL.into_iter().any(|c| action(c) != Action::None);
    if active {
        set_interval(SLOW_MS);
    } else {
        stop();
    }
}

fn stop() {
    let (id, _) = TIMER.get();
    if id != 0 {
        unsafe {
            let _ = KillTimer(None, id);
        }
    }
    TIMER.set((0, 0));
    ENTERED.set(None);
    FIRED.set(false);
}

fn set_interval(ms: u32) {
    let (id, current) = TIMER.get();
    if id != 0 && current == ms {
        return;
    }
    // Com o mesmo id, o SetTimer só muda o intervalo.
    let new = unsafe { SetTimer(None, id, ms, Some(tick)) };
    TIMER.set((if new != 0 { new } else { id }, ms));
}

unsafe extern "system" fn tick(_: HWND, _: u32, _: usize, _: u32) {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return;
    }
    let Some(screen) = monitor_rect(pt) else { return };
    let near_x = (pt.x - screen.left).min(screen.right - 1 - pt.x) < NEAR;
    let near_y = (pt.y - screen.top).min(screen.bottom - 1 - pt.y) < NEAR;
    set_interval(if near_x && near_y { FAST_MS } else { SLOW_MS });

    let corner = corner_at(pt, screen);
    let Some(corner) = corner.filter(|&c| action(c) != Action::None) else {
        ENTERED.set(None);
        FIRED.set(false);
        return;
    };
    let id = corner as u8;
    let now = Instant::now();
    let since = match ENTERED.get() {
        Some((c, t)) if c == id => t,
        _ => {
            ENTERED.set(Some((id, now)));
            FIRED.set(false);
            now
        }
    };
    if FIRED.get() || now.duration_since(since) < DWELL || mouse_button_down() || fullscreen_app() {
        return;
    }
    FIRED.set(true);
    run(action(corner));
}

/// Área do monitor onde está o ponteiro.
fn monitor_rect(pt: POINT) -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(monitor, &mut mi).as_bool().then_some(mi.rcMonitor)
    }
}

/// Área de trabalho (sem a barra) do monitor onde está o ponteiro.
fn monitor_work(pt: POINT) -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(monitor, &mut mi).as_bool().then_some(mi.rcWork)
    }
}

/// Canto do monitor em que o ponteiro está, com folga de 2 px.
fn corner_at(pt: POINT, r: RECT) -> Option<Corner> {
    let left = pt.x <= r.left + SLACK;
    let right = pt.x >= r.right - 1 - SLACK;
    let top = pt.y <= r.top + SLACK;
    let bottom = pt.y >= r.bottom - 1 - SLACK;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(Corner::TopLeft),
        (_, true, true, _) => Some(Corner::TopRight),
        (true, _, _, true) => Some(Corner::BottomLeft),
        (_, true, _, true) => Some(Corner::BottomRight),
        _ => None,
    }
}

fn mouse_button_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].into_iter().any(|vk| unsafe { GetAsyncKeyState(vk.0 as i32) } < 0)
}

/// App em tela cheia na frente: janela sem barra de título cobrindo o monitor dela
/// (a área de trabalho não conta).
fn fullscreen_app() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }
        let mut class = [0u16; 32];
        let n = GetClassNameW(fg, &mut class) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        if class == "Progman" || class == "WorkerW" {
            return false;
        }
        if GetWindowLongW(fg, GWL_STYLE) as u32 & WS_CAPTION.0 == WS_CAPTION.0 {
            return false;
        }
        let mut wr = RECT::default();
        if GetWindowRect(fg, &mut wr).is_err() {
            return false;
        }
        let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        wr.left <= m.left && wr.top <= m.top && wr.right >= m.right && wr.bottom >= m.bottom
    }
}

fn run(action: Action) {
    match action {
        Action::None => {}
        Action::Desktop => crate::apps::show_desktop(),
        Action::Launcher => crate::launcher::toggle(),
        Action::Control => {
            // Sem a barra do topo, o painel abre no canto superior direito do monitor do ponteiro.
            let mut pt = POINT::default();
            let _ = unsafe { GetCursorPos(&mut pt) };
            let work = monitor_work(pt).unwrap_or_default();
            crate::topbar::open_control_center(RECT { left: work.right - 1, top: work.top, right: work.right, bottom: work.top });
        }
        Action::Lock => unsafe {
            let _ = LockWorkStation();
        },
        // 2 = desligar. Qualquer janela serve (o DefWindowProc trata); a do dock é a nossa.
        Action::MonitorOff => unsafe {
            if let Ok(dock) = FindWindowW(w!("ArcDockWin"), None) {
                let _ = PostMessageW(Some(dock), WM_SYSCOMMAND, WPARAM(SC_MONITORPOWER as usize), LPARAM(2));
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corners_with_slack() {
        let r = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let at = |x, y| corner_at(POINT { x, y }, r);
        assert!(at(0, 0) == Some(Corner::TopLeft));
        assert!(at(2, 1) == Some(Corner::TopLeft));
        assert!(at(3, 0).is_none());
        assert!(at(1919, 0) == Some(Corner::TopRight));
        assert!(at(0, 1079) == Some(Corner::BottomLeft));
        assert!(at(1917, 1077) == Some(Corner::BottomRight));
        assert!(at(960, 0).is_none());
        // Segundo monitor à direita.
        let r2 = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        assert!(corner_at(POINT { x: 1920, y: 0 }, r2) == Some(Corner::TopLeft));
    }

    #[test]
    fn unknown_action_is_none() {
        assert!(Action::from_key("") == Action::None);
        assert!(Action::from_key("lock") == Action::Lock);
        assert!(Action::from_key("xyz") == Action::None);
    }
}
