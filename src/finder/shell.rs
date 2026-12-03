//! O que o Finder pede ao Shell do Windows: abrir, menu de contexto, copiar/colar/apagar,
//! renomear, arrastar para fora, miniaturas (em threads próprias) e aviso de mudanças na pasta.

use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};

use tiny_skia::Pixmap;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{DeleteObject, HBITMAP, HGDIOBJ};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, IDataObject};
use windows::Win32::System::Ole::{DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CMF_CANRENAME, CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_PTINVOKE, CMIC_MASK_SHIFT_DOWN, CMINVOKECOMMANDINFO,
    CMINVOKECOMMANDINFOEX, GCS_VERBW, IContextMenu, IContextMenu3, IShellFolder, IShellItemImageFactory,
    SEE_MASK_INVOKEIDLIST, SHBindToObject, SHGetDesktopFolder, SHChangeNotifyDeregister, SHChangeNotifyEntry, SHChangeNotifyRegister,
    SHCNE_ALLEVENTS, SHCNRF_InterruptLevel, SHCNRF_ShellLevel, SHCreateItemFromParsingName, SHDoDragDrop,
    SHELLEXECUTEINFOW, SHGDN_FORPARSING, SHGDN_INFOLDER, SHGDNF, SHParseDisplayName, SIIGBF, SIIGBF_ICONONLY,
    SIIGBF_INCACHEONLY, SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetMenuItemCount, HMENU, InsertMenuItemW, MENUITEMINFOW, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MIIM_BITMAP, MIIM_ID, MIIM_STRING, PostMessageW, SW_SHOWNORMAL, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
};
use windows::core::{HSTRING, Interface, PCSTR, PCWSTR, PSTR, PWSTR};

/// Pasta como objeto do Shell e o PIDL absoluto dela (para o aviso de mudanças).
struct Folder {
    obj: IShellFolder,
    pidl: *mut ITEMIDLIST,
}

impl Drop for Folder {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.pidl as *const c_void)) };
    }
}

fn folder(path: &Path) -> Option<Folder> {
    unsafe {
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        SHParseDisplayName(&HSTRING::from(path.as_os_str()), None, &mut pidl, 0, None).ok()?;
        match SHBindToObject::<_, _, IShellFolder>(None, pidl, None) {
            Ok(obj) => Some(Folder { obj, pidl }),
            Err(_) => {
                CoTaskMemFree(Some(pidl as *const c_void));
                None
            }
        }
    }
}

/// PIDLs relativos dos itens `names` dentro da pasta (liberados no Drop).
struct Children(Vec<*mut ITEMIDLIST>);

impl Drop for Children {
    fn drop(&mut self) {
        for &p in &self.0 {
            unsafe { CoTaskMemFree(Some(p as *const c_void)) };
        }
    }
}

fn children(f: &Folder, hwnd: HWND, names: &[String]) -> Option<Children> {
    let mut out = Children(Vec::new());
    for name in names {
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        let mut attrs = 0u32;
        unsafe { f.obj.ParseDisplayName(hwnd, None, &HSTRING::from(name), None, &mut pidl, &mut attrs) }.ok()?;
        out.0.push(pidl);
    }
    Some(out)
}

/// Pasta e PIDLs dos itens. `names` são nomes dentro de `path` ou, nos resultados da busca,
/// caminhos completos: todos na mesma pasta, vale a pasta deles; em pastas diferentes, a Área
/// de Trabalho do Shell com os PIDLs absolutos (o Shell aceita assim no menu e no arrastar).
fn resolve(hwnd: HWND, path: &Path, names: &[String]) -> Option<(Folder, Children)> {
    let full: Vec<PathBuf> = names.iter().map(|n| path.join(n)).collect();
    let parent = full.first()?.parent()?.to_path_buf();
    if full.iter().all(|p| p.parent() == Some(parent.as_path())) {
        let leaves = full.iter().map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).collect::<Option<Vec<_>>>()?;
        let f = folder(&parent)?;
        let kids = children(&f, hwnd, &leaves)?;
        return Some((f, kids));
    }
    let desktop = unsafe { SHGetDesktopFolder() }.ok()?;
    let mut kids = Children(Vec::new());
    for p in &full {
        let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        unsafe { SHParseDisplayName(&HSTRING::from(p.as_os_str()), None, &mut pidl, 0, None) }.ok()?;
        kids.0.push(pidl);
    }
    Some((Folder { obj: desktop, pidl: std::ptr::null_mut() }, kids))
}

