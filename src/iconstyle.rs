//! Estilos dos ícones do dock: padrão, escuro, transparente e tingido (cor de destaque).
//!
//! O processamento é feito uma vez, quando o ícone é carregado, em cores 0..1 sem
//! pré-multiplicação:
//! - Ícones sem formato de quadrado (um logotipo solto) ganham um quadrado arredondado por
//!   trás, com o desenho a 70 % do lado. Quadrados de cantos vivos ganham raio de 22,5 %.
//! - Escuro: mede a luz do fundo numa faixa a 12 % da borda; se for clara, os pixels claros e
//!   pouco saturados viram grafite. Fundo escuro fica como está.
//! - Transparente e tingido: o fundo do ícone (medido na borda) vira vidro (claro ou na cor
//!   de destaque); o que difere do fundo vira desenho branco com uma sombra curta; a borda
//!   ganha um brilho com a luz vindo de cima à esquerda (−45°).

use std::cell::Cell;

use tiny_skia::{FillRule, FilterQuality, Pixmap, PixmapPaint, Transform};

use crate::config;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Style {
    Default,
    Dark,
    Clear,
    Tinted,
}

impl Style {
    pub const ALL: [Style; 4] = [Style::Default, Style::Dark, Style::Clear, Style::Tinted];

    pub fn key(self) -> &'static str {
        match self {
            Style::Default => "default",
            Style::Dark => "dark",
            Style::Clear => "clear",
            Style::Tinted => "tinted",
        }
    }

    /// Nome em pt-BR (passa por `i18n::tr` na interface).
    pub fn label(self) -> &'static str {
        match self {
            Style::Default => "Padrão",
            Style::Dark => "Escuro",
            Style::Clear => "Transparente",
            Style::Tinted => "Tingido",
        }
    }

    fn from_key(key: &str) -> Style {
        Style::ALL.into_iter().find(|s| s.key() == key).unwrap_or(Style::Default)
    }
}

pub fn style() -> Style {
    Style::from_key(&config::icon_style())
}

pub fn set_style(s: Style) {
    config::set_icon_style(s.key());
}

thread_local! {
    /// Cor de destaque usada nos ícones tingidos (para saber quando refazer); lida na primeira vez.
    static ACCENT: Cell<Option<[u8; 4]>> = const { Cell::new(None) };
}

const DEFAULT_ACCENT: [u8; 4] = [0, 103, 192, 255];

/// A cor de destaque do Windows mudou: `true` se os ícones tingidos precisam ser refeitos.
pub fn accent_changed(accent: Option<[u8; 4]>) -> bool {
    let accent = accent.unwrap_or(DEFAULT_ACCENT);
    ACCENT.replace(Some(accent)).is_some_and(|old| old != accent) && style() == Style::Tinted
}

/// Ícone no estilo escolhido (o padrão devolve o próprio ícone).
pub fn apply(pm: Pixmap) -> Pixmap {
    let s = style();
    if s == Style::Default {
        return pm;
    }
    let accent = ACCENT.get().unwrap_or_else(|| {
        let a = crate::accent_color().unwrap_or(DEFAULT_ACCENT);
        ACCENT.set(Some(a));
        a
    });
    styled(&pm, s, accent).unwrap_or(pm)
}

/// Imagem em cores 0..1 sem pré-multiplicação.
struct Img {
    w: usize,
    h: usize,
    px: Vec<[f32; 4]>,
}

impl Img {
    fn from_pixmap(pm: &Pixmap) -> Img {
        let px = pm
            .data()
            .chunks_exact(4)
            .map(|c| {
                let a = c[3] as f32 / 255.0;
                if a <= 0.0 {
                    [0.0; 4]
                } else {
                    [c[0] as f32 / 255.0 / a, c[1] as f32 / 255.0 / a, c[2] as f32 / 255.0 / a, a].map(|v| v.min(1.0))
                }
            })
            .collect();
        Img { w: pm.width() as usize, h: pm.height() as usize, px }
    }

    fn to_pixmap(&self) -> Option<Pixmap> {
        let mut pm = Pixmap::new(self.w as u32, self.h as u32)?;
        for (d, p) in pm.data_mut().chunks_exact_mut(4).zip(&self.px) {
            let a = p[3].clamp(0.0, 1.0);
            for k in 0..3 {
                d[k] = (p[k].clamp(0.0, 1.0) * a * 255.0).round() as u8;
            }
            d[3] = (a * 255.0).round() as u8;
        }
        Some(pm)
    }

