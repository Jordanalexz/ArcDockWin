//! Etiquetas coloridas, como as do Finder do macOS: sete cores que se ligam e desligam nos
//! arquivos e pastas (menu de contexto, barra lateral e Obter Informações).
//!
//! Gravação: num fluxo de dados alternativo do NTFS do próprio item (`arquivo:ArcDockWin.Tags`),
//! texto com as chaves das cores, uma por linha. O conteúdo do arquivo não muda, e a etiqueta
//! vai junto quando o item é movido ou copiado entre discos NTFS. Gravar num fluxo conta como
//! modificar o arquivo para o Windows: a data de modificação é restaurada logo depois. Sem
//! NTFS (FAT, pen drive, rede que não aceita fluxos) ou em item de nuvem não baixado, nada é
//! gravado e o Finder mostra um aviso discreto no rodapé.
//!
//! Leitura: depois de listar a pasta, uma thread abre o fluxo de cada item (a listagem não
//! espera por isso; item sem etiqueta é só um "arquivo não encontrado") e entrega o resultado
//! a um cache por pasta, que o desenho consulta.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{OsString, c_void};
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use tiny_skia::{LineCap, PathBuilder, Pixmap, PixmapMut, Stroke, Transform};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DeleteObject, HBITMAP, HGDIOBJ,
};
use windows::Win32::Storage::FileSystem::{
    DeleteFileW, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAGS_AND_ATTRIBUTES, FILE_READ_ATTRIBUTES,
    FILE_WRITE_ATTRIBUTES, GetFileAttributesW, GetVolumeInformationW, GetVolumePathNameW, INVALID_FILE_ATTRIBUTES,
    SetFileAttributesW,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SetTimer};
use windows::core::{HSTRING, PCWSTR};

use super::items::Entry;
use super::shell;
use super::view::fill;
use crate::i18n::tr;
use crate::panel::paint;

/// As sete cores: chave gravada no arquivo, nome (passa por `tr`) e cor.
pub(super) const COLORS: [(&str, &str, [u8; 4]); 7] = [
    ("vermelho", "Vermelho", [255, 69, 58, 255]),
    ("laranja", "Laranja", [255, 149, 0, 255]),
    ("amarelo", "Amarelo", [255, 204, 0, 255]),
    ("verde", "Verde", [52, 199, 89, 255]),
    ("azul", "Azul", [0, 122, 255, 255]),
    ("roxo", "Roxo", [175, 82, 222, 255]),
    ("cinza", "Cinza", [142, 142, 147, 255]),
];

/// Nome do fluxo alternativo (o "arquivo:" vem antes).
const STREAM: &str = ":ArcDockWin.Tags";
/// Volume aceita fluxos com nome (GetVolumeInformation).
const FILE_NAMED_STREAMS: u32 = 0x0004_0000;
/// Item de nuvem que não está no disco: abrir qualquer coisa nele pode acordar o provedor.
const REMOTE: u32 = FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 | FILE_ATTRIBUTE_RECALL_ON_OPEN.0 | FILE_ATTRIBUTE_OFFLINE.0;
/// Timer do aviso no rodapé (o WM_TIMER do Finder redesenha para qualquer id que não é o dele;
/// 1 a 4 são os dele: ícones, mudanças, busca e dica).
const TIMER_NOTICE: usize = 5;
const NOTICE_MS: u128 = 4000;

/// Etiquetas de um item no cache e quando o próprio Finder as gravou (uma leitura começada
/// antes disso não vale mais que a gravação).
#[derive(Clone, Copy)]
struct Known {
    mask: u8,
    written: Option<Instant>,
}

/// Resultado da leitura de uma pasta, entregue à janela pelo LPARAM.
struct Scan {
    folder: PathBuf,
    found: HashMap<String, u8>,
    started: Instant,
    /// Leitura de resultados da busca ([`scan_found`]): os caminhos lidos, de pastas variadas.
    /// Entram no cache sem apagar o que já se sabe do resto dessas pastas; `found` vai pelo
    /// caminho completo.
    paths: Option<Vec<PathBuf>>,
}

