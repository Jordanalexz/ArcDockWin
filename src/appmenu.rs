//! Menus do app em foco na barra do topo, como no macOS: o nome do app em negrito e, ao lado,
//! os menus dele (Arquivo, Editar...).
//!
//! - Apps com menu Win32 (`GetMenu`) mostram os menus de verdade. O conteúdo é lido na hora de
//!   abrir, depois de avisar o app como se o menu dele estivesse abrindo (WM_INITMENUPOPUP), para
//!   que itens desabilitados e marcados venham certos. O item escolhido volta para o app como
//!   WM_COMMAND (ou WM_MENUCOMMAND, se o menu pede por posição).
//! - Apps sem menu Win32 (Chromium, Electron, UWP, Office...) ganham Arquivo, Editar e Janela,
//!   que mandam os atalhos de teclado de sempre para o app.
//!
//! Com um menu aberto, passar o ponteiro sobre outro título ou usar as setas ← → troca de menu,
//! como numa barra de menus normal.
//!
//! Cada monitor tem o seu app: a barra de cada tela mostra o último app que esteve em foco
//! nela (o Windows só tem um foco por vez), e os menus dela agem nesse app.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromPoint, MonitorFromWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_LEFT, VK_RIGHT,
    VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::i18n::tr;

/// Qual parte da barra: o nome do app (menu do app) ou o menu `i`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Which {
    Name,
    Menu(usize),
}

/// App em foco, como a barra mostra.
struct Current {
    /// Janela em primeiro plano (raiz): recebe atalhos e o foco de volta.
    win: HWND,
    /// Janela dona do menu Win32 (None: menus genéricos).
    menu_owner: Option<HWND>,
    pid: u32,
    name: String,
    titles: Vec<String>,
}

thread_local! {
    /// App de cada monitor (HMONITOR como número).
    static CURRENT: RefCell<Vec<(isize, Current)>> = const { RefCell::new(Vec::new()) };
    /// Enquanto um menu está aberto: títulos da barra (tela), o que está aberto, o menu de
    /// cima (as setas só trocam de menu nele) e para onde trocar ao fechar.
    static ZONES: RefCell<Vec<(RECT, Which)>> = const { RefCell::new(Vec::new()) };
    static OPEN: Cell<Option<Which>> = const { Cell::new(None) };
    static TOP: Cell<isize> = const { Cell::new(0) };
    static SWITCH: Cell<Option<Which>> = const { Cell::new(None) };
}

/// App da barra do monitor `hmon` (só se a janela dele ainda existe).
fn with_current<R>(hmon: HMONITOR, f: impl FnOnce(&Current) -> R) -> Option<R> {
    CURRENT.with_borrow(|list| {
        list.iter()
            .find(|(m, c)| *m == hmon.0 as isize && unsafe { IsWindow(Some(c.win)) }.as_bool())
            .map(|(_, c)| f(c))
    })
}

/// Nome do app e títulos dos menus para a barra do monitor `hmon` (None: nada, como na área de
/// trabalho).
pub fn bar_titles(hmon: HMONITOR) -> Option<(String, Vec<String>)> {
    with_current(hmon, |c| (c.name.clone(), c.titles.clone()))
}

/// O primeiro plano mudou: relê o app e guarda no monitor da janela. `true` se alguma barra
/// precisa refazer o layout.
pub fn foreground_changed(fg: HWND) -> bool {
    let next = unsafe { read_app(fg) };
    match next {
        // Janela nossa sem menu (barra, dock, painel): mantém o app de antes.
        Read::Keep => false,
        // Área de trabalho: limpa a tela onde o ponteiro está (a mesa cobre todos os monitores).
        Read::Clear => {
            let mut pt = POINT::default();
            let hmon = unsafe {
                let _ = GetCursorPos(&mut pt);
                MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
            };
            CURRENT.with_borrow_mut(|list| {
                let before = list.len();
                list.retain(|(m, _)| *m != hmon.0 as isize);
                list.len() != before
            })
        }
        Read::App(app) => {
            let hmon = unsafe { MonitorFromWindow(app.win, MONITOR_DEFAULTTONEAREST) }.0 as isize;
            CURRENT.with_borrow_mut(|list| {
                let same = list
                    .iter()
                    .any(|(m, o)| *m == hmon && o.win == app.win && o.name == app.name && o.titles == app.titles);
                // A janela pode ter vindo de outra tela: sai de lá.
                list.retain(|(m, o)| *m != hmon && o.win != app.win);
                list.push((hmon, app));
                !same
            })
        }
    }
}

