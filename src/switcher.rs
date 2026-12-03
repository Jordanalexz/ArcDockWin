//! Alt+Tab no estilo do macOS: um ícone por app (não por janela), na ordem de uso, num painel
//! de vidro no centro do monitor em foco. Com o Alt segurado, Tab e → avançam, Shift+Tab e ←
//! voltam, Esc cancela, Q fecha o app escolhido e H minimiza as janelas dele; soltar o Alt
//! ativa o app. Um toque rápido (Alt+Tab e solta) troca direto para o app anterior, sem painel.
//!
//! O gancho de teclado roda numa thread só dele (como em winkey.rs) e só faz trabalho com o
//! Alt segurado; a lista, os ícones e o desenho são montados ao abrir e liberados ao fechar.
//! Com a opção desligada o gancho nem é instalado.
//!
//! Limite do Windows: com uma janela de administrador em foco o gancho não recebe as teclas,
//! e aí aparece o Alt+Tab do Windows.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

use tiny_skia::{Color, FillRule, FilterQuality, Pixmap, PixmapPaint, Stroke, Transform};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_NONE;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_METRICS, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteFontCollection,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, CreateCompatibleDC, DeleteDC, DeleteObject, GetMonitorInfoW, HDC,
    HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE, VK_H, VK_LEFT, VK_LMENU, VK_LWIN, VK_MENU, VK_Q,
    VK_RIGHT, VK_RMENU, VK_RWIN, VK_SHIFT, VK_TAB,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};
use windows_numerics::Vector2;

const CLASS: PCWSTR = w!("ArcDockWinSwitcher");
/// Comandos do gancho para a janela do alternador (o comando vai no wParam).
const WM_SWITCH: u32 = WM_APP + 80;
const CMD_START: usize = 1;
const CMD_NEXT: usize = 2;
const CMD_PREV: usize = 3;
const CMD_CANCEL: usize = 4;
const CMD_COMMIT: usize = 5;
const CMD_QUIT: usize = 6;
const CMD_HIDE: usize = 7;

const TIMER_SHOW: usize = 1;
/// O painel só aparece se o Alt continuar segurado este tempo: o toque rápido troca sem piscar nada.
const SHOW_DELAY_MS: u32 = 120;

/// Medidas em pixels lógicos (vezes a escala do monitor).
const ICON: f32 = 72.0;
/// Folga do fundo do selecionado em volta do ícone.
const INSET: f32 = 10.0;
const GAP: f32 = 4.0;
const PAD: f32 = 14.0;
const LABEL_H: f32 = 26.0;
const FONT: f32 = 13.0;
const RADIUS: f32 = 22.0;
/// Distância mínima do painel até as bordas do monitor (com muitos apps os ícones diminuem).
const MARGIN: f32 = 40.0;

/// Tecla sem uso: apertada antes de soltar o Alt, o app em foco não abre a barra de menus.
const MASK: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

// --- Gancho (thread própria) ---

/// Thread do gancho (0 = desligado; u32::MAX = subindo).
static THREAD: AtomicU32 = AtomicU32::new(0);
/// Janela do alternador, destino das mensagens do gancho.
static TARGET: AtomicIsize = AtomicIsize::new(0);
/// Alternador aberto: Alt+Tab apertado e o app ainda não escolhido.
static OPEN: AtomicBool = AtomicBool::new(false);
/// Alt segurado depois de um Alt+Tab: o soltar dele vai com a máscara.
static HELD: AtomicBool = AtomicBool::new(false);

/// Liga ou desliga o recurso conforme a opção (no início e quando ela muda).
pub fn config_changed() {
    if !crate::config::mac_alt_tab() {
        shutdown();
    } else if ensure_windows().is_some()
        && THREAD.compare_exchange(0, u32::MAX, Ordering::AcqRel, Ordering::Acquire).is_ok()
    {
        std::thread::spawn(hook_thread);
    }
}

