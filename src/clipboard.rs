//! Histórico da área de transferência: as últimas 20 cópias (texto ou arquivos), num painel
//! aberto pelo módulo da barra do topo. Clicar numa entrada a põe de volta na área de
//! transferência, pronta para colar.
//!
//! - Uma janela só de mensagens (`HWND_MESSAGE`) recebe `WM_CLIPBOARDUPDATE`. Com o módulo
//!   desligado, ela nem existe e nada é lido.
//! - Não guarda o que o programa pede para não guardar (gerenciadores de senha):
//!   `ExcludeClipboardContentFromMonitorProcessing` ou `CanIncludeInClipboardHistory` = 0.
//! - Texto até 20 000 caracteres; arquivos, até 200 caminhos. Uma cópia repetida sobe ao topo.
//! - Se outro programa está com a área de transferência aberta, tenta de novo a cada 120 ms,
//!   até 20 vezes.
//! - Fica em `%APPDATA%\ArcDockWin\clipboard.dat`, cifrado com DPAPI (só o mesmo usuário do
//!   Windows consegue ler). Gravado numa thread, num arquivo temporário trocado pelo final.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HLOCAL, HWND, LPARAM, LRESULT, LocalFree, WPARAM};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardOwner,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, RemoveClipboardFormatListener,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_DOWN, VK_UP};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_MESSAGE, KillTimer, RegisterClassW, SetTimer,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLIPBOARDUPDATE, WM_TIMER, WNDCLASSW,
};
use windows::core::w;

use crate::panel::{self, Event, Item, PanelContent, Widget};

/// Chave do painel (o segundo clique no módulo fecha).
pub const KEY: &str = "clipboard";
/// Glifo do módulo na barra (prancheta).
pub const GLYPH: u16 = 0xE77F;

const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const MAX_ENTRIES: usize = 20;
const MAX_CHARS: usize = 20_000;
const MAX_FILES: u32 = 200;
/// Arquivo maior que isso não é lido (corrompido ou de outra coisa).
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const TIMER_RETRY: usize = 1;
const RETRY_MS: u32 = 120;
const RETRIES_MAX: u32 = 20;

#[derive(Clone, PartialEq)]
enum Data {
    Text(String),
    Files(Vec<String>),
}

struct Entry {
    data: Data,
    /// Quando foi copiada (segundos desde 1970).
    at: u64,
}

thread_local! {
    /// Da mais nova para a mais antiga.
    static HISTORY: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
    static LOADED: Cell<bool> = const { Cell::new(false) };
    /// Janela que escuta a área de transferência (0 = desligado).
    static WINDOW: Cell<isize> = const { Cell::new(0) };
    static RETRIES: Cell<u32> = const { Cell::new(0) };
}

