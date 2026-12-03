//! Quem recebe a DLL (§2.1 e §2.2 da especificação): filtro por processo e por janela,
//! feito no dock antes de injetar. A exclusão é agressiva de propósito: um programa a menos
//! com a barra é melhor que um programa quebrado ou um anti-cheat irritado.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation, TokenIsAppContainer};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, IsWow64Process, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, WS_BORDER, WS_CAPTION, WS_DLGFRAME, WS_THICKFRAME};
use windows::core::{BOOL, PWSTR};

use crate::i18n::tr;

/// Partes do Windows, lançadores/lojas/anti-cheat, programas que quebraram com a DLL e os
/// do próprio ArcDockWin. Nomes em minúsculas.
const BLOCKED_EXES: &[&str] = &[
    // Windows
    "explorer.exe",
    "dwm.exe",
    "applicationframehost.exe",
    "textinputhost.exe",
    "lockapp.exe",
    "shellexperiencehost.exe",
    "systemsettings.exe",
    "taskmgr.exe",
    "searchhost.exe",
    "searchapp.exe",
    "startmenuexperiencehost.exe",
    "snippingtool.exe",
    "screenclippinghost.exe",
    "conhost.exe",
    "openconsole.exe",
    "windowsterminal.exe",
    "credentialuibroker.exe",
    "consent.exe",
    "logonui.exe",
    "sihost.exe",
    "ctfmon.exe",
    "widgets.exe",
    // Lançadores, lojas e anti-cheat
    "steam.exe",
    "steamwebhelper.exe",
    "gameoverlayui.exe",
    "gameoverlayui64.exe",
    "battle.net.exe",
    "battle.net launcher.exe",
    "agent.exe",
    "eadesktop.exe",
    "ealauncher.exe",
    "eabackgroundservice.exe",
    "origin.exe",
    "originwebhelperservice.exe",
    "epicgameslauncher.exe",
    "epicwebhelper.exe",
    "riotclientservices.exe",
    "riotclientux.exe",
    "riotclientuxrender.exe",
    "leagueclient.exe",
    "leagueclientux.exe",
    "leagueclientuxrender.exe",
    "valorant.exe",
    "valorant-win64-shipping.exe",
    "vgtray.exe",
    "vgc.exe",
    "faceit.exe",
    "faceitclient.exe",
    "faceitservice.exe",
    "easyanticheat.exe",
    "easyanticheat_eos.exe",
    "beservice.exe",
    "beservice_x64.exe",
    "upc.exe",
    "ubisoftconnect.exe",
    "uplaywebcore.exe",
    "ubisoftgamelauncher.exe",
    "galaxyclient.exe",
    "galaxyclient helper.exe",
    "xboxapp.exe",
    "xboxpcapp.exe",
    "gamingservices.exe",
    "gamebar.exe",
    "gamebarftserver.exe",
    "robloxplayerbeta.exe",
    "robloxstudiobeta.exe",
    "minecraftlauncher.exe",
    "minecraft.exe",
    "javaw.exe",
    "rockstarservice.exe",
    "socialclubhelper.exe",
    "launcher.exe",
    "playgtav.exe",
    "overwolf.exe",
    "overwolfbrowser.exe",
    "medal.exe",
    "medalencoder.exe",
    // Quebraram com a DLL
    "adobe premiere pro.exe",
    "vlc.exe",
    "geforcenow.exe",
    "peazip.exe",
    "sldworks.exe",
    "outlook.exe",
    // ArcDockWin
    "arcdockwin.exe",
];

/// Pastas de lojas de jogos e anti-cheat (o OBS pode vir pela Steam e passa).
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
const GAME_DIR_EXCEPTIONS: &[&str] = &["obs64.exe", "obs32.exe"];

/// "Marcas de jogo": arquivos de motor, loja ou anti-cheat ao lado do .exe.
const GAME_MARKS: &[&str] = &[
    "steam_api64.dll",
    "steam_api.dll",
    "unityplayer.dll",
    "gameassembly.dll",
    "eossdk-win64-shipping.dll",
    "eossdk-win32-shipping.dll",
    "galaxy64.dll",
    "galaxy.dll",
    "discord_game_sdk.dll",
    "beclient_x64.dll",
    "beclient.dll",
    "easyanticheat",
    "battleye",
];