/// Menu de contexto dos itens (ou do fundo da pasta, com `names` vazio).
fn context_menu(hwnd: HWND, path: &Path, names: &[String]) -> Option<IContextMenu> {
    unsafe {
        if names.is_empty() {
            return folder(path)?.obj.CreateViewObject::<IContextMenu>(hwnd).ok();
        }
        let (f, kids) = resolve(hwnd, path, names)?;
        let list: Vec<*const ITEMIDLIST> = kids.0.iter().map(|&p| p as *const _).collect();
        f.obj.GetUIObjectOf::<IContextMenu>(hwnd, &list, None).ok()
    }
}

/// Abre um arquivo ou atalho com o programa padrão.
pub fn open(hwnd: HWND, path: &Path) {
    let file = HSTRING::from(path.as_os_str());
    let dir = HSTRING::from(path.parent().map(|p| p.as_os_str()).unwrap_or_default());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        hwnd,
        lpFile: PCWSTR(file.as_ptr()),
        lpDirectory: PCWSTR(dir.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        crate::log::line(&format!("finder: não abriu {}: {e}", path.display()));
    }
}

thread_local! {
    /// Menu do Windows aberto agora: recebe as mensagens dos submenus ("Enviar para", "Novo").
    static OPEN_MENU: RefCell<Option<IContextMenu3>> = const { RefCell::new(None) };
}

/// Repassa ao menu aberto as mensagens que montam e desenham os submenus dele.
pub fn menu_msg(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if !matches!(msg, WM_INITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR) {
        return None;
    }
    OPEN_MENU.with(|m| {
        let m = m.try_borrow().ok()?;
        let cm = m.as_ref()?;
        let mut r = LRESULT(0);
        unsafe { cm.HandleMenuMsg2(msg, wp, lp, Some(&mut r)) }.ok()?;
        Some(r)
    })
}

/// O que o menu de contexto pediu e o Finder faz por conta própria.
pub enum MenuResult {
    None,
    Rename,
    /// Um item do Finder posto no topo do menu: o índice conta os itens de `top` na ordem,
    /// entrando nos submenus.
    Extra(usize),
}

/// Item do próprio Finder no topo do menu de contexto, antes dos do Windows.
pub enum Top {
    Item(String),
    /// Submenu: texto e itens (texto e, opcional, um bitmap ao lado).
    Sub(String, Vec<(String, Option<HBITMAP>)>),
}

/// Mostra o menu de contexto do Windows em `pt` (tela) e executa a escolha. `top`: itens do
/// próprio Finder ("Abrir em nova aba", "Obter Informações", "Etiquetas", "Adicionar aos
/// Favoritos"), separados dos do Windows.
pub fn show_menu(hwnd: HWND, path: &Path, names: &[String], pt: POINT, extended: bool, top: &[Top]) -> MenuResult {
    let Some(cm) = context_menu(hwnd, path, names) else { return MenuResult::None };
    const FIRST: u32 = 1;
    const LAST: u32 = 0x7FFF;
    const EXTRA: u32 = LAST + 1;
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return MenuResult::None };
        let mut flags = CMF_NORMAL | CMF_CANRENAME;
        if extended {
            flags |= CMF_EXTENDEDVERBS;
        }
        let extras = add_top(menu, top, EXTRA);
        let at = GetMenuItemCount(Some(menu)).max(0) as u32;
        let mut result = MenuResult::None;
        if cm.QueryContextMenu(menu, at, FIRST, LAST, flags).is_ok() {
            OPEN_MENU.with(|m| *m.borrow_mut() = cm.cast::<IContextMenu3>().ok());
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, None, hwnd, None).0 as u32;
            OPEN_MENU.with(|m| *m.borrow_mut() = None);
            if (EXTRA..EXTRA + extras as u32).contains(&cmd) {
                result = MenuResult::Extra((cmd - EXTRA) as usize);
            } else if cmd >= FIRST && cmd <= LAST {
                let id = (cmd - FIRST) as usize;
                if verb(&cm, id).as_deref() == Some("rename") {
                    result = MenuResult::Rename;
                } else {
                    invoke(&cm, hwnd, PCSTR(id as *const u8), Some(pt), false);
                }
            }
        }
        let _ = DestroyMenu(menu);
        result
    }
}

