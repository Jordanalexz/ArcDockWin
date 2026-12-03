//! Balões do Teams na Dynamic Island. O Teams novo não usa a central do Windows: desenha os
//! próprios balões numa janela `TeamsWebView` (ferramenta, sempre no topo) que ele cria uma vez e
//! reaproveita, mostrando e escondendo a cada notificação. Aqui o dock percebe quando essa janela
//! aparece (aviso `EVENT_OBJECT_SHOW`), tira o balão da tela, lê o texto pela acessibilidade
//! (UI Automation) e entrega a notificação à island por [`crate::notify::add`].
//!
//! Chamadas e reuniões (balões com Aceitar, Recusar, Ingressar...) voltam ao lugar: o balão do
//! Teams é o jeito de atendê-las. O Teams devolve o balão ao canto várias vezes enquanto anima a
//! entrada; um segundo aviso (`EVENT_OBJECT_LOCATIONCHANGE`, só do processo do Teams) o tira de
//! novo na hora. Enquanto o balão está "na tela" para o Teams, uma thread o acompanha e relê o
//! texto: só um texto diferente vira outra notificação.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, HWINEVENTHOOK, IUIAutomation, IUIAutomationInvokePattern, SetWinEventHook,
    TreeScope_Descendants, UIA_ButtonControlTypeId, UIA_GroupControlTypeId, UIA_InvokePatternId,
    UIA_TextControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, GWL_EXSTYLE, GetClassNameW, GetWindowLongW,
    GetWindowRect, GetWindowThreadProcessId, IsWindow, IsWindowVisible, OBJID_WINDOW,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
    WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_EX_TOOLWINDOW,
};

/// Id do Teams novo (pacote da Store), para o ícone e para abri-lo.
pub const AUMID: &str = "MSTeams_8wekyb3d8bbwe!MSTeams";
/// Para onde o balão vai enquanto o Teams acha que ele está na tela.
const AWAY: i32 = -32000;
/// De quanto em quanto tempo a thread confere o balão enquanto ele está visível.
const TICK: Duration = Duration::from_millis(150);
/// Releitura do texto (o Teams troca a mensagem sem esconder a janela).
const REREAD: u32 = 4;

/// Balões sendo acompanhados agora (uma thread por janela).
static WATCHING: Mutex<Option<HashSet<isize>>> = Mutex::new(None);
/// Último lugar do balão na tela, para devolver uma chamada que chegou com ele ainda fora.
static HOME: Mutex<Option<RECT>> = Mutex::new(None);
/// Balões de chamada: ficam na tela, o aviso de movimento não os tira.
static CALLS: Mutex<Option<HashSet<isize>>> = Mutex::new(None);
/// Processos do Teams com o aviso de movimento ligado (o Teams reiniciado ganha outro).
static MOVE_HOOKS: Mutex<Option<HashSet<u32>>> = Mutex::new(None);
/// O Teams mexeu no balão: a thread relê o texto (pode ser outra mensagem).
static MOVED: AtomicBool = AtomicBool::new(false);

/// Liga o aviso de janelas que aparecem. Tem de rodar numa thread com fila de mensagens (a
/// topbar principal); chamar de novo não faz nada.
pub fn watch() {
    static ON: std::sync::Once = std::sync::Once::new();
    ON.call_once(|| unsafe {
        let hook = SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_SHOW,
            None,
            Some(on_show),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        if hook.is_invalid() {
            crate::log::line("teams: não deu para acompanhar os balões");
        }
    });
}

/// Abre a conversa da notificação: clica no balão, se ele ainda existir para o Teams; senão,
/// só traz o Teams para a frente.
pub fn open(balloon: isize) {
    std::thread::spawn(move || unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let hwnd = HWND(balloon as _);
        let clicked = IsWindow(Some(hwnd)).as_bool()
            && IsWindowVisible(hwnd).as_bool()
            && click(hwnd).is_ok();
        if !clicked {
            let target = windows::core::HSTRING::from(format!("shell:AppsFolder\\{AUMID}"));
            windows::Win32::UI::Shell::ShellExecuteW(
                None,
                windows::core::w!("open"),
                windows::core::w!("explorer.exe"),
                &target,
                None,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
            );
        }
        if init {
            CoUninitialize();
        }
    });
}

unsafe extern "system" fn on_show(
    _: HWINEVENTHOOK,
    _: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _: u32,
    _: u32,
) {
    if id_object != OBJID_WINDOW.0 || id_child != 0 || !unsafe { is_balloon(hwnd) } {
        return;
    }
    // Sai da tela já, antes de ler: ler leva alguns décimos e o balão piscaria.
    unsafe { away(hwnd) };
    unsafe { hook_moves(hwnd) };
    let key = hwnd.0 as isize;
    if let Ok(mut w) = WATCHING.lock()
        && !w.get_or_insert_with(HashSet::new).insert(key)
    {
        return;
    }
    std::thread::spawn(move || {
        follow(key);
        if let Ok(mut w) = WATCHING.lock()
            && let Some(w) = w.as_mut()
        {
            w.remove(&key);
        }
    });
}