thread_local! {
    /// Pasta (em minúsculas) → nome no disco → etiquetas. Só itens com etiqueta.
    static CACHE: RefCell<HashMap<String, HashMap<String, Known>>> = RefCell::new(HashMap::new());
    /// Aviso de erro no rodapé: janela, texto e quando apareceu.
    static NOTICE: RefCell<Option<(isize, String, Instant)>> = const { RefCell::new(None) };
    /// Bolinhas da barra lateral já desenhadas (cor, lado).
    static DOTS: RefCell<HashMap<(usize, u32), Pixmap>> = RefCell::new(HashMap::new());
}

/// Última leitura pedida por janela: uma leitura velha para no meio quando outra começa.
static SCANS: Mutex<Vec<(isize, u64)>> = Mutex::new(Vec::new());

fn folder_key(folder: &Path) -> String {
    folder.to_string_lossy().trim_end_matches('\\').to_lowercase()
}

fn stream_of(path: &Path) -> PathBuf {
    let mut s = OsString::from(path.as_os_str());
    s.push(STREAM);
    PathBuf::from(s)
}

fn parse(text: &str) -> u8 {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .filter_map(|k| COLORS.iter().position(|c| c.0.eq_ignore_ascii_case(k.trim())))
        .fold(0, |m, i| m | (1 << i))
}

fn serialize(mask: u8) -> String {
    COLORS.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, c)| format!("{}\r\n", c.0)).collect()
}

/// Lê o fluxo das etiquetas (0 se não houver). Não confere se o item é de nuvem.
fn read_raw(path: &Path) -> u8 {
    let Ok(f) = std::fs::File::open(stream_of(path)) else { return 0 };
    let mut text = String::new();
    // Um fluxo estranho e enorme não vira leitura enorme.
    if f.take(4096).read_to_string(&mut text).is_err() {
        return 0;
    }
    parse(&text)
}

fn attributes(path: &Path) -> Option<u32> {
    let a = unsafe { GetFileAttributesW(&HSTRING::from(path.as_os_str())) };
    (a != INVALID_FILE_ATTRIBUTES).then_some(a)
}

/// Etiquetas do item lidas do disco agora (item de nuvem não baixado: nenhuma, sem tocar nele).
pub(super) fn read(path: &Path) -> u8 {
    match attributes(path) {
        Some(a) if a & REMOTE == 0 => read_raw(path),
        _ => 0,
    }
}

/// O volume do caminho aceita fluxos alternativos (NTFS, ReFS, rede que repassa)?
fn streams_ok(path: &Path) -> bool {
    let mut root = [0u16; 512];
    unsafe {
        if GetVolumePathNameW(&HSTRING::from(path.as_os_str()), &mut root).is_err() {
            return false;
        }
        let mut flags = 0u32;
        GetVolumeInformationW(PCWSTR(root.as_ptr()), None, None, None, Some(&mut flags), None).is_ok() && flags & FILE_NAMED_STREAMS != 0
    }
}

/// Mensagem de erro do Windows sem o "(os error 5)" do Rust.
fn os_message(e: &std::io::Error) -> String {
    let t = e.to_string();
    t.split(" (os error").next().unwrap_or(&t).trim().to_string()
}

