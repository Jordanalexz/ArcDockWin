//! Hospedeiro dos ganchos para programas de 32 bits (só existe na DLL de 32 bits).
//!
//! O dock é de 64 bits e o Windows só aceita um gancho com DLL de 32 bits vindo de um
//! processo de 32 bits. O dock então inicia `SysWOW64\rundll32.exe "<esta DLL>",MacButtonsHost
//! <pid do dock>`, que cria uma janela só de mensagens (`HWND_MESSAGE`) e fica num laço:
//! - `HOST_HOOK` (`wParam` = thread, `lParam` = janela): instala `WH_GETMESSAGE` nessa thread
//!   com a carregadora de 32 bits (caminho na memória compartilhada), acorda a janela com
//!   `WM_NULL` e devolve 0 ou o código de erro;
//! - `HOST_QUIT` (`wParam` 1 = desfazer): solta os ganchos (com 1) e sai.
//!
//! Se o dock morrer, o hospedeiro sai junto (espera o processo do dock no laço): os ganchos
//! somem com ele e as janelas ficam como estão, igual a uma saída normal do dock.

use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, Ordering};

use alloc::vec::Vec;

use crate::Lock;
use crate::ffi::*;
use crate::shared::{HOST_CLASS_W, HOST_HOOK, HOST_QUIT, PATH_LEN};

/// Ganchos instalados: (thread, gancho).
static HOOKS: Lock<Vec<(u32, Handle)>> = Lock::new(Vec::new());
static LOADER: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());
static PROC: AtomicPtr<core::ffi::c_void> = AtomicPtr::new(null_mut());

const ERROR_INVALID_PARAMETER: u32 = 87;

/// Entrada chamada pelo rundll32; a linha de comando traz o PID do dock.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn MacButtonsHost(_hwnd: Hwnd, _inst: Handle, cmdline: *const u8, _show: i32) {
    unsafe {
        let pid = parse_pid(cmdline);
        // Sem o dock para vigiar, não fica rodando sozinho.
        let parent = if pid == 0 { null_mut() } else { OpenProcess(SYNCHRONIZE, 0, pid) };
        if parent.is_null() {
            return;
        }
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: host_proc,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: crate::module(),
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: core::ptr::null(),
            lpszClassName: HOST_CLASS_W.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            0,
            HOST_CLASS_W.as_ptr(),
            HOST_CLASS_W.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            crate::module(),
            null_mut(),
        );
        if hwnd.is_null() {
            CloseHandle(parent);
            return;
        }
        let mut msg: MSG = core::mem::zeroed();
        'run: loop {
            let r = MsgWaitForMultipleObjects(1, &parent, 0, INFINITE, QS_ALLINPUT);
            if r == WAIT_OBJECT_0 {
                break; // o dock saiu
            }
            if r != WAIT_OBJECT_0 + 1 {
                break; // erro na espera: melhor sair do que girar
            }
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                if msg.message == WM_QUIT {
                    break 'run;
                }
                DispatchMessageW(&msg);
            }
        }
        DestroyWindow(hwnd);
        CloseHandle(parent);
    }
}

unsafe extern "system" fn host_proc(hwnd: Hwnd, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe {
        match msg {
            HOST_HOOK => {
                let r = hook(wp as u32);
                // O Windows só carrega a DLL quando a thread puxa uma mensagem.
                if r == 0 && lp != 0 {
                    PostMessageW(lp as Hwnd, WM_NULL, 0, 0);
                }
                r as isize
            }
            HOST_QUIT => {
                if wp != 0 {
                    HOOKS.with(|v| {
                        for &(_, h) in v.iter() {
                            UnhookWindowsHookEx(h);
                        }
                        v.clear();
                    });
                }
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// Instala o gancho na thread `tid`; 0 ou o código de erro do Windows.
unsafe fn hook(tid: u32) -> u32 {
    unsafe {
        if tid == 0 {
            return ERROR_INVALID_PARAMETER;
        }
        let Some((loader, proc)) = loader() else {
            return match GetLastError() {
                0 => ERROR_INVALID_PARAMETER,
                e => e,
            };
        };
        let h = SetWindowsHookExW(WH_GETMESSAGE, proc, loader, tid);
        if h.is_null() {
            return match GetLastError() {
                0 => ERROR_INVALID_PARAMETER,
                e => e,
            };
        }
        // ID reaproveitado (a thread antiga morreu): troca o gancho velho pelo novo.
        HOOKS.with(|v| {
            if let Some(e) = v.iter_mut().find(|e| e.0 == tid) {
                UnhookWindowsHookEx(e.1);
                e.1 = h;
            } else {
                v.push((tid, h));
            }
        });
        0
    }
}

/// A carregadora de 32 bits, carregada aqui uma vez (o caminho vem do dock).
unsafe fn loader() -> Option<(Handle, HookProc)> {
    unsafe {
        let mut m = LOADER.load(Ordering::Relaxed);
        let mut p = PROC.load(Ordering::Relaxed);
        if m.is_null() || p.is_null() {
            let v = crate::scan::view();
            if v.is_null() {
                return None;
            }
            let mut path = [0u16; PATH_LEN];
            let src = core::ptr::addr_of!((*v).loader32) as *const u16;
            for (i, d) in path.iter_mut().enumerate().take(PATH_LEN - 1) {
                *d = core::ptr::read_volatile(src.add(i));
                if *d == 0 {
                    break;
                }
            }
            // Só a carregadora da mesma pasta desta DLL.
            if path[0] == 0 || !crate::shared::same_dir(crate::OWN_PATH.get(), &path) {
                return None;
            }
            m = LoadLibraryExW(path.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32);
            if m.is_null() {
                return None;
            }
            p = GetProcAddress(m, crate::shared::LOADER_PROC.as_ptr());
            if p.is_null() {
                return None;
            }
            LOADER.store(m, Ordering::Relaxed);
            PROC.store(p, Ordering::Relaxed);
        }
        Some((m, core::mem::transmute::<*mut core::ffi::c_void, HookProc>(p)))
    }
}

/// Primeiro número decimal da linha de comando (ANSI).
unsafe fn parse_pid(mut p: *const u8) -> u32 {
    if p.is_null() {
        return 0;
    }
    let mut n: u32 = 0;
    let mut seen = false;
    unsafe {
        while *p != 0 {
            let c = *p;
            if c.is_ascii_digit() {
                n = n.wrapping_mul(10).wrapping_add((c - b'0') as u32);
                seen = true;
            } else if seen {
                break;
            }
            p = p.add(1);
        }
    }
    n
}