/// Tira o gancho, fecha o alternador e destrói as janelas (opção desligada ou saída do dock).
pub fn shutdown() {
    let tid = THREAD.swap(0, Ordering::AcqRel);
    if tid != 0 && tid != u32::MAX {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    OPEN.store(false, Ordering::Relaxed);
    HELD.store(false, Ordering::Relaxed);
    finish(false);
    TARGET.store(0, Ordering::Relaxed);
    if let Some(wins) = WINS.with_borrow_mut(Option::take) {
        unsafe {
            drop(wins.fx);
            let _ = DestroyWindow(wins.hwnd);
            let _ = DestroyWindow(wins.glass);
        }
    }
}

/// Gancho numa thread só dele: responde na hora mesmo com o dock ocupado desenhando.
fn hook_thread() {
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE); // cria a fila antes de publicar o id
        if THREAD.compare_exchange(u32::MAX, GetCurrentThreadId(), Ordering::AcqRel, Ordering::Acquire).is_err() {
            return; // desligado enquanto subia
        }
        let module = GetModuleHandleW(None).ok().map(Into::into);
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_proc), module, 0);
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
        if let Ok(h) = hook {
            let _ = UnhookWindowsHookEx(h);
        }
    }
}

unsafe extern "system" fn key_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32
            && let Some(r) = on_key(&*(lp.0 as *const KBDLLHOOKSTRUCT), wp.0 as u32)
        {
            return r;
        }
        CallNextHookEx(None, code, wp, lp)
    }
}

/// Decide o que fazer com a tecla; `Some` engole (o app em foco não a recebe).
fn on_key(k: &KBDLLHOOKSTRUCT, msg: u32) -> Option<LRESULT> {
    let alt = k.flags.0 & LLKHF_ALTDOWN.0 != 0;
    let held = HELD.load(Ordering::Relaxed);
    // Caminho comum (Alt solto, nada em andamento): nenhum trabalho.
    if !alt && !held {
        return None;
    }
    let vk = VIRTUAL_KEY(k.vkCode as u16);
    let down = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
    if matches!(vk, VK_MENU | VK_LMENU | VK_RMENU) {
        if !down && HELD.swap(false, Ordering::Relaxed) {
            // Segura o soltar e reenvia depois da máscara (injetada aqui, a máscara chegaria
            // depois do soltar e a barra de menus já teria aberto).
            release_masked(vk, k.flags.0 & LLKHF_EXTENDED.0 != 0);
            if OPEN.swap(false, Ordering::Relaxed) {
                post(CMD_COMMIT, false);
            }
            return Some(LRESULT(1));
        }
        return None;
    }
    if held && !alt {
        // O soltar do Alt não passou por aqui (foi para uma janela de administrador): encerra.
        HELD.store(false, Ordering::Relaxed);
        if OPEN.swap(false, Ordering::Relaxed) {
            post(CMD_CANCEL, false);
        }
        return None;
    }
    let open = OPEN.load(Ordering::Relaxed);
    let swallow = Some(LRESULT(1));
    match vk {
        VK_TAB if down => {
            let shift = pressed(VK_SHIFT);
            if shift {
                // Com o Tab engolido, o Windows veria Alt+Shift "sozinhos" e trocaria o idioma
                // do teclado ao soltar: a tecla sem uso fica entre eles.
                tap_mask();
            }
            if open {
                post(if shift { CMD_PREV } else { CMD_NEXT }, false);
            } else {
                // Ctrl+Alt+Tab e Win+Alt+Tab continuam do Windows.
                if pressed(VK_CONTROL) || pressed(VK_LWIN) || pressed(VK_RWIN) {
                    return None;
                }
                HELD.store(true, Ordering::Relaxed);
                OPEN.store(true, Ordering::Relaxed);
                post(CMD_START, shift);
            }
            swallow
        }
        // O aperto foi engolido: o soltar também.
        VK_TAB if held => swallow,
        _ if !open => None,
        VK_ESCAPE | VK_LEFT | VK_RIGHT | VK_Q | VK_H if !down => swallow,
        VK_ESCAPE => {
            OPEN.store(false, Ordering::Relaxed);
            post(CMD_CANCEL, false);
            swallow
        }
        VK_LEFT => {
            post(CMD_PREV, false);
            swallow
        }
        VK_RIGHT => {
            post(CMD_NEXT, false);
            swallow
        }
        VK_Q => {
            post(CMD_QUIT, false);
            swallow
        }
        VK_H => {
            post(CMD_HIDE, false);
            swallow
        }
        _ => None,
    }
}