    fn at(&self, x: usize, y: usize) -> [f32; 4] {
        self.px[y * self.w + x]
    }
}

fn smooth(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn lum(c: [f32; 4]) -> f32 {
    0.2126 * c[0] + 0.7152 * c[1] + 0.0722 * c[2]
}

fn saturation(c: [f32; 4]) -> f32 {
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    if max <= 0.0 { 0.0 } else { (max - min) / max }
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t, a[2] + (b[2] - a[2]) * t]
}

/// Cobertura (0..1) do quadrado arredondado `n` × `n` de raio `r` no centro do pixel (x, y).
fn rounded_cover(x: usize, y: usize, n: f32, r: f32) -> f32 {
    let half = n / 2.0;
    let (px, py) = (x as f32 + 0.5 - half, y as f32 + 0.5 - half);
    let (qx, qy) = (px.abs() - (half - r), py.abs() - (half - r));
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let d = outside + qx.max(qy).min(0.0) - r;
    (0.5 - d).clamp(0.0, 1.0)
}

/// Quadrado com fundo (não um logotipo solto): quase quadrado e cheio.
fn is_tile(img: &Img) -> bool {
    let ratio = img.w as f32 / img.h.max(1) as f32;
    let filled = img.px.iter().filter(|p| p[3] > 0.5).count() as f32 / img.px.len().max(1) as f32;
    (0.9..=1.1).contains(&ratio) && filled >= 0.8
}

/// Põe o ícone solto a 70 % dentro de um quadrado arredondado de cor `bg`.
fn on_tile(pm: &Pixmap, bg: [f32; 3]) -> Option<Pixmap> {
    let n = pm.width().max(pm.height());
    let mut out = Pixmap::new(n, n)?;
    let nf = n as f32;
    let path = crate::topbar::rounded_rect(0.0, 0.0, nf, nf, nf * 0.225)?;
    let mut paint = tiny_skia::Paint::default();
    let [r, g, b] = bg.map(|v| (v * 255.0).round() as u8);
    paint.set_color_rgba8(r, g, b, 255);
    paint.anti_alias = true;
    out.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    let k = nf * 0.7 / pm.width().max(pm.height()) as f32;
    let (tx, ty) = ((nf - pm.width() as f32 * k) / 2.0, (nf - pm.height() as f32 * k) / 2.0);
    let pp = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
    out.draw_pixmap(0, 0, pm.as_ref(), &pp, Transform::from_row(k, 0.0, 0.0, k, tx, ty), None);
    Some(out)
}

/// Quadrado de cantos vivos ganha cantos arredondados (raio de 22,5 %).
fn round_sharp_corners(img: &mut Img) {
    let (w, h) = (img.w, img.h);
    if w < 8 || h < 8 {
        return;
    }
    let corners = [(1, 1), (w - 2, 1), (1, h - 2), (w - 2, h - 2)];
    if corners.iter().filter(|&&(x, y)| img.at(x, y)[3] > 0.5).count() < 3 {
        return;
    }
    let n = w.min(h) as f32;
    for y in 0..h {
        for x in 0..w {
            img.px[y * w + x][3] *= rounded_cover(x, y, n, n * 0.225);
        }
    }
}

const GRAPHITE: [f32; 3] = [0.16, 0.16, 0.17];
const LIGHT_TILE: [f32; 3] = [0.93, 0.93, 0.94];

fn styled(pm: &Pixmap, s: Style, accent: [u8; 4]) -> Option<Pixmap> {
    let mut img = Img::from_pixmap(pm);
    if !is_tile(&img) {
        let bg = if s == Style::Dark { GRAPHITE } else { LIGHT_TILE };
        img = Img::from_pixmap(&on_tile(pm, bg)?);
    } else {
        round_sharp_corners(&mut img);
    }
    match s {
        Style::Default => {}
        Style::Dark => dark(&mut img),
        Style::Clear | Style::Tinted => glass(&mut img, (s == Style::Tinted).then_some(accent)),
    }
    img.to_pixmap()
}

