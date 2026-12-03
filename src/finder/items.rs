//! Itens de uma pasta: listagem (feita fora da thread da janela), ordenação, filtro, locais da
//! barra lateral e formatação de tamanho e data.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Globalization::{GetDateFormatEx, GetTimeFormatEx, DATE_SHORTDATE, TIME_NOSECONDS};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    FILE_ATTRIBUTE_SYSTEM, FILE_FLAGS_AND_ATTRIBUTES, FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic,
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
    /// Nome em UTF-16 com zero no fim, para a comparação "natural" do Windows (2 antes de 10).
    wide: Vec<u16>,
}

impl Entry {
    pub fn path(&self, folder: &Path) -> PathBuf {
        folder.join(&self.file)
    }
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
        out.push(Place { name, path: home, glyph: 0xE80F });
    }
    for (id, name, glyph) in list {
        if let Some(path) = known(id).filter(|p| p.is_dir()) {
            out.push(Place { name: tr(name), path, glyph });
        }
    }
    out
}

/// Unidades com mídia: "Disco Local (C:)", pen drives, rede.
pub fn drives() -> Vec<Place> {
    const DRIVE_REMOVABLE: u32 = 2;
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
        let glyph = match kind {
            DRIVE_REMOVABLE => 0xE88E,
            DRIVE_REMOTE => 0xE8CE,
            DRIVE_CDROM => 0xE958,
            _ => 0xEDA2,
        };
        out.push(Place { name, path: PathBuf::from(root), glyph });
    }
    out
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
        Entry { name: name.into(), file: name.into(), dir, size, modified: 0, kind: String::new(), hidden: false, wide }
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
    fn sizes() {
        assert_eq!(format_size(1), "1 byte");
        assert_eq!(format_size(900), "900 bytes");
        assert!(format_size(1536).starts_with("1"));
        assert!(format_size(5 * 1024 * 1024 * 1024).ends_with("GB"));
    }
}
