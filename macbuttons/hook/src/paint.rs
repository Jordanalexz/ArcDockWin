//! Desenho da sobreposta num DIB de 32 bits pré-multiplicado, entregue com
//! `UpdateLayeredWindow(ULW_ALPHA)`.
//!
//! Círculos e símbolos com antisserrilhado calculado à mão: a cobertura de cada pixel vem da
//! distância do centro dele até a borda (círculo) ou até o traço (símbolos). O título é
//! desenhado com GDI em branco sobre preto num DIB auxiliar, em tons de cinza; a luminância
//! vira a cobertura alfa na cor do título. Sem Direct2D dentro do programa dos outros.

use core::ffi::c_void;
use core::ptr::null_mut;

use crate::ffi::*;
use crate::win::WinState;

/// Cores do Mac (§7.1).
const RED: (f32, f32, f32) = (255.0, 95.0, 87.0);
const YELLOW: (f32, f32, f32) = (254.0, 188.0, 46.0);
const GREEN: (f32, f32, f32) = (40.0, 200.0, 64.0);

pub fn abs(x: f32) -> f32 {
    if x < 0.0 { -x } else { x }
}

#[allow(unused_unsafe)]
pub fn sqrt(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::{_mm_cvtss_f32, _mm_set_ss, _mm_sqrt_ss};
    #[cfg(target_arch = "x86")]
    use core::arch::x86::{_mm_cvtss_f32, _mm_set_ss, _mm_sqrt_ss};
    // SAFETY: SSE faz parte da base dos dois alvos.
    unsafe { _mm_cvtss_f32(_mm_sqrt_ss(_mm_set_ss(x))) }
}

fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}

/// Bitmap de 32 bits de cima para baixo, selecionado num DC de memória.
pub struct Surface {
    pub dc: Handle,
    bmp: Handle,
    old: Handle,
    pub bits: *mut u32,
    pub w: i32,
    pub h: i32,
}

impl Surface {
    pub const fn new() -> Self {
        Surface { dc: null_mut(), bmp: null_mut(), old: null_mut(), bits: null_mut(), w: 0, h: 0 }
    }

    /// Garante o tamanho; falso se o Windows não deu o bitmap.
    pub fn ensure(&mut self, w: i32, h: i32) -> bool {
        if w <= 0 || h <= 0 {
            return false;
        }
        if self.w == w && self.h == h && !self.bits.is_null() {
            return true;
        }
        self.free();
        unsafe {
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() {
                return false;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: 0,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [0],
            };
            let mut bits: *mut c_void = null_mut();
            let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bmp.is_null() || bits.is_null() {
                if !bmp.is_null() {
                    DeleteObject(bmp);
                }
                DeleteDC(dc);
                return false;
            }
            self.old = SelectObject(dc, bmp);
            self.dc = dc;
            self.bmp = bmp;
            self.bits = bits.cast();
            self.w = w;
            self.h = h;
        }
        true
    }

    pub fn pixels(&mut self) -> &mut [u32] {
        if self.bits.is_null() {
            return &mut [];
        }
        unsafe { core::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize) }
    }

    fn free(&mut self) {
        unsafe {
            if !self.dc.is_null() {
                SelectObject(self.dc, self.old);
                DeleteDC(self.dc);
            }
            if !self.bmp.is_null() {
                DeleteObject(self.bmp);
            }
        }
        // Campo a campo: `*self = Surface::new()` chamaria o Drop do valor antigo (recursão).
        self.dc = null_mut();
        self.bmp = null_mut();
        self.old = null_mut();
        self.bits = null_mut();
        self.w = 0;
        self.h = 0;
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.free();
    }
}

/// Fonte do título, refeita quando muda o DPI.
pub struct Font {
    handle: Handle,
    scale: f32,
}

impl Font {
    pub const fn new() -> Self {
        Font { handle: null_mut(), scale: 0.0 }
    }

    pub fn reset(&mut self) {
        if !self.handle.is_null() {
            unsafe { DeleteObject(self.handle) };
        }
        self.handle = null_mut();
    }