/// Ao ligar: cada tela começa com o app mais à frente nela (sem esperar a troca de foco).
pub fn seed() {
    unsafe extern "system" fn add(hwnd: HWND, lp: LPARAM) -> windows::core::BOOL {
        unsafe {
            let list = &mut *(lp.0 as *mut Vec<HWND>);
            let mut cloaked = 0u32;
            let _ = windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
                hwnd,
                windows::Win32::Graphics::Dwm::DWMWA_CLOAKED,
                &mut cloaked as *mut _ as *mut _,
                size_of::<u32>() as u32,
            );
            if IsWindowVisible(hwnd).as_bool()
                && !IsIconic(hwnd).as_bool()
                && cloaked == 0
                && GetWindowTextLengthW(hwnd) > 0
                && GetWindow(hwnd, GW_OWNER).map_or(true, |o| o.is_invalid())
                && GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0
            {
                list.push(hwnd);
            }
        }
        windows::core::BOOL(1)
    }
    let mut all = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(add), LPARAM(&mut all as *mut _ as isize));
    }
    // EnumWindows vai da frente para trás: a primeira de cada tela é a da frente.
    for hwnd in all {
        let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as isize;
        if CURRENT.with_borrow(|l| l.iter().any(|(m, _)| *m == hmon)) {
            continue;
        }
        if let Read::App(app) = unsafe { read_app(hwnd) } {
            CURRENT.with_borrow_mut(|l| l.push((hmon, app)));
        }
    }
}

enum Read {
    Keep,
    Clear,
    App(Current),
}

unsafe fn read_app(fg: HWND) -> Read {
    unsafe {
        if fg.is_invalid() {
            return Read::Keep;
        }
        let win = GetAncestor(fg, GA_ROOT);
        let win = if win.is_invalid() { fg } else { win };
        let class = class_name(win);
        if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return Read::Clear;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(win, Some(&mut pid));
        let name = if pid == windows::Win32::System::Threading::GetCurrentProcessId() {
            // Do próprio ArcDockWin só contam as janelas que são app de verdade.
            match class.as_str() {
                "ArcDockWinFinder" => "Finder".to_string(),
                _ if win == crate::settings::hwnd() => "ArcDockWin".to_string(),
                _ => return Read::Keep,
            }
        } else {
            crate::apps::window_app_name(pid)
        };
        if name.is_empty() {
            return Read::Keep;
        }
        // O menu fica na janela principal; um diálogo em foco usa o da dona dele.
        let owner = GetAncestor(fg, GA_ROOTOWNER);
        let menu_owner = [win, owner].into_iter().find(|&h| !h.is_invalid() && !top_titles(GetMenu(h)).is_empty());
        let titles = match menu_owner {
            Some(h) => top_titles(GetMenu(h)),
            None => GENERIC.iter().map(|t| tr(t)).collect(),
        };
        let name: String = name.chars().take(32).collect();
        Read::App(Current { win, menu_owner, pid, name, titles })
    }
}

/// Títulos genéricos para apps sem menu Win32.
const GENERIC: [&str; 3] = ["Arquivo", "Editar", "Janela"];

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