/// Grava as etiquetas do item (`mask` vazio apaga o fluxo) sem mudar a data de modificação.
pub(super) fn write(path: &Path, mask: u8) -> Result<(), String> {
    let Some(attrs) = attributes(path) else { return Err(tr("O item não existe mais.")) };
    if attrs & REMOTE != 0 {
        return Err(tr("Item na nuvem ainda não baixado: não dá para etiquetar."));
    }
    // Raiz de unidade: o fluxo iria para o volume, que pede administrador.
    if path.parent().is_none() || !streams_ok(path) {
        return Err(tr("Este disco não aceita etiquetas (só NTFS)."));
    }
    // Abre o item só para atributos: guarda a data de modificação e a devolve no fim.
    let base = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0 | FILE_WRITE_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)
        .map_err(|e| os_message(&e))?;
    let modified = base.metadata().and_then(|m| m.modified()).ok();
    // Somente leitura também protege os fluxos: tira e põe de volta, como uma etiqueta no Mac
    // num arquivo bloqueado.
    let locked = attrs & FILE_ATTRIBUTE_READONLY.0 != 0;
    let hpath = HSTRING::from(path.as_os_str());
    if locked {
        unsafe {
            let _ = SetFileAttributesW(&hpath, FILE_FLAGS_AND_ATTRIBUTES(attrs & !FILE_ATTRIBUTE_READONLY.0));
        }
    }
    let stream = stream_of(path);
    let result = if mask == 0 {
        match unsafe { DeleteFileW(&HSTRING::from(stream.as_os_str())) } {
            Ok(()) => Ok(()),
            // Já não tinha etiqueta (2: não encontrado).
            Err(e) if (e.code().0 as u32 & 0xFFFF) == 2 => Ok(()),
            Err(e) => Err(e.message().trim().to_string()),
        }
    } else {
        // OPEN_ALWAYS e não CREATE_ALWAYS: este recusa item oculto ou de sistema.
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&stream)
            .and_then(|mut f| {
                f.set_len(0)?;
                f.write_all(serialize(mask).as_bytes())
            })
            .map_err(|e| os_message(&e))
    };
    if locked {
        unsafe {
            let _ = SetFileAttributesW(&hpath, FILE_FLAGS_AND_ATTRIBUTES(attrs));
        }
    }
    if let Some(t) = modified {
        let _ = base.set_modified(t);
    }
    result
}

/// Liga a cor `color` em todos os itens (ou desliga, se todos já têm), como no Mac. Devolve o
/// primeiro erro, se houver; os itens que deram certo ficam gravados.
pub(super) fn toggle(paths: &[PathBuf], color: u8) -> Result<(), String> {
    let bit = 1u8 << color;
    let now: Vec<u8> = paths.iter().map(|p| read(p)).collect();
    let add = !now.iter().all(|m| m & bit != 0);
    let mut first = None;
    for (p, m) in paths.iter().zip(now) {
        let new = if add { m | bit } else { m & !bit };
        if new == m {
            continue;
        }
        match write(p, new) {
            Ok(()) => remember(p, new),
            Err(e) => {
                first.get_or_insert(e);
            }
        }
    }
    first.map_or(Ok(()), Err)
}

/// Guarda no cache o que acabou de ser gravado.
fn remember(path: &Path, mask: u8) {
    let (Some(folder), Some(file)) = (path.parent(), path.file_name()) else { return };
    let known = Known { mask, written: Some(Instant::now()) };
    CACHE.with_borrow_mut(|c| {
        c.entry(folder_key(folder)).or_default().insert(file.to_string_lossy().into_owned(), known);
    });
}

/// Etiquetas do item `file` da pasta `folder`, do cache (0 até a leitura da pasta chegar).
/// Nos resultados da busca, `file` é o caminho completo: vale a pasta dele.
pub(super) fn of(folder: &Path, file: &str) -> u8 {
    let p = Path::new(file);
    if p.is_absolute()
        && let (Some(dir), Some(name)) = (p.parent(), p.file_name())
    {
        return CACHE.with_borrow(|c| c.get(&folder_key(dir)).and_then(|m| m.get(&*name.to_string_lossy())).map_or(0, |k| k.mask));
    }
    CACHE.with_borrow(|c| c.get(&folder_key(folder)).and_then(|m| m.get(file)).map_or(0, |k| k.mask))
}

/// Cores que todos os itens têm (pelo cache), para marcar no menu.
fn common(paths: &[PathBuf]) -> u8 {
    paths
        .iter()
        .map(|p| match (p.parent(), p.file_name()) {
            (Some(f), Some(n)) => of(f, &n.to_string_lossy()),
            _ => 0,
        })
        .fold(0x7F, |a, m| a & m)
}

// ---- Leitura da pasta ---------------------------------------------------------------------

fn current(hwnd: isize, token: u64) -> bool {
    SCANS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(h, t)| h == hwnd && t == token)
}

