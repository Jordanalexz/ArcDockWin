//! Dynamic Island: uma pílula preta na barra do topo, ao lado do relógio, que muda de forma
//! conforme o que está acontecendo.
//!
//! - Mídia tocando: capa pequena e ondas animadas (paradas quando pausada).
//! - Volume mudou: a pílula cresce por [`VOLUME_SHOW`] com o glifo, a barra e o número, e volta.
//! - Nada: a pílula encolhe até sumir.
//! - Notificação nova: o cartão de [`crate::banner`] cresce da pílula com o ícone e o texto.
//! - Clique: abre [`IslandPanel`] embaixo, com a mídia e as notificações da central.
//!
//! O estado é um só para todas as barras. A largura anda até a de destino a cada quadro de
//! [`step`] (a topbar chama no timer dela), o que dá o efeito de a pílula "se moldar".

use std::cell::Cell;
use std::time::{Duration, Instant};

use crate::media::{self, Action};
use crate::panel::{Card, Event, PanelContent, Widget};

/// Quanto tempo a pílula mostra o volume depois da última mudança.
const VOLUME_SHOW: Duration = Duration::from_millis(1500);
/// Larguras de destino (px antes da escala), sem o espaço em volta da pílula.
const MEDIA_W: f32 = 58.0;
const VOLUME_W: f32 = 150.0;
/// Fração da distância que a largura anda por quadro (amortecido, como uma mola sem quique).
const EASE: f32 = 0.32;

const PREV: u32 = 1;
const PLAY: u32 = 2;
const NEXT: u32 = 3;

thread_local! {
    /// Última mudança de volume: quando, nível (0..1) e mudo.
    static VOLUME: Cell<Option<(Instant, f32, bool)>> = const { Cell::new(None) };
    /// Largura atual (px antes da escala) e fase das ondas.
    static WIDTH: Cell<f32> = const { Cell::new(0.0) };
    static PHASE: Cell<u32> = const { Cell::new(0) };
}

/// O que a pílula mostra agora.
pub enum Content {
    None,
    /// Capa (RGBA pré-multiplicado, `media::COVER`²) e se está tocando.
    Media { cover: Option<Vec<u8>>, playing: bool },
    Volume { level: f32, muted: bool },
}

pub fn content() -> Content {
    if let Some((at, level, muted)) = VOLUME.get()
        && at.elapsed() < VOLUME_SHOW
    {
        return Content::Volume { level, muted };
    }
    match media::current() {
        Some(m) => Content::Media {
            // A capa vem em BGRA (para os painéis); a barra desenha em RGBA.
            cover: m.cover.map(|mut px| {
                px.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
                px
            }),
            playing: m.playing,
        },
        None => Content::None,
    }
}

fn target(c: &Content) -> f32 {
    match c {
        Content::None => 0.0,
        Content::Media { .. } => MEDIA_W,
        Content::Volume { .. } => VOLUME_W,
    }
}

/// Largura atual (px antes da escala); 0 = sem pílula.
pub fn width() -> f32 {
    WIDTH.get()
}

/// O conteúdo só aparece com a pílula (quase) no tamanho dele: durante a mudança de forma ela
/// passa vazia, como no iPhone.
pub fn settled(c: &Content) -> bool {
    (WIDTH.get() - target(c)).abs() < 2.0
}

/// Fase das ondas (avança a cada quadro com mídia tocando).
pub fn phase() -> u32 {
    PHASE.get()
}

/// Volume mudou (pelas teclas, pela roda na barra ou por outro app).
pub fn volume_changed(level: f32, muted: bool) {
    VOLUME.set(Some((Instant::now(), level, muted)));
}

/// Um quadro: anda a largura e as ondas. Devolve o próximo intervalo do timer em ms, ou
/// `None` se não há mais o que animar (pílula parada e nada tocando).
pub fn step() -> Option<u32> {
    let c = content();
    let (cur, goal) = (WIDTH.get(), target(&c));
    let moving = (cur - goal).abs() >= 0.5;
    WIDTH.set(if moving { cur + (goal - cur) * EASE } else { goal });
    let playing = matches!(c, Content::Media { playing: true, .. });
    if playing {
        PHASE.set(PHASE.get().wrapping_add(1));
    }
    let volume_left = matches!(c, Content::Volume { .. });
    match () {
        _ if moving => Some(16),
        // O volume ainda na tela: o próximo quadro vê o fim dele e encolhe a pílula.
        _ if volume_left => Some(100),
        _ if playing => Some(110),
        _ => None,
    }
}

