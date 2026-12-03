//! Monitor de Atividade: janela normal do Windows (barra de título, redimensionável, Mica e
//! tema claro/escuro) com os processos em tabela e um painel com gráfico embaixo, em quatro
//! abas: CPU, Memória, Disco e Rede. Desenhada com o mesmo kit da janela de Configurações
//! (`panel.rs`: paleta, texto e DIB).
//!
//! Roda num processo à parte (`arcdockwin --activity`), aberto pelo dock: fechar a janela
//! encerra o processo e devolve toda a memória (tabela, histórico, ícones). Uma instância só:
//! abrir de novo traz a janela que já está aberta. A coleta (`activity_data.rs`) só roda com a
//! janela aberta e pausa enquanto ela está minimizada.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::sync::Arc;

use tiny_skia::{FillRule, Mask, PathBuilder, PixmapMut, PixmapPaint, Rect, Stroke, Transform};
use windows::Win32::Foundation::{
    CloseHandle, E_ACCESSDENIED, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT,
    WPARAM,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, EndPaint, GetMonitorInfoW, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateMutexW, OpenProcess, PROCESS_TERMINATE, TerminateProcess};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForWindow,
    MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL, VK_DELETE,
    VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_MENU, VK_NEXT, VK_PRIOR, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, PCWSTR, w};

use crate::activity_data::{Adapter, Collector, HISTORY, Proc, Sample, WM_ICONS, WM_SAMPLE};
use crate::i18n::tr;
use crate::panel::{Buffer, Font, Palette, Text, TextOp, WHITE, paint};
use crate::topbar::rounded_rect;

/// Argumento que abre o Monitor de Atividade em vez do dock.
const ARG: &str = "--activity";
const CLASS: PCWSTR = w!("ArcDockWinActivity");
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Tamanho inicial e mínimo da área interna (px antes da escala).
const WIDTH: f32 = 940.0;
const HEIGHT: f32 = 660.0;
const MIN_W: f32 = 720.0;
const MIN_H: f32 = 500.0;
/// Margem, barra do topo, painel de baixo, cabeçalho e linha da tabela.
const PAD: f32 = 16.0;
const TOP: f32 = 56.0;
const PANEL_H: f32 = 150.0;
const HEAD: f32 = 30.0;
const ROW_H: f32 = 26.0;
/// Largura das colunas de estatística do painel de baixo.
const STATS_W: f32 = 230.0;
const TIMER_SCROLL: usize = 1;
const DASH: &str = "—";

// Cores das séries dos gráficos (RGBA).
const BLUE: [u8; 4] = [10, 132, 255, 255];
const RED: [u8; 4] = [255, 69, 58, 255];
const GREEN: [u8; 4] = [48, 209, 88, 255];
const YELLOW: [u8; 4] = [255, 196, 0, 255];

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Cpu,
    Mem,
    Disk,
    Net,
}

const TABS: [(Tab, &str); 4] = [(Tab::Cpu, "CPU"), (Tab::Mem, "Memória"), (Tab::Disk, "Disco"), (Tab::Net, "Rede")];

#[derive(Clone, Copy, PartialEq)]
enum Col {
    Name,
    Cpu,
    CpuTime,
    Threads,
    Pid,
    Mem,
    ReadRate,
    WriteRate,
    ReadTotal,
    WriteTotal,
    Adapter,
    RxRate,
    TxRate,
    RxTotal,
    TxTotal,
}

impl Col {
    fn title(self) -> &'static str {
        match self {
            Col::Name => "Nome do processo",
            Col::Cpu => "% CPU",
            Col::CpuTime => "Tempo de CPU",
            Col::Threads => "Threads",
            Col::Pid => "PID",
            Col::Mem => "Memória",
            Col::ReadRate => "Lidos/s",
            Col::WriteRate => "Gravados/s",
            Col::ReadTotal => "Total lido",
            Col::WriteTotal => "Total gravado",
            Col::Adapter => "Adaptador",
            Col::RxRate => "Recebidos/s",
            Col::TxRate => "Enviados/s",
            Col::RxTotal => "Total recebido",
            Col::TxTotal => "Total enviado",
        }
    }

    /// Largura fixa (px antes da escala); 0 = a coluna do nome, que fica com o resto.
    fn width(self) -> f32 {
        match self {
            Col::Name | Col::Adapter => 0.0,
            Col::Cpu | Col::Threads | Col::Pid => 74.0,
            Col::CpuTime => 104.0,
            Col::Mem => 110.0,
            Col::ReadRate | Col::WriteRate => 116.0,
            Col::ReadTotal | Col::WriteTotal => 112.0,
            Col::RxRate | Col::TxRate | Col::RxTotal | Col::TxTotal => 130.0,
        }
    }

    /// Texto à esquerda (nomes) ou à direita (números).
    fn leading(self) -> bool {
        matches!(self, Col::Name | Col::Adapter)
    }
}

fn columns(tab: Tab) -> &'static [Col] {
    match tab {
        Tab::Cpu => &[Col::Name, Col::Cpu, Col::CpuTime, Col::Threads, Col::Pid],
        Tab::Mem => &[Col::Name, Col::Mem, Col::Threads, Col::Pid],
        Tab::Disk => &[Col::Name, Col::ReadRate, Col::WriteRate, Col::ReadTotal, Col::WriteTotal, Col::Pid],
        Tab::Net => &[Col::Adapter, Col::RxRate, Col::TxRate, Col::RxTotal, Col::TxTotal],
    }
}

/// O que uma área clicável faz.
#[derive(Clone, Copy, PartialEq)]
enum Act {
    Tab(usize),
    Search,
    Kill,
    Sort(Col),
}

struct Zone {
    r: [f32; 4],
    act: Act,
}

struct Win {
    hwnd: HWND,
    scale: f32,
    text: Text,
    buf: Option<Buffer>,
    /// Máscara da área das linhas (corta o que rola para baixo do cabeçalho) e a chave dela.
    mask: Option<([i32; 6], Mask)>,
    size: (i32, i32),
    collector: Collector,
    sample: Arc<Sample>,
    tab: usize,
    /// Ordem de cada aba: coluna e se é decrescente.
    sort: [(Col, bool); 4],
    query: String,
    /// Metade alta de um caractere fora do BMP, esperando a baixa (WM_CHAR vem em UTF-16).
    high: Option<u16>,
    searching: bool,
    /// Linhas visíveis: índices em `sample.procs` (ou `sample.adapters` na aba Rede).
    rows: Vec<usize>,
    sel_pid: Option<u32>,
    sel_net: Option<String>,
    /// Rolagem atual e o alvo (a rolagem anda até ele aos poucos).
    scroll: f32,
    target: f32,
    animating: bool,
    /// Arrastando a barra de rolagem: distância do mouse ao topo do polegar.
    thumb_drag: Option<f32>,
    zones: Vec<Zone>,
    hot: Option<usize>,
    pressed: Option<usize>,
    tracking: bool,
}

