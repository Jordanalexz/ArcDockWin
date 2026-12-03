//! Lado da tela onde o dock fica: embaixo, à esquerda ou à direita.
//!
//! O dock é calculado e desenhado sempre "deitado", ao longo da borda (coordenadas lógicas:
//! `u` ao longo do dock, `v` da parte de dentro até a borda da tela). Nas laterais, os pixels
//! são girados na hora de ir para a janela (main.rs) e os ícones já saem do desenho virados
//! ao contrário, para ficarem em pé (render.rs). Os balões, prévias, menus e a pilha de
//! Downloads abrem ao lado do ícone, do lado de dentro.

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    TPM_BOTTOMALIGN, TPM_CENTERALIGN, TPM_LEFTALIGN, TPM_RIGHTALIGN, TPM_VCENTERALIGN, TRACK_POPUP_MENU_FLAGS,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Side {
    #[default]
    Bottom,
    Left,
    Right,
}

impl Side {
    pub const ALL: [Side; 3] = [Side::Bottom, Side::Left, Side::Right];

    /// O lado escolhido nas Configurações.
    pub fn current() -> Side {
        match crate::config::dock_side().as_str() {
            "left" => Side::Left,
            "right" => Side::Right,
            _ => Side::Bottom,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Side::Bottom => "bottom",
            Side::Left => "left",
            Side::Right => "right",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Side::Bottom => "Embaixo",
            Side::Left => "À esquerda",
            Side::Right => "À direita",
        }
    }

    /// Nas laterais (dock em pé).
    pub fn vertical(self) -> bool {
        self != Side::Bottom
    }

    /// Ponto lógico (`u` ao longo, `v` para a borda) na janela do dock de espessura `thick`.
    pub fn to_window(self, u: f32, v: f32, thick: f32) -> (f32, f32) {
        match self {
            Side::Bottom => (u, v),
            Side::Left => (thick - v, u),
            Side::Right => (v, u),
        }
    }

    /// O contrário de `to_window`.
    pub fn to_logical(self, x: f32, y: f32, thick: f32) -> (f32, f32) {
        match self {
            Side::Bottom => (x, y),
            Side::Left => (y, thick - x),
            Side::Right => (y, x),
        }
    }

    /// Para onde o dock anda ao esconder (sinal em x e y por unidade de `v`).
    pub fn outward(self) -> (i32, i32) {
        match self {
            Side::Bottom => (0, 1),
            Side::Left => (-1, 0),
            Side::Right => (1, 0),
        }
    }

    /// Posição de um balão de `w`×`h` ao lado do ícone: `anchor` é o ponto do lado de dentro do
    /// ícone (acima dele, com o dock embaixo), `gap` o espaço até ele. Fica dentro de `area`,
    /// a `edge` da beirada.
    pub fn popup(self, anchor: POINT, w: i32, h: i32, gap: i32, area: RECT, edge: i32) -> POINT {
        let fit = |v: i32, lo: i32, hi: i32| v.min(hi).max(lo);
        match self {
            Side::Bottom => POINT {
                x: fit(anchor.x - w / 2, area.left + edge, area.right - w - edge),
                y: (anchor.y - gap - h).max(area.top + edge),
            },
            Side::Left => POINT {
                x: (anchor.x + gap).min(area.right - w - edge),
                y: fit(anchor.y - h / 2, area.top + edge, area.bottom - h - edge),
            },
            Side::Right => POINT {
                x: (anchor.x - gap - w).max(area.left + edge),
                y: fit(anchor.y - h / 2, area.top + edge, area.bottom - h - edge),
            },
        }
    }

    /// Alinhamento do `TrackPopupMenu` ancorado num ícone do dock.
    pub fn menu_flags(self) -> TRACK_POPUP_MENU_FLAGS {
        match self {
            Side::Bottom => TPM_BOTTOMALIGN | TPM_CENTERALIGN,
            Side::Left => TPM_LEFTALIGN | TPM_VCENTERALIGN,
            Side::Right => TPM_RIGHTALIGN | TPM_VCENTERALIGN,
        }
    }
}