/// Alturas (0..1) das 4 ondas no quadro `phase`: senos defasados, parecido com um equalizador.
pub fn bars(phase: u32, playing: bool) -> [f32; 4] {
    if !playing {
        return [0.25; 4];
    }
    let t = phase as f32 * 0.55;
    [0.0f32, 1.7, 3.1, 4.6].map(|o| 0.35 + 0.65 * (0.5 + 0.5 * (t + o).sin()) * (0.6 + 0.4 * (t * 0.37 + o).cos().abs()))
}

/// Notificações mostradas no painel; as outras viram um "+N".
const SHOWN: usize = 6;
const CLEAR: u32 = 4;
/// Ids das notificações: abrir é `OPEN + i`, apagar é `CLOSE + i` (i = posição na lista).
const OPEN: u32 = 100;
const CLOSE: u32 = 200;

/// Painel do clique: a mídia tocando (capa, título e botões) e, embaixo, as notificações da
/// central, como na Central de Notificações do macOS. Clicar numa abre o app; o "x" apaga.
#[derive(Default)]
pub struct IslandPanel {
    /// As notificações na ordem em que foram mostradas (para achar a do clique).
    shown: Vec<crate::notify::Notice>,
}

impl PanelContent for IslandPanel {
    fn width(&self) -> f32 {
        340.0
    }

    fn centered(&self) -> bool {
        true
    }

    fn liquid(&self) -> bool {
        true
    }

    fn build(&mut self) -> Vec<Widget> {
        let mut out = Vec::new();
        if let Some(m) = media::current() {
            let cover = m
                .cover
                .and_then(|px| tiny_skia::Pixmap::from_vec(px, tiny_skia::IntSize::from_wh(media::COVER, media::COVER)?));
            let play = if m.playing { 0xE769 } else { 0xE768 };
            out.push(Widget::Cards(vec![Card::Media {
                cover,
                title: m.title,
                artist: m.artist,
                buttons: [(0xE892, PREV), (play, PLAY), (0xE893, NEXT)],
            }]));
        }
        let all = crate::notify::all();
        let en = crate::i18n::is_english();
        if all.is_empty() {
            if out.is_empty() {
                out.push(Widget::Title(if en { "Nothing new" } else { "Nada de novo" }.into()));
            }
            out.push(Widget::Label(if en { "No notifications" } else { "Sem notificações" }.into()));
        } else {
            out.push(Widget::Heading {
                text: if en { "Notifications" } else { "Notificações" }.into(),
                buttons: vec![(0xE74D, CLEAR)],
            });
            let icon = |n: &crate::notify::Notice| {
                let size = tiny_skia::IntSize::from_wh(crate::notify::ICON, crate::notify::ICON)?;
                tiny_skia::Pixmap::from_vec(n.icon.as_ref()?.to_vec(), size)
            };
            for (i, n) in all.iter().take(SHOWN).enumerate() {
                out.push(Widget::Notice {
                    open: OPEN + i as u32,
                    close: CLOSE + i as u32,
                    icon: icon(n),
                    app: n.app.clone(),
                    time: crate::notify::when(n.time),
                    title: n.headline().to_string(),
                    body: n.body.clone(),
                });
            }
            if all.len() > SHOWN {
                let more = all.len() - SHOWN;
                out.push(Widget::Label(if en { format!("+{more} more") } else { format!("+{more} na central") }));
            }
        }
        self.shown = all.into_iter().take(SHOWN).collect();
        out
    }

    fn event(&mut self, ev: Event) -> bool {
        let action = match ev {
            Event::Click(PREV) => Action::Previous,
            Event::Click(PLAY) => Action::PlayPause,
            Event::Click(NEXT) => Action::Next,
            Event::Click(CLEAR) => {
                crate::notify::remove(None);
                return true;
            }
            Event::Click(id) if (CLOSE..CLOSE + SHOWN as u32).contains(&id) => {
                if let Some(n) = self.shown.get((id - CLOSE) as usize) {
                    crate::notify::remove(Some(n.id));
                }
                return true;
            }
            // Como no macOS: abre o app e a notificação sai da central.
            Event::Click(id) if (OPEN..OPEN + SHOWN as u32).contains(&id) => {
                if let Some(n) = self.shown.get((id - OPEN) as usize) {
                    crate::notify::open(n);
                    crate::notify::remove(Some(n.id));
                }
                return true;
            }
            _ => return false,
        };
        media::refresh(Some(action));
        false
    }

    fn notify(&mut self, msg: u32, _wparam: usize) -> bool {
        msg == crate::control::WM_UPDATE || msg == crate::notify::WM_NOTICE
    }
}