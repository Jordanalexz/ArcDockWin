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

/// Pergunta a uma janela o que há no ponto da tela. Pode ser filha de outra thread do mesmo
/// programa, então vai com prazo curto.
unsafe fn hit(hwnd: Hwnd, x: i32, y: i32) -> isize {
    let lp = (((y as u32) & 0xFFFF) << 16 | ((x as u32) & 0xFFFF)) as isize;
    let mut res = 0usize;
    match unsafe { SendMessageTimeoutW(hwnd, WM_NCHITTEST, 0, lp, SMTO_ABORTIFHUNG, 50, &mut res) } {
        0 => 0,
        _ => res as isize,
    }
}

/// Quem responde pelos botões no ponto: a própria janela ou uma filha visível por cima dela
/// (o Teams novo põe os botões numa filha transparente própria, e a janela de cima diz só
/// "área do programa").
unsafe fn source(hwnd: Hwnd, x: i32, y: i32) -> Option<Hwnd> {
    unsafe {
        if is_button(hit(hwnd, x, y)) {
            return Some(hwnd);
        }
        let mut child = GetWindow(hwnd, GW_CHILD);
        let mut n = 0;
        while !child.is_null() && n < 16 {
            let mut r = RECT::default();
            if IsWindowVisible(child) != 0
                && GetWindowRect(child, &mut r) != 0
                && (r.left..r.right).contains(&x)
                && (r.top..r.bottom).contains(&y)
                && is_button(hit(child, x, y))
            {
                return Some(child);
            }
            child = GetWindow(child, GW_HWNDNEXT);
            n += 1;
        }
        None
    }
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
        source(hwnd, v.right - (12.0 * s) as i32, v.top + (8.0 * s) as i32).is_some()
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
        let src = source(hwnd, v.right - (12.0 * s) as i32, y)?;
        // Filha que responde pelos botões (Teams, Terminal): só vale dentro dela. A do Terminal
        // diz "fechar" em qualquer altura, até bem abaixo da barra.
        let v = if src == hwnd {
            v
        } else {
            let mut c = RECT::default();
            if GetWindowRect(src, &mut c) == 0 {
                return None;
            }
            let r = RECT { left: v.left.max(c.left), top: v.top.max(c.top), right: v.right.min(c.right), bottom: v.bottom.min(c.bottom) };
            if r.width() <= 0 || r.height() <= 0 {
                return None;
            }
            r
        };
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let hwnd = src;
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
        // Só o fechar numa janela que diz ter minimizar ou ampliar: o programa ainda está
        // refazendo a barra (Electron, ao abrir um painel). Tenta de novo depois.
        if !close || (!min && !max && style & (WS_MINIMIZEBOX | WS_MAXIMIZEBOX) != 0) {
            return None;
        }
        let cx = first - (6.0 * s) as i32;
        let mut top = y;
        while top > v.top && is_button(hit(hwnd, cx, top - 1)) {
            top -= 1;
        }
        let mut bottom = y;
        let lim = y + (80.0 * s) as i32;
        while bottom < lim && bottom + 1 < v.bottom && is_button(hit(hwnd, cx, bottom + 1)) {
            bottom += 1;
        }
        let rect = RECT { left, top, right, bottom: bottom + 1 };
        let (w, h) = (rect.width() as f32, rect.height() as f32);
        (w >= 24.0 * s && h >= 14.0 * s && h <= 90.0 * s).then_some(Found { rect, min, max })
    }
}
