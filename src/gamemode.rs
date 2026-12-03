//! Modo jogo: com um jogo em primeiro plano, o ArcDockWin sai do caminho.
//!
//! - Pausa o plano de fundo animado em todos os monitores (o do jogo já pausava; os outros
//!   continuavam a 30 quadros por segundo, disputando a placa de vídeo).
//! - Solta o gancho global de mouse e teclado da animação de minimizar: cada movimento do
//!   mouse do jogo (até 1000 por segundo) passaria pela nossa thread.
//! - Baixa a prioridade do processo e pede ao Windows o modo econômico (EcoQoS).
//!
//! Como reconhece um jogo (na ordem; o primeiro que decidir vale):
//! 1. Janelas do próprio ArcDockWin e a área de trabalho nunca são jogo.
//! 2. Programas que não são jogo, mesmo em tela cheia: navegadores, players de vídeo,
//!    apresentações, gravação de tela e os launchers (Steam, Epic, Riot Client...), que ficam
//!    na frente entre uma partida e outra.
//! 3. A lista do usuário, `%APPDATA%\ArcDockWin\games.txt` (um .exe ou trecho de caminho por linha).
//! 4. Janela de motor de jogo (Unreal, Unity, SDL, GLFW).
//! 5. Instalado numa pasta de jogos de loja (`steamapps\common`, `Epic Games`, `XboxGames`...).
//! 6. O Windows diz que há um app Direct3D em tela cheia e a janela cobre o monitor.
//!
//! Para sair, o jogo precisa ficar fora da frente em duas conferências seguidas (~4 s): trocar
//! de janela rapidinho (Alt+Tab para o chat) não liga e desliga tudo à toa.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, HWND, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetCurrentProcessId, NORMAL_PRIORITY_CLASS, OpenProcess,
    PROCESS_NAME_WIN32, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, ProcessPowerThrottling,
    QueryFullProcessImageNameW, SetPriorityClass, SetProcessInformation,
};
use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
};
use windows::core::PWSTR;

/// Intervalo entre conferências (além das trocas de janela, que conferem na hora).
const CHECK: Duration = Duration::from_secs(2);
/// Conferências seguidas sem o jogo na frente para sair do modo.
const LEAVE_AFTER: u32 = 2;

/// Programas que nunca são jogo (nome do .exe, minúsculo).
const NOT_GAMES: &[&str] = &[
    // Navegadores e players: tela cheia de vídeo não é jogo.
    "chrome.exe", "msedge.exe", "firefox.exe", "brave.exe", "opera.exe", "opera_gx.exe", "vivaldi.exe",
    "vlc.exe", "mpc-hc64.exe", "mpc-be64.exe", "mpv.exe", "potplayermini64.exe", "wmplayer.exe",
    "microsoft.media.player.exe", "powerpnt.exe", "obs64.exe", "obs32.exe",
    // Windows.
    "explorer.exe", "applicationframehost.exe", "searchhost.exe", "startmenuexperiencehost.exe",
    "shellexperiencehost.exe", "textinputhost.exe", "lockapp.exe",
    // Launchers: ficam na frente entre as partidas.
    "steam.exe", "steamwebhelper.exe", "epicgameslauncher.exe", "riotclientservices.exe", "riotclientux.exe",
    "eadesktop.exe", "ealauncher.exe", "origin.exe", "upc.exe", "ubisoftconnect.exe", "battle.net.exe",
    "galaxyclient.exe", "rockstarlauncher.exe", "playnite.desktopapp.exe", "playnite.fullscreenapp.exe",
    "hoyoplay.exe", "xboxpcapp.exe", "gamebar.exe",
    // Mora em steamapps\common, mas é plano de fundo.
    "wallpaper32.exe", "wallpaper64.exe", "webwallpaper32.exe",
];

/// Classes de janela criadas pelos motores de jogo.
const ENGINE_CLASSES: &[&str] = &["UnrealWindow", "UnityWndClass", "SDL_app", "GLFW30", "CryENGINE", "LaunchUnrealUWindowsClient"];

/// Pastas onde as lojas instalam os jogos (trecho do caminho, minúsculo).
const GAME_DIRS: &[&str] = &[
    r"\steamapps\common\",
    r"\epic games\",
    r"\xboxgames\",
    r"\gog galaxy\games\",
    r"\ea games\",
    r"\ubisoft game launcher\games\",
    r"\riot games\",
    r"\battle.net\games\",
];

