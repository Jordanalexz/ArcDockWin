//! Itens de uma pasta: listagem (feita fora da thread da janela), ordenação, filtro, locais da
//! barra lateral e formatação de tamanho e data.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Globalization::{GetDateFormatEx, GetTimeFormatEx, DATE_SHORTDATE, TIME_NOSECONDS};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_OFFLINE,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic,
    FindExSearchNameMatch, FindFirstFileExW, FindNextFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives,
    GetVolumeInformationW, WIN32_FIND_DATAW,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Profile,
    FOLDERID_Videos, KNOWN_FOLDER_FLAG, SHFILEINFOW, SHGFI_DISPLAYNAME, SHGFI_TYPENAME, SHGFI_USEFILEATTRIBUTES,
    SHGetFileInfoW, SHGetKnownFolderPath, StrCmpLogicalW,
};
use windows::core::{GUID, HSTRING, PCWSTR};

use super::shell::Want;
use crate::i18n::tr;

/// Um arquivo ou pasta.
#[derive(Clone)]
pub struct Entry {
    /// Nome mostrado (pastas do sistema vêm traduzidas: "Documentos").
    pub name: String,
    /// Nome no disco.
    pub file: String,
    pub dir: bool,
    pub size: u64,
    /// FILETIME em UTC (100 ns desde 1601).
    pub modified: u64,
    pub kind: String,
    pub hidden: bool,
    /// Arquivo de nuvem ainda não baixado (OneDrive e afins): ler o conteúdo dispara o download.
    pub cloud: bool,
    /// Item de nuvem que ainda não está no disco (arquivo não baixado ou pasta não populada):
    /// nem as etiquetas são lidas, para não acordar o provedor de nuvem.
    pub remote: bool,
    /// Nome em UTF-16 com zero no fim, para a comparação "natural" do Windows (2 antes de 10).
    wide: Vec<u16>,
}

impl Entry {
    pub fn path(&self, folder: &Path) -> PathBuf {
        folder.join(&self.file)
    }

    /// O que pedir ao Shell para desenhar o item: pasta fica com o ícone; arquivo de nuvem não
    /// baixado, só com a miniatura que já estiver no cache; o resto, com a miniatura.
    pub fn want(&self) -> Want {
        if self.dir {
            Want::Icon
        } else if self.cloud {
            Want::Cached
        } else {
            Want::Thumb
        }
    }

    /// Pasta onde o item está, nos resultados da busca (lá `file` é o caminho completo).
    pub fn folder(&self) -> Option<&Path> {
        let p = Path::new(&self.file);
        if p.is_absolute() { p.parent() } else { None }
    }

    /// Renomeado no disco (resultado da busca): nome e caminho novos.
    pub fn set_name(&mut self, name: &str, file: String) {
        self.name = name.to_string();
        self.file = file;
        self.wide = name.encode_utf16().chain([0]).collect();
    }
}

const REMOTE: u32 = FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 | FILE_ATTRIBUTE_RECALL_ON_OPEN.0 | FILE_ATTRIBUTE_OFFLINE.0;

/// Item achado pela busca no índice: `file` é o caminho completo (os itens vêm de várias
/// pastas). `kinds`: tipos já consultados, por extensão.
pub fn found(path: &Path, attrs: u32, size: u64, modified: u64, kinds: &mut HashMap<String, String>) -> Entry {
    let file = path.to_string_lossy().into_owned();
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| file.clone());
    let dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    let hidden = attrs & (FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0) != 0 || name.starts_with('.');
    let ext = if dir { String::from("\\") } else { extension(&name) };
    let kind = kinds.entry(ext).or_insert_with_key(|ext| type_name(ext, dir)).clone();
    let wide = name.encode_utf16().chain([0]).collect();
    let (cloud, remote) = (!dir && attrs & REMOTE != 0, attrs & REMOTE != 0);
    Entry { name, file, dir, size: if dir { 0 } else { size }, modified, kind, hidden, cloud, remote, wide }
}

