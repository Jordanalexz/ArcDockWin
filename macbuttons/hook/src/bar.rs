//! A janela sobreposta: em camadas, sem ativação, possuída pela janela do programa e criada
//! na mesma thread. Só segura o mouse na zona dos círculos; no resto devolve
//! `HTTRANSPARENT`, e como está na mesma thread o Windows repassa o teste para a barra nativa
//! de baixo (arrastar, duplo clique, encaixe e Alt+arrastar continuam do Windows).

use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::ffi::*;
use crate::shared::BAR_CLASS_W;
use crate::win::{self, WinState};

/// Cor/tema novos chegaram do pool de threads.
pub const WM_SETTINGS: u32 = WM_APP + 0x4D3;
pub const COLOR_TIMER: usize = 1;
/// Modo cobrir: sondar os botões de novo depois de mudar de tamanho.
pub const PROBE_TIMER: usize = 2;

static REGISTERED: AtomicBool = AtomicBool::new(false);

unsafe fn register() -> bool {
    if REGISTERED.load(Ordering::Relaxed) {
        return true;
    }
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: bar_proc,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: crate::module(),
            hIcon: null_mut(),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW as *const u16),
            hbrBackground: null_mut(),
            lpszMenuName: core::ptr::null(),
            lpszClassName: BAR_CLASS_W.as_ptr(),
            hIconSm: null_mut(),
        };
        let ok = RegisterClassExW(&wc) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS;
        REGISTERED.store(ok, Ordering::Relaxed);
        ok
    }
}

pub unsafe fn create(st: *mut WinState) {
    unsafe {
        if !register() {
            return;
        }
        let bar = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            BAR_CLASS_W.as_ptr(),
            core::ptr::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            (*st).hwnd,
            null_mut(),
            crate::module(),
            null_mut(),
        );
        if bar.is_null() {
            return;
        }
        set_user_data(bar, st as isize);
        (*st).bar = bar;
        crate::watch::add(bar, (*st).hwnd);
    }
}

/// Botão sob o ponto (coordenadas da sobreposta, em px).
fn hit(st: &WinState, x: i32, y: i32) -> i32 {
    let l = st.layout();
    let s = st.scale;
    let k = l.radius / 7.0;
    let cy = st.rect.height() as f32 / 2.0;
    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
    for i in 0..3usize {
        let cx = st.circle_x(i);
        if crate::paint::abs(px - cx) <= 9.0 * k * s && crate::paint::abs(py - cy) <= 8.0 * k * s {
            return i as i32;
        }
    }
    -1
}

fn lparam_xy(lp: isize) -> (i32, i32) {
    ((lp & 0xFFFF) as u16 as i16 as i32, ((lp >> 16) & 0xFFFF) as u16 as i16 as i32)
}

unsafe fn act(st: *mut WinState, button: i32) {
    unsafe {
        let hwnd = (*st).hwnd;
        (*st).hover = false;
        (*st).dirty = true;
        match button {
            // O programa ainda pode perguntar "salvar?".
            0 => {
                PostMessageW(hwnd, WM_SYSCOMMAND, SC_CLOSE, 0);
            }
            // Modo cobrir: o pedido vai pelo programa, como se fosse o botão dele.
            1 if (*st).can_minimize() && (*st).patch => {
                PostMessageW(hwnd, WM_SYSCOMMAND, SC_MINIMIZE, 0);
            }
            2 if (*st).can_zoom() && (*st).patch => {
                PostMessageW(hwnd, WM_SYSCOMMAND, if IsZoomed(hwnd) != 0 { SC_RESTORE } else { SC_MAXIMIZE }, 0);
            }
            1 if (*st).can_minimize() => {
                ShowWindow(hwnd, SW_MINIMIZE);
            }
            2 if (*st).can_zoom() => win::toggle_zoom(hwnd),
            _ => {}
        }
        win::sync(st);
    }
}

unsafe extern "system" fn bar_proc(bar: Hwnd, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe {
        let st = get_user_data(bar) as *mut WinState;
        if st.is_null() {
            return DefWindowProcW(bar, msg, wp, lp);
        }
        if msg == crate::scan::hit_msg() {
            let (x, y) = lparam_xy(lp);
            return (hit(&*st, x - (*st).rect.left, y - (*st).rect.top) + 1) as isize;
        }
        match msg {
            WM_NCHITTEST => {
                // Modo cobrir: a sobreposta inteira é nossa (embaixo estão os botões do programa).
                if (*st).patch {
                    return HTCLIENT;
                }
                let (x, _) = lparam_xy(lp);
                let zone = (*st).layout().zone() * (*st).scale;
                if ((x - (*st).rect.left) as f32) < zone { HTCLIENT } else { HTTRANSPARENT }
            }
            WM_MOUSEACTIVATE => MA_NOACTIVATE,
            WM_MOUSEMOVE => {
                if !(*st).hover {
                    (*st).hover = true;
                    (*st).dirty = true;
                    if !(*st).tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: bar,
                            dwHoverTime: 0,
                        };
                        (*st).tracking = TrackMouseEvent(&mut tme) != 0;
                    }
                    win::enter(st);
                    win::sync(st);
                    win::leave(st);
                }
                0
            }
            WM_MOUSELEAVE => {
                (*st).tracking = false;
                if (*st).hover && (*st).pressed < 0 {
                    (*st).hover = false;
                    (*st).dirty = true;
                    win::enter(st);
                    win::sync(st);
                    win::leave(st);
                }
                0
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_xy(lp);
                let pressed = hit(&*st, x, y);
                // Modo cobrir, fora dos círculos: arrasta a janela, como a barra do programa.
                if pressed < 0 && (*st).patch {
                    let (sx, sy) = (x + (*st).rect.left, y + (*st).rect.top);
                    let pt = (((sy as u32) & 0xFFFF) << 16 | ((sx as u32) & 0xFFFF)) as isize;
                    PostMessageW((*st).hwnd, WM_NCLBUTTONDOWN, HTCAPTION, pt);
                    return 0;
                }
                (*st).pressed = pressed;
                SetCapture(bar);
                0
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_xy(lp);
                let pressed = (*st).pressed;
                (*st).pressed = -1;
                if GetCapture() == bar {
                    ReleaseCapture();
                }
                // Só age se soltou no mesmo botão em que apertou (arrastar para fora cancela).
                if pressed >= 0 && hit(&*st, x, y) == pressed {
                    win::enter(st);
                    act(st, pressed);
                    win::leave(st);
                }
                0
            }
            WM_CAPTURECHANGED => {
                (*st).pressed = -1;
                0
            }
            WM_TIMER if wp == PROBE_TIMER => {
                KillTimer(bar, PROBE_TIMER);
                win::enter(st);
                win::reprobe(st);
                win::leave(st);
                0
            }
            WM_TIMER if wp == COLOR_TIMER => {
                win::enter(st);
                crate::color::on_timer(st);
                win::leave(st);
                0
            }
            WM_SETTINGS => {
                win::enter(st);
                crate::color::settings_arrived(st);
                win::leave(st);
                0
            }
            WM_NCDESTROY => {
                crate::watch::remove(bar);
                KillTimer(bar, COLOR_TIMER);
                KillTimer(bar, PROBE_TIMER);
                (*st).probe_pending = false;
                set_user_data(bar, 0);
                if (*st).bar == bar {
                    (*st).bar = null_mut();
                    (*st).shown = false;
                }
                DefWindowProcW(bar, msg, wp, lp)
            }
            _ => DefWindowProcW(bar, msg, wp, lp),
        }
    }
}
