//! Notificações do Windows (UserNotificationListener) para a Dynamic Island. A leitura roda numa
//! thread à parte a cada [`poll`] e espelha a central do Windows em [`all`]. Quem dispara a
//! leitura é o aviso `NotificationChanged` do Windows, na hora em que a central muda; o timer de
//! 2 s da topbar fica só como reserva, se o aviso não puder ser ligado ou se perder algum. A primeira leitura só anota as que já existem; depois, a mais nova que
//! ainda não foi vista vai para [`take`] (a island a mostra como cartão) e a topbar recebe
//! [`WM_NOTICE`] sempre que a lista muda.
//!
//! Só funciona com o exe registrado como pacote esparso (packaging/register.ps1): sem
//! identidade de pacote o Windows nega o acesso sem perguntar. Com o "Não perturbe" ligado, os
//! balões do Windows somem, mas as notificações continuam chegando à central e à island.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use windows::ApplicationModel::AppDisplayInfo;
use windows::Foundation::{Size, TypedEventHandler};
use windows::Storage::Streams::IRandomAccessStreamReference;
use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus as Access};
use windows::UI::Notifications::UserNotificationChangedEventArgs;
use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds, UserNotification};
use windows::Win32::Foundation::{FILETIME, HWND, LPARAM, SYSTEMTIME, WPARAM};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, SW_SHOWNORMAL, WM_APP};
use windows::core::{HSTRING, Interface, w};
use windows_future::AsyncOperationCompletedHandler;

/// A lista mudou (ou chegou uma nova, em [`take`]); postada para a topbar principal.
pub const WM_NOTICE: u32 = WM_APP + 91;
/// Lado (px) do ícone do app guardado.
pub const ICON: u32 = 64;

/// Uma notificação da central.
#[derive(Clone)]
pub struct Notice {
    pub id: u32,
    pub app: String,
    /// Id do app (AUMID), para abri-lo com o clique.
    pub aumid: String,
    pub title: String,
    pub body: String,
    /// Quando chegou: FILETIME UTC (100 ns desde 1601).
    pub time: i64,
    /// Ícone do app, [`ICON`]² em BGRA pré-multiplicado.
    pub icon: Option<Arc<Vec<u8>>>,
    /// Janela do balão do Teams que originou esta (0 = veio da central do Windows).
    pub balloon: isize,
}

impl Notice {
    /// Linha em negrito: o título, ou o nome do app se não houver título.
    pub fn headline(&self) -> &str {
        if self.title.is_empty() { &self.app } else { &self.title }
    }
}

static READING: AtomicBool = AtomicBool::new(false);
/// Um aviso chegou durante uma leitura: a thread lê de novo antes de sair.
static AGAIN: AtomicBool = AtomicBool::new(false);
/// Janela que recebe [`WM_NOTICE`] (guardada para o aviso do Windows, que chega sem ela).
static TARGET: AtomicIsize = AtomicIsize::new(0);
/// O aviso `NotificationChanged` já foi tentado (liga uma vez só, dando certo ou não).
static HOOKED: AtomicBool = AtomicBool::new(false);
/// Último status visto: 0 = nenhum ainda; 1 = liberado; 2 = negado.
static ACCESS: AtomicU8 = AtomicU8::new(0);
/// Ids já vistos; `None` até a primeira leitura (que só semeia).
static SEEN: Mutex<Option<HashSet<u32>>> = Mutex::new(None);
/// Novas ainda não mostradas, a mais antiga primeiro.
static PENDING: Mutex<VecDeque<Notice>> = Mutex::new(VecDeque::new());
/// Mais que isso de uma vez (ex.: o PC acordando) não vira fila de cartões.
const BURST: usize = 4;
/// Espelho da central, a mais nova primeiro.
static ALL: Mutex<Vec<Notice>> = Mutex::new(Vec::new());
/// As que não passam pela central (balões do Teams, em [`crate::teams`]), a mais nova primeiro.
static EXTRA: Mutex<Vec<Notice>> = Mutex::new(Vec::new());
/// Quantas dessas ficam guardadas.
const EXTRA_MAX: usize = 30;
/// Ids das de fora da central: bem acima dos que o Windows usa.
const EXTRA_ID: u32 = 0xF000_0000;
/// Ícones já decodificados, por app (o mesmo app manda várias).
type IconCache = HashMap<String, Option<Arc<Vec<u8>>>>;
static ICONS: Mutex<Option<IconCache>> = Mutex::new(None);

