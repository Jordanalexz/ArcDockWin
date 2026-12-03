//! Recusa de carga no `DLL_PROCESS_ATTACH`: jogos, lançadores, anti-cheat e Chromium.
//!
//! O dock já filtra antes de injetar (inclusive os arquivos ao lado do .exe); aqui vai a
//! segunda camada, que só olha o que está na memória (caminho do .exe e módulos já
//! carregados): no `DllMain` nada de disco.

use crate::ffi::GetModuleHandleW;
use crate::lower;

/// Pastas de lojas de jogos e anti-cheat no caminho do .exe.
const GAME_DIRS: &[&str] = &[
    "\\steamapps\\",
    "\\riot games\\",
    "\\epic games\\",
    "\\ea games\\",
    "\\electronic arts\\",
    "\\battle.net\\",
    "\\blizzard",
    "\\ubisoft",
    "\\gog galaxy\\",
    "\\xboxgames\\",
    "\\rockstar games\\",
    "easyanticheat",
    "battleye",
];

/// O OBS pode vir pela Steam e é um programa comum.
const ALLOWED_EXES: &[&str] = &["obs64.exe", "obs32.exe"];

/// Módulos de jogo/anti-cheat/overlay e de Chromium (fora desta versão).
const MODULES: &[&str] = &[
    "gameoverlayrenderer64.dll",
    "gameoverlayrenderer.dll",
    "unityplayer.dll",
    "eossdk-win64-shipping.dll",
    "eossdk-win32-shipping.dll",
    "beclient_x64.dll",
    "beclient.dll",
    "easyanticheat_x64.dll",
    "easyanticheat_x86.dll",
    "easyanticheat.dll",
    "xinput1_3.dll",
    "galaxy64.dll",
    "galaxy.dll",
    "discord_game_sdk.dll",
    "chrome.dll",
    "msedge.dll",
    "libcef.dll",
    "opera_browser.dll",
    "vivaldi.dll",
];

/// `exe`: caminho completo do .exe do processo.
pub fn refuse(exe: &[u16]) -> bool {
    let base = exe.iter().rposition(|&c| c == b'\\' as u16).map_or(0, |i| i + 1);
    let name = exe.get(base..).unwrap_or(&[]);
    let allowed = ALLOWED_EXES.iter().any(|a| eq_ascii(name, a));
    if !allowed && GAME_DIRS.iter().any(|d| contains_ascii(exe, d)) {
        return true;
    }
    MODULES.iter().any(|m| loaded(m))
}

fn loaded(name: &str) -> bool {
    let mut buf = [0u16; 64];
    for (d, b) in buf.iter_mut().zip(name.bytes()).take(63) {
        *d = b as u16;
    }
    unsafe { !GetModuleHandleW(buf.as_ptr()).is_null() }
}

fn eq_ascii(a: &[u16], b: &str) -> bool {
    a.len() == b.len() && a.iter().zip(b.bytes()).all(|(&x, y)| lower(x) == y as u16)
}

/// `needle` em minúsculas.
fn contains_ascii(hay: &[u16], needle: &str) -> bool {
    let n = needle.len();
    n <= hay.len() && hay.windows(n).any(|w| eq_ascii(w, needle))
}
