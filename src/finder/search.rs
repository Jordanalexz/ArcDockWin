//! Busca no índice do Windows: o que a caixa Buscar acha além do nome na pasta aberta
//! (subpastas e o conteúdo dos arquivos indexados), como a busca do Finder do Mac.
//!
//! O índice é consultado pelo provedor dele (`Search.CollatorDSO`), em SQL, pelo ADO por
//! automação (IDispatch): o mesmo índice da busca do Explorador. A pasta de resultados
//! `search-ms:` do Shell não serve aqui: fora do Explorador, enumerá-la falha (E_UNEXPECTED).
//!
//! Pasta fora do índice (rede, nuvem, pasta excluída da indexação): o Finder varre as
//! subpastas atrás do nome, mais devagar, como o Windows faz sem índice. Tudo numa thread
//! própria (COM STA), com cancelamento, limite de itens e de tempo; os itens chegam à janela
//! em lotes.

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
    GetFileAttributesExW, GetFileExInfoStandard, WIN32_FILE_ATTRIBUTE_DATA,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSIDFromProgID, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, DISPATCH_FLAGS, DISPATCH_METHOD, DISPATCH_PROPERTYGET, DISPPARAMS, IDispatch,
};
use windows::Win32::System::Variant::{VARIANT, VT_BSTR, VT_DISPATCH, VariantClear, VariantToBoolean, VariantToStringAlloc};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::{BSTR, GUID, HSTRING, PCWSTR, w};

use super::items::{self, Entry};

/// Resultados no máximo (a lista e a memória ficam leves; o resto, refinando a busca).
pub const LIMIT: usize = 2000;
/// Tempo máximo de uma busca (a varredura de uma pasta fora do índice pode não acabar nunca).
const TIME_LIMIT: Duration = Duration::from_secs(30);
/// Intervalo entre os lotes mandados à janela enquanto a busca anda.
const BATCH_EVERY: Duration = Duration::from_millis(300);
/// Conexão com o índice do Windows.
const INDEX: &str = "Provider=Search.CollatorDSO;Extended Properties='Application=Windows';";

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Uma busca em andamento. Largar (drop) cancela: a thread para no próximo item e nada mais
/// chega à janela.
pub struct Job {
    pub id: u64,
    /// Janela que recebe os lotes (a aba pode ir para outra janela).
    pub hwnd: isize,
    cancel: Arc<AtomicBool>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, SeqCst);
    }
}

/// Lote de resultados (o ponteiro vai no LPARAM da mensagem).
pub struct Batch {
    pub id: u64,
    pub items: Vec<Entry>,
    /// Último lote: a busca acabou.
    pub done: bool,
    /// false: não deu para buscar (índice indisponível); vale o filtro por nome.
    pub ok: bool,
    /// Parou no limite de resultados.
    pub full: bool,
}

/// Começa a buscar `query` em `scope` (com as subpastas) ou, sem ele, em todo o PC (os locais
/// indexados). Os lotes chegam como `msg` em `hwnd`.
pub fn start(hwnd: HWND, msg: u32, query: &str, scope: Option<&Path>) -> Job {
    let id = NEXT_ID.fetch_add(1, SeqCst);
    let cancel = Arc::new(AtomicBool::new(false));
    let job = Job { id, hwnd: hwnd.0 as isize, cancel: cancel.clone() };
    let words = words(query);
    let scope = scope.map(Path::to_path_buf);
    let target = hwnd.0 as isize;
    let spawned = std::thread::Builder::new().name("finder-search".into()).spawn(move || {
        let mut sink = Sink::new(HWND(target as *mut c_void), msg, id, cancel);
        unsafe {
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            run(&mut sink, &words, scope.as_deref());
            if com.is_ok() {
                CoUninitialize();
            }
        }
    });
    if spawned.is_err() {
        post(hwnd, msg, Batch { id, items: Vec::new(), done: true, ok: false, full: false });
    }
    job
}

/// Palavras da busca, em minúsculas (todas precisam aparecer).
fn words(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

/// Manda o lote; false se a janela não existe mais.
fn post(hwnd: HWND, msg: u32, batch: Batch) -> bool {
    let payload = Box::into_raw(Box::new(batch));
    if unsafe { PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(payload as isize)) }.is_err() {
        drop(unsafe { Box::from_raw(payload) });
        return false;
    }
    true
}