thread_local! {
    static WIN: RefCell<Option<Win>> = const { RefCell::new(None) };
}

fn with_win<R>(f: impl FnOnce(&mut Win) -> R) -> Option<R> {
    // try_borrow_mut: chamadas do Windows (MessageBox, SetCapture...) reentram no wndproc.
    WIN.with(|w| w.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

// ---------------------------------------------------------------------------------------------
// Abrir

/// Traz para a frente a janela já aberta (de qualquer processo). `false`: não há nenhuma.
fn bring_front() -> bool {
    unsafe {
        let Ok(open) = FindWindowW(CLASS, PCWSTR::null()) else { return false };
        if open.is_invalid() {
            return false;
        }
        if IsIconic(open).as_bool() {
            let _ = ShowWindow(open, SW_RESTORE);
        }
        let _ = SetForegroundWindow(open);
        true
    }
}

/// Abre o Monitor de Atividade (pelo dock): traz a janela aberta ou sobe o processo dele.
pub fn open() {
    if bring_front() {
        return;
    }
    unsafe {
        // O processo novo pode tomar o primeiro plano (quem pediu foi o usuário).
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg(ARG).spawn();
    }
}

/// Corpo do processo do Monitor de Atividade. Devolve `true` se foi aberto com [`ARG`].
pub fn run_if_requested() -> bool {
    if std::env::args().nth(1).as_deref() != Some(ARG) {
        return false;
    }
    crate::i18n::initialize();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // Dois cliques seguidos sobem dois processos: o segundo só traz o primeiro.
        let _single = CreateMutexW(None, true, w!("ArcDockWin.Activity"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            bring_front();
            return true;
        }
        if !create() {
            return true;
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    true
}

unsafe fn create() -> bool {
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return false };
        let hinst: HINSTANCE = module.into();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            // Ícone do app (recurso 1, embutido pelo build.rs).
            hIcon: LoadIconW(Some(hinst), PCWSTR(1 as *const u16)).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);

        // No monitor do mouse (onde está o dock), centrada na área de trabalho.
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut mi);
        let (mut dpi, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dy);
        let s = dpi as f32 / 96.0;
        let work = mi.rcWork;
        let style = WS_OVERLAPPEDWINDOW;
        let (aw, ah) = ((work.right - work.left) as f32 * 0.92, (work.bottom - work.top) as f32 * 0.92);
        let mut r = RECT { left: 0, top: 0, right: (WIDTH * s).min(aw) as i32, bottom: (HEIGHT * s).min(ah) as i32 };
        let _ = AdjustWindowRectExForDpi(&mut r, style, false, WINDOW_EX_STYLE(0), dpi);
        let (ww, wh) = (r.right - r.left, r.bottom - r.top);
        let (x, y) = ((work.left + work.right - ww) / 2, (work.top + work.bottom - wh) / 2);
        let title = HSTRING::from(tr("Monitor de Atividade"));
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, &title, style, x, y, ww, wh, None, None, Some(hinst), None)
        else {
            return false;
        };
        let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
        let Ok(text) = Text::new(scale) else {
            let _ = DestroyWindow(hwnd);
            return false;
        };
        crate::settings::apply_theme(hwnd);
        let collector = Collector::start(hwnd, (16.0 * scale).round() as i32);
        let mut win = Win {
            hwnd,
            scale,
            text,
            buf: None,
            mask: None,
            size: (0, 0),
            collector,
            sample: Arc::new(Sample::default()),
            tab: 0,
            sort: [(Col::Cpu, true), (Col::Mem, true), (Col::ReadRate, true), (Col::RxRate, true)],
            query: String::new(),
            high: None,
            searching: false,
            rows: Vec::new(),
            sel_pid: None,
            sel_net: None,
            scroll: 0.0,
            target: 0.0,
            animating: false,
            thumb_drag: None,
            zones: Vec::new(),
            hot: None,
            pressed: None,
            tracking: false,
        };
        win.redraw();
        WIN.with(|w| *w.borrow_mut() = Some(win));
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        true
    }
}

// ---------------------------------------------------------------------------------------------
// Números em pt-BR (vírgula decimal, ponto nos milhares); inglês e chinês usam o ponto.

fn comma() -> bool {
    !crate::i18n::is_english() && !crate::i18n::is_traditional_chinese()
}

fn dec(v: f64, places: usize) -> String {
    let s = format!("{v:.places$}");
    if comma() { s.replace('.', ",") } else { s }
}

/// Inteiro com separador de milhares.
fn group(n: u64) -> String {
    let digits = n.to_string();
    let sep = if comma() { '.' } else { ',' };
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(sep);
        }
        out.push(c);
    }
    out
}

/// Bytes em B, KB, MB, GB ou TB (base 1024).
fn bytes(b: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut v, mut u) = (b.max(0.0), 0);
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    match u {
        0 => format!("{v:.0} B"),
        1 | 2 => format!("{} {}", dec(v, 1), UNITS[u]),
        _ => format!("{} {}", dec(v, 2), UNITS[u]),
    }
}

fn rate(b: f64) -> String {
    format!("{}/s", bytes(b))
}

/// Tempo de CPU (em 100 ns): "1:02:03", "2:03,45" ou "0,52".
fn duration(t: u64) -> String {
    let cs = t / 100_000;
    let (h, m, sec, c) = (cs / 360_000, cs / 6000 % 60, cs / 100 % 60, cs % 100);
    let sep = if comma() { ',' } else { '.' };
    if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else if m > 0 {
        format!("{m}:{sec:02}{sep}{c:02}")
    } else {
        format!("{sec}{sep}{c:02}")
    }
}

fn opt<T>(v: Option<T>, f: impl FnOnce(T) -> String) -> String {
    v.map(f).unwrap_or_else(|| DASH.into())
}

fn proc_cell(p: &Proc, col: Col) -> String {
    match col {
        Col::Name => p.name.clone(),
        Col::Cpu => opt(p.cpu, |v| dec(v, 1)),
        Col::CpuTime => opt(p.cpu_time, duration),
        Col::Threads => p.threads.to_string(),
        Col::Pid => p.pid.to_string(),
        Col::Mem => opt(p.mem, |b| bytes(b as f64)),
        Col::ReadRate => opt(p.read_rate, rate),
        Col::WriteRate => opt(p.write_rate, rate),
        Col::ReadTotal => opt(p.read_total, |b| bytes(b as f64)),
        Col::WriteTotal => opt(p.write_total, |b| bytes(b as f64)),
        _ => String::new(),
    }
}