/// Lista a pasta. Erro: código do Windows (acesso negado, pasta sumiu...).
pub fn list(folder: &Path) -> Result<Vec<Entry>, u32> {
    let mut out = Vec::new();
    let mut kinds: HashMap<String, String> = HashMap::new();
    unsafe {
        let pattern = HSTRING::from(folder.join("*").as_os_str());
        let mut data = WIN32_FIND_DATAW::default();
        let handle = FindFirstFileExW(
            &pattern,
            FindExInfoBasic,
            &mut data as *mut _ as *mut c_void,
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
        .map_err(|e| (e.code().0 as u32) & 0xFFFF)?;
        loop {
            let len = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
            let file = String::from_utf16_lossy(&data.cFileName[..len]);
            if file != "." && file != ".." {
                let attrs = data.dwFileAttributes;
                let dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
                // Ocultos do Windows e, como no macOS, nomes começando com ponto (.git, .cache).
                let hidden = attrs & (FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0) != 0 || file.starts_with('.');
                // Pasta personalizada (desktop.ini): o Windows mostra o nome traduzido.
                let custom = dir && attrs & (FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_SYSTEM.0) != 0;
                let name = if custom { display_name(&folder.join(&file)).unwrap_or_else(|| file.clone()) } else { file.clone() };
                let ext = if dir { String::from("\\") } else { extension(&file) };
                let kind = kinds.entry(ext).or_insert_with_key(|ext| type_name(ext, dir)).clone();
                let mut wide: Vec<u16> = name.encode_utf16().collect();
                wide.push(0);
                out.push(Entry {
                    name,
                    file,
                    dir,
                    size: if dir { 0 } else { ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64 },
                    modified: ((data.ftLastWriteTime.dwHighDateTime as u64) << 32) | data.ftLastWriteTime.dwLowDateTime as u64,
                    kind,
                    hidden,
                    cloud: !dir && attrs & REMOTE != 0,
                    remote: attrs & REMOTE != 0,
                    wide,
                });
            }
            if FindNextFileW(handle, &mut data).is_err() {
                break;
            }
        }
        let _ = FindClose(handle);
    }
    Ok(out)
}

fn extension(file: &str) -> String {
    Path::new(file).extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default()
}

/// Descrição do tipo ("Documento de Texto"), do registro do Windows, sem tocar no arquivo.
fn type_name(ext: &str, dir: bool) -> String {
    let probe = if dir { String::from("pasta") } else { format!("arquivo{ext}") };
    let attrs = if dir { FILE_ATTRIBUTE_DIRECTORY } else { FILE_ATTRIBUTE_NORMAL };
    let mut info = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(&HSTRING::from(probe), attrs, Some(&mut info), size_of::<SHFILEINFOW>() as u32, SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES)
    };
    if ok == 0 {
        return String::new();
    }
    from_wide(&info.szTypeName)
}

/// Nome que o Windows mostra para o caminho (pastas e unidades traduzidas).
pub fn display_name(path: &Path) -> Option<String> {
    let mut info = SHFILEINFOW::default();
    let ok = unsafe {
        SHGetFileInfoW(&HSTRING::from(path.as_os_str()), FILE_FLAGS_AND_ATTRIBUTES(0), Some(&mut info), size_of::<SHFILEINFOW>() as u32, SHGFI_DISPLAYNAME)
    };
    let name = from_wide(&info.szDisplayName);
    (ok != 0 && !name.is_empty()).then_some(name)
}

fn from_wide(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Col {
    Name,
    Modified,
    Size,
    Kind,
    /// Pasta do item (só nos resultados da busca no índice).
    Folder,
}

/// Índices dos itens visíveis (filtro e ocultos), em ordem. Pastas sempre antes dos arquivos.
pub fn arrange(items: &[Entry], filter: &str, show_hidden: bool, col: Col, asc: bool) -> Vec<usize> {
    let filter = filter.trim().to_lowercase();
    let mut idx: Vec<usize> = (0..items.len())
        .filter(|&i| show_hidden || !items[i].hidden)
        .filter(|&i| filter.is_empty() || items[i].name.to_lowercase().contains(&filter))
        .collect();
    let by_name = |a: &Entry, b: &Entry| unsafe { StrCmpLogicalW(PCWSTR(a.wide.as_ptr()), PCWSTR(b.wide.as_ptr())) }.cmp(&0);
    idx.sort_by(|&a, &b| {
        let (a, b) = (&items[a], &items[b]);
        b.dir.cmp(&a.dir).then_with(|| {
            let o = match col {
                Col::Name => Ordering::Equal,
                Col::Modified => a.modified.cmp(&b.modified),
                Col::Size => a.size.cmp(&b.size),
                Col::Kind => a.kind.to_lowercase().cmp(&b.kind.to_lowercase()),
                Col::Folder => {
                    let folder = |e: &Entry| e.folder().map(|p| p.to_string_lossy().to_lowercase()).unwrap_or_default();
                    folder(a).cmp(&folder(b))
                }
            }
            .then_with(|| by_name(a, b));
            if asc { o } else { o.reverse() }
        })
    });
    idx
}

/// "1,2 MB" (base 1024, como o Explorador).
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} {}", if bytes == 1 { "byte" } else { UNITS[0] });
    }
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    let text = if v >= 100.0 { format!("{v:.0}") } else { format!("{v:.1}") };
    let text = if crate::i18n::is_english() { text } else { text.replace('.', ",") };
    format!("{text} {}", UNITS[u])
}

