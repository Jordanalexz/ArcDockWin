//! DLL "de verdade" dos botões estilo Mac (semáforo) nas janelas dos outros programas.
//!
//! Chega ao programa pela carregadora (gancho `WH_GETMESSAGE` por thread, instalado pelo
//! dock) e, na thread de cada janela elegível:
//! - esconde título, ícone e botões nativos (atributo de tema + estilos);
//! - pinta a barra com a cor do topo do programa (atributos do DWM);
//! - cria uma janela sobreposta em camadas, possuída pela janela e na mesma thread, que
//!   desenha os três círculos e o título; fora dos círculos ela devolve `HTTRANSPARENT`, e
//!   arrastar, duplo clique e encaixe continuam sendo da barra nativa;
//! - desfaz tudo quando o dock manda a mensagem registrada de desfazer.
//!
//! A cópia de 32 bits também serve de hospedeiro dos ganchos para programas de 32 bits
//! (`host.rs`, rodando dentro do `rundll32` de 32 bits).
//!
//! Regras que valem para o código todo:
//! - sem std: nada de TLS implícita (`thread_local!` derrubava programas) nem CRT; o estado
//!   por thread usa `TlsAlloc`;
//! - na thread do programa nada espera disco, Registro ou outro processo: isso vai para o
//!   pool de threads (`color.rs`);
//! - nenhum pânico: o perfil é `panic = "abort"` e o código evita `unwrap` e índices soltos.

#![no_std]
#![allow(non_snake_case, clippy::missing_safety_doc)]

extern crate alloc;

mod bar;
mod color;
mod ffi;
mod guard;
#[cfg(target_pointer_width = "32")]
mod host;
mod mem;
mod paint;
mod patch;
mod scan;
mod watch;
mod win;

#[path = "../../shared.rs"]
mod shared;

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, Ordering};

use ffi::*;

/// Alinhamento garantido pelo `HeapAlloc`.
#[cfg(target_pointer_width = "64")]
const HEAP_ALIGN: usize = 16;
#[cfg(not(target_pointer_width = "64"))]
const HEAP_ALIGN: usize = 8;
const HEAP_ZERO_MEMORY: u32 = 8;

struct Heap;

unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if l.align() > HEAP_ALIGN {
            return null_mut();
        }
        unsafe { HeapAlloc(GetProcessHeap(), 0, l.size()).cast() }
    }

    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        if l.align() > HEAP_ALIGN {
            return null_mut();
        }
        unsafe { HeapAlloc(GetProcessHeap(), HEAP_ZERO_MEMORY, l.size()).cast() }
    }

    unsafe fn dealloc(&self, p: *mut u8, _: Layout) {
        unsafe { HeapFree(GetProcessHeap(), 0, p.cast()) };
    }

    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        if l.align() > HEAP_ALIGN {
            return null_mut();
        }
        unsafe { HeapReAlloc(GetProcessHeap(), 0, p.cast(), size).cast() }
    }
}

#[global_allocator]
static HEAP: Heap = Heap;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // Não deveria acontecer (código sem `unwrap`); se acontecer, para aqui em vez de seguir
    // com o estado corrompido dentro do programa dos outros.
    unsafe { core::arch::asm!("ud2", options(noreturn)) }
}

/// Esta DLL (para criar a classe da sobreposta e se identificar nas janelas tratadas).
static MODULE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

pub fn module() -> Handle {
    MODULE.load(Ordering::Relaxed)
}

/// Valor escrito uma vez no `DLL_PROCESS_ATTACH` e só lido depois.
pub struct Once<T>(UnsafeCell<T>);

// SAFETY: escrito só no DllMain, antes de qualquer outra thread usar a DLL.
unsafe impl<T> Sync for Once<T> {}

impl<T> Once<T> {
    pub const fn new(v: T) -> Self {
        Once(UnsafeCell::new(v))
    }
    pub fn get(&self) -> &T {
        unsafe { &*self.0.get() }
    }
    /// Só no `DllMain`.
    unsafe fn set(&self, v: T) {
        unsafe { *self.0.get() = v };
    }
}

