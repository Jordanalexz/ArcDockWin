//! Desenho da janela do Finder: barra lateral sobre o Mica, barra de ferramentas, barra de
//! abas, itens em ícones, lista ou galeria, rodapé. Tudo numa DIB (tiny-skia para as formas, DirectWrite para o texto).

use tiny_skia::{FillRule, FilterQuality, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Stroke, Transform};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
};

use std::path::Path;
use std::rc::Rc;

use super::items::{self, Col, Entry};
use super::shell::{IconKey, Want};
use super::{BIG, CELL_H, GAL_MAX, GAL_THUMB, Geo, Hit, Mode, PAD, ROW, SIDE, SMALL, Win, tags};
use crate::i18n::tr;
use crate::panel::{Buffer, Font, Palette, TextOp, WHITE, paint, rgba};
use crate::topbar::rounded_rect;

pub(super) const LEAD: DWRITE_TEXT_ALIGNMENT = DWRITE_TEXT_ALIGNMENT_LEADING;
const TRAIL: DWRITE_TEXT_ALIGNMENT = DWRITE_TEXT_ALIGNMENT_TRAILING;
pub(super) const CENTER: DWRITE_TEXT_ALIGNMENT = DWRITE_TEXT_ALIGNMENT_CENTER;

/// Cores próprias do Finder (o resto vem da paleta dos painéis).
struct Colors {
    pane: [u8; 4],
    stripe: [u8; 4],
    side: [u8; 4],
    sel: [u8; 4],
    sel_text: [f32; 4],
    soft_sel: [u8; 4],
    segment: [u8; 4],
    thumb: [u8; 4],
    light_off: [u8; 4],
    /// Fundo da barra de abas (a aba ativa tem o fundo da janela).
    tabs: [u8; 4],
    /// Fundo neutro do palco da Galeria.
    stage: [u8; 4],
}

fn colors(light: bool, active: bool, pal: &Palette) -> Colors {
    let inactive_sel = if light { [216, 216, 220, 255] } else { [68, 68, 72, 255] };
    Colors {
        pane: if light { [255, 255, 255, 255] } else { [30, 30, 32, 255] },
        stripe: if light { [244, 245, 247, 255] } else { [37, 37, 40, 255] },
        side: if light { [236, 236, 241, 70] } else { [16, 16, 18, 70] },
        sel: if active { pal.accent } else { inactive_sel },
        sel_text: if active { WHITE } else { pal.ink },
        soft_sel: if light { [0, 0, 0, 22] } else { [255, 255, 255, 30] },
        segment: if light { [0, 0, 0, 30] } else { [255, 255, 255, 40] },
        thumb: if light { [0, 0, 0, 80] } else { [255, 255, 255, 90] },
        light_off: if light { [208, 208, 212, 255] } else { [84, 84, 88, 255] },
        tabs: if light { [232, 232, 236, 255] } else { [20, 20, 22, 255] },
        stage: if light { [240, 240, 243, 255] } else { [22, 22, 24, 255] },
    }
}

/// Colunas da lista: (coluna, x, largura, alinhamento). Data, Tamanho, Tipo e Pasta têm a
/// largura escolhida pelo usuário (`Win::col_w`); o Nome fica com o resto. A Pasta de cada item
/// só entra nos resultados da busca no índice.
pub(crate) fn list_columns(w: &Win, g: &Geo) -> Vec<(Col, f32, f32, DWRITE_TEXT_ALIGNMENT)> {
    let s = g.s;
    let right = g.cx + g.cw - 16.0 * s;
    let mut x = right;
    let mut cols = Vec::new();
    let [modified, size, kind, place] = w.col_w;
    // Da direita para a esquerda; quando falta espaço, sai o Tipo e depois a Pasta.
    let mut wanted: Vec<(Col, f32, DWRITE_TEXT_ALIGNMENT)> = vec![(Col::Kind, kind, LEAD), (Col::Size, size, TRAIL), (Col::Modified, modified, LEAD)];
    if w.found.is_some() {
        wanted.push((Col::Folder, place, LEAD));
    }
    let min_name = 200.0 * s;
    for drop in [Col::Kind, Col::Folder] {
        let used: f32 = wanted.iter().map(|c| (c.1 + 12.0) * s).sum();
        if right - g.cx - 12.0 * s - used < min_name {
            wanted.retain(|c| c.0 != drop);
        }
    }
    for (col, w, align) in wanted {
        let w = w * s;
        x -= w;
        cols.push((col, x, w, align));
        x -= 12.0 * s;
    }
    let name_x = g.cx + 12.0 * s;
    cols.push((Col::Name, name_x, (x - name_x).max(60.0 * s), LEAD));
    cols.reverse();
    cols
}

/// Largura da coluna Nome (para a caixa de renomear).
pub(crate) fn name_width(w: &Win, g: &Geo) -> f32 {
    list_columns(w, g).first().map(|c| c.2).unwrap_or(200.0 * g.s)
}

fn wide(t: &str) -> Vec<u16> {
    t.encode_utf16().collect()
}

