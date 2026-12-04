//! Varredura das janelas da thread e o gancho local que pega a janela antes de aparecer.
//!
//! - O gancho da carregadora chama `on_message` a cada mensagem; a varredura
//!   (`EnumThreadWindows`) roda no máximo a cada 400 ms por thread. A marca de tempo fica
//!   numa TLS pedida ao Windows (`TlsAlloc`), nunca em `thread_local!`.
//! - Na primeira varredura de cada thread entra um `WH_CALLWNDPROCRET` local, sem módulo
//!   (não ocupa lugar na tabela de DLLs de gancho), que vê `WM_SHOWWINDOW` e
//!   `WM_WINDOWPOSCHANGING` com `SWP_SHOWWINDOW`: a barra já entra na primeira aparição.
//! - Esta cópia da DLL "ficou velha" (o dock publicou outra) ou o recurso foi desligado
//!   (caminho vazio): para de tratar janelas novas e solta o gancho local.

use core::ffi::c_void;
use core::ptr::{null_mut, read_volatile};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

use crate::ffi::*;
use crate::shared::{HIT_MSG_W, MAGIC, MAP_NAME_ADMIN_W, MAP_NAME_W, PATH_LEN, SIZE, Shared, UNDO_MSG_W};

const SCAN_MS: u32 = 400;

static TLS_TICK: AtomicU32 = AtomicU32::new(TLS_OUT_OF_INDEXES);
static TLS_HOOK: AtomicU32 = AtomicU32::new(TLS_OUT_OF_INDEXES);
static PINNED: AtomicBool = AtomicBool::new(false);
static UNDO_MSG: AtomicU32 = AtomicU32::new(0);
static HIT_MSG: AtomicU32 = AtomicU32::new(0);

static VIEW: AtomicPtr<Shared> = AtomicPtr::new(null_mut());
static NEXT_TRY: AtomicU32 = AtomicU32::new(0);
/// Geração já conferida e o resultado (esta cópia é a publicada?).
static GEN_SEEN: AtomicU32 = AtomicU32::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(true);

/// No `DllMain`: os índices de TLS.
pub unsafe fn init() -> bool {
    unsafe {
        let a = TlsAlloc();
        let b = TlsAlloc();
        if a == TLS_OUT_OF_INDEXES || b == TLS_OUT_OF_INDEXES {
            return false;
        }
        TLS_TICK.store(a, Ordering::Relaxed);
        TLS_HOOK.store(b, Ordering::Relaxed);
    }
    true
}

/// Mensagem registrada de desfazer.
pub fn undo_msg() -> u32 {
    let m = UNDO_MSG.load(Ordering::Relaxed);
    if m != 0 {
        return m;
    }
    let m = unsafe { RegisterWindowMessageW(UNDO_MSG_W.as_ptr()) };
    UNDO_MSG.store(m, Ordering::Relaxed);
    m
}

/// Mensagem registrada de "qual círculo há aqui?".
pub fn hit_msg() -> u32 {
    let m = HIT_MSG.load(Ordering::Relaxed);
    if m != 0 {
        return m;
    }
    let m = unsafe { RegisterWindowMessageW(HIT_MSG_W.as_ptr()) };
    HIT_MSG.store(m, Ordering::Relaxed);
    m
}

pub unsafe fn on_message() {
    unsafe {
        pin();
        if !active() {
            drop_local_hook();
            return;
        }
        let tls = TLS_TICK.load(Ordering::Relaxed);
        let now = GetTickCount();
        let last = TlsGetValue(tls) as usize as u32;
        if last != 0 && now.wrapping_sub(last) < SCAN_MS {
            return;
        }
        TlsSetValue(tls, (now | 1) as usize as *mut c_void);
        ensure_local_hook();
        crate::color::load_settings_once();
        EnumThreadWindows(GetCurrentThreadId(), enum_proc, 0);
    }
}

unsafe extern "system" fn enum_proc(hwnd: Hwnd, _: isize) -> i32 {
    unsafe { crate::win::try_treat(hwnd, false) };
    1
}

/// Prende a DLL ao processo: descarregar com janelas subclassificadas travaria o programa.
unsafe fn pin() {
    if PINNED.swap(true, Ordering::Relaxed) {
        return;
    }
    let mut m: Handle = null_mut();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            on_message as *const () as *const u16,
            &mut m,
        );
    }
}