/// Trava simples sobre `SRWLOCK` (o `Mutex` da std não existe aqui).
pub struct Lock<T> {
    srw: UnsafeCell<usize>,
    value: UnsafeCell<T>,
}

// SAFETY: o valor só é acessado com o SRWLOCK exclusivo.
unsafe impl<T> Sync for Lock<T> {}

impl<T> Lock<T> {
    pub const fn new(v: T) -> Self {
        Lock { srw: UnsafeCell::new(0), value: UnsafeCell::new(v) }
    }

    /// Roda `f` com a trava; `f` não pode chamar nada que espere outra thread.
    pub fn with<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        unsafe {
            AcquireSRWLockExclusive(self.srw.get());
            let r = f(&mut *self.value.get());
            ReleaseSRWLockExclusive(self.srw.get());
            r
        }
    }
}

/// Caminho desta DLL (comparado com a memória compartilhada para saber se ficou velha).
pub static OWN_PATH: Once<[u16; shared::PATH_LEN]> = Once::new([0; shared::PATH_LEN]);
/// Nome do .exe em minúsculas (chave da cor lembrada no Registro).
pub static EXE_NAME: Once<[u16; 128]> = Once::new([0; 128]);

#[unsafe(no_mangle)]
unsafe extern "system" fn _DllMainCRTStartup(module: Handle, reason: u32, _reserved: *mut c_void) -> i32 {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason != DLL_PROCESS_ATTACH {
        return 1;
    }
    unsafe {
        let mut exe = [0u16; shared::PATH_LEN];
        let n = GetModuleFileNameW(null_mut(), exe.as_mut_ptr(), exe.len() as u32) as usize;
        let exe = exe.get(..n.min(shared::PATH_LEN)).unwrap_or(&[]);
        // Jogo ou anti-cheat: recusar carregar (FALSE faz o Windows descarregar na hora).
        if guard::refuse(exe) {
            return 0;
        }
        MODULE.store(module, Ordering::Relaxed);
        DisableThreadLibraryCalls(module);
        let mut own = [0u16; shared::PATH_LEN];
        GetModuleFileNameW(module, own.as_mut_ptr(), (own.len() - 1) as u32);
        OWN_PATH.set(own);
        let mut name = [0u16; 128];
        let base = exe.iter().rposition(|&c| c == b'\\' as u16).map_or(0, |i| i + 1);
        for (d, &c) in name.iter_mut().zip(exe.get(base..).unwrap_or(&[])).take(127) {
            *d = lower(c);
        }
        EXE_NAME.set(name);
        if !scan::init() {
            return 0;
        }
    }
    1
}

/// Chamada pela carregadora a cada mensagem tirada da fila de uma thread com o gancho.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn MacButtonsOnMessage(code: i32, _wp: usize, _lp: isize) {
    if code >= 0 {
        unsafe { scan::on_message() };
    }
}

/// Letra ASCII em minúscula (o resto fica igual).
pub fn lower(c: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&c) { c + 32 } else { c }
}

/// Texto UTF-16 terminado em zero, a partir de um ponteiro (limite `max`).
pub unsafe fn wide_len(p: *const u16, max: usize) -> usize {
    let mut n = 0;
    unsafe {
        while n < max && *p.add(n) != 0 {
            n += 1;
        }
    }
    n
}

/// Compara sem diferenciar maiúsculas (ASCII) até o primeiro zero de cada um.
pub fn same_text(a: &[u16], b: &[u16]) -> bool {
    let a = &a[..a.iter().position(|&c| c == 0).unwrap_or(a.len())];
    let b = &b[..b.iter().position(|&c| c == 0).unwrap_or(b.len())];
    a.len() == b.len() && a.iter().zip(b).all(|(&x, &y)| lower(x) == lower(y))
}

/// `a` começa com o texto ASCII `prefix`?
pub fn starts_with(a: &[u16], prefix: &str) -> bool {
    prefix.len() <= a.len() && prefix.bytes().zip(a).all(|(p, &c)| c == p as u16)
}
