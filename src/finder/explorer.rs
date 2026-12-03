//! "Abrir pastas no Finder": as pastas que abririam no Explorador abrem no Finder.
//!
//! - **Win+E**: o comando do Explorador é trocado em HKCU por `arcdockwin.exe --finder`. Ao
//!   desligar, só o nosso comando é apagado; um comando de outro programa nunca é tocado, e o
//!   HKLM fica como está.
//! - **Janelas novas do Explorador** (classe `CabinetWClass`): uma thread vigia com WinEvent. A
//!   janela fica transparente enquanto a pasta é lida por `IShellWindows`. Pasta comum (ou o
//!   Início) vira uma janela do Finder, com o item selecionado se o programa pediu um
//!   ("Mostrar na pasta"), e a do Explorador fecha. Lixeira, Este Computador, Painel de
//!   Controle, rede, interior de `.zip` e janelas com abas ficam no Explorador.
//! - **Shift** segurado quando a janela aparece mantém o Explorador.
//! - Nenhuma janela pode ficar transparente por engano: a saída do dock, o vigia (quando o
//!   dock cai) e o começo da vigia devolvem todas ao normal (`restore_all`).

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, ERROR_SUCCESS, HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    IServiceProvider,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ, RRF_RT_REG_SZ, RegCloseKey, RegDeleteKeyW, RegGetValueW, RegOpenKeyExW,
    RegQueryInfoKeyW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
use windows::Win32::UI::Shell::{
    IFolderView, IPersistFolder2, IShellBrowser, IShellItem, IShellItemArray, IShellWindows, IWebBrowser2,
    SHCreateItemFromIDList, SID_STopLevelBrowser, SIGDN, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH,
    SVGIO_SELECTION, ShellWindows,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE, EVENT_OBJECT_SHOW, FindWindowExW, GA_ROOT, GWL_EXSTYLE,
    GetAncestor, GetClassNameW, GetLayeredWindowAttributes, GetMessageW, GetWindowLongW, IsWindow, IsWindowVisible,
    KillTimer, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, MSG, OBJID_WINDOW, PostMessageW, PostThreadMessageW,
    SetLayeredWindowAttributes, SetTimer, SetWindowLongW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_CLOSE,
    WM_QUIT, WM_TIMER, WS_EX_LAYERED,
};
use windows::core::{Interface, PCWSTR, w};

/// Comando do Win+E (o "abrir nova janela" do Explorador) por usuário.
const WIN_E: PCWSTR = w!(r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow\command");
/// Chaves acima do comando, de baixo para cima: apagadas ao desligar, se ficarem vazias.
const WIN_E_PARENTS: [PCWSTR; 3] = [
    w!(r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell\opennewwindow"),
    w!(r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}\shell"),
    w!(r"Software\Classes\CLSID\{52205fd8-5dfb-447d-801a-d0b52f2e83e1}"),
];
/// O "Início" do Explorador do Windows 11.
const HOME: &str = "::{F874310E-B6B7-47DC-BC84-B9E6B38F5903}";

/// Intervalo da conferência enquanto há janela esperando.
const TICK: u32 = 40;
/// A pasta precisa ficar a mesma por esse tempo antes de decidir (a janela pode passar
/// pelo Início antes de chegar à pasta pedida).
const STABLE: Duration = Duration::from_millis(120);
/// No Início, espera mais: é justamente o lugar por onde a janela passa.
const STABLE_HOME: Duration = Duration::from_millis(450);
/// Sem seleção, espera um pouco por ela ("Mostrar na pasta" seleciona depois de navegar).
const SELECTION_WAIT: Duration = Duration::from_millis(300);
/// Depois disso a janela volta a aparecer e fica no Explorador.
const GIVE_UP: Duration = Duration::from_millis(2500);

/// Thread que vigia (0 = parada; u32::MAX = começando).
static THREAD: AtomicU32 = AtomicU32::new(0);

/// A opção mudou (ou o dock começou): aplica o Win+E e liga ou desliga a vigia.
pub fn config_changed() {
    let on = crate::config::finder_folders();
    set_win_e(on);
    if on {
        start();
    } else {
        stop();
        restore_all();
    }
}

// ---- Win+E -----------------------------------------------------------------------------------

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// O comando padrão do Win+E em HKCU, se houver.
fn win_e_command() -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let err = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, WIN_E, PCWSTR::null(), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut size))
    };
    if err != ERROR_SUCCESS {
        return None;
    }
    let len = (size as usize / 2).saturating_sub(1);
    Some(String::from_utf16_lossy(&buf[..len]))
}