unsafe fn ensure_local_hook() {
    unsafe {
        let tls = TLS_HOOK.load(Ordering::Relaxed);
        if !TlsGetValue(tls).is_null() {
            return;
        }
        let h = SetWindowsHookExW(WH_CALLWNDPROCRET, ret_proc, null_mut(), GetCurrentThreadId());
        if !h.is_null() {
            TlsSetValue(tls, h);
        }
    }
}

unsafe fn drop_local_hook() {
    unsafe {
        let tls = TLS_HOOK.load(Ordering::Relaxed);
        let h = TlsGetValue(tls);
        if !h.is_null() {
            UnhookWindowsHookEx(h);
            TlsSetValue(tls, null_mut());
            TlsSetValue(TLS_TICK.load(Ordering::Relaxed), null_mut());
        }
    }
}

unsafe extern "system" fn ret_proc(code: i32, wp: usize, lp: isize) -> isize {
    unsafe {
        if code >= 0 && lp != 0 {
            let m = &*(lp as *const CWPRETSTRUCT);
            let showing = match m.message {
                WM_SHOWWINDOW => m.wParam != 0,
                WM_WINDOWPOSCHANGING => m.lParam != 0 && (*(m.lParam as *const WINDOWPOS)).flags & SWP_SHOWWINDOW != 0,
                _ => false,
            };
            if showing {
                if active() {
                    crate::win::try_treat(m.hwnd, true);
                } else {
                    drop_local_hook();
                }
            }
        }
        CallNextHookEx(null_mut(), code, wp, lp)
    }
}

/// Memória compartilhada do dock (aberta uma vez; o handle fica aberto).
pub unsafe fn view() -> *const Shared {
    let v = VIEW.load(Ordering::Acquire);
    if !v.is_null() {
        return v;
    }
    unsafe {
        let now = GetTickCount();
        let next = NEXT_TRY.load(Ordering::Relaxed);
        if next != 0 && (now.wrapping_sub(next) as i32) < 0 {
            return null_mut();
        }
        let name = if crate::shared::is_admin_path(crate::OWN_PATH.get()) { MAP_NAME_ADMIN_W.as_ptr() } else { MAP_NAME_W.as_ptr() };
        let map = OpenFileMappingW(FILE_MAP_READ, 0, name);
        let p = if map.is_null() { null_mut() } else { MapViewOfFile(map, FILE_MAP_READ, 0, 0, SIZE as usize) };
        if p.is_null() {
            if !map.is_null() {
                CloseHandle(map);
            }
            NEXT_TRY.store(now.wrapping_add(1000) | 1, Ordering::Relaxed);
            return null_mut();
        }
        // Duas threads podem abrir ao mesmo tempo: a segunda vista fica aberta à toa, sem dano.
        VIEW.store(p.cast(), Ordering::Release);
        p.cast()
    }
}

/// Esta cópia ainda é a que o dock publicou (e o recurso está ligado)?
pub fn active() -> bool {
    unsafe {
        let v = view();
        if v.is_null()
            || read_volatile(core::ptr::addr_of!((*v).size)) != SIZE
            || read_volatile(core::ptr::addr_of!((*v).magic)) != MAGIC
        {
            return ACTIVE.load(Ordering::Relaxed);
        }
        let generation = &*(core::ptr::addr_of!((*v).generation) as *const AtomicU32);
        let g = generation.load(Ordering::Acquire);
        if g == GEN_SEEN.load(Ordering::Acquire) {
            return ACTIVE.load(Ordering::Relaxed);
        }
        #[cfg(target_pointer_width = "64")]
        let src = core::ptr::addr_of!((*v).hook64) as *const u16;
        #[cfg(not(target_pointer_width = "64"))]
        let src = core::ptr::addr_of!((*v).hook32) as *const u16;
        let own = crate::OWN_PATH.get();
        // Caminho próprio vazio nunca "bate" com o caminho vazio de desligado.
        let mut same = own[0] != 0;
        for (i, &o) in own.iter().enumerate().take(PATH_LEN) {
            let c = read_volatile(src.add(i));
            if crate::lower(c) != crate::lower(o) {
                same = false;
                break;
            }
            if c == 0 {
                break;
            }
        }
        // O dock escreveu no meio da leitura: confere de novo na próxima vez.
        if generation.load(Ordering::Acquire) == g {
            ACTIVE.store(same, Ordering::Relaxed);
            GEN_SEEN.store(g, Ordering::Release);
        }
        same
    }
}
