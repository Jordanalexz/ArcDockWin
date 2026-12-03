//! Finder: gerenciador de arquivos no estilo do macOS.
//!
//! Roda num processo à parte (`arcdockwin.exe --finder [pasta]`), longe do dock: uma pasta lenta
//! (rede, pen drive) ou uma extensão do Explorer que trave não congela o dock. Todas as janelas
//! do Finder ficam no mesmo processo: um segundo `--finder` só entrega a pasta ao primeiro.
//!
//! A janela não tem barra de título do Windows: a barra de ferramentas ocupa o topo, com os
//! três botões coloridos à esquerda, e o fundo é o Mica. A lista de arquivos, os menus de
//! contexto, copiar/colar e a Lixeira são os do próprio Windows (Shell).

pub mod explorer;
pub mod dialogs;
mod info;
mod items;
mod preview;
mod search;
mod shell;
mod tags;
mod view;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use tiny_skia::Pixmap;
use windows::Win32::Foundation::{
    COLORREF, ERROR_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMSBT_MAINWINDOW, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, DeleteObject, EndPaint, FW_NORMAL, GetMonitorInfoW, HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SRCCOPY, ScreenToClient,
    SetBkColor, SetTextColor,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::{EM_SETSEL, MARGINS};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi,
    MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F2, VK_F5, VK_HOME, VK_LBUTTON, VK_LEFT, VK_MENU, VK_NEXT,
    VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetCurrentProcessExplicitAppUserModelID, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};

use crate::i18n::tr;
use crate::panel::Text;
use items::{Col, Entry, Place};
use shell::{IconDone, IconKey};

/// Identidade das janelas do Finder na barra de tarefas e no dock.
pub const AUMID: &str = "ArcDockWin.Finder";
const CLASS: PCWSTR = w!("ArcDockWinFinder");
const HOST_CLASS: PCWSTR = w!("ArcDockWinFinderHost");
/// Marca do WM_COPYDATA com a pasta a abrir ("FIND").
const COPY_TAG: usize = 0x4649_4E44;
/// Mesmo pedido, mas para revelar o item na pasta de cima.
const COPY_REVEAL: usize = 0x4649_4E45;
/// Pedido de escolher arquivo por um diálogo de outro app ("FINP"; dialogs.rs).
const COPY_PICK: usize = 0x4649_4E50;

const WM_LISTED: u32 = WM_APP + 1;
const WM_ICON: u32 = WM_APP + 2;
const WM_CHANGED: u32 = WM_APP + 3;
const WM_RENAME_END: u32 = WM_APP + 4;
/// Enter ou Esc na caixa do nome do arquivo (modo escolher).
const WM_PICK_OK: u32 = WM_APP + 5;
const WM_PICK_CANCEL: u32 = WM_APP + 6;
/// Etiquetas da pasta lidas (tags.rs).
const WM_TAGS: u32 = WM_APP + 7;
/// Dimensões de uma imagem lidas em segundo plano (Galeria; o ponteiro vai no LPARAM).
const WM_DIMS: u32 = WM_APP + 8;
/// Lote de resultados da busca no índice (search.rs; o ponteiro vai no LPARAM).
const WM_FOUND: u32 = WM_APP + 9;
const WM_MOUSEHWHEEL: u32 = 0x020E;
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_ICONS: usize = 1;
const TIMER_CHANGED: usize = 2;
/// Busca no índice: sai depois de um tempo sem digitar.
const TIMER_SEARCH: usize = 3;
const SEARCH_DELAY_MS: u32 = 250;
/// Dica do botão "Pasta acima": aparece depois de um tempo com o mouse em cima.
const TIMER_TIP: usize = 4;
const TIP_DELAY_MS: u32 = 600;
const EDIT_ID: usize = 100;
const PICK_EDIT_ID: usize = 101;

/// Medidas em px a 96 dpi.
pub(crate) const SIDE: f32 = 200.0;
pub(crate) const BAR: f32 = 52.0;
pub(crate) const STATUS: f32 = 26.0;
/// Faixa de baixo no modo escolher (nome do arquivo, Cancelar, Abrir/Salvar).
pub(crate) const PICK: f32 = 52.0;
/// Barra de abas, logo abaixo da barra de ferramentas (só com duas ou mais abas).
pub(crate) const TABS: f32 = 28.0;
/// Barra de escopo da busca ("Buscar: Este PC | “pasta”"), abaixo das abas, com texto na busca.
pub(crate) const SCOPE: f32 = 30.0;
pub(crate) const HEADER: f32 = 26.0;
pub(crate) const ROW: f32 = 24.0;
pub(crate) const CELL_W: f32 = 104.0;
pub(crate) const CELL_H: f32 = 108.0;
pub(crate) const BIG: f32 = 64.0;
pub(crate) const SMALL: f32 = 16.0;
pub(crate) const PAD: f32 = 10.0;
/// Galeria: altura da faixa de miniaturas, lado da célula e da miniatura, largura do painel de
/// informações e lado máximo da imagem grande.
pub(crate) const STRIP: f32 = 92.0;
pub(crate) const GAL_CELL: f32 = 76.0;
pub(crate) const GAL_THUMB: f32 = 62.0;
pub(crate) const INFO_W: f32 = 230.0;
const GAL_MAX: f32 = 1600.0;
const MIN_W: f32 = 620.0;
const MIN_H: f32 = 380.0;
const START_W: f32 = 960.0;
const START_H: f32 = 600.0;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Mode {
    Icons,
    List,
    /// Item selecionado grande em cima, faixa de miniaturas embaixo.
    Gallery,
}

/// Áreas clicáveis fora da lista de itens.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Hit {
    /// 0 fechar, 1 minimizar, 2 ampliar.
    Light(u8),
    Back,
    Forward,
    /// Pasta acima (a mãe da pasta aberta).
    Up,
    /// Título da pasta na barra de ferramentas: menu com as pastas acima.
    Title,
    ViewIcons,
    ViewList,
    ViewGallery,
    /// Botão que mostra ou esconde o painel de informações da Galeria.
    GalleryInfo,
    Search,
    SearchClear,
    /// Escopo da busca: o PC todo ou a pasta aberta (com as subpastas).
    ScopePc,
    ScopeHere,
    Place(usize),
    /// Botão de ejetar da unidade `places[i]`.
    Eject(usize),
    Trash,
    Header(Col),
    Thumb,
    /// Caminho no rodapé (clique para digitar) e o botão de copiar ao lado.
    Path,
    PathCopy,
    /// Divisória à esquerda da coluna no cabeçalho da lista (arrastar muda a largura).
    ColEdge(Col),
    /// Modo escolher: Cancelar e Abrir/Salvar.
    PickCancel,
    PickOk,
    /// Barra de abas: a aba `i`, o × dela e o botão + no fim.
    Tab(usize),
    TabClose(usize),
    TabNew,
    /// Etiqueta da barra lateral (filtra a pasta pela cor).
    Tag(u8),
}

/// Janela escolhendo um arquivo por um diálogo Abrir/Salvar de outro app (dialogs.rs).
pub(crate) struct Pick {
    dialog: HWND,
    pub(crate) save: bool,
    pub(crate) title: String,
    /// Caixa do nome do arquivo (Salvar).
    edit: Option<HWND>,
    /// Último arquivo cujo nome foi para a caixa por seleção (clicar de novo não apaga o que
    /// foi digitado depois).
    follow: Option<String>,
}

/// Pedido que chega do dock.
struct PickReq {
    dialog: isize,
    save: bool,
    name: String,
    title: String,
}

/// Seleção por retângulo (coordenadas do conteúdo, já com a rolagem).
struct Band {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    base: HashSet<String>,
}

/// Estado de uma aba: pasta, histórico, itens, seleção, rolagem, busca, vista e ordem. O que é
/// da janela (barra lateral, tamanho, modo escolher, vigia da pasta) fica em [`Win`].
pub(crate) struct Tab {
    folder: PathBuf,
    title: String,
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
    items: Vec<Entry>,
    /// Itens visíveis, em ordem (índices de `items`).
    view: Vec<usize>,
    /// Selecionados, pelo nome no disco (sobrevive à releitura da pasta).
    sel: HashSet<String>,
    anchor: Option<String>,
    cursor: Option<String>,
    mode: Mode,
    sort: (Col, bool),
    scroll: f32,
    search: String,
    /// Só os itens com esta etiqueta (clique na cor da barra lateral); zera ao mudar de pasta.
    tag_filter: Option<u8>,
    error: Option<String>,
    free: Option<u64>,
    /// Depois de ler a pasta: seleciona este item (e abre a edição do nome se pedido). Fica na
    /// aba: um pedido de "revelar" que abre aba nova seleciona o arquivo nela.
    then_select: Option<(String, bool)>,
    /// Busca no índice: escopo (true: Este PC; false: a pasta aberta e as subpastas), se falta
    /// começar (esperando parar de digitar), a busca em andamento e os resultados à vista.
    scope_pc: bool,
    search_due: bool,
    job: Option<search::Job>,
    found: Option<Found>,
}

/// Resultados da busca no índice à vista: os `items` da aba passam a ser eles, e os itens da
/// pasta ficam guardados aqui até a busca acabar (a pasta continua sendo vigiada e relida).
pub(crate) struct Found {
    folder: Vec<Entry>,
    /// Parou no limite de resultados.
    pub(crate) full: bool,
    /// Uma busca nova começou: o próximo lote substitui os resultados em vez de somar.
    replace: bool,
}

impl Tab {
    fn new(folder: PathBuf, title: String, mode: Mode, sort: (Col, bool)) -> Self {
        Tab {
            folder,
            title,
            back: Vec::new(),
            forward: Vec::new(),
            items: Vec::new(),
            view: Vec::new(),
            sel: HashSet::new(),
            anchor: None,
            cursor: None,
            mode,
            sort,
            scroll: 0.0,
            search: String::new(),
            tag_filter: None,
            error: None,
            free: None,
            then_select: None,
            scope_pc: false,
            search_due: false,
            job: None,
            found: None,
        }
    }
}

/// Aba sendo arrastada na barra: onde o botão desceu, distância do mouse ao começo da aba,
/// x atual, se já andou e se saiu da barra (soltar fora dela abre a aba numa janela nova).
pub(crate) struct TabDrag {
    x0: f32,
    y0: f32,
    pub(crate) grab: f32,
    pub(crate) x: f32,
    pub(crate) moving: bool,
    pub(crate) out: bool,
}

pub(crate) struct Win {
    hwnd: HWND,
    scale: f32,
    text: Text,
    buf: Option<crate::panel::Buffer>,
    /// Abas da janela (sempre pelo menos uma) e a ativa. `Win` se passa pela aba ativa
    /// (`Deref`): `self.folder`, `self.items`, `self.sel`... são os dela.
    tabs: Vec<Tab>,
    cur: usize,
    tab_drag: Option<TabDrag>,
    search_focus: bool,
    /// Caminho sendo digitado no rodapé (`None`: só mostra a pasta aberta).
    path_edit: Option<String>,
    /// Texto do caminho todo selecionado (digitar ou colar substitui).
    path_all: bool,
    /// O caminho digitado não existe: borda vermelha até mudar o texto.
    path_bad: bool,
    show_hidden: bool,
    places: Vec<Place>,
    /// Onde começam os favoritos do usuário, as pastas de nuvem e as unidades em `places`.
    user_from: usize,
    cloud_from: usize,
    drives_from: usize,
    zones: Vec<([f32; 4], Hit)>,
    hot: Option<Hit>,
    pressed: Option<Hit>,
    lights_hot: bool,
    tracking: bool,
    active: bool,
    generation: u64,
    loading: bool,
    /// Vigia de mudanças da pasta da aba ativa (as de segundo plano não vigiam).
    watch: u32,
    band: Option<Band>,
    /// Botão apertado sobre um item: ponto e nome (vira arrastar se o mouse andar).
    press_item: Option<(f32, f32, String)>,
    thumb_drag: Option<(f32, f32)>,
    rename: Option<(HWND, String)>,
    edit_font: Option<HFONT>,
    typed: (String, Option<Instant>),
    /// O Espaço abriu ou fechou a pré-visualização: o caractere dele não vai para a busca
    /// por digitação.
    space_eaten: bool,
    /// Largura (sem escala) das colunas Data, Tamanho, Tipo e Pasta (esta, só nos resultados da
    /// busca) da lista.
    col_w: [f32; 4],
    /// Arrastando a divisória à esquerda da coluna: x inicial, larguras e largura do Nome no início.
    col_drag: Option<(Col, f32, [f32; 4], f32)>,
    /// Modo escolher (diálogo Abrir/Salvar de outro app).
    pub(crate) pick: Option<Pick>,
    /// Painel de informações à direita na Galeria (ligado por padrão).
    gallery_info: bool,
    /// Dimensões da imagem selecionada na Galeria: caminho pedido e resposta (None até chegar
    /// ou se não for imagem).
    dims: Option<(PathBuf, Option<(u32, u32)>)>,
    /// A dica do botão em que o mouse está parado já pode aparecer.
    tip: bool,
}

impl std::ops::Deref for Win {
    type Target = Tab;
    fn deref(&self) -> &Tab {
        &self.tabs[self.cur]
    }
}

impl std::ops::DerefMut for Win {
    fn deref_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.cur]
    }
}

thread_local! {
    /// Última pasta onde algo foi escolhido: o próximo diálogo começa nela.
    static LAST_PICK: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    static WINS: RefCell<HashMap<isize, Rc<RefCell<Win>>>> = RefCell::new(HashMap::new());
    static ICONS: RefCell<HashMap<IconKey, Option<Pixmap>>> = RefCell::new(HashMap::new());
    static PENDING: RefCell<shell::Pending> = RefCell::new(HashSet::new());
    /// Imagens grandes do palco da Galeria, à parte do cache dos ícones: poucas (cada uma pode
    /// ter vários MB) e só as últimas.
    static LARGE: RefCell<Vec<(IconKey, Option<Rc<Pixmap>>)>> = const { RefCell::new(Vec::new()) };
    static EDIT_BRUSH: RefCell<Option<HBRUSH>> = const { RefCell::new(None) };
    /// Última janela do Finder ativada (recebe as pastas abertas de fora como aba).
    static FRONT: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

fn with_win<R>(hwnd: HWND, f: impl FnOnce(&mut Win) -> R) -> Option<R> {
    let rc = WINS.with(|w| w.borrow().get(&(hwnd.0 as isize)).cloned())?;
    // try_borrow_mut: o Windows pode chamar o wndproc de novo dentro de uma chamada nossa.
    let mut guard = rc.try_borrow_mut().ok()?;
    Some(f(&mut guard))
}

fn lparam_xy(lp: LPARAM) -> (f32, f32) {
    ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32)
}

fn key_down(vk: u16) -> bool {
    unsafe { GetKeyState(vk as i32) < 0 }
}

// ---- Entrada pelo processo ----------------------------------------------------------------

