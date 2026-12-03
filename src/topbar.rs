//! Topbar: barra fina no topo de cada monitor, estilo barra de menus do macOS.
//! Mesmo padrão do dock: janela de vidro atrás + janela em camadas por cima. A tinta, a
//! linha de baixo, o realce e os ícones da bandeja saem do tiny-skia; texto e glifos de
//! status são desenhados com DirectWrite (Direct2D ligado ao memdc da DIB).

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::time::{Duration, Instant};

use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Transform};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory,
    ID2D1DCRenderTarget, ID2D1Factory,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory,
    IDWriteFontCollection, IDWriteTextFormat, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors,
    GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::Shell::{
    ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABN_FULLSCREENAPP, ABN_POSCHANGED,
    APPBARDATA, SHAppBarMessage,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};
use windows_numerics::Vector2;

use crate::config::{self, Module};
use crate::glass;
use crate::panel::{self, PanelContent};
use crate::status::{self, Audio};
use crate::usage::Provider;

/// Botão usado num clique de ícone da bandeja.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayButton {
    Left,
    Right,
    Double,
}

/// Ícone da bandeja (já em tons de cinza e no tamanho certo, ~16 px × escala).
#[derive(Clone)]
pub struct TrayEntry {
    pub icon: Pixmap,
    pub tip: String,
    /// Chave no banco (`exe#uid`).
    pub key: String,
    /// Preferência do usuário: na barra (`true`) ou dentro da bandeja.
    pub shown: bool,
    /// Na barra de fato: `shown` menos os recolhidos por falta de espaço (refeito em `relayout`).
    pub visible: bool,
}

/// Callback de clique na bandeja: índice do ícone, botão e ponto (tela) onde menus devem abrir.
pub type TrayClick = fn(index: usize, button: TrayButton, anchor: POINT);

const WM_APPBAR: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_CLOCK: usize = 1;
/// Releitura da cor do app maximizado: logo depois de um evento de janela e, enquanto
/// pintada, de tempos em tempos (o app pode mudar de cor sem mexer na janela).
const TIMER_TINT: usize = 3;
/// Relê CPU/RAM (esquerda) e avisa a Central de Controle aberta.
const TIMER_STATS: usize = 4;
/// Releitura depois de eventos de janela: no máximo uma a cada TINT_THROTTLE_MS
/// (não é reiniciada a cada evento, senão uma rajada adiaria a cor até acabar).
const TIMER_TINT_EVENT: usize = 5;
const TINT_THROTTLE_MS: u32 = 50;
/// Monitores mudaram (conectar, resolução, escala): recria as barras depois de um respiro.
const TIMER_REBUILD: usize = 6;
const REBUILD_MS: u32 = 300;
const STATS_MS: u32 = 2000;
/// Relê o uso do Claude e do Codex (só com o módulo ligado).
const TIMER_USAGE: usize = 7;
/// Relê o layout de teclado do app em foco: o Win+Espaço e o Alt+Shift não avisam ninguém.
const TIMER_KEYBOARD: usize = 8;
const KEYBOARD_MS: u32 = 400;
/// Quadros da Dynamic Island (forma mudando, ondas da mídia); o intervalo vem de `island::step`.
const TIMER_ISLAND: usize = 9;
/// Largura (px) de cada fatia do brilho do wallpaper.
const LUMA_BUCKET: usize = 16;
pub(crate) const GLYPH_CPU: u16 = 0xE950;
const GLYPH_RAM: u16 = 0xE964;
const TINT_DEBOUNCE_MS: u32 = 120;
const TINT_REFRESH_MS: u32 = 1500;
/// Segunda leitura antes de gravar a cor de um app novo no banco.
const TINT_CONFIRM_MS: u32 = 400;
/// Wallpaper sob a barra: relido a cada evento durante WALL_SETTLE depois de a área ficar
/// livre; depois, no máximo a cada WALL_REFRESH.
const WALL_SETTLE: Duration = Duration::from_millis(1000);
const WALL_REFRESH: Duration = Duration::from_secs(5);

/// Altura da barra, espaço interno de cada item e largura de um glifo (px antes da escala).
const HEIGHT: f32 = 24.0;
const PAD: f32 = 6.0;
const GLYPH_W: f32 = 16.0;
const TRAY_PAD: f32 = 4.0;

thread_local! {
    /// Uma barra por monitor; a primeira é a do monitor principal.
    static BARS: RefCell<Vec<Bar>> = const { RefCell::new(Vec::new()) };
    /// Janela da barra principal: nunca muda (destino de mensagens de outros módulos).
    static MAIN: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    /// Som e CPU/RAM são um só para todas as barras.
    static AUDIO: RefCell<Option<Audio>> = const { RefCell::new(None) };
    static USAGE: RefCell<Option<status::Usage>> = const { RefCell::new(None) };
    static TRAY_CLICK: Cell<Option<TrayClick>> = const { Cell::new(None) };
    /// Barra cuja seta abriu a bandeja: cada barra recolhe ícones conforme a própria largura.
    static TRAY_BAR: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
    /// Ganchos de eventos de janela da barra (tirados em `destroy`).
    static HOOKS: RefCell<Vec<HWINEVENTHOOK>> = const { RefCell::new(Vec::new()) };
    /// Sigla do layout de teclado atual ("PT", "EN"; vazia com um layout só), igual em
    /// todas as barras, e o (layout, nº de layouts) de que ela saiu.
    static KEYBOARD: RefCell<String> = const { RefCell::new(String::new()) };
    static KEYBOARD_SEEN: Cell<(isize, usize)> = const { Cell::new((0, 0)) };
    /// Bateria mostrada no módulo de energia (None: sem bateria), igual em todas as barras.
    static BATTERY: Cell<Option<status::Battery>> = const { Cell::new(None) };
    /// Menus do app: telas já preenchidas com o app da frente e a barra já desenhada com eles.
    static APP_MENU_SEEDED: Cell<bool> = const { Cell::new(false) };
    static APP_MENU_DRAWN: Cell<bool> = const { Cell::new(false) };
}

/// A barra existe (foi criada e não foi desligada nas Configurações).
fn active() -> bool {
    !MAIN.get().is_invalid()
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Tray(usize),
    /// Seta que abre a bandeja (ícones ocultos e a escolha de quem fica na barra).
    Overflow,
    Clock,
    /// Central de Controle (último à direita): rede, Bluetooth, som, energia, mídia.
    Control,
    /// CPU e RAM à esquerda; o clique abre o Gerenciador de Tarefas.
    Stats,
    /// Uso do Claude ou do Codex (% da sessão de 5 h); o clique abre o painel de uso.
    Usage(crate::usage::Provider),
    /// Mostrar a área de trabalho (como o canto da barra de tarefas do Windows): o clique
    /// faz o Win+D, e o segundo clique traz as janelas de volta.
    Desktop,
    /// Idioma de entrada (layout de teclado): o clique abre a lista para trocar e a roda passa
    /// para o próximo.
    Keyboard,
    /// Bateria (glifo e %) ou só o botão de energia; o clique abre o menu de energia.
    Power,
    /// Dynamic Island (pílula desenhada em `redraw`); o clique abre o painel de mídia.
    Island,
    /// Histórico da área de transferência: o clique abre as últimas cópias.
    Clipboard,
    /// Nome do app em foco (o menu do app) e cada menu dele, pela ordem na barra.
    AppName,
    AppMenu(usize),
}

/// Glifo do botão de energia (PowerButton), no lugar da bateria quando não há uma.
const GLYPH_POWER: u16 = 0xE7E8;

/// Glifo do botão da área de trabalho (TVMonitor; existe na Fluent Icons e na MDL2 Assets).
const GLYPH_DESKTOP: u16 = 0xE7F4;

/// Item desenhado: faixa horizontal [l, r) e textos (layout, x, opacidade).
struct Item {
    kind: Kind,
    l: f32,
    r: f32,
    text: Vec<(IDWriteTextLayout, f32, f32)>,
}

/// Direct2D em software desenha direto na DIB, por cima do que já está nela, sem dispositivo
/// de GPU (96 dpi: 1 DIP = 1 px; a escala vai nos tamanhos). Um render target e uma fábrica
/// DirectWrite para todas as barras (mesma thread; BindDC troca a DIB a cada desenho): cada
/// render target em software custa ~2 MB.
pub(crate) fn shared_d2d() -> windows::core::Result<(ID2D1DCRenderTarget, IDWriteFactory)> {
    D2D.with_borrow_mut(|slot| {
        if let Some(pair) = slot {
            return Ok(pair.clone());
        }
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let target = factory.CreateDCRenderTarget(&props)?;
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            Ok(slot.insert((target, dwrite)).clone())
        }
    })
}

thread_local! {
    static D2D: RefCell<Option<(ID2D1DCRenderTarget, IDWriteFactory)>> = const { RefCell::new(None) };
}

/// Descarta o render target compartilhado; o próximo `shared_d2d` cria outro. Um alvo que
/// falhou no BindDC ou no EndDraw (ex.: D2DERR_RECREATE_TARGET) não volta sozinho: sem
/// isso, o texto de todas as barras (relógio, CPU/RAM, glifos) sumia até reabrir o dock.
/// Também solta o par na saída do dock (`teardown`), antes da limpeza das `thread_local`.
pub(crate) fn reset_shared_d2d() {
    D2D.with_borrow_mut(|slot| *slot = None);
}