/// Liga o aviso de movimento para o processo dono do balão (uma vez por processo). Roda na
/// thread da topbar, como o aviso de "apareceu".
unsafe fn hook_moves(hwnd: HWND) {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return;
    }
    let Ok(mut hooks) = MOVE_HOOKS.lock() else {
        return;
    };
    if !hooks.get_or_insert_with(HashSet::new).insert(pid) {
        return;
    }
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_LOCATIONCHANGE,
            None,
            Some(on_move),
            pid,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        crate::log::line("teams: sem o aviso de movimento do balão");
    }
}

unsafe extern "system" fn on_move(
    _: HWINEVENTHOOK,
    _: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _: u32,
    _: u32,
) {
    if id_object != OBJID_WINDOW.0
        || id_child != 0
        || !unsafe { IsWindowVisible(hwnd).as_bool() && is_balloon(hwnd) }
    {
        return;
    }
    if !on_screen(&unsafe { rect(hwnd) }) || is_call(hwnd.0 as isize) {
        return;
    }
    unsafe { away(hwnd) };
    MOVED.store(true, Ordering::Release);
}

fn is_call(key: isize) -> bool {
    CALLS
        .lock()
        .ok()
        .and_then(|c| c.as_ref().map(|c| c.contains(&key)))
        .unwrap_or(false)
}

fn set_call(key: isize, on: bool) {
    if let Ok(mut c) = CALLS.lock() {
        let c = c.get_or_insert_with(HashSet::new);
        if on {
            c.insert(key);
        } else {
            c.remove(&key);
        }
    }
}

/// A janela de balão do Teams: classe `TeamsWebView` e janela de ferramenta (a principal não é).
unsafe fn is_balloon(hwnd: HWND) -> bool {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    if String::from_utf16_lossy(&buf[..n]) != "TeamsWebView" {
        return false;
    }
    let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    ex & WS_EX_TOOLWINDOW.0 != 0
}

unsafe fn rect(hwnd: HWND) -> RECT {
    let mut r = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut r) };
    r
}

/// O balão está onde o Teams o pôs (e não onde o dock o escondeu).
fn on_screen(r: &RECT) -> bool {
    r.left > AWAY / 2
}

/// Tira o balão da tela, guardando onde ele estava. Assíncrono: o Teams travado não trava o dock.
unsafe fn away(hwnd: HWND) {
    let r = unsafe { rect(hwnd) };
    if !on_screen(&r) {
        return;
    }
    if let Ok(mut home) = HOME.lock() {
        *home = Some(r);
    }
    let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    let _ = unsafe { SetWindowPos(hwnd, None, AWAY, AWAY, 0, 0, flags) };
}

/// Devolve o balão ao canto (chamadas e reuniões).
unsafe fn back(hwnd: HWND) {
    let Some(r) = HOME.lock().ok().and_then(|h| *h) else {
        return;
    };
    let flags = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
    let _ = unsafe { SetWindowPos(hwnd, None, r.left, r.top, 0, 0, flags) };
}

/// O que a acessibilidade mostra do balão.
#[derive(Default, PartialEq)]
struct Content {
    /// Textos na ordem da tela, sem repetir.
    texts: Vec<String>,
    /// O título do cartão (resumo que o Teams monta para leitores de tela).
    card: String,
    buttons: Vec<String>,
}

impl Content {
    /// Chamada, reunião ou outro balão que pede uma resposta no próprio Teams.
    fn is_call(&self) -> bool {
        const WORDS: [&str; 9] = [
            "aceitar",
            "atender",
            "recusar",
            "ingressar",
            "participar",
            "accept",
            "decline",
            "answer",
            "join",
        ];
        self.buttons.iter().any(|b| {
            let b = b.to_lowercase();
            WORDS.iter().any(|w| b.contains(w))
        })
    }

    /// Título (quem mandou) e corpo (a mensagem). O Teams repete o texto no título do cartão,
    /// precedido de uma dica para leitores de tela ("Visualização da mensagem."): a dica sai.
    fn split(&self) -> (String, String) {
        let parts: Vec<&String> = self
            .texts
            .iter()
            .filter(|t| {
                self.card.is_empty() || !self.card.starts_with(t.as_str()) || self.card == **t
            })
            .collect();
        let title = parts.first().map(|s| s.to_string()).unwrap_or_default();
        let body = parts
            .iter()
            .skip(1)
            .filter(|t| ***t != title)
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        (title, body)
    }
}