fn net_cell(a: &Adapter, col: Col) -> String {
    match col {
        Col::Adapter => a.name.clone(),
        Col::RxRate => opt(a.rx_rate, rate),
        Col::TxRate => opt(a.tx_rate, rate),
        Col::RxTotal => bytes(a.rx as f64),
        Col::TxTotal => bytes(a.tx as f64),
        _ => String::new(),
    }
}

/// Valor de ordenação; sem dado fica abaixo de tudo.
fn proc_key(p: &Proc, col: Col) -> f64 {
    let v = match col {
        Col::Cpu => p.cpu,
        Col::CpuTime => p.cpu_time.map(|v| v as f64),
        Col::Threads => Some(p.threads as f64),
        Col::Pid => Some(p.pid as f64),
        Col::Mem => p.mem.map(|v| v as f64),
        Col::ReadRate => p.read_rate,
        Col::WriteRate => p.write_rate,
        Col::ReadTotal => p.read_total.map(|v| v as f64),
        Col::WriteTotal => p.write_total.map(|v| v as f64),
        _ => None,
    };
    v.unwrap_or(-1.0)
}

fn net_key(a: &Adapter, col: Col) -> f64 {
    match col {
        Col::RxRate => a.rx_rate.unwrap_or(-1.0),
        Col::TxRate => a.tx_rate.unwrap_or(-1.0),
        Col::RxTotal => a.rx as f64,
        Col::TxTotal => a.tx as f64,
        _ => -1.0,
    }
}

// ---------------------------------------------------------------------------------------------
// Desenho

/// Partes da janela (px): tabela inteira, área das linhas e painel de baixo.
struct Layout {
    table: [f32; 4],
    body: [f32; 4],
    panel: [f32; 4],
}

fn inside([x, y, w, h]: [f32; 4], px: f32, py: f32) -> bool {
    px >= x && px < x + w && py >= y && py < y + h
}

impl Win {
    fn tab(&self) -> Tab {
        TABS[self.tab].0
    }

    fn layout(&self) -> Layout {
        let s = self.scale;
        let (bw, bh) = (self.size.0 as f32, self.size.1 as f32);
        let (x, w) = (PAD * s, bw - 2.0 * PAD * s);
        let panel = [x, bh - (PAD + PANEL_H) * s, w, PANEL_H * s];
        let top = TOP * s;
        let table = [x, top, w, (panel[1] - 12.0 * s - top).max((HEAD + ROW_H) * s)];
        let body = [x, top + HEAD * s, w, table[3] - HEAD * s - 4.0 * s];
        Layout { table, body, panel }
    }

    /// Colunas da aba: (coluna, x, largura). O nome fica com o que sobra.
    fn cols(&self, table: [f32; 4]) -> Vec<(Col, f32, f32)> {
        let s = self.scale;
        let cols = columns(self.tab());
        let (left, right) = (table[0] + 8.0 * s, table[0] + table[2] - 18.0 * s);
        let fixed: f32 = cols.iter().map(|c| c.width() * s).sum();
        let name = (right - left - fixed).max(100.0 * s);
        let mut x = left;
        cols.iter()
            .map(|&c| {
                let w = if c.width() == 0.0 { name } else { c.width() * s };
                let r = (c, x, w);
                x += w;
                r
            })
            .collect()
    }

    fn max_scroll(&self) -> f32 {
        let body = self.layout().body;
        (self.rows.len() as f32 * ROW_H * self.scale - body[3]).max(0.0)
    }

    /// Polegar da barra de rolagem (se a lista não cabe).
    fn thumb(&self) -> Option<[f32; 4]> {
        let s = self.scale;
        let body = self.layout().body;
        let content = self.rows.len() as f32 * ROW_H * s;
        if content <= body[3] {
            return None;
        }
        let h = (body[3] * body[3] / content).max(28.0 * s);
        let y = body[1] + (body[3] - h) * (self.scroll / self.max_scroll()).clamp(0.0, 1.0);
        Some([body[0] + body[2] - 12.0 * s, y, 10.0 * s, h])
    }

    /// Área das linhas como máscara (refeita só quando ela muda).
    fn update_mask(&mut self, bw: i32, bh: i32, body: [f32; 4]) {
        let key = [bw, bh, body[0] as i32, body[1] as i32, body[2] as i32, body[3] as i32];
        if self.mask.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        self.mask = None;
        let (Some(mut m), Some(r)) = (Mask::new(bw as u32, bh as u32), Rect::from_xywh(body[0], body[1], body[2], body[3]))
        else {
            return;
        };
        m.fill_path(&PathBuilder::from_rect(r), FillRule::Winding, false, Transform::identity());
        self.mask = Some((key, m));
    }