/// Pixels opacos da faixa a `inset` (fração do lado) da borda.
fn band(img: &Img, inset: f32) -> Vec<[f32; 4]> {
    let d = ((img.w.min(img.h) as f32 * inset).round() as usize).min(img.w.min(img.h) / 2);
    let (w, h) = (img.w, img.h);
    let mut out = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let edge = x.min(y).min(w - 1 - x).min(h - 1 - y);
            let p = img.at(x, y);
            if edge == d && p[3] > 0.5 {
                out.push(p);
            }
        }
    }
    out
}

fn average(list: &[[f32; 4]]) -> Option<[f32; 3]> {
    if list.is_empty() {
        return None;
    }
    let n = list.len() as f32;
    let sum = list.iter().fold([0.0; 3], |s, p| [s[0] + p[0], s[1] + p[1], s[2] + p[2]]);
    Some(sum.map(|v| v / n))
}

/// Escuro: fundo claro vira grafite (só o que é claro e pouco saturado; cores ficam).
fn dark(img: &mut Img) {
    // Fundo claro = quase toda a faixa clara e pouco saturada (um ícone metade azul, metade
    // branco, como o do Finder, não conta).
    let ring = band(img, 0.12);
    let light = ring.iter().filter(|p| lum(**p) > 0.6 && saturation(**p) < 0.25).count();
    if ring.is_empty() || light * 10 < ring.len() * 8 {
        return;
    }
    for p in img.px.iter_mut().filter(|p| p[3] > 0.0) {
        let (l, s) = (lum(*p), saturation(*p));
        let t = smooth(0.55, 0.8, l) * (1.0 - smooth(0.12, 0.3, s));
        if t > 0.0 {
            // Quanto mais claro o pixel, mais perto do grafite; os tons do meio viram cinza.
            let g = GRAPHITE[0] + 0.25 * (1.0 - l);
            let [r, gg, b] = mix([p[0], p[1], p[2]], [g, g, g + 0.01], t);
            *p = [r, gg, b, p[3]];
        }
    }
}

/// Distância (px) de cada pixel do formato até a borda dele (fora do formato = 0).
fn distance_map(img: &Img) -> Vec<f32> {
    let (w, h) = (img.w, img.h);
    let big = (w + h) as f32;
    let mut d: Vec<f32> = img.px.iter().map(|p| if p[3] > 0.5 { big } else { 0.0 }).collect();
    // Fora da imagem conta como fora do formato.
    let get = |d: &[f32], x: isize, y: isize| -> f32 {
        if x < 0 || y < 0 || x >= w as isize || y >= h as isize { 0.0 } else { d[y as usize * w + x as usize] }
    };
    let (a, b) = (1.0, std::f32::consts::SQRT_2);
    for y in 0..h as isize {
        for x in 0..w as isize {
            let i = y as usize * w + x as usize;
            if d[i] == 0.0 {
                continue;
            }
            let m = (get(&d, x - 1, y) + a).min(get(&d, x, y - 1) + a).min(get(&d, x - 1, y - 1) + b).min(get(&d, x + 1, y - 1) + b);
            d[i] = d[i].min(m);
        }
    }
    for y in (0..h as isize).rev() {
        for x in (0..w as isize).rev() {
            let i = y as usize * w + x as usize;
            if d[i] == 0.0 {
                continue;
            }
            let m = (get(&d, x + 1, y) + a).min(get(&d, x, y + 1) + a).min(get(&d, x + 1, y + 1) + b).min(get(&d, x - 1, y + 1) + b);
            d[i] = d[i].min(m);
        }
    }
    d
}

/// Desfoque de caixa (horizontal e vertical) de raio `r`.
fn box_blur(v: &[f32], w: usize, h: usize, r: usize) -> Vec<f32> {
    let pass = |src: &[f32], horizontal: bool| -> Vec<f32> {
        let mut out = vec![0.0; src.len()];
        for y in 0..h {
            for x in 0..w {
                let (mut sum, mut n) = (0.0, 0.0);
                for k in -(r as isize)..=r as isize {
                    let (sx, sy) = if horizontal { (x as isize + k, y as isize) } else { (x as isize, y as isize + k) };
                    if sx >= 0 && sy >= 0 && (sx as usize) < w && (sy as usize) < h {
                        sum += src[sy as usize * w + sx as usize];
                        n += 1.0;
                    }
                }
                out[y * w + x] = sum / n;
            }
        }
        out
    };
    pass(&pass(v, true), false)
}