struct Bar {
    hwnd: HWND,
    /// Janela atrás que só fornece o desfoque (vidro).
    glass: HWND,
    glass_fx: Option<glass::Glass>,
    scale: f32,
    /// Monitor desta barra e o retângulo inteiro dele.
    hmon: HMONITOR,
    monitor: RECT,
    /// Posição atual na tela (dada pelo sistema como AppBar).
    rect: RECT,
    pixmap: Pixmap,
    memdc: HDC,
    dib: HBITMAP,
    bits: *mut u8,
    dwrite: IDWriteFactory,
    text_fmt: IDWriteTextFormat,
    bold_fmt: IDWriteTextFormat,
    icon_fmt: IDWriteTextFormat,
    /// Ícones da bandeja (os ocultos ficam na lista, mas fora da barra).
    tray: Vec<TrayEntry>,
    items: Vec<Item>,
    hot: Option<Kind>,
    /// Menu do app aberto agora (fica realçado enquanto o menu está na tela).
    menu_open: Option<Kind>,
    tracking: bool,
    /// App em tela cheia: a barra sai da frente.
    fullscreen: bool,
    clock: String,
    /// Cor do app maximizado logo abaixo (RGB); None = vidro normal.
    app_color: Option<[u8; 3]>,
    /// Brilho do wallpaper sob a barra, por fatia de LUMA_BUCKET px (vazio = não lido).
    wall: Vec<f32>,
    /// Primeira leitura de um app ainda sem cor no banco: (app, cor), esperando confirmação.
    tint_pending: Option<(String, [u8; 3])>,
    /// Desde quando a área sob a barra está livre (None = coberta ou ainda não vista) e a
    /// última leitura do wallpaper.
    wall_since: Option<Instant>,
    wall_read: Option<Instant>,
    /// Releitura da cor já agendada (TIMER_TINT_EVENT).
    tint_queued: bool,
    cpu: Option<u8>,
    ram: Option<u8>,
}

impl Bar {
    /// `glass_fx`: o vidro de uma barra anterior da mesma janela (só um por janela).
    unsafe fn new(
        hwnd: HWND,
        glass_hwnd: HWND,
        hmon: HMONITOR,
        monitor: RECT,
        glass_fx: Option<glass::Glass>,
    ) -> windows::core::Result<Self> {
        unsafe {
            let scale = monitor_scale(hmon);
            let w = monitor.right - monitor.left;
            let h = (HEIGHT * scale).round() as i32;

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let memdc = CreateCompatibleDC(None);
            SelectObject(memdc, HGDIOBJ(dib.0));

            let (_, dwrite) = shared_d2d()?;
            let mut fonts: Option<IDWriteFontCollection> = None;
            dwrite.GetSystemFontCollection(&mut fonts, false)?;
            let has = |name: PCWSTR| {
                let (mut i, mut exists) = (0u32, BOOL(0));
                fonts.as_ref().is_some_and(|f| f.FindFamilyName(name, &mut i, &mut exists).is_ok() && exists.as_bool())
            };
            let family = if has(w!("Segoe UI Variable Text")) { w!("Segoe UI Variable Text") } else { w!("Segoe UI") };
            // Windows 10 não tem a Segoe Fluent Icons; a MDL2 Assets usa os mesmos códigos.
            let icons = if has(w!("Segoe Fluent Icons")) { w!("Segoe Fluent Icons") } else { w!("Segoe MDL2 Assets") };
            let locale = HSTRING::from(crate::i18n::text_locale());
            let locale_ptr = PCWSTR::from_raw(locale.as_ptr());
            let format_w = |family: PCWSTR, size: f32, weight: DWRITE_FONT_WEIGHT| -> windows::core::Result<IDWriteTextFormat> {
                let f = dwrite.CreateTextFormat(
                    family,
                    None::<&IDWriteFontCollection>,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size * scale,
                    locale_ptr,
                )?;
                f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                Ok(f)
            };
            let format = |family: PCWSTR, size: f32| format_w(family, size, DWRITE_FONT_WEIGHT_NORMAL);
            let text_fmt = format(family, 12.0)?;
            // Nome do app nos menus, em negrito como no macOS.
            let bold_fmt = format_w(family, 12.0, DWRITE_FONT_WEIGHT_BOLD)?;
            let icon_fmt = format(icons, 14.0)?;
            icon_fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;

            let glass_fx = glass_fx.or_else(|| glass::Glass::new(glass_hwnd, 0.0).ok());
            if let Some(fx) = &glass_fx {
                fx.resize(w as f32, h as f32);
                // Sem desfoque: a barra é transparente na área de trabalho e sólida
                // (cor do app) sobre um app maximizado.
                fx.set_opacity(0.0);
            }

            Ok(Self {
                hwnd,
                glass: glass_hwnd,
                glass_fx,
                scale,
                hmon,
                monitor,
                rect: RECT { left: monitor.left, top: monitor.top, right: monitor.right, bottom: monitor.top + h },
                pixmap: Pixmap::new(w as u32, h as u32).expect("pixmap"),
                memdc,
                dib,
                bits: bits as *mut u8,
                dwrite,
                text_fmt,
                bold_fmt,
                icon_fmt,
                tray: Vec::new(),
                items: Vec::new(),
                hot: None,
                menu_open: None,
                tracking: false,
                fullscreen: false,
                app_color: None,
                wall: Vec::new(),
                wall_since: None,
                wall_read: None,
                tint_pending: None,
                tint_queued: false,
                clock: String::new(),
                cpu: None,
                ram: None,
            })
        }
    }

    fn appbar_data(&self) -> APPBARDATA {
        APPBARDATA {
            cbSize: size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            uCallbackMessage: WM_APPBAR,
            uEdge: ABE_TOP,
            ..Default::default()
        }
    }