static ACTIVE: AtomicBool = AtomicBool::new(false);
static PING: OnceLock<Sender<()>> = OnceLock::new();

/// Um jogo está na frente (o modo jogo está ligado agora)?
pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// Começa a observar (no início do app). Com a opção desligada, a thread só espera.
pub fn start() {
    PING.get_or_init(|| {
        let (tx, rx) = channel::<()>();
        std::thread::spawn(move || {
            let mut away = 0u32;
            loop {
                match rx.recv_timeout(CHECK) {
                    Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                let game = crate::config::game_mode() && unsafe { foreground_is_game() };
                if game {
                    away = 0;
                    if !ACTIVE.load(Ordering::Acquire) {
                        set_active(true);
                    }
                } else if ACTIVE.load(Ordering::Acquire) {
                    away += 1;
                    // Opção desligada agora: sai na hora.
                    if away >= LEAVE_AFTER || !crate::config::game_mode() {
                        away = 0;
                        set_active(false);
                    }
                }
            }
        });
        tx
    });
}

/// A janela em primeiro plano mudou: confere já, sem esperar o próximo intervalo.
pub fn foreground_changed() {
    if let Some(tx) = PING.get() {
        let _ = tx.send(());
    }
}

/// A opção mudou nas Configurações.
pub fn config_changed() {
    foreground_changed();
}

fn set_active(on: bool) {
    ACTIVE.store(on, Ordering::Release);
    crate::log::line(if on { "modo jogo: ligado" } else { "modo jogo: desligado" });
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), if on { BELOW_NORMAL_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS });
        // EcoQoS: o Windows roda as threads do ArcDockWin nos núcleos econômicos e em
        // frequência menor. Ao sair, devolve a decisão ao Windows (sem máscara).
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: if on { PROCESS_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
            StateMask: if on { PROCESS_POWER_THROTTLING_EXECUTION_SPEED } else { 0 },
        };
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const _,
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
    // O gancho de mouse/teclado da animação de minimizar sai (ou volta, se a opção estiver ligada).
    crate::minimize::config_changed();
    // O mesmo para o gancho do clique no papel de parede.
    crate::deskclick::config_changed();
}

/// A janela em primeiro plano é de um jogo?
unsafe fn foreground_is_game() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }
        let root = GetAncestor(fg, GA_ROOT);
        let mut pid = 0;
        GetWindowThreadProcessId(root, Some(&mut pid));
        if pid == 0 || pid == GetCurrentProcessId() {
            return false;
        }
        let class = class_name(root);
        if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd") {
            return false;
        }
        let path = process_path(pid).to_lowercase();
        let exe = path.rsplit('\\').next().unwrap_or_default();
        if NOT_GAMES.contains(&exe) {
            return false;
        }
        if user_games().iter().any(|g| if g.contains('\\') { path.contains(g.as_str()) } else { exe == g }) {
            return true;
        }
        if ENGINE_CLASSES.contains(&class.as_str()) {
            return true;
        }
        if GAME_DIRS.iter().any(|d| path.contains(d)) {
            return true;
        }
        SHQueryUserNotificationState().is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN) && covers_monitor(root)
    }
}

/// Lista do usuário: `%APPDATA%\ArcDockWin\games.txt`, um nome de .exe (`jogo.exe`) ou trecho
/// de caminho (`D:\Jogos\`) por linha; `#` começa um comentário.
fn user_games() -> Vec<String> {
    let path = crate::apps::config_path().with_file_name("games.txt");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| l.split('#').next().unwrap_or_default().trim().to_lowercase())
        .filter(|l| !l.is_empty())
        .collect()
}

unsafe fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n])
}

/// Só o caminho do .exe (sem ler nada de dentro do processo: anti-cheat não gosta).
fn process_path(pid: u32) -> String {
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(handle);
        if ok { String::from_utf16_lossy(&buf[..len as usize]) } else { String::new() }
    }
}

/// A janela ocupa o monitor inteiro (tela cheia de verdade ou janela sem borda).
unsafe fn covers_monitor(hwnd: HWND) -> bool {
    unsafe {
        let mut r = RECT::default();
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetWindowRect(hwnd, &mut r).is_err()
            || !GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool()
        {
            return false;
        }
        let m = mi.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}