/// "Hoje, 10:31", "Ontem, 18:02" ou a data curta do Windows com a hora.
pub fn format_date(modified: u64) -> String {
    if modified == 0 {
        return String::new();
    }
    unsafe {
        let ft = FILETIME { dwLowDateTime: modified as u32, dwHighDateTime: (modified >> 32) as u32 };
        let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return String::new();
        }
        let mut buf = [0u16; 64];
        let n = GetTimeFormatEx(PCWSTR::null(), TIME_NOSECONDS, Some(&local), PCWSTR::null(), Some(&mut buf));
        let time = if n > 0 { String::from_utf16_lossy(&buf[..n as usize - 1]) } else { String::new() };
        let today = GetLocalTime();
        let days = day_number(&today) - day_number(&local);
        let date = match days {
            0 => tr("Hoje"),
            1 => tr("Ontem"),
            _ => {
                let n = GetDateFormatEx(PCWSTR::null(), DATE_SHORTDATE, Some(&local), PCWSTR::null(), Some(&mut buf), PCWSTR::null());
                if n > 0 { String::from_utf16_lossy(&buf[..n as usize - 1]) } else { String::new() }
            }
        };
        format!("{date}, {time}")
    }
}

/// Dias desde uma data fixa (só para saber se é hoje ou ontem).
fn day_number(t: &SYSTEMTIME) -> i64 {
    let (y, m, d) = (t.wYear as i64, t.wMonth as i64, t.wDay as i64);
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d
}

/// Espaço livre no disco da pasta.
pub fn free_space(folder: &Path) -> Option<u64> {
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(folder.as_os_str()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}

/// Item da barra lateral.
#[derive(Clone)]
pub struct Place {
    pub name: String,
    pub path: PathBuf,
    /// Glifo da Segoe Fluent Icons.
    pub glyph: u16,
    /// Ícone do Windows no lugar do glifo (pastas de nuvem: o mesmo da lateral do Explorador).
    pub icon: Option<tiny_skia::Pixmap>,
    /// Unidade que dá para ejetar (CD/DVD, imagem ISO montada, pen drive, HD externo USB).
    pub eject: bool,
}

fn known(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KNOWN_FOLDER_FLAG(0), None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s.map(PathBuf::from)
    }
}

/// Pasta pessoal do usuário (onde o Finder abre sem pasta pedida).
pub fn home() -> PathBuf {
    known(&FOLDERID_Profile).unwrap_or_else(|| PathBuf::from("C:\\"))
}

/// Favoritos: pastas conhecidas do usuário que existem.
pub fn favorites() -> Vec<Place> {
    let list: [(&GUID, &str, u16); 6] = [
        (&FOLDERID_Desktop, "Área de Trabalho", 0xE7F4),
        (&FOLDERID_Documents, "Documentos", 0xE8A5),
        (&FOLDERID_Downloads, "Downloads", 0xE896),
        (&FOLDERID_Pictures, "Imagens", 0xE91B),
        (&FOLDERID_Music, "Músicas", 0xE8D6),
        (&FOLDERID_Videos, "Vídeos", 0xE714),
    ];
    let mut out = Vec::new();
    if let Some(home) = known(&FOLDERID_Profile) {
        let name = home.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        out.push(Place { name, path: home, glyph: 0xE80F, icon: None, eject: false });
    }
    for (id, name, glyph) in list {
        if let Some(path) = known(id).filter(|p| p.is_dir()) {
            out.push(Place { name: tr(name), path, glyph, icon: None, eject: false });
        }
    }
    out
}

/// Pastas que o usuário salvou nos Favoritos: `%APPDATA%\ArcDockWin\favorites.txt`, um caminho
/// por linha (linhas começando com # são ignoradas).
fn favorites_path() -> PathBuf {
    crate::apps::config_path().with_file_name("favorites.txt")
}