    /// Pede a borda de cima ao sistema e põe as duas janelas lá.
    /// Acha o app maximizado embaixo e pega a cor dele: do banco (colordb) se já houver;
    /// senão lê da tela e grava quando duas leituras seguidas concordam.
    fn update_tint(&mut self) {
        let mut next = 0;
        let hidden = panel::any_open() || self.fullscreen;
        let below = if hidden { crate::tint::Below::Window } else { crate::tint::below(self.rect) };
        let color = if hidden {
            // Painel aberto cobre a faixa lida: mantém a cor e tenta de novo depois.
            next = TINT_REFRESH_MS;
            self.app_color
        } else if let crate::tint::Below::Maximized(win) = below {
            self.wall_since = None;
            let key = crate::tint::app_key(win);
            if let Some(c) = key.as_deref().and_then(crate::colordb::get) {
                self.tint_pending = None;
                Some(c)
            } else {
                let c = crate::tint::read(self.rect);
                match (key, c) {
                    (Some(k), Some(c)) => {
                        if self.tint_pending.as_ref().is_some_and(|(pk, pc)| *pk == k && *pc == c) {
                            crate::colordb::set(&k, c);
                            self.tint_pending = None;
                        } else {
                            self.tint_pending = Some((k, c));
                            next = TINT_CONFIRM_MS;
                        }
                    }
                    // Sem chave (UWP): sem banco, relê de tempos em tempos.
                    (None, Some(_)) => next = TINT_REFRESH_MS,
                    _ => self.tint_pending = None,
                }
                c
            }
        } else {
            self.tint_pending = None;
            // Área de trabalho livre embaixo: relê o brilho do wallpaper (com janela solta
            // encostada, mantém a última leitura). Ler a tela custa ~6 ms: a cada evento só
            // logo depois de a área ficar livre (pega o fim das animações); depois, no máximo
            // a cada WALL_REFRESH (arrastar uma janela gera eventos sem parar).
            if matches!(below, crate::tint::Below::Desktop) {
                let now = Instant::now();
                let settling = now - *self.wall_since.get_or_insert(now) < WALL_SETTLE;
                if settling || self.wall_read.is_none_or(|t| now - t >= WALL_REFRESH) {
                    self.wall_read = Some(now);
                    if settling {
                        next = TINT_CONFIRM_MS;
                    }
                    if let Some(l) = crate::tint::wallpaper_luma(self.rect, LUMA_BUCKET)
                        && l != self.wall
                    {
                        self.wall = l;
                        if self.app_color.is_none() {
                            self.redraw();
                        }
                    }
                }
            } else {
                self.wall_since = None;
            }
            None
        };
        unsafe {
            if next > 0 {
                SetTimer(Some(self.hwnd), TIMER_TINT, next, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), TIMER_TINT);
            }
        }
        if color != self.app_color {
            self.app_color = color;
            self.redraw();
        }
    }

    fn place(&mut self) {
        let (w, h) = (self.pixmap.width() as i32, self.pixmap.height() as i32);
        let mut abd = self.appbar_data();
        let m = self.monitor;
        abd.rc = RECT { left: m.left, top: m.top, right: m.left + w, bottom: m.top + h };
        unsafe {
            SHAppBarMessage(ABM_QUERYPOS, &mut abd);
            abd.rc.bottom = abd.rc.top + h;
            SHAppBarMessage(ABM_SETPOS, &mut abd);
        }
        self.rect = RECT { left: abd.rc.left, top: abd.rc.top, right: abd.rc.left + w, bottom: abd.rc.top + h };
        if self.fullscreen {
            return;
        }
        unsafe {
            let _ = SetWindowPos(
                self.glass,
                None,
                self.rect.left,
                self.rect.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            );
        }
        self.redraw();
    }

    fn set_fullscreen(&mut self, on: bool) {
        if on == self.fullscreen {
            return;
        }
        self.fullscreen = on;
        unsafe {
            if on {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = ShowWindow(self.glass, SW_HIDE);
            } else {
                self.place();
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }

    fn set_clock(&mut self, text: &str) {
        if text != self.clock {
            self.clock = text.to_string();
            self.relayout();
            self.redraw();
        }
    }

    fn set_stats(&mut self, cpu: Option<u8>, ram: Option<u8>) {
        if (cpu, ram) != (self.cpu, self.ram) {
            self.cpu = cpu;
            self.ram = ram;
            self.relayout();
            self.redraw();
        }
    }

    fn text_layout(&self, text: &[u16], fmt: &IDWriteTextFormat, w: f32) -> Option<IDWriteTextLayout> {
        let h = self.pixmap.height() as f32 - 1.0;
        unsafe { self.dwrite.CreateTextLayout(text, fmt, w, h).ok() }
    }

    /// Item de glifos (sobrepostos) com a borda esquerda em `x`; devolve a nova borda direita.
    fn glyph_item(&self, items: &mut Vec<Item>, x: f32, kind: Kind, glyphs: &[(u16, f32)]) -> f32 {
        let (pad, w) = (PAD * self.scale, GLYPH_W * self.scale);
        let text = glyphs
            .iter()
            .filter_map(|&(g, alpha)| self.text_layout(&[g], &self.icon_fmt, w).map(|t| (t, x + pad, alpha)))
            .collect();
        let r = x + w + 2.0 * pad;
        items.push(Item { kind, l: x, r, text });
        r
    }

    /// Largura do texto de um layout.
    fn text_width(t: &IDWriteTextLayout) -> f32 {
        let mut m = DWRITE_TEXT_METRICS::default();
        let _ = unsafe { t.GetMetrics(&mut m) };
        m.width.ceil()
    }

    /// Itens de um módulo a partir de x = 0 (a posição vem depois, em `relayout`).
    /// Módulo novo: um braço aqui.
    fn module_items(&self, m: Module) -> Vec<Item> {
        let s = self.scale;
        let pad = PAD * s;
        let mut items = Vec::new();
        match m {
            // Glifo apagado + valor; o valor tem largura mínima ("00%") para o texto não pular
            // quando o número muda.
            Module::Stats => {
                let mut lx = pad;
                let mut text = Vec::new();
                let value_w = self
                    .text_layout(&"00%".encode_utf16().collect::<Vec<_>>(), &self.text_fmt, 200.0)
                    .map(|t| Self::text_width(&t))
                    .unwrap_or(30.0 * s);
                let gw = GLYPH_W * s;
                for (glyph, v) in [(GLYPH_CPU, self.cpu), (GLYPH_RAM, self.ram)] {
                    let value = v.map(|v| format!("{v}%")).unwrap_or_else(|| "–".into());
                    if let Some(t) = self.text_layout(&[glyph], &self.icon_fmt, gw) {
                        text.push((t, lx, 0.75));
                        lx += gw + 2.0 * s;
                    }
                    if let Some(t) = self.text_layout(&value.encode_utf16().collect::<Vec<_>>(), &self.text_fmt, 200.0) {
                        let w = Self::text_width(&t).max(value_w);
                        text.push((t, lx, 1.0));
                        lx += w + 8.0 * s;
                    }
                }
                items.push(Item { kind: Kind::Stats, l: 0.0, r: lx - 8.0 * s + pad, text });
            }
            Module::Clock => {
                let clock: Vec<u16> = self.clock.encode_utf16().collect();
                if let Some(t) = self.text_layout(&clock, &self.text_fmt, 1000.0) {
                    let cw = Self::text_width(&t) + 2.0 * pad;
                    items.push(Item { kind: Kind::Clock, l: 0.0, r: cw, text: vec![(t, pad, 1.0)] });
                }
            }
            // Seta dos ocultos (sempre: a engrenagem dela escolhe quem fica na barra) e depois
            // os ícones visíveis, índice 0 mais à esquerda.
            Module::Tray if !self.tray.is_empty() => {
                let mut x = self.glyph_item(&mut items, 0.0, Kind::Overflow, &[(panel::glyph::CHEVRON_DOWN, 0.8)]);
                for (i, e) in self.tray.iter().enumerate().filter(|(_, e)| e.visible) {
                    let r = x + e.icon.width() as f32 + 2.0 * TRAY_PAD * s;
                    items.push(Item { kind: Kind::Tray(i), l: x, r, text: Vec::new() });
                    x = r;
                }
            }
            Module::Tray => {}
            Module::Control => {
                self.glyph_item(&mut items, 0.0, Kind::Control, &[(crate::control::GLYPH, 1.0)]);
            }
            Module::Desktop => {
                self.glyph_item(&mut items, 0.0, Kind::Desktop, &[(GLYPH_DESKTOP, 1.0)]);
            }
            Module::Clipboard => {
                self.glyph_item(&mut items, 0.0, Kind::Clipboard, &[(crate::clipboard::GLYPH, 1.0)]);
            }
            // Sigla do layout; sem item com um layout só (como a barra de tarefas do Windows).
            Module::Keyboard => {
                let label: Vec<u16> = KEYBOARD.with_borrow(|k| k.encode_utf16().collect());
                if !label.is_empty()
                    && let Some(t) = self.text_layout(&label, &self.text_fmt, 200.0)
                {
                    let w = Self::text_width(&t) + 2.0 * pad;
                    items.push(Item { kind: Kind::Keyboard, l: 0.0, r: w, text: vec![(t, pad, 1.0)] });
                }
            }
            // Glifo da bateria + "80%"; sem bateria (desktop), o botão de energia.
            Module::Power => match BATTERY.get() {
                Some(b) => {
                    let gw = GLYPH_W * s;
                    let mut text = Vec::new();
                    if let Some(t) = self.text_layout(&[status::battery_glyph(&b)], &self.icon_fmt, gw) {
                        text.push((t, pad, 1.0));
                    }
                    let mut r = pad + gw + pad;
                    let value: Vec<u16> = format!("{}%", b.percent).encode_utf16().collect();
                    if let Some(t) = self.text_layout(&value, &self.text_fmt, 200.0) {
                        let x = pad + gw + 3.0 * s;
                        r = x + Self::text_width(&t) + pad;
                        text.push((t, x, 1.0));
                    }
                    items.push(Item { kind: Kind::Power, l: 0.0, r, text });
                }
                None => {
                    self.glyph_item(&mut items, 0.0, Kind::Power, &[(GLYPH_POWER, 1.0)]);
                }
            },
            // Nome do app em negrito e os títulos dos menus, cada um clicável.
            Module::AppMenu => {
                if let Some((name, titles)) = crate::appmenu::bar_titles(self.hmon) {
                    let mut x = 0.0;
                    let entries = std::iter::once((Kind::AppName, name, &self.bold_fmt))
                        .chain(titles.into_iter().enumerate().map(|(i, t)| (Kind::AppMenu(i), t, &self.text_fmt)));
                    for (kind, text, fmt) in entries {
                        let wide: Vec<u16> = text.encode_utf16().collect();
                        if let Some(t) = self.text_layout(&wide, fmt, 1000.0) {
                            let r = x + Self::text_width(&t) + 2.0 * pad;
                            items.push(Item { kind, l: x, r, text: vec![(t, x + pad, 1.0)] });
                            x = r;
                        }
                    }
                }
            }
            // Logo do provedor (desenhado em `redraw`) + % da sessão de 5 h.
            Module::Claude | Module::Codex => {
                let p = if m == Module::Claude { Provider::Claude } else { Provider::Codex };
                let gw = GLYPH_W * s;
                let mut lx = pad + gw + 2.0 * s;
                let mut text = Vec::new();
                let value = crate::usage::session_percent(p).map(|p| format!("{p}%")).unwrap_or_else(|| "–".into());
                if let Some(t) = self.text_layout(&value.encode_utf16().collect::<Vec<_>>(), &self.text_fmt, 200.0) {
                    lx += Self::text_width(&t);
                    text.push((t, gw + 2.0 * s + pad, 1.0));
                }
                items.push(Item { kind: Kind::Usage(p), l: 0.0, r: lx + pad, text });
            }
            // Pílula na largura animada (a forma vem em `redraw`); com o volume na tela, o glifo
            // e o número vão como texto. Largura 0: sem item.
            Module::Island => {
                let w = crate::island::width() * s;
                if w >= 1.0 {
                    let mut text = Vec::new();
                    let c = crate::island::content();
                    let settled = crate::island::settled(&c);
                    let gw = GLYPH_W * s;
                    match c {
                        crate::island::Content::Volume { level, muted } if settled => {
                            if let Some(t) = self.text_layout(&[volume_glyph((level, muted))], &self.icon_fmt, gw) {
                                text.push((t, pad + 10.0 * s, 1.0));
                            }
                            let pct: Vec<u16> = format!("{}%", (level * 100.0).round() as i32).encode_utf16().collect();
                            if let Some(t) = self.text_layout(&pct, &self.text_fmt, 200.0) {
                                let x = pad + w - 10.0 * s - Self::text_width(&t);
                                text.push((t, x, 1.0));
                            }
                        }
                        _ => {}
                    }
                    items.push(Item { kind: Kind::Island, l: 0.0, r: w + 2.0 * pad, text });
                }
            }
        }
        items
    }

    /// Monta a barra pelos módulos das Configurações: a zona esquerda empilha a partir da
    /// margem, a direita encosta na margem direita e o centro fica centralizado como grupo.
    ///
    /// Falta de espaço: como o centro desliza entre as laterais, tudo cabe enquanto
    /// margens + módulos + um `gap` entre módulos vizinhos (inclusive de zonas vizinhas)
    /// <= largura; o espaço da bandeja é o que sobra disso, esteja ela em qualquer zona.
    /// Se faltar, os ícones da bandeja vão para a seta um a um, do maior índice (ponta
    /// direita, longe da seta) para o menor; zerada a bandeja, sai o CPU/RAM se estiver na
    /// mesma zona dela; só então o centro perde módulos, como antes. As preferências
    /// (`shown`, módulos ligados) não mudam: com espaço de volta, tudo reaparece.
    fn relayout(&mut self) {
        let s = self.scale;
        let (margin, gap) = (6.0 * s, 4.0 * s);
        let width = self.pixmap.width() as f32;
        for e in &mut self.tray {
            e.visible = e.shown;
        }
        let slots: Vec<_> = config::modules().into_iter().filter(|s| s.on).collect();
        let tray_zone = slots.iter().find(|s| s.module == Module::Tray).map(|s| s.zone);
        let mut mods: Vec<(config::Zone, Module, Vec<Item>)> = slots
            .iter()
            .map(|s| (s.zone, s.module, self.module_items(s.module)))
            .filter(|m| !m.2.is_empty())
            .collect();
        let mod_w = |it: &[Item]| it.last().map_or(0.0, |i| i.r);
        let mut excess = 2.0 * margin + mods.iter().map(|m| mod_w(&m.2)).sum::<f32>()
            + gap * mods.len().saturating_sub(1) as f32
            - width;
        let mut collapsed = false;
        while excess > 0.0 {
            if let Some(e) = self.tray.iter_mut().rev().find(|e| e.visible).filter(|_| tray_zone.is_some()) {
                e.visible = false;
                excess -= e.icon.width() as f32 + 2.0 * TRAY_PAD * s;
                collapsed = true;
            } else if let Some(i) = mods.iter().position(|m| m.1 == Module::Stats && Some(m.0) == tray_zone) {
                excess -= mod_w(&mods.remove(i).2) + gap;
            } else {
                break;
            }
        }
        if collapsed && let Some(m) = mods.iter_mut().find(|m| m.1 == Module::Tray) {
            m.2 = self.module_items(Module::Tray);
        }
        // Itens de cada módulo, por zona, e a largura do grupo.
        let mut zones: [Vec<Vec<Item>>; 3] = Default::default();
        for (zone, _, items) in mods {
            zones[zone as usize].push(items);
        }
        let group_w = |mods: &[Vec<Item>]| -> f32 {
            let w: f32 = mods.iter().map(|it| it.last().map_or(0.0, |i| i.r)).sum();
            w + gap * mods.len().saturating_sub(1) as f32
        };
        let [left, mut center, right] = zones;
        let left_end = margin + group_w(&left);
        let right_start = width - margin - group_w(&right);
        // Centro: centralizado; se bate nas laterais, desliza para o lado livre e, se ainda
        // não couber, perde módulos do fim até caber.
        let mut cl = 0.0;
        while !center.is_empty() {
            let cw = group_w(&center);
            let (lo, hi) = (if left.is_empty() { margin } else { left_end + gap }, if right.is_empty() { width - margin } else { right_start - gap });
            cl = ((width - cw) / 2.0).round().max(lo).min(hi - cw);
            if cl >= lo {
                break;
            }
            center.pop();
        }
        let mut items = Vec::new();
        for (mods, start) in [(left, margin), (center, cl), (right, right_start)] {
            let mut x = start.round();
            for mut m in mods {
                let w = m.last().map_or(0.0, |i| i.r);
                for it in &mut m {
                    it.l += x;
                    it.r += x;
                    it.text.iter_mut().for_each(|t| t.1 += x);
                }
                items.extend(m);
                x += w + gap;
            }
        }
        self.items = items;
    }

    /// Se o wallpaper sob [l, r) é claro (texto escuro); None se ainda não foi lido.
    fn wall_light(&self, l: f32, r: f32) -> Option<bool> {
        let a = (l.max(0.0) as usize / LUMA_BUCKET).min(self.wall.len().checked_sub(1)?);
        let b = ((r.max(0.0) as usize).div_ceil(LUMA_BUCKET)).clamp(a + 1, self.wall.len());
        let avg = self.wall[a..b].iter().sum::<f32>() / (b - a) as f32;
        Some(avg > 150.0)
    }

    fn hit(&self, x: f32) -> Option<Kind> {
        self.items.iter().find(|i| x >= i.l && x < i.r).map(|i| i.kind)
    }

    fn redraw(&mut self) {
        if self.fullscreen {
            return;
        }
        // Com app maximizado embaixo: fundo sólido na cor dele, sem linha, tinta pelo contraste.
        // 10% mais escura que o app, para separar barra e app.
        let app = self.app_color.map(|c| c.map(|v| (v as f32 * 0.9).round() as u8));
        let light = match app {
            Some([r, g, b]) => 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32 > 150.0,
            None => crate::light_theme(),
        };
        let ink = if light { [0.0, 0.0, 0.0, 0.88] } else { [1.0, 1.0, 1.0, 0.95] };
        // Sobre o app: fundo sólido na cor dele. Área de trabalho: transparente
        // (alfa 1 para continuar recebendo cliques).
        // Liquid Glass: sobre a área de trabalho, véu translúcido no lugar do vidro "cru"; sobre um
        // app, a barra continua na cor dele. Nos dois casos ganha o brilho de `liquid_sheen`.
        let liquid = config::liquid_glass();
        let tint = match app {
            Some([r, g, b]) => [r, g, b, 255],
            None if liquid && light => [255, 255, 255, 46],
            None if liquid => [22, 22, 26, 78],
            None => [0, 0, 0, 1],
        };
        let line = tint;
        // Tinta de cada item: pela cor do app ou pelo brilho do wallpaper sob o item.
        let item_light: Vec<bool> = self
            .items
            .iter()
            .map(|it| match app {
                // A pílula é sempre preta: texto branco.
                _ if it.kind == Kind::Island => false,
                Some(_) => light,
                None => self.wall_light(it.l, it.r).unwrap_or(light),
            })
            .collect();
        let s = self.scale;
        let (w, h) = (self.pixmap.width() as f32, self.pixmap.height() as f32);
        let id = Transform::identity();

        // Vidro: o desfoque vem da janela de fundo; aqui a tinta, a linha de baixo e o realce.
        let pm = &mut self.pixmap;
        pm.fill(Color::TRANSPARENT);
        if let Some(r) = Rect::from_xywh(0.0, 0.0, w, h - 1.0) {
            pm.fill_rect(r, &solid(tint), id, None);
        }
        if let Some(r) = Rect::from_xywh(0.0, h - 1.0, w, 1.0) {
            pm.fill_rect(r, &solid(line), id, None);
        }
        if liquid {
            liquid_sheen(pm, w, h, light);
        }
        // Item cujo painel está aberto nesta barra fica realçado como no hover.
        let bar = self.rect;
        let active =
            self.items.iter().map(|it| it.kind).find(|&k| panel_for(k).is_some_and(|(key, _)| panel::is_open_in(key, bar)));
        let highlighted = self.menu_open.or(self.hot).or(active);
        if let Some((i, it)) = self.items.iter().enumerate().find(|(_, i)| Some(i.kind) == highlighted) {
            let hover = if item_light[i] { [0, 0, 0, 24] } else { [255, 255, 255, 36] };
            let m = 2.0 * s;
            if let Some(p) = rounded_rect(it.l, m, it.r - it.l, h - 1.0 - 2.0 * m, 5.0 * s) {
                pm.fill_path(&p, &solid(hover), FillRule::Winding, id, None);
            }
        }
        if let Some(it) = self.items.iter().find(|i| i.kind == Kind::Island) {
            draw_island(pm, it.l + PAD * s, it.r - PAD * s, h - 1.0, s);
        }
        for it in &self.items {
            if let Kind::Tray(i) = it.kind
                && let Some(icon) = self.tray.get(i).map(|e| &e.icon)
            {
                let x = ((it.l + it.r - icon.width() as f32) / 2.0).round() as i32;
                let y = ((h - 1.0 - icon.height() as f32) / 2.0).round() as i32;
                pm.draw_pixmap(x, y, icon.as_ref(), &PixmapPaint::default(), id, None);
            }
        }
        // Logos de uso na mesma tinta dos glifos do item (preto ou branco conforme o fundo).
        for (i, it) in self.items.iter().enumerate() {
            let Kind::Usage(p) = it.kind else { continue };
            let l = if app.is_some() { light } else { item_light[i] };
            // Mesma opacidade dos glifos do CPU/RAM (0,75 da tinta).
            let color = if l { [0, 0, 0, 168] } else { [255, 255, 255, 182] };
            if let Some(logo) = crate::usage::logo(p, (14.0 * s).round() as u32, color) {
                let x = (it.l + PAD * s + (GLYPH_W * s - logo.width() as f32) / 2.0).round() as i32;
                let y = ((h - 1.0 - logo.height() as f32) / 2.0).round() as i32;
                pm.draw_pixmap(x, y, logo.as_ref(), &PixmapPaint::default(), id, None);
            }
        }

        // RGBA (tiny-skia) -> BGRA (GDI), ambos com alfa pré-multiplicado.
        let src = self.pixmap.data();
        let dst = unsafe { std::slice::from_raw_parts_mut(self.bits, src.len()) };
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
        }

        // Texto e glifos por cima, direto na DIB.
        let (wi, hi) = (w as i32, h as i32);
        unsafe {
            let color = D2D1_COLOR_F { r: ink[0], g: ink[1], b: ink[2], a: ink[3] };
            let draw_text = |target: &ID2D1DCRenderTarget| -> bool {
                if target.BindDC(self.memdc, &RECT { left: 0, top: 0, right: wi, bottom: hi }).is_err() {
                    return false;
                }
                let Ok(brush) = target.CreateSolidColorBrush(&color, None) else { return false };
                target.BeginDraw();
                for (it, &il) in self.items.iter().zip(&item_light) {
                    let c = if it.kind == Kind::Island {
                        D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }
                    } else if app.is_some() || il == light {
                        color
                    } else if il {
                        D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.88 }
                    } else {
                        D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.95 }
                    };
                    brush.SetColor(&c);
                    for (t, x, alpha) in &it.text {
                        brush.SetOpacity(*alpha);
                        target.DrawTextLayout(Vector2 { X: *x, Y: 0.0 }, t, &brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
                    }
                }
                target.EndDraw(None, None).is_ok()
            };
            // Se o alvo falhar, recria e tenta mais uma vez.
            for _ in 0..2 {
                match shared_d2d() {
                    Ok((target, _)) if draw_text(&target) => break,
                    _ => reset_shared_d2d(),
                }
            }

            let size = SIZE { cx: wi, cy: hi };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let pos = POINT { x: self.rect.left, y: self.rect.top };
            let _ = UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&pos),
                Some(&size),
                Some(self.memdc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }

    /// Retângulo do item na tela (altura inteira da barra).
    fn item_rect(&self, kind: Kind) -> Option<RECT> {
        let it = self.items.iter().find(|i| i.kind == kind)?;
        Some(RECT {
            left: self.rect.left + it.l.round() as i32,
            top: self.rect.top,
            right: self.rect.left + it.r.round() as i32,
            bottom: self.rect.bottom,
        })
    }

    /// Ponto (tela) abaixo do centro do item, onde menus devem abrir.
    fn anchor(&self, kind: Kind) -> POINT {
        let it = self.items.iter().find(|i| i.kind == kind);
        let cx = it.map_or(0.0, |i| (i.l + i.r) / 2.0);
        POINT { x: self.rect.left + cx.round() as i32, y: self.rect.bottom }
    }
}