/// A próxima notificação nova, na ordem em que chegaram (some depois de lida).
pub fn take() -> Option<Notice> {
    PENDING.lock().ok()?.pop_front()
}

/// Todas as notificações (as da central e as dos balões do Teams), a mais nova primeiro.
pub fn all() -> Vec<Notice> {
    let mut out = ALL.lock().map(|a| a.clone()).unwrap_or_default();
    if let Ok(extra) = EXTRA.lock()
        && !extra.is_empty()
    {
        out.extend(extra.iter().cloned());
        out.sort_by_key(|n| std::cmp::Reverse(n.time));
    }
    out
}

/// Só as da central (a leitura compara com elas para saber o que é novo).
fn central() -> Vec<Notice> {
    ALL.lock().map(|a| a.clone()).unwrap_or_default()
}

/// Uma notificação de um balão do Teams (ver [`crate::teams`]), com a hora de agora.
pub fn teams_notice(title: String, body: String, balloon: isize) -> Notice {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(EXTRA_ID);
    let aumid = crate::teams::AUMID.to_string();
    let icon = windows::ApplicationModel::AppInfo::GetFromAppUserModelId(&HSTRING::from(&aumid))
        .and_then(|info| info.DisplayInfo())
        .ok()
        .and_then(|display| icon(&aumid, &display));
    Notice {
        id: NEXT.fetch_add(1, Ordering::Relaxed),
        app: "Microsoft Teams".into(),
        aumid,
        title,
        body,
        time: filetime_now(),
        icon,
        balloon,
    }
}

/// Entrega uma notificação que não veio da central: vai para a lista, vira cartão e a topbar
/// é avisada.
pub fn add(n: Notice) {
    if let Ok(mut extra) = EXTRA.lock() {
        extra.insert(0, n.clone());
        extra.truncate(EXTRA_MAX);
    }
    crate::log::line(&format!("notificações: nova de {} (balão)", n.app));
    if let Ok(mut p) = PENDING.lock() {
        p.push_back(n);
    }
    let hwnd = TARGET.load(Ordering::Acquire);
    if hwnd != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as _)), WM_NOTICE, WPARAM(0), LPARAM(0));
        }
    }
}

fn filetime_now() -> i64 {
    let now = unsafe { GetSystemTimeAsFileTime() };
    ((now.dwHighDateTime as i64) << 32) | now.dwLowDateTime as i64
}

/// Pede o acesso às notificações, uma vez por sessão. Tem de ser chamado na thread da janela:
/// é ela que mostra a pergunta do Windows. Não bloqueia; a resposta só vai para o log (as
/// leituras seguintes veem o status novo sozinhas).
pub fn request_access() {
    static ASKED: AtomicBool = AtomicBool::new(false);
    if ASKED.swap(true, Ordering::AcqRel) {
        return;
    }
    let ask = || -> windows::core::Result<()> {
        let listener = UserNotificationListener::Current()?;
        if listener.GetAccessStatus()? == Access::Allowed {
            return Ok(());
        }
        let op = listener.RequestAccessAsync()?;
        op.SetCompleted(&AsyncOperationCompletedHandler::new(|op, _| {
            if let Some(op) = op.as_ref() {
                let ok = op.GetResults().is_ok_and(|s| s == Access::Allowed);
                crate::log::line(&format!("notificações: pedido {}", if ok { "aceito" } else { "recusado" }));
            }
            Ok(())
        }))
    };
    if let Err(e) = ask() {
        crate::log::line(&format!("notificações: pedido falhou ({e})"));
    }
}

/// Relê em segundo plano; avisa `hwnd` com [`WM_NOTICE`] quando algo muda.
pub fn poll(hwnd: HWND) {
    TARGET.store(hwnd.0 as isize, Ordering::Release);
    crate::teams::watch();
    start();
}

