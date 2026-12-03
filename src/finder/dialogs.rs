//! Diálogos Abrir/Salvar dos apps no Finder (por fora, sem DLL dentro dos apps).
//!
//! Uma thread do dock vigia com WinEvent os diálogos de arquivo (`#32770` com a vista do shell
//! dentro: o do Windows e os que os apps montam sobre ele). O diálogo fica transparente e o Finder abre uma janela em modo
//! "escolher" (faixa embaixo com o nome, Cancelar e Abrir/Salvar). O caminho escolhido vai para
//! a caixa do nome do diálogo original, que conclui sozinho (extensão padrão, confirmação de
//! substituir, validação: tudo continua sendo do app).
//!
//! - **Shift** segurado quando o diálogo aparece, ou app rodando como administrador: fica o
//!   diálogo original.
//! - Diálogos de escolher pasta e os de botão desconhecido ficam como estão.
//! - Sem piscar: a vista do shell é criada antes de o diálogo aparecer, então ele já fica
//!   transparente ali (`on_create`). Quando aparece, `on_show` confirma ou devolve.
//! - Nenhum diálogo fica invisível por engano: sem uma janela do Finder escolhendo por ele (a
//!   propriedade `PROP` nela) por 1,5 s, ele volta a aparecer. A saída do dock e o vigia (quando
//!   o dock cai) devolvem todos (`restore_all`).

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, COLORREF, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    GetCurrentThreadId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, PCWSTR, w};

/// Propriedade na janela do Finder que escolhe por um diálogo: o HWND dele.
pub const PROP: PCWSTR = w!("ArcDockWin.PickFor");
/// Sem janela do Finder escolhendo por esse tempo, o diálogo volta a aparecer.
const ORPHAN: Duration = Duration::from_millis(1500);
/// Prazo para o Finder abrir a janela (processo novo pode demorar).
const START: Duration = Duration::from_secs(5);
const TICK_MS: u32 = 300;

/// Thread que vigia (0 = parada; u32::MAX = começando).
static THREAD: AtomicU32 = AtomicU32::new(0);

/// Diálogo escondido: quando, e a última vez que uma janela do Finder escolhia por ele.
struct Hidden {
    dialog: HWND,
    since: Instant,
    seen: Option<Instant>,
}

thread_local! {
    static HIDDEN: RefCell<Vec<Hidden>> = const { RefCell::new(Vec::new()) };
    /// Escondidos já na criação, esperando aparecer (`on_show` decide).
    static EARLY: RefCell<Vec<(HWND, Instant)>> = const { RefCell::new(Vec::new()) };
}

/// A opção mudou (ou o dock começou): liga ou desliga a vigia.
pub fn config_changed() {
    if crate::config::finder_dialogs() {
        if THREAD.compare_exchange(0, u32::MAX, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            std::thread::spawn(watch_thread);
        }
    } else {
        stop();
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

/// Saída do dock.
pub fn shutdown() {
    stop();
    restore_all();
}

/// Mostra de novo todo diálogo de arquivo que ficou transparente (de qualquer app).
pub fn restore_all() {
    unsafe extern "system" fn each(h: HWND, _: LPARAM) -> BOOL {
        unsafe {
            if is_file_dialog(h) && is_transparent(h) {
                make_visible(h);
            }
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(0));
    }
}

fn watch_thread() {
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        if THREAD.compare_exchange(u32::MAX, GetCurrentThreadId(), Ordering::AcqRel, Ordering::Acquire).is_err() {
            return;
        }
        // Sobra de uma vez em que o dock caiu com um diálogo escondido.
        restore_all();
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let create = SetWinEventHook(EVENT_OBJECT_CREATE, EVENT_OBJECT_CREATE, None, Some(on_create), 0, 0, flags);
        let show = SetWinEventHook(EVENT_OBJECT_SHOW, EVENT_OBJECT_SHOW, None, Some(on_show), 0, 0, flags);
        let fg = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_foreground), 0, 0, flags);
        let timer = SetTimer(None, 0, TICK_MS, Some(tick));
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
        let _ = KillTimer(None, timer);
        let _ = UnhookWinEvent(create);
        let _ = UnhookWinEvent(show);
        let _ = UnhookWinEvent(fg);
        HIDDEN.with_borrow_mut(|list| {
            for h in list.drain(..) {
                make_visible(h.dialog);
            }
        });
        EARLY.with_borrow_mut(|list| {
            for (d, _) in list.drain(..) {
                make_visible(d);
            }
        });
    }
}