impl Drop for Bar {
    /// Barras são refeitas quando os monitores mudam: solta a DIB e o DC.
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.memdc);
            let _ = DeleteObject(HGDIOBJ(self.dib.0));
        }
    }
}

/// Glifo de volume da fonte Segoe Fluent Icons.
pub(crate) fn volume_glyph((level, muted): (f32, bool)) -> u16 {
    match level {
        _ if muted => 0xE74F,
        l if l <= 0.0 => 0xE992,
        l if l < 0.34 => 0xE993,
        l if l < 0.67 => 0xE994,
        _ => 0xE995,
    }
}

/// Brilho "Liquid Glass" da barra (a faixa reta não tem cantos, então não usa o
/// `render::glass_sheen` do dock): luz entrando por cima e um filete na borda de baixo que
/// brilha em dois pontos e some nas pontas, como a luz correndo pela aresta do vidro.
fn liquid_sheen(pm: &mut Pixmap, w: f32, h: f32, light: bool) {
    use tiny_skia::{GradientStop, LinearGradient, Point, SpreadMode};
    let id = Transform::identity();
    let white = |a: u8| Color::from_rgba8(255, 255, 255, a);
    let (top, edge, inner) = if light { (60, 230, 90) } else { (26, 150, 40) };
    let paint = |p0: Point, p1: Point, stops: Vec<GradientStop>| {
        LinearGradient::new(p0, p1, stops, SpreadMode::Pad, id).map(|shader| Paint { shader, anti_alias: true, ..Default::default() })
    };
    if let (Some(r), Some(p)) = (
        Rect::from_xywh(0.0, 0.0, w, h - 1.0),
        paint(Point::from_xy(0.0, 0.0), Point::from_xy(0.0, h * 0.7), vec![GradientStop::new(0.0, white(top)), GradientStop::new(1.0, white(0))]),
    ) {
        pm.fill_rect(r, &p, id, None);
    }
    let along = |peak: u8| {
        vec![
            GradientStop::new(0.0, white(0)),
            GradientStop::new(0.22, white(peak)),
            GradientStop::new(0.5, white(peak / 3)),
            GradientStop::new(0.78, white(peak)),
            GradientStop::new(1.0, white(0)),
        ]
    };
    for (y, peak) in [(h - 1.0, edge), (h - 2.0, inner)] {
        if let (Some(r), Some(p)) = (Rect::from_xywh(0.0, y, w, 1.0), paint(Point::from_xy(0.0, y), Point::from_xy(w, y), along(peak))) {
            pm.fill_rect(r, &p, id, None);
        }
    }
}