fn pressed(vk: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(vk.0 as i32) < 0 }
}

fn post(cmd: usize, shift: bool) {
    let hwnd = HWND(TARGET.load(Ordering::Relaxed) as *mut _);
    if !hwnd.is_invalid() {
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_SWITCH, WPARAM(cmd), LPARAM(shift as isize));
        }
    }
}

fn tap_mask() {
    let key = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: MASK, dwFlags: flags, ..Default::default() } },
    };
    unsafe {
        SendInput(&[key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)], size_of::<INPUT>() as i32);
    }
}

/// Aperta e solta a tecla sem uso e só então solta o Alt: para o app ele não estava "sozinho".
/// Também deixa o dock como o último a mandar teclas, o que libera trazer outra janela à frente.
fn release_masked(alt: VIRTUAL_KEY, extended: bool) {
    let key = |vk, flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, ..Default::default() } },
    };
    let up = if extended { KEYEVENTF_KEYUP | KEYEVENTF_EXTENDEDKEY } else { KEYEVENTF_KEYUP };
    let seq = [key(MASK, KEYBD_EVENT_FLAGS(0)), key(MASK, KEYEVENTF_KEYUP), key(alt, up)];
    unsafe {
        SendInput(&seq, size_of::<INPUT>() as i32);
    }
}

// --- Painel (thread da interface) ---

struct Wins {
    hwnd: HWND,
    /// Janela de vidro atrás do painel (desfoque do DWM); `hwnd` pertence a ela e fica por cima.
    glass: HWND,
    fx: Option<crate::glass::Glass>,
}

struct Item {
    key: String,
    source: String,
    /// Janelas do app, da mais recente para a mais antiga.
    windows: Vec<HWND>,
    icon: Option<Pixmap>,
    loaded: bool,
}

/// Medidas do painel em pixels físicos.
struct Geo {
    scale: f32,
    pad: f32,
    gap: f32,
    inset: f32,
    icon: f32,
    cell: f32,
    label_h: f32,
    w: i32,
    h: i32,
}

impl Geo {
    /// Todos os ícones no tamanho cheio; se não couber na largura do monitor, todos diminuem.
    fn new(n: usize, scale: f32, monitor_w: i32) -> Self {
        let n = n.max(1) as f32;
        let pad = PAD * scale;
        let (mut icon, mut inset, mut gap) = (ICON * scale, INSET * scale, GAP * scale);
        let room = monitor_w as f32 - 2.0 * (MARGIN * scale + pad);
        let row = n * (icon + 2.0 * inset) + (n - 1.0) * gap;
        if row > room {
            let k = (room / row).max(0.05);
            (icon, inset, gap) = (icon * k, inset * k, gap * k);
        }
        let cell = icon + 2.0 * inset;
        let label_h = LABEL_H * scale;
        let w = (2.0 * pad + n * cell + (n - 1.0) * gap).ceil() as i32;
        let h = (pad + cell + label_h + pad / 2.0).ceil() as i32;
        Self { scale, pad, gap, inset, icon, cell, label_h, w, h }
    }

    fn cell_x(&self, i: usize) -> f32 {
        self.pad + i as f32 * (self.cell + self.gap)
    }

    fn radius(&self) -> f32 {
        (RADIUS * self.scale).min(self.h as f32 / 2.0)
    }

    /// Item sob o ponto (coordenadas da janela).
    fn hit(&self, n: usize, x: f32, y: f32) -> Option<usize> {
        if y < self.pad || y > self.pad + self.cell {
            return None;
        }
        (0..n).find(|&i| (self.cell_x(i)..=self.cell_x(i) + self.cell).contains(&x))
    }
}