/// `arcdockwin.exe --finder [pasta ou arquivo]`: abre o Finder e não sobe o dock. Com um
/// arquivo, abre a pasta dele com o arquivo selecionado. `--finder --reveal <item>` faz o
/// mesmo com qualquer item, pasta inclusive ("Mostrar na pasta"). Devolve true se rodou.
pub fn run_if_requested() -> bool {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some("--finder") {
        return false;
    }
    let mut next = args.next();
    // `--finder --pick <pedido>`: escolher arquivo por um diálogo (primeiro Finder do dia).
    let pick = if next.as_deref() == Some("--pick") { args.next() } else { None };
    if pick.is_some() {
        next = None;
    }
    let reveal = next.as_deref() == Some("--reveal");
    if reveal {
        next = args.next();
    }
    let found = next.map(PathBuf::from).filter(|p| p.exists());
    let reveal = reveal && found.is_some();
    let folder = found.unwrap_or_else(items::home);
    crate::i18n::initialize();
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        // OLE, não só COM: arrastar arquivos para outros apps (DoDragDrop) e copiá-los para a
        // área de transferência (OleSetClipboard) só funcionam com OleInitialize na thread.
        let _ = windows::Win32::System::Ole::OleInitialize(None);
        let _ = SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(AUMID));
        // Já tem um Finder aberto: entrega a pasta a ele (uma janela nova lá) e sai.
        let _mutex = CreateMutexW(None, true, w!("ArcDockWin.Finder"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let sent = match &pick {
                Some(p) => send(COPY_PICK, &p.encode_utf16().collect::<Vec<u16>>()),
                None => forward(&folder, reveal),
            };
            if sent {
                return true;
            }
        }
        let Ok(module) = GetModuleHandleW(None) else { return true };
        let hinst: HINSTANCE = module.into();
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(Some(hinst), PCWSTR(1 as *const u16)).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let host = WNDCLASSW { lpfnWndProc: Some(host_proc), hInstance: hinst, lpszClassName: HOST_CLASS, ..Default::default() };
        RegisterClassW(&host);
        let _ = CreateWindowExW(WINDOW_EX_STYLE(0), HOST_CLASS, w!(""), WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(hinst), None);
        let opened = match pick.as_deref().and_then(parse_pick) {
            Some(req) => open_picker(req),
            None => open_window(&folder, reveal, None),
        };
        if opened.is_none() {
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

/// Abre uma janela do Finder na pasta (ou na pasta pessoal) a partir do dock.
pub fn launch(folder: Option<&Path>) {
    spawn(folder, false);
}

/// Abre o Finder na pasta de cima de `item`, com ele selecionado.
pub fn reveal(item: &Path) {
    spawn(Some(item), true);
}

fn spawn(target: Option<&Path>, reveal: bool) {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--finder");
    if reveal {
        cmd.arg("--reveal");
    }
    if let Some(f) = target {
        cmd.arg(f);
    }
    if let Err(e) = cmd.spawn() {
        crate::log::line(&format!("finder: não abriu: {e}"));
    }
}

/// Pasta cujo ícone representa o Finder no dock.
pub fn icon_source() -> String {
    items::home().to_string_lossy().into_owned()
}

/// Manda a pasta ao Finder que já está aberto. false se ele não respondeu.
fn forward(folder: &Path, reveal: bool) -> bool {
    let tag = if reveal { COPY_REVEAL } else { COPY_TAG };
    send(tag, &folder.as_os_str().encode_wide_vec())
}

/// Pede ao Finder (dos diálogos de outro app, chamado pelo dock) uma janela para escolher um
/// arquivo por `dialog`. false se não deu (o diálogo do Windows volta a aparecer).
pub fn pick(dialog: HWND, save: bool, name: &str, title: &str) -> bool {
    let clean = |t: &str| t.replace(['\t', '\n', '\r'], " ");
    let payload = format!("{}\t{}\t{}\t{}", dialog.0 as isize, save as u8, clean(name), clean(title));
    if send(COPY_PICK, &payload.encode_utf16().collect::<Vec<u16>>()) {
        return true;
    }
    let Ok(exe) = std::env::current_exe() else { return false };
    std::process::Command::new(exe).arg("--finder").arg("--pick").arg(&payload).spawn().is_ok()
}

fn parse_pick(payload: &str) -> Option<PickReq> {
    let mut it = payload.splitn(4, '\t');
    let dialog = it.next()?.parse().ok()?;
    let save = it.next()? == "1";
    let name = it.next().unwrap_or_default().to_string();
    let title = it.next().unwrap_or_default().to_string();
    Some(PickReq { dialog, save, name, title })
}

/// Manda um pedido (`tag`) ao Finder que já está aberto. false se ele não respondeu.
fn send(tag: usize, wide: &[u16]) -> bool {
    unsafe {
        let Ok(host) = FindWindowExW(Some(HWND_MESSAGE), None, HOST_CLASS, None) else { return false };
        if host.is_invalid() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(host, Some(&mut pid));
        // Deixa o outro processo trazer a janela nova para a frente.
        let _ = AllowSetForegroundWindow(pid);
        let data = COPYDATASTRUCT { dwData: tag, cbData: (wide.len() * 2) as u32, lpData: wide.as_ptr() as *mut c_void };
        let mut result = 0usize;
        SendMessageTimeoutW(host, WM_COPYDATA, WPARAM(0), LPARAM(&data as *const _ as isize), SMTO_ABORTIFHUNG, 5000, Some(&mut result))
            .0
            != 0
            && result == 1
    }
}

trait WideVec {
    fn encode_wide_vec(&self) -> Vec<u16>;
}

impl WideVec for std::ffi::OsStr {
    fn encode_wide_vec(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().collect()
    }
}

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_COPYDATA {
            let data = &*(lp.0 as *const COPYDATASTRUCT);
            if (data.dwData == COPY_TAG || data.dwData == COPY_REVEAL) && !data.lpData.is_null() {
                let wide = std::slice::from_raw_parts(data.lpData as *const u16, data.cbData as usize / 2);
                let folder = PathBuf::from(String::from_utf16_lossy(wide));
                let (folder, reveal) = if folder.exists() { (folder, data.dwData == COPY_REVEAL) } else { (items::home(), false) };
                // "Abrir pastas em abas": vira aba nova na janela do Finder da frente.
                if let Some(win) = tab_host() {
                    let (dir, select) = split_target(&folder, reveal);
                    with_win(win, |w| {
                        w.add_tab(dir, true);
                        // Arquivo pedido (ou "revelar"): fica selecionado na aba nova, que é a ativa.
                        w.then_select = select.map(|name| (name, false));
                    });
                    if IsIconic(win).as_bool() {
                        let _ = ShowWindow(win, SW_RESTORE);
                    }
                    bring_front(win);
                    return LRESULT(1);
                }
                return LRESULT(open_window(&folder, reveal, None).is_some() as isize);
            }
            if data.dwData == COPY_PICK && !data.lpData.is_null() {
                let wide = std::slice::from_raw_parts(data.lpData as *const u16, data.cbData as usize / 2);
                let req = parse_pick(&String::from_utf16_lossy(wide));
                return LRESULT(req.and_then(open_picker).is_some() as isize);
            }
            return LRESULT(0);
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}

/// Janela que recebe as pastas abertas de fora como aba, se a opção "Abrir pastas em abas"
/// está ligada: a última ativada, ou qualquer uma; nunca uma em modo escolher.
fn tab_host() -> Option<HWND> {
    // A opção muda nas Configurações do dock, em outro processo: relê o arquivo.
    crate::config::reload();
    if !crate::config::finder_tabs() {
        return None;
    }
    let front = FRONT.get();
    WINS.with(|w| {
        let w = w.borrow();
        let normal = |rc: &Rc<RefCell<Win>>| rc.try_borrow().is_ok_and(|w| w.pick.is_none());
        let last = w.get(&front).filter(|rc| normal(rc)).map(|_| front);
        last.or_else(|| w.iter().find(|(_, rc)| normal(rc)).map(|(&h, _)| h))
    })
    .map(|h| HWND(h as *mut c_void))
}

// ---- Janela ---------------------------------------------------------------------------

/// Pasta a abrir e, se `target` é um arquivo (ou `reveal`), o nome dele para selecionar.
fn split_target(target: &Path, reveal: bool) -> (PathBuf, Option<String>) {
    if (reveal || !target.is_dir())
        && let (Some(parent), Some(name)) = (target.parent(), target.file_name())
    {
        return (parent.to_path_buf(), Some(name.to_string_lossy().into_owned()));
    }
    (target.to_path_buf(), None)
}

/// Cria uma janela do Finder numa pasta (ou na pasta de um arquivo, com ele selecionado).
/// `near`: janela de onde veio (a nova abre um pouco deslocada).
fn open_window(target: &Path, reveal: bool, near: Option<HWND>) -> Option<HWND> {
    let (folder, select) = split_target(target, reveal);
    let mut tab = Tab::new(folder, String::new(), Mode::Icons, (Col::Name, true));
    tab.then_select = select.map(|name| (name, false));
    create_window(tab, near, None)
}

/// Cria uma janela do Finder com `tab`. `at`: ponto da tela onde uma aba arrastada foi solta (a
/// janela nasce sob o mouse); sem ele, em cascata a partir de `near` ou da última aberta.
fn create_window(tab: Tab, near: Option<HWND>, at: Option<POINT>) -> Option<HWND> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let monitor = MonitorFromPoint(at.unwrap_or(pt), MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut mi);
        let (mut dpi, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dy);
        let s = dpi as f32 / 96.0;
        let work = mi.rcWork;
        let ww = ((START_W * s) as i32).min(work.right - work.left - 40);
        let wh = ((START_H * s) as i32).min(work.bottom - work.top - 40);
        let (mut x, mut y) = ((work.left + work.right - ww) / 2, (work.top + work.bottom - wh) / 2);
        // Em cascata a partir da janela de origem ou da última aberta.
        let last = near.or_else(|| WINS.with(|w| w.borrow().keys().next().map(|&h| HWND(h as *mut c_void))));
        if let Some(at) = at {
            // A barra de ferramentas da janela nova fica sob o mouse, perto de onde a aba estava.
            x = (at.x - ((SIDE + 140.0) * s) as i32).clamp(work.left, work.right - ww);
            y = (at.y - (BAR * s / 2.0) as i32).clamp(work.top, work.bottom - wh);
        } else if let Some(prev) = last {
            let mut r = RECT::default();
            if GetWindowRect(prev, &mut r).is_ok() && !IsIconic(prev).as_bool() {
                let step = (28.0 * s) as i32;
                x = (r.left + step).min(work.right - ww);
                y = (r.top + step).min(work.bottom - wh);
            }
        }
        // Sem WS_SYSMENU: o Windows não desenha os botões dele (os nossos ficam à esquerda).
        // Minimizar, maximizar, encaixar e Alt+F4 continuam funcionando.
        let style = WS_OVERLAPPED | WS_CAPTION | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX;
        let title = HSTRING::from("Finder");
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), CLASS, &title, style, x, y, ww, wh, None, None, Some(hinst), None).ok()?;
        let scale = GetDpiForWindow(hwnd) as f32 / 96.0;
        let Ok(text) = Text::new(scale) else {
            let _ = DestroyWindow(hwnd);
            return None;
        };
        set_window_aumid(hwnd);
        apply_theme(hwnd);
        let mut all = items::favorites();
        let user_from = all.len();
        all.extend(items::user_favorites());
        let cloud_from = all.len();
        all.extend(items::cloud((20.0 * scale).round() as i32));
        let drives_from = all.len();
        all.extend(items::drives());
        let win = Win {
            hwnd,
            scale,
            text,
            buf: None,
            tabs: vec![tab],
            cur: 0,
            tab_drag: None,
            search_focus: false,
            path_edit: None,
            path_all: false,
            path_bad: false,
            show_hidden: false,
            places: all,
            user_from,
            cloud_from,
            drives_from,
            zones: Vec::new(),
            hot: None,
            pressed: None,
            lights_hot: false,
            tracking: false,
            active: true,
            generation: 0,
            loading: false,
            watch: 0,
            band: None,
            press_item: None,
            thumb_drag: None,
            rename: None,
            edit_font: None,
            typed: (String::new(), None),
            space_eaten: false,
            col_w: items::load_columns(),
            col_drag: None,
            pick: None,
            gallery_info: true,
            dims: None,
            tip: false,
        };
        let rc = Rc::new(RefCell::new(win));
        WINS.with(|w| w.borrow_mut().insert(hwnd.0 as isize, rc.clone()));
        // Recalcula a moldura (sem a barra de título) antes de mostrar.
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        rc.borrow_mut().show_tab();
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        Some(hwnd)
    }
}

/// AppUserModelID na janela: o dock agrupa as janelas do Finder num ícone só, separado das
/// Configurações do ArcDockWin.
fn set_window_aumid(hwnd: HWND) {
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
    unsafe {
        let Ok(store) = SHGetPropertyStoreForWindow::<IPropertyStore>(hwnd) else { return };
        let value = windows::Win32::System::Com::StructuredStorage::PROPVARIANT::from(AUMID);
        let _ = store.SetValue(&PKEY_AppUserModel_ID, &value);
        let _ = store.Commit();
    }
}

/// Mica na barra lateral e tema escuro conforme o sistema. Só a barra lateral fica com a
/// moldura estendida: lá dentro o Windows desenharia transparentes os controles comuns (a
/// caixa de renomear).
fn apply_theme(hwnd: HWND) {
    unsafe {
        let dark = BOOL::from(!crate::light_theme());
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        let mica = DWMSBT_MAINWINDOW;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &mica as *const _ as *const c_void, 4);
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const c_void, 4);
        let side = (SIDE * GetDpiForWindow(hwnd).max(96) as f32 / 96.0).round() as i32;
        let margins = MARGINS { cxLeftWidth: side, cxRightWidth: 0, cyTopHeight: 0, cyBottomHeight: 0 };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
}

/// Geometria da janela (px da tela).
pub(crate) struct Geo {
    pub s: f32,
    pub w: f32,
    pub h: f32,
    /// Fim da barra de ferramentas (abaixo dela vem a barra de abas, se houver).
    pub bar: f32,
    /// Fim da barra de abas: começo da barra de escopo da busca (sem ela, igual a `top`).
    pub scope: f32,
    /// Área de conteúdo: x, largura, topo (abaixo da barra) e base (acima do rodapé).
    pub cx: f32,
    pub cw: f32,
    pub top: f32,
    pub bottom: f32,
    /// Onde começa a primeira linha (abaixo do cabeçalho na lista).
    pub first: f32,
    /// Fim do rodapé: começo da faixa do modo escolher (sem ela, a altura toda).
    pub foot: f32,
}

/// Áreas da Galeria: palco (o item grande), faixa de miniaturas embaixo e painel de
/// informações à direita (`None` se escondido ou sem espaço).
pub(crate) struct Gal {
    pub stage: [f32; 4],
    pub strip: [f32; 4],
    pub info: Option<[f32; 4]>,
    pub cell: f32,
}

fn inside(r: [f32; 4], x: f32, y: f32) -> bool {
    x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]
}

/// Faixa do modo escolher: caixa do nome, Cancelar e OK.
pub(crate) fn pick_rects(g: &Geo) -> ([f32; 4], [f32; 4], [f32; 4]) {
    let s = g.s;
    let bh = 28.0 * s;
    let by = g.foot + (g.h - g.foot - bh) / 2.0;
    let bw = 100.0 * s;
    let ok = [g.w - 16.0 * s - bw, by, bw, bh];
    let cancel = [ok[0] - 10.0 * s - bw, by, bw, bh];
    let fx = g.cx + 8.0 * s;
    let field = [fx, by, (cancel[0] - 24.0 * s - fx).min(420.0 * s).max(60.0 * s), bh];
    (field, cancel, ok)
}

