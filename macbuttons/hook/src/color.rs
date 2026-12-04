//! Cor da barra (o Mac tem barra "da cor do app"), tema claro/escuro e a cor lembrada.
//!
//! - A cor é lida de uma faixa de 4 px logo abaixo do topo da área cliente (cor mais
//!   frequente de ~40 colunas, ignorando 10% de cada lado; preto puro = "ainda não pintou").
//!   Primeiro do DC da própria janela (quem desenha com GDI); se vier preto (GPU), da tela,
//!   só com a janela em primeiro plano e no máximo 4 vezes por segundo.
//! - Frequência: a cada quadro por ~800 ms depois de aparecer ou ativar; depois 1,5 s
//!   (ativa) ou 4 s (inativa). Congela 600 ms depois de mudar de tamanho.
//! - Registro (tema e cor lembrada por .exe) só no pool de threads, um trabalho por vez: a
//!   thread da janela nunca espera disco. Ela usa o último valor conhecido.

use core::ffi::c_void;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use crate::bar::{COLOR_TIMER, WM_SETTINGS};
use crate::ffi::*;
use crate::shared::wide;
use crate::win::{self, WinState, now, reached};

const FAST_MS: u32 = 16;
const FAST_FOR_MS: u32 = 800;
const SLOW_ACTIVE_MS: u32 = 1500;
const SLOW_INACTIVE_MS: u32 = 4000;
const SCREEN_EVERY_MS: u32 = 250;

const DARK_DEFAULT: u32 = 0x2D2D2F;
const LIGHT_DEFAULT: u32 = 0xE9E9EA;
const TOOL_COLOR: u32 = 0x2C2C2E;

const THEME_KEY: [u16; 64] = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0");
const THEME_VALUE: [u16; 18] = wide("AppsUseLightTheme\0");
const COLORS_KEY: [u16; 40] = wide("Software\\ArcDockWin\\MacButtons\\Colors\0");

/// 0 = ainda não lido, 1 = claro, 2 = escuro.
static THEME: AtomicU8 = AtomicU8::new(0);
/// Cor lembrada deste .exe: 0 = nenhuma, senão 0x01RRGGBB.
static REMEMBERED: AtomicU32 = AtomicU32::new(0);
static LOADED: AtomicBool = AtomicBool::new(false);
static WANT_LOAD: AtomicBool = AtomicBool::new(false);
static PENDING_SAVE: AtomicU32 = AtomicU32::new(0);
static BUSY: AtomicBool = AtomicBool::new(false);
static LAST_RELOAD: AtomicU32 = AtomicU32::new(0);
/// Sobe a cada leitura do Registro: a janela tratada antes de a leitura terminar (e cuja
/// sobreposta ainda não existia para receber o aviso) percebe pela diferença.
static VERSION: AtomicU32 = AtomicU32::new(0);

pub fn version() -> u32 {
    VERSION.load(Ordering::Acquire)
}

pub fn colorref(c: u32) -> u32 {
    ((c & 0xFF) << 16) | (c & 0xFF00) | ((c >> 16) & 0xFF)
}

/// Borda: a cor da barra × 0,8.
pub fn darken(c: u32) -> u32 {
    let ch = |s: u32| ((((c >> s) & 0xFF) * 4 / 5) & 0xFF) << s;
    ch(16) | ch(8) | ch(0)
}

/// Cor inicial: fixa nas janelas de ferramenta; senão a lembrada; senão a padrão do tema.
pub fn initial(tool: bool) -> u32 {
    if tool {
        return TOOL_COLOR;
    }
    let r = REMEMBERED.load(Ordering::Relaxed);
    if r != 0 {
        return r & 0xFF_FFFF;
    }
    if THEME.load(Ordering::Relaxed) == 2 { DARK_DEFAULT } else { LIGHT_DEFAULT }
}

/// Aplica a cor na barra nativa (DWM) e marca a sobreposta para redesenhar.
pub unsafe fn apply(st: *mut WinState, c: u32) {
    unsafe {
        let hwnd = (*st).hwnd;
        (*st).color = c;
        (*st).dirty = true;
        // Modo cobrir: a barra é do programa; nada do DWM muda.
        if (*st).patch {
            return;
        }
        win::set_dword(hwnd, DWMWA_CAPTION_COLOR, colorref(c));
        if !(*st).fullscreen {
            win::set_dword(hwnd, DWMWA_BORDER_COLOR, colorref(darken(c)));
        }
        let dark = crate::paint::luminance(c) < 128.0;
        win::set_dword(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, dark as u32);
    }
}