/// Liga ou desliga o histórico (o módulo da barra apareceu ou sumiu).
pub fn set_enabled(on: bool) {
    let current = WINDOW.get();
    if on == (current != 0) {
        return;
    }
    unsafe {
        if !on {
            let hwnd = HWND(current as _);
            let _ = RemoveClipboardFormatListener(hwnd);
            let _ = DestroyWindow(hwnd);
            WINDOW.set(0);
            return;
        }
        if !LOADED.replace(true) {
            let list = load();
            HISTORY.with_borrow_mut(|h| *h = list);
        }
        let Ok(module) = GetModuleHandleW(None) else { return };
        let class = w!("ArcDockWinClipboard");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: module.into(), lpszClassName: class, ..Default::default() };
        // Falha a partir da segunda vez (classe já existe): tudo bem.
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(module.into()),
            None,
        ) else {
            return;
        };
        if AddClipboardFormatListener(hwnd).is_err() {
            let _ = DestroyWindow(hwnd);
            return;
        }
        WINDOW.set(hwnd.0 as isize);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            RETRIES.set(0);
            capture(hwnd);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_RETRY => {
            capture(hwnd);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Lê a cópia nova e põe no topo do histórico.
fn capture(hwnd: HWND) {
    unsafe {
        // Cópia nossa (entrada recolocada pelo painel): já foi para o topo.
        if GetClipboardOwner().is_ok_and(|owner| owner == hwnd) {
            let _ = KillTimer(Some(hwnd), TIMER_RETRY);
            return;
        }
        if OpenClipboard(Some(hwnd)).is_err() {
            let n = RETRIES.get() + 1;
            RETRIES.set(n);
            if n <= RETRIES_MAX {
                SetTimer(Some(hwnd), TIMER_RETRY, RETRY_MS, None);
            } else {
                let _ = KillTimer(Some(hwnd), TIMER_RETRY);
            }
            return;
        }
        let _ = KillTimer(Some(hwnd), TIMER_RETRY);
        let data = read();
        let _ = CloseClipboard();
        if let Some(data) = data {
            push(data);
        }
    }
}

/// O que está na área de transferência (já aberta), se é para guardar.
unsafe fn read() -> Option<Data> {
    unsafe {
        let exclude = RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing"));
        if exclude != 0 && IsClipboardFormatAvailable(exclude).is_ok() {
            return None;
        }
        // DWORD 0 = o programa pede para não entrar no histórico.
        let can = RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory"));
        if can != 0
            && let Ok(h) = GetClipboardData(can)
        {
            let mem = HGLOBAL(h.0);
            let p = GlobalLock(mem) as *const u32;
            if !p.is_null() {
                let allowed = GlobalSize(mem) < 4 || p.read_unaligned() != 0;
                let _ = GlobalUnlock(mem);
                if !allowed {
                    return None;
                }
            }
        }
        if IsClipboardFormatAvailable(CF_HDROP).is_ok() {
            let drop = HDROP(GetClipboardData(CF_HDROP).ok()?.0);
            let n = DragQueryFileW(drop, u32::MAX, None).min(MAX_FILES);
            let files: Vec<String> = (0..n)
                .filter_map(|i| {
                    let len = DragQueryFileW(drop, i, None) as usize;
                    let mut buf = vec![0u16; len + 1];
                    let got = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                    (got > 0).then(|| String::from_utf16_lossy(&buf[..got]))
                })
                .collect();
            return (!files.is_empty()).then_some(Data::Files(files));
        }
        let mem = HGLOBAL(GetClipboardData(CF_UNICODETEXT).ok()?.0);
        let p = GlobalLock(mem) as *const u16;
        if p.is_null() {
            return None;
        }
        let max = GlobalSize(mem) / 2;
        let mut n = 0;
        while n < max && *p.add(n) != 0 {
            n += 1;
        }
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        let _ = GlobalUnlock(mem);
        if text.trim().is_empty() {
            return None;
        }
        Some(Data::Text(match text.char_indices().nth(MAX_CHARS) {
            Some((cut, _)) => text[..cut].to_string(),
            None => text,
        }))
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Põe no topo (tirando a repetida), guarda e atualiza o painel aberto.
fn push(data: Data) {
    HISTORY.with_borrow_mut(|h| {
        h.retain(|e| e.data != data);
        h.insert(0, Entry { data, at: now() });
        h.truncate(MAX_ENTRIES);
    });
    changed();
}

fn changed() {
    save();
    if panel::is_open(KEY) {
        panel::refresh();
    }
}

/// Recoloca a entrada `i` na área de transferência e a leva para o topo.
fn restore(i: usize) {
    let Some(entry) = HISTORY.with_borrow_mut(|h| (i < h.len()).then(|| h.remove(i))) else { return };
    put(&entry.data);
    HISTORY.with_borrow_mut(|h| h.insert(0, Entry { data: entry.data, at: now() }));
    changed();
}

fn clear() {
    HISTORY.with_borrow_mut(Vec::clear);
    changed();
}

/// Grava `data` na área de transferência, em nome da janela do histórico (assim a cópia não
/// volta como entrada nova).
fn put(data: &Data) {
    let (format, bytes) = match data {
        Data::Text(t) => (CF_UNICODETEXT, wide_bytes(t.encode_utf16().chain([0]))),
        Data::Files(files) => {
            // DROPFILES: deslocamento da lista (20), ponto (0, 0), fNC = 0, fWide = 1; depois os
            // caminhos, cada um terminado em 0, e um 0 a mais no fim.
            let mut b = Vec::with_capacity(20);
            b.extend_from_slice(&20u32.to_le_bytes());
            b.extend_from_slice(&[0; 12]);
            b.extend_from_slice(&1u32.to_le_bytes());
            let list = files.iter().flat_map(|f| f.encode_utf16().chain([0])).chain([0]);
            b.extend(wide_bytes(list));
            (CF_HDROP, b)
        }
    };
    unsafe {
        let owner = HWND(WINDOW.get() as _);
        if OpenClipboard((!owner.is_invalid()).then_some(owner)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, bytes.len()) {
            let p = GlobalLock(mem) as *mut u8;
            if p.is_null() {
                let _ = GlobalFree(Some(mem));
            } else {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
                let _ = GlobalUnlock(mem);
                // Com sucesso, a memória passa a ser do Windows.
                if SetClipboardData(format, Some(HANDLE(mem.0))).is_err() {
                    let _ = GlobalFree(Some(mem));
                }
            }
        }
        let _ = CloseClipboard();
    }
}

fn wide_bytes(units: impl Iterator<Item = u16>) -> Vec<u8> {
    units.flat_map(u16::to_le_bytes).collect()
}

// --- Arquivo ---------------------------------------------------------------------------------

fn path() -> PathBuf {
    crate::apps::config_path().with_file_name("clipboard.dat")
}

/// Versão do formato no começo do arquivo (antes de cifrar).
const MAGIC: &[u8] = b"ADWCLIP1";

static SAVE_GEN: AtomicU64 = AtomicU64::new(0);
static SAVE_LOCK: Mutex<()> = Mutex::new(());

/// Grava o histórico numa thread. Só a gravação mais recente vale; sem entradas, apaga o arquivo.
fn save() {
    let bytes = HISTORY.with_borrow(|h| (!h.is_empty()).then(|| encode(h)));
    let generation = SAVE_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    std::thread::spawn(move || {
        let _guard = SAVE_LOCK.lock();
        if SAVE_GEN.load(Ordering::Relaxed) != generation {
            return;
        }
        let file = path();
        let Some(bytes) = bytes else {
            let _ = std::fs::remove_file(&file);
            return;
        };
        let Some(sealed) = protect(&bytes) else { return };
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = file.with_extension("dat.tmp");
        // `rename` troca o arquivo de uma vez (MoveFileEx com substituição).
        if std::fs::write(&tmp, sealed).is_ok() && std::fs::rename(&tmp, &file).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    });
}

fn load() -> Vec<Entry> {
    let file = path();
    if std::fs::metadata(&file).map_or(true, |m| m.len() > MAX_FILE_BYTES) {
        return Vec::new();
    }
    std::fs::read(&file).ok().and_then(|b| unprotect(&b)).and_then(|b| decode(&b)).unwrap_or_default()
}

fn encode(list: &[Entry]) -> Vec<u8> {
    let mut b = MAGIC.to_vec();
    let put_str = |b: &mut Vec<u8>, s: &str| {
        b.extend_from_slice(&(s.len() as u32).to_le_bytes());
        b.extend_from_slice(s.as_bytes());
    };
    b.extend_from_slice(&(list.len() as u32).to_le_bytes());
    for e in list {
        b.extend_from_slice(&e.at.to_le_bytes());
        match &e.data {
            Data::Text(t) => {
                b.push(0);
                put_str(&mut b, t);
            }
            Data::Files(files) => {
                b.push(1);
                b.extend_from_slice(&(files.len() as u32).to_le_bytes());
                files.iter().for_each(|f| put_str(&mut b, f));
            }
        }
    }
    b
}

fn decode(b: &[u8]) -> Option<Vec<Entry>> {
    let mut rest = b.strip_prefix(MAGIC)?;
    let mut take = |n: usize| -> Option<&[u8]> {
        let (head, tail) = rest.split_at_checked(n)?;
        rest = tail;
        Some(head)
    };
    let u32_at = |s: &[u8]| u32::from_le_bytes(s.try_into().unwrap_or_default());
    let count = u32_at(take(4)?) as usize;
    let mut list = Vec::new();
    for _ in 0..count.min(MAX_ENTRIES) {
        let at = u64::from_le_bytes(take(8)?.try_into().ok()?);
        let kind = take(1)?[0];
        let n = if kind == 1 { u32_at(take(4)?) as usize } else { 1 };
        let mut strs = Vec::new();
        for _ in 0..n.min(MAX_FILES as usize) {
            let len = u32_at(take(4)?) as usize;
            strs.push(String::from_utf8(take(len)?.to_vec()).ok()?);
        }
        let data = match kind {
            0 => Data::Text(strs.pop()?),
            1 => Data::Files(strs),
            _ => return None,
        };
        list.push(Entry { data, at });
    }
    Some(list)
}

fn protect(data: &[u8]) -> Option<Vec<u8>> {
    dpapi(data, true)
}

fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    dpapi(data, false)
}

/// Cifra (ou decifra) com a chave do usuário do Windows.
fn dpapi(data: &[u8], seal: bool) -> Option<Vec<u8>> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB::default();
        let ok = if seal {
            CryptProtectData(&input, w!("ArcDockWin"), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        ok.ok()?;
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Some(v)
    }
}

// --- Painel ----------------------------------------------------------------------------------

/// Linhas visíveis (o resto rola).
const VISIBLE: usize = 8;
/// Ids: ROW + posição na lista visível; CLEAR apaga tudo.
const ROW: u32 = 100;
const CLEAR: u32 = 1;
const GLYPH_CLEAR: u16 = 0xE74D;

pub struct ClipPanel {
    top: usize,
}

impl ClipPanel {
    pub fn new() -> Self {
        Self { top: 0 }
    }
}

impl Entry {
    fn glyph(&self) -> u16 {
        match &self.data {
            Data::Text(_) => 0xE8C8,
            Data::Files(f) if f.len() == 1 => 0xE8A5,
            Data::Files(_) => 0xE8B7,
        }
    }

    /// Uma linha: o texto com os espaços juntados, ou o nome do arquivo (+ quantos mais).
    fn summary(&self) -> String {
        match &self.data {
            Data::Text(t) => t.split_whitespace().take(40).collect::<Vec<_>>().join(" ").chars().take(120).collect(),
            Data::Files(files) => {
                let first = files.first().map(String::as_str).unwrap_or_default();
                let name = first.rsplit(['\\', '/']).find(|s| !s.is_empty()).unwrap_or(first);
                match files.len() {
                    1 => name.to_string(),
                    n => format!("{name} +{}", n - 1),
                }
            }
        }
    }
}

/// Há quanto tempo: "agora", "5 min", "3 h", "2 d".
fn age(now: u64, at: u64) -> String {
    let secs = now.saturating_sub(at);
    match secs {
        0..60 => crate::i18n::tr("agora"),
        60..3600 => format!("{} min", secs / 60),
        3600..86400 => format!("{} h", secs / 3600),
        _ => format!("{} d", secs / 86400),
    }
}

impl PanelContent for ClipPanel {
    fn width(&self) -> f32 {
        340.0
    }

    fn build(&mut self) -> Vec<Widget> {
        HISTORY.with_borrow(|h| {
            let n = h.len();
            self.top = self.top.min(n.saturating_sub(VISIBLE));
            let buttons = if n > 0 { vec![(GLYPH_CLEAR, CLEAR)] } else { Vec::new() };
            let mut out = vec![Widget::Heading { text: "Área de transferência".into(), buttons }];
            if n == 0 {
                out.push(Widget::Text("O que você copiar aparece aqui.".into()));
                return out;
            }
            let now = now();
            let end = (self.top + VISIBLE).min(n);
            let items = h[self.top..end]
                .iter()
                .enumerate()
                .map(|(k, e)| Item {
                    id: ROW + k as u32,
                    icon: None,
                    glyph: e.glyph(),
                    text: e.summary(),
                    hint: age(now, e.at),
                    button: None,
                })
                .collect();
            let scroll = (n > VISIBLE).then(|| (self.top as f32 / n as f32, VISIBLE as f32 / n as f32));
            out.push(Widget::List { items, rows: VISIBLE.min(n), selected: None, scroll, big: false });
            out.push(Widget::Label("Clique numa cópia para copiar de novo.".into()));
            out
        })
    }

    fn event(&mut self, ev: Event) -> bool {
        match ev {
            Event::Click(CLEAR) => {
                self.top = 0;
                clear();
                true
            }
            Event::Click(id) if id >= ROW => {
                let i = self.top + (id - ROW) as usize;
                panel::close();
                restore(i);
                false
            }
            // Roda do mouse e setas rolam a lista.
            Event::Key(k) => {
                let max = HISTORY.with_borrow(Vec::len).saturating_sub(VISIBLE);
                let top = if k == VK_UP.0 {
                    self.top.saturating_sub(1)
                } else if k == VK_DOWN.0 {
                    (self.top + 1).min(max)
                } else {
                    self.top
                };
                std::mem::replace(&mut self.top, top) != top
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_round_trip() {
        let list = vec![
            Entry { data: Data::Text("olá\nmundo".into()), at: 5 },
            Entry { data: Data::Files(vec![r"C:\a.txt".into(), r"C:\pasta".into()]), at: 7 },
        ];
        let back = decode(&encode(&list)).unwrap();
        assert!(back.len() == 2);
        assert!(back[0].data == list[0].data && back[0].at == 5);
        assert!(back[1].data == list[1].data && back[1].at == 7);
        assert!(decode(b"lixo").is_none());
        // Cortado no meio: não quebra.
        let bytes = encode(&list);
        assert!(decode(&bytes[..bytes.len() - 3]).is_none());
    }

    #[test]
    fn summaries() {
        let e = Entry { data: Data::Text("  um\n\n dois  ".into()), at: 0 };
        assert!(e.summary() == "um dois");
        let e = Entry { data: Data::Files(vec![r"C:\x\nota.txt".into(), r"C:\y".into(), r"C:\z".into()]), at: 0 };
        assert!(e.summary() == "nota.txt +2");
        assert!(age(1000, 1000 - 125) == "2 min");
    }
}