/// Transparente (sem `accent`) ou tingido: vidro no lugar do fundo, desenho branco com sombra
/// e brilho na borda.
fn glass(img: &mut Img, accent: Option<[u8; 4]>) {
    let (w, h) = (img.w, img.h);
    let n = w.min(h) as f32;
    let bg = average(&band(img, 0.08)).unwrap_or(LIGHT_TILE);
    // Desenho = o que difere do fundo.
    let glyph: Vec<f32> = img
        .px
        .iter()
        .map(|p| {
            let d = ((p[0] - bg[0]).powi(2) + (p[1] - bg[1]).powi(2) + (p[2] - bg[2]).powi(2)).sqrt() / 3f32.sqrt();
            let l = (lum(*p) - lum([bg[0], bg[1], bg[2], 1.0])).abs();
            smooth(0.1, 0.28, d.max(l)) * p[3]
        })
        .collect();
    // Sombra: o desenho desfocado, deslocado ~2 px para baixo.
    let off = ((n / 48.0).round() as usize).max(1);
    let blurred = box_blur(&glyph, w, h, ((n / 64.0).round() as usize).max(1));
    let dist = distance_map(img);
    let rim = (n * 0.035).max(1.5);
    // Luz de cima à esquerda (−45°): a borda que olha para ela brilha mais.
    let light = [-std::f32::consts::FRAC_1_SQRT_2, -std::f32::consts::FRAC_1_SQRT_2];
    let tint = accent.map(|a| [a[0], a[1], a[2]].map(|v| v as f32 / 255.0));
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            let shape = img.px[i][3];
            if shape <= 0.0 {
                continue;
            }
            let fy = y as f32 / h as f32;
            // Corpo: vidro claro, um pouco mais forte em cima; ou a cor de destaque.
            let (mut c, mut a) = match tint {
                Some(t) => (mix(t, [1.0; 3], 0.18 * (1.0 - fy)), 0.82),
                None => ([1.0; 3], 0.16 + 0.10 * (1.0 - fy)),
            };
            // Sombra do desenho.
            let sh = if y >= off { blurred[(y - off) * w + x] } else { 0.0 } * 0.35;
            (c, a) = over(c, a, [0.0; 3], sh);
            // Desenho branco.
            (c, a) = over(c, a, [1.0; 3], glyph[i] * 0.95);
            // Brilho da borda, mais forte no lado da luz.
            let near = 1.0 - smooth(0.0, rim, dist[i]);
            if near > 0.0 {
                let gx = dist_at(&dist, w, h, x + 1, y) - dist_at(&dist, w, h, x.wrapping_sub(1), y);
                let gy = dist_at(&dist, w, h, x, y + 1) - dist_at(&dist, w, h, x, y.wrapping_sub(1));
                let len = (gx * gx + gy * gy).sqrt().max(1e-3);
                // Normal para fora = contra o aumento da distância.
                let facing = ((-gx / len) * light[0] + (-gy / len) * light[1]).max(0.0);
                (c, a) = over(c, a, [1.0; 3], near * (0.18 + 0.5 * facing));
            }
            img.px[i] = [c[0], c[1], c[2], a * shape];
        }
    }
}

fn dist_at(d: &[f32], w: usize, h: usize, x: usize, y: usize) -> f32 {
    if x >= w || y >= h { 0.0 } else { d[y * w + x] }
}

