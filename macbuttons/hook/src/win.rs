//! Uma janela tratada: escolher, esconder o nativo, subclasse, manter a sobreposta no lugar e
//! desfazer.
//!
//! O estado (`WinState`) vive numa `Box` presa à subclasse (`dwRefData`). Como a janela pode
//! ser destruída ou desfeita no meio de uma mensagem (reentrância: o programa fecha dentro do
//! `WM_SYSCOMMAND`, o dock manda desfazer durante um laço modal...), o estado só é liberado
//! quando a última chamada aninhada termina (`depth`). Pelo mesmo motivo, as funções que
//! chamam a janela do programa trabalham com o ponteiro cru, não com `&mut`.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::ffi::c_void;
use core::ptr::null_mut;

use crate::ffi::*;
use crate::paint::{Font, Surface};
use crate::shared::{BAR_CLASS_W, PROP_W};

/// ID fixo da subclasse (outras cópias da DLL usam o mesmo).
pub const SUBCLASS_ID: usize = 0x4D61_6342;
/// Bits que somem do estilo (e voltam no desfazer).
const MASK: u32 = WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU;
/// Quantas vezes o programa pode devolver os botões nativos antes de desistirmos de tirar.
const MAX_RESTYLES: u8 = 16;

/// Medidas dos círculos em pt (§7.1 e §7.2 da especificação).
pub struct Layout {
    pub first: f32,
    pub step: f32,
    pub radius: f32,
}

pub const NORMAL: Layout = Layout { first: 23.0, step: 23.0, radius: 7.0 };
pub const TOOL: Layout = Layout { first: 14.0, step: 20.0, radius: 6.0 };

impl Layout {
    /// Até onde a sobreposta segura o mouse (o resto é da barra nativa).
    pub fn zone(&self) -> f32 {
        self.first + 2.0 * self.step + self.radius
    }
}

pub struct WinState {
    pub hwnd: Hwnd,
    /// Modo "cobrir os botões" (`patch.rs`): o programa desenha a própria barra e nada nele
    /// é mudado; a sobreposta só cobre os botões dele.
    pub patch: bool,
    /// Modo cobrir: posição dos botões em relação ao retângulo visível da janela (`left` e
    /// `right` contados da borda direita, `top` e `bottom` do topo).
    pub poff: RECT,
    /// Modo cobrir: retângulo visível na última sondagem (outro tamanho = sondar de novo).
    pub probed: RECT,
    /// Modo cobrir: a última sondagem não achou os botões (a sobreposta fica escondida).
    pub missing: bool,
    /// Sondagens seguidas que falharam (o programa pode demorar a refazer a barra).
    pub retries: u8,
    pub probe_pending: bool,
    /// Janela sobreposta (nula depois de destruída).
    pub bar: Hwnd,
    pub orig_style: u32,
    pub dropshadow: bool,
    pub orig_dark: i32,
    /// Janela de ferramenta: medidas menores e barra de cor fixa.
    pub tool: bool,
    /// Desenha pela GPU (`WS_EX_NOREDIRECTIONBITMAP`) ou é GTK: a sobreposta pinta o fundo.
    pub gpu: bool,
    /// Cor da barra (0x00RRGGBB).
    pub color: u32,
    /// Modo cobrir: as 4 últimas linhas da barra do programa, de cima para baixo, quando têm
    /// outra cor (linha de separação do Terminal do Windows, começo do conteúdo). A sobreposta
    /// cobre essas linhas e as redesenha.
    pub edge: [Option<u32>; EDGE_ROWS],
    /// Última cor lida (para gravar só quando duas leituras concordam); `u32::MAX` = nenhuma.
    pub last_read: u32,
    pub color_read: bool,
    /// Versão das configurações (tema, cor lembrada) usada na cor atual.
    pub settings: u32,
    pub active: bool,
    pub hover: bool,
    pub tracking: bool,
    /// Botão apertado (0 fechar, 1 minimizar, 2 ampliar; -1 nenhum).
    pub pressed: i32,
    pub fullscreen: bool,
    pub shown: bool,
    pub painted: bool,
    pub dirty: bool,
    /// Retângulo da sobreposta na tela.
    pub rect: RECT,
    pub scale: f32,
    pub title: Vec<u16>,
    pub fast_until: u32,
    pub freeze_until: u32,
    pub last_screen: u32,
    pub timer_ms: u32,
    pub restyles: u8,
    /// `sync` em andamento: as mensagens que ele mesmo provoca não o chamam de novo.
    syncing: bool,
    /// Idem para `keep_above` (mexer na ordem Z avisa a janela, que pede de novo).
    ordering: bool,
    depth: u32,
    pub dead: bool,
    pub surface: Surface,
    pub text: Surface,
    pub sample: Surface,
    pub font: Font,
}