/// Põe os itens do Finder no topo de `menu`, com ids a partir de `first`, e um separador
/// depois. Devolve quantos ids usou.
unsafe fn add_top(menu: HMENU, top: &[Top], first: u32) -> usize {
    let mut next = 0usize;
    unsafe {
        for t in top {
            match t {
                Top::Item(text) => {
                    let _ = AppendMenuW(menu, MF_STRING, first as usize + next, &HSTRING::from(text.as_str()));
                    next += 1;
                }
                Top::Sub(text, items) => {
                    let Ok(sub) = CreatePopupMenu() else { continue };
                    for (i, (label, bmp)) in items.iter().enumerate() {
                        let mut wide: Vec<u16> = label.encode_utf16().chain([0]).collect();
                        let mut mi = MENUITEMINFOW {
                            cbSize: size_of::<MENUITEMINFOW>() as u32,
                            fMask: MIIM_ID | MIIM_STRING,
                            wID: first + next as u32,
                            dwTypeData: PWSTR(wide.as_mut_ptr()),
                            ..Default::default()
                        };
                        if let Some(b) = bmp {
                            mi.fMask |= MIIM_BITMAP;
                            mi.hbmpItem = *b;
                        }
                        let _ = InsertMenuItemW(sub, i as u32, true, &mi);
                        next += 1;
                    }
                    // O submenu é destruído junto com o menu.
                    let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(text.as_str()));
                }
            }
        }
        if !top.is_empty() {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        }
    }
    next
}

/// Menu só com itens do Finder em `pt` (tela). Devolve o índice escolhido.
pub fn simple_menu(hwnd: HWND, items: &[String], pt: POINT) -> Option<usize> {
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        for (i, text) in items.iter().enumerate() {
            let _ = AppendMenuW(menu, MF_STRING, i + 1, &HSTRING::from(text.as_str()));
        }
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, None, hwnd, None).0 as usize;
        let _ = DestroyMenu(menu);
        cmd.checked_sub(1)
    }
}

/// Menu de pastas com o ícone de cada uma (`px`: lado do ícone), em `pt` (tela); a primeira
/// vem em negrito (a pasta aberta). Devolve o índice escolhido.
pub fn folder_menu(hwnd: HWND, items: &[(String, PathBuf)], px: u32, pt: POINT) -> Option<usize> {
    use windows::Win32::Graphics::Gdi::HBITMAP;
    use windows::Win32::UI::WindowsAndMessaging::{
        InsertMenuItemW, MENUITEMINFOW, MFS_DEFAULT, MIIM_BITMAP, MIIM_ID, MIIM_STATE, MIIM_STRING, TPM_LEFTBUTTON,
    };
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        let mut bitmaps: Vec<HBITMAP> = Vec::new();
        for (i, (text, path)) in items.iter().enumerate() {
            let mut wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
            let mut info = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_ID | MIIM_STRING,
                wID: i as u32 + 1,
                dwTypeData: windows::core::PWSTR(wide.as_mut_ptr()),
                ..Default::default()
            };
            if i == 0 {
                info.fMask |= MIIM_STATE;
                info.fState = MFS_DEFAULT;
            }
            // O ícone da pasta (o mesmo do Explorador), num bitmap com alfa.
            if let Some(bmp) = load(&IconKey { path: path.clone(), px, want: Want::Icon }).and_then(|pm| menu_bitmap(&pm)) {
                info.fMask |= MIIM_BITMAP;
                info.hbmpItem = bmp;
                bitmaps.push(bmp);
            }
            let _ = InsertMenuItemW(menu, i as u32, true, &info);
        }
        let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_LEFTBUTTON, pt.x, pt.y, None, hwnd, None).0 as usize;
        let _ = DestroyMenu(menu);
        for b in bitmaps {
            let _ = DeleteObject(HGDIOBJ(b.0));
        }
        cmd.checked_sub(1)
    }
}

/// Bitmap de 32 bits com alfa pré-multiplicado (o que o menu do Windows desenha com
/// transparência), a partir de um pixmap já em BGRA.
fn menu_bitmap(pm: &Pixmap) -> Option<windows::Win32::Graphics::Gdi::HBITMAP> {
    use windows::Win32::Graphics::Gdi::{BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS};
    let (w, h) = (pm.width() as i32, pm.height() as i32);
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
    unsafe {
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(dib.0));
            return None;
        }
        std::ptr::copy_nonoverlapping(pm.data().as_ptr(), bits as *mut u8, pm.data().len());
        Some(dib)
    }
}

