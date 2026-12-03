//! Lista das sobrepostas do processo e o vigia de travamento.
//!
//! As sobrepostas vivem na thread do programa e congelam junto com ele, enquanto o Windows
//! troca a janela travada por uma "janela fantasma" que pode ser movida: a barra ficaria
//! parada no lugar antigo. Uma thread de baixa prioridade olha a cada 700 ms
//! (`IsHungAppWindow`) e esconde as sobrepostas pelo DWM (`DWMWA_CLOAK` não manda mensagem,
//! então funciona com a thread parada); mostra de novo quando o programa volta. Sem
//! sobrepostas por alguns ciclos (ou com esta cópia da DLL velha), a thread termina.

use alloc::vec::Vec;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::Lock;
use crate::ffi::*;

/// (sobreposta, janela dona) como números.
static BARS: Lock<Vec<(usize, usize)>> = Lock::new(Vec::new());
static RUNNING: AtomicBool = AtomicBool::new(false);

const EVERY_MS: u32 = 700;
/// Ciclos sem sobrepostas antes de a thread terminar.
const IDLE_CYCLES: u32 = 10;

pub fn add(bar: Hwnd, owner: Hwnd) {
    BARS.with(|v| v.push((bar as usize, owner as usize)));
    if !RUNNING.swap(true, Ordering::AcqRel) {
        let h = unsafe { CreateThread(core::ptr::null(), 0, watch_thread, null_mut(), 0, null_mut()) };
        if h.is_null() {
            RUNNING.store(false, Ordering::Release);
        } else {
            unsafe { CloseHandle(h) };
        }
    }
}

pub fn remove(bar: Hwnd) {
    BARS.with(|v| v.retain(|&(b, _)| b != bar as usize));
}

/// Roda `f` em cada sobreposta (fora da trava).
pub fn for_each_bar(f: impl Fn(Hwnd)) {
    let list = BARS.with(|v| v.clone());
    for (bar, _) in list {
        f(bar as Hwnd);
    }
}

unsafe fn cloak(bar: usize, on: bool) {
    let v: i32 = on as i32;
    unsafe {
        DwmSetWindowAttribute(bar as Hwnd, DWMWA_CLOAK, (&v as *const i32).cast(), 4);
    }
}

unsafe extern "system" fn watch_thread(_: *mut core::ffi::c_void) -> u32 {
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
        let mut cloaked: Vec<usize> = Vec::new();
        let mut idle = 0;
        loop {
            Sleep(EVERY_MS);
            let list = BARS.with(|v| v.clone());
            if list.is_empty() || !crate::scan::active() {
                idle += 1;
            } else {
                idle = 0;
            }
            // Sobreposta que sumiu da lista: esquece (e mostra, se ainda existir).
            cloaked.retain(|&b| {
                let alive = list.iter().any(|&(x, _)| x == b);
                if !alive && IsWindow(b as Hwnd) != 0 {
                    cloak(b, false);
                }
                alive
            });
            for &(bar, owner) in &list {
                let hung = IsHungAppWindow(owner as Hwnd) != 0;
                let was = cloaked.contains(&bar);
                if hung && !was {
                    cloak(bar, true);
                    cloaked.push(bar);
                } else if !hung && was {
                    cloak(bar, false);
                    cloaked.retain(|&b| b != bar);
                }
            }
            if idle >= IDLE_CYCLES && cloaked.is_empty() {
                RUNNING.store(false, Ordering::Release);
                // Entrou sobreposta nova enquanto saía: continua.
                if BARS.with(|v| v.is_empty()) || RUNNING.swap(true, Ordering::AcqRel) {
                    return 0;
                }
                idle = 0;
            }
        }
    }
}