    /// Primeira fonte que existe de fato (o GDI troca nomes desconhecidos por outra fonte, e
    /// `GetTextFace` diz qual veio).
    fn get(&mut self, dc: Handle, scale: f32, tool: bool) -> Handle {
        if !self.handle.is_null() && self.scale == scale {
            return self.handle;
        }
        self.reset();
        self.scale = scale;
        let size = if tool { 12.0 } else { 13.0 };
        let height = -((size * scale + 0.5) as i32);
        let candidates: &[(&str, i32)] = if tool {
            &[("Segoe UI Variable Text\0", 400), ("Segoe UI\0", 400)]
        } else {
            &[
                ("Segoe UI Variable Text Semibold\0", 400),
                ("Segoe UI Variable Text\0", 600),
                ("Segoe UI Semibold\0", 400),
                ("Segoe UI\0", 600),
            ]
        };
        for (i, &(face, weight)) in candidates.iter().enumerate() {
            let mut name = [0u16; 40];
            for (d, b) in name.iter_mut().zip(face.bytes()).take(39) {
                *d = b as u16;
            }
            let f = unsafe {
                CreateFontW(height, 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, 0, 0, CLEARTYPE_QUALITY, 0, name.as_ptr())
            };
            if f.is_null() {
                continue;
            }
            let last = i + 1 == candidates.len();
            let mut got = [0u16; 40];
            let matches = unsafe {
                let old = SelectObject(dc, f);
                GetTextFaceW(dc, got.len() as i32, got.as_mut_ptr());
                SelectObject(dc, old);
                crate::same_text(&got, &name)
            };
            if matches || last {
                self.handle = f;
                return f;
            }
            unsafe { DeleteObject(f) };
        }
        null_mut()
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        self.reset();
    }
}

/// Pinta `(r, g, b)` com opacidade `a` por cima do pixel pré-multiplicado.
fn over(px: &mut u32, (r, g, b): (f32, f32, f32), a: f32) {
    if a <= 0.0 {
        return;
    }
    let a = clamp01(a);
    let d = *px;
    let inv = 1.0 - a;
    let ch = |shift: u32, c: f32| -> u32 {
        let v = c * a + ((d >> shift) & 0xFF) as f32 * inv;
        (v + 0.5).clamp(0.0, 255.0) as u32
    };
    let out_a = (255.0 * a + ((d >> 24) & 0xFF) as f32 * inv + 0.5).clamp(0.0, 255.0) as u32;
    *px = (out_a << 24) | (ch(16, r) << 16) | (ch(8, g) << 8) | ch(0, b);
}

/// Distância do ponto até o segmento `a`–`b`.
fn seg_dist(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 { clamp01(((px - ax) * dx + (py - ay) * dy) / len2) } else { 0.0 };
    let (qx, qy) = (ax + t * dx - px, ay + t * dy - py);
    sqrt(qx * qx + qy * qy)
}

/// Cobertura de um traço de espessura `w` (px) a `d` px do eixo.
fn stroke(d: f32, w: f32) -> f32 {
    // Traço mais fino que 1 px nunca cobre mais que a própria espessura.
    clamp01(w / 2.0 + 0.5 - d).min(w)
}

/// Luminância (0..255) de 0x00RRGGBB.
pub fn luminance(c: u32) -> f32 {
    let (r, g, b) = (((c >> 16) & 0xFF) as f32, ((c >> 8) & 0xFF) as f32, (c & 0xFF) as f32);
    0.299 * r + 0.587 * g + 0.114 * b
}

fn rgb(c: u32) -> (f32, f32, f32) {
    (((c >> 16) & 0xFF) as f32, ((c >> 8) & 0xFF) as f32, (c & 0xFF) as f32)
}

/// Redesenha e entrega a sobreposta na posição `st.rect`.
pub unsafe fn render(st: *mut WinState) {
    unsafe {
        let bar = (*st).bar;
        let r = (*st).rect;
        if bar.is_null() || !(*st).surface.ensure(r.width(), r.height()) {
            return;
        }
        (*st).dirty = false;
        draw(&mut *st);
        GdiFlush();
        let pos = POINT { x: r.left, y: r.top };
        let size = SIZE { cx: r.width(), cy: r.height() };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION { BlendOp: 0, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA };
        UpdateLayeredWindow(bar, null_mut(), &pos, &size, (*st).surface.dc, &src, 0, &blend, ULW_ALPHA);
    }
}