fn is_ours(command: &str) -> bool {
    let c = command.to_lowercase();
    c.contains("arcdockwin") && c.contains("--finder")
}

fn set_win_e(on: bool) {
    let current = win_e_command();
    if on {
        if let Some(c) = &current
            && !is_ours(c)
        {
            crate::log::line(&format!("finder: Win+E já é de outro programa, não mexi: {c}"));
            return;
        }
        let Ok(exe) = std::env::current_exe() else { return };
        let command = wide(&format!("\"{}\" --finder", exe.display()));
        let empty = wide("");
        unsafe {
            let _ = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                WIN_E,
                PCWSTR::null(),
                REG_SZ.0,
                Some(command.as_ptr().cast()),
                (command.len() * 2) as u32,
            );
            // DelegateExecute vazio faz o Windows usar o comando acima em vez do Explorador.
            let _ = RegSetKeyValueW(
                HKEY_CURRENT_USER,
                WIN_E,
                w!("DelegateExecute"),
                REG_SZ.0,
                Some(empty.as_ptr().cast()),
                (empty.len() * 2) as u32,
            );
        }
    } else if current.as_deref().is_some_and(is_ours) {
        unsafe {
            let _ = RegDeleteKeyW(HKEY_CURRENT_USER, WIN_E);
            for key in WIN_E_PARENTS {
                if !is_empty_key(key) || RegDeleteKeyW(HKEY_CURRENT_USER, key) != ERROR_SUCCESS {
                    break;
                }
            }
        }
    }
}

/// A chave existe e não tem subchaves nem valores (seguro de apagar).
unsafe fn is_empty_key(path: PCWSTR) -> bool {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, path, None, KEY_READ, &mut key) != ERROR_SUCCESS {
            return false;
        }
        let (mut subkeys, mut values) = (0u32, 0u32);
        let ok = RegQueryInfoKeyW(
            key,
            None,
            None,
            None,
            Some(&mut subkeys),
            None,
            None,
            Some(&mut values),
            None,
            None,
            None,
            None,
        ) == ERROR_SUCCESS;
        let _ = RegCloseKey(key);
        ok && subkeys == 0 && values == 0
    }
}

// ---- Vigia das janelas do Explorador ---------------------------------------------------------

fn start() {
    if THREAD.compare_exchange(0, u32::MAX, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        std::thread::spawn(watch_thread);
    }
}

fn stop() {
    let tid = THREAD.swap(0, Ordering::AcqRel);
    if tid != 0 && tid != u32::MAX {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

/// Saída do dock: para a vigia e devolve todas as janelas do Explorador ao normal.
pub fn shutdown() {
    stop();
    restore_all();
}

/// Nenhuma janela do Explorador fica transparente: usado na saída do dock, ao desligar a
/// opção, pelo vigia quando o dock cai e no começo da vigia (sobras de uma queda).
pub fn restore_all() {
    for hwnd in cabinets() {
        unsafe { make_visible(hwnd) };
    }
}

/// Janela do Explorador esperando a decisão (transparente enquanto isso).
struct Pending {
    hwnd: isize,
    since: Instant,
    /// Último lugar lido e desde quando ele não muda.
    seen: Option<(Place, Instant)>,
}

#[derive(Clone, PartialEq)]
enum Place {
    /// Pasta comum, com o primeiro item selecionado, se houver.
    Folder(PathBuf, Option<PathBuf>),
    /// O Início do Windows 11.
    Home,
    /// Fica no Explorador.
    Keep,
}

thread_local! {
    static PENDING: RefCell<Vec<Pending>> = const { RefCell::new(Vec::new()) };
    /// Janelas que ficaram no Explorador (não são vigiadas de novo).
    static KEPT: RefCell<HashSet<isize>> = RefCell::new(HashSet::new());
    static TIMER: RefCell<usize> = const { RefCell::new(0) };
}

/// Janelas principais do Explorador abertas agora (visíveis ou não).
fn cabinets() -> Vec<HWND> {
    let mut out = Vec::new();
    let mut prev: Option<HWND> = None;
    while let Ok(h) = unsafe { FindWindowExW(None, prev, w!("CabinetWClass"), None) } {
        if h.is_invalid() {
            break;
        }
        out.push(h);
        prev = Some(h);
    }
    out
}

fn is_cabinet(hwnd: HWND) -> bool {
    unsafe {
        if hwnd.is_invalid() || GetAncestor(hwnd, GA_ROOT) != hwnd {
            return false;
        }
        let mut class = [0u16; 32];
        let n = GetClassNameW(hwnd, &mut class) as usize;
        class[..n] == *"CabinetWClass".encode_utf16().collect::<Vec<_>>()
    }
}

/// Transparente (alfa 0). As janelas do Explorador não usam camada por conta própria.
unsafe fn make_transparent(hwnd: HWND) {
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        SetWindowLongW(hwnd, GWL_EXSTYLE, ex | WS_EX_LAYERED.0 as i32);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
    }
}

/// Desfaz `make_transparent`, se a janela estiver assim.
unsafe fn make_visible(hwnd: HWND) {
    unsafe {
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE);
        if ex & WS_EX_LAYERED.0 as i32 == 0 {
            return;
        }
        let (mut key, mut alpha, mut flags) = (COLORREF(0), 255u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
        let ours = GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags)).is_ok()
            && flags.contains(LWA_ALPHA)
            && alpha == 0;
        if ours {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            SetWindowLongW(hwnd, GWL_EXSTYLE, ex & !(WS_EX_LAYERED.0 as i32));
        }
    }
}