/// Texto do item na posição `pos` (com & e atalho depois do TAB, como o app escreveu).
fn item_text(menu: HMENU, pos: u32) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetMenuStringW(menu, pos, Some(&mut buf), MF_BYPOSITION) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// Texto para a barra: sem o & do atalho de teclado ("&&" vira "&") e sem o atalho.
fn clean(text: &str) -> String {
    let text = text.split('\t').next().unwrap_or("");
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '&' {
            if chars.peek() == Some(&'&') {
                out.push('&');
                chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out.trim().to_string()
}

/// Títulos do menu de cima (pula os itens sem texto, como os botões de janela filha do MDI).
fn top_titles(menu: HMENU) -> Vec<String> {
    if menu.is_invalid() || !unsafe { IsMenu(menu) }.as_bool() {
        return Vec::new();
    }
    let n = unsafe { GetMenuItemCount(Some(menu)) }.max(0) as u32;
    (0..n).map(|i| clean(&item_text(menu, i))).filter(|t| !t.is_empty()).collect()
}

/// Posição real no menu de cima do título visível `index` (os itens sem texto não contam).
fn top_position(menu: HMENU, index: usize) -> Option<u32> {
    let n = unsafe { GetMenuItemCount(Some(menu)) }.max(0) as u32;
    (0..n).filter(|&i| !clean(&item_text(menu, i)).is_empty()).nth(index)
}

/// Mensagem para o app com prazo: app travado não trava a barra.
fn send(hwnd: HWND, msg: u32, wp: usize, lp: isize, deadline: Instant) {
    if Instant::now() >= deadline {
        return;
    }
    unsafe {
        let _ = SendMessageTimeoutW(hwnd, msg, WPARAM(wp), LPARAM(lp), SMTO_ABORTIFHUNG, 200, None);
    }
}

fn make_wparam(lo: u32, hi: u32) -> usize {
    ((lo & 0xffff) | ((hi & 0xffff) << 16)) as usize
}

/// O que fazer com cada id do menu montado aqui.
enum Action {
    /// Item do menu do app: menu de origem, posição e id dele.
    Native { src: HMENU, pos: u32, id: u32 },
    /// Atalho de teclado (Ctrl, Shift + tecla).
    Keys { ctrl: bool, shift: bool, key: u16 },
    Close,
    Minimize,
    Zoom,
    Focus(HWND),
    HideApp,
    QuitApp,
}

struct Builder {
    actions: Vec<Action>,
    /// Submenus do app que avisamos que abriram (para avisar que fecharam).
    opened: Vec<HMENU>,
    deadline: Instant,
}

impl Builder {
    fn add(&mut self, menu: HMENU, text: &str, action: Action, enabled: bool, checked: bool) {
        self.actions.push(action);
        let mut flags = MF_STRING;
        if !enabled {
            flags |= MF_GRAYED;
        }
        if checked {
            flags |= MF_CHECKED;
        }
        unsafe {
            let _ = AppendMenuW(menu, flags, self.actions.len(), &HSTRING::from(text));
        }
    }

    /// Copia o submenu `src` do app (já avisado de que abriu) para um menu nosso.
    unsafe fn mirror(&mut self, owner: HWND, src: HMENU, depth: u32) -> HMENU {
        unsafe {
            let Ok(out) = CreatePopupMenu() else { return HMENU::default() };
            let n = GetMenuItemCount(Some(src)).max(0) as u32;
            let mut last_sep = true;
            for pos in 0..n {
                let mut info = MENUITEMINFOW {
                    cbSize: size_of::<MENUITEMINFOW>() as u32,
                    fMask: MIIM_FTYPE | MIIM_STATE | MIIM_ID | MIIM_SUBMENU,
                    ..Default::default()
                };
                if GetMenuItemInfoW(src, pos, true, &mut info).is_err() {
                    continue;
                }
                if info.fType.0 & MFT_SEPARATOR.0 != 0 {
                    if !last_sep {
                        let _ = AppendMenuW(out, MF_SEPARATOR, 0, PCWSTR::null());
                        last_sep = true;
                    }
                    continue;
                }
                // Desenhado pelo próprio app (sem texto) não dá para copiar.
                let text = item_text(src, pos);
                if text.trim().is_empty() {
                    continue;
                }
                let mut wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
                let mut item = MENUITEMINFOW {
                    cbSize: size_of::<MENUITEMINFOW>() as u32,
                    fMask: MIIM_FTYPE | MIIM_STATE | MIIM_ID | MIIM_STRING,
                    fType: MENU_ITEM_TYPE(MFT_STRING.0 | (info.fType.0 & MFT_RADIOCHECK.0)),
                    fState: MENU_ITEM_STATE(info.fState.0 & (MFS_CHECKED.0 | MFS_DISABLED.0 | MFS_DEFAULT.0)),
                    dwTypeData: PWSTR(wide.as_mut_ptr()),
                    ..Default::default()
                };
                if !info.hSubMenu.is_invalid() {
                    // Abaixo do 2º nível, o resto do menu fica de fora (raro e lento de ler).
                    if depth >= 3 {
                        continue;
                    }
                    let flags = make_wparam(pos, (MF_POPUP.0 | MF_HILITE.0) as u32);
                    send(owner, WM_MENUSELECT, flags, src.0 as isize, self.deadline);
                    send(owner, WM_INITMENUPOPUP, info.hSubMenu.0 as usize, pos as isize, self.deadline);
                    self.opened.push(info.hSubMenu);
                    let child = self.mirror(owner, info.hSubMenu, depth + 1);
                    if child.is_invalid() || GetMenuItemCount(Some(child)) <= 0 {
                        let _ = DestroyMenu(child);
                        continue;
                    }
                    item.fMask |= MIIM_SUBMENU;
                    item.hSubMenu = child;
                } else {
                    self.actions.push(Action::Native { src, pos, id: info.wID });
                    item.wID = self.actions.len() as u32;
                }
                let at = GetMenuItemCount(Some(out)).max(0) as u32;
                let _ = InsertMenuItemW(out, at, true, &item);
                last_sep = false;
            }
            // Sem separador sobrando no fim.
            let count = GetMenuItemCount(Some(out));
            if last_sep && count > 0 {
                let _ = DeleteMenu(out, (count - 1) as u32, MF_BYPOSITION);
            }
            out
        }
    }
}

/// Janelas de app do processo (visíveis, com título e sem dona), na ordem da tela.
fn app_windows(pid: u32) -> Vec<HWND> {
    unsafe extern "system" fn add(hwnd: HWND, lp: LPARAM) -> windows::core::BOOL {
        unsafe {
            let (pid, list) = &mut *(lp.0 as *mut (u32, Vec<HWND>));
            let mut p = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut p));
            if p == *pid
                && IsWindowVisible(hwnd).as_bool()
                && GetWindowTextLengthW(hwnd) > 0
                && GetWindow(hwnd, GW_OWNER).map_or(true, |o| o.is_invalid())
                && GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0
            {
                list.push(hwnd);
            }
        }
        windows::core::BOOL(1)
    }
    let mut data = (pid, Vec::new());
    unsafe {
        let _ = EnumWindows(Some(add), LPARAM(&mut data as *mut _ as isize));
    }
    data.1
}