/// O que fazer depois de soltar a janela (chamadas que abrem menus ou diálogos do Windows).
enum Cmd {
    Menu(Vec<String>, POINT, bool),
    /// Menu do favorito do usuário `places[i]` na barra lateral.
    PlaceMenu(usize, POINT),
    Open(PathBuf),
    Verb(&'static str, Vec<String>, bool),
    DragOut(Vec<String>),
    Rename(String, String),
    NewWindow(PathBuf),
    /// Leva a aba `i` para uma janela nova (true: sob o mouse, onde foi solta).
    Detach(usize, bool),
    /// Menu da aba `i` na barra de abas.
    TabMenu(usize, POINT),
    /// Obter Informações dos itens (vazio: a pasta aberta).
    Info(Vec<String>),
    /// Menu das pastas acima da aberta, aberto pelo título, em `POINT` (tela).
    PathMenu(POINT),
    Trash,
    SysCommand(u32),
}

impl Win {
    pub(crate) fn geo(&self) -> Geo {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        let s = self.scale;
        let (w, h) = (rc.right as f32, rc.bottom as f32);
        let cx = (SIDE * s).round();
        let bar = (BAR * s).round();
        let scope = bar + if self.tabs.len() > 1 { (TABS * s).round() } else { 0.0 };
        let top = scope + if self.search.is_empty() { 0.0 } else { (SCOPE * s).round() };
        let foot = h - if self.pick.is_some() { (PICK * s).round() } else { 0.0 };
        let bottom = foot - (STATUS * s).round();
        let first = if self.mode == Mode::List { top + (HEADER * s).round() } else { top };
        Geo { s, w, h, bar, scope, cx, cw: (w - cx).max(1.0), top, bottom, first, foot }
    }

    pub(crate) fn gallery(&self, g: &Geo) -> Gal {
        let s = g.s;
        let (top, bottom) = (g.first, g.bottom);
        let iw = if self.gallery_info && g.cw >= 560.0 * s { (INFO_W * s).round() } else { 0.0 };
        let right = g.w - iw;
        let sh = (STRIP * s).round().min(((bottom - top) * 0.5).max(0.0));
        Gal {
            stage: [g.cx, top, right - g.cx, (bottom - sh - top).max(0.0)],
            strip: [g.cx, bottom - sh, right - g.cx, sh],
            info: (iw > 0.0).then_some([right, top, iw, bottom - top]),
            cell: (GAL_CELL * s).round(),
        }
    }

    pub(crate) fn columns(&self, g: &Geo) -> usize {
        let s = g.s;
        (((g.cw - 2.0 * PAD * s) / (CELL_W * s)).floor() as usize).max(1)
    }

    /// Retângulo do item na posição `pos` da vista (coordenadas da janela, com a rolagem).
    pub(crate) fn item_rect(&self, g: &Geo, pos: usize) -> [f32; 4] {
        let s = g.s;
        match self.mode {
            Mode::List => [g.cx, g.first + pos as f32 * ROW * s - self.scroll, g.cw, ROW * s],
            Mode::Icons => {
                let cols = self.columns(g);
                let cell = (g.cw - 2.0 * PAD * s) / cols as f32;
                let (c, r) = (pos % cols, pos / cols);
                [g.cx + PAD * s + c as f32 * cell, g.first + PAD * s + r as f32 * CELL_H * s - self.scroll, cell, CELL_H * s]
            }
            // Na Galeria, a célula da faixa (a rolagem é horizontal).
            Mode::Gallery => {
                let a = self.gallery(g);
                [a.strip[0] + PAD * s + pos as f32 * a.cell - self.scroll, a.strip[1] + (a.strip[3] - a.cell) / 2.0, a.cell, a.cell]
            }
        }
    }

    fn content_height(&self, g: &Geo) -> f32 {
        let n = self.view.len();
        match self.mode {
            Mode::List => n as f32 * ROW * g.s,
            Mode::Icons => n.div_ceil(self.columns(g)) as f32 * CELL_H * g.s + 2.0 * PAD * g.s,
            Mode::Gallery => n as f32 * self.gallery(g).cell + 2.0 * PAD * g.s,
        }
    }

    pub(crate) fn max_scroll(&self, g: &Geo) -> f32 {
        let visible = if self.mode == Mode::Gallery { self.gallery(g).strip[2] } else { g.bottom - g.first };
        (self.content_height(g) - visible).max(0.0)
    }

    fn clamp_scroll(&mut self) {
        let g = self.geo();
        self.scroll = self.scroll.clamp(0.0, self.max_scroll(&g));
    }

    /// Item sob o ponto (coordenadas da janela).
    fn item_at(&self, x: f32, y: f32) -> Option<usize> {
        let g = self.geo();
        if x < g.cx || x >= g.w || y < g.first || y >= g.bottom {
            return None;
        }
        let s = g.s;
        let pos = match self.mode {
            Mode::List => ((y + self.scroll - g.first) / (ROW * s)).floor() as usize,
            Mode::Icons => {
                let cols = self.columns(&g);
                let cell = (g.cw - 2.0 * PAD * s) / cols as f32;
                let (lx, ly) = (x - g.cx - PAD * s, y + self.scroll - g.first - PAD * s);
                if lx < 0.0 || ly < 0.0 {
                    return None;
                }
                let (c, r) = ((lx / cell) as usize, (ly / (CELL_H * s)) as usize);
                if c >= cols {
                    return None;
                }
                // Só o ícone e o nome contam (o vão entre as células é fundo).
                let cxm = lx - c as f32 * cell;
                let inner = (cell - (BIG + 28.0) * s) / 2.0;
                if cxm < inner || cxm > cell - inner {
                    return None;
                }
                r * cols + c
            }
            // No palco, o item grande é o selecionado; na faixa, a miniatura sob o mouse.
            Mode::Gallery => {
                let a = self.gallery(&g);
                if inside(a.stage, x, y) {
                    return self.focus_pos();
                }
                let r0 = self.item_rect(&g, 0);
                if !inside(a.strip, x, y) || x < r0[0] || y < r0[1] || y >= r0[1] + r0[3] {
                    return None;
                }
                ((x - r0[0]) / a.cell) as usize
            }
        };
        (pos < self.view.len()).then_some(pos)
    }

    fn zone_at(&self, x: f32, y: f32) -> Option<Hit> {
        self.zones.iter().rev().find(|(r, _)| x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3]).map(|z| z.1)
    }

    fn entry(&self, pos: usize) -> &Entry {
        &self.items[self.view[pos]]
    }

    fn pos_of(&self, file: &str) -> Option<usize> {
        self.view.iter().position(|&i| self.items[i].file == file)
    }

    /// Selecionados na ordem da vista.
    fn selected(&self) -> Vec<String> {
        self.view.iter().map(|&i| &self.items[i].file).filter(|f| self.sel.contains(*f)).cloned().collect()
    }

    // ---- Navegação -----------------------------------------------------------------------

    fn navigate(&mut self, folder: PathBuf, history: bool) {
        if folder == self.folder {
            return;
        }
        self.cancel_rename();
        self.stop_search();
        if history && !self.folder.as_os_str().is_empty() {
            let old = std::mem::take(&mut self.folder);
            self.back.push(old);
            self.forward.clear();
        }
        self.folder = folder;
        self.items.clear();
        self.view.clear();
        self.sel.clear();
        self.anchor = None;
        self.cursor = None;
        self.scroll = 0.0;
        self.search.clear();
        self.search_focus = false;
        self.path_edit = None;
        self.tag_filter = None;
        self.error = None;
        self.enter();
    }

