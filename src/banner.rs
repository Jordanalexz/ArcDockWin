//! Cartão de notificação da Dynamic Island, como nos apps de "Dynamic Island para Mac": um
//! cartão preto que sai da borda de baixo da barra, embaixo da pílula, como um entalhe (topo
//! reto colado na barra, ombros côncavos ligando os dois e cantos redondos embaixo), com o
//! ícone do app, o título, o texto e a hora. Cresce para baixo, fica [`SHOW`] na tela (parado
//! enquanto o mouse está em cima) e recolhe de volta para dentro da barra. Clique abre o app;
//! clique direito só fecha.
//!
//! Janela em camadas logo abaixo da barra, do tamanho do cartão cheio; a forma é desenhada a
//! cada quadro no tamanho do momento, e o que fica de fora é transparente (o clique passa).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Duration;

use tiny_skia::{FillRule, FilterQuality, Paint, Pattern, PixmapMut, SpreadMode, Transform};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::DirectWrite::{DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING};
use windows::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

use crate::notify::Notice;
use crate::panel::{Buffer, Font, Text, TextOp};

/// Quanto tempo o cartão fica aberto.
const SHOW: Duration = Duration::from_millis(5500);
/// Largura do cartão aberto (px antes da escala).
const WIDTH: f32 = 380.0;
const PAD: f32 = 14.0;
const ICON: f32 = 40.0;
const RADIUS: f32 = 22.0;
/// Raio dos ombros côncavos que ligam o cartão à barra.
const FLARE: f32 = 10.0;
/// Quadros para abrir/fechar (a 16 ms: ~240 ms).
const FRAMES: f32 = 15.0;

/// Não vem no módulo WindowsAndMessaging do crate windows.
const WM_MOUSELEAVE: u32 = 0x02A3;

const TIMER_ANIM: usize = 1;
const TIMER_HIDE: usize = 2;

struct State {
    hwnd: HWND,
    notice: Option<Notice>,
    /// Texto na escala do monitor (refeito se ela mudar).
    text: Option<(f32, Text)>,
    buf: Option<Buffer>,
    /// Centro x e topo (tela: a borda de baixo da barra) e a largura da pílula de onde sai.
    cx: i32,
    top: i32,
    pill: f32,
    scale: f32,
    /// Tamanho do cartão aberto e altura do texto do corpo.
    full: (f32, f32),
    body_h: f32,
    /// Progresso da animação (0 = pílula, 1 = aberto) e o sentido (+1 abrindo, -1 fechando).
    t: f32,
    dir: f32,
    hover: bool,
    /// Notificações esperando a vez (chegaram com o cartão na tela).
    queue: VecDeque<Notice>,
}

thread_local! {
    static ST: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn ensure() -> Option<HWND> {
    if let Some(h) = ST.with_borrow(|s| s.as_ref().map(|s| s.hwnd)) {
        return Some(h);
    }
    unsafe {
        let module = GetModuleHandleW(None).ok()?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: module.into(),
            lpszClassName: w!("ArcDockWinIslandCard"),
            hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            w!("ArcDockWinIslandCard"),
            w!("ArcDockWin Island"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(module.into()),
            None,
        )
        .ok()?;
        ST.with_borrow_mut(|s| {
            *s = Some(State {
                hwnd,
                notice: None,
                text: None,
                buf: None,
                cx: 0,
                top: 0,
                pill: 0.0,
                scale: 1.0,
                full: (0.0, 0.0),
                body_h: 0.0,
                t: 0.0,
                dir: 0.0,
                hover: false,
                queue: VecDeque::new(),
            })
        });
        Some(hwnd)
    }
}

/// Mostra `n` saindo da barra. Com outra na tela, entra na fila: a atual encurta o tempo dela
/// e a próxima sai quando ela recolher, uma de cada vez.
pub fn show(n: Notice) {
    let Some(hwnd) = ensure() else { return };
    let busy = ST.with_borrow_mut(|s| {
        let s = s.as_mut()?;
        s.notice.as_ref()?;
        s.queue.push_back(n.clone());
        Some(s.t >= 1.0 && s.dir > 0.0 && !s.hover)
    });
    if let Some(open) = busy {
        if open {
            unsafe {
                SetTimer(Some(hwnd), TIMER_HIDE, 1500, None);
            }
        }
        return;
    }
    let Some((cx, top, pw, scale)) = crate::topbar::island_spot() else { return };
    ST.with_borrow_mut(|s| {
        let Some(s) = s.as_mut() else { return };
        if s.text.as_ref().is_none_or(|(k, _)| *k != scale) {
            s.text = Text::new(scale).ok().map(|t| (scale, t));
        }
        let Some((_, text)) = &s.text else { return };
        let k = scale;
        let w = (WIDTH * k).round();
        let tx = (PAD + ICON + 12.0) * k;
        // Corpo em até 2 linhas.
        let line = text.height("Ag", Font::Body, 1000.0);
        let body_h = if n.body.is_empty() { 0.0 } else { text.height(&n.body, Font::Body, w - tx - PAD * k).min(2.0 * line).ceil() };
        let h = ((PAD * 2.0 + 20.0) * k + body_h).max((ICON + 2.0 * PAD) * k).round();
        // Os ombros saem para os lados do cartão.
        let flare = (FLARE * k).round();
        s.buf = Buffer::new((w + 2.0 * flare) as i32, h as i32);
        s.notice = Some(n);
        (s.cx, s.top, s.pill, s.scale, s.full, s.body_h) = (cx, top, pw, scale, (w, h), body_h);
        if s.dir <= 0.0 && s.t <= 0.0 {
            s.t = 0.0;
        }
        s.dir = 1.0;
    });
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_HIDE);
        SetTimer(Some(hwnd), TIMER_ANIM, 16, None);
    }
    frame();
}

