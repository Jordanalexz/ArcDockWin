//! Layout com zoom estilo macOS e desenho do dock.

use std::f32::consts::PI;

use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, PathBuilder, Pixmap, PixmapPaint, Point,
    Rect, SpreadMode, Stroke, Transform,
};

use crate::apps::App;
use crate::side::Side;

pub struct Metrics {
    pub base: f32,   // tamanho normal do ícone
    pub max: f32,    // tamanho máximo com zoom
    pub gap: f32,    // espaço entre ícones
    pub sep: f32,    // espaço extra do separador (fixados | abertos)
    pub pad: f32,    // espaço interno do fundo (em cima e embaixo)
    pub pad_x: f32,  // espaço interno nas pontas
    pub margin: f32, // distância até a borda de baixo
    pub range: f32,  // raio de alcance do zoom
    pub radius: f32, // arredondamento do fundo
    pub dot: f32,    // raio do indicador de app aberto
    /// Lado da tela (side.rs): o desenho é sempre deitado; os ícones saem virados para ficar
    /// em pé depois do giro.
    pub side: Side,
    /// Indicador de app aberto em traço (~1/3 do ícone) em vez do ponto.
    pub line: bool,
}

impl Metrics {
    /// Tamanho dos ícones e ampliação vêm das Configurações (config.rs).
    pub fn new(scale: f32) -> Self {
        use crate::config;
        let (base, gap) = (config::icon_size() * scale, config::icon_gap() * scale);
        let pad = config::dock_padding() * scale;
        let zoom = if config::magnify() { config::magnify_scale() } else { 1.0 };
        Self {
            base,
            max: base * zoom,
            gap,
            // Espaço extra em volta do divisor: o grupo fica bem separado, como no macOS.
            sep: gap + 1.0 * scale,
            pad,
            pad_x: pad,
            margin: config::dock_margin() * scale,
            range: 2.0 * (base + gap), // 2 slots de cada lado
            // No máximo meia altura: o máximo vira uma pílula.
            radius: (config::dock_radius() * scale).min(base / 2.0 + pad),
            dot: 1.7 * scale,
            side: Side::current(),
            line: config::dock_indicator() == "line",
        }
    }

    pub fn window_height(&self) -> i32 {
        (self.margin + self.base + 2.0 * self.pad + (self.max - self.base) + self.pad).ceil() as i32
    }
}

pub struct Theme {
    tint: [u8; 4],
    border: [u8; 4],
    dot: [u8; 4],
    divider: [u8; 4],
    /// Brilho do vidro nas bordas de cima e de baixo (degradê por dentro).
    sheen: [u8; 4],
    /// Pontinhos do app em foco: cor de destaque do Windows.
    accent: [u8; 4],
    pub light: bool,
    /// Liquid Glass: tinta mais clara, brilho especular na borda e reflexo por dentro.
    liquid: bool,
}

impl Theme {
    pub fn new(light: bool, accent: Option<[u8; 4]>) -> Self {
        // Opacidade da tinta: a das Configurações (padrão 50%).
        let alpha = (crate::config::dock_opacity() / 100.0 * 255.0).round() as u8;
        // Cor do vidro: a do tema do Windows, clara, escura ou a de destaque. Na de destaque,
        // pontos e bordas seguem o quanto ela é clara.
        let glass = crate::config::dock_glass();
        let tinted = accent.filter(|_| glass == "accent");
        let light = match (glass.as_str(), tinted) {
            ("light", _) => true,
            ("dark", _) => false,
            (_, Some([r, g, b, _])) => 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32 > 160.0,
            _ => light,
        };
        let (tint, border, dot, divider, sheen) = if light {
            ([250, 250, 252, alpha], [255, 255, 255, 178], [0, 0, 0, 170], [0, 0, 0, 45], [0, 0, 0, 0])
        } else {
            // Vidro escuro clássico (o brilho "sheen" fica zerado por padrão).
            ([40, 40, 44, alpha], [255, 255, 255, 58], [255, 255, 255, 210], [255, 255, 255, 60], [0, 0, 0, 0])
        };
        let liquid = crate::config::liquid_glass();
        // Liquid Glass: o vidro fica mais transparente (o fundo desfocado aparece mais) e com
        // um véu branco no lugar do cinza; quem dá o "volume" é o brilho desenhado em `glass_sheen`.
        let tint = match (liquid, light) {
            (false, _) => tint,
            (true, true) => [255, 255, 255, (alpha as f32 * 0.6) as u8],
            (true, false) => [30, 30, 34, (alpha as f32 * 0.55) as u8],
        };
        let (tint, accent) = match tinted {
            // Vidro na cor de destaque: o app em foco não pode usar a mesma cor.
            Some([r, g, b, _]) => ([r, g, b, if liquid { (alpha as f32 * 0.6) as u8 } else { alpha }], [dot[0], dot[1], dot[2], 255]),
            None => (tint, accent.unwrap_or(dot)),
        };
        Self { tint, border, dot, divider, sheen, accent, light, liquid }
    }
}