pub(crate) fn draw(w: &mut Win) {
    let g = w.geo();
    let (bw, bh) = (g.w as i32, g.h as i32);
    if bw <= 0 || bh <= 0 {
        return;
    }
    if w.buf.as_ref().is_none_or(|b| b.w != bw || b.h != bh) {
        w.buf = None;
        w.buf = Buffer::new(bw, bh);
    }
    let Some(buf) = &w.buf else { return };
    let (memdc, bits) = (buf.memdc, buf.bits);
    let bytes = unsafe { std::slice::from_raw_parts_mut(bits, (bw * bh * 4) as usize) };
    // Transparente: o Mica aparece onde nada for pintado (barra lateral).
    bytes.fill(0);
    let Some(mut pm) = PixmapMut::from_bytes(bytes, bw as u32, bh as u32) else { return };
    let s = g.s;
    let light = crate::light_theme();
    let pal = Palette::new();
    let c = colors(light, w.active, &pal);
    let mut zones: Vec<([f32; 4], Hit)> = Vec::new();

    fill(&mut pm, [0.0, 0.0, g.cx, g.h], 0.0, c.side);
    fill(&mut pm, [g.cx, 0.0, g.cw, g.h], 0.0, c.pane);

    // ---- Conteúdo (o texto dele vai numa passada própria, antes das barras por cima) ----
    let mut body: Vec<TextOp> = Vec::new();
    let clip = [g.cx, g.first, g.w, g.bottom];
    let n = w.view.len();
    let folder = w.folder.clone();
    match w.mode {
        Mode::List => {
            let cols = list_columns(w, &g);
            let row = ROW * s;
            let first = (w.scroll / row).floor().max(0.0) as usize;
            let last = (((w.scroll + g.bottom - g.first) / row).ceil() as usize + 1).min(n);
            for pos in first..last {
                let r = w.item_rect(&g, pos);
                let e = w.items[w.view[pos]].clone();
                let selected = w.sel.contains(&e.file);
                if selected {
                    fill(&mut pm, [r[0] + 6.0 * s, r[1], r[2] - 12.0 * s, r[3]], 5.0 * s, c.sel);
                } else if pos % 2 == 1 {
                    fill(&mut pm, [r[0] + 6.0 * s, r[1], r[2] - 12.0 * s, r[3]], 5.0 * s, c.stripe);
                }
                let ink = if selected { c.sel_text } else { pal.ink };
                let dim = if selected { c.sel_text } else { pal.dim };
                for &(col, x, cw, align) in &cols {
                    let text = match col {
                        Col::Name => {
                            let box_ = [x, r[1] + (ROW - SMALL) / 2.0 * s, SMALL * s, SMALL * s];
                            // A miniatura de verdade, pequena (fotos, vídeos, PDFs); os outros ficam com o ícone.
                            let key = IconKey { path: e.path(&folder), px: (SMALL * s).round() as u32, want: e.want() };
                            icon_or_glyph(&mut pm, &mut body, w.icon(key), box_, e.dir, dim, clip);
                            let tx = x + (SMALL + 6.0) * s;
                            let mut nw = cw - (SMALL + 6.0) * s;
                            // Etiquetas: bolinhas logo depois do nome.
                            let mask = tags::of(&folder, &e.file);
                            if mask != 0 {
                                nw -= tags::dots_width(mask, s) + 6.0 * s;
                                let text_w = w.text.measure(&wide(&e.name), Font::Body, 10_000.0, false).0;
                                let ring = if selected { c.sel } else if pos % 2 == 1 { c.stripe } else { c.pane };
                                tags::draw_dots(&mut pm, tx + text_w.min(nw) + 6.0 * s, r[1] + r[3] / 2.0, mask, s, ring);
                            }
                            // Sem recorte: o "…" do DirectWrite só vale sem ele, e as barras
                            // desenhadas depois cobrem o que passar do topo ou do rodapé.
                            body.push(op(&e.name, Font::Body, [tx, r[1], nw, r[3]], LEAD, ink, None));
                            continue;
                        }
                        Col::Modified => items::format_date(e.modified),
                        Col::Size => {
                            if e.dir {
                                String::from("--")
                            } else {
                                items::format_size(e.size)
                            }
                        }
                        Col::Kind => e.kind.clone(),
                        Col::Folder => e.folder().map(folder_name).unwrap_or_default(),
                    };
                    body.push(op(&text, Font::Body, [x, r[1], cw, r[3]], align, dim, None));
                }
            }
        }
        Mode::Icons => {
            let cols = w.columns(&g);
            let cell_h = CELL_H * s;
            let top_row = ((w.scroll - PAD * s) / cell_h).floor().max(0.0) as usize;
            let rows = ((g.bottom - g.first) / cell_h).ceil() as usize + 2;
            let (first, last) = (top_row * cols, ((top_row + rows) * cols).min(n));
            for pos in first..last {
                let r = w.item_rect(&g, pos);
                let e = w.items[w.view[pos]].clone();
                let selected = w.sel.contains(&e.file);
                let big = BIG * s;
                let (bx, by) = (r[0] + (r[2] - big) / 2.0, r[1] + 6.0 * s);
                if selected {
                    fill(&mut pm, [bx - 6.0 * s, by - 5.0 * s, big + 12.0 * s, big + 10.0 * s], 8.0 * s, c.soft_sel);
                }
                let key = IconKey { path: e.path(&folder), px: big.round() as u32, want: e.want() };
                icon_or_glyph(&mut pm, &mut body, w.icon(key), [bx, by, big, big], e.dir, pal.dim, clip);
                // Nome em até duas linhas; selecionado, numa pílula da cor de destaque.
                let name = wide(&e.name);
                let max_w = r[2] - 10.0 * s;
                let ty = by + big + 7.0 * s;
                // Com etiquetas: nome numa linha só (com "…") e as bolinhas embaixo dele.
                let mask = tags::of(&folder, &e.file);
                if mask != 0 {
                    let line = 17.0 * s;
                    let tw = w.text.measure(&name, Font::Body, 10_000.0, false).0.min(max_w);
                    if selected {
                        let pw = tw + 10.0 * s;
                        fill(&mut pm, [r[0] + (r[2] - pw) / 2.0, ty - 1.0 * s, pw, line + 3.0 * s], 5.0 * s, c.sel);
                    }
                    let ink = if selected { c.sel_text } else { pal.ink };
                    body.push(op(&e.name, Font::Body, [r[0] + 5.0 * s, ty, max_w, line + 1.0 * s], CENTER, ink, None));
                    let dw = tags::dots_width(mask, s);
                    tags::draw_dots(&mut pm, r[0] + (r[2] - dw) / 2.0, ty + line + 8.0 * s, mask, s, c.pane);
                    continue;
                }
                let (tw, full) = w.text.measure(&name, Font::Body, max_w, true);
                let line = 17.0 * s;
                // Caixa com a altura inteira (o texto fica no topo) e corte depois da 2ª linha.
                let th = full.min(2.0 * line).max(line);
                let name_clip = [r[0], ty, r[0] + r[2], (ty + th + 1.0 * s).min(g.bottom)];
                if selected {
                    let pw = tw.min(max_w) + 10.0 * s;
                    fill(&mut pm, [r[0] + (r[2] - pw) / 2.0, ty - 1.0 * s, pw, th + 3.0 * s], 5.0 * s, c.sel);
                }
                let ink = if selected { c.sel_text } else { pal.ink };
                body.push(TextOp {
                    text: name,
                    font: Font::Body,
                    rect: [r[0] + 5.0 * s, ty, max_w, full.max(line) + 1.0 * s],
                    align: CENTER,
                    color: ink,
                    wrap: true,
                    clip: Some([name_clip[0], name_clip[1].max(g.first), name_clip[2], name_clip[3]]),
                });
            }
        }
        Mode::Gallery => gallery(w, &g, &c, &pal, &mut pm, &mut body, &mut zones),
    }

    // Seleção por retângulo.
    if let Some(b) = &w.band {
        let (l, t) = (b.x0.min(b.x1), b.y0.min(b.y1) - w.scroll);
        let r = [l, t, (b.x0 - b.x1).abs(), (b.y0 - b.y1).abs()];
        let [ar, ag, ab, _] = pal.accent;
        fill(&mut pm, r, 2.0 * s, [ar, ag, ab, 40]);
        stroke(&mut pm, r, 2.0 * s, [ar, ag, ab, 170], 1.0);
    }

    // Aviso no meio: carregando, erro, pasta vazia (o erro da pasta não vale nos resultados).
    let notice = if let Some(err) = w.error.as_ref().filter(|_| w.found.is_none()) {
        Some(err.clone())
    } else if n == 0 && w.job.is_some() {
        Some(tr("Buscando…"))
    } else if n == 0 && w.loading {
        Some(tr("Carregando…"))
    } else if n == 0 && (!w.search.is_empty() || w.tag_filter.is_some()) {
        Some(tr("Nenhum resultado"))
    } else if n == 0 {
        Some(tr("Pasta vazia"))
    } else {
        None
    };
    if let Some(t) = notice {
        body.push(op(&t, Font::Title, [g.cx, g.first, g.cw, g.bottom - g.first], CENTER, pal.dim, None));
    }
    w.text.draw(memdc, bw, bh, &body);

    // ---- Barras por cima (cobrem o que rolou para fora) ----
    let Some(mut pm) = PixmapMut::from_bytes(unsafe { std::slice::from_raw_parts_mut(bits, (bw * bh * 4) as usize) }, bw as u32, bh as u32) else {
        return;
    };
    let mut texts: Vec<TextOp> = Vec::new();
    // Cabeçalho da lista.
    if w.mode == Mode::List {
        fill(&mut pm, [g.cx, g.top, g.cw, g.first - g.top], 0.0, c.pane);
        line(&mut pm, g.cx, g.first - 1.0, g.cw, pal.line);
        let cols = list_columns(w, &g);
        for &(col, x, cw, align) in &cols {
            let label = tr(match col {
                Col::Name => "Nome",
                Col::Modified => "Data de Modificação",
                Col::Size => "Tamanho",
                Col::Kind => "Tipo",
                Col::Folder => "Pasta",
            });
            let r = [x - 6.0 * s, g.top, cw + 12.0 * s, g.first - g.top];
            if w.hot == Some(Hit::Header(col)) {
                fill(&mut pm, r, 4.0 * s, pal.hover);
            }
            zones.push((r, Hit::Header(col)));
            let active = w.sort.0 == col;
            let label = if active { format!("{label} {}", if w.sort.1 { "\u{2191}" } else { "\u{2193}" }) } else { label };
            texts.push(op(&label, if active { Font::Bold } else { Font::Body }, [x, g.top, cw, g.first - g.top], align, pal.dim, None));
        }
        // Divisórias entre as colunas: arrastar muda a largura (por cima dos cabeçalhos).
        let hh = g.first - g.top;
        for &(col, x, _, _) in cols.iter().skip(1) {
            let edge = x - 6.0 * s;
            let on = w.hot == Some(Hit::ColEdge(col)) || w.col_drag.as_ref().is_some_and(|d| d.0 == col);
            let ink = if on { pal.accent } else { pal.line };
            fill(&mut pm, [edge.round(), g.top + hh * 0.25, 1.0 * s.max(1.0), hh * 0.5], 0.0, ink);
            zones.push(([edge - 4.0 * s, g.top, 8.0 * s, hh], Hit::ColEdge(col)));
        }
    }

    // Barra de ferramentas.
    fill(&mut pm, [g.cx, 0.0, g.cw, g.bar], 0.0, c.pane);
    line(&mut pm, g.cx, g.bar - 1.0, g.cw, pal.line);
    let btn = 28.0 * s;
    let by = (g.bar - btn) / 2.0;
    let mut bx = g.cx + 12.0 * s;
    // Voltar, Avançar e Pasta acima.
    let nav = [(Hit::Back, 0xE76Bu16, !w.back.is_empty()), (Hit::Forward, 0xE76C, !w.forward.is_empty()), (Hit::Up, 0xE74A, w.can_go_up())];
    for (hit, glyph, enabled) in nav {
        let r = [bx, by, btn, btn];
        if enabled && (w.hot == Some(hit) || w.pressed == Some(hit)) {
            fill(&mut pm, r, 6.0 * s, if w.pressed == Some(hit) { c.segment } else { pal.hover });
        }
        zones.push((r, hit));
        texts.push(op(&String::from_utf16_lossy(&[glyph]), Font::Icon, r, CENTER, if enabled { pal.ink } else { pal.dim }, None));
        bx += btn + 2.0 * s;
    }
    let right = g.w - 12.0 * s;
    let sw = (200.0 * s).min(g.cw * 0.3);
    let search = [right - sw, by, sw, btn];
    let seg_w = 32.0 * s;
    let seg = [search[0] - 12.0 * s - 3.0 * seg_w, by, 3.0 * seg_w, btn];
    // Título: clique abre o menu das pastas acima.
    let title_x = bx + 12.0 * s;
    let room = (seg[0] - 12.0 * s - title_x).max(0.0);
    let tw = w.text.measure(&wide(&w.title), Font::Title, 10_000.0, false).0.min(room);
    if tw > 0.0 {
        let r = [title_x - 6.0 * s, by, tw + 12.0 * s, btn];
        if w.hot == Some(Hit::Title) || w.pressed == Some(Hit::Title) {
            fill(&mut pm, r, 6.0 * s, if w.pressed == Some(Hit::Title) { c.segment } else { pal.hover });
        }
        zones.push((r, Hit::Title));
    }
    texts.push(op(&w.title, Font::Title, [title_x, 0.0, room, g.bar], LEAD, pal.ink, None));

    // Ícones | Lista | Galeria.
    fill(&mut pm, seg, 7.0 * s, pal.control);
    let views = [(Hit::ViewIcons, 0xF0E2u16, Mode::Icons), (Hit::ViewList, 0xE8FD, Mode::List), (Hit::ViewGallery, 0xE8B9, Mode::Gallery)];
    for (i, (hit, glyph, mode)) in views.into_iter().enumerate() {
        let r = [seg[0] + i as f32 * seg_w, by, seg_w, btn];
        if w.mode == mode {
            fill(&mut pm, [r[0] + 2.0 * s, r[1] + 2.0 * s, r[2] - 4.0 * s, r[3] - 4.0 * s], 5.0 * s, c.segment);
        } else if w.hot == Some(hit) {
            fill(&mut pm, [r[0] + 2.0 * s, r[1] + 2.0 * s, r[2] - 4.0 * s, r[3] - 4.0 * s], 5.0 * s, pal.hover);
        }
        zones.push((r, hit));
        texts.push(op(&String::from_utf16_lossy(&[glyph]), Font::Icon, r, CENTER, pal.ink, None));
    }

    // Busca (filtra a pasta aberta).
    fill(&mut pm, search, 7.0 * s, pal.control);
    if w.search_focus {
        stroke(&mut pm, [search[0] + 0.5, search[1] + 0.5, search[2] - 1.0, search[3] - 1.0], 7.0 * s, pal.accent, 1.5 * s);
    }
    zones.push((search, Hit::Search));
    let gx = search[0] + 6.0 * s;
    texts.push(op("\u{E721}", Font::Icon, [gx, by, 18.0 * s, btn], CENTER, pal.dim, None));
    let tx = gx + 22.0 * s;
    let tw = search[2] - (tx - search[0]) - 26.0 * s;
    if w.search.is_empty() && !w.search_focus {
        texts.push(op(&tr("Buscar"), Font::Body, [tx, by, tw, btn], LEAD, pal.dim, None));
    } else {
        texts.push(op(&w.search, Font::Body, [tx, by, tw, btn], LEAD, pal.ink, None));
    }
    if w.search_focus {
        let cw = w.text.measure(&wide(&w.search), Font::Body, 10_000.0, false).0.min(tw);
        fill(&mut pm, [tx + cw + 1.0 * s, by + 7.0 * s, 1.0 * s.max(1.0), btn - 14.0 * s], 0.0, [pal.accent[0], pal.accent[1], pal.accent[2], 255]);
    }
    if !w.search.is_empty() {
        let r = [search[0] + search[2] - 24.0 * s, by, 22.0 * s, btn];
        zones.push((r, Hit::SearchClear));
        texts.push(op("\u{E711}", Font::Icon, r, CENTER, pal.dim, None));
    }

    if w.tabs.len() > 1 {
        tab_bar(w, &g, &c, &pal, &mut pm, &mut texts, &mut zones);
    }
    if g.top > g.scope {
        scope_bar(w, &g, &c, &pal, &mut pm, &mut texts, &mut zones);
    }

    // Rodapé: caminho da pasta à esquerda (clique para digitar outro), itens e espaço livre à direita.
    fill(&mut pm, [g.cx, g.bottom, g.cw, g.foot - g.bottom], 0.0, c.pane);
    line(&mut pm, g.cx, g.bottom, g.cw, pal.line);
    let count = match &w.found {
        // Resultados da busca no índice ("2000+" quando parou no limite).
        Some(f) => {
            let more = if f.full { "+" } else { "" };
            format!("{n}{more} {}", tr(if n == 1 && !f.full { "resultado" } else { "resultados" }))
        }
        None if n == 1 => format!("1 {}", tr("item")),
        None => format!("{n} {}", tr("itens")),
    };
    let picked = w.sel.len();
    let mut status = if picked > 0 { format!("{picked} {} {count}", tr("de")) } else { count };
    if picked > 0 {
        status.push(' ');
        status.push_str(&tr(if picked == 1 { "selecionado" } else { "selecionados" }));
    }
    if let Some(free) = w.free.filter(|_| w.found.is_none()) {
        status.push_str(&format!(", {} {}", items::format_size(free), tr("disponíveis")));
    }
    // Erro ao etiquetar: aparece no lugar da contagem por alguns segundos.
    let (status, status_ink) = match tags::notice(w.hwnd) {
        Some(t) => (t, if light { [0.8, 0.16, 0.1, 1.0] } else { [1.0, 0.47, 0.42, 1.0] }),
        None => (status, pal.dim),
    };
    let fh = g.foot - g.bottom;
    let status_w = (w.text.measure(&wide(&status), Font::Small, 10_000.0, false).0 + 2.0 * s).min(g.cw * 0.4);
    let status_x = g.w - 14.0 * s - status_w;
    texts.push(op(&status, Font::Small, [status_x, g.bottom, status_w, fh], TRAIL, status_ink, None));

    // Caminho: só texto até ser clicado; editando, vira campo com borda (vermelha se não existir).
    let ph = (fh - 6.0 * s).max(10.0 * s);
    let fy = g.bottom + (fh - ph) / 2.0 + 0.5 * s;
    let fx = g.cx + 8.0 * s;
    let room = (status_x - 12.0 * s - fx).max(0.0);
    let tx = fx + 6.0 * s;
    let tbox = |x: f32, width: f32| [x, g.bottom, width, fh];
    // Parado, o campo abraça o texto e o botão de copiar fica logo depois; editando, ocupa tudo.
    let (field, copy) = match &w.path_edit {
        Some(text) => {
            let field = [fx, fy, room, ph];
            let copy = [fx + room - ph, fy, ph, ph];
            let tw = (copy[0] - tx - 2.0 * s).max(0.0);
            fill(&mut pm, field, 5.0 * s, pal.control);
            let border = if w.path_bad { [220, 60, 60, 255] } else { pal.accent };
            stroke(&mut pm, [field[0] + 0.5, field[1] + 0.5, field[2] - 1.0, field[3] - 1.0], 5.0 * s, border, 1.5 * s);
            let width = w.text.measure(&wide(text), Font::Small, 10_000.0, false).0;
            // Texto maior que o campo: mostra o fim, onde está o cursor.
            let x = if width > tw { tx + tw - width } else { tx };
            if w.path_all && !text.is_empty() {
                let (a, b) = (x.max(tx), (x + width).min(tx + tw));
                fill(&mut pm, [a, fy + 3.0 * s, b - a, ph - 6.0 * s], 2.0 * s, [pal.accent[0], pal.accent[1], pal.accent[2], 90]);
            } else {
                let cx = (x + width).min(tx + tw);
                fill(&mut pm, [cx + 1.0 * s, fy + 3.0 * s, 1.0 * s.max(1.0), ph - 6.0 * s], 0.0, [pal.accent[0], pal.accent[1], pal.accent[2], 255]);
            }
            texts.push(op(text, Font::Small, tbox(x, width + 4.0 * s), LEAD, pal.ink, Some([tx, g.bottom, tx + tw, g.foot])));
            (field, copy)
        }
        None => {
            let footer = w.footer_path();
            let path = footer.to_string_lossy();
            let shown = fit_path(w, &path, (room - ph - 16.0 * s).max(0.0));
            let width = w.text.measure(&wide(&shown), Font::Small, 10_000.0, false).0;
            let field = [fx, fy, (width + 12.0 * s).min(room - ph - 2.0 * s).max(0.0), ph];
            if w.hot == Some(Hit::Path) {
                fill(&mut pm, field, 5.0 * s, pal.hover);
            }
            texts.push(op(&shown, Font::Small, tbox(tx, width + 4.0 * s), LEAD, pal.dim, None));
            (field, [fx + field[2] + 2.0 * s, fy, ph, ph])
        }
    };
    zones.push(([field[0], g.bottom, field[2], fh], Hit::Path));
    // Copiar o caminho com um clique.
    if w.hot == Some(Hit::PathCopy) || w.pressed == Some(Hit::PathCopy) {
        fill(&mut pm, copy, 5.0 * s, if w.pressed == Some(Hit::PathCopy) { c.segment } else { pal.hover });
    }
    zones.push((copy, Hit::PathCopy));
    texts.push(op("\u{E8C8}", Font::Icon, copy, CENTER, pal.dim, None));

    // Barra de rolagem fina, por cima da lista (a da Galeria fica na faixa).
    let max = w.max_scroll(&g);
    if max > 0.0 && w.mode != Mode::Gallery {
        let track = [g.w - 9.0 * s, g.first + 3.0 * s, 6.0 * s, g.bottom - g.first - 6.0 * s];
        let visible = g.bottom - g.first;
        let th = (track[3] * visible / (visible + max)).max(28.0 * s);
        let ty = track[1] + (w.scroll / max) * (track[3] - th);
        let r = [track[0], ty, track[2], th];
        fill(&mut pm, r, 3.0 * s, c.thumb);
        zones.push(([g.w - 16.0 * s, ty, 16.0 * s, th], Hit::Thumb));
    }

    // ---- Barra lateral ----
    // Botões da janela: vermelho, amarelo e verde; cinza com a janela inativa.
    const LIGHTS: [[u8; 4]; 3] = [[255, 95, 87, 255], [254, 188, 46, 255], [40, 200, 64, 255]];
    let (d, cy) = (12.0 * s, g.bar / 2.0);
    for (i, color) in LIGHTS.into_iter().enumerate() {
        let cx = (20.0 + 6.0 + i as f32 * 20.0) * s;
        let on = w.active || w.lights_hot;
        fill(&mut pm, [cx - d / 2.0, cy - d / 2.0, d, d], d / 2.0, if on { color } else { c.light_off });
        stroke(&mut pm, [cx - d / 2.0 + 0.5, cy - d / 2.0 + 0.5, d - 1.0, d - 1.0], d / 2.0, [0, 0, 0, 30], 0.8);
        if w.lights_hot {
            symbol(&mut pm, i, cx, cy, s);
        }
        zones.push(([cx - d / 2.0 - 3.0 * s, cy - d / 2.0 - 3.0 * s, d + 6.0 * s, d + 6.0 * s], Hit::Light(i as u8)));
    }
    let mut y = g.bar + 6.0 * s;
    let row = 28.0 * s;
    // A lateral para no rodapé (no modo escolher, acima da faixa de baixo): o que não cabe
    // inteiro fica de fora.
    let section = |texts: &mut Vec<TextOp>, y: &mut f32, label: &str| {
        if *y + 22.0 * s > g.foot {
            *y += 22.0 * s;
            return;
        }
        texts.push(op(&tr(label), Font::Small, [18.0 * s, *y, SIDE * s - 30.0 * s, 22.0 * s], LEAD, pal.dim, None));
        *y += 22.0 * s;
    };
    let place_row = |pm: &mut PixmapMut, texts: &mut Vec<TextOp>, zones: &mut Vec<([f32; 4], Hit)>, y: &mut f32, name: &str, glyph: u16, icon: Option<&Pixmap>, hit: Hit, eject: Option<Hit>, current: bool| {
        let r = [8.0 * s, *y, SIDE * s - 16.0 * s, row];
        if *y + row > g.foot {
            *y += row;
            return;
        }
        if current {
            fill(pm, r, 6.0 * s, c.soft_sel);
        } else if w.hot == Some(hit) {
            fill(pm, r, 6.0 * s, pal.hover);
        }
        zones.push((r, hit));
        let gbox = [r[0] + 6.0 * s, *y, 22.0 * s, row];
        match icon {
            // Ícone do Windows (pasta de nuvem), no tamanho do glifo.
            Some(icon) => icon_or_glyph(pm, texts, Some(icon.clone()), [gbox[0] + 1.0 * s, *y + (row - 20.0 * s) / 2.0, 20.0 * s, 20.0 * s], true, pal.ink, gbox),
            None => texts.push(op(&String::from_utf16_lossy(&[glyph]), Font::Icon, gbox, CENTER, rgba(pal.accent), None)),
        }
        // Ejetar: o símbolo ⏏ desenhado (triângulo sobre um traço), na ponta da linha.
        let mut name_w = r[2] - 40.0 * s;
        if let Some(eject) = eject {
            let b = [r[0] + r[2] - 26.0 * s, *y + (row - 22.0 * s) / 2.0, 22.0 * s, 22.0 * s];
            if w.hot == Some(eject) || w.pressed == Some(eject) {
                fill(pm, b, 5.0 * s, if w.pressed == Some(eject) { c.segment } else { pal.hover });
            }
            zones.push((b, eject));
            let (cx, cy) = (b[0] + b[2] / 2.0, b[1] + b[3] / 2.0);
            let ink = [(pal.dim[0] * 255.0) as u8, (pal.dim[1] * 255.0) as u8, (pal.dim[2] * 255.0) as u8, (pal.dim[3] * 255.0) as u8];
            let mut tri = PathBuilder::new();
            tri.move_to(cx, cy - 5.0 * s);
            tri.line_to(cx + 5.0 * s, cy + 0.5 * s);
            tri.line_to(cx - 5.0 * s, cy + 0.5 * s);
            tri.close();
            if let Some(p) = tri.finish() {
                pm.fill_path(&p, &paint(ink), FillRule::Winding, Transform::identity(), None);
            }
            fill(pm, [cx - 5.0 * s, cy + 2.5 * s, 10.0 * s, 1.6 * s], 0.0, ink);
            name_w -= 22.0 * s;
        }
        texts.push(op(name, Font::Body, [r[0] + 34.0 * s, *y, name_w, row], LEAD, pal.ink, None));
        *y += row;
    };
    section(&mut texts, &mut y, "Favoritos");
    for (i, p) in w.places.iter().enumerate() {
        if i == w.cloud_from && w.cloud_from < w.drives_from {
            y += 8.0 * s;
            section(&mut texts, &mut y, "Nuvem");
        }
        if i == w.drives_from {
            y += 8.0 * s;
            section(&mut texts, &mut y, "Locais");
        }
        place_row(&mut pm, &mut texts, &mut zones, &mut y, &p.name, p.glyph, p.icon.as_ref(), Hit::Place(i), p.eject.then_some(Hit::Eject(i)), p.path == w.folder);
    }
    place_row(&mut pm, &mut texts, &mut zones, &mut y, &tr("Lixeira"), 0xE74D, None, Hit::Trash, None, false);
    // Etiquetas: clicar numa cor filtra a pasta aberta por ela (de novo, tira o filtro).
    y += 8.0 * s;
    section(&mut texts, &mut y, "Etiquetas");
    for (i, (_, name, _)) in tags::COLORS.iter().enumerate() {
        let dot = tags::dot_pixmap(i, (12.0 * s).round() as u32);
        let hit = Hit::Tag(i as u8);
        place_row(&mut pm, &mut texts, &mut zones, &mut y, &tr(name), 0, dot.as_ref(), hit, None, w.tag_filter == Some(i as u8));
    }

    // ---- Modo escolher: faixa de baixo com o nome do arquivo (Salvar), Cancelar e OK ----
    if let Some(p) = &w.pick {
        let (field, cancel, ok) = super::pick_rects(&g);
        fill(&mut pm, [0.0, g.foot, g.w, g.h - g.foot], 0.0, c.pane);
        line(&mut pm, 0.0, g.foot, g.w, pal.line);
        let r = 6.0 * s;
        let border = |pm: &mut PixmapMut, b: [f32; 4]| stroke(pm, [b[0] + 0.5, b[1] + 0.5, b[2] - 1.0, b[3] - 1.0], r, pal.line, 1.0 * s);
        if p.save {
            texts.push(op(&tr("Salvar como:"), Font::Body, [16.0 * s, field[1], g.cx - 24.0 * s, field[3]], LEAD, pal.ink, None));
            fill(&mut pm, field, r, pal.control);
            border(&mut pm, field);
        } else {
            // Abrir: o arquivo selecionado (ou o título do diálogo).
            let one = w.cursor.as_ref().filter(|c| w.sel.contains(*c)).cloned();
            let label = one.unwrap_or_else(|| p.title.clone());
            texts.push(op(&label, Font::Body, [16.0 * s, ok[1], cancel[0] - 32.0 * s, ok[3]], LEAD, pal.dim, None));
        }
        let back = |hit: Hit| if w.pressed == Some(hit) { c.segment } else if w.hot == Some(hit) { pal.hover } else { pal.control };
        fill(&mut pm, cancel, r, back(Hit::PickCancel));
        border(&mut pm, cancel);
        texts.push(op(&tr("Cancelar"), Font::Body, cancel, CENTER, pal.ink, None));
        let ready = p.save || !w.sel.is_empty();
        fill(&mut pm, ok, r, if ready { pal.accent } else { pal.control });
        if !ready {
            border(&mut pm, ok);
        }
        texts.push(op(&tr(if p.save { "Salvar" } else { "Abrir" }), Font::Body, ok, CENTER, if ready { WHITE } else { pal.dim }, None));
        zones.push((cancel, Hit::PickCancel));
        zones.push((ok, Hit::PickOk));
    }

    w.text.draw(memdc, bw, bh, &texts);
    // Dica do botão Pasta acima, por cima de tudo (forma e texto numa passada própria).
    if w.tip
        && let Some(&(r, _)) = zones.iter().find(|z| z.1 == Hit::Up && w.hot == Some(Hit::Up))
        && let Some(mut pm) = PixmapMut::from_bytes(unsafe { std::slice::from_raw_parts_mut(bits, (bw * bh * 4) as usize) }, bw as u32, bh as u32)
    {
        let text = tr("Pasta acima (Ctrl+↑)");
        let tw = w.text.measure(&wide(&text), Font::Small, 10_000.0, false).0 + 16.0 * s;
        let x = r[0].min(g.w - tw - 8.0 * s).max(0.0);
        let b = [x, r[1] + r[3] + 6.0 * s, tw, 22.0 * s];
        let (back, edge) = if light { ([250, 250, 252, 255], [0, 0, 0, 45]) } else { ([44, 44, 48, 255], [255, 255, 255, 35]) };
        fill(&mut pm, b, 5.0 * s, back);
        stroke(&mut pm, [b[0] + 0.5, b[1] + 0.5, b[2] - 1.0, b[3] - 1.0], 5.0 * s, edge, 1.0);
        w.text.draw(memdc, bw, bh, &[op(&text, Font::Small, b, CENTER, pal.ink, None)]);
    }
    w.zones = zones;
}