/// `src` com opacidade `sa` por cima de (`dst`, `da`), cores sem pré-multiplicação.
fn over(dst: [f32; 3], da: f32, src: [f32; 3], sa: f32) -> ([f32; 3], f32) {
    let sa = sa.clamp(0.0, 1.0);
    let a = sa + da * (1.0 - sa);
    if a <= 0.0 {
        return ([0.0; 3], 0.0);
    }
    let c = [0, 1, 2].map(|k| (src[k] * sa + dst[k] * da * (1.0 - sa)) / a);
    (c, a)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(n: u32, rgba: [u8; 4]) -> Pixmap {
        let mut pm = Pixmap::new(n, n).unwrap();
        pm.fill(tiny_skia::Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]));
        pm
    }

    #[test]
    fn keys_round_trip() {
        for s in Style::ALL {
            assert!(Style::from_key(s.key()) == s);
        }
        assert!(Style::from_key("xyz") == Style::Default);
    }

    #[test]
    fn dark_turns_white_tile_graphite() {
        let pm = styled(&square(64, [250, 250, 250, 255]), Style::Dark, DEFAULT_ACCENT).unwrap();
        let center = &pm.data()[(32 * 64 + 32) * 4..][..4];
        assert!(center[0] < 80 && center[3] == 255, "{center:?}");
        // Canto vivo virou arredondado.
        assert!(pm.data()[3] < 50);
    }

    #[test]
    fn dark_keeps_dark_tile() {
        let pm = styled(&square(64, [20, 60, 160, 255]), Style::Dark, DEFAULT_ACCENT).unwrap();
        let center = &pm.data()[(32 * 64 + 32) * 4..][..4];
        assert!(center[2] > 140, "{center:?}");
    }

    #[test]
    fn loose_logo_gets_tile() {
        // Círculo pequeno no meio de um quadro transparente: não é quadrado cheio.
        let mut pm = Pixmap::new(64, 64).unwrap();
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(255, 0, 0, 255);
        let circle = tiny_skia::PathBuilder::from_circle(32.0, 32.0, 20.0).unwrap();
        pm.fill_path(&circle, &paint, FillRule::Winding, Transform::identity(), None);
        assert!(!is_tile(&Img::from_pixmap(&pm)));
        let out = styled(&pm, Style::Clear, DEFAULT_ACCENT).unwrap();
        // A borda do quadrado agora é opaca (vidro), fora dos cantos.
        assert!(out.data()[(32 * 64 + 2) * 4 + 3] > 0);
    }

    #[test]
    fn glass_glyph_is_white() {
        // Fundo azul com uma faixa branca no meio.
        let mut pm = square(64, [30, 90, 200, 255]);
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(255, 255, 255, 255);
        let r = tiny_skia::Rect::from_xywh(16.0, 28.0, 32.0, 8.0).unwrap();
        pm.fill_rect(r, &paint, Transform::identity(), None);
        let out = Img::from_pixmap(&styled(&pm, Style::Tinted, [200, 40, 40, 255]).unwrap());
        let glyph = out.at(32, 31);
        let body = out.at(32, 50);
        assert!(glyph[0] > 0.9 && glyph[1] > 0.9 && glyph[2] > 0.9, "{glyph:?}");
        // Corpo na cor de destaque (vermelho), não no azul original.
        assert!(body[0] > body[2], "{body:?}");
    }
}

#[cfg(test)]
mod preview {
    use super::*;

    /// Grade de ícones reais nos quatro estilos, para olhar: `ICON_PREVIEW=<arquivo.rgba>`.
    #[test]
    #[ignore]
    fn preview_grid() {
        let Ok(out) = std::env::var("ICON_PREVIEW") else { return };
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let sources: Vec<String> = std::env::var("ICON_SOURCES").unwrap().split('|').map(String::from).collect();
        let n = 96u32;
        let accent = crate::accent_color().unwrap_or(DEFAULT_ACCENT);
        let (cols, rows) = (sources.len() as u32, 4u32);
        let cell = n + 16;
        let mut grid = Pixmap::new(cols * cell, rows * cell).unwrap();
        grid.fill(tiny_skia::Color::from_rgba8(120, 110, 160, 255));
        for (c, src) in sources.iter().enumerate() {
            let Some(icon) = crate::apps::load_icon(src, n as i32) else { continue };
            for (r, s) in Style::ALL.into_iter().enumerate() {
                let pm = if s == Style::Default { icon.clone() } else { styled(&icon, s, accent).unwrap() };
                let k = n as f32 / pm.width().max(pm.height()) as f32;
                let tf = Transform::from_row(k, 0.0, 0.0, k, (c as u32 * cell + 8) as f32, (r as u32 * cell + 8) as f32);
                grid.draw_pixmap(0, 0, pm.as_ref(), &PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() }, tf, None);
            }
        }
        let mut bytes = format!("{} {}\n", grid.width(), grid.height()).into_bytes();
        bytes.extend_from_slice(grid.data());
        std::fs::write(out, bytes).unwrap();
    }
}