/// Primeira varredura do processo: pede tema e cor lembrada ao pool.
pub fn load_settings_once() {
    if !LOADED.swap(true, Ordering::Relaxed) {
        WANT_LOAD.store(true, Ordering::Release);
        kick();
    }
}

/// `WM_SETTINGCHANGE` "ImmersiveColorSet": todas as janelas recebem juntas; relê uma vez.
pub fn reload_theme() {
    let t = now();
    let last = LAST_RELOAD.load(Ordering::Relaxed);
    if last != 0 && t.wrapping_sub(last) < 500 {
        return;
    }
    LAST_RELOAD.store(t | 1, Ordering::Relaxed);
    WANT_LOAD.store(true, Ordering::Release);
    kick();
}

fn kick() {
    if !BUSY.swap(true, Ordering::AcqRel) {
        let ok = unsafe { QueueUserWorkItem(worker, null_mut(), WT_EXECUTELONGFUNCTION) };
        if ok == 0 {
            BUSY.store(false, Ordering::Release);
        }
    }
}

/// No pool de threads: Registro à vontade, nunca na thread da janela.
unsafe extern "system" fn worker(_: *mut c_void) -> u32 {
    loop {
        if WANT_LOAD.swap(false, Ordering::AcqRel) {
            unsafe { load() };
            crate::watch::for_each_bar(|bar| unsafe {
                PostMessageW(bar, WM_SETTINGS, 0, 0);
            });
        }
        let c = PENDING_SAVE.swap(0, Ordering::AcqRel);
        if c != 0 {
            unsafe { save(c & 0xFF_FFFF) };
        }
        BUSY.store(false, Ordering::Release);
        let more = WANT_LOAD.load(Ordering::Acquire) || PENDING_SAVE.load(Ordering::Acquire) != 0;
        if !more || BUSY.swap(true, Ordering::AcqRel) {
            break;
        }
    }
    0
}

unsafe fn read_dword(key: &[u16], value: &[u16]) -> Option<u32> {
    let mut v = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut v as *mut u32).cast(),
            &mut size,
        )
    };
    (r == 0).then_some(v)
}

unsafe fn load() {
    unsafe {
        let light = read_dword(&THEME_KEY, &THEME_VALUE).is_none_or(|v| v != 0);
        THEME.store(if light { 1 } else { 2 }, Ordering::Relaxed);
        let name = crate::EXE_NAME.get();
        if name[0] != 0
            && let Some(c) = read_dword(&COLORS_KEY, name)
        {
            REMEMBERED.store(0x0100_0000 | (c & 0xFF_FFFF), Ordering::Relaxed);
        }
        VERSION.fetch_add(1, Ordering::AcqRel);
    }
}

unsafe fn save(c: u32) {
    let name = crate::EXE_NAME.get();
    if name[0] == 0 {
        return;
    }
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            COLORS_KEY.as_ptr(),
            name.as_ptr(),
            REG_DWORD,
            (&c as *const u32).cast(),
            4,
        );
    }
}

/// Tema/cor lembrada chegaram: quem ainda não leu cor própria troca para a nova inicial.
pub unsafe fn settings_arrived(st: *mut WinState) {
    unsafe {
        (*st).settings = version();
        if (*st).dead || (*st).tool || (*st).color_read || (*st).patch {
            return;
        }
        let c = initial(false);
        if c != (*st).color {
            apply(st, c);
            win::sync(st);
        }
    }
}

pub unsafe fn start_fast(st: *mut WinState) {
    unsafe {
        if (*st).tool || (*st).bar.is_null() {
            return;
        }
        (*st).fast_until = now().wrapping_add(FAST_FOR_MS);
        set_timer(st, FAST_MS);
    }
}

pub unsafe fn stop(st: *mut WinState) {
    unsafe {
        if !(*st).bar.is_null() {
            KillTimer((*st).bar, COLOR_TIMER);
        }
        (*st).timer_ms = 0;
    }
}