/// Galeria: o item selecionado grande no palco, a faixa de miniaturas embaixo e, à direita, o
/// painel com os dados dele.
fn gallery(w: &mut Win, g: &Geo, c: &Colors, pal: &Palette, pm: &mut PixmapMut, body: &mut Vec<TextOp>, zones: &mut Vec<([f32; 4], Hit)>) {
    let s = g.s;
    let a = w.gallery(g);
    let folder = w.folder.clone();
    let focus = w.focus_pos().map(|p| w.entry(p).clone());

    // Palco: fundo neutro, a imagem ajustada à área e o nome embaixo.
    fill(pm, a.stage, 0.0, c.stage);
    if let Some(e) = &focus {
        let m = 20.0 * s;
        let name = [a.stage[0] + m, a.stage[1] + a.stage[3] - 34.0 * s, a.stage[2] - 2.0 * m, 26.0 * s];
        let area = [a.stage[0] + m, a.stage[1] + m, a.stage[2] - 2.0 * m, name[1] - 8.0 * s - a.stage[1] - m];
        if area[2] > 8.0 && area[3] > 8.0 {
            stage_image(w, e, &folder, area, pm, body, pal.dim);
        }
        if name[1] > a.stage[1] {
            body.push(op(&e.name, Font::Bold, name, CENTER, pal.ink, None));
        }
    }
    // Botão do painel de informações, no canto do palco.
    let b = [a.stage[0] + a.stage[2] - 36.0 * s, a.stage[1] + 8.0 * s, 28.0 * s, 28.0 * s];
    if a.stage[3] > b[3] + 16.0 * s {
        if a.info.is_some() {
            fill(pm, b, 6.0 * s, c.segment);
        } else if w.hot == Some(Hit::GalleryInfo) {
            fill(pm, b, 6.0 * s, pal.hover);
        }
        zones.push((b, Hit::GalleryInfo));
        body.push(op("\u{E946}", Font::Icon, b, CENTER, pal.ink, None));
    }

    // Faixa: desenhada numa imagem à parte, que corta as miniaturas nas pontas.
    let st = a.strip;
    line(pm, st[0], st[1], st[2], pal.line);
    if let Some(mut strip) = Pixmap::new(st[2].ceil().max(1.0) as u32, st[3].ceil().max(1.0) as u32) {
        let mut spm = strip.as_mut();
        let n = w.view.len();
        let px = (GAL_THUMB * s).round();
        // Só as miniaturas à vista são pedidas.
        let first = ((w.scroll - PAD * s) / a.cell).floor().max(0.0) as usize;
        let last = (((w.scroll + st[2]) / a.cell).ceil() as usize + 1).min(n);
        for pos in first..last {
            let r = w.item_rect(g, pos);
            let (x, y) = (r[0] - st[0], r[1] - st[1]);
            let e = w.entry(pos).clone();
            if w.sel.contains(&e.file) {
                let k = [x + 3.0 * s, y + 3.0 * s, a.cell - 6.0 * s, a.cell - 6.0 * s];
                fill(&mut spm, k, 8.0 * s, c.soft_sel);
                stroke(&mut spm, k, 8.0 * s, pal.accent, 2.0 * s);
            }
            let inner = [x + (a.cell - px) / 2.0, y + (a.cell - px) / 2.0, px, px];
            let key = IconKey { path: e.path(&folder), px: px as u32, want: e.want() };
            match w.icon(key) {
                Some(img) => fit(&mut spm, &img, inner, false),
                None => {
                    let rect = [inner[0] + st[0], inner[1] + st[1], px, px];
                    icon_or_glyph(pm, body, None, rect, e.dir, pal.dim, [st[0], st[1], st[0] + st[2], st[1] + st[3]]);
                }
            }
            // Etiquetas: bolinhas no canto de baixo da miniatura.
            let mask = tags::of(&folder, &e.file);
            if mask != 0 {
                let dw = tags::dots_width(mask, s);
                tags::draw_dots(&mut spm, inner[0] + inner[2] - dw, inner[1] + inner[3] - 5.0 * s, mask, s, c.pane);
            }
        }
        // Rolagem: um traço fino embaixo das miniaturas.
        let max = w.max_scroll(g);
        if max > 0.0 {
            let track = [PAD * s, st[3] - 6.0 * s, st[2] - 2.0 * PAD * s, 3.0 * s];
            let tw = (track[2] * st[2] / (st[2] + max)).max(28.0 * s);
            let tx = track[0] + (w.scroll / max) * (track[2] - tw);
            fill(&mut spm, [tx, track[1], tw, track[3]], 1.5 * s, c.thumb);
        }
        pm.draw_pixmap(st[0] as i32, st[1] as i32, strip.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    }

    // Painel de informações.
    if let Some(ir) = a.info {
        fill(pm, ir, 0.0, c.stripe);
        fill(pm, [ir[0], ir[1], 1.0, ir[3]], 0.0, pal.line);
        if let Some(e) = &focus {
            info_panel(w, e, &folder, ir, pm, body, pal, c.stripe);
        }
    }
}

/// A imagem grande do palco: a miniatura do tamanho da área (só a do selecionado); pasta,
/// arquivo sem miniatura e arquivo de nuvem não baixado ficam com o ícone grande (este, só com o
/// que já estiver no cache: nunca baixa). Enquanto não chega, a miniatura da faixa ampliada.
fn stage_image(w: &mut Win, e: &Entry, folder: &Path, area: [f32; 4], pm: &mut PixmapMut, body: &mut Vec<TextOp>, dim: [f32; 4]) {
    let path = e.path(folder);
    // Lado pedido em degraus de 256 px: mudar o tamanho da janela não pede de novo a cada pixel.
    let side = ((area[2].max(area[3]) / 256.0).ceil() * 256.0).clamp(256.0, GAL_MAX) as u32;
    let icon = |w: &Win, want: Want| w.icon(IconKey { path: path.clone(), px: 256, want }).map(Rc::new);
    let big = if e.dir || e.cloud {
        icon(w, e.want())
    } else {
        match w.big(IconKey { path: path.clone(), px: side, want: Want::Large }) {
            Some(Some(img)) => Some(img),
            Some(None) => icon(w, Want::Icon),
            None => None,
        }
    };
    if let Some(img) = big {
        fit(pm, &img, area, false);
        return;
    }
    let small = IconKey { path: path.clone(), px: (GAL_THUMB * w.scale).round() as u32, want: e.want() };
    match w.peek_icon(&small).flatten() {
        Some(img) => fit(pm, &img, area, true),
        None => icon_or_glyph(pm, body, None, area, e.dir, dim, [area[0], area[1], area[0] + area[2], area[1] + area[3]]),
    }
}

/// Painel da Galeria: nome, tipo e os dados do item (dimensões só de imagens que não estão só
/// na nuvem).
#[allow(clippy::too_many_arguments)]
fn info_panel(w: &mut Win, e: &Entry, folder: &Path, ir: [f32; 4], pm: &mut PixmapMut, body: &mut Vec<TextOp>, pal: &Palette, ring: [u8; 4]) {
    let s = w.scale;
    let x = ir[0] + 16.0 * s;
    let width = (ir[2] - 32.0 * s).max(10.0);
    let bottom = ir[1] + ir[3];
    let mut y = ir[1] + 16.0 * s;
    let line_h = 18.0 * s;
    let name = wide(&e.name);
    let (_, nh) = w.text.measure(&name, Font::Bold, width, true);
    let th = nh.min(3.0 * line_h).max(line_h);
    body.push(TextOp {
        text: name,
        font: Font::Bold,
        rect: [x, y, width, nh.max(line_h) + 1.0 * s],
        align: LEAD,
        color: pal.ink,
        wrap: true,
        clip: Some([x, y, x + width, (y + th + 1.0 * s).min(bottom)]),
    });
    y += th + 4.0 * s;
    body.push(op(&e.kind, Font::Small, [x, y, width, line_h], LEAD, pal.dim, None));
    y += line_h;
    // Etiquetas do item, numa linha de bolinhas embaixo do tipo.
    let mask = tags::of(folder, &e.file);
    if mask != 0 {
        tags::draw_dots(pm, x, y + 8.0 * s, mask, s, ring);
        y += 16.0 * s;
    }
    y += 12.0 * s;
    line(pm, x, y, width, pal.line);
    y += 12.0 * s;
    body.push(op(&tr("Informações"), Font::Bold, [x, y, width, line_h], LEAD, pal.ink, None));
    y += line_h + 8.0 * s;
    let mut rows: Vec<(String, String)> = Vec::new();
    if !e.dir {
        rows.push((tr("Tamanho"), items::format_size(e.size)));
    }
    let date = items::format_date(e.modified);
    if !date.is_empty() {
        rows.push((tr("Data de Modificação"), date));
    }
    if !e.dir && !e.cloud
        && let Some((iw, ih)) = w.image_dims(&e.path(folder))
    {
        rows.push((tr("Dimensões"), format!("{iw} \u{00D7} {ih}")));
    }
    if e.cloud {
        rows.push((tr("Na nuvem"), tr("Ainda não baixado")));
    }
    if let Some(parent) = e.folder() {
        rows.push((tr("Pasta"), parent.to_string_lossy().into_owned()));
    }
    for (label, value) in rows {
        if y + 38.0 * s > bottom {
            break;
        }
        body.push(op(&label, Font::Small, [x, y, width, 16.0 * s], LEAD, pal.dim, None));
        body.push(op(&value, Font::Body, [x, y + 16.0 * s, width, 20.0 * s], LEAD, pal.ink, None));
        y += 44.0 * s;
    }
}

/// `img` ajustada e centrada em `area`; `upscale`: pode ampliar (senão só reduz).
fn fit(pm: &mut PixmapMut, img: &Pixmap, [x, y, w, h]: [f32; 4], upscale: bool) {
    let (iw, ih) = (img.width() as f32, img.height() as f32);
    let mut k = (w / iw).min(h / ih);
    if !upscale {
        k = k.min(1.0);
    }
    if k <= 0.0 {
        return;
    }
    let (dx, dy) = ((x + (w - iw * k) / 2.0).round(), (y + (h - ih * k) / 2.0).round());
    let quality = if k < 0.5 || k > 1.0 { FilterQuality::Bicubic } else { FilterQuality::Bilinear };
    pm.draw_pixmap(0, 0, img.as_ref(), &PixmapPaint { quality, ..Default::default() }, Transform::from_row(k, 0.0, 0.0, k, dx, dy), None);
}

/// Nome da pasta de um resultado da busca (a raiz da unidade fica com o caminho, "D:\\").
fn folder_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string_lossy().into_owned())
}

