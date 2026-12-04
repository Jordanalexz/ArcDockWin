//! Botões estilo Mac (semáforo: fechar, minimizar, ampliar) nas janelas dos outros programas.
//!
//! Três peças: a carregadora (DLL fixa e mínima que o Windows injeta pelo gancho), a DLL de
//! verdade (que a carregadora carrega dentro do programa e faz todo o trabalho visual) e este
//! módulo, o "shell" no dock. Os crates das DLLs ficam em `macbuttons/` na raiz do
//! repositório; o `build.rs` compila os dois e o dock os leva embutidos.
//!
//! O shell roda numa thread própria, que só existe com a opção ligada:
//! - descobre janelas por `SetWinEventHook` fora de contexto (criação e exibição, pegando a
//!   janela ainda escondida) e pela troca de janela em primeiro plano; na partida, `EnumWindows`;
//! - filtra processo e janela (`filter.rs`) e instala `WH_GETMESSAGE` **por thread** (nunca
//!   global), com a carregadora como módulo, e acorda a thread com `WM_NULL`;
//! - guarda o gancho por thread com a hora de criação da thread, e a decisão por processo com
//!   a hora de criação do processo: o Windows reaproveita IDs;
//! - programas de 32 bits: o gancho é pedido ao hospedeiro de 32 bits (`host.rs`), que só é
//!   iniciado quando aparece o primeiro desses programas.
//!
//! Programas elevados ficam com o ajudante de administrador (`admin.rs`), que roda este mesmo
//! shell num processo elevado, só para eles.
//!
//! Desligar: publica "desligado" na memória compartilhada, manda desfazer a todas as janelas
//! marcadas e solta os ganchos. Fechar o dock (ou reiniciar) só solta os ganchos: as janelas
//! ficam com a barra (a DLL continua presa nelas) e o dock seguinte assume. Nos dois casos o
//! hospedeiro de 32 bits, se estiver rodando, sai junto.

pub mod admin;
mod files;
mod filter;
mod host;

#[path = "../../macbuttons/shared.rs"]
pub(crate) mod shared;

#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{CloseHandle, FreeLibrary, GetLastError, HANDLE, HMODULE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_STATISTICS, TokenStatistics};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, GetThreadTimes, OpenProcessToken, OpenThread,
    THREAD_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND, EnumWindows, GA_ROOT,
    GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW, GetForegroundWindow, GetMessageW, GetPropW, GetWindowLongW,
    GW_CHILD, GW_HWNDNEXT, GetWindow, GetWindowRect, GetWindowThreadProcessId, HHOOK, HOOKPROC, IsWindow, IsWindowVisible, MSG, OBJID_WINDOW,
    PM_NOREMOVE, PeekMessageW, PostMessageW, PostThreadMessageW, RegisterWindowMessageW, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, SetWindowsHookExW, UnhookWindowsHookEx, WH_GETMESSAGE, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_APP, WM_NULL, WS_CAPTION, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_THICKFRAME, WM_NCHITTEST,
};
use windows::core::{BOOL, PCSTR, PCWSTR};

use filter::{Filter, ENGINE_CLASSES};
use shared::{LOADER_PROC, PROP_W, UNDO_MSG_W};

/// Mensagem para a thread do shell: parar (`wParam` 1 = desfazer nas janelas, 0 = só soltar).
const WM_STOP: u32 = WM_APP + 0x4D0;
const ERROR_MOD_NOT_FOUND: u32 = 126;
/// Barra mínima no pré-filtro (a DLL confere de novo com 20 a 90 pt).
const MIN_CAPTION_PX: i32 = 18;
/// Acima disso, limpa da tabela as threads e processos que já morreram.
const PRUNE_AT: usize = 256;

struct Running {
    thread_id: u32,
    handle: JoinHandle<()>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
/// O aviso da tabela de ganchos cheia já foi dado nesta execução do dock (64 e 32 bits).
static WARNED_FULL: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];

/// Liga ou desliga conforme a opção (na partida e quando ela muda).
pub fn config_changed() {
    if crate::config::mac_buttons() {
        start();
        admin::launch();
    } else {
        stop(true);
    }
}