/// Bitmap da janela em camadas e o desenho dele; liberados juntos.
struct Surface {
    memdc: HDC,
    dib: HGDIOBJ,
    bits: *mut u8,
    pm: Pixmap,
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.memdc);
            let _ = DeleteObject(self.dib);
        }
    }
}

struct Shown {
    geo: Geo,
    surface: Surface,
    /// Último ponto do mouse visto: só o movimento de verdade muda a seleção (o painel
    /// aparecer embaixo do cursor parado não conta).
    cursor: POINT,
}

struct Session {
    items: Vec<Item>,
    sel: usize,
    monitor: RECT,
    scale: f32,
    light: bool,
    shown: Option<Shown>,
}

thread_local! {
    static WINS: RefCell<Option<Wins>> = const { RefCell::new(None) };
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

fn ensure_windows() -> Option<HWND> {
    if let Some(h) = WINS.with_borrow(|w| w.as_ref().map(|w| w.hwnd)) {
        return Some(h);
    }
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).ok()?,
            ..Default::default()
        };
        RegisterClassW(&wc);
        // Classe do vidro registrada pelo dock: sem superfície GDI, o conteúdo vem da composição.
        let glass = CreateWindowExW(
            WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            w!("ArcDockWinGlass"),
            w!("ArcDockWin Switcher Glass"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(module.into()),
            None,
        )
        .ok()?;
        // Sem WS_EX_TRANSPARENT: o mouse escolhe o app. Nunca ativa: o foco fica no app de antes.
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            CLASS,
            w!("ArcDockWin Switcher"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            Some(glass),
            None,
            Some(module.into()),
            None,
        );
        let Ok(hwnd) = hwnd else {
            let _ = DestroyWindow(glass);
            return None;
        };
        let fx = crate::glass::Glass::new(glass, RADIUS).ok();
        WINS.with_borrow_mut(|w| *w = Some(Wins { hwnd, glass, fx }));
        TARGET.store(hwnd.0 as isize, Ordering::Relaxed);
        Some(hwnd)
    }
}

fn wins() -> Option<(HWND, HWND)> {
    WINS.with_borrow(|w| w.as_ref().map(|w| (w.hwnd, w.glass)))
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_SWITCH => {
                match wp.0 {
                    CMD_START => start(lp.0 != 0),
                    CMD_NEXT => step(true),
                    CMD_PREV => step(false),
                    CMD_CANCEL => finish(false),
                    CMD_COMMIT => finish(true),
                    CMD_QUIT => quit_selected(),
                    CMD_HIDE => hide_selected(),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TIMER_SHOW => {
                let _ = KillTimer(Some(hwnd), TIMER_SHOW);
                show();
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_MOUSEMOVE => {
                hover(lp);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                click(lp);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// Alt+Tab: monta a lista e espera um pouco antes de mostrar o painel.
fn start(shift: bool) {
    drop(close_session());
    let Some((hwnd, _)) = wins() else { return };
    let items: Vec<Item> = crate::apps::open_apps_by_z()
        .into_iter()
        .map(|(key, source, windows)| Item { key, source, windows, icon: None, loaded: false })
        .collect();
    unsafe {
        let fg = GetForegroundWindow();
        let root = GetAncestor(fg, GA_ROOTOWNER);
        let n = items.len();
        // O primeiro da lista é o app em foco: o Alt+Tab vai para o anterior a ele.
        let first_is_fg = items.first().is_some_and(|i| i.windows.contains(&fg) || i.windows.contains(&root));
        let sel = match n {
            0 => 0,
            _ if shift => n - 1,
            _ if first_is_fg => 1.min(n - 1),
            _ => 0,
        };
        let monitor = if fg.is_invalid() {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
        };
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut mi);
        let session = Session {
            items,
            sel,
            monitor: mi.rcMonitor,
            scale: crate::monitor_scale(monitor),
            light: crate::light_theme(),
            shown: None,
        };
        SESSION.with_borrow_mut(|s| *s = Some(session));
        SetTimer(Some(hwnd), TIMER_SHOW, SHOW_DELAY_MS, None);
    }
}

/// Encerra o alternador e, com `commit`, ativa o app escolhido.
fn finish(commit: bool) {
    let Some(s) = close_session() else { return };
    let target = commit.then(|| s.items.get(s.sel).map(|i| i.windows.clone())).flatten();
    drop(s); // libera ícones e o bitmap antes de trocar de app
    if let Some(windows) = target {
        activate(&windows);
    }
}

/// Tira a sessão, esconde o painel e para o timer.
fn close_session() -> Option<Session> {
    let s = SESSION.with_borrow_mut(Option::take)?;
    if let Some((hwnd, glass)) = wins() {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_SHOW);
            if s.shown.is_some() {
                let _ = ShowWindow(hwnd, SW_HIDE);
                let _ = ShowWindow(glass, SW_HIDE);
            }
        }
    }
    Some(s)
}

/// Janela mais recente do app (a mais à frente que não está minimizada; se todas estiverem,
/// a primeira, restaurada). Usa o mesmo caminho do clique no dock.
fn activate(windows: &[HWND]) {
    unsafe {
        let target = windows.iter().copied().find(|&h| !IsIconic(h).as_bool()).or(windows.first().copied());
        let Some(h) = target.filter(|&h| IsWindow(Some(h)).as_bool()) else { return };
        let iconic = IsIconic(h).as_bool();
        crate::apps::focus_window(h);
        // Se o Windows recusou o primeiro plano (o app fica piscando na barra), insiste do
        // jeito que o próprio alternador do sistema usa.
        if !iconic && GetForegroundWindow() != h {
            SwitchToThisWindow(h, true);
        }
    }
}

fn step(forward: bool) {
    with_session(|s| {
        let n = s.items.len();
        if n == 0 {
            return;
        }
        s.sel = if forward { (s.sel + 1) % n } else { (s.sel + n - 1) % n };
        if s.shown.is_some() {
            paint(s);
        }
    });
}

fn with_session(f: impl FnOnce(&mut Session)) {
    SESSION.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut()
            && let Some(s) = s.as_mut()
        {
            f(s);
        }
    });
}