/// Barra de escopo da busca, abaixo das abas enquanto há texto na busca: "Buscar: Este PC |
/// “pasta”", em segmentos (o escolhido realçado) e, à direita, "Buscando…" com a busca no índice
/// em andamento.
fn scope_bar(w: &Win, g: &Geo, c: &Colors, pal: &Palette, pm: &mut PixmapMut, texts: &mut Vec<TextOp>, zones: &mut Vec<([f32; 4], Hit)>) {
    let s = g.s;
    let h = g.top - g.scope;
    fill(pm, [g.cx, g.scope, g.cw, h], 0.0, c.pane);
    line(pm, g.cx, g.top - 1.0, g.cw, pal.line);
    let mut x = g.cx + 14.0 * s;
    let label = tr("Buscar:");
    let lw = w.text.measure(&wide(&label), Font::Small, 10_000.0, false).0;
    texts.push(op(&label, Font::Small, [x, g.scope, lw + 2.0 * s, h], LEAD, pal.dim, None));
    x += lw + 10.0 * s;
    let busy = w.job.is_some();
    let status_w = if busy { 110.0 * s } else { 0.0 };
    let right = g.w - 14.0 * s - status_w;
    let ph = h - 8.0 * s;
    let here = format!("\u{201C}{}\u{201D}", w.title);
    for (hit, text, on) in [(Hit::ScopePc, tr("Este PC"), w.scope_pc), (Hit::ScopeHere, here, !w.scope_pc)] {
        let font = if on { Font::Bold } else { Font::Body };
        let tw = w.text.measure(&wide(&text), font, 10_000.0, false).0;
        let pw = (tw + 20.0 * s).min((right - x).max(0.0)).min(320.0 * s);
        let r = [x, g.scope + 4.0 * s, pw, ph];
        if on {
            fill(pm, r, 6.0 * s, c.segment);
        } else if w.hot == Some(hit) || w.pressed == Some(hit) {
            fill(pm, r, 6.0 * s, pal.hover);
        }
        zones.push((r, hit));
        texts.push(op(&text, font, [r[0] + 10.0 * s, g.scope, (pw - 20.0 * s).max(0.0), h], LEAD, pal.ink, None));
        x += pw + 4.0 * s;
    }
    if busy {
        texts.push(op(&tr("Buscando…"), Font::Small, [right, g.scope, status_w, h], TRAIL, pal.dim, None));
    }
}