/// Saída do dock: solta os ganchos sem desfazer (reinício não tira a barra das janelas).
pub fn shutdown() {
    stop(false);
}

fn start() {
    let Ok(mut running) = RUNNING.lock() else { return };
    if running.is_some() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || run(tx));
    if let Ok(thread_id) = rx.recv() {
        *running = Some(Running { thread_id, handle });
    }
}

fn stop(undo: bool) {
    let Some(r) = RUNNING.lock().ok().and_then(|mut g| g.take()) else { return };
    unsafe {
        let _ = PostThreadMessageW(r.thread_id, WM_STOP, WPARAM(undo as usize), LPARAM(0));
    }
    let _ = r.handle.join();
}

/// Gancho de uma thread, com a hora de criação da thread.
struct ThreadHook {
    hook: Hook,
    created: u64,
}

enum Hook {
    /// Instalado pelo dock (programa de 64 bits).
    Local(HHOOK),
    /// Instalado pelo hospedeiro de 32 bits.
    Host,
    /// Falhou: não tentar de novo para esta mesma thread.
    Failed,
}

struct Shell {
    loader: HMODULE,
    proc: HOOKPROC,
    filter: Filter,
    threads: HashMap<u32, ThreadHook>,
    /// PID → (hora de criação, permitido).
    procs: HashMap<u32, (u64, bool)>,
    /// Tabela de DLLs de gancho cheia (erro 126): não tenta mais, separado por bits.
    full64: bool,
    full32: bool,
    host: host::Host,
    own_pid: u32,
}

thread_local! {
    static SHELL: RefCell<Option<Shell>> = const { RefCell::new(None) };
}

fn run(ready: std::sync::mpsc::Sender<u32>) {
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE); // cria a fila antes de publicar o id
        let _ = ready.send(GetCurrentThreadId());

        let Some((map, dlls)) = setup() else { return };
        let Some(shell) = Shell::new(&dlls) else {
            map.publish(None);
            return;
        };
        SHELL.with(|s| *s.borrow_mut() = Some(shell));

        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let hooks = [
            SetWinEventHook(EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, None, Some(on_event), 0, 0, flags),
            SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_event), 0, 0, flags),
        ];
        let _ = EnumWindows(Some(enum_proc), LPARAM(0));

        let mut undo = false;
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !msg.hwnd.is_invalid() {
                continue;
            }
            if msg.message == WM_STOP {
                undo = msg.wParam.0 != 0;
                break;
            }
            if msg.message == host::WM_HOST_READY {
                let hwnd = HWND(msg.wParam.0 as *mut _);
                let pid = msg.lParam.0 as u32;
                let ready = SHELL.with(|s| s.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(|sh| sh.host.ready(hwnd, pid))));
                // As janelas de 32 bits vistas enquanto ele iniciava.
                if ready == Some(true) {
                    let _ = EnumWindows(Some(enum_proc), LPARAM(0));
                }
            }
        }

        for h in hooks {
            if !h.is_invalid() {
                let _ = UnhookWinEvent(h);
            }
        }
        if undo {
            map.publish(None);
            undo_all();
        }
        if let Some(shell) = SHELL.with(|s| s.borrow_mut().take()) {
            shell.release(undo);
        }
        drop(map);
    }
}

/// Grava as DLLs e publica o caminho na memória compartilhada.
fn setup() -> Option<(files::SharedMap, files::Dlls)> {
    let dlls = match files::prepare() {
        Ok(d) => d,
        Err(e) => {
            crate::log::line(&format!("botões Mac: não deu para gravar as DLLs ({e})"));
            return None;
        }
    };
    let Some(map) = files::SharedMap::create() else {
        crate::log::line("botões Mac: não deu para criar a memória compartilhada");
        return None;
    };
    map.publish(Some(&dlls));
    Some((map, dlls))
}