    /// Mostra a pasta da aba ativa: título, vigia de mudanças (só a aba à vista vigia) e
    /// leitura.
    fn enter(&mut self) {
        self.title = items::folder_title(&self.folder, &self.places);
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &HSTRING::from(&self.title));
        }
        shell::unwatch(self.watch);
        self.watch = shell::watch(self.hwnd, &self.folder, WM_CHANGED);
        shell::cancel_icons(self.hwnd);
        self.reload();
        // Busca que esperava parar de digitar, ou aba vinda de outra janela (os lotes iam para
        // lá): começa agora.
        let moved = self.job.as_ref().is_some_and(|j| j.hwnd != self.hwnd.0 as isize);
        if self.search_due || moved {
            self.start_search();
        }
    }

    fn go_back(&mut self) {
        if let Some(prev) = self.back.pop() {
            let cur = std::mem::take(&mut self.folder);
            let child = child_of(&cur, &prev);
            self.forward.push(cur);
            self.navigate(prev, false);
            self.then_select = child.map(|c| (c, false));
        }
    }

    fn go_forward(&mut self) {
        if let Some(next) = self.forward.pop() {
            let cur = std::mem::take(&mut self.folder);
            self.back.push(cur);
            self.navigate(next, false);
        }
    }

    /// Dá para subir uma pasta? Não na raiz da unidade nem nos resultados da busca (o botão
    /// fica apagado; o teclado continua subindo da pasta aberta).
    pub(crate) fn can_go_up(&self) -> bool {
        self.found.is_none() && self.folder.parent().is_some()
    }

    /// A pasta aberta e as acima dela, até a raiz da unidade: (nome, caminho).
    fn ancestors(&self) -> Vec<(String, PathBuf)> {
        self.folder.ancestors().map(|p| (items::folder_title(p, &self.places), p.to_path_buf())).collect()
    }

    /// Escolhida no menu do título: navega até ela (com Ctrl, abre numa aba nova em segundo
    /// plano; no modo escolher não há abas). A própria pasta aberta só sai da busca.
    fn go_to(&mut self, path: PathBuf, new_tab: bool) {
        if new_tab && self.pick.is_none() {
            self.add_tab(path, false);
        } else if path == self.folder {
            if !self.search.is_empty() {
                self.clear_search();
            }
        } else {
            let child = child_of(&self.folder, &path);
            self.navigate(path, true);
            self.then_select = child.map(|c| (c, false));
        }
    }

    fn go_up(&mut self) {
        if let Some(parent) = self.folder.parent().map(Path::to_path_buf) {
            let child = self.folder.file_name().map(|n| n.to_string_lossy().into_owned());
            self.navigate(parent, true);
            self.then_select = child.map(|c| (c, false));
        }
    }

    /// Lê a pasta de novo numa thread (a janela continua respondendo).
    fn reload(&mut self) {
        self.generation += 1;
        self.loading = true;
        let (hwnd, folder, generation) = (self.hwnd.0 as isize, self.folder.clone(), self.generation);
        std::thread::spawn(move || {
            let result = items::list(&folder);
            let free = items::free_space(&folder);
            let payload = Box::into_raw(Box::new((folder, result, free)));
            let hwnd = HWND(hwnd as *mut c_void);
            if unsafe { PostMessageW(Some(hwnd), WM_LISTED, WPARAM(generation as usize), LPARAM(payload as isize)) }.is_err() {
                drop(unsafe { Box::from_raw(payload) });
            }
        });
        self.redraw();
    }

    fn listed(&mut self, generation: u64, folder: PathBuf, result: Result<Vec<Entry>, u32>, free: Option<u64>) {
        if generation != self.generation || folder != self.folder {
            return;
        }
        self.loading = false;
        self.free = free;
        // Com resultados da busca à vista, a pasta relida fica guardada para a volta.
        if self.found.is_some() {
            if let (Ok(list), Some(f)) = (result, &mut self.found) {
                f.folder = list;
            }
            return;
        }
        match result {
            Ok(list) => {
                self.items = list;
                self.error = None;
            }
            Err(code) => {
                self.items.clear();
                self.error = Some(match code {
                    5 => tr("Sem permissão para abrir esta pasta."),
                    2 | 3 => tr("Esta pasta não existe mais."),
                    _ => format!("{} ({code})", tr("Não foi possível ler esta pasta.")),
                });
            }
        }
        self.rearrange();
        // Etiquetas numa passada à parte: a lista aparece sem esperar por elas.
        tags::scan(self.hwnd, WM_TAGS, &self.folder, &self.items);
        if let Some((file, rename)) = self.then_select.take()
            && let Some(pos) = self.pos_of(&file)
        {
            self.sel = HashSet::from([file.clone()]);
            self.anchor = Some(file.clone());
            self.cursor = Some(file);
            self.ensure_visible(pos);
            if rename {
                self.start_rename();
            }
        }
        self.redraw();
    }

    /// Recalcula a vista (filtro, ocultos, ordem) e tira da seleção o que sumiu.
    fn rearrange(&mut self) {
        let hidden = self.show_hidden;
        let t = &mut **self;
        // Os resultados do índice já batem com o texto (no nome ou no conteúdo): sem filtro.
        let filter = if t.found.is_some() { "" } else { t.search.as_str() };
        t.view = items::arrange(&t.items, filter, hidden, t.sort.0, t.sort.1);
        // Filtro por etiqueta, junto com a busca (nos resultados, `file` é o caminho completo e
        // `tags::of` usa a pasta do item).
        if let Some(tag) = t.tag_filter {
            t.view.retain(|&i| tags::of(&t.folder, &t.items[i].file) & (1 << tag) != 0);
        }
        let visible: HashSet<&str> = t.view.iter().map(|&i| t.items[i].file.as_str()).collect();
        t.sel.retain(|f| visible.contains(f.as_str()));
        if t.cursor.as_deref().is_some_and(|c| !visible.contains(c)) {
            t.cursor = None;
        }
        self.clamp_scroll();
        self.gallery_select();
    }

    /// Na Galeria sempre há um item no palco: sem seleção, fica o primeiro.
    fn gallery_select(&mut self) {
        if self.mode == Mode::Gallery && self.sel.is_empty() && !self.view.is_empty() {
            self.select_to(0, false);
        }
    }

    fn ensure_visible(&mut self, pos: usize) {
        let g = self.geo();
        let r = self.item_rect(&g, pos);
        if self.mode == Mode::Gallery {
            let a = self.gallery(&g);
            let (l, rt) = (a.strip[0] + PAD * g.s, a.strip[0] + a.strip[2] - PAD * g.s);
            if r[0] < l {
                self.scroll -= l - r[0];
            } else if r[0] + r[2] > rt {
                self.scroll += r[0] + r[2] - rt;
            }
            self.clamp_scroll();
            return;
        }
        if r[1] < g.first {
            self.scroll -= g.first - r[1];
        } else if r[1] + r[3] > g.bottom {
            self.scroll += r[1] + r[3] - g.bottom;
        }
        self.clamp_scroll();
    }

    /// Abre o item: pasta navega (com Ctrl, abre numa aba nova em segundo plano), arquivo abre
    /// no programa dele.
    fn open_pos(&mut self, pos: usize) -> Option<Cmd> {
        self.open_item(pos, key_down(VK_CONTROL.0))
    }

    fn open_item(&mut self, pos: usize, new_tab: bool) -> Option<Cmd> {
        let e = self.entry(pos).clone();
        let path = e.path(&self.folder);
        if e.dir {
            if new_tab && self.pick.is_none() {
                self.add_tab(path, false);
                return None;
            }
            self.navigate(path, true);
            None
        } else if self.pick.is_some() {
            self.pick_file(&path);
            None
        } else {
            Some(Cmd::Open(path))
        }
    }

    // ---- Abas -------------------------------------------------------------------------------

    /// Abre `folder` numa aba nova no fim da barra; `show`: passa para ela (senão fica em
    /// segundo plano, sem ler a pasta até ser vista). A vista e a ordem vêm da aba atual. Não
    /// vale no modo escolher.
    fn add_tab(&mut self, folder: PathBuf, show: bool) {
        if self.pick.is_some() {
            return;
        }
        // A barra de abas pode aparecer e empurrar a lista: a caixa de renomear ficaria fora.
        self.cancel_rename();
        let title = items::folder_title(&folder, &self.places);
        let tab = Tab::new(folder, title, self.mode, self.sort);
        self.tabs.push(tab);
        if show {
            self.cur = self.tabs.len() - 1;
            self.show_tab();
        }
        self.clamp_scroll();
        self.redraw();
    }

    /// Passa para a aba `i`.
    fn switch_tab(&mut self, i: usize) {
        if i != self.cur && i < self.tabs.len() {
            self.cur = i;
            self.show_tab();
        }
    }

    /// Ctrl+Tab (+1) e Ctrl+Shift+Tab (-1), dando a volta.
    fn cycle_tab(&mut self, step: isize) {
        let n = self.tabs.len() as isize;
        if n > 1 {
            self.switch_tab((self.cur as isize + step).rem_euclid(n) as usize);
        }
    }

    /// A aba ativa mudou: larga o que era da outra (edições, arrasto, busca por digitação),
    /// passa o vigia para a pasta desta e relê (ela pode ter mudado enquanto estava escondida).
    fn show_tab(&mut self) {
        self.cancel_rename();
        self.path_edit = None;
        self.search_focus = false;
        self.band = None;
        self.press_item = None;
        self.typed = (String::new(), None);
        self.hot = None;
        self.enter();
    }

    /// Tira a aba `i` da janela (as outras continuam). `None` se é a única.
    fn take_tab(&mut self, i: usize) -> Option<Tab> {
        if self.tabs.len() < 2 || i >= self.tabs.len() {
            return None;
        }
        self.cancel_rename();
        let tab = self.tabs.remove(i);
        self.hot = None;
        self.pressed = None;
        if i < self.cur {
            self.cur -= 1;
        } else if i == self.cur {
            // Fica a da direita (ou a da esquerda, se era a última).
            self.cur = i.min(self.tabs.len() - 1);
            self.show_tab();
        }
        self.clamp_scroll();
        self.redraw();
        Some(tab)
    }

    /// Fecha a aba `i`; a última fecha a janela.
    fn close_tab(&mut self, i: usize) -> Option<Cmd> {
        if self.tabs.len() < 2 {
            return Some(Cmd::SysCommand(SC_CLOSE));
        }
        self.take_tab(i);
        None
    }

    /// Fecha todas as abas menos a `i`.
    fn close_other_tabs(&mut self, i: usize) {
        if i >= self.tabs.len() || self.tabs.len() < 2 {
            return;
        }
        self.cancel_rename();
        let keep = self.tabs.swap_remove(i);
        let changed = i != self.cur;
        self.tabs = vec![keep];
        self.cur = 0;
        self.hot = None;
        self.pressed = None;
        if changed {
            self.show_tab();
        }
        self.clamp_scroll();
        self.redraw();
    }

    /// Retângulos das abas na barra e do botão + no fim. As abas dividem a largura por igual.
    pub(crate) fn tab_rects(&self, g: &Geo) -> (Vec<[f32; 4]>, [f32; 4]) {
        let h = g.scope - g.bar;
        let plus = [g.w - h - 8.0 * g.s, g.bar, h + 8.0 * g.s, h];
        let n = self.tabs.len().max(1);
        let tw = ((plus[0] - g.cx) / n as f32).max(1.0);
        ((0..n).map(|i| [g.cx + i as f32 * tw, g.bar, tw, h]).collect(), plus)
    }

    /// Arrastando a aba: reordena enquanto o mouse está na barra; longe dela (acima ou abaixo),
    /// marca para virar janela nova ao soltar.
    fn drag_tab(&mut self, x: f32, y: f32) {
        let Some(d) = &self.tab_drag else { return };
        let s = self.scale;
        if !d.moving && (x - d.x0).abs() < 4.0 * s && (y - d.y0).abs() < 4.0 * s {
            return;
        }
        let grab = d.grab;
        let g = self.geo();
        let out = y < g.bar - 24.0 * s || y > g.scope + 24.0 * s;
        if !out {
            let (rects, _) = self.tab_rects(&g);
            let tw = rects[0][2];
            let target = ((x - grab - g.cx) / tw + 0.5).floor().clamp(0.0, (self.tabs.len() - 1) as f32) as usize;
            if target != self.cur {
                let tab = self.tabs.remove(self.cur);
                self.tabs.insert(target, tab);
                self.cur = target;
            }
        }
        if let Some(d) = &mut self.tab_drag {
            d.moving = true;
            d.out = out;
            d.x = x;
        }
        // Os índices de `Hit::Tab` andaram.
        self.hot = None;
        self.pressed = None;
        self.redraw();
    }

    /// Clique do meio: numa aba, fecha; numa pasta (lista ou barra lateral), abre numa aba nova
    /// em segundo plano.
    fn middle_click(&mut self, x: f32, y: f32) -> Option<Cmd> {
        if self.pick.is_some() {
            return None;
        }
        let folder = match self.zone_at(x, y) {
            Some(Hit::Tab(i) | Hit::TabClose(i)) => return self.close_tab(i),
            Some(Hit::Place(i)) => self.places.get(i).map(|p| p.path.clone()),
            Some(_) => None,
            None => self.item_at(x, y).map(|p| self.entry(p)).filter(|e| e.dir).map(|e| e.path(&self.folder)),
        };
        if let Some(f) = folder {
            self.add_tab(f, false);
        }
        None
    }

    /// "Abrir em nova aba" no menu de contexto: só pastas, fora do modo escolher. Devolve o
    /// texto e as pastas.
    fn tabs_action(&self, names: &[String]) -> Option<(String, Vec<PathBuf>)> {
        if self.pick.is_some() || names.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        for name in names {
            let e = self.items.iter().find(|e| &e.file == name)?;
            if !e.dir {
                return None;
            }
            out.push(e.path(&self.folder));
        }
        Some((tr(if out.len() == 1 { "Abrir em nova aba" } else { "Abrir em novas abas" }), out))
    }

    // ---- Seleção e teclado ---------------------------------------------------------------

    fn select_to(&mut self, pos: usize, extend: bool) {
        let file = self.entry(pos).file.clone();
        if extend && let Some(a) = self.anchor.as_deref().and_then(|a| self.pos_of(a)) {
            let (lo, hi) = (a.min(pos), a.max(pos));
            self.sel = (lo..=hi).map(|p| self.entry(p).file.clone()).collect();
        } else {
            self.sel = HashSet::from([file.clone()]);
            self.anchor = Some(file.clone());
        }
        self.cursor = Some(file);
        self.ensure_visible(pos);
    }

    fn arrow(&mut self, vk: u16, shift: bool) {
        if self.view.is_empty() {
            return;
        }
        let n = self.view.len() as isize;
        let cur = self.cursor.as_deref().and_then(|c| self.pos_of(c));
        let g = self.geo();
        let cols = if self.mode == Mode::Icons { self.columns(&g) as isize } else { 1 };
        // Galeria: uma fila só; esquerda e direita andam um item, e a página é a faixa visível.
        let sideways = cols > 1 || self.mode == Mode::Gallery;
        let page = match self.mode {
            Mode::Gallery => {
                let a = self.gallery(&g);
                ((a.strip[2] / a.cell).floor() as isize).max(1)
            }
            _ => (((g.bottom - g.first) / (if self.mode == Mode::List { ROW } else { CELL_H } * g.s)).floor() as isize).max(1) * cols,
        };
        let next = match cur {
            None if vk == VK_END.0 => n - 1,
            None => 0,
            Some(c) => {
                let c = c as isize;
                match vk {
                    v if v == VK_UP.0 => c - cols,
                    v if v == VK_DOWN.0 => c + cols,
                    v if v == VK_LEFT.0 && sideways => c - 1,
                    v if v == VK_RIGHT.0 && sideways => c + 1,
                    v if v == VK_HOME.0 => 0,
                    v if v == VK_END.0 => n - 1,
                    v if v == VK_PRIOR.0 => c - page,
                    v if v == VK_NEXT.0 => c + page,
                    _ => c,
                }
            }
        };
        self.select_to(next.clamp(0, n - 1) as usize, shift);
    }

    /// No meio de uma busca por digitação (aí o Espaço faz parte do nome).
    fn typing_ahead(&self) -> bool {
        !self.typed.0.is_empty() && self.typed.1.is_some_and(|t| t.elapsed().as_millis() <= 900)
    }

    /// Digitar o começo do nome pula para o item (como no Finder e no Explorador).
    fn type_ahead(&mut self, c: char) {
        let now = Instant::now();
        if self.typed.1.is_none_or(|t| now.duration_since(t).as_millis() > 900) {
            self.typed.0.clear();
        }
        self.typed.0.extend(c.to_lowercase());
        self.typed.1 = Some(now);
        let prefix = self.typed.0.clone();
        if let Some(pos) = self.view.iter().position(|&i| self.items[i].name.to_lowercase().starts_with(&prefix)) {
            self.select_to(pos, false);
        }
    }

    // ---- Busca no índice do Windows ------------------------------------------------------

    /// O texto da busca mudou: o filtro por nome vale na hora, e a busca no índice sai depois
    /// de um tempo sem digitar. Sem texto, volta à pasta.
    fn search_changed(&mut self) {
        self.job = None;
        if self.search.trim().is_empty() {
            self.stop_search();
        } else {
            self.search_due = true;
            unsafe {
                SetTimer(Some(self.hwnd), TIMER_SEARCH, SEARCH_DELAY_MS, None);
            }
        }
        self.scroll = 0.0;
        self.rearrange();
    }

    /// Começa a busca no índice com o texto e o escopo da aba (a anterior é cancelada).
    fn start_search(&mut self) {
        self.search_due = false;
        self.job = None;
        let query = self.search.trim().to_string();
        if query.is_empty() {
            return;
        }
        let scope = (!self.scope_pc).then(|| self.folder.clone());
        if let Some(f) = &mut self.found {
            f.replace = true;
        }
        let hwnd = self.hwnd;
        self.job = Some(search::start(hwnd, WM_FOUND, &query, scope.as_deref()));
        self.redraw();
    }

    /// Larga a busca no índice e volta aos itens da pasta (o texto fica; quem chama refaz a
    /// vista).
    fn stop_search(&mut self) {
        let hwnd = self.hwnd;
        let t = &mut **self;
        t.job = None;
        t.search_due = false;
        if let Some(f) = t.found.take() {
            t.items = f.folder;
            t.scroll = 0.0;
            // A pasta foi relida por baixo dos resultados sem ler as etiquetas: lê agora.
            tags::scan(hwnd, WM_TAGS, &t.folder, &t.items);
        }
    }

    /// Esc ou o × da busca: limpa o texto e volta à pasta.
    fn clear_search(&mut self) {
        self.search.clear();
        self.search_focus = false;
        self.stop_search();
        self.rearrange();
    }

    /// Chegou um lote da busca `b.id`, de qualquer aba desta janela (as de segundo plano
    /// também guardam os resultados).
    fn found_batch(&mut self, b: search::Batch) {
        let Some(i) = self.tabs.iter().position(|t| t.job.as_ref().is_some_and(|j| j.id == b.id)) else { return };
        let cur = std::mem::replace(&mut self.cur, i);
        self.apply_batch(b);
        self.cur = cur;
        if i == cur {
            self.redraw();
        }
    }

    fn apply_batch(&mut self, b: search::Batch) {
        // Etiquetas dos resultados (caminhos de várias pastas), numa passada à parte.
        if b.ok {
            tags::scan_found(self.hwnd, WM_TAGS, &b.items);
        }
        let t = &mut **self;
        if b.done {
            t.job = None;
        }
        if !b.ok {
            // O Windows não abriu a busca: fica o filtro por nome na pasta.
            if t.found.is_some() {
                self.stop_search();
                self.rearrange();
            }
            return;
        }
        match &mut t.found {
            Some(f) if f.replace => {
                f.replace = false;
                f.full = b.full;
                t.items = b.items;
                t.scroll = 0.0;
            }
            Some(f) => {
                f.full |= b.full;
                t.items.extend(b.items);
            }
            None => {
                let folder = std::mem::replace(&mut t.items, b.items);
                t.found = Some(Found { folder, full: b.full, replace: false });
                t.scroll = 0.0;
            }
        }
        self.rearrange();
    }

    /// Renomeado nos resultados da busca: troca o item no lugar (a busca não é refeita).
    fn renamed(&mut self, old: &str, name: &str) {
        let new = Path::new(old).with_file_name(name).to_string_lossy().into_owned();
        let t = &mut **self;
        if let Some(e) = t.items.iter_mut().find(|e| e.file == old) {
            e.set_name(name, new.clone());
        }
        if t.sel.remove(old) {
            t.sel.insert(new.clone());
        }
        for k in [&mut t.anchor, &mut t.cursor] {
            if k.as_deref() == Some(old) {
                *k = Some(new.clone());
            }
        }
        self.rearrange();
    }

    /// Caminho do rodapé: a pasta aberta ou, nos resultados da busca, a pasta do item
    /// selecionado.
    pub(crate) fn footer_path(&self) -> PathBuf {
        if self.found.is_some()
            && let Some(p) = self.focus_pos().and_then(|p| self.entry(p).folder().map(Path::to_path_buf))
        {
            return p;
        }
        self.folder.clone()
    }

    // ---- Renomear ------------------------------------------------------------------------

    fn start_rename(&mut self) {
        self.cancel_rename();
        let names = self.selected();
        let [file] = &names[..] else { return };
        let Some(pos) = self.pos_of(file) else { return };
        self.ensure_visible(pos);
        self.redraw();
        let g = self.geo();
        let s = g.s;
        let r = self.item_rect(&g, pos);
        let (x, y, w, h) = match self.mode {
            Mode::List => {
                let x = r[0] + (12.0 + SMALL + 6.0) * s;
                (x, r[1] + 1.0 * s, (view::name_width(self, &g) - (SMALL + 10.0) * s).max(80.0 * s), r[3] - 2.0 * s)
            }
            Mode::Icons => (r[0] + 2.0 * s, r[1] + (BIG + 12.0) * s, r[2] - 4.0 * s, 22.0 * s),
            // Galeria: no lugar do nome, embaixo da imagem grande.
            Mode::Gallery => {
                let st = self.gallery(&g).stage;
                let w = (st[2] * 0.6).max(160.0 * s).min(st[2]);
                (st[0] + (st[2] - w) / 2.0, st[1] + st[3] - 32.0 * s, w, 22.0 * s)
            }
        };
        unsafe {
            // Nos resultados da busca, `file` é o caminho completo: a caixa fica só com o nome.
            let leaf = Path::new(file).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| file.clone());
            let Ok(edit) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                &HSTRING::from(leaf.as_str()),
                WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                x as i32,
                y as i32,
                w as i32,
                h as i32,
                Some(self.hwnd),
                Some(HMENU(EDIT_ID as *mut c_void)),
                None,
                None,
            ) else {
                return;
            };
            let font = self.font();
            SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            // Seleciona o nome sem a extensão, como o Finder.
            let entry = &self.items[self.view[pos]];
            let stem = if entry.dir { leaf.encode_utf16().count() } else { Path::new(&leaf).file_stem().map(|s| s.to_string_lossy().encode_utf16().count()).unwrap_or(0) };
            SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(stem as isize)));
            let _ = SetWindowSubclass(edit, Some(edit_proc), 1, self.hwnd.0 as usize);
            let _ = SetFocus(Some(edit));
            self.rename = Some((edit, file.clone()));
        }
    }

    /// Fonte das caixas de texto (renomear, nome do arquivo ao salvar).
    fn font(&mut self) -> HFONT {
        let s = self.scale;
        *self.edit_font.get_or_insert_with(|| unsafe {
            CreateFontW(
                -(13.0 * s).round() as i32,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                CLEARTYPE_QUALITY,
                DEFAULT_PITCH.0 as u32,
                w!("Segoe UI"),
            )
        })
    }

    fn cancel_rename(&mut self) {
        if let Some((edit, _)) = self.rename.take() {
            unsafe {
                let _ = DestroyWindow(edit);
            }
        }
    }

    /// Fecha a caixa do nome; devolve (antigo, novo) se é para renomear.
    fn end_rename(&mut self, commit: bool) -> Option<(String, String)> {
        let (edit, old) = self.rename.take()?;
        let new = unsafe {
            let mut buf = [0u16; 512];
            let n = GetWindowTextW(edit, &mut buf) as usize;
            let _ = DestroyWindow(edit);
            let _ = SetFocus(Some(self.hwnd));
            String::from_utf16_lossy(&buf[..n]).trim().to_string()
        };
        (commit && !new.is_empty() && new != old).then_some((old, new))
    }

    // ---- Desenho ---------------------------------------------------------------------------

    pub(crate) fn redraw(&mut self) {
        view::draw(self);
        self.place_pick_edit();
        self.preview_sync();
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, false);
        }
    }

    // ---- Pré-visualização (barra de espaço) ------------------------------------------------

    /// Item principal da seleção (o que a prévia mostra e o que Abrir escolhe): o do cursor, se
    /// selecionado; senão o primeiro selecionado na ordem da vista.
    fn focus_pos(&self) -> Option<usize> {
        self.cursor
            .as_deref()
            .filter(|c| self.sel.contains(*c))
            .and_then(|c| self.pos_of(c))
            .or_else(|| (0..self.view.len()).find(|&p| self.sel.contains(&self.entry(p).file)))
    }

    fn toggle_preview(&mut self) {
        if preview::is_open(self.hwnd) {
            preview::close();
        } else if let Some(pos) = self.focus_pos() {
            preview::open(self.hwnd, preview::Item::new(self.entry(pos), &self.folder));
        }
    }

    /// Com a prévia aberta, ela acompanha a seleção (setas, clique); sem seleção, fecha.
    fn preview_sync(&self) {
        if !preview::is_open(self.hwnd) {
            return;
        }
        match self.focus_pos() {
            Some(pos) => {
                let e = self.entry(pos);
                if !preview::showing(&e.path(&self.folder)) {
                    preview::show(self.hwnd, preview::Item::new(e, &self.folder));
                }
            }
            None => preview::close(),
        }
    }

    /// Imagem grande do palco da Galeria: `Some(None)` se o arquivo não tem miniatura, `None`
    /// enquanto não chega. Ao pedir, tira da fila as grandes que ainda não começaram (a
    /// seleção já passou por elas).
    pub(crate) fn big(&self, key: IconKey) -> Option<Option<Rc<Pixmap>>> {
        if let Some(found) = LARGE.with_borrow(|b| b.iter().find(|(k, _)| *k == key).map(|(_, p)| p.clone())) {
            return Some(found);
        }
        if PENDING.with_borrow_mut(|p| p.insert(key.clone())) {
            let dropped = shell::request_large(self.hwnd, WM_ICON, key);
            PENDING.with_borrow_mut(|p| dropped.iter().for_each(|k| _ = p.remove(k)));
        }
        None
    }

    /// Ícone já no cache, sem pedir (`Some(None)`: o Windows não deu um).
    pub(crate) fn peek_icon(&self, key: &IconKey) -> Option<Option<Pixmap>> {
        ICONS.with_borrow(|c| c.get(key).cloned())
    }

    /// Dimensões da imagem `path` para o painel da Galeria; pede na primeira vez.
    pub(crate) fn image_dims(&mut self, path: &Path) -> Option<(u32, u32)> {
        match &self.dims {
            Some((p, d)) if p == path => *d,
            _ => {
                self.dims = Some((path.to_path_buf(), None));
                shell::request_dims(self.hwnd, WM_DIMS, path);
                None
            }
        }
    }

    /// Ícone pronto do cache, ou pede (a resposta chega como WM_ICON).
    pub(crate) fn icon(&self, key: IconKey) -> Option<Pixmap> {
        if let Some(found) = ICONS.with_borrow(|c| c.get(&key).cloned()) {
            return found;
        }
        let new = PENDING.with_borrow_mut(|p| p.insert(key.clone()));
        if new {
            shell::request_icon(self.hwnd, WM_ICON, key);
        }
        None
    }

    // ---- Mouse ---------------------------------------------------------------------------

    fn mouse_down(&mut self, x: f32, y: f32) -> Option<Cmd> {
        let ctrl = key_down(VK_CONTROL.0);
        let shift = key_down(VK_SHIFT.0);
        self.cancel_rename();
        self.tip = false;
        unsafe {
            SetCapture(self.hwnd);
        }
        let hit = self.zone_at(x, y);
        if hit == Some(Hit::Path) {
            match self.path_edit {
                // Segundo clique tira a seleção e deixa o cursor no fim.
                Some(_) => self.path_all = false,
                None => self.start_path_edit(),
            }
        } else if hit != Some(Hit::PathCopy) {
            self.path_edit = None;
        }
        if let Some(hit) = hit {
            if hit == Hit::Search {
                self.search_focus = true;
            } else if hit == Hit::Thumb {
                self.thumb_drag = Some((y, self.scroll));
            } else if let Hit::ColEdge(col) = hit {
                let g = self.geo();
                let name = view::list_columns(self, &g).first().map_or(0.0, |c| c.2);
                self.col_drag = Some((col, x, self.col_w, name));
            } else if let Hit::Tab(i) = hit {
                // A aba ativa muda já ao apertar; andando com o botão apertado, ela é arrastada.
                self.switch_tab(i);
                let g = self.geo();
                let left = self.tab_rects(&g).0[self.cur][0];
                self.tab_drag = Some(TabDrag { x0: x, y0: y, grab: x - left, x, moving: false, out: false });
            }
            self.pressed = Some(hit);
            self.redraw();
            return None;
        }
        self.search_focus = false;
        let g = self.geo();
        if x < g.cx || y < g.top || y >= g.bottom {
            self.redraw();
            return None;
        }
        match self.item_at(x, y) {
            Some(pos) => {
                let file = self.entry(pos).file.clone();
                if ctrl {
                    if !self.sel.remove(&file) {
                        self.sel.insert(file.clone());
                    }
                    self.anchor = Some(file.clone());
                    self.cursor = Some(file);
                } else if shift {
                    self.select_to(pos, true);
                } else {
                    if !self.sel.contains(&file) {
                        self.sel = HashSet::from([file.clone()]);
                    }
                    self.anchor = Some(file.clone());
                    self.cursor = Some(file.clone());
                    self.press_item = Some((x, y, file));
                }
            }
            // Galeria: fora das miniaturas (vão da faixa, painel) a seleção fica.
            None if self.mode == Mode::Gallery => {}
            None => {
                if !ctrl {
                    self.sel.clear();
                }
                let base = self.sel.clone();
                self.band = Some(Band { x0: x, y0: y + self.scroll, x1: x, y1: y + self.scroll, base });
            }
        }
        self.redraw();
        None
    }

    fn mouse_move(&mut self, x: f32, y: f32) -> Option<Cmd> {
        if self.tab_drag.is_some() {
            // O botão foi solto sem a janela saber (captura perdida): o arrasto acabou.
            if !key_down(VK_LBUTTON.0) {
                self.tab_drag = None;
            } else {
                self.drag_tab(x, y);
                return None;
            }
        }
        if let Some((px, py, _)) = &self.press_item
            && ((x - px).abs() > 5.0 || (y - py).abs() > 5.0)
        {
            self.press_item = None;
            unsafe {
                let _ = ReleaseCapture();
            }
            return Some(Cmd::DragOut(self.selected()));
        }
        if let Some((col, x0, start, name)) = self.col_drag {
            self.drag_column(col, x - x0, start, name);
            return None;
        }
        if let Some((grab, start)) = self.thumb_drag {
            let g = self.geo();
            let track = g.bottom - g.first;
            let content = self.content_height(&g);
            if content > track {
                self.scroll = start + (y - grab) * content / track;
                self.clamp_scroll();
                self.redraw();
            }
            return None;
        }
        if self.band.is_some() {
            let g = self.geo();
            // Arrastar além da borda rola a lista.
            if y < g.first {
                self.scroll -= (g.first - y).min(40.0);
            } else if y > g.bottom {
                self.scroll += (y - g.bottom).min(40.0);
            }
            self.clamp_scroll();
            let scroll = self.scroll;
            if let Some(b) = &mut self.band {
                b.x1 = x.clamp(g.cx, g.w);
                b.y1 = y.clamp(g.first, g.bottom) + scroll;
            }
            self.band_select();
            self.redraw();
            return None;
        }
        let hot = self.zone_at(x, y);
        let s = self.scale;
        let lights = x < (20.0 + 3.0 * 12.0 + 2.0 * 8.0 + 6.0) * s && y < BAR * s;
        if hot != self.hot {
            // A dica do botão Pasta acima espera o mouse parar em cima dele.
            self.tip = false;
            unsafe {
                if hot == Some(Hit::Up) {
                    SetTimer(Some(self.hwnd), TIMER_TIP, TIP_DELAY_MS, None);
                } else {
                    let _ = KillTimer(Some(self.hwnd), TIMER_TIP);
                }
            }
        }
        if hot != self.hot || lights != self.lights_hot {
            self.hot = hot;
            self.lights_hot = lights;
            self.redraw();
        }
        None
    }

    /// Divisória à esquerda de `col` arrastada `dx` px: a coluna da esquerda ganha o que esta
    /// perde. Se a da esquerda é o Nome, ele fica com o resto. Larguras mínimas nas duas.
    fn drag_column(&mut self, col: Col, dx: f32, start: [f32; 4], name: f32) {
        const MIN: f32 = 50.0;
        // Abaixo disso o Tipo (e, na busca, a Pasta) sai da lista (veja `view::list_columns`).
        const MIN_NAME: f32 = 200.0;
        let slot = |c: Col| match c {
            Col::Modified => Some(0),
            Col::Size => Some(1),
            Col::Kind => Some(2),
            Col::Folder => Some(3),
            Col::Name => None,
        };
        let Some(i) = slot(col) else { return };
        let g = self.geo();
        let cols = view::list_columns(self, &g);
        let Some(pos) = cols.iter().position(|c| c.0 == col).filter(|&p| p > 0) else { return };
        let left = slot(cols[pos - 1].0);
        let d = dx / g.s;
        let low = match left {
            Some(j) => -(start[j] - MIN),
            None => -(name / g.s - MIN_NAME),
        };
        let d = d.clamp(low.min(0.0), (start[i] - MIN).max(0.0));
        self.col_w = start;
        self.col_w[i] = start[i] - d;
        if let Some(j) = left {
            self.col_w[j] = start[j] + d;
        }
        self.redraw();
    }

    fn band_select(&mut self) {
        let Some(b) = &self.band else { return };
        let (l, r) = (b.x0.min(b.x1), b.x0.max(b.x1));
        let (t, bo) = (b.y0.min(b.y1), b.y0.max(b.y1));
        let mut sel = b.base.clone();
        let g = self.geo();
        for pos in 0..self.view.len() {
            let mut rc = self.item_rect(&g, pos);
            rc[1] += self.scroll;
            if self.mode == Mode::Icons {
                // Só o miolo da célula (ícone e nome).
                let inner = (rc[2] - (BIG + 16.0) * g.s) / 2.0;
                rc[0] += inner;
                rc[2] -= 2.0 * inner;
            }
            if rc[0] < r && rc[0] + rc[2] > l && rc[1] < bo && rc[1] + rc[3] > t {
                sel.insert(self.entry(pos).file.clone());
            }
        }
        self.sel = sel;
    }

    fn mouse_up(&mut self, x: f32, y: f32) -> Option<Cmd> {
        unsafe {
            let _ = ReleaseCapture();
        }
        self.thumb_drag = None;
        if self.col_drag.take().is_some() {
            items::save_columns(self.col_w);
        }
        self.band = None;
        // Aba solta longe da barra: vai para uma janela nova.
        if let Some(d) = self.tab_drag.take()
            && d.moving
        {
            self.pressed = None;
            self.redraw();
            return (d.out && self.tabs.len() > 1).then_some(Cmd::Detach(self.cur, true));
        }
        if let Some((_, _, file)) = self.press_item.take()
            && !key_down(VK_SHIFT.0)
        {
            // Clique simples num item já selecionado entre vários: fica só ele.
            self.sel = HashSet::from([file]);
        }
        let pressed = self.pressed.take();
        let mut cmd = None;
        if let Some(hit) = pressed
            && self.zone_at(x, y) == Some(hit)
        {
            cmd = self.act(hit);
        }
        self.redraw();
        cmd
    }

    fn act(&mut self, hit: Hit) -> Option<Cmd> {
        match hit {
            Hit::Light(0) => return Some(Cmd::SysCommand(SC_CLOSE)),
            Hit::Light(1) => return Some(Cmd::SysCommand(SC_MINIMIZE)),
            Hit::Light(_) => {
                let zoomed = unsafe { IsZoomed(self.hwnd) }.as_bool();
                return Some(Cmd::SysCommand(if zoomed { SC_RESTORE } else { SC_MAXIMIZE }));
            }
            Hit::Back => self.go_back(),
            Hit::Forward => self.go_forward(),
            Hit::Up if self.can_go_up() => self.go_up(),
            Hit::Up => {}
            Hit::Title => {
                // Logo abaixo do título, alinhado à esquerda dele.
                let r = self.zones.iter().find(|z| z.1 == Hit::Title)?.0;
                let mut pt = POINT { x: r[0] as i32, y: (r[1] + r[3]) as i32 };
                unsafe {
                    let _ = windows::Win32::Graphics::Gdi::ClientToScreen(self.hwnd, &mut pt);
                }
                return Some(Cmd::PathMenu(pt));
            }
            Hit::ViewIcons => self.set_mode(Mode::Icons),
            Hit::ViewList => self.set_mode(Mode::List),
            Hit::ViewGallery => self.set_mode(Mode::Gallery),
            Hit::GalleryInfo => {
                self.cancel_rename();
                self.gallery_info = !self.gallery_info;
                if let Some(pos) = self.focus_pos() {
                    self.ensure_visible(pos);
                }
            }
            Hit::Search | Hit::Thumb | Hit::Path | Hit::ColEdge(_) | Hit::Tab(_) => {}
            Hit::TabClose(i) => return self.close_tab(i),
            Hit::TabNew => {
                let folder = self.folder.clone();
                self.add_tab(folder, true);
            }
            Hit::PathCopy => {
                let text = self.path_edit.clone().unwrap_or_else(|| self.footer_path().to_string_lossy().into_owned());
                crate::launcher::copy_text(&text);
            }
            Hit::SearchClear => self.clear_search(),
            Hit::ScopePc | Hit::ScopeHere => {
                let pc = hit == Hit::ScopePc;
                if self.scope_pc != pc {
                    self.scope_pc = pc;
                    self.start_search();
                }
            }
            Hit::Place(i) => {
                if let Some(p) = self.places.get(i) {
                    let path = p.path.clone();
                    // Ctrl+clique: numa aba nova, em segundo plano.
                    if key_down(VK_CONTROL.0) && self.pick.is_none() {
                        self.add_tab(path, false);
                    } else {
                        self.navigate(path, true);
                    }
                }
            }
            Hit::Eject(i) => {
                if let Some(p) = self.places.get(i) {
                    let root = p.path.clone();
                    // Dentro da unidade, o Finder segura a pasta aberta (e o vigia dela) e o
                    // Windows recusa ejetar: sai antes para a pasta pessoal.
                    if self.folder.starts_with(&root) {
                        self.navigate(items::home(), true);
                    }
                    items::eject(&root);
                }
            }
            Hit::Trash => return Some(Cmd::Trash),
            Hit::PickOk => self.pick_ok(),
            Hit::PickCancel => self.finish(None),
            Hit::Tag(t) => {
                self.tag_filter = if self.tag_filter == Some(t) { None } else { Some(t) };
                self.scroll = 0.0;
                self.rearrange();
            }
            Hit::Header(col) => {
                if self.sort.0 == col {
                    self.sort.1 = !self.sort.1;
                } else {
                    // Data e tamanho começam do maior, como no Finder.
                    self.sort = (col, !matches!(col, Col::Modified | Col::Size));
                }
                self.rearrange();
            }
        }
        None
    }

    fn set_mode(&mut self, mode: Mode) {
        if self.mode != mode {
            self.cancel_rename();
            self.mode = mode;
            self.scroll = 0.0;
            if let Some(pos) = self.cursor.as_deref().and_then(|c| self.pos_of(c)) {
                self.ensure_visible(pos);
            }
            self.gallery_select();
        }
    }

    /// Tecla na janela (fora das caixas de texto do Windows). `repeat`: tecla segurada.
    fn key(&mut self, vk: u16, repeat: bool) -> Option<Cmd> {
        let ctrl = key_down(VK_CONTROL.0);
        let shift = key_down(VK_SHIFT.0);
        if self.path_edit.is_some() {
            self.path_key(vk, ctrl);
            self.redraw();
            return None;
        }
        if self.search_focus {
            if vk == VK_ESCAPE.0 {
                self.clear_search();
            } else if vk == VK_RETURN.0 || vk == VK_DOWN.0 {
                self.search_focus = false;
                if !self.view.is_empty() {
                    self.select_to(0, false);
                }
            }
            self.redraw();
            return None;
        }
        // Espaço abre e fecha a pré-visualização; com ela aberta, Esc só fecha a prévia (no
        // modo escolher não cancela o diálogo).
        if vk == VK_SPACE.0 && !ctrl && !self.typing_ahead() {
            self.space_eaten = true;
            if !repeat {
                self.toggle_preview();
            }
            return None;
        }
        if vk == VK_ESCAPE.0 && preview::is_open(self.hwnd) {
            preview::close();
            return None;
        }
        let names = self.selected();
        let cmd = match vk {
            // Esc com busca volta à pasta (no modo escolher, só depois cancela o diálogo).
            v if v == VK_ESCAPE.0 && !self.search.is_empty() => {
                self.clear_search();
                None
            }
            // Modo escolher: Esc cancela; Enter entra na pasta selecionada ou escolhe.
            v if v == VK_ESCAPE.0 && self.pick.is_some() => {
                self.finish(None);
                None
            }
            v if v == VK_RETURN.0 && self.pick.is_some() => {
                let dir = match &names[..] {
                    [one] => self.pos_of(one).filter(|&p| self.entry(p).dir),
                    _ => None,
                };
                match dir {
                    Some(p) => self.open_pos(p),
                    None => {
                        self.pick_ok();
                        None
                    }
                }
            }
            v if ctrl && v == b'A' as u16 => {
                self.sel = self.view.iter().map(|&i| self.items[i].file.clone()).collect();
                None
            }
            v if ctrl && v == b'C' as u16 && !names.is_empty() => Some(Cmd::Verb("copy", names, false)),
            v if ctrl && v == b'X' as u16 && !names.is_empty() => Some(Cmd::Verb("cut", names, false)),
            v if ctrl && v == b'V' as u16 => Some(Cmd::Verb("paste", Vec::new(), false)),
            v if ctrl && shift && v == b'N' as u16 => {
                // A pasta nova nasce na pasta aberta: sai da busca para vê-la.
                if !self.search.is_empty() {
                    self.clear_search();
                }
                if let Some(name) = shell::new_folder(&self.folder) {
                    self.then_select = Some((name, true));
                    self.reload();
                }
                None
            }
            v if ctrl && v == b'N' as u16 => Some(Cmd::NewWindow(self.folder.clone())),
            v if ctrl && v == b'I' as u16 => Some(Cmd::Info(names)),
            // Ctrl+T: aba nova na mesma pasta (no modo escolher não há abas).
            v if ctrl && v == b'T' as u16 => {
                let folder = self.folder.clone();
                self.add_tab(folder, true);
                None
            }
            // Ctrl+W fecha a aba; a última fecha a janela.
            v if ctrl && v == b'W' as u16 => self.close_tab(self.cur),
            v if ctrl && v == VK_TAB.0 => {
                self.cycle_tab(if shift { -1 } else { 1 });
                None
            }
            v if ctrl && v == b'F' as u16 => {
                self.search_focus = true;
                None
            }
            // Ctrl+L: digitar ou colar um caminho (o atalho dos navegadores e do Explorador).
            v if ctrl && v == b'L' as u16 => {
                self.start_path_edit();
                None
            }
            v if ctrl && v == b'1' as u16 => {
                self.set_mode(Mode::Icons);
                None
            }
            v if ctrl && v == b'2' as u16 => {
                self.set_mode(Mode::List);
                None
            }
            v if ctrl && v == b'3' as u16 => {
                self.set_mode(Mode::Gallery);
                None
            }
            v if ctrl && v == b'R' as u16 || v == VK_F5.0 => {
                self.reload();
                // Com busca, ela é refeita também.
                if !self.search.trim().is_empty() {
                    self.start_search();
                }
                None
            }
            // Ctrl+Shift+. mostra ou esconde os ocultos (o atalho do Finder).
            0xBE if ctrl && shift => {
                self.show_hidden = !self.show_hidden;
                self.rearrange();
                None
            }
            v if ctrl && v == VK_UP.0 => {
                self.go_up();
                None
            }
            v if ctrl && v == VK_DOWN.0 => self.cursor.as_deref().and_then(|c| self.pos_of(c)).and_then(|p| self.open_item(p, false)),
            v if v == VK_F2.0 => {
                self.start_rename();
                None
            }
            v if v == VK_DELETE.0 && !names.is_empty() => Some(Cmd::Verb("delete", names, shift)),
            v if v == VK_RETURN.0 => {
                let poss: Vec<usize> = names.iter().filter_map(|f| self.pos_of(f)).collect();
                match poss[..] {
                    [one] => self.open_pos(one),
                    _ => {
                        for p in poss {
                            let e = self.entry(p);
                            if !e.dir {
                                shell::open(self.hwnd, &e.path(&self.folder));
                            }
                        }
                        None
                    }
                }
            }
            v if v == VK_BACK.0 => {
                self.go_back();
                None
            }
            v if [VK_UP.0, VK_DOWN.0, VK_LEFT.0, VK_RIGHT.0, VK_HOME.0, VK_END.0, VK_PRIOR.0, VK_NEXT.0].contains(&v) => {
                self.arrow(v, shift);
                None
            }
            v if v == VK_ESCAPE.0 => {
                self.sel.clear();
                None
            }
            _ => return None,
        };
        self.redraw();
        cmd
    }

    // ---- Modo escolher (diálogo Abrir/Salvar de outro app) ---------------------------------

    /// Caixa do nome do arquivo (Salvar), com o nome sugerido pelo app (sem a extensão
    /// selecionada, como no Finder).
    fn create_pick_edit(&mut self, name: &str) {
        let font = self.font();
        unsafe {
            let Ok(edit) = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                &HSTRING::from(name),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                0,
                0,
                10,
                10,
                Some(self.hwnd),
                Some(HMENU(PICK_EDIT_ID as *mut c_void)),
                None,
                None,
            ) else {
                return;
            };
            SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            let _ = SetWindowSubclass(edit, Some(pick_edit_proc), 1, self.hwnd.0 as usize);
            if let Some(p) = &mut self.pick {
                p.edit = Some(edit);
            }
            // No tamanho certo antes de selecionar: criada estreita, a caixa rolava até o fim
            // do nome e ele ficava escondido.
            self.place_pick_edit();
            set_pick_name(edit, name);
            let _ = SetFocus(Some(edit));
        }
    }

    /// Salvar: o arquivo selecionado sozinho (clique ou setas) dá o nome à caixa, como no
    /// diálogo do Windows.
    fn pick_follow(&mut self) {
        let Some(edit) = self.pick.as_ref().filter(|p| p.save).and_then(|p| p.edit) else { return };
        let names = self.selected();
        let [one] = &names[..] else { return };
        if self.pos_of(one).is_none_or(|p| self.entry(p).dir) {
            return;
        }
        let Some(p) = self.pick.as_mut() else { return };
        if p.follow.as_deref() == Some(one.as_str()) {
            return;
        }
        p.follow = Some(one.clone());
        let leaf = Path::new(one).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        set_pick_name(edit, &leaf);
    }

    /// Põe a caixa do nome dentro do campo desenhado na faixa de baixo.
    fn place_pick_edit(&self) {
        let Some(edit) = self.pick.as_ref().and_then(|p| p.edit) else { return };
        let g = self.geo();
        let (field, _, _) = pick_rects(&g);
        let s = g.s;
        let h = (19.0 * s).round();
        let (x, y) = (field[0] + 8.0 * s, field[1] + (field[3] - h) / 2.0);
        unsafe {
            let _ = SetWindowPos(edit, None, x as i32, y as i32, (field[2] - 16.0 * s) as i32, h as i32, SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    fn pick_name(&self) -> String {
        let Some(edit) = self.pick.as_ref().and_then(|p| p.edit) else { return String::new() };
        let mut buf = [0u16; 1024];
        let n = unsafe { GetWindowTextW(edit, &mut buf) }.max(0) as usize;
        String::from_utf16_lossy(&buf[..n]).trim().to_string()
    }

    /// Abrir/Salvar: Salvar usa o nome da caixa (na pasta aberta); Abrir, o arquivo selecionado
    /// (uma pasta selecionada sozinha é aberta).
    fn pick_ok(&mut self) {
        let Some(save) = self.pick.as_ref().map(|p| p.save) else { return };
        if save {
            let name = self.pick_name();
            if name.is_empty() {
                return;
            }
            let typed = Path::new(&name);
            let path = if typed.is_absolute() { typed.to_path_buf() } else { self.folder.join(typed) };
            self.finish(Some(path));
            return;
        }
        // O item do cursor, se selecionado; senão o primeiro selecionado na ordem da vista.
        let Some(pos) = self.focus_pos() else { return };
        let e = self.entry(pos).clone();
        let path = e.path(&self.folder);
        if e.dir {
            self.navigate(path, true);
        } else {
            self.finish(Some(path));
        }
    }

    /// Duplo clique (ou Enter) num arquivo: Abrir escolhe; Salvar põe o nome na caixa.
    fn pick_file(&mut self, path: &Path) {
        let Some(p) = &self.pick else { return };
        match (p.save, p.edit) {
            (true, Some(edit)) => unsafe {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                set_pick_name(edit, &name);
                let _ = SetFocus(Some(edit));
            },
            (true, None) => {}
            (false, _) => self.finish(Some(path.to_path_buf())),
        }
    }

    /// Termina o modo escolher: com um caminho, ele vai para a caixa do nome do diálogo e o
    /// diálogo conclui (o app valida, põe a extensão, confirma substituir); sem, o diálogo é
    /// cancelado. A janela fecha.
    fn finish(&mut self, path: Option<PathBuf>) {
        let Some(p) = self.pick.take() else { return };
        LAST_PICK.with_borrow_mut(|l| *l = Some(self.folder.clone()));
        unsafe {
            if let Some(edit) = p.edit {
                let _ = DestroyWindow(edit);
            }
            match path {
                Some(path) => match dialogs::name_edit(p.dialog) {
                    Some(edit) => {
                        let wide: Vec<u16> = path.as_os_str().encode_wide_vec().into_iter().chain([0]).collect();
                        let _ = SendMessageTimeoutW(edit, WM_SETTEXT, WPARAM(0), LPARAM(wide.as_ptr() as isize), SMTO_ABORTIFHUNG, 2000, None);
                        // IDOK: o diálogo lê a caixa do nome como se o usuário tivesse clicado.
                        let _ = PostMessageW(Some(p.dialog), WM_COMMAND, WPARAM(1), LPARAM(0));
                    }
                    // Sem a caixa do nome: o diálogo do Windows volta para terminar lá.
                    None => dialogs::make_visible(p.dialog),
                },
                None => {
                    let _ = PostMessageW(Some(p.dialog), WM_COMMAND, WPARAM(2), LPARAM(0));
                }
            }
            let _ = RemovePropW(self.hwnd, dialogs::PROP);
            let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    /// Os favoritos do usuário mudaram: refaz essa parte da seção Favoritos.
    fn refresh_favorites(&mut self) {
        let fresh = items::user_favorites();
        let delta = fresh.len() as isize - (self.cloud_from - self.user_from) as isize;
        self.places.splice(self.user_from..self.cloud_from, fresh);
        self.cloud_from = (self.cloud_from as isize + delta) as usize;
        self.drives_from = (self.drives_from as isize + delta) as usize;
        // Os índices de `Hit::Place` andaram.
        self.hot = None;
        self.pressed = None;
        self.redraw();
    }

    /// A pasta já está na seção Favoritos (fixa ou do usuário)?
    fn is_favorite(&self, path: &Path) -> bool {
        self.places[..self.cloud_from].iter().any(|p| items::same_path(&p.path, path))
    }

    /// A pasta é um favorito do usuário (dá para remover)?
    fn is_user_favorite(&self, path: &Path) -> bool {
        self.places[self.user_from..self.cloud_from].iter().any(|p| items::same_path(&p.path, path))
    }

    /// Item do Finder no menu de contexto de `names` (vazio: a pasta aberta). Só pastas:
    /// "Adicionar aos Favoritos" se alguma ainda não está lá; "Remover dos Favoritos" se todas
    /// são favoritos do usuário. Devolve o texto, se adiciona, e as pastas.
    fn favorite_action(&self, names: &[String]) -> Option<(String, bool, Vec<PathBuf>)> {
        let paths: Vec<PathBuf> = if names.is_empty() {
            vec![self.folder.clone()]
        } else {
            let mut out = Vec::new();
            for name in names {
                let e = self.items.iter().find(|e| &e.file == name)?;
                if !e.dir {
                    return None;
                }
                out.push(e.path(&self.folder));
            }
            out
        };
        let fresh: Vec<PathBuf> = paths.iter().filter(|p| !self.is_favorite(p)).cloned().collect();
        if !fresh.is_empty() {
            return Some((tr("Adicionar aos Favoritos"), true, fresh));
        }
        if paths.iter().all(|p| self.is_user_favorite(p)) {
            return Some((tr("Remover dos Favoritos"), false, paths));
        }
        None
    }

    /// Unidades mudaram (pen drive, ISO montada, DVD): refaz a seção Locais.
    fn refresh_drives(&mut self) {
        self.places.truncate(self.drives_from);
        self.places.extend(items::drives());
        // A pasta aberta era de uma unidade que saiu.
        if !self.folder.as_os_str().is_empty() && !self.folder.exists() {
            self.navigate(items::home(), true);
        }
        self.redraw();
    }

    // ---- Caminho no rodapé ------------------------------------------------------------------

    fn start_path_edit(&mut self) {
        self.cancel_rename();
        self.search_focus = false;
        self.path_edit = Some(self.folder.to_string_lossy().into_owned());
        self.path_all = true;
        self.path_bad = false;
    }

    /// Põe `text` no lugar da seleção (ou no fim).
    fn path_insert(&mut self, text: &str) {
        let all = std::mem::take(&mut self.path_all);
        if let Some(edit) = &mut self.path_edit {
            if all {
                edit.clear();
            }
            edit.push_str(text);
        }
        self.path_bad = false;
    }

    fn path_key(&mut self, vk: u16, ctrl: bool) {
        let text = self.path_edit.clone().unwrap_or_default();
        match vk {
            v if v == VK_ESCAPE.0 => self.path_edit = None,
            v if v == VK_RETURN.0 => self.go_typed(&text),
            v if ctrl && v == b'A' as u16 => self.path_all = true,
            v if v == VK_DELETE.0 && self.path_all => self.path_insert(""),
            v if ctrl && v == b'C' as u16 => crate::launcher::copy_text(&text),
            v if ctrl && v == b'X' as u16 => {
                crate::launcher::copy_text(&text);
                self.path_edit = Some(String::new());
                self.path_all = false;
            }
            v if ctrl && v == b'V' as u16 => {
                // Só a primeira linha: colar várias não faz sentido num caminho.
                if let Some(t) = paste_text() {
                    let line = t.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string();
                    self.path_insert(&line);
                }
            }
            _ => {}
        }
    }

    /// Vai para o caminho digitado: pasta abre; arquivo abre a pasta dele com ele selecionado.
    fn go_typed(&mut self, text: &str) {
        // Sem a barra do fim ("Documents\"), senão ela aparece no rodapé.
        let text = expand_env(text.trim().trim_matches('"').trim()).trim_end_matches(['\\', '/']).to_string();
        if text.is_empty() {
            self.path_edit = None;
            return;
        }
        // "C:" sozinho é a pasta atual do processo nessa unidade; o que se quer é a raiz.
        let text = if text.len() == 2 && text.ends_with(':') { format!("{text}\\") } else { text };
        let mut path = PathBuf::from(&text);
        if path.is_relative() {
            path = self.folder.join(path);
        }
        if path.is_dir() {
            self.path_edit = None;
            self.navigate(path, true);
        } else if path.is_file()
            && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        {
            let (parent, name) = (parent.to_path_buf(), name.to_string_lossy().into_owned());
            let same = parent == self.folder;
            self.path_edit = None;
            self.navigate(parent, true);
            self.then_select = Some((name, false));
            if same {
                self.reload();
            }
        } else {
            self.path_bad = true;
            self.path_all = true;
        }
    }

    fn char(&mut self, c: char) {
        if c == ' ' && std::mem::take(&mut self.space_eaten) {
            return;
        }
        if self.path_edit.is_some() {
            if c == '\u{8}' {
                if self.path_all {
                    self.path_insert("");
                } else if let Some(edit) = &mut self.path_edit {
                    edit.pop();
                    self.path_bad = false;
                }
            } else if !c.is_control() && !key_down(VK_CONTROL.0) {
                self.path_insert(&c.to_string());
            }
        } else if self.search_focus {
            if c == '\u{8}' {
                self.search.pop();
            } else if !c.is_control() {
                self.search.push(c);
            }
            self.search_changed();
        } else if !c.is_control() && !key_down(VK_CONTROL.0) {
            self.type_ahead(c);
        }
        self.redraw();
    }
}

/// Troca `%VARIAVEL%` pelo valor e `~` pela pasta do usuário, como no Executar do Windows.
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(a) = rest.find('%') {
        out.push_str(&rest[..a]);
        let after = &rest[a + 1..];
        match after.find('%').filter(|&b| b > 0).and_then(|b| std::env::var(&after[..b]).ok().map(|v| (b, v))) {
            Some((b, v)) => {
                out.push_str(&v);
                rest = &after[b + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    if (out == "~" || out.starts_with("~\\") || out.starts_with("~/"))
        && let Ok(home) = std::env::var("USERPROFILE")
    {
        out = format!("{home}{}", &out[1..]);
    }
    out
}

/// Texto da área de transferência; se forem arquivos copiados, o caminho do primeiro.
fn paste_text() -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    const CF_UNICODETEXT: u32 = 13;
    const CF_HDROP: u32 = 15;
    unsafe {
        OpenClipboard(None).ok()?;
        let mut out = None;
        if let Ok(h) = GetClipboardData(CF_UNICODETEXT) {
            let p = GlobalLock(HGLOBAL(h.0)) as *const u16;
            if !p.is_null() {
                let mut n = 0;
                while *p.add(n) != 0 {
                    n += 1;
                }
                out = Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)));
                let _ = GlobalUnlock(HGLOBAL(h.0));
            }
        } else if let Ok(h) = GetClipboardData(CF_HDROP) {
            let mut buf = [0u16; 1024];
            let n = DragQueryFileW(HDROP(h.0), 0, Some(&mut buf)) as usize;
            if n > 0 {
                out = Some(String::from_utf16_lossy(&buf[..n.min(buf.len())]));
            }
        }
        let _ = CloseClipboard();
        out
    }
}

/// Nome do filho direto de `parent` que leva a `path` (para selecionar ao voltar).
fn child_of(path: &Path, parent: &Path) -> Option<String> {
    let rest = path.strip_prefix(parent).ok()?;
    rest.components().next().map(|c| c.as_os_str().to_string_lossy().into_owned())
}

/// Os favoritos do usuário mudaram: atualiza a barra lateral de todas as janelas abertas.
fn refresh_favorites_everywhere() {
    let wins: Vec<Rc<RefCell<Win>>> = WINS.with(|w| w.borrow().values().cloned().collect());
    for rc in wins {
        if let Ok(mut w) = rc.try_borrow_mut() {
            w.refresh_favorites();
        }
    }
}

/// As etiquetas mudaram: redesenha as janelas do Finder (refazendo o filtro por cor) e as de
/// Informações.
fn tags_changed() {
    let wins: Vec<Rc<RefCell<Win>>> = WINS.with(|w| w.borrow().values().cloned().collect());
    for rc in wins {
        if let Ok(mut w) = rc.try_borrow_mut() {
            if w.tag_filter.is_some() {
                w.rearrange();
            }
            w.redraw();
        }
    }
    info::tags_changed();
}

/// Sem janelas do Finder nem de Informações abertas, o processo termina.
fn quit_if_idle() {
    if WINS.with(|w| w.borrow().is_empty()) && info::count() == 0 {
        unsafe { PostQuitMessage(0) };
    }
}

/// Executa o que precisa da janela solta (menus, diálogos e arrastar rodam laços próprios).
fn run(hwnd: HWND, cmd: Cmd) {
    let Some(folder) = with_win(hwnd, |w| w.folder.clone()) else { return };
    match cmd {
        Cmd::Menu(names, pt, extended) => {
            let (tabs, fav, scale) = with_win(hwnd, |w| (w.tabs_action(&names), w.favorite_action(&names), w.scale)).unwrap_or((None, None, 1.0));
            // Topo do menu, a parte do Finder, nesta ordem: "Abrir em nova aba" (só pastas, fora
            // do modo escolher), Obter Informações, Etiquetas (sete cores, só com itens
            // selecionados) e o favorito (o último). Os índices de `Extra` seguem essa ordem.
            let paths: Vec<PathBuf> = names.iter().map(|n| folder.join(n)).collect();
            let tag_menu = (!paths.is_empty()).then(|| tags::Submenu::new(&paths, scale));
            let mut top: Vec<shell::Top> = tabs.iter().map(|t| shell::Top::Item(t.0.clone())).collect();
            let info_at = top.len();
            top.push(shell::Top::Item(tr("Obter Informações")));
            top.extend(tag_menu.as_ref().map(|t| t.top()));
            top.extend(fav.as_ref().map(|f| shell::Top::Item(f.0.clone())));
            let colors = if tag_menu.is_some() { tags::COLORS.len() } else { 0 };
            match shell::show_menu(hwnd, &folder, &names, pt, extended, &top) {
                shell::MenuResult::Rename => {
                    with_win(hwnd, |w| w.start_rename());
                }
                shell::MenuResult::Extra(0) if tabs.is_some() => {
                    let paths = tabs.map(|t| t.1).unwrap_or_default();
                    with_win(hwnd, |w| paths.into_iter().for_each(|p| w.add_tab(p, false)));
                }
                shell::MenuResult::Extra(i) if i == info_at => info::open(hwnd, &folder, &names),
                shell::MenuResult::Extra(i) if i > info_at && i <= info_at + colors => {
                    if let Err(e) = tags::toggle(&paths, (i - info_at - 1) as u8) {
                        tags::set_notice(hwnd, e);
                    }
                    tags_changed();
                }
                shell::MenuResult::Extra(_) => {
                    if let Some((_, add, paths)) = fav {
                        if add {
                            items::add_favorites(&paths);
                        } else {
                            items::remove_favorites(&paths);
                        }
                        refresh_favorites_everywhere();
                    }
                }
                shell::MenuResult::None => {}
            }
        }
        Cmd::PlaceMenu(i, pt) => {
            let Some(path) = with_win(hwnd, |w| w.places.get(i).map(|p| p.path.clone())).flatten() else { return };
            if shell::simple_menu(hwnd, &[tr("Remover dos Favoritos")], pt) == Some(0) {
                items::remove_favorites(&[path]);
                refresh_favorites_everywhere();
            }
        }
        Cmd::Open(path) => shell::open(hwnd, &path),
        Cmd::Verb(verb, names, shift) => shell::run_verb(hwnd, &folder, &names, verb, shift),
        Cmd::DragOut(names) => shell::drag_out(hwnd, &folder, &names),
        Cmd::Rename(old, new) => {
            if let Some(name) = shell::rename(hwnd, &folder, &old, &new) {
                with_win(hwnd, |w| {
                    if w.found.is_some() {
                        w.renamed(&old, &name);
                    } else {
                        w.then_select = Some((name, false));
                        w.reload();
                    }
                });
            }
        }
        Cmd::NewWindow(path) => {
            open_window(&path, false, Some(hwnd));
        }
        Cmd::Detach(i, under_mouse) => {
            let Some(tab) = with_win(hwnd, |w| w.take_tab(i)).flatten() else { return };
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            create_window(tab, Some(hwnd), under_mouse.then_some(pt));
            return;
        }
        Cmd::PathMenu(pt) => {
            let Some(chain) = with_win(hwnd, |w| w.ancestors()) else { return };
            let px = with_win(hwnd, |w| (16.0 * w.scale).round() as u32).unwrap_or(16);
            if let Some(i) = shell::folder_menu(hwnd, &chain, px, pt) {
                let new_tab = key_down(VK_CONTROL.0);
                let path = chain[i].1.clone();
                with_win(hwnd, |w| w.go_to(path, new_tab));
            }
        }
        Cmd::TabMenu(i, pt) => {
            let labels = [tr("Fechar aba"), tr("Fechar outras abas"), tr("Mover aba para nova janela")];
            match shell::simple_menu(hwnd, &labels, pt) {
                Some(0) => {
                    if let Some(c) = with_win(hwnd, |w| w.close_tab(i)).flatten() {
                        run(hwnd, c);
                    }
                }
                Some(1) => {
                    with_win(hwnd, |w| w.close_other_tabs(i));
                }
                Some(2) => run(hwnd, Cmd::Detach(i, false)),
                _ => {}
            }
        }
        Cmd::Info(names) => info::open(hwnd, &folder, &names),
        Cmd::Trash => unsafe {
            let _ = windows::Win32::UI::Shell::ShellExecuteW(
                Some(hwnd),
                w!("open"),
                w!("shell:RecycleBinFolder"),
                None,
                None,
                SW_SHOWNORMAL,
            );
        },
        Cmd::SysCommand(sc) => unsafe {
            let _ = PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(sc as usize), LPARAM(0));
        },
    }
    with_win(hwnd, |w| w.redraw());
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, parent: usize) -> LRESULT {
    unsafe {
        let parent = HWND(parent as *mut c_void);
        match msg {
            WM_GETDLGCODE => return LRESULT(DLGC_WANTALLKEYS as isize),
            WM_KEYDOWN if wp.0 as u16 == VK_RETURN.0 => {
                let _ = PostMessageW(Some(parent), WM_RENAME_END, WPARAM(1), LPARAM(0));
                return LRESULT(0);
            }
            WM_KEYDOWN if wp.0 as u16 == VK_ESCAPE.0 => {
                let _ = PostMessageW(Some(parent), WM_RENAME_END, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }
            // Sem o "bip" do Enter e do Esc.
            WM_CHAR if wp.0 == 13 || wp.0 == 27 => return LRESULT(0),
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

/// Põe `name` na caixa do nome com o nome sem a extensão selecionado e o cursor no começo
/// (com nome comprido, o começo fica à vista).
fn set_pick_name(edit: HWND, name: &str) {
    let stem = Path::new(name).file_stem().map_or(0, |s| s.to_string_lossy().encode_utf16().count());
    unsafe {
        let _ = SetWindowTextW(edit, &HSTRING::from(name));
        // Âncora no fim do nome, ponta ativa (o cursor) no começo.
        SendMessageW(edit, EM_SETSEL, Some(WPARAM(stem)), Some(LPARAM(0)));
        const EM_SCROLLCARET: u32 = 0x00B7;
        SendMessageW(edit, EM_SCROLLCARET, None, None);
    }
}

unsafe extern "system" fn pick_edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, parent: usize) -> LRESULT {
    unsafe {
        let parent = HWND(parent as *mut c_void);
        match msg {
            WM_GETDLGCODE => return LRESULT(DLGC_WANTALLKEYS as isize),
            WM_KEYDOWN if wp.0 as u16 == VK_RETURN.0 => {
                let _ = PostMessageW(Some(parent), WM_PICK_OK, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }
            WM_KEYDOWN if wp.0 as u16 == VK_ESCAPE.0 => {
                let _ = PostMessageW(Some(parent), WM_PICK_CANCEL, WPARAM(0), LPARAM(0));
                return LRESULT(0);
            }
            WM_CHAR if wp.0 == 13 || wp.0 == 27 => return LRESULT(0),
            _ => {}
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

/// Abre uma janela do Finder em modo escolher para o diálogo do pedido.
fn open_picker(req: PickReq) -> Option<HWND> {
    let dialog = HWND(req.dialog as *mut c_void);
    if !unsafe { IsWindow(Some(dialog)) }.as_bool() {
        return None;
    }
    let folder = LAST_PICK.with_borrow(|l| l.clone()).filter(|p| p.is_dir()).unwrap_or_else(items::home);
    let hwnd = open_window(&folder, false, None)?;
    let title = if req.title.trim().is_empty() { tr(if req.save { "Salvar" } else { "Abrir" }) } else { req.title.clone() };
    unsafe {
        let _ = SetPropW(hwnd, dialogs::PROP, Some(windows::Win32::Foundation::HANDLE(dialog.0)));
        let _ = SetWindowTextW(hwnd, &HSTRING::from(title.as_str()));
    }
    with_win(hwnd, |w| {
        w.pick = Some(Pick { dialog, save: req.save, title, edit: None, follow: None });
        if req.save {
            w.create_pick_edit(&req.name);
        }
        w.clamp_scroll();
        w.redraw();
    });
    bring_front(hwnd);
    Some(hwnd)
}

/// Traz a janela para a frente mesmo com outro app em foco (o do diálogo).
fn bring_front(hwnd: HWND) {
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    unsafe {
        let fg = GetForegroundWindow();
        if fg == hwnd {
            return;
        }
        let me = GetCurrentThreadId();
        let other = GetWindowThreadProcessId(fg, None);
        let attached = other != 0 && other != me && AttachThreadInput(me, other, true).as_bool();
        let _ = SetForegroundWindow(hwnd);
        let _ = BringWindowToTop(hwnd);
        if attached {
            let _ = AttachThreadInput(me, other, false);
        }
        if GetForegroundWindow() != hwnd {
            SwitchToThisWindow(hwnd, true);
        }
    }
}

/// Espessura da borda de redimensionar (lados e topo).
fn frame(hwnd: HWND) -> i32 {
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if let Some(r) = shell::menu_msg(msg, wp, lp) {
            return r;
        }
        match msg {
            // Sem barra de título: a área cliente sobe até o topo. Maximizada, desconta a borda
            // que fica para fora da tela.
            WM_NCCALCSIZE if wp.0 != 0 => {
                let params = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                let top = params.rgrc[0].top;
                let r = DefWindowProcW(hwnd, msg, wp, lp);
                params.rgrc[0].top = top;
                if IsZoomed(hwnd).as_bool() {
                    params.rgrc[0].top += frame(hwnd);
                }
                r
            }
            WM_NCHITTEST => {
                let r = DefWindowProcW(hwnd, msg, wp, lp);
                if r.0 as u32 != HTCLIENT {
                    return r;
                }
                let mut pt = POINT { x: (lp.0 & 0xffff) as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as i16 as i32 };
                let _ = ScreenToClient(hwnd, &mut pt);
                let (x, y) = (pt.x as f32, pt.y as f32);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                if !IsZoomed(hwnd).as_bool() && pt.y < frame(hwnd) {
                    let corner = frame(hwnd) * 2;
                    return LRESULT(if pt.x < corner {
                        HTTOPLEFT
                    } else if pt.x > rc.right - corner {
                        HTTOPRIGHT
                    } else {
                        HTTOP
                    } as isize);
                }
                let caption = with_win(hwnd, |w| y < BAR * w.scale && w.zone_at(x, y).is_none()).unwrap_or(false);
                LRESULT(if caption { HTCAPTION } else { HTCLIENT } as isize)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc: HDC = BeginPaint(hwnd, &mut ps);
                with_win(hwnd, |w| {
                    if let Some(b) = &w.buf {
                        let _ = BitBlt(hdc, 0, 0, b.w, b.h, Some(b.memdc), 0, 0, SRCCOPY);
                    }
                });
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            // Seta de redimensionar sobre as divisórias das colunas (e durante o arrasto).
            WM_SETCURSOR if (lp.0 & 0xffff) as u32 == HTCLIENT => {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let _ = ScreenToClient(hwnd, &mut pt);
                let edge = with_win(hwnd, |w| w.col_drag.is_some() || matches!(w.zone_at(pt.x as f32, pt.y as f32), Some(Hit::ColEdge(_)))).unwrap_or(false);
                if edge {
                    SetCursor(LoadCursorW(None, IDC_SIZEWE).ok());
                    return LRESULT(1);
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_SIZE => {
                with_win(hwnd, |w| {
                    w.cancel_rename();
                    w.clamp_scroll();
                    w.redraw();
                });
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(lp.0 as *mut MINMAXINFO);
                let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
                info.ptMinTrackSize = POINT { x: (MIN_W * s) as i32, y: (MIN_H * s) as i32 };
                LRESULT(0)
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                with_win(hwnd, |w| {
                    w.scale = (wp.0 & 0xffff) as f32 / 96.0;
                    if let Ok(t) = Text::new(w.scale) {
                        w.text = t;
                    }
                    if let Some(f) = w.edit_font.take() {
                        let _ = DeleteObject(HGDIOBJ(f.0));
                    }
                    w.cancel_rename();
                });
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                apply_theme(hwnd);
                LRESULT(0)
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED | WM_DWMCOLORIZATIONCOLORCHANGED => {
                apply_theme(hwnd);
                with_win(hwnd, |w| w.redraw());
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_ACTIVATE => {
                if (wp.0 & 0xffff) != 0 {
                    FRONT.set(hwnd.0 as isize);
                }
                let edit = with_win(hwnd, |w| {
                    w.active = (wp.0 & 0xffff) != 0;
                    w.redraw();
                    w.pick.as_ref().and_then(|p| p.edit).filter(|_| w.active)
                })
                .flatten();
                let r = DefWindowProcW(hwnd, msg, wp, lp);
                // Modo escolher (Salvar): o foco volta para a caixa do nome.
                if let Some(edit) = edit {
                    let _ = SetFocus(Some(edit));
                }
                r
            }
            WM_MOUSEMOVE => {
                let (x, y) = lparam_xy(lp);
                let cmd = with_win(hwnd, |w| {
                    if !w.tracking {
                        w.tracking = true;
                        let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    w.mouse_move(x, y)
                })
                .flatten();
                if let Some(c) = cmd {
                    run(hwnd, c);
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with_win(hwnd, |w| {
                    w.tracking = false;
                    w.tip = false;
                    let _ = KillTimer(Some(hwnd), TIMER_TIP);
                    if w.hot.take().is_some() || std::mem::take(&mut w.lights_hot) {
                        w.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_xy(lp);
                // Clique na janela (fora da caixa do nome): as teclas voltam para a lista.
                let _ = SetFocus(Some(hwnd));
                if let Some(c) = with_win(hwnd, |w| w.mouse_down(x, y)).flatten() {
                    run(hwnd, c);
                }
                with_win(hwnd, |w| w.pick_follow());
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                let (x, y) = lparam_xy(lp);
                let cmd = with_win(hwnd, |w| {
                    w.press_item = None;
                    if w.zone_at(x, y).is_some() {
                        return w.mouse_down(x, y);
                    }
                    w.item_at(x, y).and_then(|p| w.open_pos(p))
                })
                .flatten();
                if let Some(c) = cmd {
                    run(hwnd, c);
                }
                with_win(hwnd, |w| w.redraw());
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_xy(lp);
                if let Some(c) = with_win(hwnd, |w| w.mouse_up(x, y)).flatten() {
                    run(hwnd, c);
                }
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                let (x, y) = lparam_xy(lp);
                with_win(hwnd, |w| {
                    w.cancel_rename();
                    w.search_focus = false;
                    w.path_edit = None;
                    if let Some(pos) = w.item_at(x, y) {
                        let file = w.entry(pos).file.clone();
                        if !w.sel.contains(&file) {
                            w.sel = HashSet::from([file.clone()]);
                            w.anchor = Some(file.clone());
                        }
                        w.cursor = Some(file);
                    } else if y >= w.geo().top && x >= SIDE * w.scale && w.mode != Mode::Gallery {
                        w.sel.clear();
                    }
                    w.redraw();
                });
                LRESULT(0)
            }
            WM_CONTEXTMENU => {
                let cmd = with_win(hwnd, |w| {
                    let g = w.geo();
                    let mut pt = POINT { x: (lp.0 & 0xffff) as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as i16 as i32 };
                    if lp.0 == -1 {
                        // Tecla de menu: no item com o foco, ou no canto do conteúdo.
                        let r = w.cursor.as_deref().and_then(|c| w.pos_of(c)).map(|p| w.item_rect(&g, p));
                        let (x, y) = r.map(|r| (r[0] + 24.0 * g.s, r[1] + r[3] / 2.0)).unwrap_or((g.cx + 20.0, g.first + 20.0));
                        pt = POINT { x: x as i32, y: y as i32 };
                        let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt);
                    } else {
                        let mut c = pt;
                        let _ = ScreenToClient(hwnd, &mut c);
                        // Na barra lateral: só os favoritos do usuário têm menu.
                        match w.zone_at(c.x as f32, c.y as f32) {
                            Some(Hit::Place(i)) => return (w.user_from..w.cloud_from).contains(&i).then_some(Cmd::PlaceMenu(i, pt)),
                            Some(Hit::Tab(i) | Hit::TabClose(i)) => return Some(Cmd::TabMenu(i, pt)),
                            _ => {}
                        }
                        if (c.x as f32) < g.cx || (c.y as f32) < g.top || (c.y as f32) >= g.bottom {
                            return None;
                        }
                    }
                    Some(Cmd::Menu(w.selected(), pt, key_down(VK_SHIFT.0)))
                })
                .flatten();
                if let Some(c) = cmd {
                    run(hwnd, c);
                }
                LRESULT(0)
            }
            WM_MBUTTONUP => {
                let (x, y) = lparam_xy(lp);
                if let Some(c) = with_win(hwnd, |w| w.middle_click(x, y)).flatten() {
                    run(hwnd, c);
                }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
                with_win(hwnd, |w| {
                    w.cancel_rename();
                    // Na Galeria a roda rola a faixa na horizontal, uma miniatura por dente.
                    let step = match w.mode {
                        Mode::List => ROW * 3.0,
                        Mode::Icons => CELL_H * 0.6,
                        Mode::Gallery => GAL_CELL,
                    } * w.scale;
                    w.scroll -= delta * step;
                    w.clamp_scroll();
                    w.redraw();
                });
                LRESULT(0)
            }
            // Roda horizontal (touchpad): só a faixa da Galeria anda de lado.
            WM_MOUSEHWHEEL => {
                let delta = ((wp.0 >> 16) & 0xffff) as i16 as f32 / 120.0;
                with_win(hwnd, |w| {
                    if w.mode == Mode::Gallery {
                        w.scroll += delta * GAL_CELL * w.scale;
                        w.clamp_scroll();
                        w.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let repeat = (lp.0 >> 30) & 1 == 1;
                if let Some(c) = with_win(hwnd, |w| w.key(wp.0 as u16, repeat)).flatten() {
                    run(hwnd, c);
                }
                with_win(hwnd, |w| w.pick_follow());
                LRESULT(0)
            }
            WM_SYSKEYDOWN => {
                let vk = wp.0 as u16;
                if key_down(VK_MENU.0) && [VK_LEFT.0, VK_RIGHT.0, VK_UP.0].contains(&vk) {
                    with_win(hwnd, |w| {
                        match vk {
                            v if v == VK_LEFT.0 => w.go_back(),
                            v if v == VK_RIGHT.0 => w.go_forward(),
                            _ => w.go_up(),
                        }
                        w.redraw();
                    });
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_CHAR => {
                if let Some(c) = char::from_u32(wp.0 as u32) {
                    with_win(hwnd, |w| w.char(c));
                }
                LRESULT(0)
            }
            WM_TIMER => {
                let _ = KillTimer(Some(hwnd), wp.0);
                with_win(hwnd, |w| {
                    if wp.0 == TIMER_CHANGED {
                        w.reload();
                    } else if wp.0 == TIMER_SEARCH {
                        if w.search_due {
                            w.start_search();
                        }
                    } else if wp.0 == TIMER_TIP {
                        w.tip = w.hot == Some(Hit::Up);
                        w.redraw();
                    } else {
                        w.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_LISTED => {
                let payload = Box::from_raw(lp.0 as *mut (PathBuf, Result<Vec<Entry>, u32>, Option<u64>));
                let (folder, result, free) = *payload;
                with_win(hwnd, |w| w.listed(wp.0 as u64, folder, result, free));
                LRESULT(0)
            }
            WM_ICON => {
                let done = Box::from_raw(lp.0 as *mut IconDone);
                let IconDone { key, pixmap } = *done;
                PENDING.with_borrow_mut(|p| p.remove(&key));
                if key.want == shell::Want::Large {
                    LARGE.with_borrow_mut(|b| {
                        if b.len() >= 3 {
                            b.remove(0);
                        }
                        b.push((key, pixmap.map(Rc::new)));
                    });
                    SetTimer(Some(hwnd), TIMER_ICONS, 30, None);
                    return LRESULT(0);
                }
                ICONS.with_borrow_mut(|c| {
                    // Teto para a memória não crescer ao passear por muitas pastas
                    // (~35 MB no pior caso); uma tela mostra bem menos que isso.
                    if c.len() > 1000 {
                        c.clear();
                    }
                    c.insert(key, pixmap);
                });
                // Junta várias respostas num redesenho só.
                SetTimer(Some(hwnd), TIMER_ICONS, 30, None);
                LRESULT(0)
            }
            WM_CHANGED => {
                SetTimer(Some(hwnd), TIMER_CHANGED, 300, None);
                LRESULT(0)
            }
            WM_FOUND => {
                let batch = Box::from_raw(lp.0 as *mut search::Batch);
                with_win(hwnd, |w| w.found_batch(*batch));
                LRESULT(0)
            }
            WM_DIMS => {
                let done = Box::from_raw(lp.0 as *mut (PathBuf, Option<(u32, u32)>));
                let (path, dims) = *done;
                with_win(hwnd, |w| {
                    if let Some((p, d)) = &mut w.dims
                        && *p == path
                    {
                        *d = dims;
                        w.redraw();
                    }
                });
                LRESULT(0)
            }
            WM_DEVICECHANGE => {
                // Chegou ou saiu um volume (DBT_DEVICEARRIVAL / DBT_DEVICEREMOVECOMPLETE).
                if matches!(wp.0, 0x8000 | 0x8004) {
                    with_win(hwnd, |w| w.refresh_drives());
                }
                LRESULT(1)
            }
            WM_TAGS => {
                tags::scanned(lp);
                with_win(hwnd, |w| {
                    if w.tag_filter.is_some() {
                        w.rearrange();
                    }
                    w.redraw();
                });
                LRESULT(0)
            }
            WM_PICK_OK => {
                with_win(hwnd, |w| w.pick_ok());
                LRESULT(0)
            }
            WM_PICK_CANCEL => {
                with_win(hwnd, |w| w.finish(None));
                LRESULT(0)
            }
            // Fechar a janela no modo escolher é cancelar o diálogo.
            WM_CLOSE => {
                with_win(hwnd, |w| w.finish(None));
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            WM_RENAME_END => {
                if let Some((old, new)) = with_win(hwnd, |w| w.end_rename(wp.0 == 1)).flatten() {
                    run(hwnd, Cmd::Rename(old, new));
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                // A caixa do nome perdeu o foco: vale o que foi digitado.
                const EN_KILLFOCUS: usize = 0x0200;
                if wp.0 & 0xffff == EDIT_ID && (wp.0 >> 16) & 0xffff == EN_KILLFOCUS {
                    let _ = PostMessageW(Some(hwnd), WM_RENAME_END, WPARAM(1), LPARAM(0));
                }
                LRESULT(0)
            }
            WM_CTLCOLOREDIT => {
                if crate::light_theme() {
                    return DefWindowProcW(hwnd, msg, wp, lp);
                }
                let hdc = HDC(wp.0 as *mut c_void);
                SetTextColor(hdc, COLORREF(0x00F0F0F0));
                SetBkColor(hdc, COLORREF(0x00302D2D));
                let brush = EDIT_BRUSH.with_borrow_mut(|b| *b.get_or_insert_with(|| CreateSolidBrush(COLORREF(0x00302D2D))));
                LRESULT(brush.0 as isize)
            }
            WM_DESTROY => {
                shell::cancel_icons(hwnd);
                tags::forget(hwnd);
                let _ = RemovePropW(hwnd, dialogs::PROP);
                let rc = WINS.with(|w| w.borrow_mut().remove(&(hwnd.0 as isize)));
                if let Some(rc) = rc
                    && let Ok(mut w) = rc.try_borrow_mut()
                {
                    shell::unwatch(w.watch);
                    if let Some(f) = w.edit_font.take() {
                        let _ = DeleteObject(HGDIOBJ(f.0));
                    }
                }
                quit_if_idle();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