fn watch_thread() {
    unsafe {
        let tid = GetCurrentThreadId();
        if THREAD.compare_exchange(u32::MAX, tid, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return; // desligaram antes de a thread começar
        }
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        // O Windows 11 deixa uma janela do Explorador pronta e escondida, e só a mostra quando
        // uma pasta é aberta; o aviso de "apareceu" chega depois de ela já estar na tela. Por
        // isso as escondidas ficam transparentes desde já, e as visíveis (sobras de uma queda
        // do dock) voltam ao normal.
        for hwnd in cabinets() {
            if IsWindowVisible(hwnd).as_bool() {
                make_visible(hwnd);
            } else {
                make_transparent(hwnd);
            }
        }
        // CREATE, DESTROY, SHOW e HIDE.
        let hook = SetWinEventHook(
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_HIDE,
            None,
            Some(on_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_TIMER && msg.hwnd.is_invalid() {
                tick();
            } else {
                DispatchMessageW(&msg);
            }
        }
        let _ = UnhookWinEvent(hook);
        // Desligado: nenhuma janela fica transparente.
        PENDING.take();
        restore_all();
        CoUninitialize();
    }
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, event: u32, hwnd: HWND, id_object: i32, id_child: i32, _: u32, _: u32) {
    unsafe {
        if id_object != OBJID_WINDOW.0 || id_child != 0 || !is_cabinet(hwnd) {
            return;
        }
        let key = hwnd.0 as isize;
        match event {
            // Janela nova, ainda escondida: já fica transparente.
            EVENT_OBJECT_CREATE => {
                if !IsWindowVisible(hwnd).as_bool() {
                    make_transparent(hwnd);
                }
            }
            // Escondida de novo (o Explorador reaproveita janelas): volta a ser vigiada.
            EVENT_OBJECT_HIDE => {
                KEPT.with_borrow_mut(|k| k.remove(&key));
                PENDING.with_borrow_mut(|p| p.retain(|w| w.hwnd != key));
                make_transparent(hwnd);
            }
            EVENT_OBJECT_SHOW => on_show(hwnd),
            _ => {}
        }
    }
}

unsafe fn on_show(hwnd: HWND) {
    unsafe {
        let key = hwnd.0 as isize;
        if KEPT.with_borrow(|k| k.contains(&key)) || PENDING.with_borrow(|p| p.iter().any(|w| w.hwnd == key)) {
            return;
        }
        if GetAsyncKeyState(VK_SHIFT.0 as i32) < 0 {
            make_visible(hwnd);
            KEPT.with_borrow_mut(|k| k.insert(key));
            return;
        }
        // Transparente até decidir (se já não estava): não pisca se for para o Finder.
        make_transparent(hwnd);
        PENDING.with_borrow_mut(|p| p.push(Pending { hwnd: key, since: Instant::now(), seen: None }));
        TIMER.with_borrow_mut(|t| {
            if *t == 0 {
                *t = SetTimer(None, 0, TICK, None);
            }
        });
    }
}

/// A janela volta a aparecer como estava.
fn reveal_window(p: &Pending) {
    unsafe { make_visible(HWND(p.hwnd as *mut _)) };
}

fn tick() {
    let list = PENDING.take();
    let mut keep_waiting = Vec::new();
    for mut p in list {
        let hwnd = HWND(p.hwnd as *mut _);
        if unsafe { !IsWindow(Some(hwnd)).as_bool() } {
            continue;
        }
        let now = Instant::now();
        let place = unsafe { read_place(hwnd) };
        let Some(place) = place else {
            // A janela ainda não tem pasta.
            if now.duration_since(p.since) > GIVE_UP {
                reveal_window(&p);
                KEPT.with_borrow_mut(|k| k.insert(p.hwnd));
            } else {
                keep_waiting.push(p);
            }
            continue;
        };
        let stable_since = match &p.seen {
            Some((prev, t)) if *prev == place => *t,
            _ => now,
        };
        p.seen = Some((place.clone(), stable_since));
        let stable = now.duration_since(stable_since);
        let decided = match &place {
            Place::Keep => true,
            Place::Home => stable >= STABLE_HOME,
            Place::Folder(_, Some(_)) => stable >= STABLE,
            Place::Folder(_, None) => stable >= SELECTION_WAIT,
        };
        if !decided && now.duration_since(p.since) <= GIVE_UP {
            keep_waiting.push(p);
            continue;
        }
        match place {
            Place::Keep => {
                reveal_window(&p);
                KEPT.with_borrow_mut(|k| k.insert(p.hwnd));
            }
            Place::Home => {
                super::launch(None);
                close(hwnd);
            }
            Place::Folder(folder, selected) => {
                match selected {
                    Some(item) => super::reveal(&item),
                    None => super::launch(Some(&folder)),
                }
                close(hwnd);
            }
        }
    }
    let empty = keep_waiting.is_empty();
    PENDING.set(keep_waiting);
    // Limpa as janelas já fechadas da lista das que ficaram.
    KEPT.with_borrow_mut(|k| k.retain(|&h| unsafe { IsWindow(Some(HWND(h as *mut _))).as_bool() }));
    if empty {
        TIMER.with_borrow_mut(|t| {
            if *t != 0 {
                unsafe {
                    let _ = KillTimer(None, *t);
                }
                *t = 0;
            }
        });
    }
}

fn close(hwnd: HWND) {
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

unsafe fn display_name(item: &IShellItem, kind: SIGDN) -> Option<String> {
    unsafe {
        let name = item.GetDisplayName(kind).ok()?;
        let text = name.to_string().ok();
        CoTaskMemFree(Some(name.0 as *const _));
        text
    }
}

/// Onde a janela do Explorador está. `None`: ainda não dá para saber.
unsafe fn read_place(hwnd: HWND) -> Option<Place> {
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER).ok()?;
        let mut found = None;
        let mut tabs = 0;
        for i in 0..windows.Count().ok()? {
            let Ok(item) = windows.Item(&VARIANT::from(i)) else { continue };
            let Ok(browser) = item.cast::<IWebBrowser2>() else { continue };
            if browser.HWND().map(|h| h.0) != Ok(hwnd.0 as isize) {
                continue;
            }
            tabs += 1;
            found.get_or_insert(browser);
        }
        // Mais de uma aba: a janela já era do usuário; fica como está.
        if tabs > 1 {
            return Some(Place::Keep);
        }
        let browser = found?;
        let shell: IShellBrowser = browser.cast::<IServiceProvider>().ok()?.QueryService(&SID_STopLevelBrowser).ok()?;
        let view: IFolderView = shell.QueryActiveShellView().ok()?.cast().ok()?;
        let folder: IPersistFolder2 = view.GetFolder().ok()?;
        let pidl = folder.GetCurFolder().ok()?;
        let item = SHCreateItemFromIDList::<IShellItem>(pidl);
        CoTaskMemFree(Some(pidl as *const _));
        let item = item.ok()?;
        let Some(path) = display_name(&item, SIGDN_FILESYSPATH) else {
            let parsing = display_name(&item, SIGDN_DESKTOPABSOLUTEPARSING).unwrap_or_default();
            return Some(if parsing.eq_ignore_ascii_case(HOME) { Place::Home } else { Place::Keep });
        };
        let path = PathBuf::from(path);
        // Rede e interior de .zip (o caminho é o do arquivo .zip) ficam no Explorador.
        if path.as_os_str().to_string_lossy().starts_with(r"\\") || !path.is_dir() {
            return Some(Place::Keep);
        }
        let selected = view
            .Items::<IShellItemArray>(SVGIO_SELECTION)
            .ok()
            .and_then(|a| a.GetItemAt(0).ok())
            .and_then(|i| display_name(&i, SIGDN_FILESYSPATH))
            .map(PathBuf::from);
        Some(Place::Folder(path, selected))
    }
}