impl Shell {
    fn new(dlls: &files::Dlls) -> Option<Shell> {
        unsafe {
            let path: Vec<u16> = dlls.loader64.as_os_str().encode_wide_nul();
            let loader = LoadLibraryW(PCWSTR(path.as_ptr())).ok()?;
            let Some(p) = GetProcAddress(loader, PCSTR(LOADER_PROC.as_ptr())) else {
                let _ = FreeLibrary(loader);
                return None;
            };
            Some(Shell {
                loader,
                proc: std::mem::transmute::<unsafe extern "system" fn() -> isize, HOOKPROC>(p),
                filter: Filter::new(),
                threads: HashMap::new(),
                procs: HashMap::new(),
                full64: false,
                full32: false,
                host: host::Host::new(dlls.hook32.clone(), GetCurrentThreadId()),
                own_pid: GetCurrentProcessId(),
            })
        }
    }

    /// Solta os ganchos; `undo` também manda o hospedeiro soltar os dele (sem `undo` eles
    /// somem quando o hospedeiro sai, e as janelas tratadas ficam como estão).
    fn release(self, undo: bool) {
        unsafe {
            for t in self.threads.values() {
                if let Hook::Local(h) = t.hook {
                    let _ = UnhookWindowsHookEx(h);
                }
            }
            let _ = FreeLibrary(self.loader);
        }
        self.host.quit(undo);
    }

    /// A janela merece a barra? Se sim, garante o gancho na thread dela.
    unsafe fn consider(&mut self, hwnd: HWND, creating: bool) {
        unsafe {
            if hwnd.is_invalid() || !IsWindow(Some(hwnd)).as_bool() || GetAncestor(hwnd, GA_ROOT) != hwnd {
                return;
            }
            let mut pid = 0u32;
            let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if tid == 0 || pid == self.own_pid || pid == self.host.pid() {
                return;
            }
            let known = self.procs.get(&pid).copied();
            let Some(info) = self.filter.process(pid, |created| known.filter(|k| k.0 == created).map(|k| k.1)) else {
                return;
            };
            let mut allowed = info.allowed;
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            // Janela de motor de jogo ou tela cheia sem borda: o processo inteiro sai.
            if allowed && (is_engine_class(hwnd) || (!creating && IsWindowVisible(hwnd).as_bool() && filter::borderless_fullscreen(hwnd, style))) {
                allowed = false;
            }
            self.remember(pid, info.created, allowed);
            if !allowed || !candidate(hwnd, style, ex, creating) || !quiet() {
                return;
            }
            self.hook_thread(tid, hwnd, info.wow64);
        }
    }

    fn remember(&mut self, pid: u32, created: u64, allowed: bool) {
        if self.procs.len() > PRUNE_AT {
            // Recomeça: as decisões são baratas de refazer.
            self.procs.clear();
        }
        self.procs.insert(pid, (created, allowed));
    }

    unsafe fn hook_thread(&mut self, tid: u32, hwnd: HWND, wow64: bool) {
        unsafe {
            if (wow64 && self.full32) || (!wow64 && self.full64) {
                return;
            }
            let Some(created) = thread_created(tid) else { return };
            if self.threads.get(&tid).is_some_and(|t| t.created == created) {
                return;
            }
            if self.threads.len() > PRUNE_AT {
                self.prune();
            }
            if wow64 {
                self.hook_thread32(tid, created, hwnd);
                return;
            }
            let hook = SetWindowsHookExW(WH_GETMESSAGE, self.proc, Some(self.loader.into()), tid);
            match hook {
                Ok(h) => {
                    self.threads.insert(tid, ThreadHook { hook: Hook::Local(h), created });
                    // O Windows só carrega a DLL quando a thread puxa uma mensagem.
                    let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
                }
                Err(_) if GetLastError().0 == ERROR_MOD_NOT_FOUND => {
                    self.full64 = true;
                    warn_table_full(64);
                }
                Err(_) => {
                    self.threads.insert(tid, ThreadHook { hook: Hook::Failed, created });
                }
            }
        }
    }