impl WinState {
    pub fn layout(&self) -> &'static Layout {
        if self.tool { &TOOL } else { &NORMAL }
    }
    /// Centro do círculo `i` (0 fechar, 1 minimizar, 2 ampliar) em px, a partir da esquerda
    /// da sobreposta. No modo cobrir, os três ficam centralizados sobre os botões do programa.
    pub fn circle_x(&self, i: usize) -> f32 {
        let l = self.layout();
        if self.patch {
            let span = 2.0 * l.step * self.scale;
            (self.rect.width() as f32 - span) / 2.0 + l.step * self.scale * i as f32
        } else {
            (l.first + l.step * i as f32) * self.scale
        }
    }
    pub fn can_minimize(&self) -> bool {
        self.orig_style & WS_MINIMIZEBOX != 0
    }
    pub fn can_zoom(&self) -> bool {
        self.orig_style & WS_MAXIMIZEBOX != 0
    }
}

pub fn now() -> u32 {
    unsafe { GetTickCount() }
}

/// `a` já passou de `b` (com a volta do contador de 49 dias).
pub fn reached(a: u32, b: u32) -> bool {
    a.wrapping_sub(b) as i32 >= 0
}

pub unsafe fn scale_of(hwnd: Hwnd) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

/// Borda de redimensionar (fica para fora da tela quando maximizada).
pub unsafe fn frame(hwnd: Hwnd) -> i32 {
    unsafe {
        let dpi = match GetDpiForWindow(hwnd) {
            0 => 96,
            d => d,
        };
        GetSystemMetricsForDpi(SM_CYFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

pub unsafe fn class_name(hwnd: Hwnd, buf: &mut [u16; 64]) -> usize {
    unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize }
}

/// Faixa da barra na tela: da esquerda à direita da área cliente, do topo visível até o
/// topo da área cliente (ou da barra de menus, se houver).
pub unsafe fn strip(hwnd: Hwnd) -> Option<RECT> {
    unsafe {
        let mut wr = RECT::default();
        let mut cr = RECT::default();
        let mut pt = POINT::default();
        if GetWindowRect(hwnd, &mut wr) == 0 || GetClientRect(hwnd, &mut cr) == 0 || ClientToScreen(hwnd, &mut pt) == 0 {
            return None;
        }
        let top = if IsZoomed(hwnd) != 0 { wr.top + frame(hwnd) } else { wr.top + 1 };
        let mut bottom = pt.y;
        if !GetMenu(hwnd).is_null() {
            let mut mbi = MENUBARINFO {
                cbSize: size_of::<MENUBARINFO>() as u32,
                rcBar: RECT::default(),
                hMenu: null_mut(),
                hwndMenu: null_mut(),
                flags: 0,
            };
            if GetMenuBarInfo(hwnd, OBJID_MENU, 0, &mut mbi) != 0 && mbi.rcBar.bottom > mbi.rcBar.top {
                bottom = bottom.min(mbi.rcBar.top);
            }
        }
        let r = RECT { left: pt.x, top, right: pt.x + cr.right, bottom };
        (r.width() > 0 && r.height() > 0).then_some(r)
    }
}

/// Tela cheia: a área cliente cobre o monitor (maximizada só conta se a área de trabalho for
/// menor que o monitor). Não depende do estilo: players e jogos mantêm `WS_CAPTION`.
pub unsafe fn fullscreen(hwnd: Hwnd) -> bool {
    unsafe {
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut cr = RECT::default();
        let mut pt = POINT::default();
        if mon.is_null() || GetMonitorInfoW(mon, &mut mi) == 0 || GetClientRect(hwnd, &mut cr) == 0 || ClientToScreen(hwnd, &mut pt) == 0 {
            return false;
        }
        let m = mi.rcMonitor;
        let covers = pt.x <= m.left && pt.y <= m.top && pt.x + cr.right >= m.right && pt.y + cr.bottom >= m.bottom;
        if IsZoomed(hwnd) != 0 { covers && mi.rcWork != m } else { covers }
    }
}

/// Decide e trata. `showing`: chamado no `WM_SHOWWINDOW` (a janela ainda não está visível).
pub unsafe fn try_treat(hwnd: Hwnd, showing: bool) {
    unsafe {
        if hwnd.is_null() || GetAncestor(hwnd, GA_ROOT) != hwnd {
            return;
        }
        if !showing && IsWindowVisible(hwnd) == 0 {
            return;
        }
        let module = crate::module();
        let mark = GetPropW(hwnd, PROP_W.as_ptr());
        if mark == module {
            return;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if style & WS_CHILD != 0 || ex & WS_EX_NOACTIVATE != 0 {
            return;
        }
        let mut class = [0u16; 64];
        let n = class_name(hwnd, &mut class);
        let class = class.get(..n).unwrap_or(&[]);
        if crate::same_text(class, &BAR_CLASS_W) || crate::starts_with(class, "#32768") || crate::starts_with(class, "Ghost") {
            return;
        }
        // Ferramenta só com barra completa e (dono ou menu do sistema): plug-ins de áudio
        // entram; paletas soltas sem fechar ficam de fora.
        let tool = ex & WS_EX_TOOLWINDOW != 0;
        if tool && GetWindow(hwnd, GW_OWNER).is_null() && style & WS_SYSMENU == 0 {
            return;
        }
        // Chromium nunca tem a barra nativa trocada: no máximo os botões cobertos.
        let chromium = crate::starts_with(class, "Chrome_WidgetWin");
        let s = scale_of(hwnd);
        let native = !chromium
            && style & WS_CAPTION == WS_CAPTION
            && strip(hwnd).is_some_and(|r| r.height() as f32 >= 20.0 * s && r.height() as f32 <= 90.0 * s);
        if native {
            if !take_over(hwnd, mark) {
                return;
            }
            let gpu = ex & WS_EX_NOREDIRECTIONBITMAP != 0 || crate::starts_with(class, "gdkWindow");
            let mozilla = crate::starts_with(class, "Mozilla");
            treat(hwnd, style, tool, gpu, mozilla);
            return;
        }
        // Barra própria: só visível (a posição dos botões precisa estar valendo).
        if showing || tool || !crate::patch::has_buttons(hwnd) {
            return;
        }
        let Some(found) = crate::patch::probe(hwnd) else { return };
        if take_over(hwnd, mark) {
            treat_patch(hwnd, &found);
        }
    }
}

/// Tratada por uma versão anterior da DLL: pede para ela desfazer e assume (`false` se não
/// largou).
unsafe fn take_over(hwnd: Hwnd, mark: Handle) -> bool {
    unsafe {
        if mark.is_null() {
            return true;
        }
        let undo = crate::scan::undo_msg();
        for _ in 0..4 {
            SendMessageW(hwnd, undo, 0, 0);
            if GetPropW(hwnd, PROP_W.as_ptr()).is_null() {
                return true;
            }
        }
        false
    }
}

fn new_state(hwnd: Hwnd, style: u32, tool: bool, gpu: bool) -> WinState {
    WinState {
        hwnd,
        patch: false,
        poff: RECT::default(),
        probed: RECT::default(),
        missing: false,
        retries: 0,
        probe_pending: false,
        bar: null_mut(),
        orig_style: style,
        dropshadow: false,
        orig_dark: 0,
        tool,
        gpu,
        color: 0,
        edge: [None; EDGE_ROWS],
        last_read: u32::MAX,
        color_read: false,
        settings: crate::color::version(),
        active: unsafe { GetForegroundWindow() } == hwnd,
        hover: false,
        tracking: false,
        pressed: -1,
        fullscreen: false,
        shown: false,
        painted: false,
        dirty: true,
        rect: RECT::default(),
        scale: unsafe { scale_of(hwnd) },
        title: Vec::new(),
        fast_until: 0,
        freeze_until: 0,
        last_screen: 0,
        timer_ms: 0,
        restyles: 0,
        syncing: false,
        ordering: false,
        depth: 0,
        dead: false,
        surface: Surface::new(),
        text: Surface::new(),
        sample: Surface::new(),
        font: Font::new(),
    }
}

/// Guarda a posição dos botões achados em relação ao retângulo visível `v`.
unsafe fn set_found(st: *mut WinState, f: &crate::patch::Found, v: RECT) {
    unsafe {
        let r = f.rect;
        (*st).poff = RECT { left: v.right - r.left, top: r.top - v.top, right: v.right - r.right, bottom: r.bottom - v.top };
        (*st).probed = v;
        (*st).missing = false;
        let mut bits = 0;
        if f.min {
            bits |= WS_MINIMIZEBOX;
        }
        if f.max {
            bits |= WS_MAXIMIZEBOX;
        }
        (*st).orig_style = ((*st).orig_style & !MASK) | bits;
        (*st).dirty = true;
    }
}

/// Modo cobrir: nada muda na janela do programa; só a subclasse (para acompanhar posição,
/// ativação e fim) e a sobreposta.
unsafe fn treat_patch(hwnd: Hwnd, found: &crate::patch::Found) {
    unsafe {
        let Some(v) = crate::patch::visible(hwnd) else { return };
        let mut state = new_state(hwnd, 0, false, false);
        state.patch = true;
        let st = Box::into_raw(Box::new(state));
        set_found(st, found, v);
        if SetWindowSubclass(hwnd, subclass_proc, SUBCLASS_ID, st as usize) == 0 {
            drop(Box::from_raw(st));
            return;
        }
        SetPropW(hwnd, PROP_W.as_ptr(), crate::module());
        no_transitions(hwnd, true);
        crate::bar::create(st);
        sync(st);
    }
}

/// Sem a animação do Windows ao ampliar, restaurar e minimizar: a sobreposta é outra janela
/// e ficaria para trás (escondida ou no lugar antigo) enquanto a do programa anima. O
/// minimizar ganha a animação do dock, que fotografa a janela junto com a sobreposta.
unsafe fn no_transitions(hwnd: Hwnd, on: bool) {
    unsafe { set_dword(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, on as u32) };
}

/// Modo cobrir: sonda de novo (agendada depois de mudar de tamanho).
pub unsafe fn reprobe(st: *mut WinState) {
    unsafe {
        (*st).probe_pending = false;
        if (*st).dead {
            return;
        }
        let hwnd = (*st).hwnd;
        let v = crate::patch::visible(hwnd);
        match (crate::patch::probe(hwnd), v) {
            (Some(f), Some(v)) => {
                (*st).retries = 0;
                set_found(st, &f, v);
            }
            // O programa pode ainda estar refazendo a barra: tenta de novo antes de desistir,
            // com a sobreposta onde estava (presa à borda direita).
            _ if (*st).retries < 5 => {
                (*st).retries += 1;
                schedule_probe(st);
            }
            (_, v) => {
                (*st).retries = 0;
                (*st).missing = true;
                if let Some(v) = v {
                    (*st).probed = v;
                }
            }
        }
        sync(st);
    }
}

unsafe fn schedule_probe(st: *mut WinState) {
    unsafe {
        if !(*st).probe_pending && !(*st).bar.is_null() {
            (*st).probe_pending = SetTimer((*st).bar, crate::bar::PROBE_TIMER, 150, core::ptr::null()) != 0;
        }
    }
}

/// Modo cobrir: onde a sobreposta fica agora (presa à borda direita até a próxima sondagem).
unsafe fn patch_rect(st: *mut WinState) -> Option<RECT> {
    unsafe {
        let v = crate::patch::visible((*st).hwnd)?;
        let p = (*st).probed;
        if v.width() != p.width() || v.height() != p.height() {
            schedule_probe(st);
        }
        if (*st).missing {
            return None;
        }
        let o = (*st).poff;
        Some(RECT { left: v.right - o.left, top: v.top + o.top, right: v.right - o.right, bottom: v.top + o.bottom })
    }
}

unsafe fn treat(hwnd: Hwnd, style: u32, tool: bool, gpu: bool, mozilla: bool) {
    unsafe {
        let st = Box::into_raw(Box::new(new_state(hwnd, style, tool, gpu)));
        // A marca antes de qualquer mudança: as mensagens que elas geram não tratam de novo.
        if SetWindowSubclass(hwnd, subclass_proc, SUBCLASS_ID, st as usize) == 0 {
            drop(Box::from_raw(st));
            return;
        }
        SetPropW(hwnd, PROP_W.as_ptr(), crate::module());

        let mut dark = 0i32;
        if DwmGetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (&mut dark as *mut i32).cast(), 4) >= 0 {
            (*st).orig_dark = dark;
        }
        let opts = WTA_OPTIONS { dwFlags: WTNCA_HIDE, dwMask: WTNCA_HIDE };
        SetWindowThemeAttribute(hwnd, WTA_NONCLIENT, (&opts as *const WTA_OPTIONS).cast(), size_of::<WTA_OPTIONS>() as u32);
        strip_style(hwnd);
        // Sombra antiga de classe (diálogos): desenhava um retângulo escuro em volta.
        let cs = GetClassLongW(hwnd, GCL_STYLE);
        if cs & CS_DROPSHADOW != 0 {
            SetClassLongW(hwnd, GCL_STYLE, (cs & !CS_DROPSHADOW) as i32);
            (*st).dropshadow = true;
        }
        set_dword(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND);
        no_transitions(hwnd, true);
        (*st).title = read_title(hwnd);
        crate::color::apply(st, crate::color::initial((*st).tool));
        SetWindowPos(hwnd, null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        // O Firefox só aplica a moldura nova depois de se mover: empurrão de 1 px e volta.
        if mozilla && IsZoomed(hwnd) == 0 && IsIconic(hwnd) == 0 {
            let mut wr = RECT::default();
            if GetWindowRect(hwnd, &mut wr) != 0 {
                let f = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE;
                SetWindowPos(hwnd, null_mut(), wr.left + 1, wr.top, 0, 0, f);
                SetWindowPos(hwnd, null_mut(), wr.left, wr.top, 0, 0, f);
            }
        }
        if (*st).dead {
            return;
        }
        crate::bar::create(st);
        sync(st);
    }
}

pub unsafe fn set_dword(hwnd: Hwnd, attr: u32, value: u32) {
    unsafe {
        DwmSetWindowAttribute(hwnd, attr, (&value as *const u32).cast::<c_void>(), 4);
    }
}

unsafe fn strip_style(hwnd: Hwnd) {
    unsafe {
        let cur = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        if cur & MASK != 0 {
            SetWindowLongW(hwnd, GWL_STYLE, (cur & !MASK) as i32);
        }
    }
}

pub unsafe fn read_title(hwnd: Hwnd) -> Vec<u16> {
    unsafe {
        let n = GetWindowTextLengthW(hwnd).clamp(0, 512) as usize;
        let mut v: Vec<u16> = Vec::new();
        if n == 0 {
            return v;
        }
        v.resize(n + 1, 0);
        let got = GetWindowTextW(hwnd, v.as_mut_ptr(), v.len() as i32).max(0) as usize;
        v.truncate(got.min(n));
        v
    }
}

/// Posição, visibilidade e conteúdo da sobreposta conforme a janela.
pub unsafe fn sync(st: *mut WinState) {
    unsafe {
        if (*st).dead || (*st).bar.is_null() || (*st).syncing {
            return;
        }
        (*st).syncing = true;
        sync_now(st);
        (*st).syncing = false;
    }
}

unsafe fn sync_now(st: *mut WinState) {
    unsafe {
        let hwnd = (*st).hwnd;
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let patch = (*st).patch;
        let visible = IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 && (patch || style & WS_CAPTION == WS_CAPTION);
        let fs = visible && fullscreen(hwnd);
        if fs != (*st).fullscreen && patch {
            (*st).fullscreen = fs;
            (*st).dirty = true;
        } else if fs != (*st).fullscreen {
            (*st).fullscreen = fs;
            set_dword(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, if fs { DWMWCP_DONOTROUND } else { DWMWCP_ROUND });
            let border = if fs { DWMWA_COLOR_NONE } else { crate::color::colorref(crate::color::darken((*st).color)) };
            set_dword(hwnd, DWMWA_BORDER_COLOR, border);
        }
        let rect = if !visible || fs {
            None
        } else if patch {
            patch_rect(st)
        } else {
            strip(hwnd)
        };
        let Some(r) = rect else {
            hide(st);
            return;
        };
        // Modo cobrir: só aparece depois de ler a cor da barra (senão cobriria os botões do
        // programa com uma cor errada).
        if patch && !(*st).color_read {
            (*st).rect = r;
            crate::color::read(st);
            if !(*st).color_read {
                if (*st).timer_ms == 0 {
                    crate::color::start_fast(st);
                }
                hide(st);
                return;
            }
        }
        let s = scale_of(hwnd);
        if s != (*st).scale {
            (*st).scale = s;
            (*st).font.reset();
            (*st).dirty = true;
        }
        let old = (*st).rect;
        if r.width() != old.width() || r.height() != old.height() {
            (*st).dirty = true;
        }
        let moved = r.left != old.left || r.top != old.top;
        (*st).rect = r;
        if (*st).dirty {
            crate::paint::render(st);
        } else if moved {
            SetWindowPos((*st).bar, null_mut(), r.left, r.top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
        }
        if !(*st).shown && !(*st).bar.is_null() {
            (*st).shown = true;
            ShowWindow((*st).bar, SW_SHOWNOACTIVATE);
            keep_above(st);
            crate::color::start_fast(st);
        }
    }
}

unsafe fn hide(st: *mut WinState) {
    unsafe {
        if (*st).shown {
            (*st).shown = false;
            (*st).hover = false;
            if !(*st).bar.is_null() {
                ShowWindow((*st).bar, SW_HIDE);
                crate::color::stop(st);
            }
        }
    }
}

/// Mantém a sobreposta logo acima da janela na ordem Z (só janelas dela no meio). Evita que
/// fique por cima de outras janelas ou atrás de plug-ins trazidos com `SWP_NOOWNERZORDER`.
pub unsafe fn keep_above(st: *mut WinState) {
    unsafe {
        let (hwnd, bar) = ((*st).hwnd, (*st).bar);
        if bar.is_null() || !(*st).shown || (*st).ordering {
            return;
        }
        (*st).ordering = true;
        let mut prev = GetWindow(hwnd, GW_HWNDPREV);
        let mut guard = 0;
        while !prev.is_null() && prev != bar && GetWindow(prev, GW_OWNER) == hwnd && guard < 64 {
            prev = GetWindow(prev, GW_HWNDPREV);
            guard += 1;
        }
        if prev == bar {
            (*st).ordering = false;
            return;
        }
        // Acima só há janelas "sempre visíveis": o topo da faixa comum é logo abaixo delas.
        let topmost = |h: Hwnd| GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0;
        let after = if prev.is_null() || (topmost(prev) && !topmost(hwnd)) { HWND_TOP } else { prev };
        SetWindowPos(bar, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
        (*st).ordering = false;
    }
}

pub unsafe fn toggle_zoom(hwnd: Hwnd) {
    unsafe {
        ShowWindow(hwnd, if IsZoomed(hwnd) != 0 { SW_RESTORE } else { SW_MAXIMIZE });
    }
}

/// Sem `WS_MAXIMIZEBOX` o Windows maximizaria por cima da barra de tarefas: limita à área de
/// trabalho (bordas invisíveis para fora), se o programa não pediu um tamanho próprio.
unsafe fn fix_minmax(hwnd: Hwnd, lp: isize) {
    unsafe {
        if lp == 0 {
            return;
        }
        let mmi = &mut *(lp as *mut MINMAXINFO);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if mon.is_null() || GetMonitorInfoW(mon, &mut mi) == 0 {
            return;
        }
        let (m, w) = (mi.rcMonitor, mi.rcWork);
        if mmi.ptMaxSize.x < m.width() || mmi.ptMaxSize.y < m.height() {
            return;
        }
        let f = frame(hwnd);
        mmi.ptMaxPosition = POINT { x: w.left - m.left - f, y: w.top - m.top - f };
        mmi.ptMaxSize = POINT { x: w.width() + 2 * f, y: w.height() + 2 * f };
    }
}

unsafe extern "system" fn subclass_proc(hwnd: Hwnd, msg: u32, wp: usize, lp: isize, _id: usize, data: usize) -> isize {
    unsafe {
        let st = data as *mut WinState;
        if st.is_null() {
            return DefSubclassProc(hwnd, msg, wp, lp);
        }
        (*st).depth += 1;
        let r = handle(st, hwnd, msg, wp, lp);
        (*st).depth -= 1;
        release(st);
        r
    }
}

/// Libera o estado quando desfeito/destruído e ninguém mais está usando.
pub unsafe fn release(st: *mut WinState) {
    unsafe {
        if (*st).dead && (*st).depth == 0 {
            drop(Box::from_raw(st));
        }
    }
}

/// Entra numa chamada que usa o estado (a sobreposta também usa).
pub unsafe fn enter(st: *mut WinState) {
    unsafe { (*st).depth += 1 };
}

pub unsafe fn leave(st: *mut WinState) {
    unsafe {
        (*st).depth -= 1;
        release(st);
    }
}

unsafe fn handle(st: *mut WinState, hwnd: Hwnd, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe {
        if (*st).dead {
            return DefSubclassProc(hwnd, msg, wp, lp);
        }
        if msg == crate::scan::undo_msg() {
            undo(st);
            return 1;
        }
        if msg == WM_NCDESTROY {
            destroyed(st);
            return DefSubclassProc(hwnd, msg, wp, lp);
        }
        let native = !(*st).patch;
        match msg {
            _ if !native => {}
            // Sem `WS_MAXIMIZEBOX` o Windows não amplia sozinho no duplo clique na barra.
            WM_NCLBUTTONDBLCLK if wp == HTCAPTION && (*st).can_zoom() => {
                toggle_zoom(hwnd);
                return 0;
            }
            // Minimizar/maximizar pedidos pela barra de tarefas, atalhos ou pelo programa.
            WM_SYSCOMMAND => match wp & 0xFFF0 {
                SC_MAXIMIZE if (*st).can_zoom() && IsZoomed(hwnd) == 0 => {
                    ShowWindow(hwnd, SW_MAXIMIZE);
                    return 0;
                }
                SC_MINIMIZE if (*st).can_minimize() => {
                    ShowWindow(hwnd, SW_MINIMIZE);
                    return 0;
                }
                _ => {}
            },
            _ => {}
        }
        let r = DefSubclassProc(hwnd, msg, wp, lp);
        if (*st).dead {
            return r;
        }
        match msg {
            WM_WINDOWPOSCHANGED if lp != 0 => {
                let flags = (*(lp as *const WINDOWPOS)).flags;
                if flags & SWP_NOSIZE == 0 {
                    // Logo depois de mudar de tamanho o topo do programa ainda está preto.
                    (*st).freeze_until = now().wrapping_add(600);
                }
                sync(st);
                if flags & SWP_NOZORDER == 0 {
                    keep_above(st);
                }
            }
            WM_SHOWWINDOW => sync(st),
            WM_NCACTIVATE => {
                (*st).active = wp != 0;
                (*st).dirty = true;
                sync(st);
                if (*st).active {
                    keep_above(st);
                }
                crate::color::activation_changed(st);
            }
            WM_SETTEXT => {
                (*st).title = read_title(hwnd);
                (*st).dirty = true;
                sync(st);
            }
            WM_DPICHANGED => {
                (*st).font.reset();
                (*st).dirty = true;
                sync(st);
            }
            WM_SETTINGCHANGE if is_color_set(lp) => crate::color::reload_theme(),
            WM_PAINT if !(*st).painted => {
                (*st).painted = true;
                crate::color::read(st);
            }
            WM_GETMINMAXINFO if native => fix_minmax(hwnd, lp),
            // O programa devolveu os botões nativos: guarda o que ele quer e tira de novo.
            WM_STYLECHANGED if native && wp as i32 == GWL_STYLE && lp != 0 => {
                let new = (*(lp as *const STYLESTRUCT)).styleNew;
                if new & MASK != 0 && (*st).restyles < MAX_RESTYLES {
                    (*st).restyles += 1;
                    (*st).orig_style |= new & MASK;
                    strip_style(hwnd);
                    SetWindowPos(hwnd, null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                    (*st).dirty = true;
                }
                sync(st);
            }
            _ => {}
        }
        r
    }
}

/// `lParam` do `WM_SETTINGCHANGE` é "ImmersiveColorSet" (tema claro/escuro mudou)?
unsafe fn is_color_set(lp: isize) -> bool {
    if lp == 0 {
        return false;
    }
    let p = lp as *const u16;
    let n = unsafe { crate::wide_len(p, 64) };
    let s = unsafe { core::slice::from_raw_parts(p, n) };
    crate::same_text(s, &crate::shared::wide::<18>("ImmersiveColorSet\0"))
}

/// Restaura a janela como estava (§3.6) e solta a subclasse.
/// Linhas de baixo da barra do programa lidas e redesenhadas no modo cobrir.
pub const EDGE_ROWS: usize = 4;

pub unsafe fn undo(st: *mut WinState) {
    unsafe {
        if (*st).dead {
            return;
        }
        (*st).dead = true;
        let hwnd = (*st).hwnd;
        let bar = (*st).bar;
        if !bar.is_null() {
            DestroyWindow(bar);
            (*st).bar = null_mut();
        }
        no_transitions(hwnd, false);
        if (*st).patch {
            RemovePropW(hwnd, PROP_W.as_ptr());
            RemoveWindowSubclass(hwnd, subclass_proc, SUBCLASS_ID);
            return;
        }
        if (*st).dropshadow {
            let cs = GetClassLongW(hwnd, GCL_STYLE);
            SetClassLongW(hwnd, GCL_STYLE, (cs | CS_DROPSHADOW) as i32);
        }
        set_dword(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DEFAULT);
        set_dword(hwnd, DWMWA_BORDER_COLOR, DWMWA_COLOR_DEFAULT);
        set_dword(hwnd, DWMWA_CAPTION_COLOR, DWMWA_COLOR_DEFAULT);
        set_dword(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (*st).orig_dark as u32);
        let cur = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        SetWindowLongW(hwnd, GWL_STYLE, (cur | ((*st).orig_style & MASK)) as i32);
        let opts = WTA_OPTIONS { dwFlags: 0, dwMask: WTNCA_HIDE };
        SetWindowThemeAttribute(hwnd, WTA_NONCLIENT, (&opts as *const WTA_OPTIONS).cast(), size_of::<WTA_OPTIONS>() as u32);
        RemovePropW(hwnd, PROP_W.as_ptr());
        RemoveWindowSubclass(hwnd, subclass_proc, SUBCLASS_ID);
        SetWindowPos(hwnd, null_mut(), 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// `WM_NCDESTROY`: a sobreposta já foi junto (é possuída); solta o resto.
unsafe fn destroyed(st: *mut WinState) {
    unsafe {
        (*st).dead = true;
        let hwnd = (*st).hwnd;
        let bar = (*st).bar;
        if !bar.is_null() && IsWindow(bar) != 0 {
            DestroyWindow(bar);
        }
        (*st).bar = null_mut();
        if (*st).dropshadow {
            let cs = GetClassLongW(hwnd, GCL_STYLE);
            SetClassLongW(hwnd, GCL_STYLE, (cs | CS_DROPSHADOW) as i32);
        }
        RemovePropW(hwnd, PROP_W.as_ptr());
        RemoveWindowSubclass(hwnd, subclass_proc, SUBCLASS_ID);
    }
}
