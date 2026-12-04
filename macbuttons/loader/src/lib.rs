//! Carregadora dos botões estilo Mac.
//!
//! O Windows guarda no máximo ~32 DLLs de gancho diferentes por sessão; quando a tabela enche,
//! `SetWindowsHookEx` falha com o erro 126 até o usuário sair e entrar de novo. A DLL que faz o
//! trabalho se prende ao processo e muda a cada versão do dock, então ela não pode ser o
//! módulo do gancho. O gancho aponta sempre para esta carregadora, que não muda: ela só lê da
//! memória compartilhada qual é a DLL de verdade, carrega-a e repassa cada chamada.
//!
//! Regras: sem std e sem CRT (binário estável e pequeno), só kernel32/user32, nada que possa
//! entrar em pânico (um pânico aqui derrubaria o programa onde estamos injetados).

#![no_std]
#![allow(non_snake_case)]

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::mem::MaybeUninit;
use core::ptr::{null, null_mut, read_volatile};
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};

#[path = "../../shared.rs"]
mod shared;

use shared::{HOOK_ENTRY, MAGIC, MAP_NAME_ADMIN_W, MAP_NAME_W, PATH_LEN, SIZE, Shared};

type Handle = *mut c_void;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> Handle;
    fn MapViewOfFile(map: Handle, access: u32, high: u32, low: u32, bytes: usize) -> *mut c_void;
    fn CloseHandle(h: Handle) -> i32;
    fn LoadLibraryExW(name: *const u16, file: Handle, flags: u32) -> Handle;
    fn GetProcAddress(module: Handle, name: *const u8) -> *mut c_void;
    fn AcquireSRWLockExclusive(lock: *mut usize);
    fn ReleaseSRWLockExclusive(lock: *mut usize);
    fn DisableThreadLibraryCalls(module: Handle) -> i32;
    fn GetTickCount() -> u32;
    fn GetModuleFileNameW(module: Handle, buf: *mut u16, len: u32) -> u32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn CallNextHookEx(hook: Handle, code: i32, wp: usize, lp: isize) -> isize;
}

const FILE_MAP_READ: u32 = 4;
/// Dependências da DLL de verdade só da pasta dela e do System32 (nada da pasta do programa).
const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x100;
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;
/// Sem a memória compartilhada (dock fechado), tenta de novo no máximo uma vez por segundo.
const RETRY_MS: u32 = 1000;

type Entry = unsafe extern "system" fn(i32, usize, isize);

struct Lock(UnsafeCell<usize>);
// SAFETY: o SRWLOCK é feito para ser usado de várias threads.
unsafe impl Sync for Lock {}

static LOCK: Lock = Lock(UnsafeCell::new(0));
static VIEW: AtomicPtr<Shared> = AtomicPtr::new(null_mut());
/// Hora (GetTickCount) da próxima tentativa de abrir a memória; 0 = pode tentar.
static NEXT_TRY: AtomicU32 = AtomicU32::new(0);
/// Geração já carregada (0 = nenhuma: o dock começa em 1).
static SEEN: AtomicU32 = AtomicU32::new(0);
/// Entrada da DLL de verdade (0 = nenhuma ou ela recusou carregar).
static ENTRY: AtomicUsize = AtomicUsize::new(0);

/// Caminho desta carregadora (escrito só no `DllMain`).
struct OwnPath(UnsafeCell<[u16; PATH_LEN]>);
// SAFETY: escrito uma vez no DLL_PROCESS_ATTACH, antes de qualquer chamada do gancho.
unsafe impl Sync for OwnPath {}
static OWN: OwnPath = OwnPath(UnsafeCell::new([0; PATH_LEN]));

fn own() -> &'static [u16; PATH_LEN] {
    unsafe { &*OWN.0.get() }
}

struct Guard;

impl Guard {
    fn lock() -> Guard {
        unsafe { AcquireSRWLockExclusive(LOCK.0.get()) };
        Guard
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        unsafe { ReleaseSRWLockExclusive(LOCK.0.get()) };
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // Não há caminho de pânico no código; se houvesse, parar aqui é melhor que seguir torto.
    unsafe { core::arch::asm!("ud2", options(noreturn)) }
}

#[unsafe(no_mangle)]
unsafe extern "system" fn _DllMainCRTStartup(module: Handle, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == 1 {
        unsafe {
            DisableThreadLibraryCalls(module);
            let buf = &mut *OWN.0.get();
            GetModuleFileNameW(module, buf.as_mut_ptr(), (PATH_LEN - 1) as u32);
        }
    }
    1
}

/// O procedimento do gancho `WH_GETMESSAGE` (chamado para cada mensagem tirada da fila).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn MacButtonsGetMsgProc(code: i32, wp: usize, lp: isize) -> isize {
    unsafe {
        if code >= 0 {
            refresh();
            let f = ENTRY.load(Ordering::Acquire);
            if f != 0 {
                let f: Entry = core::mem::transmute(f);
                f(code, wp, lp);
            }
        }
        CallNextHookEx(null_mut(), code, wp, lp)
    }
}