pub struct Slot {
    pub x: f32,
    pub size: f32,
    /// Deslocamento só do desenho do ícone (arrastado), sem mexer no fundo nem no separador.
    pub dx: f32,
}

/// Posição e tamanho de cada ícone dado o mouse em `mx` e a intensidade do hover (0..1).
/// `weights`: quanto cada item ocupa (0..1), com o espaço depois dele; menos de 1 só enquanto
/// uma janela minimizada entra ou sai do dock.
/// `seps`: índices dos itens com separador depois (último fixado; último app antes das pilhas).
pub fn layout(weights: &[f32], seps: &[usize], width: f32, m: &Metrics, mx: f32, hover: f32) -> Vec<Slot> {
    let n = weights.len();
    if n == 0 {
        return Vec::new();
    }
    let extra = |i: usize| m.sep * seps.iter().filter(|&&s| i > s).count() as f32;
    let advance = |i: usize, size: f32| size + weights[i] * m.gap;
    let base_total = (0..n).map(|i| advance(i, weights[i] * m.base)).sum::<f32>() - m.gap + extra(n - 1);
    let left = |total: f32| (width - total) / 2.0;
    let mut base_x = left(base_total);

    let sizes: Vec<f32> = (0..n)
        .map(|i| {
            let w = weights[i];
            let center = base_x + extra(i) + w * m.base / 2.0;
            base_x += advance(i, w * m.base);
            let d = (mx - center).abs();
            let f = if d < m.range { 0.5 * (1.0 + (PI * d / m.range).cos()) } else { 0.0 };
            w * (m.base + (m.max - m.base) * f * hover)
        })
        .collect();

    let total = sizes.iter().enumerate().map(|(i, &s)| advance(i, s)).sum::<f32>() - m.gap + extra(n - 1);
    let mut x = left(total);
    sizes
        .into_iter()
        .enumerate()
        .map(|(i, size)| {
            let slot = Slot { x, size, dx: 0.0 };
            x += advance(i, size);
            if seps.contains(&i) {
                x += m.sep;
            }
            slot
        })
        .collect()
}

/// Retângulo do fundo (esquerda, topo, direita, base), em pixels inteiros.
pub fn box_rect(slots: &[Slot], m: &Metrics, height: f32) -> Option<(i32, i32, i32, i32)> {
    let (first, last) = (slots.first()?, slots.last()?);
    let bottom = height - m.margin;
    Some((
        (first.x - m.pad_x).round() as i32,
        (bottom - m.base - 2.0 * m.pad).round() as i32,
        (last.x + last.size + m.pad_x).round() as i32,
        bottom.round() as i32,
    ))
}