/// Lê as etiquetas dos itens da pasta numa thread; o resultado chega à janela como `msg`
/// (entregue a [`scanned`]). Itens de nuvem não baixados ficam de fora.
pub(super) fn scan(hwnd: HWND, msg: u32, folder: &Path, items: &[Entry]) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let token = NEXT.fetch_add(1, Ordering::Relaxed) + 1;
    let h = hwnd.0 as isize;
    {
        let mut scans = SCANS.lock().unwrap_or_else(|e| e.into_inner());
        scans.retain(|&(w, _)| w != h);
        scans.push((h, token));
    }
    let files: Vec<String> = items.iter().filter(|e| !e.remote).map(|e| e.file.clone()).collect();
    let folder = folder.to_path_buf();
    let started = Instant::now();
    let _ = std::thread::Builder::new().name("finder-tags".into()).spawn(move || {
        let mut found = HashMap::new();
        if streams_ok(&folder) {
            for (i, f) in files.into_iter().enumerate() {
                // A pasta mudou (outra leitura começou) ou a janela fechou: para.
                if i % 64 == 0 && !current(h, token) {
                    return;
                }
                let m = read_raw(&folder.join(&f));
                if m != 0 {
                    found.insert(f, m);
                }
            }
        }
        let payload = Box::into_raw(Box::new(Scan { folder, found, started, paths: None }));
        if unsafe { PostMessageW(Some(HWND(h as *mut c_void)), msg, WPARAM(0), LPARAM(payload as isize)) }.is_err() {
            drop(unsafe { Box::from_raw(payload) });
        }
    });
}

/// Lê as etiquetas dos resultados da busca (`file` é o caminho completo, de pastas variadas)
/// numa thread; o resultado chega como `msg`, como em [`scan`]. Não cancela nem é cancelada
/// por outras leituras: cada lote da busca é curto (itens de nuvem não baixados ficam de fora).
pub(super) fn scan_found(hwnd: HWND, msg: u32, items: &[Entry]) {
    let paths: Vec<PathBuf> = items.iter().filter(|e| !e.remote).map(|e| PathBuf::from(&e.file)).filter(|p| p.is_absolute()).collect();
    if paths.is_empty() {
        return;
    }
    let h = hwnd.0 as isize;
    let started = Instant::now();
    let _ = std::thread::Builder::new().name("finder-tags".into()).spawn(move || {
        // Volume aceita fluxos? Uma consulta por raiz (C:\, \\servidor\pasta\).
        let mut volumes: HashMap<PathBuf, bool> = HashMap::new();
        let mut found = HashMap::new();
        for p in &paths {
            let root = p.ancestors().last().unwrap_or(p).to_path_buf();
            if !*volumes.entry(root).or_insert_with_key(|r| streams_ok(r)) {
                continue;
            }
            let m = read_raw(p);
            if m != 0 {
                found.insert(p.to_string_lossy().into_owned(), m);
            }
        }
        let payload = Box::into_raw(Box::new(Scan { folder: PathBuf::new(), found, started, paths: Some(paths) }));
        if unsafe { PostMessageW(Some(HWND(h as *mut c_void)), msg, WPARAM(0), LPARAM(payload as isize)) }.is_err() {
            drop(unsafe { Box::from_raw(payload) });
        }
    });
}

/// Junta ao cache a leitura dos resultados da busca, item por item (uma gravação do próprio
/// Finder depois do começo da leitura vale mais que ela).
fn merge(paths: Vec<PathBuf>, found: HashMap<String, u8>, started: Instant) {
    CACHE.with_borrow_mut(|c| {
        if c.len() > 32 {
            c.clear();
        }
        for p in paths {
            let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { continue };
            let mask = found.get(&*p.to_string_lossy()).copied().unwrap_or(0);
            let map = c.entry(folder_key(dir)).or_default();
            let name = name.to_string_lossy().into_owned();
            if map.get(&name).is_some_and(|k| k.written.is_some_and(|w| w >= started)) {
                continue;
            }
            if mask != 0 {
                map.insert(name, Known { mask, written: None });
            } else {
                map.remove(&name);
            }
        }
    });
}

/// Esquece a leitura em andamento da janela (fechou).
pub(super) fn forget(hwnd: HWND) {
    SCANS.lock().unwrap_or_else(|e| e.into_inner()).retain(|&(w, _)| w != hwnd.0 as isize);
}