    fn redraw(&mut self) {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let (bw, bh) = (rc.right, rc.bottom);
        if bw <= 0 || bh <= 0 {
            return;
        }
        self.size = (bw, bh);
        if self.buf.as_ref().is_none_or(|b| b.w != bw || b.h != bh) {
            self.buf = None;
            self.buf = Buffer::new(bw, bh);
        }
        let Some(buf) = &self.buf else { return };
        let (memdc, bits) = (buf.memdc, buf.bits);
        let s = self.scale;
        let pal = Palette::new();
        let lay = self.layout();
        self.update_mask(bw, bh, lay.body);
        let mask = self.mask.as_ref().map(|(_, m)| m);
        // Fundo transparente: o Mica aparece por trás (moldura estendida sobre a janela toda).
        let data = unsafe { std::slice::from_raw_parts_mut(bits, (bw * bh * 4) as usize) };
        data.fill(0);
        let Some(mut pm) = PixmapMut::from_bytes(data, bw as u32, bh as u32) else { return };
        let mut texts: Vec<TextOp> = Vec::new();
        let mut zones: Vec<Zone> = Vec::new();

        self.draw_toolbar(&mut pm, &mut texts, &mut zones, &pal);
        self.draw_table(&mut pm, &mut texts, &mut zones, &pal, &lay, mask);
        self.draw_panel(&mut pm, &mut texts, &pal, lay.panel);

        // Realce do mouse por cima dos controles (os textos vêm depois, por cima de tudo).
        if let Some(z) = self.hot.and_then(|i| zones.get(i))
            && z.act != Act::Search
        {
            fill(&mut pm, z.r, 6.0 * s, pal.hover, None);
        }
        self.zones = zones;
        drop(pm);
        self.text.draw(memdc, bw, bh, &texts);
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    /// Abas, busca e "Encerrar processo".
    fn draw_toolbar(&self, pm: &mut PixmapMut, texts: &mut Vec<TextOp>, zones: &mut Vec<Zone>, pal: &Palette) {
        let s = self.scale;
        let bw = self.size.0 as f32;
        let (sw, sh) = (88.0 * s, 30.0 * s);
        let sy = (TOP * s - sh) / 2.0;
        let x0 = PAD * s;
        fill(pm, [x0, sy, 4.0 * sw, sh], 8.0 * s, pal.control, None);
        for (i, (_, name)) in TABS.iter().enumerate() {
            let r = [x0 + i as f32 * sw, sy, sw, sh];
            let selected = i == self.tab;
            if selected {
                fill(pm, [r[0] + 3.0 * s, r[1] + 3.0 * s, sw - 6.0 * s, sh - 6.0 * s], 6.0 * s, pal.accent, None);
            } else {
                zones.push(Zone { r, act: Act::Tab(i) });
            }
            text(texts, &tr(name), Font::Body, r, DWRITE_TEXT_ALIGNMENT_CENTER, if selected { WHITE } else { pal.ink }, None);
        }

        // Encerrar processo, encostado na direita.
        let label = tr("Encerrar processo");
        let kw = self.text.width(&label, Font::Body) + 48.0 * s;
        let kx = bw - PAD * s - kw;
        let kill = [kx, sy, kw, sh];
        let enabled = self.selected_proc().is_some();
        fill(pm, kill, 8.0 * s, pal.control, None);
        if enabled {
            zones.push(Zone { r: kill, act: Act::Kill });
        }
        let ink = if enabled { pal.ink } else { faded(pal.dim) };
        let glyph = String::from_utf16_lossy(&[0xE711]);
        text(texts, &glyph, Font::Icon, [kx + 8.0 * s, sy, 20.0 * s, sh], DWRITE_TEXT_ALIGNMENT_CENTER, ink, None);
        text(texts, &label, Font::Body, [kx + 34.0 * s, sy, kw - 40.0 * s, sh], DWRITE_TEXT_ALIGNMENT_LEADING, ink, None);

        // Busca entre as abas e o botão.
        let start = x0 + 4.0 * sw + 16.0 * s;
        let fw = (kx - 10.0 * s - start).min(240.0 * s);
        if fw < 90.0 * s {
            return;
        }
        let f = [kx - 10.0 * s - fw, sy, fw, sh];
        fill(pm, f, 8.0 * s, pal.control, None);
        if self.searching {
            stroke(pm, [f[0] + 0.75 * s, f[1] + 0.75 * s, f[2] - 1.5 * s, f[3] - 1.5 * s], 7.5 * s, pal.accent, 1.5 * s);
        }
        zones.push(Zone { r: f, act: Act::Search });
        let glyph = String::from_utf16_lossy(&[0xE721]);
        text(texts, &glyph, Font::Icon, [f[0] + 6.0 * s, sy, 22.0 * s, sh], DWRITE_TEXT_ALIGNMENT_CENTER, pal.dim, None);
        let t = [f[0] + 32.0 * s, sy, fw - 40.0 * s, sh];
        if self.query.is_empty() && !self.searching {
            text(texts, &tr("Buscar"), Font::Body, t, DWRITE_TEXT_ALIGNMENT_LEADING, pal.dim, None);
        } else {
            text(texts, &self.query, Font::Body, t, DWRITE_TEXT_ALIGNMENT_LEADING, pal.ink, None);
        }
        if self.searching {
            let cx = t[0] + self.text.width(&self.query, Font::Body).min(t[2]);
            fill(pm, [cx, sy + 8.0 * s, (1.5 * s).max(1.0), sh - 16.0 * s], 0.0, to_u8(pal.ink), None);
        }
    }

    fn draw_table(
        &self,
        pm: &mut PixmapMut,
        texts: &mut Vec<TextOp>,
        zones: &mut Vec<Zone>,
        pal: &Palette,
        lay: &Layout,
        mask: Option<&Mask>,
    ) {
        let s = self.scale;
        let (table, body) = (lay.table, lay.body);
        fill(pm, table, 10.0 * s, pal.card, None);
        stroke(pm, [table[0] + 0.5, table[1] + 0.5, table[2] - 1.0, table[3] - 1.0], 10.0 * s - 0.5, pal.card_line, 1.0);
        let cols = self.cols(table);
        let pad = 8.0 * s;

        // Cabeçalho: clique ordena; de novo, inverte. A coluna da ordem ganha a seta.
        let (sorted, desc) = self.sort[self.tab];
        for &(col, x, w) in &cols {
            let r = [x, table[1] + 3.0 * s, w, HEAD * s - 6.0 * s];
            zones.push(Zone { r, act: Act::Sort(col) });
            let on = col == sorted;
            let title = if on { format!("{} {}", tr(col.title()), if desc { "▾" } else { "▴" }) } else { tr(col.title()) };
            let align = if col.leading() { DWRITE_TEXT_ALIGNMENT_LEADING } else { DWRITE_TEXT_ALIGNMENT_TRAILING };
            let tx = if col.leading() { x + pad + 24.0 * s } else { x + pad };
            let ink = if on { pal.ink } else { pal.dim };
            text(texts, &title, Font::Small, [tx, table[1], x + w - pad - tx, HEAD * s], align, ink, None);
        }
        if let Some(line) = Rect::from_xywh(table[0] + 8.0 * s, body[1] - 1.0, table[2] - 16.0 * s, 1.0) {
            pm.fill_rect(line, &paint(pal.line), Transform::identity(), None);
        }

        let rh = ROW_H * s;
        if self.rows.is_empty() {
            let msg = if self.sample.procs.is_empty() { "Carregando…" } else { "Nenhum resultado" };
            text(texts, &tr(msg), Font::Body, body, DWRITE_TEXT_ALIGNMENT_CENTER, pal.dim, None);
        }
        let first = (self.scroll / rh).floor().max(0.0) as usize;
        let last = (((self.scroll + body[3]) / rh).ceil() as usize).min(self.rows.len());
        let net = self.tab() == Tab::Net;
        let sel = self.selected_row();
        let icons = self.collector.icons.lock().ok();
        for k in first..last {
            let y = body[1] + k as f32 * rh - self.scroll;
            let whole = y >= body[1] - 0.5 && y + rh <= body[1] + body[3] + 0.5;
            let clip = |x: f32, w: f32| (!whole).then_some([x, body[1], x + w, body[1] + body[3]]);
            let row = [table[0] + 4.0 * s, y, table[2] - 8.0 * s, rh];
            let selected = sel == Some(k);
            if selected {
                fill(pm, row, 5.0 * s, pal.accent, mask);
            } else if k % 2 == 1 {
                fill(pm, row, 5.0 * s, pal.control, mask);
            }
            let ink = if selected { WHITE } else { pal.ink };
            let i = self.rows[k];
            for &(col, x, w) in &cols {
                let value = if net { net_cell(&self.sample.adapters[i], col) } else { proc_cell(&self.sample.procs[i], col) };
                if col.leading() {
                    // Ícone do .exe (ou um glifo, enquanto não chega ou sem acesso).
                    let (ix, isz) = (x + pad, 16.0 * s);
                    let icon = match &icons {
                        Some(m) if !net => m.get(&self.sample.procs[i].path).and_then(|o| o.as_ref()),
                        _ => None,
                    };
                    match icon {
                        Some(pmi) => {
                            let k = isz / pmi.width().max(pmi.height()) as f32;
                            let (dx, dy) = ((isz - pmi.width() as f32 * k) / 2.0, (isz - pmi.height() as f32 * k) / 2.0);
                            let tf = Transform::from_scale(k, k).post_translate(ix + dx, y + (rh - isz) / 2.0 + dy);
                            let paint = PixmapPaint { quality: tiny_skia::FilterQuality::Bilinear, ..Default::default() };
                            pm.draw_pixmap(0, 0, pmi.as_ref(), &paint, tf, mask);
                        }
                        None => {
                            let g = String::from_utf16_lossy(&[if net { 0xE839 } else { 0xE71D }]);
                            let ink = if selected { WHITE } else { pal.dim };
                            text(texts, &g, Font::Icon, [ix, y, isz, rh], DWRITE_TEXT_ALIGNMENT_CENTER, ink, clip(ix, isz));
                        }
                    }
                    let tx = ix + isz + 8.0 * s;
                    let r = [tx, y, x + w - pad - tx, rh];
                    text(texts, &value, Font::Body, r, DWRITE_TEXT_ALIGNMENT_LEADING, ink, clip(r[0], r[2]));
                } else {
                    let r = [x + pad, y, w - pad, rh];
                    text(texts, &value, Font::Body, r, DWRITE_TEXT_ALIGNMENT_TRAILING, ink, clip(r[0], r[2]));
                }
            }
        }

        if let Some(t) = self.thumb() {
            let wide = self.thumb_drag.is_some();
            let w = if wide { 8.0 * s } else { 6.0 * s };
            fill(pm, [t[0] + (t[2] - w) / 2.0, t[1], w, t[3]], w / 2.0, pal.strong, None);
        }
    }

    /// Painel de baixo da aba: números à esquerda e à direita, gráfico no meio.
    fn draw_panel(&self, pm: &mut PixmapMut, texts: &mut Vec<TextOp>, pal: &Palette, r: [f32; 4]) {
        let s = self.scale;
        fill(pm, r, 10.0 * s, pal.card, None);
        stroke(pm, [r[0] + 0.5, r[1] + 0.5, r[2] - 1.0, r[3] - 1.0], 10.0 * s - 0.5, pal.card_line, 1.0);
        let sm = &self.sample;
        let sw = STATS_W * s;
        let left = [r[0] + 16.0 * s, r[1], sw, r[3]];
        let right = [r[0] + r[2] - 16.0 * s - sw, r[1], sw, r[3]];
        let gx = left[0] + sw + 20.0 * s;
        let graph = [gx, r[1] + 34.0 * s, right[0] - 20.0 * s - gx, r[3] - 34.0 * s - 14.0 * s];
        let title = [gx, r[1] + 8.0 * s, graph[2], 24.0 * s];

        // Linha de estatística: amostra da cor (opcional), rótulo e valor.
        let stat = |pm: &mut PixmapMut, texts: &mut Vec<TextOp>, col: [f32; 4], line: usize, label: &str, value: String, color: Option<[u8; 4]>| {
            let y = r[1] + 14.0 * s + line as f32 * 28.0 * s;
            let mut x = col[0];
            if let Some(c) = color {
                fill(pm, [x, y + 9.0 * s, 10.0 * s, 10.0 * s], 3.0 * s, c, None);
                x += 18.0 * s;
            }
            let row = [x, y, col[0] + col[2] - x, 28.0 * s];
            text(texts, &tr(label), Font::Body, row, DWRITE_TEXT_ALIGNMENT_LEADING, pal.dim, None);
            text(texts, &value, Font::Bold, row, DWRITE_TEXT_ALIGNMENT_TRAILING, pal.ink, None);
        };
        let pct = |v: f64| format!("{}%", dec(v, 1));
        match self.tab() {
            Tab::Cpu => {
                let c = sm.cpu;
                stat(pm, texts, left, 0, "Sistema", opt(c, |c| pct(c.system)), Some(RED));
                stat(pm, texts, left, 1, "Usuário", opt(c, |c| pct(c.user)), Some(BLUE));
                stat(pm, texts, left, 2, "Ociosa", opt(c, |c| pct(c.idle)), None);
                stat(pm, texts, right, 0, "Threads", group(sm.threads), None);
                stat(pm, texts, right, 1, "Processos", group(sm.procs.len() as u64), None);
                text(texts, &tr("Carga da CPU"), Font::Small, title, DWRITE_TEXT_ALIGNMENT_CENTER, pal.dim, None);
                frame(pm, pal, graph, s);
                let total: Vec<f32> = sm.cpu_hist.iter().map(|&(a, b)| a + b).collect();
                let system: Vec<f32> = sm.cpu_hist.iter().map(|&(a, _)| a).collect();
                series(pm, graph, &total, BLUE, s);
                series(pm, graph, &system, RED, s);
            }
            Tab::Mem => {
                let m = sm.mem;
                stat(pm, texts, left, 0, "Memória física", opt(m, |m| bytes(m.total as f64)), None);
                stat(pm, texts, left, 1, "Memória usada", opt(m, |m| bytes(m.used as f64)), None);
                stat(pm, texts, left, 2, "Em cache", opt(m.filter(|m| m.cached > 0), |m| bytes(m.cached as f64)), None);
                stat(pm, texts, right, 0, "Confirmada", opt(m.filter(|m| m.commit > 0), |m| bytes(m.commit as f64)), None);
                stat(pm, texts, right, 1, "Limite", opt(m.filter(|m| m.commit_limit > 0), |m| bytes(m.commit_limit as f64)), None);
                let load = m.map(|m| m.load).unwrap_or(0.0);
                let color = if load >= 90.0 {
                    RED
                } else if load >= 75.0 {
                    YELLOW
                } else {
                    GREEN
                };
                let head = format!("{}: {}", tr("Pressão de memória"), opt(m, |m| format!("{:.0}%", m.load)));
                text(texts, &head, Font::Small, title, DWRITE_TEXT_ALIGNMENT_CENTER, pal.dim, None);
                frame(pm, pal, graph, s);
                series(pm, graph, &sm.mem_hist, color, s);
            }
            Tab::Disk => {
                stat(pm, texts, left, 0, "Leituras/s", opt(sm.disk_ops, |d| group(d.0.round() as u64)), None);
                stat(pm, texts, left, 1, "Gravações/s", opt(sm.disk_ops, |d| group(d.1.round() as u64)), None);
                stat(pm, texts, right, 0, "Lidos/s", opt(sm.disk_bytes, |d| rate(d.0)), Some(BLUE));
                stat(pm, texts, right, 1, "Gravados/s", opt(sm.disk_bytes, |d| rate(d.1)), Some(RED));
                text(texts, &tr("Dados do disco"), Font::Small, title, DWRITE_TEXT_ALIGNMENT_CENTER, pal.dim, None);
                pair_graph(pm, texts, pal, graph, &sm.disk_hist, s);
            }
            Tab::Net => {
                stat(pm, texts, left, 0, "Recebidos/s", opt(sm.net, |n| rate(n.0)), Some(BLUE));
                stat(pm, texts, left, 1, "Enviados/s", opt(sm.net, |n| rate(n.1)), Some(RED));
                let note = [left[0], r[1] + 14.0 * s + 2.0 * 28.0 * s, sw, 40.0 * s];
                texts.push(TextOp {
                    text: tr("Uso de rede por processo exige administrador.").encode_utf16().collect(),
                    font: Font::Small,
                    rect: note,
                    align: DWRITE_TEXT_ALIGNMENT_LEADING,
                    color: pal.dim,
                    wrap: true,
                    clip: None,
                });
                stat(pm, texts, right, 0, "Total recebido", bytes(sm.net_total.0 as f64), None);
                stat(pm, texts, right, 1, "Total enviado", bytes(sm.net_total.1 as f64), None);
                text(texts, &tr("Dados da rede"), Font::Small, title, DWRITE_TEXT_ALIGNMENT_CENTER, pal.dim, None);
                pair_graph(pm, texts, pal, graph, &sm.net_hist, s);
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Estado

    /// Refaz as linhas: filtra pela busca e ordena pela coluna da aba.
    fn rebuild(&mut self) {
        let q = self.query.trim().to_lowercase();
        let (col, desc) = self.sort[self.tab];
        let flip = |o: Ordering| if desc { o.reverse() } else { o };
        let sm = &self.sample;
        if self.tab() == Tab::Net {
            let a = &sm.adapters;
            let mut rows: Vec<usize> = (0..a.len()).filter(|&i| q.is_empty() || a[i].name.to_lowercase().contains(&q)).collect();
            let name = |i: usize| a[i].name.to_lowercase();
            rows.sort_by(|&i, &j| {
                let o = if col == Col::Adapter { name(i).cmp(&name(j)) } else { net_key(&a[i], col).total_cmp(&net_key(&a[j], col)) };
                flip(o).then_with(|| name(i).cmp(&name(j)))
            });
            self.rows = rows;
        } else {
            let p = &sm.procs;
            let lower: Vec<String> = p.iter().map(|p| p.name.to_lowercase()).collect();
            let mut rows: Vec<usize> = (0..p.len()).filter(|&i| q.is_empty() || lower[i].contains(&q)).collect();
            rows.sort_by(|&i, &j| {
                let o = if col == Col::Name { lower[i].cmp(&lower[j]) } else { proc_key(&p[i], col).total_cmp(&proc_key(&p[j], col)) };
                flip(o).then_with(|| lower[i].cmp(&lower[j])).then(p[i].pid.cmp(&p[j].pid))
            });
            self.rows = rows;
        }
        let max = self.max_scroll();
        self.scroll = self.scroll.clamp(0.0, max);
        self.target = self.target.clamp(0.0, max);
    }

    /// Posição (em `rows`) da linha selecionada.
    fn selected_row(&self) -> Option<usize> {
        if self.tab() == Tab::Net {
            let name = self.sel_net.as_ref()?;
            self.rows.iter().position(|&i| &self.sample.adapters[i].name == name)
        } else {
            let pid = self.sel_pid?;
            self.rows.iter().position(|&i| self.sample.procs[i].pid == pid)
        }
    }

    /// Processo selecionado e visível (o que "Encerrar processo" encerra).
    fn selected_proc(&self) -> Option<&Proc> {
        if self.tab() == Tab::Net {
            return None;
        }
        self.selected_row().map(|k| &self.sample.procs[self.rows[k]])
    }

    fn select(&mut self, k: usize) {
        let Some(&i) = self.rows.get(k) else { return };
        if self.tab() == Tab::Net {
            self.sel_net = Some(self.sample.adapters[i].name.clone());
        } else {
            self.sel_pid = Some(self.sample.procs[i].pid);
        }
    }

    /// Rola (suave) até a linha `k` ficar inteira à vista.
    fn reveal(&mut self, k: usize) {
        let rh = ROW_H * self.scale;
        let body = self.layout().body;
        let top = k as f32 * rh;
        if top < self.target {
            self.target = top;
        } else if top + rh > self.target + body[3] {
            self.target = top + rh - body[3];
        }
        self.scroll_to(self.target);
    }

    fn scroll_to(&mut self, target: f32) {
        self.target = target.clamp(0.0, self.max_scroll());
        if !self.animating && (self.target - self.scroll).abs() > 0.5 {
            self.animating = true;
            unsafe { SetTimer(Some(self.hwnd), TIMER_SCROLL, 15, None) };
        }
    }

    /// Um passo da rolagem suave; para o timer ao chegar.
    fn animate(&mut self) {
        let d = self.target - self.scroll;
        if d.abs() <= 0.5 {
            self.scroll = self.target;
            self.animating = false;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_SCROLL);
            }
        } else {
            self.scroll += d * 0.35;
        }
        self.redraw();
    }

    fn set_tab(&mut self, i: usize) {
        if i == self.tab || i >= TABS.len() {
            return;
        }
        self.tab = i;
        self.scroll = 0.0;
        self.target = 0.0;
        self.rebuild();
        if let Some(k) = self.selected_row() {
            self.reveal(k);
        }
    }

    fn run(&mut self, act: Act) {
        match act {
            Act::Tab(i) => self.set_tab(i),
            Act::Search => self.searching = true,
            Act::Sort(col) => {
                let cur = &mut self.sort[self.tab];
                // Nova coluna: nomes de A a Z, números do maior para o menor.
                *cur = if cur.0 == col { (col, !cur.1) } else { (col, !col.leading()) };
                self.rebuild();
            }
            Act::Kill => {}
        }
    }

    /// Teclado: setas, Page Up/Down, Home/End movem a seleção.
    fn key(&mut self, vk: u16) -> bool {
        let n = self.rows.len();
        if n == 0 {
            return false;
        }
        let page = ((self.layout().body[3] / (ROW_H * self.scale)) as usize).saturating_sub(1).max(1);
        let cur = self.selected_row();
        let k = match vk {
            v if v == VK_UP.0 => cur.map_or(0, |c| c.saturating_sub(1)),
            v if v == VK_DOWN.0 => cur.map_or(0, |c| (c + 1).min(n - 1)),
            v if v == VK_PRIOR.0 => cur.map_or(0, |c| c.saturating_sub(page)),
            v if v == VK_NEXT.0 => cur.map_or(0, |c| (c + page).min(n - 1)),
            v if v == VK_HOME.0 && !self.searching => 0,
            v if v == VK_END.0 && !self.searching => n - 1,
            _ => return false,
        };
        self.select(k);
        self.reveal(k);
        true
    }

    /// Caractere digitado: vai para a busca (que ganha o foco).
    fn char(&mut self, c: u16) {
        match c {
            8 => {
                if !self.searching {
                    return;
                }
                self.query.pop();
            }
            0xD800..=0xDBFF => {
                self.high = Some(c);
                return;
            }
            0xDC00..=0xDFFF => {
                let Some(h) = self.high.take() else { return };
                self.query.push_str(&String::from_utf16_lossy(&[h, c]));
                self.searching = true;
            }
            c if c < 32 || c == 127 => return,
            c => {
                self.query.push_str(&String::from_utf16_lossy(&[c]));
                self.searching = true;
            }
        }
        self.scroll = 0.0;
        self.target = 0.0;
        self.rebuild();
        self.redraw();
    }

    fn hit(&self, lp: LPARAM) -> (f32, f32, Option<usize>) {
        let (x, y) = ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32);
        (x, y, self.zones.iter().position(|z| inside(z.r, x, y)))
    }

    /// Clique: área clicável, polegar da rolagem ou linha da tabela.
    fn press(&mut self, lp: LPARAM) {
        let (x, y, i) = self.hit(lp);
        if let Some(i) = i {
            if self.zones[i].act == Act::Search {
                self.searching = true;
            } else {
                self.pressed = Some(i);
            }
            return;
        }
        self.searching = false;
        if let Some(t) = self.thumb()
            && inside([t[0] - 2.0 * self.scale, t[1], t[2] + 4.0 * self.scale, t[3]], x, y)
        {
            self.thumb_drag = Some(y - t[1]);
            return;
        }
        let body = self.layout().body;
        if inside(body, x, y) {
            let k = ((y - body[1] + self.scroll) / (ROW_H * self.scale)) as usize;
            if k < self.rows.len() {
                self.select(k);
            }
        }
    }

    /// Arrastando o polegar: rola na hora (sem animação).
    fn drag_thumb(&mut self, y: f32) {
        let (Some(grab), Some(t)) = (self.thumb_drag, self.thumb()) else { return };
        let body = self.layout().body;
        let span = (body[3] - t[3]).max(1.0);
        let v = ((y - grab - body[1]) / span).clamp(0.0, 1.0) * self.max_scroll();
        self.scroll = v;
        self.target = v;
    }
}

// ---------------------------------------------------------------------------------------------
// Peças de desenho

fn to_u8(c: [f32; 4]) -> [u8; 4] {
    c.map(|v| (v * 255.0) as u8)
}

fn faded(c: [f32; 4]) -> [f32; 4] {
    [c[0], c[1], c[2], c[3] * 0.5]
}

fn fill(pm: &mut PixmapMut, [x, y, w, h]: [f32; 4], r: f32, c: [u8; 4], mask: Option<&Mask>) {
    if let Some(p) = rounded_rect(x, y, w, h, r) {
        pm.fill_path(&p, &paint(c), FillRule::Winding, Transform::identity(), mask);
    }
}

fn stroke(pm: &mut PixmapMut, [x, y, w, h]: [f32; 4], r: f32, c: [u8; 4], width: f32) {
    if let Some(p) = rounded_rect(x, y, w, h, r) {
        pm.stroke_path(&p, &paint(c), &Stroke { width, ..Default::default() }, Transform::identity(), None);
    }
}

fn text(texts: &mut Vec<TextOp>, t: &str, font: Font, rect: [f32; 4], align: DWRITE_TEXT_ALIGNMENT, color: [f32; 4], clip: Option<[f32; 4]>) {
    texts.push(TextOp { text: t.encode_utf16().collect(), font, rect, align, color, wrap: false, clip });
}

/// Fundo do gráfico com linhas a 25, 50 e 75%.
fn frame(pm: &mut PixmapMut, pal: &Palette, r: [f32; 4], s: f32) {
    fill(pm, r, 6.0 * s, pal.control, None);
    for k in 1..4 {
        let y = (r[1] + r[3] * k as f32 / 4.0).round();
        if let Some(line) = Rect::from_xywh(r[0] + 4.0 * s, y, r[2] - 8.0 * s, 1.0) {
            pm.fill_rect(line, &paint(pal.line), Transform::identity(), None);
        }
    }
}

/// Série do gráfico (valores 0..1, do mais velho ao mais novo, o mais novo encostado na
/// direita): área translúcida e a linha por cima.
fn series(pm: &mut PixmapMut, r: [f32; 4], values: &[f32], color: [u8; 4], s: f32) {
    if values.len() < 2 {
        return;
    }
    let [x, y, w, h] = r;
    let inset = 2.0 * s;
    let (bottom, height) = (y + h - inset, h - 2.0 * inset);
    let step = (w - 2.0 * inset) / (HISTORY - 1) as f32;
    let n = values.len();
    let px = |i: usize| x + w - inset - (n - 1 - i) as f32 * step;
    let py = |v: f32| bottom - v.clamp(0.0, 1.0) * height;
    let mut area = PathBuilder::new();
    let mut line = PathBuilder::new();
    area.move_to(px(0), bottom);
    for (i, &v) in values.iter().enumerate() {
        area.line_to(px(i), py(v));
        if i == 0 {
            line.move_to(px(i), py(v));
        } else {
            line.line_to(px(i), py(v));
        }
    }
    area.line_to(px(n - 1), bottom);
    area.close();
    let tf = Transform::identity();
    if let Some(p) = area.finish() {
        pm.fill_path(&p, &paint([color[0], color[1], color[2], 70]), FillRule::Winding, tf, None);
    }
    if let Some(p) = line.finish() {
        pm.stroke_path(&p, &paint(color), &Stroke { width: 1.5 * s, ..Default::default() }, tf, None);
    }
}

/// Gráfico de duas taxas (azul e vermelha) na mesma escala, com o máximo no canto.
fn pair_graph(pm: &mut PixmapMut, texts: &mut Vec<TextOp>, pal: &Palette, r: [f32; 4], hist: &[(f32, f32)], s: f32) {
    frame(pm, pal, r, s);
    let max = hist.iter().map(|&(a, b)| a.max(b)).fold(1024.0f32, f32::max);
    let a: Vec<f32> = hist.iter().map(|&(v, _)| v / max).collect();
    let b: Vec<f32> = hist.iter().map(|&(_, v)| v / max).collect();
    series(pm, r, &a, BLUE, s);
    series(pm, r, &b, RED, s);
    let label = [r[0] + 8.0 * s, r[1] + 2.0 * s, r[2] - 16.0 * s, 16.0 * s];
    text(texts, &rate(max as f64), Font::Small, label, DWRITE_TEXT_ALIGNMENT_LEADING, pal.dim, None);
}

// ---------------------------------------------------------------------------------------------
// Encerrar processo

/// Pergunta e encerra o processo selecionado (fora do empréstimo da janela: a caixa de
/// mensagem reentra no wndproc).
fn kill(hwnd: HWND) {
    let Some((pid, name)) = with_win(|w| w.selected_proc().map(|p| (p.pid, p.name.clone()))).flatten() else { return };
    let caption = HSTRING::from(tr("Encerrar processo"));
    let ask = format!(
        "{}\n\n{}",
        tr("Deseja encerrar “{}” (PID {})?").replacen("{}", &name, 1).replacen("{}", &pid.to_string(), 1),
        tr("O que não estiver salvo nesse processo será perdido.")
    );
    unsafe {
        let style = MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2;
        if MessageBoxW(Some(hwnd), &HSTRING::from(ask), &caption, style) != IDYES {
            return;
        }
        let done = OpenProcess(PROCESS_TERMINATE, false, pid).and_then(|h| {
            let r = TerminateProcess(h, 1);
            let _ = CloseHandle(h);
            r
        });
        if let Err(e) = done {
            let msg = if e.code() == E_ACCESSDENIED {
                tr("Sem permissão para encerrar “{}”. Processos do sistema ou de outros usuários só podem ser encerrados por um administrador.")
                    .replacen("{}", &name, 1)
            } else {
                format!("{}\n\n{}", tr("Não foi possível encerrar “{}”.").replacen("{}", &name, 1), e.message())
            };
            MessageBoxW(Some(hwnd), &HSTRING::from(msg), &caption, MB_OK | MB_ICONERROR);
        }
    }
    with_win(|w| w.collector.refresh());
}

// ---------------------------------------------------------------------------------------------
// Janela

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                with_win(|w| {
                    if let Some(b) = &w.buf {
                        let _ = BitBlt(hdc, 0, 0, b.w, b.h, Some(b.memdc), 0, 0, SRCCOPY);
                    }
                });
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_SIZE => {
                // Minimizada: a coleta para. Voltou: lê na hora.
                let minimized = wp.0 as u32 == SIZE_MINIMIZED;
                with_win(|w| {
                    w.collector.pause(minimized);
                    if !minimized {
                        w.size = ((lp.0 & 0xffff) as i32, ((lp.0 >> 16) & 0xffff) as i32);
                        w.rebuild();
                        w.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let dpi = GetDpiForWindow(hwnd).max(96);
                let s = dpi as f32 / 96.0;
                let mut r = RECT { left: 0, top: 0, right: (MIN_W * s) as i32, bottom: (MIN_H * s) as i32 };
                let _ = AdjustWindowRectExForDpi(&mut r, WS_OVERLAPPEDWINDOW, false, WINDOW_EX_STYLE(0), dpi);
                let mm = &mut *(lp.0 as *mut MINMAXINFO);
                mm.ptMinTrackSize = POINT { x: r.right - r.left, y: r.bottom - r.top };
                LRESULT(0)
            }
            WM_SAMPLE => {
                with_win(|w| {
                    if let Ok(s) = w.collector.sample.lock() {
                        w.sample = s.clone();
                    }
                    w.rebuild();
                    w.redraw();
                });
                LRESULT(0)
            }
            WM_ICONS => {
                with_win(|w| {
                    w.collector.icons_posted.store(false, std::sync::atomic::Ordering::Release);
                    w.redraw();
                });
                LRESULT(0)
            }
            WM_TIMER if wp.0 == TIMER_SCROLL => {
                with_win(|w| w.animate());
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = (wp.0 >> 16) as i16 as f32;
                with_win(|w| {
                    let step = 3.0 * ROW_H * w.scale;
                    w.scroll_to(w.target - delta / 120.0 * step);
                });
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                with_win(|w| {
                    if !w.tracking {
                        w.tracking = true;
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    let (_, y, hot) = w.hit(lp);
                    if w.thumb_drag.is_some() {
                        w.drag_thumb(y);
                        w.redraw();
                    } else if hot != w.hot {
                        w.hot = hot;
                        w.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with_win(|w| {
                    w.tracking = false;
                    if w.hot.take().is_some() {
                        w.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                SetCapture(hwnd);
                with_win(|w| {
                    w.press(lp);
                    w.redraw();
                });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let _ = ReleaseCapture();
                let act = with_win(|w| {
                    w.thumb_drag = None;
                    let i = w.pressed.take()?;
                    (w.hit(lp).2 == Some(i)).then(|| w.zones[i].act)
                })
                .flatten();
                match act {
                    Some(Act::Kill) => kill(hwnd),
                    Some(act) => {
                        with_win(|w| w.run(act));
                    }
                    None => {}
                }
                with_win(|w| w.redraw());
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wp.0 as u16;
                // AltGr também liga o Ctrl: atalho só com o Ctrl sozinho.
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0 && GetKeyState(VK_MENU.0 as i32) >= 0;
                if vk == VK_DELETE.0 && with_win(|w| !w.searching).unwrap_or(false) {
                    kill(hwnd);
                    return LRESULT(0);
                }
                with_win(|w| {
                    let changed = match vk {
                        // Ctrl+F: busca; Ctrl+1..4: abas.
                        0x46 if ctrl => {
                            w.searching = true;
                            true
                        }
                        0x31..=0x34 if ctrl => {
                            w.set_tab((vk - 0x31) as usize);
                            true
                        }
                        v if v == VK_ESCAPE.0 && (w.searching || !w.query.is_empty()) => {
                            w.searching = false;
                            w.query.clear();
                            w.rebuild();
                            true
                        }
                        _ => w.key(vk),
                    };
                    if changed {
                        w.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_CHAR => {
                // Ctrl+letra chega como caractere de controle (< 32) e é ignorado em `char`;
                // o AltGr (Ctrl+Alt) digita normalmente.
                with_win(|w| w.char(wp.0 as u16));
                LRESULT(0)
            }
            WM_DPICHANGED => {
                // Outro monitor (ou escala mudou): fontes na escala nova e o tamanho sugerido.
                let scale = (wp.0 & 0xffff) as f32 / 96.0;
                if let Ok(text) = Text::new(scale) {
                    with_win(|w| {
                        w.scale = scale;
                        w.text = text;
                    });
                }
                let r = &*(lp.0 as *const RECT);
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                with_win(|w| {
                    w.rebuild();
                    w.redraw();
                });
                LRESULT(0)
            }
            WM_SETTINGCHANGE => {
                // Pode ser a troca de tema claro/escuro.
                crate::settings::apply_theme(hwnd);
                with_win(|w| w.redraw());
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_DESTROY => {
                // Solta a coleta (as threads saem), o texto e a DIB antes de o processo acabar.
                let old = WIN.with(|w| w.try_borrow_mut().ok().and_then(|mut g| g.take()));
                drop(old);
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