/// Junta os resultados e os manda em lotes; diz quando parar (cancelada, limite, tempo).
struct Sink {
    hwnd: HWND,
    msg: u32,
    id: u64,
    cancel: Arc<AtomicBool>,
    started: Instant,
    last: Instant,
    batch: Vec<Entry>,
    total: usize,
    full: bool,
    /// Tipos já consultados, por extensão.
    kinds: HashMap<String, String>,
}

impl Sink {
    fn new(hwnd: HWND, msg: u32, id: u64, cancel: Arc<AtomicBool>) -> Self {
        let now = Instant::now();
        Sink { hwnd, msg, id, cancel, started: now, last: now, batch: Vec::new(), total: 0, full: false, kinds: HashMap::new() }
    }

    fn stop(&self) -> bool {
        self.full || self.cancel.load(SeqCst) || self.started.elapsed() > TIME_LIMIT
    }

    /// Um resultado (caminho, atributos, tamanho, data). false: é para parar.
    fn push(&mut self, path: &Path, attrs: u32, size: u64, modified: u64) -> bool {
        if self.stop() {
            return false;
        }
        if self.total >= LIMIT {
            self.full = true;
            return false;
        }
        self.batch.push(items::found(path, attrs, size, modified, &mut self.kinds));
        self.total += 1;
        if self.last.elapsed() >= BATCH_EVERY {
            self.last = Instant::now();
            let items = std::mem::take(&mut self.batch);
            if !post(self.hwnd, self.msg, Batch { id: self.id, items, done: false, ok: true, full: false }) {
                self.cancel.store(true, SeqCst);
                return false;
            }
        }
        true
    }

    /// Último lote (nada, se cancelada).
    fn finish(&mut self, ok: bool) {
        if !self.cancel.load(SeqCst) {
            let items = std::mem::take(&mut self.batch);
            post(self.hwnd, self.msg, Batch { id: self.id, items, done: true, ok, full: self.full });
        }
    }
}

unsafe fn run(sink: &mut Sink, words: &[String], scope: Option<&Path>) {
    if words.is_empty() {
        return sink.finish(false);
    }
    let index = unsafe { Index::open() };
    let indexed = match (&index, scope) {
        (Some(ix), Some(folder)) => unsafe { ix.covers(folder) },
        (Some(_), None) => true,
        (None, _) => false,
    };
    if let Some(ix) = index.as_ref().filter(|_| indexed)
        && unsafe { ix.search(sink, words, scope) }
    {
        return sink.finish(true);
    }
    // Fora do índice (ou ele não respondeu): a pasta é varrida atrás do nome. Sem pasta (o PC
    // todo) não dá: fica o filtro por nome.
    match scope {
        Some(folder) => {
            crawl(sink, words, folder);
            sink.finish(true);
        }
        None => sink.finish(false),
    }
}

// ---- Índice do Windows (SQL pelo ADO) -----------------------------------------------------

/// SQL da busca: cada palavra no nome do arquivo ou no texto indexado (conteúdo e
/// propriedades), dentro da pasta (`SCOPE`, com as subpastas) ou de todo o disco.
fn sql(words: &[String], scope: Option<&Path>) -> String {
    let mut sql = format!("SELECT TOP {} System.ItemUrl FROM SystemIndex WHERE SCOPE='{}'", LIMIT + 1, scope_url(scope));
    for w in words {
        // LIKE: % _ [ viram literais; CONTAINS: a palavra entre aspas, como prefixo.
        let like: String = w.chars().map(|c| if matches!(c, '%' | '_' | '[') { format!("[{c}]") } else { c.to_string() }).collect();
        let term: String = w.chars().filter(|c| *c != '"').collect();
        sql.push_str(&format!(" AND (System.FileName LIKE '%{}%'", like.replace('\'', "''")));
        if term.chars().any(char::is_alphanumeric) {
            sql.push_str(&format!(" OR CONTAINS(*, '\"{}*\"')", term.replace('\'', "''")));
        }
        sql.push(')');
    }
    sql
}