/// Guarda no cache a leitura entregue pela thread (LPARAM da mensagem de [`scan`]).
///
/// # Safety
/// `lp` tem de ser o ponteiro postado por [`scan`], entregue uma vez só.
pub(super) unsafe fn scanned(lp: LPARAM) {
    let scan = unsafe { Box::from_raw(lp.0 as *mut Scan) };
    let Scan { folder, found, started, paths } = *scan;
    if let Some(paths) = paths {
        merge(paths, found, started);
        return;
    }
    CACHE.with_borrow_mut(|c| {
        // Teto: só as pastas por onde se passou há pouco interessam.
        if c.len() > 32 {
            c.clear();
        }
        let key = folder_key(&folder);
        let old = c.remove(&key).unwrap_or_default();
        let mut fresh: HashMap<String, Known> = found.into_iter().map(|(f, mask)| (f, Known { mask, written: None })).collect();
        for (f, k) in old {
            if k.written.is_some_and(|w| w >= started) {
                fresh.insert(f, k);
            }
        }
        fresh.retain(|_, k| k.mask != 0 || k.written.is_some());
        c.insert(key, fresh);
    });
}

// ---- Aviso no rodapé ------------------------------------------------------------------------

/// Mostra `text` no rodapé da janela por alguns segundos (erro ao etiquetar).
pub(super) fn set_notice(hwnd: HWND, text: String) {
    NOTICE.with_borrow_mut(|n| *n = Some((hwnd.0 as isize, text, Instant::now())));
    unsafe {
        SetTimer(Some(hwnd), TIMER_NOTICE, NOTICE_MS as u32 + 100, None);
    }
}

/// Aviso ainda valendo para a janela.
pub(super) fn notice(hwnd: HWND) -> Option<String> {
    NOTICE.with_borrow(|n| {
        n.as_ref().filter(|(h, _, t)| *h == hwnd.0 as isize && t.elapsed().as_millis() < NOTICE_MS).map(|(_, text, _)| text.clone())
    })
}

// ---- Desenho --------------------------------------------------------------------------------

/// Bolinha da cor `color` com diâmetro `d` centrada em (cx, cy); `on` põe um ✓ branco dentro.
pub(super) fn draw_tag(pm: &mut PixmapMut, cx: f32, cy: f32, d: f32, color: usize, on: bool, s: f32) {
    fill(pm, [cx - d / 2.0, cy - d / 2.0, d, d], d / 2.0, COLORS[color].2);
    if on {
        let mut pb = PathBuilder::new();
        pb.move_to(cx - 0.25 * d, cy + 0.01 * d);
        pb.line_to(cx - 0.07 * d, cy + 0.2 * d);
        pb.line_to(cx + 0.26 * d, cy - 0.18 * d);
        if let Some(p) = pb.finish() {
            let st = Stroke { width: (1.6 * s).max(1.2), line_cap: LineCap::Round, ..Default::default() };
            pm.stroke_path(&p, &paint([255, 255, 255, 255]), &st, Transform::identity(), None);
        }
    }
}

const DOT: f32 = 10.0;
const STEP: f32 = 6.0;

/// Largura das bolinhas de `mask` (até 3, sobrepostas).
pub(super) fn dots_width(mask: u8, s: f32) -> f32 {
    let n = mask.count_ones().min(3);
    if n == 0 { 0.0 } else { (DOT + (n - 1) as f32 * STEP) * s }
}

/// Desenha as bolinhas de `mask` (até 3) a partir de `x`, centradas em `cy`. `ring`: cor do
/// fundo, o contorno que separa uma bolinha da outra.
pub(super) fn draw_dots(pm: &mut PixmapMut, x: f32, cy: f32, mask: u8, s: f32, ring: [u8; 4]) {
    let (d, r) = (DOT * s, 1.3 * s);
    let colors = (0..COLORS.len()).filter(|i| mask & (1 << i) != 0).take(3);
    for (k, i) in colors.enumerate() {
        let cx = x + d / 2.0 + k as f32 * STEP * s;
        fill(pm, [cx - d / 2.0 - r, cy - d / 2.0 - r, d + 2.0 * r, d + 2.0 * r], d / 2.0 + r, ring);
        fill(pm, [cx - d / 2.0, cy - d / 2.0, d, d], d / 2.0, COLORS[i].2);
    }
}