fn draw(st: &mut WinState) {
    let (w, h) = (st.rect.width(), st.rect.height());
    let s = st.scale;
    let dark = st.tool || luminance(st.color) < 128.0;
    let colored = st.active || st.hover;
    let layout = st.layout();
    let avail = [true, st.can_minimize(), st.can_zoom()];
    let (gpu, color, hover, patch) = (st.gpu, st.color, st.hover, st.patch);
    let square = st.fullscreen || unsafe { IsZoomed(st.hwnd) } != 0;
    let xs = [st.circle_x(0), st.circle_x(1), st.circle_x(2)];
    let px = st.surface.pixels();
    px.fill(0);

    // Janelas pela GPU/GTK: o que a moldura pinta com GDI não aparece; o fundo vem daqui,
    // com os cantos de cima arredondados como os do DWM.
    if patch {
        // Modo cobrir: fundo opaco por cima dos botões do programa; o canto de cima à direita
        // acompanha o arredondado da janela (8 px no Windows 11), menos maximizada.
        fill_corner(px, w, h, rgb(color), if square { 0.0 } else { 8.0 * s });
        let rows = crate::win::EDGE_ROWS as i32;
        for (i, edge) in st.edge.iter().enumerate() {
            let y = h - rows + i as i32;
            if let (Some(c), true) = (edge, y >= 0) {
                for p in px.iter_mut().skip((y * w) as usize).take(w as usize) {
                    over(p, rgb(*c), 1.0);
                }
            }
        }
    } else if gpu {
        fill_background(px, w, h, rgb(color), 7.0 * s);
    } else {
        // Zona dos botões com alfa mínimo (invisível): pixel de alfa 0 não recebe o mouse, e
        // o vão entre os círculos apagaria os símbolos no meio do caminho.
        let zone = ((layout.zone() * s) as i32).min(w).max(0) as usize;
        for row in px.chunks_mut(w.max(1) as usize) {
            if let Some(cells) = row.get_mut(..zone) {
                cells.fill(0x0100_0000);
            }
        }
    }

    let fills = [RED, YELLOW, GREEN];
    let grey: ((f32, f32, f32), f32) = if dark { ((255.0, 255.0, 255.0), 0.22) } else { ((0.0, 0.0, 0.0), 0.18) };
    let cy = h as f32 / 2.0;
    let radius = layout.radius * s;
    for i in 0..3 {
        let cx = xs[i];
        let on = colored && avail[i];
        let (fill, alpha) = if on { (fills[i], 1.0) } else { grey };
        let symbol = hover && avail[i];
        circle(px, w, h, cx, cy, radius, s, fill, alpha, on, if symbol { i as i32 } else { -1 });
    }

    if !patch {
        title(st, dark);
    }
}

/// Fundo opaco com só o canto de cima à direita arredondado (`radius` 0 = reto).
fn fill_corner(px: &mut [u32], w: i32, h: i32, color: (f32, f32, f32), radius: f32) {
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let mut cov = 1.0;
            let cx = w as f32 - radius;
            if radius > 0.0 && fy < radius && fx > cx {
                let (dx, dy) = (fx - cx, fy - radius);
                cov = clamp01(radius - sqrt(dx * dx + dy * dy) + 0.5);
            }
            if let Some(p) = px.get_mut((y * w + x) as usize) {
                over(p, color, cov);
            }
        }
    }
}

fn fill_background(px: &mut [u32], w: i32, h: i32, color: (f32, f32, f32), radius: f32) {
    for y in 0..h {
        for x in 0..w {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let mut cov = 1.0;
            if fy < radius {
                let cx = if fx < radius { Some(radius) } else if fx > w as f32 - radius { Some(w as f32 - radius) } else { None };
                if let Some(cx) = cx {
                    let (dx, dy) = (fx - cx, fy - radius);
                    cov = clamp01(radius - sqrt(dx * dx + dy * dy) + 0.5);
                }
            }
            if let Some(p) = px.get_mut((y * w + x) as usize) {
                over(p, color, cov);
            }
        }
    }
}

/// Um círculo: preenchimento, contorno fino (só colorido) e símbolo `symbol` (0 ×, 1 −, 2 +).
#[allow(clippy::too_many_arguments)]
fn circle(
    px: &mut [u32],
    w: i32,
    h: i32,
    cx: f32,
    cy: f32,
    radius: f32,
    s: f32,
    fill: (f32, f32, f32),
    alpha: f32,
    outline: bool,
    symbol: i32,
) {
    let x0 = ((cx - radius - 1.0) as i32).max(0);
    let x1 = ((cx + radius + 2.0) as i32).min(w);
    let y0 = ((cy - radius - 1.0) as i32).max(0);
    let y1 = ((cy + radius + 2.0) as i32).min(h);
    let ring_r = radius - 0.25 * s;
    let ring_w = 0.5 * s;
    let k = radius / (7.0 * s);
    for y in y0..y1 {
        for x in x0..x1 {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let (dx, dy) = (fx - cx, fy - cy);
            let d = sqrt(dx * dx + dy * dy);
            let cov = clamp01(radius - d + 0.5);
            if cov <= 0.0 {
                continue;
            }
            let Some(p) = px.get_mut((y * w + x) as usize) else { continue };
            over(p, fill, alpha * cov);
            if outline {
                over(p, (0.0, 0.0, 0.0), 0.12 * stroke(abs(d - ring_r), ring_w) * cov);
            }
            if symbol >= 0 {
                let sym = symbol_cov(symbol, dx, dy, s * k);
                over(p, (0.0, 0.0, 0.0), 0.55 * sym * cov);
            }
        }
    }
}