/// Barra de abas (só com duas ou mais, como no Finder): as abas dividem a largura por igual, a
/// ativa tem o fundo da janela e o × aparece com o mouse em cima; o + no fim abre outra.
fn tab_bar(w: &Win, g: &Geo, c: &Colors, pal: &Palette, pm: &mut PixmapMut, texts: &mut Vec<TextOp>, zones: &mut Vec<([f32; 4], Hit)>) {
    let s = g.s;
    let h = g.scope - g.bar;
    fill(pm, [g.cx, g.bar, g.cw, h], 0.0, c.tabs);
    let (mut rects, plus) = w.tab_rects(g);
    // Arrastando, a aba ativa segue o mouse (dentro da barra) por cima das outras.
    let drag = w.tab_drag.as_ref().filter(|d| d.moving);
    if let Some(d) = drag {
        let r = &mut rects[w.cur];
        r[0] = (d.x - d.grab).clamp(g.cx, (plus[0] - r[2]).max(g.cx));
    }
    let dim = rgba8(pal.dim);
    // Divisórias entre as abas e antes do +.
    let tw = rects[0][2];
    for i in 1..=rects.len() {
        fill(pm, [g.cx + i as f32 * tw - 0.5 * s, g.bar + 6.0 * s, 1.0 * s.max(1.0), h - 12.0 * s], 0.0, pal.line);
    }
    line(pm, g.cx, g.scope - 1.0, g.cw, pal.line);
    let order = (0..rects.len()).filter(|&i| i != w.cur).chain([w.cur]);
    for i in order {
        let r = rects[i];
        let active = i == w.cur;
        let hot = matches!(w.hot, Some(Hit::Tab(j) | Hit::TabClose(j)) if j == i);
        if active {
            // Sem a linha de baixo: a aba ativa emenda com a lista.
            fill(pm, [r[0], g.bar, r[2], h], 0.0, c.pane);
            line_v(pm, r[0], g.bar, h, pal.line);
            line_v(pm, r[0] + r[2] - 1.0, g.bar, h, pal.line);
            if drag.is_some_and(|d| d.out) {
                // Solta fora da barra: vira janela nova.
                stroke(pm, [r[0] + 1.0, g.bar + 1.0, r[2] - 2.0, h - 2.0], 5.0 * s, pal.accent, 1.5 * s);
            }
        } else if hot {
            fill(pm, [r[0], g.bar, r[2], h - 1.0], 0.0, pal.hover);
        }
        zones.push((r, Hit::Tab(i)));
        let close = [r[0] + 6.0 * s, g.bar + (h - 18.0 * s) / 2.0, 18.0 * s, 18.0 * s];
        if hot && w.tab_drag.is_none() {
            if w.hot == Some(Hit::TabClose(i)) {
                fill(pm, close, 4.0 * s, if w.pressed == Some(Hit::TabClose(i)) { c.segment } else { pal.hover });
            }
            cross(pm, close[0] + close[2] / 2.0, close[1] + close[3] / 2.0, 3.5 * s, false, dim, 1.2 * s);
        }
        zones.push((close, Hit::TabClose(i)));
        let pad = 28.0 * s;
        let ink = if active { pal.ink } else { pal.dim };
        texts.push(op(&w.tabs[i].title, Font::Body, [r[0] + pad, g.bar, (r[2] - 2.0 * pad).max(0.0), h], CENTER, ink, None));
    }
    // + no fim: aba nova na mesma pasta.
    let b = [plus[0] + (plus[2] - 22.0 * s) / 2.0, g.bar + (h - 22.0 * s) / 2.0, 22.0 * s, 22.0 * s];
    if w.hot == Some(Hit::TabNew) || w.pressed == Some(Hit::TabNew) {
        fill(pm, b, 5.0 * s, if w.pressed == Some(Hit::TabNew) { c.segment } else { pal.hover });
    }
    cross(pm, b[0] + b[2] / 2.0, b[1] + b[3] / 2.0, 5.0 * s, true, dim, 1.3 * s);
    zones.push((plus, Hit::TabNew));
}