/// Pílula da Dynamic Island entre `l` e `r`, centrada na altura `h` da barra: preta, com a capa
/// e as ondas (mídia) ou o trilho do volume. O glifo e o número do volume são texto (D2D).
fn draw_island(pm: &mut Pixmap, l: f32, r: f32, h: f32, s: f32) {
    use crate::island::{self, Content};
    use tiny_skia::{FilterQuality, Pattern, SpreadMode};
    let id = Transform::identity();
    let (top, bottom) = (2.0 * s, h - 2.0 * s);
    let ph = bottom - top;
    if r - l < 1.0 {
        return;
    }
    if let Some(p) = rounded_rect(l, top, r - l, ph, ph / 2.0) {
        pm.fill_path(&p, &solid([0, 0, 0, 240]), FillRule::Winding, id, None);
    }
    let c = island::content();
    if !island::settled(&c) {
        return;
    }
    match c {
        Content::Media { cover, playing } => {
            let cs = ph - 6.0 * s;
            let (cx, cy) = (l + (ph - cs) / 2.0 + 2.0 * s, top + (ph - cs) / 2.0);
            // Cor das ondas: a média da capa, clareada (como no iPhone); sem capa, branco.
            let mut tint = [255u8, 255, 255, 235];
            let size = tiny_skia::IntSize::from_wh(crate::media::COVER, crate::media::COVER);
            if let Some(px) = cover.zip(size).and_then(|(px, size)| tiny_skia::Pixmap::from_vec(px, size)) {
                let k = cs / crate::media::COVER as f32;
                let tf = Transform::from_row(k, 0.0, 0.0, k, cx, cy);
                if let Some(path) = rounded_rect(cx, cy, cs, cs, 4.0 * s) {
                    let shader = Pattern::new(px.as_ref(), SpreadMode::Pad, FilterQuality::Bicubic, 1.0, tf);
                    let paint = Paint { shader, anti_alias: true, ..Default::default() };
                    pm.fill_path(&path, &paint, FillRule::Winding, id, None);
                }
                let n = (px.data().len() / 4).max(1) as u32;
                let sum = px
                    .data()
                    .chunks_exact(4)
                    .fold([0u32; 3], |a, p| [a[0] + p[0] as u32, a[1] + p[1] as u32, a[2] + p[2] as u32]);
                let avg = sum.map(|v| (v / n) as f32);
                let max = avg.iter().copied().fold(1.0, f32::max);
                // Leva o canal mais forte a ~230: mantém o tom e garante brilho sobre o preto.
                if max > 24.0 {
                    let k = 230.0 / max;
                    tint = [(avg[0] * k) as u8, (avg[1] * k) as u8, (avg[2] * k) as u8, 235];
                }
            }
            let (bw, gap) = (2.4 * s, 2.2 * s);
            let max_h = ph - 9.0 * s;
            let mut x = r - ph / 2.0 - 4.0 * bw - 3.0 * gap + 2.0 * s;
            for v in island::bars(island::phase(), playing) {
                let bh = (max_h * v).max(2.0 * s);
                if let Some(p) = rounded_rect(x, top + (ph - bh) / 2.0, bw, bh, bw / 2.0) {
                    pm.fill_path(&p, &solid(tint), FillRule::Winding, id, None);
                }
                x += bw + gap;
            }
        }
        Content::Volume { level, muted } => {
            let (tl, tr) = (l + 34.0 * s, r - 46.0 * s);
            let th = 4.0 * s;
            let ty = top + (ph - th) / 2.0;
            if let Some(p) = rounded_rect(tl, ty, tr - tl, th, th / 2.0) {
                pm.fill_path(&p, &solid([255, 255, 255, 60]), FillRule::Winding, id, None);
            }
            let fill = if muted { 0.0 } else { level.clamp(0.0, 1.0) };
            if fill > 0.0
                && let Some(p) = rounded_rect(tl, ty, ((tr - tl) * fill).max(th), th, th / 2.0)
            {
                pm.fill_path(&p, &solid([255, 255, 255, 235]), FillRule::Winding, id, None);
            }
        }
        Content::None => {}
    }
}

fn solid([r, g, b, a]: [u8; 4]) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(r, g, b, a);
    p.anti_alias = true;
    p
}

pub(crate) fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0);
    // Constante de Bézier para quartos de círculo.
    let k = r * 0.5523;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Painel de cada item de status: chave (para o segundo clique fechar) e o conteúdo.
/// É aqui que se pluga um painel novo.
fn panel_for(kind: Kind) -> Option<(&'static str, fn() -> Box<dyn PanelContent>)> {
    Some(match kind {
        Kind::Clock => ("clock", || Box::new(crate::calendar::Calendar::new())),
        Kind::Control => ("control", || Box::new(crate::control::ControlCenter::new())),
        Kind::Overflow => ("tray", || Box::new(crate::overflow::Overflow::new())),
        Kind::Stats => ("stats", || Box::new(crate::perf::PerfPanel::new())),
        Kind::Usage(Provider::Claude) => ("claude", || Box::new(crate::usage::UsagePanel::new(Provider::Claude))),
        Kind::Usage(Provider::Codex) => ("codex", || Box::new(crate::usage::UsagePanel::new(Provider::Codex))),
        Kind::Power => ("power", || Box::new(crate::power::PowerPanel { battery: true })),
        Kind::Island => ("island", || Box::new(crate::island::IslandPanel::default())),
        Kind::Clipboard => (crate::clipboard::KEY, || Box::new(crate::clipboard::ClipPanel::new())),
        Kind::Tray(_) | Kind::Desktop | Kind::Keyboard | Kind::AppName | Kind::AppMenu(_) => return None,
    })
}

/// Abre (ou fecha) a Central de Controle, como o clique no ícone dela na barra. Sem a barra
/// ou sem o ícone, o painel abre preso a `fallback` (retângulo de tela).
pub fn open_control_center(fallback: RECT) {
    let rect = with_bar(MAIN.get(), |b| b.item_rect(Kind::Control)).flatten().unwrap_or(fallback);
    if let Some((key, make)) = panel_for(Kind::Control) {
        panel::toggle(key, rect, make);
    }
}

/// Janela da barra principal (destino das mensagens de trabalho feito em outra thread).
pub fn hwnd() -> HWND {
    MAIN.get()
}