/// Chromium/Electron (fora desta versão): navegadores pelo nome ou 2+ destes ao lado do .exe.
const BROWSERS: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "msedgewebview2.exe",
    "brave.exe",
    "vivaldi.exe",
    "opera.exe",
    "opera_gx.exe",
    "chromium.exe",
    "thorium.exe",
    "arc.exe",
    "yandex.exe",
    "browser.exe",
];
const CHROMIUM_FILES: &[&str] =
    &["resources.pak", "chrome_100_percent.pak", "icudtl.dat", "v8_context_snapshot.bin", "snapshot_blob.bin"];

/// Classes de janela de motores de jogo: o processo inteiro passa a ser recusado.
pub const ENGINE_CLASSES: &[&str] = &[
    "UnrealWindow",
    "UnityWndClass",
    "SDL_app",
    "GLFW30",
    "Valve001",
    "CryENGINE",
    "RiotWindowClass",
    "LWJGL",
    "SFML_Window",
    "OgreD3D11Wnd",
    "TankWindowClass",
    "Godot_Engine",
    "GodotWindow",
    "raylib",
    "GameMaker",
    "YYGameMakerYY",
    "OsuWindow",
    "Respawn001",
    "Tarkov",
];

/// Processo: hora de criação (identifica junto com o PID), se pode e se é de 32 bits.
pub struct ProcInfo {
    pub created: u64,
    pub allowed: bool,
    pub wow64: bool,
}

pub struct Filter {
    self_elevated: bool,
    /// `mac_buttons_only`: se não estiver vazia, só esses .exe.
    only: Vec<String>,
    user: Vec<String>,
    user_stamp: Option<SystemTime>,
    user_checked: Instant,
}

pub fn file_time(t: FILETIME) -> u64 {
    ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64
}

/// Lista do usuário: `%APPDATA%\ArcDockWin\macbuttons-excluidos.txt`.
pub fn user_list_path() -> PathBuf {
    crate::apps::config_path().with_file_name("macbuttons-excluidos.txt")
}

/// Um nome de .exe (com ou sem ".exe") ou trecho de caminho (com `\`), em minúsculas.
fn matches(entry: &str, name: &str, path: &str) -> bool {
    if entry.contains('\\') {
        return path.contains(entry);
    }
    name == entry || name.strip_suffix(".exe") == Some(entry)
}

fn read_list(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_lowercase())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect()
}