/// × ou + desenhado com traços (`k`: meia largura).
fn cross(pm: &mut PixmapMut, cx: f32, cy: f32, k: f32, plus: bool, color: [u8; 4], width: f32) {
    let mut pb = PathBuilder::new();
    if plus {
        pb.move_to(cx - k, cy);
        pb.line_to(cx + k, cy);
        pb.move_to(cx, cy - k);
        pb.line_to(cx, cy + k);
    } else {
        pb.move_to(cx - k, cy - k);
        pb.line_to(cx + k, cy + k);
        pb.move_to(cx - k, cy + k);
        pb.line_to(cx + k, cy - k);
    }
    if let Some(p) = pb.finish() {
        let st = Stroke { width, line_cap: tiny_skia::LineCap::Round, ..Default::default() };
        pm.stroke_path(&p, &paint(color), &st, Transform::identity(), None);
    }
}

/// Cor da paleta (0..1) em bytes.
fn rgba8(c: [f32; 4]) -> [u8; 4] {
    c.map(|v| (v * 255.0).round() as u8)
}

fn line_v(pm: &mut PixmapMut, x: f32, y: f32, h: f32, c: [u8; 4]) {
    fill(pm, [x, y, 1.0, h], 0.0, c);
}

/// `path` cabendo em `width`: tira pastas do começo e põe "…" (o fim é o que importa).
fn fit_path(w: &Win, path: &str, width: f32) -> String {
    let fits = |t: &str| w.text.measure(&wide(t), Font::Small, 10_000.0, false).0 <= width;
    if fits(path) {
        return path.to_string();
    }
    let mut rest = path;
    while let Some(i) = rest.get(1..).and_then(|r| r.find('\\')) {
        rest = &rest[i + 1..];
        let t = format!("\u{2026}{rest}");
        if fits(&t) {
            return t;
        }
    }
    format!("\u{2026}{rest}")
}