/// Abre o menu `which` embaixo de `anchor` (tela). `zones`: títulos da barra em coordenadas de
/// tela, para trocar de menu passando o ponteiro ou com as setas. Retorna o próximo a abrir.
pub fn open(owner: HWND, hmon: HMONITOR, which: Which, anchor: POINT, zones: Vec<(RECT, Which)>) -> Option<Which> {
    let Some((win, menu_owner, pid, name)) = with_current(hmon, |c| (c.win, c.menu_owner, c.pid, c.name.clone())) else {
        return None;
    };
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return None };
        let mut b = Builder { actions: Vec::new(), opened: Vec::new(), deadline: Instant::now() + Duration::from_secs(3) };
        // Menu de cima do app, já avisado de que abriu (para fechar do mesmo jeito depois).
        let mut native: Option<(HWND, HMENU)> = None;
        let popup = match (which, menu_owner) {
            (Which::Name, _) => {
                b.add(menu, &format!("{} {name}", tr("Ocultar")), Action::HideApp, true, false);
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                b.add(menu, &format!("{} {name}", tr("Sair do")), Action::QuitApp, true, false);
                menu
            }
            (Which::Menu(i), Some(target)) => {
                let top = GetMenu(target);
                let Some(pos) = top_position(top, i) else {
                    let _ = DestroyMenu(menu);
                    return None;
                };
                let _ = DestroyMenu(menu);
                let sub = GetSubMenu(top, pos as i32);
                send(target, WM_ENTERMENULOOP, 0, 0, b.deadline);
                send(target, WM_INITMENU, top.0 as usize, 0, b.deadline);
                native = Some((target, top));
                if sub.is_invalid() {
                    // Título que é um comando direto (raro): vira um menu de um item.
                    let Ok(m) = CreatePopupMenu() else { return None };
                    let mut info =
                        MENUITEMINFOW { cbSize: size_of::<MENUITEMINFOW>() as u32, fMask: MIIM_ID, ..Default::default() };
                    let _ = GetMenuItemInfoW(top, pos, true, &mut info);
                    b.add(m, &item_text(top, pos), Action::Native { src: top, pos, id: info.wID }, true, false);
                    m
                } else {
                    let flags = make_wparam(pos, (MF_POPUP.0 | MF_HILITE.0) as u32);
                    send(target, WM_MENUSELECT, flags, top.0 as isize, b.deadline);
                    send(target, WM_INITMENUPOPUP, sub.0 as usize, pos as isize, b.deadline);
                    b.opened.push(sub);
                    b.mirror(target, sub, 1)
                }
            }
            (Which::Menu(i), None) => {
                generic(&mut b, menu, i, win, pid);
                menu
            }
        };
        if popup.is_invalid() {
            return None;
        }

        ZONES.with_borrow_mut(|z| *z = zones);
        OPEN.set(Some(which));
        TOP.set(popup.0 as isize);
        SWITCH.set(None);
        let hook = SetWindowsHookExW(WH_MSGFILTER, Some(filter), None, windows::Win32::System::Threading::GetCurrentThreadId()).ok();
        let _ = SetForegroundWindow(owner);
        let flags = TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_LEFTBUTTON;
        let cmd = TrackPopupMenu(popup, flags, anchor.x, anchor.y, None, owner, None).0 as usize;
        if let Some(h) = hook {
            let _ = UnhookWindowsHookEx(h);
        }
        OPEN.set(None);
        ZONES.with_borrow_mut(Vec::clear);
        let next = SWITCH.take();

        // Avisa o app que o menu fechou, do submenu mais fundo para o de cima.
        if let Some((target, _)) = native {
            for sub in b.opened.iter().rev() {
                send(target, WM_UNINITMENUPOPUP, sub.0 as usize, 0, Instant::now() + Duration::from_millis(500));
            }
            send(target, WM_EXITMENULOOP, 0, 0, Instant::now() + Duration::from_millis(500));
        }
        let action = cmd.checked_sub(1).and_then(|i| b.actions.get(i));
        // Trocando de menu, o foco fica na barra até o próximo fechar.
        if next.is_none() || action.is_some() {
            let _ = SetForegroundWindow(win);
        }
        if let Some(action) = action {
            run(action, win, native.map(|n| n.0), pid);
        }
        let _ = DestroyMenu(popup);
        if action.is_some() { None } else { next }
    }
}