/// Nome do verbo do comando `id` ("rename", "delete"...), se o item tiver um.
fn verb(cm: &IContextMenu, id: usize) -> Option<String> {
    let mut buf = [0u16; 64];
    unsafe { cm.GetCommandString(id, GCS_VERBW, None, PSTR(buf.as_mut_ptr() as *mut u8), buf.len() as u32) }.ok()?;
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]).to_lowercase())
}

fn invoke(cm: &IContextMenu, hwnd: HWND, verb: PCSTR, pt: Option<POINT>, shift: bool) {
    let dir = HSTRING::new();
    let mut info = CMINVOKECOMMANDINFOEX {
        cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
        hwnd,
        lpVerb: verb,
        nShow: SW_SHOWNORMAL.0,
        lpDirectoryW: PCWSTR(dir.as_ptr()),
        ..Default::default()
    };
    if let Some(pt) = pt {
        info.fMask |= CMIC_MASK_PTINVOKE;
        info.ptInvoke = pt;
    }
    if shift {
        info.fMask |= CMIC_MASK_SHIFT_DOWN;
    }
    if let Err(e) = unsafe { cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO) } {
        crate::log::line(&format!("finder: comando do menu falhou: {e}"));
    }
}

/// Executa um verbo do Shell nos itens (`copy`, `cut`, `delete`) ou no fundo da pasta (`paste`).
/// `shift` com `delete` apaga sem passar pela Lixeira (o Windows pergunta antes).
pub fn run_verb(hwnd: HWND, path: &Path, names: &[String], verb: &str, shift: bool) {
    let Some(cm) = context_menu(hwnd, path, names) else { return };
    unsafe {
        // Alguns menus só aceitam o verbo depois de montados.
        if let Ok(menu) = CreatePopupMenu() {
            let _ = cm.QueryContextMenu(menu, 0, 1, 0x7FFF, CMF_NORMAL);
            let c = std::ffi::CString::new(verb).unwrap_or_default();
            invoke(&cm, hwnd, PCSTR(c.as_ptr() as *const u8), None, shift);
            let _ = DestroyMenu(menu);
        }
    }
}

/// Renomeia pelo Shell (mostra o erro do Windows se o nome não vale). Devolve o nome novo no disco.
pub fn rename(hwnd: HWND, path: &Path, old: &str, new: &str) -> Option<String> {
    let (f, kids) = resolve(hwnd, path, &[old.to_string()])?;
    let mut out: *mut ITEMIDLIST = std::ptr::null_mut();
    unsafe {
        f.obj
            .SetNameOf(Some(hwnd), kids.0[0], &HSTRING::from(new), SHGDNF(SHGDN_INFOLDER.0 | SHGDN_FORPARSING.0), Some(&mut out))
            .ok()?;
        if !out.is_null() {
            CoTaskMemFree(Some(out as *const c_void));
        }
    }
    Some(new.to_string())
}

/// Cria "Nova pasta" (ou "Nova pasta 2"...) e devolve o nome.
pub fn new_folder(path: &Path) -> Option<String> {
    let base = crate::i18n::tr("Nova pasta");
    for n in 1..1000 {
        let name = if n == 1 { base.clone() } else { format!("{base} {n}") };
        let full = path.join(&name);
        if full.exists() {
            continue;
        }
        return std::fs::create_dir(&full).ok().map(|_| name);
    }
    None
}

/// Arrasta os itens para outro programa (o Windows cuida de copiar ou mover).
pub fn drag_out(hwnd: HWND, path: &Path, names: &[String]) {
    let Some((f, kids)) = resolve(hwnd, path, names) else { return };
    let list: Vec<*const ITEMIDLIST> = kids.0.iter().map(|&p| p as *const _).collect();
    unsafe {
        let Ok(data) = f.obj.GetUIObjectOf::<IDataObject>(hwnd, &list, None) else { return };
        if let Err(e) = SHDoDragDrop(Some(hwnd), &data, None, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK) {
            crate::log::line(&format!("finder: arrastar para fora falhou: {e}"));
        }
    }
}

/// Avisa `hwnd` com `msg` quando algo muda na pasta. Devolve o id para [`unwatch`] (0: falhou).
pub fn watch(hwnd: HWND, path: &Path, msg: u32) -> u32 {
    let Some(f) = folder(path) else { return 0 };
    let entry = SHChangeNotifyEntry { pidl: f.pidl, fRecursive: false.into() };
    unsafe { SHChangeNotifyRegister(hwnd, SHCNRF_ShellLevel | SHCNRF_InterruptLevel, SHCNE_ALLEVENTS.0 as i32, msg, 1, &entry) }
}