/// A vista do shell nasceu dentro de um diálogo ainda escondido: ele fica transparente já,
/// antes de aparecer (senão o diálogo do Windows pisca antes do Finder).
unsafe extern "system" fn on_create(_: HWINEVENTHOOK, _: u32, hwnd: HWND, obj: i32, child: i32, _: u32, _: u32) {
    if hwnd.is_invalid() || obj != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 {
        return;
    }
    let c = class(hwnd);
    if c != "DUIViewWndClassName" && c != "SHELLDLL_DefView" {
        return;
    }
    unsafe {
        let root = GetAncestor(hwnd, GA_ROOT);
        if root.is_invalid() || root == hwnd || class(root) != "#32770" || IsWindowVisible(root).as_bool() {
            return;
        }
        if EARLY.with_borrow(|l| l.iter().any(|(d, _)| *d == root)) || HIDDEN.with_borrow(|l| l.iter().any(|h| h.dialog == root)) {
            return;
        }
        if GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000 != 0 || elevated(root) || GetWindowLongW(root, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 != 0 {
            return;
        }
        make_transparent(root);
        EARLY.with_borrow_mut(|l| l.push((root, Instant::now())));
    }
}

unsafe extern "system" fn on_show(_: HWINEVENTHOOK, _: u32, hwnd: HWND, obj: i32, child: i32, _: u32, _: u32) {
    if hwnd.is_invalid() || obj != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 {
        return;
    }
    // Escondido na criação: daqui em diante, se não for para o Finder, volta a aparecer.
    let early = EARLY.with_borrow_mut(|l| {
        let n = l.len();
        l.retain(|(d, _)| *d != hwnd);
        l.len() != n
    });
    let give_back = || {
        if early {
            unsafe { make_visible(hwnd) };
        }
    };
    unsafe {
        if HIDDEN.with_borrow(|l| l.iter().any(|h| h.dialog == hwnd)) {
            return;
        }
        if !is_file_dialog(hwnd) {
            give_back();
            return;
        }
        // Shift segurado: o diálogo do Windows.
        if GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000 != 0 || elevated(hwnd) {
            give_back();
            return;
        }
        let Some(save) = kind(hwnd) else {
            give_back();
            return;
        };
        let name = if save { name_text(hwnd) } else { String::new() };
        let title = text(hwnd);
        make_transparent(hwnd);
        if !super::pick(hwnd, save, &name, &title) {
            make_visible(hwnd);
            return;
        }
        HIDDEN.with_borrow_mut(|l| l.push(Hidden { dialog: hwnd, since: Instant::now(), seen: None }));
    }
}

/// O app foi para a frente (o Windows ativa o diálogo dele): traz a janela do Finder.
unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    let hidden = HIDDEN.with_borrow(|l| l.iter().any(|h| h.dialog == hwnd));
    if hidden && let Some(picker) = picker_for(hwnd) {
        unsafe {
            SwitchToThisWindow(picker, true);
        }
    }
}

unsafe extern "system" fn tick(_: HWND, _: u32, _: usize, _: u32) {
    let now = Instant::now();
    // Escondido na criação e nunca apareceu (ou apareceu sem aviso): volta ao normal.
    let stale: Vec<HWND> = EARLY.with_borrow_mut(|list| {
        let mut stale = Vec::new();
        list.retain(|&(d, t)| {
            let keep = unsafe { IsWindow(Some(d)) }.as_bool() && now - t < START;
            if !keep {
                stale.push(d);
            }
            keep
        });
        stale
    });
    for d in stale {
        if unsafe { IsWindow(Some(d)) }.as_bool() {
            unsafe { make_visible(d) };
        }
    }
    let back: Vec<HWND> = HIDDEN.with_borrow_mut(|list| {
        let mut back = Vec::new();
        list.retain_mut(|h| {
            if !unsafe { IsWindow(Some(h.dialog)) }.as_bool() {
                return false;
            }
            if picker_for(h.dialog).is_some() {
                h.seen = Some(now);
                return true;
            }
            let orphan = match h.seen {
                Some(t) => now - t > ORPHAN,
                None => now - h.since > START,
            };
            if orphan {
                back.push(h.dialog);
            }
            !orphan
        });
        back
    });
    for d in back {
        unsafe { make_visible(d) };
    }
}

/// Janela do Finder escolhendo pelo diálogo.
fn picker_for(dialog: HWND) -> Option<HWND> {
    struct Find {
        dialog: HWND,
        found: Option<HWND>,
    }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let f = &mut *(lp.0 as *mut Find);
            if GetPropW(h, PROP).0 == f.dialog.0 {
                f.found = Some(h);
                return BOOL(0);
            }
        }
        BOOL(1)
    }
    let mut f = Find { dialog, found: None };
    let mut prev = None;
    // Só as janelas do Finder (a busca por classe é barata).
    unsafe {
        while let Ok(h) = FindWindowExW(None, prev, w!("ArcDockWinFinder"), None) {
            if h.is_invalid() {
                break;
            }
            let _ = each(h, LPARAM(&mut f as *mut _ as isize));
            if f.found.is_some() {
                break;
            }
            prev = Some(h);
        }
    }
    f.found
}

// ---- O diálogo ---------------------------------------------------------------------------