/// Q: fecha o app escolhido (WM_CLOSE em todas as janelas dele) e tira da lista.
fn quit_selected() {
    let mut windows = Vec::new();
    with_session(|s| {
        if s.sel >= s.items.len() {
            return;
        }
        windows = s.items.remove(s.sel).windows;
        s.sel = s.sel.min(s.items.len().saturating_sub(1));
        if s.shown.is_some() {
            paint(s);
        }
    });
    for h in windows {
        unsafe {
            let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// H: minimiza as janelas do app escolhido (ele continua na lista).
fn hide_selected() {
    let mut windows = Vec::new();
    with_session(|s| windows = s.items.get(s.sel).map(|i| i.windows.clone()).unwrap_or_default());
    for h in windows {
        unsafe {
            if IsIconic(h).as_bool() {
                continue;
            }
            // Assíncrono: um app travado não segura o dock. App rodando como administrador: o
            // UIPI nega o ShowWindow, mas deixa passar o WM_SYSCOMMAND.
            if !ShowWindowAsync(h, SW_MINIMIZE).as_bool() {
                let _ = PostMessageW(Some(h), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
            }
        }
    }
}

/// Passou o tempo do toque rápido com o Alt ainda segurado: mostra o painel.
fn show() {
    // O Alt já foi solto sem o gancho ver (janela de administrador): troca como no toque rápido.
    if !pressed(VK_MENU) {
        OPEN.store(false, Ordering::Relaxed);
        HELD.store(false, Ordering::Relaxed);
        finish(true);
        return;
    }
    with_session(paint);
}

fn mouse_point(lp: LPARAM) -> (f32, f32) {
    ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32)
}

fn hover(lp: LPARAM) {
    let mut pt = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut pt);
    }
    let (x, y) = mouse_point(lp);
    with_session(|s| {
        let n = s.items.len();
        let Some(shown) = s.shown.as_mut() else { return };
        if (pt.x, pt.y) == (shown.cursor.x, shown.cursor.y) {
            return;
        }
        shown.cursor = pt;
        if let Some(i) = shown.geo.hit(n, x, y)
            && i != s.sel
        {
            s.sel = i;
            paint(s);
        }
    });
}

/// Clique num ícone: ativa o app na hora (o Alt continua segurado; o soltar dele ainda passa
/// pela máscara no gancho).
fn click(lp: LPARAM) {
    let (x, y) = mouse_point(lp);
    let mut chosen = false;
    with_session(|s| {
        if let Some(i) = s.shown.as_ref().and_then(|sh| sh.geo.hit(s.items.len(), x, y)) {
            s.sel = i;
            chosen = true;
        }
    });
    if chosen {
        OPEN.store(false, Ordering::Relaxed);
        finish(true);
    }
}

/// Monta (ou atualiza) o painel e mostra.
fn paint(s: &mut Session) {
    let Some((hwnd, glass)) = wins() else { return };
    if s.items.is_empty() {
        // Todos fechados com Q: some o painel, mas o alternador segue até soltar o Alt.
        if s.shown.take().is_some() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
                let _ = ShowWindow(glass, SW_HIDE);
            }
        }
        return;
    }
    let mw = s.monitor.right - s.monitor.left;
    let mh = s.monitor.bottom - s.monitor.top;
    let geo = Geo::new(s.items.len(), s.scale, mw);
    let px = (geo.icon.round() as i32).max(16);
    for it in s.items.iter_mut().filter(|i| !i.loaded) {
        it.icon = crate::dock_icon(&it.key, px).or_else(|| crate::apps::load_icon(&it.source, px));
        it.loaded = true;
    }
    let first = s.shown.is_none();
    let surface = match s.shown.take() {
        Some(sh) if sh.surface.pm.width() as i32 == geo.w && sh.surface.pm.height() as i32 == geo.h => {
            Some((sh.surface, sh.cursor))
        }
        Some(sh) => new_surface(geo.w, geo.h).map(|sf| (sf, sh.cursor)),
        None => new_surface(geo.w, geo.h).map(|sf| {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            (sf, pt)
        }),
    };
    let Some((mut surface, cursor)) = surface else { return };
    draw(s, &geo, &mut surface);

    let pos = POINT { x: s.monitor.left + (mw - geo.w) / 2, y: s.monitor.top + (mh - geo.h) / 2 };
    unsafe {
        // Só na primeira vez mexe na ordem Z: depois o vidro passaria por cima do painel.
        let flags = if first { SWP_NOACTIVATE | SWP_SHOWWINDOW } else { SWP_NOACTIVATE | SWP_NOZORDER };
        let _ = SetWindowPos(glass, Some(HWND_TOPMOST), pos.x, pos.y, geo.w, geo.h, flags);
        WINS.with_borrow(|w| {
            if let Some(fx) = w.as_ref().and_then(|w| w.fx.as_ref()) {
                fx.set_radius(geo.radius());
                fx.resize(geo.w as f32, geo.h as f32);
                if first {
                    fx.refresh(); // o que está atrás mudou desde a última vez
                }
            }
        });
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let size = SIZE { cx: geo.w, cy: geo.h };
        let _ = UpdateLayeredWindow(
            hwnd,
            None,
            Some(&pos),
            Some(&size),
            Some(surface.memdc),
            Some(&POINT::default()),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        if first {
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), pos.x, pos.y, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE | SWP_SHOWWINDOW);
        }
    }
    s.shown = Some(Shown { geo, surface, cursor });
}