pub fn unwatch(id: u32) {
    if id != 0 {
        unsafe {
            let _ = SHChangeNotifyDeregister(id);
        }
    }
}

// ---- Miniaturas -------------------------------------------------------------------------

/// O que pedir ao Shell para um item.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Want {
    /// Só o ícone do tipo (pastas).
    Icon,
    /// A miniatura, se o arquivo tiver uma (fotos, vídeos, PDFs); senão o ícone.
    Thumb,
    /// Arquivo de nuvem ainda não baixado: só a miniatura que já está no cache do Windows
    /// (gerar uma lendo o arquivo dispararia o download); senão o ícone.
    Cached,
    /// Só a miniatura, sem cair no ícone (prévia grande): falha se o arquivo não tiver uma.
    Large,
}

/// Pedido de ícone ou miniatura.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct IconKey {
    pub path: PathBuf,
    pub px: u32,
    pub want: Want,
}

/// Resposta entregue à janela (o ponteiro vai no LPARAM da mensagem).
pub struct IconDone {
    pub key: IconKey,
    /// BGRA pré-multiplicado, pronto para a DIB.
    pub pixmap: Option<Pixmap>,
}

struct Queue {
    jobs: Mutex<Vec<(HWND, u32, IconKey)>>,
    ready: Condvar,
}

unsafe impl Send for Queue {}
unsafe impl Sync for Queue {}

static QUEUE: OnceLock<Queue> = OnceLock::new();
/// Threads que geram as miniaturas.
const WORKERS: usize = 2;
/// Pedidos guardados no máximo (os mais antigos saem: a pasta já mudou).
const MAX_JOBS: usize = 600;

fn queue() -> &'static Queue {
    QUEUE.get_or_init(|| {
        for _ in 0..WORKERS {
            std::thread::spawn(worker);
        }
        Queue { jobs: Mutex::new(Vec::new()), ready: Condvar::new() }
    })
}

/// Pede um ícone; a resposta chega como `msg` na janela. O último pedido é atendido primeiro
/// (o que está na tela agora).
pub fn request_icon(hwnd: HWND, msg: u32, key: IconKey) {
    let q = queue();
    let mut jobs = q.jobs.lock().unwrap_or_else(|e| e.into_inner());
    jobs.push((hwnd, msg, key));
    if jobs.len() > MAX_JOBS {
        let extra = jobs.len() - MAX_JOBS;
        jobs.drain(..extra);
    }
    q.ready.notify_one();
}

/// Pede a imagem grande (`Want::Large`) do palco da Galeria. As grandes da mesma janela que
/// ainda esperam na fila saem (a seleção já passou por elas); devolve as que saíram.
pub fn request_large(hwnd: HWND, msg: u32, key: IconKey) -> Vec<IconKey> {
    let q = queue();
    let mut jobs = q.jobs.lock().unwrap_or_else(|e| e.into_inner());
    let mut dropped = Vec::new();
    jobs.retain(|(h, _, k)| {
        let old = *h == hwnd && k.want == Want::Large;
        if old {
            dropped.push(k.clone());
        }
        !old
    });
    jobs.push((hwnd, msg, key));
    q.ready.notify_one();
    dropped
}

/// Esquece os pedidos de uma janela (mudou de pasta ou fechou).
pub fn cancel_icons(hwnd: HWND) {
    if let Some(q) = QUEUE.get() {
        q.jobs.lock().unwrap_or_else(|e| e.into_inner()).retain(|(h, ..)| *h != hwnd);
    }
}

fn worker() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let q = queue();
    loop {
        let job = {
            let mut jobs = q.jobs.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = jobs.pop() {
                    break j;
                }
                jobs = q.ready.wait(jobs).unwrap_or_else(|e| e.into_inner());
            }
        };
        let (hwnd, msg, key) = job;
        let pixmap = load(&key);
        let done = Box::into_raw(Box::new(IconDone { key, pixmap }));
        if unsafe { PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(done as isize)) }.is_err() {
            drop(unsafe { Box::from_raw(done) });
        }
    }
}