/// Abre a memória compartilhada (uma vez; o handle fica aberto até o programa fechar).
unsafe fn view() -> *const Shared {
    let v = VIEW.load(Ordering::Acquire);
    if !v.is_null() {
        return v;
    }
    let now = unsafe { GetTickCount() };
    let next = NEXT_TRY.load(Ordering::Relaxed);
    if next != 0 && (now.wrapping_sub(next) as i32) < 0 {
        return null();
    }
    let _g = Guard::lock();
    let v = VIEW.load(Ordering::Acquire);
    if !v.is_null() {
        return v;
    }
    unsafe {
        // Cópia do ajudante de administrador (nome com a marca): a memória dele.
        let name = if shared::is_admin_path(own()) { MAP_NAME_ADMIN_W.as_ptr() } else { MAP_NAME_W.as_ptr() };
        let map = OpenFileMappingW(FILE_MAP_READ, 0, name);
        let p = if map.is_null() { null_mut() } else { MapViewOfFile(map, FILE_MAP_READ, 0, 0, SIZE as usize) };
        if p.is_null() {
            if !map.is_null() {
                CloseHandle(map);
            }
            NEXT_TRY.store(now.wrapping_add(RETRY_MS) | 1, Ordering::Relaxed);
            return null();
        }
        VIEW.store(p.cast(), Ordering::Release);
        p.cast()
    }
}

/// Caminho da DLL de verdade da nossa arquitetura dentro da memória.
unsafe fn own_path(v: *const Shared) -> *const u16 {
    unsafe {
        #[cfg(target_pointer_width = "64")]
        let p = core::ptr::addr_of!((*v).hook64);
        #[cfg(not(target_pointer_width = "64"))]
        let p = core::ptr::addr_of!((*v).hook32);
        p.cast()
    }
}

/// Geração mudou: carrega a DLL indicada e pega a entrada dela.
unsafe fn refresh() {
    unsafe {
        let v = view();
        if v.is_null()
            || read_volatile(core::ptr::addr_of!((*v).size)) != SIZE
            || read_volatile(core::ptr::addr_of!((*v).magic)) != MAGIC
        {
            return;
        }
        // SAFETY: u32 alinhado dentro da memória mapeada; AtomicU32 tem o mesmo layout.
        let generation = &*(core::ptr::addr_of!((*v).generation) as *const AtomicU32);
        let g = generation.load(Ordering::Acquire);
        if g == SEEN.load(Ordering::Acquire) {
            return;
        }
        let _guard = Guard::lock();
        if g == SEEN.load(Ordering::Relaxed) {
            return;
        }
        // Copia o caminho (leituras voláteis: o dock pode estar escrevendo) e confere depois
        // que a geração não mudou no meio; se mudou, a próxima mensagem tenta de novo.
        let mut buf = MaybeUninit::<[u16; PATH_LEN]>::uninit();
        let dst = buf.as_mut_ptr() as *mut u16;
        let src = own_path(v);
        let mut ended = false;
        for i in 0..PATH_LEN {
            let c = read_volatile(src.add(i));
            dst.add(i).write(c);
            if c == 0 {
                ended = true;
                break;
            }
        }
        if !ended || generation.load(Ordering::Acquire) != g {
            return;
        }
        let mut f = 0usize;
        // Só a DLL que está na mesma pasta desta carregadora: a memória compartilhada não
        // consegue mandar carregar nada de fora (no modo administrador, a pasta é protegida).
        let path = core::slice::from_raw_parts(dst as *const u16, PATH_LEN);
        if *dst != 0 && shared::same_dir(own(), path) {
            let module =
                LoadLibraryExW(dst, null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32);
            if !module.is_null() {
                f = GetProcAddress(module, HOOK_ENTRY.as_ptr()) as usize;
            }
        }
        ENTRY.store(f, Ordering::Release);
        SEEN.store(g, Ordering::Release);
    }
}