unsafe fn set_timer(st: *mut WinState, ms: u32) {
    unsafe {
        if (*st).timer_ms != ms && !(*st).bar.is_null() {
            SetTimer((*st).bar, COLOR_TIMER, ms, core::ptr::null());
            (*st).timer_ms = ms;
        }
    }
}

pub unsafe fn activation_changed(st: *mut WinState) {
    unsafe {
        if !(*st).shown {
            return;
        }
        if (*st).active {
            start_fast(st);
        } else if !(*st).tool {
            set_timer(st, SLOW_INACTIVE_MS);
        }
    }
}

pub unsafe fn on_timer(st: *mut WinState) {
    unsafe {
        if (*st).dead {
            return;
        }
        if (*st).settings != version() {
            settings_arrived(st);
        }
        read(st);
        if reached(now(), (*st).fast_until) {
            set_timer(st, if (*st).active { SLOW_ACTIVE_MS } else { SLOW_INACTIVE_MS });
        }
    }
}

/// Uma leitura da cor do topo do programa; aplica se mudou e lembra quando duas concordam.
pub unsafe fn read(st: *mut WinState) {
    unsafe {
        if (*st).dead || (*st).tool || !reached(now(), (*st).freeze_until) {
            return;
        }
        let hwnd = (*st).hwnd;
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 {
            return;
        }
        if (*st).patch {
            // Primeira leitura na hora; depois, no máximo 4 por segundo (cópia da tela).
            if (*st).color_read && now().wrapping_sub((*st).last_screen) < SCREEN_EVERY_MS {
                return;
            }
            (*st).last_screen = now();
            let Some((c, edge)) = sample_patch(st) else { return };
            (*st).color_read = true;
            if edge != (*st).edge {
                (*st).edge = edge;
                (*st).dirty = true;
            }
            if c != (*st).color {
                apply(st, c);
            }
            if (*st).dirty {
                win::sync(st);
            }
            return;
        }
        let mut c = sample(st, false);
        if c.is_none() && GetForegroundWindow() == hwnd && now().wrapping_sub((*st).last_screen) >= SCREEN_EVERY_MS {
            (*st).last_screen = now();
            c = sample(st, true);
        }
        let Some(c) = c else { return };
        (*st).color_read = true;
        if c != (*st).color {
            apply(st, c);
            win::sync(st);
        }
        if (*st).last_read == c && REMEMBERED.load(Ordering::Relaxed) != 0x0100_0000 | c {
            REMEMBERED.store(0x0100_0000 | c, Ordering::Relaxed);
            PENDING_SAVE.store(0x0100_0000 | c, Ordering::Release);
            kick();
        }
        (*st).last_read = c;
    }
}

/// Copia a faixa de 4 px abaixo do topo da área cliente (do DC da janela ou da tela).
unsafe fn sample(st: *mut WinState, screen: bool) -> Option<u32> {
    unsafe {
        let hwnd = (*st).hwnd;
        let mut cr = RECT::default();
        if GetClientRect(hwnd, &mut cr) == 0 || cr.right < 16 || cr.bottom < 6 {
            return None;
        }
        let w = cr.right;
        let mut pt = POINT::default();
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if ClientToScreen(hwnd, &mut pt) == 0 || mon.is_null() || GetMonitorInfoW(mon, &mut mi) == 0 {
            return None;
        }
        // Só a parte da faixa que está dentro do monitor: fora da tela a cópia vem em branco.
        let m = mi.rcMonitor;
        if pt.y + 1 < m.top || pt.y + 5 > m.bottom {
            return None;
        }
        let from = (m.left - pt.x).max(0);
        let to = (m.right - pt.x).min(w);
        if to - from < 16 || !(*st).sample.ensure(w, 4) {
            return None;
        }
        let (src_wnd, x, y) = if screen { (null_mut(), pt.x, pt.y + 1) } else { (hwnd, 0, 1) };
        let dc = GetDC(src_wnd);
        if dc.is_null() {
            return None;
        }
        let ok = BitBlt((*st).sample.dc, 0, 0, w, 4, dc, x, y, SRCCOPY);
        ReleaseDC(src_wnd, dc);
        GdiFlush();
        if ok == 0 {
            return None;
        }
        mode((*st).sample.pixels(), w, from, to)
    }
}