/// Arquivo, Editar e Janela para apps sem menu Win32.
unsafe fn generic(b: &mut Builder, menu: HMENU, i: usize, win: HWND, pid: u32) {
    let keys = |ctrl: bool, shift: bool, key: u8| Action::Keys { ctrl, shift, key: key as u16 };
    let sep = |m: HMENU| unsafe {
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
    };
    let entry = |t: &str, k: &str| format!("{}\t{k}", tr(t));
    match i {
        0 => {
            b.add(menu, &entry("Novo", "Ctrl+N"), keys(true, false, b'N'), true, false);
            b.add(menu, &entry("Abrir…", "Ctrl+O"), keys(true, false, b'O'), true, false);
            sep(menu);
            b.add(menu, &entry("Salvar", "Ctrl+S"), keys(true, false, b'S'), true, false);
            b.add(menu, &entry("Salvar como…", "Ctrl+Shift+S"), keys(true, true, b'S'), true, false);
            sep(menu);
            b.add(menu, &entry("Imprimir…", "Ctrl+P"), keys(true, false, b'P'), true, false);
            sep(menu);
            b.add(menu, &tr("Fechar janela"), Action::Close, true, false);
        }
        1 => {
            b.add(menu, &entry("Desfazer", "Ctrl+Z"), keys(true, false, b'Z'), true, false);
            b.add(menu, &entry("Refazer", "Ctrl+Y"), keys(true, false, b'Y'), true, false);
            sep(menu);
            b.add(menu, &entry("Recortar", "Ctrl+X"), keys(true, false, b'X'), true, false);
            b.add(menu, &entry("Copiar", "Ctrl+C"), keys(true, false, b'C'), true, false);
            b.add(menu, &entry("Colar", "Ctrl+V"), keys(true, false, b'V'), true, false);
            b.add(menu, &entry("Selecionar tudo", "Ctrl+A"), keys(true, false, b'A'), true, false);
            sep(menu);
            b.add(menu, &entry("Localizar…", "Ctrl+F"), keys(true, false, b'F'), true, false);
        }
        _ => {
            let zoomed = unsafe { IsZoomed(win) }.as_bool();
            b.add(menu, &tr("Minimizar"), Action::Minimize, true, false);
            b.add(menu, &tr(if zoomed { "Restaurar" } else { "Ampliar" }), Action::Zoom, true, false);
            let list = app_windows(pid);
            if !list.is_empty() {
                sep(menu);
            }
            for h in list {
                b.add(menu, &crate::apps::menu_title(h), Action::Focus(h), true, h == win);
            }
        }
    }
}