/// `file:C:/pasta` (o índice usa barras normais); sem pasta, `file:` (só arquivos, nada de
/// e-mails e afins).
fn scope_url(scope: Option<&Path>) -> String {
    let path = scope.map(|p| p.to_string_lossy().trim_end_matches('\\').replace('\\', "/")).unwrap_or_default();
    format!("file:{path}").replace('\'', "''")
}

/// Caminho de `System.ItemUrl` (`file:C:/pasta/a.txt`).
fn url_path(url: &str) -> Option<PathBuf> {
    url.strip_prefix("file:").filter(|p| !p.is_empty()).map(|p| PathBuf::from(p.replace('/', "\\")))
}

struct Index(Auto);

impl Index {
    /// Conexão com o índice; None se o serviço de busca não responde.
    unsafe fn open() -> Option<Index> {
        unsafe {
            let clsid = CLSIDFromProgID(w!("ADODB.Connection")).ok()?;
            let conn = Auto(CoCreateInstance::<_, IDispatch>(&clsid, None, CLSCTX_INPROC_SERVER).ok()?);
            conn.invoke("Open", DISPATCH_METHOD, Some(INDEX))?;
            Some(Index(conn))
        }
    }

    /// A pasta está no índice (algum item dela foi indexado)?
    unsafe fn covers(&self, folder: &Path) -> bool {
        let sql = format!("SELECT TOP 1 System.ItemUrl FROM SystemIndex WHERE SCOPE='{}'", scope_url(Some(folder)));
        unsafe { self.query(&sql).and_then(|rs| rs.get("EOF")).is_some_and(|eof| !eof.flag()) }
    }

    unsafe fn query(&self, sql: &str) -> Option<Auto> {
        unsafe { self.0.invoke("Execute", DISPATCH_METHOD, Some(sql))?.object() }
    }

    /// Lê os resultados para `sink`. false se a consulta falhou.
    unsafe fn search(&self, sink: &mut Sink, words: &[String], scope: Option<&Path>) -> bool {
        unsafe {
            let Some(rs) = self.query(&sql(words, scope)) else { return false };
            // O campo acompanha a linha atual do conjunto de resultados.
            let Some(field) = rs.get("Fields").and_then(|f| f.object()).and_then(|f| f.invoke("Item", DISPATCH_METHOD | DISPATCH_PROPERTYGET, Some("System.ItemUrl"))).and_then(|f| f.object()) else {
                return false;
            };
            while !rs.get("EOF").is_none_or(|v| v.flag()) {
                if let Some(path) = field.get("Value").and_then(|v| v.text()).as_deref().and_then(url_path)
                    && let Some((attrs, size, modified)) = disk_info(&path)
                    && !sink.push(&path, attrs, size, modified)
                {
                    break;
                }
                if sink.stop() || rs.invoke("MoveNext", DISPATCH_METHOD, None).is_none() {
                    break;
                }
            }
            let _ = rs.invoke("Close", DISPATCH_METHOD, None);
            true
        }
    }
}

impl Drop for Index {
    fn drop(&mut self) {
        let _ = unsafe { self.0.invoke("Close", DISPATCH_METHOD, None) };
    }
}

/// Atributos, tamanho e data do disco (só os metadados: arquivo de nuvem não é baixado). None
/// se o item sumiu (o índice ainda não soube).
fn disk_info(path: &Path) -> Option<(u32, u64, u64)> {
    let mut d = WIN32_FILE_ATTRIBUTE_DATA::default();
    unsafe { GetFileAttributesExW(&HSTRING::from(path.as_os_str()), GetFileExInfoStandard, &mut d as *mut _ as *mut c_void) }.ok()?;
    let size = ((d.nFileSizeHigh as u64) << 32) | d.nFileSizeLow as u64;
    let modified = ((d.ftLastWriteTime.dwHighDateTime as u64) << 32) | d.ftLastWriteTime.dwLowDateTime as u64;
    Some((d.dwFileAttributes, size, modified))
}

/// Objeto de automação (IDispatch), chamado pelo nome.
struct Auto(IDispatch);

/// VARIANT que se limpa sozinho.
struct Var(VARIANT);

impl Drop for Var {
    fn drop(&mut self) {
        unsafe {
            let _ = VariantClear(&mut self.0);
        }
    }
}