/// Caminhos salvos, na ordem do arquivo (inclusive os que agora não existem: unidade de rede
/// desconectada, pen drive fora; voltam a aparecer quando a pasta existir de novo).
fn saved_favorites() -> Vec<PathBuf> {
    std::fs::read_to_string(favorites_path())
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(PathBuf::from)
        .collect()
}

fn save_favorites(list: &[PathBuf]) {
    let path = favorites_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut text = String::from("# ArcDockWin - pastas favoritas do Finder\n# Um caminho de pasta por linha. Linhas começando com # são ignoradas.\n");
    for p in list {
        text.push_str(&p.to_string_lossy());
        text.push('\n');
    }
    if let Err(e) = std::fs::write(&path, text) {
        crate::log::line(&format!("finder: não salvou os favoritos: {e}"));
    }
}

/// Mesmo caminho? No Windows maiúsculas e minúsculas não contam, nem a barra no fim.
pub fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches('\\').to_lowercase();
    norm(a) == norm(b)
}

/// Favoritos do usuário que existem agora, com ícone de pasta e o nome dela.
pub fn user_favorites() -> Vec<Place> {
    saved_favorites()
        .into_iter()
        .filter(|p| p.is_dir())
        .map(|path| {
            // Raiz de unidade não tem nome de pasta: usa o da unidade ("Backup (D:)").
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .or_else(|| display_name(&path))
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            Place { name, path, glyph: 0xE8B7, icon: None, eject: false }
        })
        .collect()
}

/// Põe as pastas no fim dos favoritos do usuário (as que já estão lá ficam onde estão).
pub fn add_favorites(paths: &[PathBuf]) {
    let mut list = saved_favorites();
    for p in paths {
        if !list.iter().any(|q| same_path(q, p)) {
            list.push(p.clone());
        }
    }
    save_favorites(&list);
}

/// Tira as pastas dos favoritos do usuário.
pub fn remove_favorites(paths: &[PathBuf]) {
    let mut list = saved_favorites();
    list.retain(|q| !paths.iter().any(|p| same_path(q, p)));
    save_favorites(&list);
}

/// Preferências do Finder: `%APPDATA%\ArcDockWin\finder.txt` com linhas `chave=valor`.
fn prefs_path() -> PathBuf {
    crate::apps::config_path().with_file_name("finder.txt")
}

const COLUMNS_KEY: &str = "colunas";
/// Data, Tamanho e Tipo, sem escala.
const DEFAULT_COLUMNS: [f32; 4] = [160.0, 84.0, 150.0, 170.0];

/// Larguras salvas das colunas Data, Tamanho, Tipo e Pasta (`colunas=160,84,150,170`; a Pasta
/// só aparece nos resultados da busca, e arquivos antigos sem ela ficam com o padrão).
pub fn load_columns() -> [f32; 4] {
    let text = std::fs::read_to_string(prefs_path()).unwrap_or_default();
    let Some(value) = text.lines().filter_map(|l| l.split_once('=')).find(|(k, _)| k.trim() == COLUMNS_KEY).map(|(_, v)| v) else {
        return DEFAULT_COLUMNS;
    };
    let nums: Vec<f32> = value.split(',').filter_map(|n| n.trim().parse().ok()).collect();
    match nums[..] {
        [a, b, c] => [a, b, c, DEFAULT_COLUMNS[3]].map(|w: f32| w.clamp(50.0, 800.0)),
        [a, b, c, d] => [a, b, c, d].map(|w: f32| w.clamp(50.0, 800.0)),
        _ => DEFAULT_COLUMNS,
    }
}

/// Guarda as larguras (as outras linhas do arquivo ficam como estão).
pub fn save_columns(w: [f32; 4]) {
    let path = prefs_path();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut lines: Vec<String> =
        text.lines().filter(|l| l.split_once('=').is_none_or(|(k, _)| k.trim() != COLUMNS_KEY)).map(String::from).collect();
    lines.push(format!("{COLUMNS_KEY}={:.0},{:.0},{:.0},{:.0}", w[0], w[1], w[2], w[3]));
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, lines.join("\n") + "\n") {
        crate::log::line(&format!("finder: não salvou as colunas: {e}"));
    }
}