/// Item desenhado no dock: um app (ou pilha), ou uma janela minimizada.
pub enum Item<'a> {
    App(&'a App),
    /// Janela minimizada: a miniatura (DWM) fica numa janela por baixo; aqui só o furo no
    /// fundo e o ícone do app no canto. `aspect`: largura / altura da janela.
    Mini { icon: Option<&'a Pixmap>, aspect: f32 },
}

/// Transformação do quadrado de um ícone (lado `s`, canto em `x0`, `y0` no desenho deitado):
/// leva o ícone em pé (coordenadas locais 0..s) para o desenho, já virado ao contrário do
/// giro que o lado aplica na janela.
pub fn upright(side: Side, x0: f32, y0: f32, s: f32) -> Transform {
    match side {
        Side::Bottom => Transform::from_translate(x0, y0),
        // Na janela: x = espessura - v, y = u.
        Side::Left => Transform::from_row(0.0, -1.0, 1.0, 0.0, x0, y0 + s),
        // Na janela: x = v, y = u.
        Side::Right => Transform::from_row(0.0, 1.0, 1.0, 0.0, x0, y0),
    }
}

/// Retângulo da miniatura dentro do quadrado do ícone (esquerda, topo, direita, base), na
/// proporção da janela (no desenho deitado: nas laterais, largura e altura trocadas).
pub fn mini_rect(slot: &Slot, icon_bottom: f32, aspect: f32, side: Side) -> (f32, f32, f32, f32) {
    let aspect = if side.vertical() { 1.0 / aspect.max(0.01) } else { aspect };
    let inset = slot.size * 0.06;
    let side = slot.size - 2.0 * inset;
    let (w, h) = if aspect >= 1.0 { (side, side / aspect) } else { (side * aspect, side) };
    let (cx, cy) = (slot.x + slot.dx + slot.size / 2.0, icon_bottom - slot.size / 2.0);
    (cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0)
}

/// Arredondamento da miniatura.
pub fn mini_radius(slot: &Slot) -> f32 {
    slot.size * 0.06
}

pub fn draw(
    pm: &mut Pixmap,
    slots: &[Slot],
    seps: &[usize],
    items: &[Item],
    m: &Metrics,
    theme: &Theme,
    hover: f32,
    focus: Option<usize>,
    fast: bool,
) {
    pm.fill(Color::TRANSPARENT);
    let Some((l, t, r, b)) = box_rect(slots, m, pm.height() as f32) else {
        return;
    };
    let (l, t, r, b) = (l as f32, t as f32, r as f32, b as f32);
    let icon_bottom = b - m.pad;
    let id = Transform::identity();

    // Área quase invisível acima do fundo: mantém o mouse "dentro" do dock enquanto há zoom
    // (pixels com alfa 0 deixam o clique passar para a janela de trás).
    if hover > 0.01 {
        if let Some(rect) = Rect::from_ltrb(l, 0.0, r, t) {
            pm.fill_rect(rect, &solid([0, 0, 0, 1]), id, None);
        }
    }

    // Vidro: o desfoque vem da janela de fundo; aqui só a tinta e a borda.
    if let Some(bg) = rounded_rect(l, t, r - l, b - t, m.radius) {
        pm.fill_path(&bg, &solid(theme.tint), FillRule::Winding, id, None);
        let [sr, sg, sb, sa] = theme.sheen;
        let c = |a: u8| Color::from_rgba8(sr, sg, sb, a);
        let stops = vec![
            GradientStop::new(0.0, c(sa)),
            GradientStop::new(0.4, c(0)),
            GradientStop::new(0.65, c(0)),
            GradientStop::new(1.0, c(sa)),
        ];
        if let Some(shader) =
            LinearGradient::new(Point::from_xy(0.0, t), Point::from_xy(0.0, b), stops, SpreadMode::Pad, id)
        {
            let paint = Paint { shader, anti_alias: true, ..Default::default() };
            pm.fill_path(&bg, &paint, FillRule::Winding, id, None);
        }
    }
    if theme.liquid {
        glass_sheen(&mut pm.as_mut(), l, t, r, b, m.radius, theme.light, m.pad);
    } else if let Some(border) = rounded_rect(l + 0.5, t + 0.5, r - l - 1.0, b - t - 1.0, (m.radius - 0.5).max(0.0)) {
        let stroke = Stroke { width: 1.0, ..Default::default() };
        pm.stroke_path(&border, &solid(theme.border), &stroke, id, None);
    }

    // Divisores: 1 px, quase a altura do ícone, centralizados no fundo.
    let div_h = (m.base * 0.9).round();
    let div_top = ((t + b - div_h) / 2.0).round();
    for s in seps.iter().filter_map(|&s| slots.get(s)) {
        let x = (s.x + s.size + (m.gap + m.sep) / 2.0).round() + 0.5;
        if let Some(rect) = Rect::from_xywh(x - 0.5, div_top, 1.0, div_h) {
            pm.fill_rect(rect, &solid(theme.divider), id, None);
        }
    }

    // Bilinear nos quadros intermediários da animação (~2,5x mais barato); o quadro final sai em Bicubic.
    let quality = if fast { FilterQuality::Bilinear } else { FilterQuality::Bicubic };
    let icon_paint = PixmapPaint { quality, ..Default::default() };
    for (i, (slot, item)) in slots.iter().zip(items).enumerate() {
        let app = match item {
            Item::App(app) => *app,
            Item::Mini { icon, aspect } => {
                draw_mini(pm, slot, icon_bottom, *icon, *aspect, &icon_paint, m.side);
                continue;
            }
        };
        // Ícone arrastado: desenhado fora do lugar (o espaço dele continua no layout).
        let sx = slot.x + slot.dx;
        // App pedindo atenção: pula no espaço livre acima (até meio ícone).
        let (lift, alert) = crate::attention::state(&app.windows);
        let y = icon_bottom - slot.size;
        let y = y - lift * y.min(slot.size * 0.5);
        let up = upright(m.side, sx, y, slot.size);
        match &app.icon {
            // O ícone como ele é, ocupando o espaço do app (sem caixa por trás).
            Some(icon) => {
                let (iw, ih) = (icon.width() as f32, icon.height() as f32);
                let s = slot.size / iw.max(ih);
                let ox = (slot.size - iw * s) / 2.0;
                let oy = (slot.size - ih * s) / 2.0;
                let tr = up.pre_concat(Transform::from_row(s, 0.0, 0.0, s, ox, oy));
                pm.draw_pixmap(0, 0, icon.as_ref(), &icon_paint, tr, None);
            }
            None => {
                if let Some(p) = rounded_rect(sx, y, slot.size, slot.size, slot.size * 0.22) {
                    pm.fill_path(&p, &solid([120, 120, 128, 220]), FillRule::Winding, id, None);
                }
            }
        }
        if alert {
            let r = m.dot * 2.5;
            // No canto de cima à direita do ícone em pé.
            let mut c = [Point::from_xy(slot.size - r, r)];
            up.map_points(&mut c);
            if let Some(badge) = PathBuilder::from_circle(c[0].x, c[0].y, r) {
                pm.fill_path(&badge, &solid([255, 59, 48, 255]), FillRule::Winding, id, None);
            }
        }
        // macOS-style single running-app indicator; the focused app uses the system accent.
        if !app.windows.is_empty() {
            let color = if focus == Some(i) { theme.accent } else { theme.dot };
            let w = if m.line { slot.size / 3.0 } else { m.dot * 3.6 };
            let h = m.dot * 1.5;
            let x = sx + slot.size / 2.0 - w / 2.0;
            let y = icon_bottom + m.pad / 2.0 + 0.5 - h / 2.0;
            if let Some(indicator) = rounded_rect(x, y, w, h, h / 2.0) {
                pm.fill_path(&indicator, &solid(color), FillRule::Winding, id, None);
            }
        }
    }
}

/// Acabamento "Liquid Glass" por cima da tinta, numa forma de cantos arredondados:
/// - luz entrando por cima (véu branco que some até o meio) e um reflexo fraco embaixo;
/// - borda especular: clara no canto de cima à esquerda e no de baixo à direita, quase some
///   nos outros (a luz "dobrando" na espessura do vidro);
/// - uma segunda borda, mais para dentro e mais suave, que dá a sensação de espessura.
/// `depth` é a espessura aparente (o dock usa o espaço interno).
#[allow(clippy::too_many_arguments)]
pub fn glass_sheen(pm: &mut tiny_skia::PixmapMut, l: f32, t: f32, r: f32, b: f32, radius: f32, light: bool, depth: f32) {
    let id = Transform::identity();
    let (w, h) = (r - l, b - t);
    if w < 4.0 || h < 4.0 {
        return;
    }
    let white = |a: u8| Color::from_rgba8(255, 255, 255, a);
    let gradient = |p0: Point, p1: Point, stops: Vec<GradientStop>| {
        LinearGradient::new(p0, p1, stops, SpreadMode::Pad, id)
            .map(|shader| Paint { shader, anti_alias: true, ..Default::default() })
    };
    let (top, bottom, rim_hi, rim_lo, inner) = if light { (70, 22, 255, 120, 110) } else { (30, 12, 200, 70, 60) };

    if let Some(body) = rounded_rect(l, t, w, h, radius) {
        let reach = (depth * 2.2).min(h * 0.55) / h;
        let stops = vec![
            GradientStop::new(0.0, white(top)),
            GradientStop::new(reach, white(0)),
            GradientStop::new(1.0 - reach * 0.6, white(0)),
            GradientStop::new(1.0, white(bottom)),
        ];
        if let Some(paint) = gradient(Point::from_xy(0.0, t), Point::from_xy(0.0, b), stops) {
            pm.fill_path(&body, &paint, FillRule::Winding, id, None);
        }
    }

    // Borda especular: o degradê corre na diagonal, do canto de cima à esquerda ao de baixo à direita.
    if let Some(edge) = rounded_rect(l + 0.6, t + 0.6, w - 1.2, h - 1.2, (radius - 0.6).max(0.0)) {
        let stops = vec![
            GradientStop::new(0.0, white(rim_hi)),
            GradientStop::new(0.3, white(rim_lo / 2)),
            GradientStop::new(0.55, white(rim_lo / 4)),
            GradientStop::new(1.0, white(rim_lo)),
        ];
        if let Some(paint) = gradient(Point::from_xy(l, t), Point::from_xy(r, b), stops) {
            pm.stroke_path(&edge, &paint, &Stroke { width: 1.2, ..Default::default() }, id, None);
        }
    }

    // Borda interna: luz que atravessa a espessura, forte em cima e fraca embaixo.
    let inset = 2.0;
    if let Some(edge) = rounded_rect(l + inset, t + inset, w - 2.0 * inset, h - 2.0 * inset, (radius - inset).max(0.0)) {
        let stops = vec![
            GradientStop::new(0.0, white(inner)),
            GradientStop::new(0.45, white(0)),
            GradientStop::new(0.8, white(0)),
            GradientStop::new(1.0, white(inner / 3)),
        ];
        if let Some(paint) = gradient(Point::from_xy(0.0, t), Point::from_xy(0.0, b), stops) {
            pm.stroke_path(&edge, &paint, &Stroke { width: 1.0, ..Default::default() }, id, None);
        }
    }
}

/// Janela minimizada: abre um furo na tinta do fundo onde a miniatura aparece (com alfa 1, para
/// o clique continuar no dock) e põe o ícone do app no canto de baixo, à direita.
fn draw_mini(
    pm: &mut Pixmap,
    slot: &Slot,
    icon_bottom: f32,
    icon: Option<&Pixmap>,
    aspect: f32,
    paint: &PixmapPaint,
    side_of: Side,
) {
    if slot.size < 1.0 {
        return;
    }
    let id = Transform::identity();
    let (l, t, r, b) = mini_rect(slot, icon_bottom, aspect, side_of);
    if let Some(hole) = rounded_rect(l, t, r - l, b - t, mini_radius(slot)) {
        let mut p = solid([0, 0, 0, 1]);
        p.blend_mode = tiny_skia::BlendMode::Source;
        pm.fill_path(&hole, &p, FillRule::Winding, id, None);
    }
    // O resto do quadrado também segura o clique (acima do fundo, com o zoom).
    if let Some(rect) = Rect::from_xywh(slot.x + slot.dx, icon_bottom - slot.size, slot.size, slot.size) {
        let mut p = solid([0, 0, 0, 1]);
        p.blend_mode = tiny_skia::BlendMode::DestinationOver;
        pm.fill_rect(rect, &p, id, None);
    }
    let Some(icon) = icon else { return };
    // No canto de baixo à direita da miniatura em pé.
    let side = slot.size * 0.42;
    let s = side / (icon.width().max(icon.height()) as f32);
    let up = upright(side_of, slot.x + slot.dx, icon_bottom - slot.size, slot.size);
    let o = slot.size - side;
    pm.draw_pixmap(0, 0, icon.as_ref(), paint, up.pre_concat(Transform::from_row(s, 0.0, 0.0, s, o, o)), None);
}

pub(crate) fn solid([r, g, b, a]: [u8; 4]) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(r, g, b, a);
    p.anti_alias = true;
    p
}

pub(crate) fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w / 2.0).min(h / 2.0);
    // Constante de Bézier para quartos de círculo.
    let k = r * 0.5523;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

/// O ícone como ele é, ocupando a caixa `size` × `size` em (x, y) sem caixa por trás;
/// sem ícone, um quadrado cinza arredondado. Usado pelo alternador de apps.
pub(crate) fn draw_icon(pm: &mut Pixmap, icon: Option<&Pixmap>, x: f32, y: f32, size: f32, paint: &PixmapPaint) {
    match icon {
        Some(icon) => {
            let (iw, ih) = (icon.width() as f32, icon.height() as f32);
            let s = size / iw.max(ih);
            let ox = x + (size - iw * s) / 2.0;
            let oy = y + (size - ih * s) / 2.0;
            let tr = Transform::from_row(s, 0.0, 0.0, s, ox, oy);
            pm.draw_pixmap(0, 0, icon.as_ref(), paint, tr, None);
        }
        None => {
            if let Some(p) = rounded_rect(x, y, size, size, size * 0.22) {
                pm.fill_path(&p, &solid([120, 120, 128, 220]), FillRule::Winding, Transform::identity(), None);
            }
        }
    }
}