/// Modo cobrir: a cor dos botões do programa, debaixo da sobreposta (a cópia da tela sem
/// `CAPTUREBLT` não inclui janelas em camadas), numa faixa de 4 px perto do topo, longe dos
/// símbolos. Só se o pedaço estiver à vista: nada de outra janela por cima.
/// Cor da barra e, de cima para baixo, a das últimas linhas que forem diferentes dela.
unsafe fn sample_patch(st: *mut WinState) -> Option<(u32, [Option<u32>; win::EDGE_ROWS])> {
    unsafe {
        let r = (*st).rect;
        if r.width() < 16 || r.height() < 10 {
            return None;
        }
        // Janela desenhada só por composição (Terminal, apps WinUI): a cópia comum da tela a
        // pula e devolve o que está atrás. Aí lê uma faixa logo à esquerda da sobreposta, com
        // as camadas (a sobreposta não está nela).
        let composed = GetWindowLongW((*st).hwnd, GWL_EXSTYLE) as u32 & WS_EX_NOREDIRECTIONBITMAP != 0;
        let (left, w, rop) = if composed {
            let w = ((48.0 * crate::win::scale_of((*st).hwnd)) as i32).max(16);
            (r.left - 2 - w, w, SRCCOPY | CAPTUREBLT)
        } else {
            (r.left, r.width(), SRCCOPY)
        };
        let under = WindowFromPoint(POINT { x: left + w / 2, y: r.top + 3 });
        if under.is_null() || GetAncestor(under, GA_ROOTOWNER) != (*st).hwnd || !(*st).sample.ensure(w, 4 + win::EDGE_ROWS as i32) {
            return None;
        }
        let dc = GetDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let ok = BitBlt((*st).sample.dc, 0, 0, w, 4, dc, left, r.top + 2, rop) != 0
            && BitBlt((*st).sample.dc, 0, 4, w, win::EDGE_ROWS as i32, dc, left, r.bottom - win::EDGE_ROWS as i32, rop) != 0;
        ReleaseDC(null_mut(), dc);
        GdiFlush();
        if !ok {
            return None;
        }
        let px = (*st).sample.pixels();
        let color = mode(px, w, 0, w)?;
        // Últimas linhas: a cor que mais aparece em cada uma (do meio da faixa). Só conta se
        // for a maioria da linha (senão é desenho, não separação).
        let (a, b) = (w as usize / 10, w as usize - w as usize / 10);
        let mut edge = [None; win::EDGE_ROWS];
        for (i, slot) in edge.iter_mut().enumerate() {
            let start = (4 + i) * w as usize;
            let Some(row) = px.get(start + a..start + b) else { continue };
            let mut best = (color, 0usize);
            for &v in row {
                let v = v & 0xFF_FFFF;
                let n = row.iter().filter(|&&x| x & 0xFF_FFFF == v).count();
                if n > best.1 {
                    best = (v, n);
                }
            }
            *slot = (best.0 != color && best.1 * 2 > row.len()).then_some(best.0);
        }
        Some((color, edge))
    }
}

/// Cor mais frequente de ~40 colunas × 4 linhas de `from..to`, ignorando 10% de cada lado. Preto puro
/// vencendo = o programa ainda não pintou.
fn mode(px: &[u32], w: i32, from: i32, to: i32) -> Option<u32> {
    let mut vals = [0u32; 160];
    let mut n = 0usize;
    let x0 = from + (to - from) / 10;
    let span = (to - from) - 2 * ((to - from) / 10);
    let cols = span.clamp(1, 40);
    for row in 0..4 {
        for c in 0..cols {
            let x = x0 + c * span / cols;
            if let (Some(&v), Some(slot)) = (px.get((row * w + x) as usize), vals.get_mut(n)) {
                *slot = v & 0xFF_FFFF;
                n += 1;
            }
        }
    }
    let vals = vals.get(..n)?;
    let mut best = (0u32, 0usize);
    for (i, &v) in vals.iter().enumerate() {
        if vals.get(..i).is_some_and(|before| before.contains(&v)) {
            continue;
        }
        let count = vals.iter().filter(|&&x| x == v).count();
        if count > best.1 {
            best = (v, count);
        }
    }
    (best.1 > 0 && best.0 != 0).then_some(best.0)
}