fn create_user_list(path: &Path) {
    if path.exists() {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let text = [
        tr("# Programas que não recebem os botões estilo Mac do ArcDockWin."),
        tr("# Um por linha: o nome do .exe (ex.: notepad.exe) ou um trecho do caminho (ex.: \\jogos\\)."),
        tr("# Linhas começando com # são ignoradas. Vale para programas abertos depois de salvar."),
        String::new(),
    ]
    .join("\r\n");
    let _ = std::fs::write(path, text);
}

impl Filter {
    pub fn new() -> Filter {
        let path = user_list_path();
        create_user_list(&path);
        let only = crate::config::mac_buttons_only();
        Filter {
            self_elevated: unsafe { elevated(GetCurrentProcess()) }.unwrap_or(false),
            only,
            user: read_list(&path),
            user_stamp: std::fs::metadata(&path).and_then(|m| m.modified()).ok(),
            user_checked: Instant::now(),
        }
    }

    /// Relê a lista do usuário se o arquivo mudou (confere no máximo a cada 5 s).
    fn refresh_user_list(&mut self) {
        if self.user_checked.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.user_checked = Instant::now();
        let path = user_list_path();
        let stamp = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if stamp != self.user_stamp {
            self.user_stamp = stamp;
            self.user = read_list(&path);
        }
    }

    /// `None`: nem deu para abrir o processo (protegido ou elevado): recusado sem cache.
    pub fn process(&mut self, pid: u32, known: impl Fn(u64) -> Option<bool>) -> Option<ProcInfo> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let info = self.inspect(h, known);
            let _ = CloseHandle(h);
            info
        }
    }

    unsafe fn inspect(&mut self, h: HANDLE, known: impl Fn(u64) -> Option<bool>) -> Option<ProcInfo> {
        unsafe {
            let (mut c, mut e, mut k, mut u) = Default::default();
            GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).ok()?;
            let created = file_time(c);
            let mut wow = BOOL(0);
            let wow64 = IsWow64Process(h, &mut wow).is_ok() && wow.as_bool();
            if let Some(allowed) = known(created) {
                return Some(ProcInfo { created, allowed, wow64 });
            }
            self.refresh_user_list();
            Some(ProcInfo { created, allowed: self.allowed(h), wow64 })
        }
    }

    unsafe fn allowed(&self, h: HANDLE) -> bool {
        unsafe {
            // Token: contêiner (UWP) não carrega a DLL; elevado só se o dock também for (UIPI).
            // Sem acesso ao token também conta como elevado.
            let mut token = HANDLE::default();
            if OpenProcessToken(h, TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut container = 0u32;
            let mut len = 0u32;
            let is_container = GetTokenInformation(token, TokenIsAppContainer, Some((&mut container as *mut u32).cast()), 4, &mut len).is_ok()
                && container != 0;
            let is_elevated = elevated_token(token);
            let _ = CloseHandle(token);
            if is_container || (is_elevated.unwrap_or(true) && !self.self_elevated) {
                return false;
            }
            let Some(path) = image_path(h) else { return false };
            self.path_allowed(&path)
        }
    }

    fn path_allowed(&self, path: &str) -> bool {
        let path = path.to_lowercase();
        let name = path.rsplit('\\').next().unwrap_or(&path).to_string();
        if !self.only.is_empty() && !self.only.iter().any(|e| matches(e, &name, &path)) {
            return false;
        }
        if path.contains("\\windowsapps\\") && (path.contains("microsoft.gaming") || path.contains("xbox")) {
            return false;
        }
        if BLOCKED_EXES.contains(&name.as_str()) || BROWSERS.contains(&name.as_str()) {
            return false;
        }
        if !GAME_DIR_EXCEPTIONS.contains(&name.as_str()) && GAME_DIRS.iter().any(|d| path.contains(d)) {
            return false;
        }
        if self.user.iter().any(|e| matches(e, &name, &path)) {
            return false;
        }
        let Some(dir) = Path::new(&path).parent() else { return false };
        if GAME_MARKS.iter().any(|f| dir.join(f).exists()) {
            return false;
        }
        CHROMIUM_FILES.iter().filter(|f| dir.join(f).exists()).count() < 2
    }
}

unsafe fn image_path(h: HANDLE) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut n = buf.len() as u32;
    unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).ok()? };
    Some(String::from_utf16_lossy(&buf[..n as usize]))
}

unsafe fn elevated_token(token: HANDLE) -> Option<bool> {
    let mut e = TOKEN_ELEVATION::default();
    let mut len = 0u32;
    unsafe {
        GetTokenInformation(token, TokenElevation, Some((&mut e as *mut TOKEN_ELEVATION).cast()), size_of::<TOKEN_ELEVATION>() as u32, &mut len)
            .ok()?;
    }
    Some(e.TokenIsElevated != 0)
}

unsafe fn elevated(process: HANDLE) -> Option<bool> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token).ok()?;
        let r = elevated_token(token);
        let _ = CloseHandle(token);
        r
    }
}

/// Janela sem barra e sem borda cobrindo o monitor inteiro: jogo em "tela cheia sem borda".
pub unsafe fn borderless_fullscreen(hwnd: HWND, style: u32) -> bool {
    if style & (WS_CAPTION.0 | WS_THICKFRAME.0 | WS_BORDER.0 | WS_DLGFRAME.0) != 0 {
        return false;
    }
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return false;
        }
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter() -> Filter {
        Filter { self_elevated: false, only: vec![], user: vec!["\\jogos\\".into(), "foo".into()], user_stamp: None, user_checked: Instant::now() }
    }

    #[test]
    fn listas() {
        let f = filter();
        assert!(!f.path_allowed("C:\\Windows\\explorer.exe"));
        assert!(!f.path_allowed("D:\\SteamLibrary\\steamapps\\common\\X\\x.exe"));
        assert!(!f.path_allowed("C:\\Jogos\\a.exe"));
        assert!(!f.path_allowed("C:\\Apps\\FOO.exe"));
        assert!(f.path_allowed("C:\\Windows\\System32\\notepad.exe"));
        let only = Filter { only: vec!["notepad.exe".into()], ..filter() };
        assert!(only.path_allowed("C:\\Windows\\System32\\notepad.exe"));
        assert!(!only.path_allowed("C:\\Windows\\System32\\mspaint.exe"));
    }
}