/// Onde a pílula da island está na barra principal, para o cartão de notificação sair dela:
/// (centro x e borda de baixo da barra na tela, largura atual da pílula, escala). Sem pílula
/// (nada tocando), o centro da barra.
pub fn island_spot() -> Option<(i32, i32, f32, f32)> {
    with_bar(MAIN.get(), |b| {
        let s = b.scale;
        // Mesma geometria de `draw_island`.
        let ph = (b.rect.bottom - b.rect.top) as f32 - 1.0 - 4.0 * s;
        let (cx, pw) = match b.items.iter().find(|i| i.kind == Kind::Island) {
            Some(it) => ((it.l + it.r) / 2.0, (it.r - it.l - 2.0 * PAD * s).max(ph)),
            None => ((b.rect.right - b.rect.left) as f32 / 2.0, ph),
        };
        (b.rect.left + cx.round() as i32, b.rect.bottom, pw, s)
    })
}

/// Um painel abriu ou fechou: refaz o realce do item dono dele nas barras.
pub fn panel_visibility_changed() {
    for_bars(|b| b.redraw());
}

/// Barra da janela `hwnd`.
fn with_bar<R>(hwnd: HWND, f: impl FnOnce(&mut Bar) -> R) -> Option<R> {
    // try_borrow_mut: chamadas do Windows podem reentrar no wndproc.
    BARS.with(|b| b.try_borrow_mut().ok().and_then(|mut g| g.iter_mut().find(|b| b.hwnd == hwnd).map(f)))
}

/// Todas as barras.
fn for_bars(mut f: impl FnMut(&mut Bar)) {
    BARS.with(|b| {
        if let Ok(mut g) = b.try_borrow_mut() {
            g.iter_mut().for_each(&mut f);
        }
    });
}

/// Relógio agora em todas as barras e timer até a próxima virada (minuto ou segundo).
fn update_clock() {
    let (text, ms) = status::clock();
    unsafe { SetTimer(Some(MAIN.get()), TIMER_CLOCK, ms, None) };
    for_bars(|b| b.set_clock(&text));
}

/// Repaint date labels and any open panel after a Windows UI-language change.
pub fn language_changed() {
    if !active() {
        panel::language_changed();
        return;
    }
    update_clock();
    panel::language_changed();
}

/// Módulos ou relógio mudaram nas Configurações: relógio (e o timer dele) e todas as barras.
pub fn settings_changed() {
    if !active() {
        return;
    }
    update_clock();
    update_stats();
    update_usage();
    update_keyboard();
    update_battery();
    if config::module_on(Module::Island) {
        crate::media::refresh(None);
    }
    island_kick();
    volkeys_sync();
    crate::clipboard::set_enabled(config::module_on(Module::Clipboard));
    for_bars(|b| {
        b.relayout();
        b.redraw();
    });
}

/// Algo da Dynamic Island mudou (mídia, volume, módulo ligado): o próximo quadro já recalcula
/// a forma e o timer segue enquanto houver animação.
fn island_kick() {
    if active() && config::module_on(Module::Island) {
        unsafe {
            SetTimer(Some(MAIN.get()), TIMER_ISLAND, 16, None);
        }
    }
}

/// Com a island ligada, as teclas de volume passam pelo dock (o volume aparece só nela).
fn volkeys_sync() {
    crate::volkeys::set((active() && config::module_on(Module::Island)).then(|| MAIN.get()));
}

/// Tecla de volume segurada pelo gancho: muda o volume em passos de 2%, como o Windows
/// (aumentar também tira o mudo). A mudança volta como WM_AUDIO e a island mostra.
fn volume_key(key: crate::volkeys::Key) {
    use crate::volkeys::Key;
    AUDIO.with(|a| {
        if let Ok(a) = a.try_borrow()
            && let Some(a) = a.as_ref()
            && let Some((level, muted)) = a.state()
        {
            let step = (level * 50.0).round();
            match key {
                Key::Up => {
                    if muted {
                        a.set_mute(false);
                    }
                    a.set_level((step + 1.0) / 50.0);
                }
                Key::Down => a.set_level((step - 1.0) / 50.0),
                Key::Mute => a.set_mute(!muted),
            }
        }
    });
}

/// Relê a bateria e, se o nível ou a tomada mudou, refaz as barras.
fn update_battery() {
    let now = if config::module_on(Module::Power) { status::battery() } else { None };
    if now == BATTERY.get() {
        return;
    }
    BATTERY.set(now);
    for_bars(|b| {
        b.relayout();
        b.redraw();
    });
}

fn update_stats() {
    if !config::module_on(Module::Stats) {
        return;
    }
    let Some((cpu, ram)) = USAGE.with(|u| u.borrow_mut().as_mut().map(|u| (u.cpu(), u.ram()))) else { return };
    for_bars(|b| b.set_stats(cpu, ram));
}

/// Relê o layout de teclado do app em foco e, se a sigla mudou, refaz as barras. Barato
/// quando nada mudou (só compara o layout e o nº de layouts).
fn update_keyboard() {
    let on = config::module_on(Module::Keyboard);
    let seen = if on {
        // Janela do dock em foco (o próprio menu de layouts): fica a sigla de antes.
        let Some(hkl) = crate::keyboard::current() else { return };
        (hkl.0 as isize, crate::keyboard::layouts().len())
    } else {
        (0, 0)
    };
    if seen == KEYBOARD_SEEN.get() {
        return;
    }
    KEYBOARD_SEEN.set(seen);
    let label = if on && seen.1 >= 2 {
        crate::keyboard::short_name(windows::Win32::UI::Input::KeyboardAndMouse::HKL(seen.0 as _))
    } else {
        String::new()
    };
    if KEYBOARD.with_borrow(|k| *k == label) {
        return;
    }
    KEYBOARD.with_borrow_mut(|k| *k = label);
    for_bars(|b| {
        b.relayout();
        b.redraw();
    });
}

/// Pede uma releitura do uso do Claude e do Codex; a resposta chega como `usage::WM_USAGE`.
fn update_usage() {
    for (m, p) in [(Module::Claude, Provider::Claude), (Module::Codex, Provider::Codex)] {
        if config::module_on(m) {
            crate::usage::refresh(p, false);
        }
    }
}

/// Registra quem trata os cliques nos ícones da bandeja.
pub fn on_tray_click(f: TrayClick) {
    TRAY_CLICK.with(|c| c.set(Some(f)));
}

/// Troca os ícones da bandeja e redesenha.
pub fn set_tray(icons: Vec<TrayEntry>) {
    for_bars(|b| {
        b.tray = icons.clone();
        if matches!(b.hot, Some(Kind::Tray(i)) if i >= b.tray.len()) {
            b.hot = None;
        }
        b.relayout();
        b.redraw();
    });
    // Fora do borrow da barra: o painel lê a lista de novo.
    if panel::is_open("tray") {
        panel::refresh();
    }
}

/// Ícones da bandeja, na ordem dos índices de clique; `visible` é o da barra que abriu a
/// seta (ou da principal).
pub fn tray_list() -> Vec<TrayEntry> {
    with_bar(TRAY_BAR.get(), |b| b.tray.clone()).or_else(|| with_bar(MAIN.get(), |b| b.tray.clone())).unwrap_or_default()
}

/// Põe o ícone `i` na barra (`true`) ou dentro da bandeja, e guarda a escolha.
pub fn set_tray_shown(i: usize, shown: bool) {
    let mut key = None;
    for_bars(|b| {
        let Some(e) = b.tray.get_mut(i) else { return };
        e.shown = shown;
        key = Some(e.key.clone());
        b.relayout();
        b.redraw();
    });
    if let Some(k) = key {
        crate::colordb::set_tray_shown(&k, shown);
    }
}

/// Retângulo da barra principal na tela (None sem barra ou durante reentrada).
pub fn main_rect() -> Option<RECT> {
    with_bar(MAIN.get(), |b| b.rect)
}

/// Retângulo na tela do ícone `i` da bandeja, para Shell_NotifyIconGetRect (apps abrem o menu
/// ali). Ícone dentro do painel Bandeja: um quadrado do tamanho da barra em volta do cursor,
/// que acabou de clicar nele no painel. None se a barra está ocupada (reentrada) ou o módulo da
/// bandeja está desligado.
pub fn tray_icon_rect(i: usize) -> Option<RECT> {
    with_bar(MAIN.get(), |b| {
        if let Some(r) = b.item_rect(Kind::Tray(i)) {
            return Some(r);
        }
        b.item_rect(Kind::Overflow)?;
        let mut pt = POINT::default();
        unsafe { GetCursorPos(&mut pt).ok()? };
        let half = (b.rect.bottom - b.rect.top) / 2;
        Some(RECT { left: pt.x - half, top: pt.y - half, right: pt.x + half, bottom: pt.y + half })
    })
    .flatten()
}

/// Clique no ícone `i` vindo de fora da barra (a bandeja); o menu abre no cursor.
pub fn tray_click_index(i: usize, button: TrayButton) {
    let mut anchor = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut anchor);
    }
    if let Some(f) = TRAY_CLICK.with(|c| c.get()) {
        f(i, button, anchor);
    }
}

/// Item da bandeja sob `x` e o ponto de menu dele.
fn tray_hit(hwnd: HWND, lp: LPARAM) -> Option<(usize, POINT)> {
    with_bar(hwnd, |b| match b.hit(mouse_x(lp)) {
        Some(k @ Kind::Tray(i)) => Some((i, b.anchor(k))),
        _ => None,
    })
    .flatten()
}

fn tray_click(hwnd: HWND, lp: LPARAM, button: TrayButton) {
    // Fora do borrow: o callback pode chamar set_tray.
    if let Some((i, anchor)) = tray_hit(hwnd, lp)
        && let Some(f) = TRAY_CLICK.with(|c| c.get())
    {
        panel::close();
        f(i, button, anchor);
    }
}