/// Começa uma leitura; se já houver uma em andamento, ela relê ao terminar (o aviso que chegou
/// no meio dela pode ser de uma notificação que ela não pegou).
fn start() {
    if READING.swap(true, Ordering::AcqRel) {
        AGAIN.store(true, Ordering::Release);
        return;
    }
    std::thread::spawn(|| {
        unsafe {
            let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            loop {
                AGAIN.store(false, Ordering::Release);
                match read() {
                    Ok(true) => {
                        let hwnd = TARGET.load(Ordering::Acquire);
                        let _ = PostMessageW(Some(HWND(hwnd as _)), WM_NOTICE, WPARAM(0), LPARAM(0));
                    }
                    Ok(false) => {}
                    // Só a primeira falha de cada tipo, para não encher o log a cada 2 s.
                    Err(e) => {
                        static LAST: Mutex<String> = Mutex::new(String::new());
                        let msg = e.to_string();
                        if let Ok(mut last) = LAST.lock()
                            && *last != msg
                        {
                            crate::log::line(&format!("notificações: leitura falhou ({msg})"));
                            *last = msg;
                        }
                    }
                }
                if ACCESS.load(Ordering::Acquire) == 1 && !HOOKED.swap(true, Ordering::AcqRel) {
                    hook();
                }
                if !AGAIN.load(Ordering::Acquire) {
                    break;
                }
            }
            if init {
                CoUninitialize();
            }
        }
        READING.store(false, Ordering::Release);
    });
}

/// Liga o aviso do Windows: a cada notificação que entra ou sai da central, relê na hora. Só
/// funciona com identidade de pacote e acesso liberado; se falhar, o timer de 2 s segue valendo.
fn hook() {
    let on = || -> windows::core::Result<()> {
        let listener = UserNotificationListener::Current()?;
        listener.NotificationChanged(&TypedEventHandler::<UserNotificationListener, UserNotificationChangedEventArgs>::new(
            |_, _| {
                start();
                Ok(())
            },
        ))?;
        // O aviso vive enquanto o leitor viver: esta referência fica até o dock fechar.
        std::mem::forget(listener);
        Ok(())
    };
    match on() {
        Ok(()) => crate::log::line("notificações: aviso instantâneo ligado"),
        Err(e) => crate::log::line(&format!("notificações: sem aviso instantâneo, fica o timer de 2 s ({e})")),
    }
}

/// Apaga uma notificação (`Some(id)`) ou todas (`None`), aqui e na central do Windows.
pub fn remove(id: Option<u32>) {
    for list in [&ALL, &EXTRA] {
        if let Ok(mut all) = list.lock() {
            match id {
                Some(id) => all.retain(|n| n.id != id),
                None => all.clear(),
            }
        }
    }
    // As dos balões do Teams não existem na central.
    if id.is_some_and(|id| id >= EXTRA_ID) {
        return;
    }
    std::thread::spawn(move || unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let r = UserNotificationListener::Current().and_then(|l| match id {
            Some(id) => l.RemoveNotification(id),
            None => l.ClearNotifications(),
        });
        if let Err(e) = r {
            crate::log::line(&format!("notificações: não deu para apagar ({e})"));
        }
        if init {
            CoUninitialize();
        }
    });
}

/// Abre (ou traz para a frente) o app que mandou a notificação.
pub fn open(n: &Notice) {
    if n.balloon != 0 {
        crate::teams::open(n.balloon);
        return;
    }
    if n.aumid.is_empty() {
        return;
    }
    let target = HSTRING::from(format!("shell:AppsFolder\\{}", n.aumid));
    unsafe {
        ShellExecuteW(None, w!("open"), w!("explorer.exe"), &target, None, SW_SHOWNORMAL);
    }
}

/// Quando chegou, como no macOS: "agora", "há 5 min", a hora (hoje) ou o dia.
pub fn when(time: i64) -> String {
    let now = filetime_now();
    let secs = (now - time).max(0) / 10_000_000;
    let en = crate::i18n::is_english();
    if secs < 60 {
        return (if en { "now" } else { "agora" }).into();
    }
    if secs < 3600 {
        let m = secs / 60;
        return if en { format!("{m}m ago") } else { format!("há {m} min") };
    }
    match (local(time), local(now)) {
        (Some(t), Some(n)) if (t.wYear, t.wMonth, t.wDay) == (n.wYear, n.wMonth, n.wDay) => {
            format!("{:02}:{:02}", t.wHour, t.wMinute)
        }
        (Some(t), _) if en => format!("{}/{}", t.wMonth, t.wDay),
        (Some(t), _) => format!("{:02}/{:02}", t.wDay, t.wMonth),
        _ => String::new(),
    }
}

fn local(time: i64) -> Option<SYSTEMTIME> {
    let ft = FILETIME { dwLowDateTime: time as u32, dwHighDateTime: (time >> 32) as u32 };
    let (mut utc, mut loc) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        FileTimeToSystemTime(&ft, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut loc).ok()?;
    }
    Some(loc)
}