/// Bolinha da cor para a barra lateral (BGRA, como os ícones), com `px` de lado.
pub(super) fn dot_pixmap(color: usize, px: u32) -> Option<Pixmap> {
    DOTS.with_borrow_mut(|cache| {
        if let Some(p) = cache.get(&(color, px)) {
            return Some(p.clone());
        }
        let mut pm = Pixmap::new(px, px)?;
        let d = px as f32;
        fill(&mut pm.as_mut(), [0.0, 0.0, d, d], d / 2.0, COLORS[color].2);
        cache.insert((color, px), pm.clone());
        Some(pm)
    })
}

// ---- Menu de contexto -----------------------------------------------------------------------

/// Submenu "Etiquetas": as sete cores, com ✓ nas que todos os itens já têm. Os bitmaps são
/// apagados quando ele sai de cena.
pub(super) struct Submenu {
    bitmaps: Vec<HBITMAP>,
}

impl Drop for Submenu {
    fn drop(&mut self) {
        for b in &self.bitmaps {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(b.0));
            }
        }
    }
}

impl Submenu {
    pub(super) fn new(paths: &[PathBuf], scale: f32) -> Self {
        let on = common(paths);
        let px = (16.0 * scale).round().max(12.0) as i32;
        let bitmaps = (0..COLORS.len()).filter_map(|i| bitmap(i, on & (1 << i) != 0, px)).collect();
        Self { bitmaps }
    }

    /// O item do menu (os índices das cores vêm na ordem de [`COLORS`]).
    pub(super) fn top(&self) -> shell::Top {
        let items = COLORS.iter().enumerate().map(|(i, c)| (tr(c.1), self.bitmaps.get(i).copied())).collect();
        shell::Top::Sub(tr("Etiquetas"), items)
    }
}

/// Bitmap do item do menu: DIB de 32 bits com alfa pré-multiplicado, como os menus pedem.
fn bitmap(color: usize, on: bool, px: i32) -> Option<HBITMAP> {
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: px,
                biHeight: -px,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            return None;
        }
        let bytes = std::slice::from_raw_parts_mut(bits as *mut u8, (px * px * 4) as usize);
        bytes.fill(0);
        if let Some(mut pm) = PixmapMut::from_bytes(bytes, px as u32, px as u32) {
            let s = px as f32 / 16.0;
            let c = px as f32 / 2.0;
            draw_tag(&mut pm, c, c, 12.0 * s, color, on, s);
        }
        Some(bmp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip() {
        let mask = 0b101_0011;
        assert_eq!(parse(&serialize(mask)), mask);
        assert_eq!(parse("Azul, vermelho\nqualquer"), (1 << 4) | 1);
        assert_eq!(parse(""), 0);
    }

    /// Grava no fluxo de um arquivo da pasta temporária (NTFS), lê de volta e confere que a
    /// data de modificação ficou a mesma, também com Somente leitura.
    #[test]
    fn write_keeps_modified_time() {
        let path = std::env::temp_dir().join(format!("arcdockwin-tags-{}.txt", std::process::id()));
        std::fs::write(&path, b"conteudo").unwrap();
        if !streams_ok(&path) {
            let _ = std::fs::remove_file(&path);
            return;
        }
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        write(&path, 0b10001).unwrap();
        assert_eq!(read(&path), 0b10001);
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms.clone()).unwrap();
        write(&path, 0).unwrap();
        assert_eq!(read(&path), 0);
        assert!(std::fs::metadata(&path).unwrap().permissions().readonly());
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), before);
        assert_eq!(std::fs::read(&path).unwrap(), b"conteudo");
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&path, perms).unwrap();
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn dots() {
        assert_eq!(dots_width(0, 1.0), 0.0);
        assert_eq!(dots_width(0b1, 1.0), DOT);
        assert_eq!(dots_width(0x7F, 1.0), DOT + 2.0 * STEP);
    }
}