    /// Programa de 32 bits: o gancho vem do hospedeiro (que também acorda a janela).
    fn hook_thread32(&mut self, tid: u32, created: u64, hwnd: HWND) {
        let hook = match self.host.hook(tid, hwnd) {
            host::Reply::Code(0) => Hook::Host,
            host::Reply::Code(ERROR_MOD_NOT_FOUND) => {
                self.full32 = true;
                warn_table_full(32);
                return;
            }
            host::Reply::Code(_) | host::Reply::Busy => Hook::Failed,
            host::Reply::NotReady => return,
            host::Reply::Died => {
                // Os ganchos dele foram junto: pedir de novo ao próximo hospedeiro.
                self.threads.retain(|_, t| !matches!(t.hook, Hook::Host));
                return;
            }
        };
        self.threads.insert(tid, ThreadHook { hook, created });
    }

    /// Esquece threads que já morreram (o gancho delas o Windows já soltou).
    fn prune(&mut self) {
        self.threads.retain(|&tid, t| thread_created(tid) == Some(t.created));
    }
}

trait EncodeWideNul {
    fn encode_wide_nul(&self) -> Vec<u16>;
}

impl EncodeWideNul for std::ffi::OsStr {
    fn encode_wide_nul(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(Some(0)).collect()
    }
}

fn thread_created(tid: u32) -> Option<u64> {
    unsafe {
        let h = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, false, tid).ok()?;
        let (mut c, mut e, mut k, mut u) = Default::default();
        let ok = GetThreadTimes(h, &mut c, &mut e, &mut k, &mut u).is_ok();
        let _ = CloseHandle(h);
        ok.then(|| filter::file_time(c))
    }
}

fn class_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

fn is_engine_class(hwnd: HWND) -> bool {
    let class = class_of(hwnd);
    ENGINE_CLASSES.iter().any(|c| class.starts_with(c))
}

/// Filtro de janela do shell (§2.2): raiz, sem `WS_CHILD`/`WS_EX_TOOLWINDOW`, e barra padrão
/// completa e com altura ou barra própria com os botões do programa no canto (modo cobrir da
/// DLL). Ainda escondida (criação), aceita barra ou borda de redimensionar.
unsafe fn candidate(hwnd: HWND, style: u32, ex: u32, creating: bool) -> bool {
    if style & WS_CHILD.0 != 0 || ex & WS_EX_TOOLWINDOW.0 != 0 {
        return false;
    }
    let caption = style & WS_CAPTION.0 == WS_CAPTION.0;
    if creating {
        return (caption || style & WS_THICKFRAME.0 != 0) && ex & WS_EX_NOACTIVATE.0 == 0;
    }
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let mut wr = Default::default();
        let mut pt = Default::default();
        if GetWindowRect(hwnd, &mut wr).is_err() || !ClientToScreen(hwnd, &mut pt).as_bool() {
            return false;
        }
        (caption && pt.y - wr.top >= MIN_CAPTION_PX) || own_buttons(hwnd, wr)
    }
}

/// Barra própria: a janela diz que há um botão dela (minimizar, ampliar ou fechar) perto do
/// canto de cima à direita? (O Windows 11 exige isso para o menu de encaixe.) Se ela mesma
/// não diz, pergunta às filhas visíveis naquele ponto: o Teams novo põe os botões numa filha.
unsafe fn own_buttons(hwnd: HWND, wr: RECT) -> bool {
    const HT_BUTTONS: [usize; 3] = [8, 9, 20]; // HTMINBUTTON, HTMAXBUTTON, HTCLOSE
    unsafe {
        let mut r = wr;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut r as *mut RECT).cast(), size_of::<RECT>() as u32);
        let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
        let (x, y) = (r.right - (12.0 * s) as i32, r.top.max(0) + (8.0 * s) as i32);
        let lp = ((((y as u32) & 0xFFFF) << 16) | ((x as u32) & 0xFFFF)) as isize;
        let ask = |w: HWND| {
            let mut res = 0usize;
            let ok = SendMessageTimeoutW(w, WM_NCHITTEST, WPARAM(0), LPARAM(lp), SMTO_ABORTIFHUNG, 100, Some(&mut res));
            ok.0 != 0 && HT_BUTTONS.contains(&res)
        };
        if ask(hwnd) {
            return true;
        }
        let mut child = GetWindow(hwnd, GW_CHILD).ok();
        for _ in 0..16 {
            let Some(c) = child else { break };
            let mut cr = RECT::default();
            if IsWindowVisible(c).as_bool()
                && GetWindowRect(c, &mut cr).is_ok()
                && (cr.left..cr.right).contains(&x)
                && (cr.top..cr.bottom).contains(&y)
                && ask(c)
            {
                return true;
            }
            child = GetWindow(c, GW_HWNDNEXT).ok();
        }
        false
    }
}

