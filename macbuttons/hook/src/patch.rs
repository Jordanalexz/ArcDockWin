//! Modo "cobrir os botões": janelas que desenham a própria barra (Chromium/Electron, WinUI,
//! Explorer do Windows 11, apps UWP).
//!
//! Nelas não há barra nativa para esconder. Mas todas dizem onde estão os próprios botões:
//! `WM_NCHITTEST` devolve `HTMINBUTTON`, `HTMAXBUTTON` e `HTCLOSE` sobre eles, porque o
//! Windows 11 depende disso para o menu de encaixe. A sobreposta cobre esse retângulo, pinta
//! por cima a cor da barra do programa (lida da tela) e desenha os círculos ali. Os cliques na
//! sobreposta nunca chegam aos botões do programa, que ficam escondidos embaixo.
//!
//! A posição é guardada em relação ao canto de cima à direita da janela (os botões andam
//! junto com a borda direita). Depois de mudar de tamanho, a janela é sondada de novo: o
//! programa pode ter trocado a altura dos botões (maximizada, por exemplo).

use core::ffi::c_void;

use crate::ffi::*;

/// Botões achados na janela (retângulo na tela, em px).
pub struct Found {
    pub rect: RECT,
    pub min: bool,
    pub max: bool,
}

fn is_button(code: isize) -> bool {
    code == HTMINBUTTON || code == HTMAXBUTTON || code == HTCLOSE
}

/// Pergunta à janela o que há no ponto da tela (a janela é da nossa thread: chamada direta).
unsafe fn hit(hwnd: Hwnd, x: i32, y: i32) -> isize {
    let lp = (((y as u32) & 0xFFFF) << 16 | ((x as u32) & 0xFFFF)) as isize;
    unsafe { SendMessageW(hwnd, WM_NCHITTEST, 0, lp) }
}

/// Retângulo visível da janela (sem as bordas invisíveis de redimensionar); maximizada,
/// só a parte dentro do monitor.
pub unsafe fn visible(hwnd: Hwnd) -> Option<RECT> {
    unsafe {
        let mut r = RECT::default();
        let dwm = DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut r as *mut RECT).cast::<c_void>(), 16) >= 0;
        if !dwm && GetWindowRect(hwnd, &mut r) == 0 {
            return None;
        }
        if IsZoomed(hwnd) != 0 {
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if !mon.is_null() && GetMonitorInfoW(mon, &mut mi) != 0 {
                let m = mi.rcMonitor;
                r = RECT { left: r.left.max(m.left), top: r.top.max(m.top), right: r.right.min(m.right), bottom: r.bottom.min(m.bottom) };
            }
        }
        (r.width() > 0 && r.height() > 0).then_some(r)
    }
}

/// Teste rápido (um ponto só): há botão do programa no canto de cima à direita?
pub unsafe fn has_buttons(hwnd: Hwnd) -> bool {
    unsafe {
        let Some(v) = visible(hwnd) else { return false };
        let s = crate::win::scale_of(hwnd);
        is_button(hit(hwnd, v.right - (12.0 * s) as i32, v.top + (8.0 * s) as i32))
    }
}

/// Acha os três botões: da borda direita para a esquerda numa linha perto do topo e, no meio
/// do fechar, de cima para baixo.
pub unsafe fn probe(hwnd: Hwnd) -> Option<Found> {
    unsafe {
        let v = visible(hwnd)?;
        let s = crate::win::scale_of(hwnd);
        let step = (s as i32).max(1);
        let y = v.top + (8.0 * s) as i32;
        // O primeiro botão tem de estar colado à direita (no máximo 24 pt da borda).
        let first_limit = v.right - (24.0 * s) as i32;
        let mut x = v.right - 1;
        while x > first_limit && !is_button(hit(hwnd, x, y)) {
            x -= step;
        }
        if x <= first_limit {
            return None;
        }
        let right = (x + 1).min(v.right);
        let first = x;
        let (mut min, mut max, mut close) = (false, false, false);
        let mut left = x;
        let mut gap = 0;
        let limit = (v.right - (420.0 * s) as i32).max(v.left);
        let max_gap = (4.0 * s) as i32;
        while x > limit {
            match hit(hwnd, x, y) {
                HTMINBUTTON => min = true,
                HTMAXBUTTON => max = true,
                HTCLOSE => close = true,
                _ => {
                    gap += step;
                    if gap > max_gap {
                        break;
                    }
                    x -= step;
                    continue;
                }
            }
            left = x;
            gap = 0;
            x -= step;
        }
        if !close {
            return None;
        }
        let cx = first - (6.0 * s) as i32;
        let mut top = y;
        while top > v.top && is_button(hit(hwnd, cx, top - 1)) {
            top -= 1;
        }
        let mut bottom = y;
        let lim = y + (80.0 * s) as i32;
        while bottom < lim && is_button(hit(hwnd, cx, bottom + 1)) {
            bottom += 1;
        }
        let rect = RECT { left, top, right, bottom: bottom + 1 };
        let (w, h) = (rect.width() as f32, rect.height() as f32);
        (w >= 24.0 * s && h >= 14.0 * s && h <= 90.0 * s).then_some(Found { rect, min, max })
    }
}