impl Var {
    fn string(s: &str) -> Var {
        let mut v = VARIANT::default();
        unsafe {
            let inner = &mut *v.Anonymous.Anonymous;
            inner.vt = VT_BSTR;
            inner.Anonymous.bstrVal = ManuallyDrop::new(BSTR::from(s));
        }
        Var(v)
    }

    fn object(&self) -> Option<Auto> {
        unsafe {
            let inner = &*self.0.Anonymous.Anonymous;
            if inner.vt != VT_DISPATCH {
                return None;
            }
            (*inner.Anonymous.pdispVal).clone().map(Auto)
        }
    }

    fn text(&self) -> Option<String> {
        unsafe {
            let p = VariantToStringAlloc(&self.0).ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            s
        }
    }

    /// Verdadeiro/falso (na dúvida, verdadeiro: o laço de leitura para).
    fn flag(&self) -> bool {
        unsafe { VariantToBoolean(&self.0) }.map(|b| b.as_bool()).unwrap_or(true)
    }
}

impl Auto {
    /// Chama o método ou lê a propriedade `name`, com um argumento de texto opcional.
    unsafe fn invoke(&self, name: &str, flags: DISPATCH_FLAGS, arg: Option<&str>) -> Option<Var> {
        const LOCALE: u32 = 0x0400;
        unsafe {
            let wide = HSTRING::from(name);
            let names = [PCWSTR(wide.as_ptr())];
            let mut id = 0i32;
            self.0.GetIDsOfNames(&GUID::zeroed(), names.as_ptr(), 1, LOCALE, &mut id).ok()?;
            let mut args: Vec<Var> = arg.map(Var::string).into_iter().collect();
            let params = DISPPARAMS { rgvarg: args.as_mut_ptr() as *mut VARIANT, cArgs: args.len() as u32, ..Default::default() };
            let mut out = Var(VARIANT::default());
            self.0.Invoke(id, &GUID::zeroed(), LOCALE, flags, &params, Some(&mut out.0), None, None).ok()?;
            Some(out)
        }
    }

    unsafe fn get(&self, name: &str) -> Option<Var> {
        unsafe { self.invoke(name, DISPATCH_PROPERTYGET, None) }
    }
}

// ---- Fora do índice: varredura pelo nome --------------------------------------------------

/// Percorre `root` e as subpastas (em largura: o que está perto aparece antes) atrás dos nomes
/// com todas as palavras. Pula pastas ocultas e de sistema e atalhos de pasta (junções), que
/// podem dar voltas. Só lê a listagem das pastas: nada é baixado.
fn crawl(sink: &mut Sink, words: &[String], root: &Path) {
    let mut dirs = VecDeque::from([root.to_path_buf()]);
    while let Some(dir) = dirs.pop_front() {
        let Ok(list) = std::fs::read_dir(&dir) else { continue };
        for item in list.flatten() {
            if sink.stop() {
                return;
            }
            let Ok(md) = item.metadata() else { continue };
            let attrs = md.file_attributes();
            let name = item.file_name().to_string_lossy().into_owned();
            let skip = FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0 | FILE_ATTRIBUTE_REPARSE_POINT.0;
            if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 && attrs & skip == 0 && !name.starts_with('.') {
                dirs.push_back(item.path());
            }
            let lower = name.to_lowercase();
            if words.iter().all(|w| lower.contains(w.as_str())) && !sink.push(&item.path(), attrs, md.file_size(), md.last_write_time()) {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_sql() {
        let q = sql(&words("Relatório d'água 50%"), Some(Path::new(r"C:\Users\Ana\")));
        assert!(q.starts_with("SELECT TOP 2001 System.ItemUrl FROM SystemIndex WHERE SCOPE='file:C:/Users/Ana'"));
        assert!(q.contains("System.FileName LIKE '%relatório%' OR CONTAINS(*, '\"relatório*\"')"));
        assert!(q.contains("LIKE '%d''água%'"));
        assert!(q.contains("LIKE '%50[%]%'"));
        assert!(sql(&words("a"), None).contains("SCOPE='file:'"));
        assert_eq!(url_path("file:C:/Docs/a #1.txt"), Some(PathBuf::from(r"C:\Docs\a #1.txt")));
        assert_eq!(url_path("mapi://x"), None);
    }
}