/// Começa a fechar (encolhe de volta para a pílula).
fn close() {
    let hwnd = ST.with_borrow_mut(|s| {
        let s = s.as_mut()?;
        s.dir = -1.0;
        Some(s.hwnd)
    });
    if let Some(hwnd) = hwnd {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_HIDE);
            SetTimer(Some(hwnd), TIMER_ANIM, 16, None);
        }
    }
}

pub fn shutdown() {
    if let Some(s) = ST.with_borrow_mut(|s| s.take()) {
        unsafe {
            let _ = DestroyWindow(s.hwnd);
        }
    }
}

/// Anda a animação um quadro e redesenha.
fn step() {
    let (hwnd, done) = match ST.with_borrow_mut(|s| {
        let s = s.as_mut()?;
        s.t = (s.t + s.dir / FRAMES).clamp(0.0, 1.0);
        Some((s.hwnd, (s.dir > 0.0 && s.t >= 1.0) || (s.dir < 0.0 && s.t <= 0.0), s.dir))
    }) {
        Some((h, d, dir)) => (h, d.then_some(dir)),
        None => return,
    };
    frame();
    unsafe {
        match done {
            Some(dir) if dir > 0.0 => {
                let _ = KillTimer(Some(hwnd), TIMER_ANIM);
                SetTimer(Some(hwnd), TIMER_HIDE, SHOW.as_millis() as u32, None);
            }
            Some(_) => {
                let _ = KillTimer(Some(hwnd), TIMER_ANIM);
                let next = ST.with_borrow_mut(|s| {
                    let s = s.as_mut()?;
                    s.notice = None;
                    s.dir = 0.0;
                    s.queue.pop_front()
                });
                match next {
                    Some(n) => show(n),
                    None => {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                }
            }
            None => {}
        }
    }
}

/// Desenha o quadro atual e manda para a janela.
fn frame() {
    ST.with_borrow_mut(|s| {
        let Some(s) = s.as_mut() else { return };
        let (Some(buf), Some((_, text)), Some(n)) = (&s.buf, &s.text, &s.notice) else { return };
        let k = s.scale;
        let (fw, fh) = s.full;
        // Sai rápido e assenta devagar (ease-out cúbico), como uma mola sem quique.
        let e = 1.0 - (1.0 - s.t).powi(3);
        let lerp = |a: f32, b: f32| a + (b - a) * e;
        // Da largura da pílula e altura zero (dentro da barra) até o cartão cheio.
        let (cw, ch) = (lerp(s.pill, fw), lerp(0.0, fh));
        let flare = (FLARE * k).round();
        let x0 = flare + (fw - cw) / 2.0;

        let bytes = unsafe { std::slice::from_raw_parts_mut(buf.bits, (buf.w * buf.h * 4) as usize) };
        bytes.fill(0);
        let Some(mut pm) = PixmapMut::from_bytes(bytes, buf.w as u32, buf.h as u32) else { return };
        let id = Transform::identity();
        if let Some(p) = notch(x0, cw, ch, RADIUS * k, flare) {
            pm.fill_path(&p, &crate::panel::paint([0, 0, 0, 252]), FillRule::Winding, id, None);
        }

        // O conteúdo aparece no fim da abertura (e some no começo do fechamento).
        let alpha = ((e - 0.75) / 0.25).clamp(0.0, 1.0);
        let mut texts = Vec::new();
        if alpha > 0.0 {
            let (pad, a) = (PAD * k, ICON * k);
            let (ix, iy) = (flare + pad, (fh - a) / 2.0);
            let icon = n.icon.as_ref().and_then(|px| {
                let size = tiny_skia::IntSize::from_wh(crate::notify::ICON, crate::notify::ICON)?;
                tiny_skia::Pixmap::from_vec(px.to_vec(), size)
            });
            match (icon, crate::topbar::rounded_rect(ix, iy, a, a, 10.0 * k)) {
                (Some(img), Some(p)) => {
                    let sc = a / img.width().max(1) as f32;
                    let ts = Transform::from_scale(sc, sc).post_translate(ix, iy);
                    let paint = Paint {
                        shader: Pattern::new(img.as_ref(), SpreadMode::Pad, FilterQuality::Bicubic, alpha, ts),
                        anti_alias: true,
                        ..Default::default()
                    };
                    pm.fill_path(&p, &paint, FillRule::Winding, id, None);
                }
                (None, Some(p)) => {
                    pm.fill_path(&p, &crate::panel::paint([255, 255, 255, (40.0 * alpha) as u8]), FillRule::Winding, id, None);
                    texts.push(op(&String::from_utf16_lossy(&[0xEA8F]), Font::Icon, [ix, iy, a, a], 1.0, alpha, true));
                }
                _ => {}
            }
            let tx = ix + a + 12.0 * k;
            let (timew, right) = (70.0 * k, flare + fw - pad);
            // Com o mouse em cima, a hora dá lugar a "abrir" (o clique abre o app).
            let corner = if s.hover {
                if crate::i18n::is_english() { "Open".to_string() } else { "Abrir".to_string() }
            } else {
                crate::notify::when(n.time)
            };
            let ty = if s.body_h > 0.0 { pad } else { (fh - 20.0 * k) / 2.0 };
            texts.push(op(n.headline(), Font::Bold, [tx, ty, right - timew - tx, 20.0 * k], 1.0, alpha, false));
            texts.push(TextOp { align: DWRITE_TEXT_ALIGNMENT_TRAILING, ..op(&corner, Font::Small, [right - timew, ty, timew, 20.0 * k], 0.6, alpha, false) });
            if s.body_h > 0.0 {
                texts.push(TextOp { wrap: true, ..op(&n.body, Font::Body, [tx, pad + 21.0 * k, right - tx, s.body_h], 0.85, alpha, false) });
            }
        }
        text.draw(buf.memdc, buf.w, buf.h, &texts);

        let pos = POINT { x: s.cx - buf.w / 2, y: s.top };
        let size = SIZE { cx: buf.w, cy: buf.h };
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        unsafe {
            let _ = UpdateLayeredWindow(
                s.hwnd,
                None,
                Some(&pos),
                Some(&size),
                Some(buf.memdc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            // Por cima da barra (também TOPMOST), sem tirar o foco de ninguém.
            let _ = SetWindowPos(s.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
        }
    });
}

/// Forma de entalhe pendurada em y = 0: topo reto (colado na barra) com ombros côncavos de raio
/// `flare` para fora de `x..x + w`, laterais retas e cantos de raio `r` embaixo. Os raios
/// encolhem junto quando o cartão ainda está baixo (no começo e no fim da animação).
fn notch(x: f32, w: f32, h: f32, r: f32, flare: f32) -> Option<tiny_skia::Path> {
    if h < 0.5 || w < 1.0 {
        return None;
    }
    let r = r.min(h * 0.6).min(w / 2.0);
    let f = flare.min((h - r).max(0.0));
    let k = r * 0.5523;
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(x - f, 0.0);
    pb.line_to(x + w + f, 0.0);
    pb.quad_to(x + w, 0.0, x + w, f);
    pb.line_to(x + w, h - r);
    pb.cubic_to(x + w, h - r + k, x + w - r + k, h, x + w - r, h);
    pb.line_to(x + r, h);
    pb.cubic_to(x + r - k, h, x, h - r + k, x, h - r);
    pb.line_to(x, f);
    pb.quad_to(x, 0.0, x - f, 0.0);
    pb.close();
    pb.finish()
}

/// Texto branco com opacidade `ink` × `alpha` (glifo na fonte de ícones se `icon`).
fn op(t: &str, font: Font, rect: [f32; 4], ink: f32, alpha: f32, icon: bool) -> TextOp {
    TextOp {
        text: t.encode_utf16().collect(),
        font,
        rect,
        align: if icon { windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT_CENTER } else { DWRITE_TEXT_ALIGNMENT_LEADING },
        color: [1.0, 1.0, 1.0, ink * alpha],
        wrap: false,
        clip: None,
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_TIMER => {
                match wp.0 {
                    TIMER_ANIM => step(),
                    // Com o mouse em cima, espera ele sair (WM_MOUSELEAVE remarca).
                    TIMER_HIDE if !ST.with_borrow(|s| s.as_ref().is_some_and(|s| s.hover)) => close(),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let first = ST.with_borrow_mut(|s| s.as_mut().is_some_and(|s| !std::mem::replace(&mut s.hover, true)));
                if first {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                    frame();
                }
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                ST.with_borrow_mut(|s| {
                    if let Some(s) = s.as_mut() {
                        s.hover = false;
                    }
                });
                frame();
                SetTimer(Some(hwnd), TIMER_HIDE, 1500, None);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                if let Some(n) = ST.with_borrow(|s| s.as_ref().and_then(|s| s.notice.clone())) {
                    crate::notify::open(&n);
                    crate::notify::remove(Some(n.id));
                }
                close();
                LRESULT(0)
            }
            WM_RBUTTONUP => {
                close();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
