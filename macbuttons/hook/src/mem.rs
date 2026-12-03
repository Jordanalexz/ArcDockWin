//! O que o CRT daria e o compilador chama sozinho: `memcpy`, `memmove`, `memset`, `memcmp`,
//! `bcmp` e o símbolo `_fltused`. As cópias usam `rep movsb`/`rep stosb` (rápidas nos
//! processadores atuais); as comparações usam leituras voláteis, que o compilador não troca
//! por uma chamada a `memcmp` (o que viraria recursão infinita).

use core::arch::asm;
use core::ffi::c_void;

/// O MSVC/LLVM referencia este símbolo em todo módulo que usa ponto flutuante.
#[unsafe(no_mangle)]
pub static _fltused: i32 = 0;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    unsafe { copy_forward(dst.cast(), src.cast(), n) };
    dst
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memmove(dst: *mut c_void, src: *const c_void, n: usize) -> *mut c_void {
    let (d, s) = (dst as *mut u8, src as *const u8);
    unsafe {
        if (dst as usize).wrapping_sub(src as usize) >= n {
            // Destino antes da origem ou sem sobreposição: copiar para a frente é seguro.
            copy_forward(d, s, n);
        } else {
            let mut i = n;
            while i > 0 {
                i -= 1;
                d.add(i).write_volatile(s.add(i).read_volatile());
            }
        }
    }
    dst
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memset(dst: *mut c_void, value: i32, n: usize) -> *mut c_void {
    unsafe {
        #[cfg(target_arch = "x86_64")]
        asm!("rep stosb", inout("rcx") n => _, inout("rdi") dst => _, in("al") value as u8,
            options(nostack, preserves_flags));
        #[cfg(target_arch = "x86")]
        asm!("rep stosb", inout("ecx") n => _, inout("edi") dst => _, in("al") value as u8,
            options(nostack, preserves_flags));
    }
    dst
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
    let (a, b) = (a as *const u8, b as *const u8);
    unsafe {
        for i in 0..n {
            let x = a.add(i).read_volatile();
            let y = b.add(i).read_volatile();
            if x != y {
                return x as i32 - y as i32;
            }
        }
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, n: usize) -> i32 {
    unsafe { memcmp(a, b, n) }
}

unsafe fn copy_forward(dst: *mut u8, src: *const u8, n: usize) {
    unsafe {
        #[cfg(target_arch = "x86_64")]
        asm!("rep movsb", inout("rcx") n => _, inout("rdi") dst => _, inout("rsi") src => _,
            options(nostack, preserves_flags));
        // Em 32 bits o `esi` não pode ser operando (o LLVM pode usá-lo): troca e devolve.
        #[cfg(target_arch = "x86")]
        asm!("xchg esi, {s}", "rep movsb", "mov esi, {s}", s = inout(reg) src => _,
            inout("ecx") n => _, inout("edi") dst => _, options(nostack, preserves_flags));
    }
}