/// Cobertura do símbolo no ponto (`dx`, `dy` em px a partir do centro).
fn symbol_cov(symbol: i32, dx: f32, dy: f32, s: f32) -> f32 {
    match symbol {
        0 => {
            let e = 2.6 * s;
            let t = 1.2 * s;
            stroke(seg_dist(dx, dy, -e, -e, e, e), t).max(stroke(seg_dist(dx, dy, -e, e, e, -e), t))
        }
        1 => stroke(seg_dist(dx, dy, -3.2 * s, 0.0, 3.2 * s, 0.0), 1.3 * s),
        _ => {
            let e = 3.2 * s;
            let t = 1.3 * s;
            stroke(seg_dist(dx, dy, -e, 0.0, e, 0.0), t).max(stroke(seg_dist(dx, dy, 0.0, -e, 0.0, e), t))
        }
    }
}

/// Título centralizado entre x = 80 pt e largura − 80 pt (70 pt nas janelas de ferramenta).
fn title(st: &mut WinState, dark: bool) {
    if st.title.is_empty() {
        return;
    }
    let s = st.scale;
    let (w, h) = (st.rect.width(), st.rect.height());
    let margin = ((if st.tool { 70.0 } else { 80.0 }) * s) as i32;
    let tw = w - 2 * margin;
    if tw < (20.0 * s) as i32 || !st.text.ensure(tw, h) {
        return;
    }
    let (color, alpha) = match (st.tool, dark, st.active) {
        (true, _, true) => ((255.0, 255.0, 255.0), 0.62),
        (true, _, false) => ((255.0, 255.0, 255.0), 0.38),
        (false, true, true) => ((255.0, 255.0, 255.0), 0.86),
        (false, true, false) => ((255.0, 255.0, 255.0), 0.42),
        (false, false, true) => ((0.0, 0.0, 0.0), 0.85),
        (false, false, false) => ((0.0, 0.0, 0.0), 0.40),
    };
    let dc = st.text.dc;
    let font = st.font.get(dc, s, st.tool);
    if font.is_null() {
        return;
    }
    // O texto é desenhado já na cor final, sobre a cor da barra: a barra nativa tem exatamente
    // essa cor (DWMWA_CAPTION_COLOR), então os pixels do texto podem ir opacos. Usar o brilho de
    // um texto branco sobre preto como alfa engordava e serrilhava as letras escuras (o GDI
    // suaviza com gama, não em linear) e não deixava usar ClearType.
    let bg = st.color & 0x00FF_FFFF;
    let (br, bgr, bb) = (((bg >> 16) & 0xFF) as f32, ((bg >> 8) & 0xFF) as f32, (bg & 0xFF) as f32);
    let mix = |c: f32, b: f32| (c * alpha + b * (1.0 - alpha) + 0.5).clamp(0.0, 255.0) as u32;
    let (tr, tg, tb) = (mix(color.0, br), mix(color.1, bgr), mix(color.2, bb));
    st.text.pixels().fill(bg);
    unsafe {
        let old = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT);
        // COLORREF é 0x00BBGGRR.
        SetTextColor(dc, (tb << 16) | (tg << 8) | tr);
        let mut rc = RECT { left: 0, top: 0, right: tw, bottom: h };
        DrawTextW(
            dc,
            st.title.as_ptr(),
            st.title.len() as i32,
            &mut rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
        SelectObject(dc, old);
        GdiFlush();
    }
    let text = unsafe { core::slice::from_raw_parts(st.text.bits, (tw * h) as usize) };
    let px = st.surface.pixels();
    for y in 0..h {
        for x in 0..tw {
            let Some(&t) = text.get((y * tw + x) as usize) else { continue };
            let t = t & 0x00FF_FFFF;
            // Só os pixels que o texto tocou; o resto continua transparente.
            if t == bg {
                continue;
            }
            if let Some(p) = px.get_mut((y * w + x + margin) as usize) {
                *p = 0xFF00_0000 | t;
            }
        }
    }
}