/// Pastas de nuvem que o Explorador fixa na lateral dele (OneDrive, bibliotecas do SharePoint,
/// Dropbox...): as entradas de `HKCU\...\Explorer\Desktop\NameSpace` com
/// `System.IsPinnedToNameSpaceTree` = 1 e uma pasta de destino que existe. Mesmo nome e ícone
/// do Explorador, na ordem dele (SortOrderIndex, depois o nome). `icon_px`: lado do ícone.
pub fn cloud(icon_px: i32) -> Vec<Place> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW,
        RegOpenKeyExW,
    };
    use windows::core::PWSTR;
    const NAMESPACE: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace";
    let text = |key: &str, value: Option<&str>| -> Option<String> {
        let mut buf = [0u16; 1024];
        let mut size = (buf.len() * 2) as u32;
        let name = value.map(HSTRING::from);
        let ok = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                name.as_ref().map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())),
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr() as *mut c_void),
                Some(&mut size),
            )
        };
        ok.is_ok().then(|| from_wide(&buf[..(size as usize / 2).min(buf.len())])).filter(|s| !s.is_empty())
    };
    let dword = |key: &str, value: &str| -> Option<u32> {
        let mut v = 0u32;
        let mut size = 4u32;
        let ok = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                &HSTRING::from(key),
                &HSTRING::from(value),
                RRF_RT_REG_DWORD,
                None,
                Some(&mut v as *mut u32 as *mut c_void),
                Some(&mut size),
            )
        };
        ok.is_ok().then_some(v)
    };
    let mut ids = Vec::new();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(NAMESPACE), None, KEY_READ, &mut key).is_ok() {
            for i in 0.. {
                let mut name = [0u16; 128];
                let mut len = name.len() as u32;
                if RegEnumKeyExW(key, i, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None).is_err() {
                    break;
                }
                ids.push(String::from_utf16_lossy(&name[..len as usize]));
            }
            let _ = RegCloseKey(key);
        }
    }
    let mut list: Vec<(u32, Place)> = ids
        .iter()
        .filter_map(|id| {
            let class = format!(r"Software\Classes\CLSID\{id}");
            if dword(&class, "System.IsPinnedToNameSpaceTree") != Some(1) {
                return None;
            }
            let path = PathBuf::from(text(&format!(r"{class}\Instance\InitPropertyBag"), Some("TargetFolderPath"))?);
            if !path.is_dir() {
                return None;
            }
            let name = text(&class, None).unwrap_or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
            let order = dword(&class, "SortOrderIndex").unwrap_or(u32::MAX);
            let icon = crate::apps::load_icon(&path.to_string_lossy(), icon_px);
            Some((order, Place { name, path, glyph: 0xE753, icon, eject: false }))
        })
        .collect();
    list.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.to_lowercase().cmp(&b.1.name.to_lowercase())));
    list.into_iter().map(|(_, p)| p).collect()
}

/// Unidades com mídia: "Disco Local (C:)", pen drives, rede.
pub fn drives() -> Vec<Place> {
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    let mut out = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = (b'A' + i as u8) as char;
        let root = format!("{letter}:\\");
        let hroot = HSTRING::from(&root);
        let kind = unsafe { GetDriveTypeW(&hroot) };
        if kind < 2 {
            continue;
        }
        let mut label = [0u16; 128];
        // Leitor sem mídia: GetVolumeInformation falha e a unidade fica de fora.
        if unsafe { GetVolumeInformationW(&hroot, Some(&mut label), None, None, None, None) }.is_err() {
            continue;
        }
        let label = from_wide(&label);
        let name = display_name(Path::new(&root)).unwrap_or_else(|| {
            let base = if label.is_empty() { tr("Disco Local") } else { label.clone() };
            format!("{base} ({letter}:)")
        });
        // HD externo USB o Windows trata como disco fixo; o barramento é que diz.
        let external = kind == DRIVE_FIXED && external_bus(letter);
        let glyph = match kind {
            DRIVE_REMOVABLE => 0xE88E,
            DRIVE_REMOTE => 0xE8CE,
            DRIVE_CDROM => 0xE958,
            _ if external => 0xE88E,
            _ => 0xEDA2,
        };
        let eject = matches!(kind, DRIVE_REMOVABLE | DRIVE_CDROM) || external;
        out.push(Place { name, path: PathBuf::from(root), glyph, icon: None, eject });
    }
    out
}