fn new_surface(w: i32, h: i32) -> Option<Surface> {
    let pm = Pixmap::new(w as u32, h as u32)?;
    let (dib, bits) = crate::dib(w, h);
    unsafe {
        let memdc = CreateCompatibleDC(None);
        SelectObject(memdc, dib);
        Some(Surface { memdc, dib, bits, pm })
    }
}

fn draw(s: &Session, g: &Geo, sf: &mut Surface) {
    use crate::render::{draw_icon, rounded_rect, solid};
    let (tint, border, highlight) = if s.light {
        ([250, 250, 252, 150], [0, 0, 0, 40], [0, 0, 0, 28])
    } else {
        ([40, 40, 44, 150], [255, 255, 255, 58], [255, 255, 255, 48])
    };
    let id = Transform::identity();
    let pm = &mut sf.pm;
    pm.fill(Color::TRANSPARENT);
    let (w, h) = (g.w as f32, g.h as f32);
    // Vidro: o desfoque vem da janela de fundo; aqui só a tinta e a borda.
    if let Some(bg) = rounded_rect(0.0, 0.0, w, h, g.radius()) {
        pm.fill_path(&bg, &solid(tint), FillRule::Winding, id, None);
    }
    if let Some(edge) = rounded_rect(0.5, 0.5, w - 1.0, h - 1.0, (g.radius() - 0.5).max(0.0)) {
        pm.stroke_path(&edge, &solid(border), &Stroke { width: 1.0, ..Default::default() }, id, None);
    }
    if let Some(p) = rounded_rect(g.cell_x(s.sel), g.pad, g.cell, g.cell, g.cell * 0.2) {
        pm.fill_path(&p, &solid(highlight), FillRule::Winding, id, None);
    }
    let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
    for (i, it) in s.items.iter().enumerate() {
        draw_icon(pm, it.icon.as_ref(), g.cell_x(i) + g.inset, g.pad + g.inset, g.icon, &paint);
    }

    // RGBA (tiny-skia) -> BGRA (GDI), ambos pré-multiplicados.
    let src = pm.data();
    let dst = unsafe { std::slice::from_raw_parts_mut(sf.bits, src.len()) };
    for (d, p) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        d.copy_from_slice(&[p[2], p[1], p[0], p[3]]);
    }
    if let Some(it) = s.items.get(s.sel) {
        draw_label(sf.memdc, &crate::apps::display_name(&it.source), s, g);
    }
}