fn class(h: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

fn text(h: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(h, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

/// Diálogo de arquivo: `#32770` de topo com a vista do shell dentro. Vale para o do Windows
/// (IFileDialog, com o `DUIViewWndClassName`), o estilo antigo e os montados pelo próprio app
/// sobre ele (AutoCAD e outros), que têm o `SHELLDLL_DefView` direto no diálogo.
unsafe fn is_file_dialog(h: HWND) -> bool {
    unsafe {
        let has = |cls: PCWSTR| FindWindowExW(Some(h), None, cls, None).is_ok_and(|c| !c.is_invalid());
        class(h) == "#32770" && GetAncestor(h, GA_ROOT) == h && (has(w!("DUIViewWndClassName")) || has(w!("SHELLDLL_DefView")))
    }
}

/// Salvar (true) ou Abrir (false), pelo texto do botão OK. Outro botão (escolher pasta,
/// idioma desconhecido): None, fica o diálogo do Windows.
unsafe fn kind(dialog: HWND) -> Option<bool> {
    let ok = unsafe { GetDlgItem(Some(dialog), 1) }.ok()?;
    let t = text(ok).replace('&', "").to_lowercase();
    const OPEN: [&str; 8] = ["abrir", "open", "öffnen", "ouvrir", "apri", "開啟", "打开", "開く"];
    const SAVE: [&str; 8] = ["salvar", "save", "guardar", "speichern", "enregistrer", "salva", "儲存", "保存"];
    if SAVE.iter().any(|w| t.starts_with(w)) {
        Some(true)
    } else if OPEN.iter().any(|w| t.starts_with(w)) {
        Some(false)
    } else {
        None
    }
}

/// Caixa do nome do arquivo: a do controle 1148 (Abrir: ComboBoxEx32 › ComboBox › Edit), 1001
/// (Salvar e diálogos de apps) ou 1152 (estilo antigo); sem elas, o primeiro Edit.
pub(crate) fn name_edit(dialog: HWND) -> Option<HWND> {
    struct Found {
        by_id: Option<HWND>,
        first: Option<HWND>,
    }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let f = &mut *(lp.0 as *mut Found);
            if class(h) == "Edit" {
                f.first.get_or_insert(h);
                // O Edit ou um dos pais dele (até 3 níveis) tem o id da caixa do nome.
                let mut p = h;
                for _ in 0..3 {
                    let id = GetDlgCtrlID(p);
                    if id == 1148 || id == 1001 || id == 1152 {
                        f.by_id = Some(h);
                        return BOOL(0);
                    }
                    match GetParent(p) {
                        Ok(up) if !up.is_invalid() => p = up,
                        _ => break,
                    }
                }
            }
            BOOL(1)
        }
    }
    let mut f = Found { by_id: None, first: None };
    unsafe {
        let _ = EnumChildWindows(Some(dialog), Some(each), LPARAM(&mut f as *mut _ as isize));
    }
    f.by_id.or(f.first)
}

/// Nome sugerido pelo app (Salvar).
fn name_text(dialog: HWND) -> String {
    let Some(edit) = name_edit(dialog) else { return String::new() };
    let mut buf = [0u16; 1024];
    let mut n = 0usize;
    unsafe {
        let _ = SendMessageTimeoutW(
            edit,
            WM_GETTEXT,
            WPARAM(buf.len()),
            LPARAM(buf.as_mut_ptr() as isize),
            SMTO_ABORTIFHUNG,
            500,
            Some(&mut n),
        );
    }
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

/// O app do diálogo roda como administrador (ou não dá para saber): fica o do Windows.
fn elevated(h: HWND) -> bool {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return true };
        let mut token = HANDLE::default();
        let ok = OpenProcessToken(process, TOKEN_QUERY, &mut token).is_ok();
        let _ = CloseHandle(process);
        if !ok {
            return true;
        }
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let got = GetTokenInformation(token, TokenElevation, Some(&mut e as *mut _ as *mut c_void), size_of::<TOKEN_ELEVATION>() as u32, &mut len);
        let _ = CloseHandle(token);
        got.is_err() || e.TokenIsElevated != 0
    }
}

fn is_transparent(h: HWND) -> bool {
    unsafe {
        if GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 == 0 {
            return false;
        }
        let (mut key, mut alpha, mut flags) = (COLORREF(0), 0u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
        GetLayeredWindowAttributes(h, Some(&mut key), Some(&mut alpha), Some(&mut flags)).is_ok() && flags.0 & LWA_ALPHA.0 != 0 && alpha == 0
    }
}

unsafe fn make_transparent(h: HWND) {
    unsafe {
        let ex = GetWindowLongW(h, GWL_EXSTYLE);
        SetWindowLongW(h, GWL_EXSTYLE, ex | WS_EX_LAYERED.0 as i32);
        let _ = SetLayeredWindowAttributes(h, COLORREF(0), 0, LWA_ALPHA);
    }
}

/// Volta a mostrar o diálogo (opaco; o diálogo do Windows não é em camadas).
pub(crate) unsafe fn make_visible(h: HWND) {
    unsafe {
        let _ = SetLayeredWindowAttributes(h, COLORREF(0), 255, LWA_ALPHA);
        let ex = GetWindowLongW(h, GWL_EXSTYLE);
        SetWindowLongW(h, GWL_EXSTYLE, ex & !(WS_EX_LAYERED.0 as i32));
    }
}