/// A unidade está num barramento externo (USB, FireWire, cartão SD)?
fn external_bus(letter: char) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows::Win32::Foundation::HANDLE;
    // Declarada à mão: a feature Win32_System_IO do crate só por esta função não compensa.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(h: HANDLE, code: u32, inb: *const c_void, inn: u32, outb: *mut c_void, outn: u32, got: *mut u32, ov: *mut c_void) -> i32;
    }
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    unsafe {
        // Sem pedir leitura nem escrita: só consulta, não acorda nem trava o disco.
        let Ok(h) = CreateFileW(
            &HSTRING::from(format!("\\\\.\\{letter}:")),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        ) else {
            return false;
        };
        // STORAGE_PROPERTY_QUERY { StorageDeviceProperty, PropertyStandardQuery }.
        let query = [0u32; 3];
        // STORAGE_DEVICE_DESCRIPTOR: BusType fica no byte 28.
        let mut desc = [0u32; 16];
        let mut got = 0u32;
        let ok = DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            query.as_ptr() as *const c_void,
            12,
            desc.as_mut_ptr() as *mut c_void,
            64,
            &mut got,
            std::ptr::null_mut(),
        ) != 0;
        let _ = CloseHandle(h);
        // 4 FireWire, 7 USB, 0xC SD, 0xD MMC.
        ok && got >= 32 && matches!(desc[7], 4 | 7 | 0xC | 0xD)
    }
}

/// Ejeta a unidade `root` ("F:\\") como o "Ejetar" do Explorador: desmonta a ISO, abre a
/// gaveta do DVD ou remove com segurança o pen drive. Numa thread: pode levar alguns segundos,
/// e se estiver em uso o próprio Windows avisa.
pub fn eject(root: &Path) {
    let root = root.to_path_buf();
    std::thread::spawn(move || unsafe {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
        use windows::Win32::UI::Shell::{SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW, ShellExecuteExW};
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let file = HSTRING::from(root.as_os_str());
        let mut info = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_INVOKEIDLIST,
            lpVerb: windows::core::w!("eject"),
            lpFile: PCWSTR(file.as_ptr()),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        if let Err(e) = ShellExecuteExW(&mut info) {
            crate::log::line(&format!("finder: ejetar {} falhou: {e}", root.display()));
        }
        if com.is_ok() {
            CoUninitialize();
        }
    });
}

/// Nome da pasta para o título: o do favorito, o da unidade ou o que o Windows mostra.
pub fn folder_title(path: &Path, places: &[Place]) -> String {
    if let Some(p) = places.iter().find(|p| p.path == path) {
        return p.name.clone();
    }
    display_name(path)
        .or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, dir: bool, size: u64) -> Entry {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        Entry { name: name.into(), file: name.into(), dir, size, modified: 0, kind: String::new(), hidden: false, cloud: false, remote: false, wide }
    }

    #[test]
    fn folders_first_and_natural_order() {
        let items = vec![entry("b10.txt", false, 5), entry("b2.txt", false, 9), entry("Zeta", true, 0), entry("alfa", true, 0)];
        let order: Vec<&str> = arrange(&items, "", false, Col::Name, true).into_iter().map(|i| items[i].name.as_str()).collect();
        assert_eq!(order, ["alfa", "Zeta", "b2.txt", "b10.txt"]);
        let desc: Vec<&str> = arrange(&items, "", false, Col::Size, false).into_iter().map(|i| items[i].name.as_str()).collect();
        assert_eq!(desc, ["Zeta", "alfa", "b2.txt", "b10.txt"]);
        let found: Vec<&str> = arrange(&items, "B1", false, Col::Name, true).into_iter().map(|i| items[i].name.as_str()).collect();
        assert_eq!(found, ["b10.txt"]);
    }

    #[test]
    fn search_results_keep_their_folder() {
        let mut kinds = HashMap::new();
        let e = found(Path::new(r"C:\Docs\a.txt"), FILE_ATTRIBUTE_NORMAL.0, 7, 0, &mut kinds);
        assert_eq!((e.name.as_str(), e.dir, e.size), ("a.txt", false, 7));
        assert_eq!(e.folder(), Some(Path::new(r"C:\Docs")));
        assert_eq!(e.path(Path::new(r"D:\Outra")), Path::new(r"C:\Docs\a.txt"));
        assert_eq!(entry("b.txt", false, 1).folder(), None);
    }

    #[test]
    fn paths_compare_like_windows() {
        assert!(same_path(Path::new(r"C:\Users\Ana\Projetos"), Path::new(r"c:\users\ana\projetos\")));
        assert!(!same_path(Path::new(r"C:\Users\Ana\Projetos"), Path::new(r"C:\Users\Ana\Projetos 2")));
    }

    #[test]
    fn sizes() {
        assert_eq!(format_size(1), "1 byte");
        assert_eq!(format_size(900), "900 bytes");
        assert!(format_size(1536).starts_with("1"));
        assert!(format_size(5 * 1024 * 1024 * 1024).ends_with("GB"));
    }
}