/// Nome do app selecionado embaixo do ícone dele (cortado com reticências se não couber).
fn draw_label(memdc: HDC, name: &str, s: &Session, g: &Geo) {
    let Ok((target, dwrite)) = crate::topbar::shared_d2d() else { return };
    let wide: Vec<u16> = name.encode_utf16().collect();
    unsafe {
        let locale = HSTRING::from(crate::i18n::text_locale());
        let Ok(fmt) = dwrite.CreateTextFormat(
            w!("Segoe UI"),
            None::<&IDWriteFontCollection>,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            FONT * g.scale,
            PCWSTR::from_raw(locale.as_ptr()),
        ) else {
            return;
        };
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        if let Ok(sign) = dwrite.CreateEllipsisTrimmingSign(&fmt) {
            let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
            let _ = fmt.SetTrimming(&trim, &sign);
        }
        let Ok(probe) = dwrite.CreateTextLayout(&wide, &fmt, 4000.0, g.label_h) else { return };
        let mut m = DWRITE_TEXT_METRICS::default();
        if probe.GetMetrics(&mut m).is_err() {
            return;
        }
        // Centrado no ícone selecionado, sem sair do painel.
        let room = g.w as f32 - 2.0 * g.pad;
        let tw = (m.width + 2.0).min(room);
        let cx = g.cell_x(s.sel) + g.cell / 2.0;
        let left = (cx - tw / 2.0).clamp(g.pad, g.pad + room - tw);
        let top = g.pad + g.cell;
        let ink = if s.light {
            D2D1_COLOR_F { r: 0.1, g: 0.1, b: 0.12, a: 1.0 }
        } else {
            D2D1_COLOR_F { r: 0.96, g: 0.96, b: 0.97, a: 1.0 }
        };
        if target.BindDC(memdc, &RECT { left: 0, top: 0, right: g.w, bottom: g.h }).is_ok()
            && let Ok(layout) = dwrite.CreateTextLayout(&wide, &fmt, tw, g.label_h)
            && let Ok(brush) = target.CreateSolidColorBrush(&ink, None)
        {
            target.BeginDraw();
            target.DrawTextLayout(Vector2 { X: left, Y: top }, &layout, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
            let _ = target.EndDraw(None, None);
        }
    }
}