fn mouse_x(lp: LPARAM) -> f32 {
    (lp.0 & 0xffff) as i16 as f32
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let main = hwnd == MAIN.get();
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_MOUSEMOVE => {
                with_bar(hwnd, |b| {
                    if !b.tracking {
                        b.tracking = true;
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    let hot = b.hit(mouse_x(lp));
                    if hot != b.hot {
                        b.hot = hot;
                        b.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with_bar(hwnd, |b| {
                    b.tracking = false;
                    if b.hot.take().is_some() {
                        b.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let hit = with_bar(hwnd, |b| b.hit(mouse_x(lp)).map(|k| (k, b.item_rect(k)))).flatten();
                match hit {
                    Some((Kind::Tray(_), _)) => tray_click(hwnd, lp, TrayButton::Left),
                    Some((Kind::Desktop, _)) => crate::apps::show_desktop(),
                    Some((kind @ (Kind::AppName | Kind::AppMenu(_)), _)) => open_app_menu(hwnd, kind),
                    Some((Kind::Keyboard, _)) => {
                        // Fora do borrow da barra: o menu roda um laço de mensagens.
                        if let Some(anchor) = with_bar(hwnd, |b| b.anchor(Kind::Keyboard)) {
                            crate::keyboard::menu(hwnd, anchor);
                        }
                        update_keyboard();
                    }
                    // Fora do borrow da barra: abrir o painel ativa outra janela.
                    // O painel abre no monitor do item (rect em coordenadas de tela).
                    Some((kind, Some(rect))) => {
                        if let Some((key, make)) = panel_for(kind) {
                            if kind == Kind::Overflow {
                                TRAY_BAR.set(hwnd);
                            }
                            panel::toggle(key, rect, make);
                        }
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_RBUTTONUP => {
                tray_click(hwnd, lp, TrayButton::Right);
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                tray_click(hwnd, lp, TrayButton::Double);
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                // Coordenadas de tela; ±2% de volume por passo da roda sobre a central.
                let x = (lp.0 & 0xffff) as i16 as i32;
                let steps = ((wp.0 >> 16) as u16 as i16) as f32 / WHEEL_DELTA as f32;
                let hit = with_bar(hwnd, |b| b.hit((x - b.rect.left) as f32)).flatten();
                if hit == Some(Kind::Keyboard) {
                    // Roda para baixo: próximo layout; para cima: o anterior.
                    crate::keyboard::cycle(steps < 0.0);
                    update_keyboard();
                }
                if hit == Some(Kind::Control) {
                    AUDIO.with(|a| {
                        if let Ok(a) = a.try_borrow()
                            && let Some(a) = a.as_ref()
                            && let Some((level, _)) = a.state()
                        {
                            a.set_level(level + 0.02 * steps);
                        }
                    });
                }
                LRESULT(0)
            }
            WM_TIMER => {
                match wp.0 {
                    TIMER_CLOCK => update_clock(),
                    TIMER_STATS => {
                        update_stats();
                        update_battery();
                        panel::notify(crate::control::TICK, 0);
                        // A island acompanha a mídia sem a Central aberta (a resposta chega em
                        // control::WM_UPDATE).
                        if config::module_on(Module::Island) {
                            crate::media::refresh(None);
                            crate::notify::request_access();
                            crate::notify::poll(hwnd);
                        }
                    }
                    TIMER_ISLAND => {
                        let next = crate::island::step();
                        for_bars(|b| {
                            b.relayout();
                            b.redraw();
                        });
                        match next {
                            Some(ms) => {
                                SetTimer(Some(hwnd), TIMER_ISLAND, ms, None);
                            }
                            None => {
                                let _ = KillTimer(Some(hwnd), TIMER_ISLAND);
                            }
                        }
                    }
                    TIMER_USAGE => update_usage(),
                    TIMER_KEYBOARD => update_keyboard(),
                    TIMER_REBUILD => {
                        let _ = KillTimer(Some(hwnd), TIMER_REBUILD);
                        rebuild();
                    }
                    // Com a animação de minimizar na tela, espera ela acabar (ler a cor custa quadros).
                    TIMER_TINT | TIMER_TINT_EVENT if crate::minimize::busy() => {}
                    TIMER_TINT => {
                        with_bar(hwnd, |b| b.update_tint());
                    }
                    TIMER_TINT_EVENT => {
                        let _ = KillTimer(Some(hwnd), TIMER_TINT_EVENT);
                        with_bar(hwnd, |b| {
                            b.tint_queued = false;
                            b.update_tint();
                        });
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            crate::notify::WM_NOTICE => {
                while let Some(n) = crate::notify::take() {
                    crate::banner::show(n);
                }
                panel::notify(crate::notify::WM_NOTICE, 0);
                LRESULT(0)
            }
            crate::volkeys::WM_VOLKEY => {
                if let Some(key) = crate::volkeys::Key::from_wparam(wp.0) {
                    volume_key(key);
                }
                LRESULT(0)
            }
            status::WM_AUDIO => {
                // Volume ou mudo mudou: a island mostra o nível por um instante.
                if wp.0 == 0 && config::module_on(Module::Island) {
                    let state = AUDIO.with(|a| a.try_borrow().ok().and_then(|a| a.as_ref().and_then(|a| a.state())));
                    if let Some((level, muted)) = state {
                        crate::island::volume_changed(level, muted);
                        island_kick();
                    }
                }
                if wp.0 == 1 {
                    AUDIO.with(|a| {
                        if let Ok(mut a) = a.try_borrow_mut()
                            && let Some(a) = a.as_mut()
                        {
                            a.bind();
                        }
                    });
                }
                panel::notify(msg, wp.0);
                LRESULT(0)
            }
            crate::usage::WM_USAGE => {
                for_bars(|b| {
                    b.relayout();
                    b.redraw();
                });
                panel::notify(msg, wp.0);
                LRESULT(0)
            }
            crate::launcher::WM_ICONS => {
                crate::launcher::icons_arrived();
                panel::notify(msg, wp.0);
                LRESULT(0)
            }
            crate::bluetooth::WM_BT_RADIO
            | crate::bluetooth::WM_BT_PANEL
            | crate::wifi::WM_WIFI
            | crate::control::WM_UPDATE => {
                if msg == crate::control::WM_UPDATE {
                    island_kick();
                }
                panel::notify(msg, wp.0);
                LRESULT(0)
            }
            WM_APPBAR => {
                with_bar(hwnd, |b| match wp.0 as u32 {
                    ABN_POSCHANGED => b.place(),
                    // O aviso pode vir para todas as AppBars: só esconde a do monitor em tela cheia.
                    ABN_FULLSCREENAPP if lp.0 != 0 => {
                        if MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTONEAREST) == b.hmon {
                            b.set_fullscreen(true);
                        }
                    }
                    ABN_FULLSCREENAPP => b.set_fullscreen(false),
                    _ => {}
                });
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                SetTimer(Some(MAIN.get()), TIMER_REBUILD, REBUILD_MS, None);
                LRESULT(0)
            }
            WM_DPICHANGED => {
                // A posição vem do monitor (rebuild), não do retângulo sugerido.
                let dpi = (wp.0 & 0xffff) as f32;
                if with_bar(hwnd, |b| b.scale != dpi / 96.0) != Some(false) {
                    SetTimer(Some(MAIN.get()), TIMER_REBUILD, REBUILD_MS, None);
                }
                LRESULT(0)
            }
            WM_SETTINGCHANGE => {
                // Pode ser a troca de tema claro/escuro ou de wallpaper.
                with_bar(hwnd, |b| {
                    b.wall_since = None;
                    b.redraw();
                    SetTimer(Some(hwnd), TIMER_TINT, 300, None);
                });
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            // Chegam a todas as barras: só a principal trata.
            WM_TIMECHANGE if main => {
                update_clock();
                LRESULT(0)
            }
            WM_POWERBROADCAST if main => {
                // Volta da suspensão ou mudança na energia: relógio e bateria na hora.
                update_clock();
                update_battery();
                panel::notify(crate::control::TICK, 0);
                LRESULT(1)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// Abre o menu do app sob o título `kind` e segue para o vizinho quando o ponteiro ou as
/// setas trocam de menu. Fora do borrow da barra: o menu roda um laço de mensagens.
fn open_app_menu(hwnd: HWND, kind: Kind) {
    let to_which = |k: Kind| match k {
        Kind::AppMenu(i) => Some(crate::appmenu::Which::Menu(i)),
        Kind::AppName => Some(crate::appmenu::Which::Name),
        _ => None,
    };
    let mut kind = kind;
    loop {
        let Some(which) = to_which(kind) else { break };
        let Some((anchor, zones, hmon)) = with_bar(hwnd, |b| {
            let it = b.items.iter().find(|i| i.kind == kind)?;
            let anchor = POINT { x: b.rect.left + it.l.round() as i32, y: b.rect.bottom };
            let zones = b
                .items
                .iter()
                .filter_map(|i| {
                    let rect = RECT {
                        left: b.rect.left + i.l.round() as i32,
                        top: b.rect.top,
                        right: b.rect.left + i.r.round() as i32,
                        bottom: b.rect.bottom,
                    };
                    to_which(i.kind).map(|w| (rect, w))
                })
                .collect();
            b.menu_open = Some(kind);
            b.redraw();
            Some((anchor, zones, b.hmon))
        })
        .flatten() else {
            break;
        };
        let next = crate::appmenu::open(hwnd, hmon, which, anchor, zones);
        with_bar(hwnd, |b| {
            b.menu_open = None;
            b.hot = None;
            b.redraw();
        });
        kind = match next {
            Some(crate::appmenu::Which::Menu(i)) => Kind::AppMenu(i),
            Some(crate::appmenu::Which::Name) => Kind::AppName,
            None => break,
        };
    }
}

/// O app em foco mudou: relê o nome e os menus e refaz as barras se algo mudou.
fn update_app_menu(fg: HWND) {
    if !config::module_on(Module::AppMenu) {
        return;
    }
    // Primeira vez: cada tela com o app da frente dela.
    if !APP_MENU_SEEDED.replace(true) {
        crate::appmenu::seed();
    }
    if crate::appmenu::foreground_changed(fg) || !APP_MENU_DRAWN.replace(true) {
        for_bars(|b| {
            b.relayout();
            b.redraw();
        });
    }
}

/// Escala (DPI efetivo / 96) do monitor.
fn monitor_scale(hmon: HMONITOR) -> f32 {
    let (mut dx, mut dy) = (96u32, 96u32);
    let _ = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) };
    dx as f32 / 96.0
}

/// Monitores ativos (handle e retângulo inteiro), o principal primeiro.
fn monitors() -> Vec<(HMONITOR, RECT)> {
    unsafe extern "system" fn add(hmon: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
        let list = unsafe { &mut *(lp.0 as *mut Vec<(HMONITOR, RECT)>) };
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() {
            let entry = (hmon, mi.rcMonitor);
            if mi.dwFlags & MONITORINFOF_PRIMARY != 0 {
                list.insert(0, entry);
            } else {
                list.push(entry);
            }
        }
        BOOL(1)
    }
    let mut list = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(add), LPARAM(&mut list as *mut _ as isize));
    }
    list
}

/// Par de janelas de uma barra (vidro atrás, conteúdo em camadas à frente), já como AppBar.
unsafe fn new_windows() -> Option<(HWND, HWND)> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let ex = WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE;
        // Vidro: sem superfície GDI, o conteúdo vem só da composição (glass.rs).
        let glass = CreateWindowExW(
            ex | WS_EX_NOREDIRECTIONBITMAP,
            w!("ArcDockWinGlass"),
            w!("ArcDockWinTopbarGlass"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )
        .ok()?;
        // Conteúdo: janela em camadas, "dona" pelo vidro para ficar sempre à frente dele.
        let class = w!("ArcDockWinTopbar");
        let Ok(hwnd) =
            CreateWindowExW(ex | WS_EX_LAYERED, class, class, WS_POPUP, 0, 0, 0, 0, Some(glass), None, Some(hinst), None)
        else {
            let _ = DestroyWindow(glass);
            return None;
        };
        // AppBar na borda de cima: janelas maximizadas ficam abaixo da barra.
        let mut abd = APPBARDATA {
            cbSize: size_of::<APPBARDATA>() as u32,
            hWnd: hwnd,
            uCallbackMessage: WM_APPBAR,
            uEdge: ABE_TOP,
            ..Default::default()
        };
        SHAppBarMessage(ABM_NEW, &mut abd);
        Some((hwnd, glass))
    }
}

/// O Explorer reiniciou e esqueceu as AppBars: sem isto a área de trabalho volta a ocupar a
/// tela toda e janelas maximizadas ficam por baixo da barra (botões de fechar escondidos).
/// Registra cada barra de novo e repõe a reserva da borda de cima.
pub fn explorer_restarted() {
    for_bars(|b| {
        let mut abd = b.appbar_data();
        unsafe {
            SHAppBarMessage(ABM_NEW, &mut abd);
        }
        b.place();
    });
}

/// Tira a AppBar do sistema e destrói as janelas.
fn remove(mut bar: Bar) {
    let mut abd = bar.appbar_data();
    bar.glass_fx = None;
    unsafe {
        SHAppBarMessage(ABM_REMOVE, &mut abd);
        let _ = DestroyWindow(bar.hwnd);
        let _ = DestroyWindow(bar.glass);
    }
}

/// Uma barra por monitor. A do principal é sempre a primeira e mantém a janela (MAIN);
/// barras de monitores que mudaram de área ou escala são refeitas nas mesmas janelas.
fn rebuild() {
    let mut mons = monitors();
    if !config::bar_all_monitors() {
        mons.truncate(1);
    }
    if mons.is_empty() {
        return;
    }
    // Fora de BARS durante a troca: mensagens reentrantes só são ignoradas.
    let Some(mut old) = BARS.with(|b| b.try_borrow_mut().ok().map(|mut g| std::mem::take(&mut *g))) else {
        return;
    };
    let shared = old.first().map(|b| (b.tray.clone(), b.clock.clone(), b.cpu, b.ram));
    if old.len() > mons.len() {
        old.drain(mons.len()..).for_each(remove);
    }
    let mut old = old.into_iter();
    let mut bars = Vec::with_capacity(mons.len());
    for &(hmon, rc) in &mons {
        let mut prev = old.next();
        if prev.as_ref().is_some_and(|b| b.monitor == rc && b.scale == monitor_scale(hmon))
            && let Some(mut b) = prev.take()
        {
            b.hmon = hmon;
            b.place();
            bars.push(b);
            continue;
        }
        // Mesmas janelas (e vidro) da barra anterior nesta posição, ou janelas novas.
        let (hwnd, glass, fx) = match prev {
            Some(mut b) => (b.hwnd, b.glass, b.glass_fx.take()),
            None => match unsafe { new_windows() } {
                Some((h, g)) => (h, g, None),
                None => continue,
            },
        };
        let Ok(mut b) = (unsafe { Bar::new(hwnd, glass, hmon, rc, fx) }) else {
            continue;
        };
        if let Some((tray, clock, cpu, ram)) = &shared {
            (b.tray, b.clock, b.cpu, b.ram) = (tray.clone(), clock.clone(), *cpu, *ram);
        }
        b.relayout();
        b.place();
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            SetTimer(Some(hwnd), TIMER_TINT, TINT_DEBOUNCE_MS, None);
        }
        bars.push(b);
    }
    if let Some(b) = bars.first() {
        MAIN.set(b.hwnd);
    }
    BARS.with(|b| *b.borrow_mut() = bars);
}

/// Opção "todos os monitores" mudou: cria ou tira as barras dos outros monitores.
pub fn monitors_changed() {
    if active() {
        rebuild();
    }
}

/// Cria as topbars (depois do dock: reaproveita a classe da janela de vidro dele).
pub fn create() {
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return };
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: module.into(),
            lpszClassName: w!("ArcDockWinTopbar"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        rebuild();
        let hwnd = MAIN.get();
        if hwnd.is_invalid() {
            return;
        }
        // Avisa mudanças de som (WM_AUDIO); a roda do mouse no botão da central muda o volume.
        AUDIO.with(|a| *a.borrow_mut() = Audio::new(hwnd));
        volkeys_sync();
        USAGE.with(|u| *u.borrow_mut() = Some(status::Usage::new()));
        update_clock();
        SetTimer(Some(hwnd), TIMER_STATS, STATS_MS, None);
        SetTimer(Some(hwnd), TIMER_USAGE, crate::usage::REFRESH_MS, None);
        update_usage();
        SetTimer(Some(hwnd), TIMER_KEYBOARD, KEYBOARD_MS, None);
        update_keyboard();
        update_battery();
        crate::clipboard::set_enabled(config::module_on(Module::Clipboard));
        update_app_menu(GetForegroundWindow());
        crate::bluetooth::watch(hwnd);
        // Eventos de janela (foco, minimizar, mover, maximizar) relêem a cor do app.
        let hooks = [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
        ]
        .into_iter()
        .map(|(from, to)| SetWinEventHook(from, to, None, Some(on_window_event), 0, 0, WINEVENT_OUTOFCONTEXT))
        .filter(|h| !h.is_invalid())
        .collect();
        HOOKS.with(|h| *h.borrow_mut() = hooks);
    }
}

/// Desliga a barra de vez (opção das Configurações): devolve a reserva do topo, destrói
/// janelas e vidros (os timers vão junto), tira os ganchos e solta som e CPU/RAM.
/// `create` a monta de novo.
pub fn destroy() {
    if !active() {
        return;
    }
    panel::close();
    HOOKS.with(|h| {
        for hook in h.take() {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
    });
    let bars = BARS.with(|b| b.try_borrow_mut().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default());
    bars.into_iter().for_each(remove);
    AUDIO.with(|a| *a.borrow_mut() = None);
    crate::volkeys::set(None);
    USAGE.with(|u| *u.borrow_mut() = None);
    crate::clipboard::set_enabled(false);
    KEYBOARD_SEEN.set((0, 0));
    KEYBOARD.with_borrow_mut(String::clear);
    MAIN.set(HWND(std::ptr::null_mut()));
    TRAY_BAR.set(HWND(std::ptr::null_mut()));
}

/// Algo mudou numa janela de topo: troca de app pinta na hora; o resto agenda uma releitura
/// em cada barra.
unsafe extern "system" fn on_window_event(
    _: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    obj: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    if hwnd.is_invalid() || obj != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 {
        return;
    }
    let ours = BARS.with(|b| b.try_borrow().ok().map(|g| g.iter().any(|b| hwnd == b.hwnd || hwnd == b.glass)));
    // A animação de minimizar (minimize.rs) gera um evento por quadro.
    if ours != Some(false) || hwnd == crate::minimize::overlay() {
        return;
    }
    // Só janelas de topo: as internas dos apps (vídeo, progresso...) geram eventos sem parar.
    if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
        return;
    }
    for_bars(|b| {
        if event == EVENT_SYSTEM_FOREGROUND {
            // Troca de app: pinta já (com a cor do banco não precisa ler a tela).
            b.update_tint();
        }
        // Releitura logo depois, para pegar o fim de animações (restaurar, maximizar).
        if !b.tint_queued {
            b.tint_queued = true;
            unsafe { SetTimer(Some(b.hwnd), TIMER_TINT_EVENT, TINT_THROTTLE_MS, None) };
        }
    });
    // Cada app tem o próprio layout: a sigla acompanha a troca de app na hora.
    if event == EVENT_SYSTEM_FOREGROUND {
        update_keyboard();
        update_app_menu(hwnd);
    }
}