fn load(key: &IconKey) -> Option<Pixmap> {
    unsafe {
        let factory: IShellItemImageFactory = SHCreateItemFromParsingName(&HSTRING::from(key.path.as_os_str()), None).ok()?;
        let px = key.px as i32;
        let size = SIZE { cx: px, cy: px };
        let get = |flags: SIIGBF| factory.GetImage(size, flags);
        let hbmp = match key.want {
            Want::Icon => get(SIIGBF_ICONONLY),
            Want::Thumb => get(SIIGBF_RESIZETOFIT),
            Want::Cached => get(SIIGBF(SIIGBF_RESIZETOFIT.0 | SIIGBF_INCACHEONLY.0)).or_else(|_| get(SIIGBF_ICONONLY)),
            Want::Large => get(SIIGBF(SIIGBF_RESIZETOFIT.0 | SIIGBF_THUMBNAILONLY.0)),
        }
        .ok()?;
        let pm = crate::apps::hbitmap_to_pixmap(hbmp);
        let _ = DeleteObject(HGDIOBJ(hbmp.0));
        let mut pm = pm?;
        // O apps.rs devolve RGBA; a janela desenha em BGRA.
        for p in pm.data_mut().chunks_exact_mut(4) {
            p.swap(0, 2);
        }
        Some(pm)
    }
}

/// Caminhos já pedidos e ainda sem resposta (para não pedir duas vezes).
pub type Pending = HashSet<IconKey>;

// ---- Dimensões da imagem (painel da Galeria) ---------------------------------------------

/// Último pedido de dimensões: só o mais novo importa (a seleção anda mais rápido que a leitura).
struct DimsSlot {
    job: Mutex<Option<(HWND, u32, PathBuf)>>,
    ready: Condvar,
}

unsafe impl Send for DimsSlot {}
unsafe impl Sync for DimsSlot {}

static DIMS: OnceLock<DimsSlot> = OnceLock::new();

/// Pede largura e altura da imagem `path`; a resposta chega como `msg` na janela, com um
/// `Box<(PathBuf, Option<(u32, u32)>)>` no LPARAM. Uma thread só, criada no primeiro pedido.
pub fn request_dims(hwnd: HWND, msg: u32, path: &Path) {
    let slot = DIMS.get_or_init(|| {
        std::thread::spawn(dims_worker);
        DimsSlot { job: Mutex::new(None), ready: Condvar::new() }
    });
    *slot.job.lock().unwrap_or_else(|e| e.into_inner()) = Some((hwnd, msg, path.to_path_buf()));
    slot.ready.notify_one();
}

fn dims_worker() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let Some(slot) = DIMS.get() else { return };
    loop {
        let (hwnd, msg, path) = {
            let mut job = slot.job.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(j) = job.take() {
                    break j;
                }
                job = slot.ready.wait(job).unwrap_or_else(|e| e.into_inner());
            }
        };
        let dims = image_size(&path);
        let done = Box::into_raw(Box::new((path, dims)));
        if unsafe { PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(done as isize)) }.is_err() {
            drop(unsafe { Box::from_raw(done) });
        }
    }
}

/// Largura e altura em pixels, das propriedades do Windows (lê só o cabeçalho). Só para tipos
/// que o Windows considera imagem; o resto nem abre.
fn image_size(path: &Path) -> Option<(u32, u32)> {
    use windows::Win32::Storage::EnhancedStorage::{PKEY_Image_HorizontalSize, PKEY_Image_VerticalSize};
    use windows::Win32::System::Com::StructuredStorage::PropVariantToUInt32;
    use windows::Win32::UI::Shell::AssocGetPerceivedType;
    use windows::Win32::UI::Shell::Common::{PERCEIVED, PERCEIVED_TYPE_IMAGE};
    use windows::Win32::UI::Shell::PropertiesSystem::{GPS_DEFAULT, IPropertyStore, SHGetPropertyStoreFromParsingName};
    let ext = format!(".{}", path.extension()?.to_string_lossy());
    unsafe {
        let mut kind = PERCEIVED::default();
        let mut flags = 0u32;
        AssocGetPerceivedType(&HSTRING::from(ext), &mut kind, &mut flags, None).ok()?;
        if kind != PERCEIVED_TYPE_IMAGE {
            return None;
        }
        let store: IPropertyStore = SHGetPropertyStoreFromParsingName(&HSTRING::from(path.as_os_str()), None, GPS_DEFAULT).ok()?;
        let w = PropVariantToUInt32(&store.GetValue(&PKEY_Image_HorizontalSize).ok()?).ok()?;
        let h = PropVariantToUInt32(&store.GetValue(&PKEY_Image_VerticalSize).ok()?).ok()?;
        (w > 0 && h > 0).then_some((w, h))
    }
}