/// Executa o item escolhido no app.
unsafe fn run(action: &Action, win: HWND, target: Option<HWND>, pid: u32) {
    unsafe {
        match *action {
            Action::Native { src, pos, id } => {
                let Some(target) = target else { return };
                let mut info = MENUINFO { cbSize: size_of::<MENUINFO>() as u32, fMask: MIM_STYLE, ..Default::default() };
                let by_pos = GetMenuInfo(src, &mut info).is_ok() && info.dwStyle.0 & MNS_NOTIFYBYPOS.0 != 0;
                if by_pos {
                    let _ = PostMessageW(Some(target), WM_MENUCOMMAND, WPARAM(pos as usize), LPARAM(src.0 as isize));
                } else {
                    let _ = PostMessageW(Some(target), WM_COMMAND, WPARAM(id as usize & 0xffff), LPARAM(0));
                }
            }
            Action::Keys { ctrl, shift, key } => {
                // O app precisa estar em primeiro plano para receber as teclas.
                std::thread::sleep(Duration::from_millis(40));
                let mut seq = Vec::new();
                let mut push = |vk: u16, up: bool| {
                    seq.push(INPUT {
                        r#type: INPUT_KEYBOARD,
                        Anonymous: INPUT_0 {
                            ki: KEYBDINPUT {
                                wVk: VIRTUAL_KEY(vk),
                                dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                                ..Default::default()
                            },
                        },
                    })
                };
                if ctrl {
                    push(VK_CONTROL.0, false);
                }
                if shift {
                    push(VK_SHIFT.0, false);
                }
                push(key, false);
                push(key, true);
                if shift {
                    push(VK_SHIFT.0, true);
                }
                if ctrl {
                    push(VK_CONTROL.0, true);
                }
                SendInput(&seq, size_of::<INPUT>() as i32);
            }
            Action::Close => {
                let _ = PostMessageW(Some(win), WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
            }
            Action::Minimize => {
                let _ = PostMessageW(Some(win), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
            }
            Action::Zoom => {
                let sc = if IsZoomed(win).as_bool() { SC_RESTORE } else { SC_MAXIMIZE };
                let _ = PostMessageW(Some(win), WM_SYSCOMMAND, WPARAM(sc as usize), LPARAM(0));
            }
            Action::Focus(h) => crate::apps::focus_window(h),
            Action::HideApp => {
                for h in app_windows(pid) {
                    let _ = PostMessageW(Some(h), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
                }
            }
            Action::QuitApp => {
                for h in app_windows(pid) {
                    let _ = PostMessageW(Some(h), WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0));
                }
            }
        }
    }
}

/// Título da barra sob o ponto (tela).
fn zone_at(pt: POINT) -> Option<Which> {
    ZONES.with_borrow(|z| {
        z.iter()
            .find(|(r, _)| pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom)
            .map(|z| z.1)
    })
}

/// Título vizinho (setas ← →), dando a volta nas pontas.
fn neighbor(cur: Which, forward: bool) -> Option<Which> {
    ZONES.with_borrow(|z| {
        let i = z.iter().position(|e| e.1 == cur)?;
        let n = z.len();
        Some(z[if forward { (i + 1) % n } else { (i + n - 1) % n }].1)
    })
}

/// Gancho do laço do menu (só desta thread): ponteiro sobre outro título ou ← → no menu de
/// cima fecham este menu e pedem o outro.
unsafe extern "system" fn filter(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code == MSGF_MENU as i32
            && let Some(cur) = OPEN.get()
        {
            let msg = &*(lp.0 as *const MSG);
            match msg.message {
                WM_MOUSEMOVE => {
                    if let Some(w) = zone_at(msg.pt).filter(|&w| w != cur) {
                        SWITCH.set(Some(w));
                        let _ = EndMenu();
                    }
                }
                WM_KEYDOWN if msg.wParam.0 == VK_LEFT.0 as usize || msg.wParam.0 == VK_RIGHT.0 as usize => {
                    let forward = msg.wParam.0 == VK_RIGHT.0 as usize;
                    let menu = SendMessageW(msg.hwnd, MN_GETHMENU, None, None).0;
                    // → num item com submenu abre o submenu (o normal); no menu de cima, troca.
                    let into_sub = forward && hilited_has_submenu(HMENU(menu as *mut _));
                    if menu == TOP.get() && !into_sub {
                        SWITCH.set(neighbor(cur, forward));
                        let _ = EndMenu();
                        return LRESULT(1);
                    }
                }
                _ => {}
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}

/// O item destacado do menu tem submenu?
fn hilited_has_submenu(menu: HMENU) -> bool {
    unsafe {
        let n = GetMenuItemCount(Some(menu)).max(0) as u32;
        (0..n).any(|i| {
            let state = GetMenuState(menu, i, MF_BYPOSITION);
            state & MF_HILITE.0 != 0 && state & MF_POPUP.0 != 0
        })
    }
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn clean_strips_mnemonic_and_shortcut() {
        assert_eq!(clean("&Arquivo"), "Arquivo");
        assert_eq!(clean("Salvar &como...\tCtrl+Shift+S"), "Salvar como...");
        assert_eq!(clean("P&&D"), "P&D");
        assert_eq!(clean("  "), "");
    }
}