pub(super) fn op(text: &str, font: Font, rect: [f32; 4], align: DWRITE_TEXT_ALIGNMENT, color: [f32; 4], clip: Option<[f32; 4]>) -> TextOp {
    TextOp { text: wide(text), font, rect, align, color, wrap: false, clip }
}

pub(super) fn fill(pm: &mut PixmapMut, [x, y, w, h]: [f32; 4], r: f32, c: [u8; 4]) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    if r <= 0.0 {
        if let Some(rect) = tiny_skia::Rect::from_xywh(x, y, w, h) {
            pm.fill_rect(rect, &paint(c), Transform::identity(), None);
        }
    } else if let Some(p) = rounded_rect(x, y, w, h, r.min(w / 2.0).min(h / 2.0)) {
        pm.fill_path(&p, &paint(c), FillRule::Winding, Transform::identity(), None);
    }
}

pub(super) fn stroke(pm: &mut PixmapMut, [x, y, w, h]: [f32; 4], r: f32, c: [u8; 4], width: f32) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    if let Some(p) = rounded_rect(x, y, w, h, r.min(w / 2.0).min(h / 2.0)) {
        pm.stroke_path(&p, &paint(c), &Stroke { width, ..Default::default() }, Transform::identity(), None);
    }
}

fn line(pm: &mut PixmapMut, x: f32, y: f32, w: f32, c: [u8; 4]) {
    fill(pm, [x, y, w, 1.0], 0.0, c);
}