unsafe fn read(uia: &IUIAutomation, hwnd: HWND) -> windows::core::Result<Content> {
    let mut out = Content::default();
    let root = unsafe { uia.ElementFromHandle(hwnd)? };
    let all = unsafe { root.FindAll(TreeScope_Descendants, &uia.CreateTrueCondition()?)? };
    let mut seen = HashSet::new();
    for i in 0..unsafe { all.Length()? } {
        let e = unsafe { all.GetElement(i)? };
        let name = unsafe { e.CurrentName() }
            .map(|s| s.to_string())
            .unwrap_or_default();
        let name = name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        let kind = unsafe { e.CurrentControlType()? };
        if kind == UIA_ButtonControlTypeId {
            out.buttons.push(name);
        } else if kind == UIA_TextControlTypeId {
            let id = unsafe { e.CurrentAutomationId() }
                .map(|s| s.to_string())
                .unwrap_or_default();
            if id.starts_with("card-title") {
                out.card = name;
            } else if seen.insert(name.clone()) {
                out.texts.push(name);
            }
        }
    }
    Ok(out)
}

/// Clica no cartão do balão (abre a conversa no Teams).
unsafe fn click(hwnd: HWND) -> windows::core::Result<()> {
    let uia: IUIAutomation =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)? };
    let root = unsafe { uia.ElementFromHandle(hwnd)? };
    let cond = unsafe {
        uia.CreatePropertyCondition(
            windows::Win32::UI::Accessibility::UIA_ControlTypePropertyId,
            &(UIA_GroupControlTypeId.0).into(),
        )?
    };
    let card = unsafe { root.FindFirst(TreeScope_Descendants, &cond)? };
    let invoke: IUIAutomationInvokePattern =
        unsafe { card.GetCurrentPatternAs(UIA_InvokePatternId)? };
    unsafe { invoke.Invoke() }
}

/// Acompanha um balão enquanto o Teams o mantém visível.
fn follow(key: isize) {
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        if let Ok(uia) =
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
        {
            watch_balloon(&uia, HWND(key as _));
        }
        if init {
            CoUninitialize();
        }
    }
}

unsafe fn watch_balloon(uia: &IUIAutomation, hwnd: HWND) {
    let mut last = Content::default();
    let mut call = false;
    let mut tick = 0u32;
    let mut fresh = true;
    while unsafe { IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() } {
        // O Teams pôs o balão de volta no canto (a animação de entrada ou outra mensagem). O
        // aviso de movimento já o tirou; esta conferência é a reserva, se o aviso faltar.
        if !call && on_screen(&unsafe { rect(hwnd) }) {
            unsafe { away(hwnd) };
            fresh = true;
        }
        if MOVED.swap(false, Ordering::AcqRel) {
            fresh = true;
        }
        if fresh || tick.is_multiple_of(REREAD) {
            match unsafe { read(uia, hwnd) } {
                // Ainda carregando: tenta no próximo giro.
                Ok(c) if c.texts.is_empty() && c.card.is_empty() => fresh = true,
                Ok(c) => {
                    fresh = false;
                    if c != last {
                        if c.is_call() {
                            if !call {
                                crate::log::line("teams: chamada ou reunião, o balão fica na tela");
                                set_call(hwnd.0 as isize, true);
                                unsafe { back(hwnd) };
                            }
                            call = true;
                        } else {
                            if call {
                                set_call(hwnd.0 as isize, false);
                                unsafe { away(hwnd) };
                            }
                            call = false;
                            deliver(&c, hwnd);
                        }
                        last = c;
                    }
                }
                Err(_) => fresh = true,
            }
        }
        tick += 1;
        std::thread::sleep(TICK);
    }
    set_call(hwnd.0 as isize, false);
}

fn deliver(c: &Content, hwnd: HWND) {
    let (title, body) = c.split();
    if title.is_empty() && body.is_empty() {
        return;
    }
    let short = |s: &str| s.chars().take(40).collect::<String>();
    crate::log::line(&format!(
        "teams: balão lido: {:?}",
        c.texts.iter().map(|t| short(t)).collect::<Vec<_>>()
    ));
    crate::notify::add(crate::notify::teams_notice(title, body, hwnd.0 as isize));
}

#[cfg(test)]
mod tests {
    use super::Content;

    #[test]
    fn test_balloon() {
        let c = Content {
            texts: vec![
                "Microsoft Teams".into(),
                "Esta é uma notificação de teste".into(),
                "Visualização da mensagem.".into(),
            ],
            card: "Visualização da mensagem. Esta é uma notificação de teste".into(),
            buttons: vec!["Mais opções".into(), "Ignorar notificação".into()],
        };
        assert!(!c.is_call());
        assert_eq!(
            c.split(),
            (
                "Microsoft Teams".into(),
                "Esta é uma notificação de teste".into()
            )
        );
    }

    #[test]
    fn calls_stay() {
        let c = Content {
            buttons: vec!["Aceitar com vídeo".into(), "Recusar".into()],
            ..Default::default()
        };
        assert!(c.is_call());
    }
}
