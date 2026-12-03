//! Teclas de volume (aumentar, diminuir, mudo) tratadas pelo dock enquanto a Dynamic Island
//! está ligada: o gancho segura a tecla (o Windows nem a vê, então o aviso de volume dele não
//! aparece) e a barra do topo muda o volume, que a island mostra.
//!
//! Limite do Windows: com uma janela de administrador em foco o gancho não recebe as teclas,
//! e aí o volume muda pelo Windows, com o aviso dele, como sempre.

use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_QUIT,
    WM_SYSKEYDOWN,
};

/// Postada para a barra do topo; wParam = [`Key`] como número.
pub const WM_VOLKEY: u32 = WM_APP + 90;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Key {
    Up = 0,
    Down = 1,
    Mute = 2,
}

impl Key {
    pub fn from_wparam(w: usize) -> Option<Self> {
        [Key::Up, Key::Down, Key::Mute].into_iter().find(|k| *k as usize == w)
    }
}

/// Thread do gancho (0 = desligado; u32::MAX = subindo) e janela que recebe as teclas.
static THREAD: AtomicU32 = AtomicU32::new(0);
static TARGET: AtomicIsize = AtomicIsize::new(0);

/// Liga (`Some(janela)`) ou desliga (`None`) o gancho.
pub fn set(target: Option<HWND>) {
    match target {
        None => {
            let tid = THREAD.swap(0, Ordering::AcqRel);
            if tid != 0 && tid != u32::MAX {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
        }
        Some(hwnd) => {
            TARGET.store(hwnd.0 as isize, Ordering::Release);
            if THREAD.compare_exchange(0, u32::MAX, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                std::thread::spawn(hook_thread);
            }
        }
    }
}

/// Gancho numa thread só dele: responde na hora mesmo com a barra ocupada desenhando.
fn hook_thread() {
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE); // cria a fila antes de publicar o id
        if THREAD.compare_exchange(u32::MAX, GetCurrentThreadId(), Ordering::AcqRel, Ordering::Acquire).is_err() {
            return; // desligado enquanto subia
        }
        let module = GetModuleHandleW(None).ok().map(Into::into);
        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_proc), module, 0);
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {}
        if let Ok(h) = hook {
            let _ = UnhookWindowsHookEx(h);
        }
    }
}

unsafe extern "system" fn key_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            let vk = (*(lp.0 as *const KBDLLHOOKSTRUCT)).vkCode as u16;
            let key = match vk {
                v if v == VK_VOLUME_UP.0 => Some(Key::Up),
                v if v == VK_VOLUME_DOWN.0 => Some(Key::Down),
                v if v == VK_VOLUME_MUTE.0 => Some(Key::Mute),
                _ => None,
            };
            if let Some(key) = key {
                // Só o aperto (e as repetições de segurar) muda o volume; o soltar também é
                // engolido, senão o Windows veria um soltar sem aperto.
                if matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
                    let target = HWND(TARGET.load(Ordering::Acquire) as *mut _);
                    let _ = PostMessageW(Some(target), WM_VOLKEY, WPARAM(key as usize), LPARAM(0));
                }
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, wp, lp)
    }
}