/// Lê a central; `true` se a lista mudou ou chegou uma nova (em [`PENDING`]).
fn read() -> windows::core::Result<bool> {
    let listener = UserNotificationListener::Current()?;
    // O status é barato de ler: relê sempre, para pegar a liberação feita depois (no pedido ou
    // em Configurações > Privacidade) sem reiniciar o dock. O log só anota as mudanças.
    let ok = listener.GetAccessStatus()? == Access::Allowed;
    let state = if ok { 1 } else { 2 };
    if ACCESS.swap(state, Ordering::AcqRel) != state {
        crate::log::line(&format!("notificações: acesso {}", if ok { "liberado" } else { "negado" }));
    }
    if !ok {
        return Ok(false);
    }
    let list = listener.GetNotificationsAsync(NotificationKinds::Toast)?.join()?;
    // As já conhecidas não são relidas (o ícone e o texto não mudam).
    let old: HashMap<u32, Notice> = central().into_iter().map(|n| (n.id, n)).collect();
    let mut now: Vec<Notice> = Vec::new();
    for n in list {
        let Ok(id) = n.Id() else { continue };
        match old.get(&id) {
            Some(known) => now.push(known.clone()),
            None => {
                if let Ok(notice) = notice(&n, id) {
                    now.push(notice);
                }
            }
        }
    }
    now.sort_by(|a, b| b.time.cmp(&a.time));
    let ids: HashSet<u32> = now.iter().map(|n| n.id).collect();

    let mut seen = SEEN.lock().map_err(|_| windows::core::Error::empty())?;
    let fresh: Vec<Notice> = match seen.as_ref() {
        None => {
            crate::log::line(&format!("notificações: {} na central", ids.len()));
            Vec::new()
        }
        // Todas as que chegaram desde a última leitura, a mais antiga primeiro.
        Some(seen) => {
            let mut new: Vec<Notice> = now.iter().filter(|n| !seen.contains(&n.id)).take(BURST).cloned().collect();
            new.reverse();
            new
        }
    };
    let changed = ids != old.keys().copied().collect::<HashSet<u32>>();
    // Esquece as que saíram da central (o Windows reaproveita ids).
    *seen = Some(ids);
    drop(seen);
    if let Ok(mut all) = ALL.lock() {
        *all = now;
    }
    if !fresh.is_empty() {
        let now = filetime_now();
        for n in &fresh {
            // O atraso entre o Windows criar a notificação e a island pegá-la.
            let ms = (now - n.time).max(0) / 10_000;
            crate::log::line(&format!("notificações: nova de {} (+{ms} ms)", n.app));
        }
        if let Ok(mut p) = PENDING.lock() {
            p.extend(fresh);
        }
        return Ok(true);
    }
    Ok(changed)
}

fn notice(n: &UserNotification, id: u32) -> windows::core::Result<Notice> {
    let info = n.AppInfo()?;
    let display = info.DisplayInfo()?;
    let app = display.DisplayName()?.to_string();
    let aumid = info.AppUserModelId().map(|s| s.to_string()).unwrap_or_default();
    let binding = n.Notification()?.Visual()?.GetBinding(&KnownNotificationBindings::ToastGeneric()?)?;
    let texts: Vec<String> = binding.GetTextElements()?.into_iter().filter_map(|t| t.Text().ok()).map(|t| t.to_string()).collect();
    let title = texts.first().cloned().unwrap_or_default();
    let body = texts.get(1..).map(|r| r.join(" ")).unwrap_or_default();
    let time = n.CreationTime().map(|t| t.UniversalTime).unwrap_or(0);
    let key = if aumid.is_empty() { app.clone() } else { aumid.clone() };
    let icon = icon(&key, &display);
    Ok(Notice { id, app, aumid, title, body, time, icon, balloon: 0 })
}

/// Ícone do app (com cache: só decodifica uma vez por app).
fn icon(key: &str, display: &AppDisplayInfo) -> Option<Arc<Vec<u8>>> {
    if let Some(hit) = ICONS.lock().ok()?.as_ref().and_then(|c| c.get(key).cloned()) {
        return hit;
    }
    let side = ICON as f32;
    let px = display
        .GetLogo(Size { Width: side, Height: side })
        .and_then(|r| r.cast::<IRandomAccessStreamReference>())
        .and_then(|r| crate::media::square(&r, ICON))
        .ok()
        .map(Arc::new);
    if let Ok(mut c) = ICONS.lock() {
        c.get_or_insert_with(HashMap::new).insert(key.to_string(), px.clone());
    }
    px
}