/// ×, − e + dos botões da janela (aparecem com o mouse em cima).
pub(super) fn symbol(pm: &mut PixmapMut, i: usize, cx: f32, cy: f32, s: f32) {
    let k = 3.2 * s;
    let mut pb = PathBuilder::new();
    match i {
        0 => {
            pb.move_to(cx - k, cy - k);
            pb.line_to(cx + k, cy + k);
            pb.move_to(cx - k, cy + k);
            pb.line_to(cx + k, cy - k);
        }
        1 => {
            pb.move_to(cx - k - 0.6 * s, cy);
            pb.line_to(cx + k + 0.6 * s, cy);
        }
        _ => {
            pb.move_to(cx - k, cy);
            pb.line_to(cx + k, cy);
            pb.move_to(cx, cy - k);
            pb.line_to(cx, cy + k);
        }
    }
    if let Some(p) = pb.finish() {
        let st = Stroke { width: 1.3 * s, line_cap: tiny_skia::LineCap::Round, ..Default::default() };
        pm.stroke_path(&p, &paint([0, 0, 0, 150]), &st, Transform::identity(), None);
    }
}

/// Ícone do arquivo dentro de `box_` (proporção mantida); enquanto não chega, um glifo.
fn icon_or_glyph(pm: &mut PixmapMut, texts: &mut Vec<TextOp>, icon: Option<Pixmap>, box_: [f32; 4], dir: bool, color: [f32; 4], clip: [f32; 4]) {
    let [x, y, w, h] = box_;
    match icon {
        Some(icon) => {
            let (iw, ih) = (icon.width() as f32, icon.height() as f32);
            let k = (w / iw).min(h / ih).min(1.0);
            let (dw, dh) = (iw * k, ih * k);
            let (dx, dy) = (x + (w - dw) / 2.0, y + (h - dh) / 2.0);
            let paint = PixmapPaint { quality: FilterQuality::Bilinear, ..Default::default() };
            pm.draw_pixmap(0, 0, icon.as_ref(), &paint, Transform::from_row(k, 0.0, 0.0, k, dx.round(), dy.round()), None);
        }
        None => {
            let glyph = if dir { 0xE8B7u16 } else { 0xE7C3 };
            let font = if w > 32.0 { Font::IconLarge } else { Font::Icon };
            texts.push(TextOp { text: vec![glyph], font, rect: box_, align: CENTER, color, wrap: false, clip: Some(clip) });
        }
    }
}