/// Nada de gancho novo com jogo em tela cheia exclusiva, apresentação ou "ocupado" (este
/// último não conta quando a janela da frente é do próprio dock, que cobre a tela).
fn quiet() -> bool {
    let Ok(state) = (unsafe { SHQueryUserNotificationState() }) else { return true };
    if state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE {
        return false;
    }
    if state == QUNS_BUSY {
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
        return pid == unsafe { GetCurrentProcessId() };
    }
    true
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, event: u32, hwnd: HWND, object: i32, child: i32, _: u32, _: u32) {
    if object != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 {
        return;
    }
    let creating = match event {
        EVENT_OBJECT_CREATE => true,
        EVENT_OBJECT_SHOW | EVENT_SYSTEM_FOREGROUND => false,
        _ => return,
    };
    // try_borrow_mut: esperas dentro do tratamento podem entregar outro evento.
    SHELL.with(|s| {
        if let Ok(mut g) = s.try_borrow_mut()
            && let Some(shell) = g.as_mut()
        {
            unsafe { shell.consider(hwnd, creating) };
        }
    });
}

unsafe extern "system" fn enum_proc(hwnd: HWND, _: LPARAM) -> BOOL {
    SHELL.with(|s| {
        if let Ok(mut g) = s.try_borrow_mut()
            && let Some(shell) = g.as_mut()
        {
            unsafe { shell.consider(hwnd, false) };
        }
    });
    BOOL(1)
}

/// Manda desfazer a todas as janelas marcadas (de qualquer cópia da DLL).
fn undo_all() {
    unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            // O ajudante de administrador só desfaz nas janelas elevadas (as outras são do dock).
            if !GetPropW(hwnd, PCWSTR(PROP_W.as_ptr())).is_invalid() && (!admin::is_admin() || filter::window_elevated(hwnd)) {
                (*(lp.0 as *mut Vec<HWND>)).push(hwnd);
            }
        }
        BOOL(1)
    }
    let mut marked: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut marked as *mut Vec<HWND> as isize));
        let msg = RegisterWindowMessageW(PCWSTR(UNDO_MSG_W.as_ptr()));
        for hwnd in marked {
            let mut r = 0usize;
            SendMessageTimeoutW(hwnd, msg, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 300, Some(&mut r));
        }
    }
}

/// Tabela de DLLs de gancho cheia: avisa uma vez por login (no log do dock), com marca
/// separada para 64 e 32 bits.
fn warn_table_full(bits: u32) {
    if WARNED_FULL[(bits == 32) as usize].swap(true, Ordering::Relaxed) {
        return;
    }
    let login = login_id().unwrap_or_default();
    let mark = files::dir().join(format!("tabela-cheia-{bits}.txt"));
    if std::fs::read_to_string(&mark).is_ok_and(|s| s.trim() == login) {
        return;
    }
    let _ = std::fs::write(&mark, &login);
    crate::log::line(&format!(
        "botões Mac: o Windows não aceita mais DLLs de gancho de {bits} bits nesta sessão (erro 126); \
         programas de {bits} bits novos ficam sem os botões até sair e entrar no Windows"
    ));
}

/// Identificador do login atual (`AuthenticationId` do token).
fn login_id() -> Option<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut stats = TOKEN_STATISTICS::default();
        let mut len = 0u32;
        let r = GetTokenInformation(
            token,
            TokenStatistics,
            Some((&mut stats as *mut TOKEN_STATISTICS).cast()),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        r.ok()?;
        Some(format!("{:08x}{:08x}", stats.AuthenticationId.HighPart, stats.AuthenticationId.LowPart))
    }
}
