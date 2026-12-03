//! Alertas no estilo do macOS: as caixas de mensagem comuns do Windows (MessageBox dos apps,
//! como "Deseja substituir?") aparecem como um alerta desenhado pelo dock, com o ícone do app,
//! o texto principal em negrito e os botões empilhados em largura total.
//!
//! Como funciona, numa thread só dele (ganchos de eventos fora do processo, sem DLL):
//! - Quando o texto de uma caixa (Static de id 0xFFFF) nasce dentro de um `#32770` de topo
//!   ainda invisível, o diálogo fica transparente (camada com alfa 0) para não piscar.
//! - Quando o diálogo aparece, confere se é mesmo um MessageBox (só textos e de 1 a 4 botões).
//!   Se for, desenha o alerta; se não, devolve a opacidade na hora.
//! - O botão escolhido vira um `WM_COMMAND` mandado ao diálogo, como o clique de verdade.
//!
//! Ficam como estão: Shift segurado, apps rodando como administrador (o Windows não deixa
//! mexer), diálogos que já eram em camadas e qualquer coisa que não seja um MessageBox simples
//! (as caixas feitas com TaskDialog, como as de conflito de cópia do Explorer, por exemplo).
//! A janela do UAC roda na área de trabalho protegida, onde nenhum programa entra.
//!
//! Segurança: os diálogos escondidos ficam anotados em disco; a saída do dock e o vigia
//! (guard.rs, se o dock cair) devolvem todos.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tiny_skia::{BlendMode, FillRule, FilterQuality, Paint, Pixmap, PixmapPaint, Stroke, Transform};
use windows::Win32::Foundation::{CloseHandle, COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
use windows::Win32::Graphics::Direct2D::D2D1_DRAW_TEXT_OPTIONS_CLIP;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_NO_WRAP, IDWriteFactory, IDWriteFontCollection, IDWriteTextLayout,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, CreateCompatibleDC, DeleteDC, DeleteObject, GetMonitorInfoW,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE,
    RedrawWindow, SelectObject,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcessId, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, ReleaseCapture, SetCapture, SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
    VK_CONTROL, VK_ESCAPE, VK_RETURN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, HSTRING, PCWSTR, w};
use windows_numerics::Vector2;

use crate::topbar::rounded_rect;

const CLASS: PCWSTR = w!("ArcDockWinAlert");
/// Id do Static com o texto da caixa e do Static com o ícone (fixos no MessageBox).
const TEXT_ID: i32 = 0xFFFF;
const ICON_ID: i32 = 0x14;
const MSG_STM_GETICON: u32 = 0x0171;
const MSG_DM_GETDEFID: u32 = WM_USER;
/// Resposta do DM_GETDEFID quando há botão padrão (palavra alta).
const DC_HASDEFID: usize = 0x534B;
const BUTTON_CLICKED: usize = 0;
/// Tipos de botão aceitos (estilo & 0xF): BS_PUSHBUTTON e BS_DEFPUSHBUTTON.
const PUSH: u32 = 0;
const DEFPUSH: u32 = 1;
const ID_CANCEL: i32 = 2;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// Escondido e nunca mostrado: devolve depois disto.
const MARK_TIMEOUT: Duration = Duration::from_secs(4);
/// Botão escolhido e o diálogo continua aberto (ex.: Ajuda): mostra a caixa original.
const CHOSEN_TIMEOUT: Duration = Duration::from_millis(1500);

/// Medidas do alerta em px antes da escala do monitor.
const WIDTH: f32 = 272.0;
const PAD: f32 = 16.0;
const MARGIN: f32 = 20.0; // espaço da sombra em volta
const RADIUS: f32 = 12.0;
const ICON: f32 = 64.0;
const BADGE: f32 = 30.0;
const BUTTON_H: f32 = 28.0;
const BUTTON_GAP: f32 = 8.0;

/// Em que pé está um diálogo que deixamos transparente.
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    /// Escondido ao nascer, esperando aparecer para confirmar que é MessageBox.
    Marked,
    /// Alerta na tela no lugar dele.
    Shown,
    /// Botão escolhido: o diálogo deve fechar logo.
    Chosen,
}

struct Hidden {
    hwnd: isize,
    phase: Phase,
    since: Instant,
}

/// Diálogos transparentes agora (de qualquer thread: a saída do dock devolve todos).
static HIDDEN: Mutex<Vec<Hidden>> = Mutex::new(Vec::new());
/// Thread dos ganchos (0 = desligada; u32::MAX = subindo).
static THREAD: AtomicU32 = AtomicU32::new(0);
static JOIN: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq)]
enum Badge {
    Warning,
    Error,
    Information,
    Question,
}

struct Button {
    id: i32,
    hwnd: HWND,
    text: String,
    /// Letra depois do & (atalho), em maiúscula.
    key: Option<char>,
    left: i32,
}

/// O que foi lido do MessageBox.
struct Info {
    title: String,
    text: String,
    buttons: Vec<Button>,
    default: usize,
    badge: Option<Badge>,
}

#[derive(Clone, Copy)]
enum Ink {
    Main,
    Body,
    Dim,
    Button(usize),
}

struct Alert {
    dialog: HWND,
    hwnd: HWND,
    /// Janela de vidro atrás do quadro (desfoque do DWM); `hwnd` pertence a ela.
    glass: HWND,
    fx: Option<crate::glass::Glass>,
    info: Info,
    scale: f32,
    light: bool,
    accent: [u8; 4],
    pos: POINT,
    w: i32,
    h: i32,
    icon: Option<Pixmap>,
    badge: Option<Pixmap>,
    /// Canto do ícone (x, y) dentro da janela.
    icon_at: (f32, f32),
    texts: Vec<(IDWriteTextLayout, f32, f32, Ink)>,
    /// Retângulos dos botões (x, y, largura, altura) dentro da janela.
    rects: Vec<[f32; 4]>,
    hover: Option<usize>,
    pressed: Option<usize>,
    tracking: bool,
}

thread_local! {
    static ALERTS: RefCell<Vec<Alert>> = const { RefCell::new(Vec::new()) };
    static TIMER: Cell<usize> = const { Cell::new(0) };
}

// ---------------------------------------------------------------------------------------------
// Liga, desliga e devolve.

/// No início do dock: devolve o que ficou escondido de uma execução que caiu e liga se a opção pedir.
pub fn init() {
    restore_saved();
    config_changed();
}

/// Liga ou desliga a thread conforme a opção (no início e quando ela muda nas Configurações).
pub fn config_changed() {
    if !crate::config::mac_alerts() {
        stop();
    } else if THREAD.compare_exchange(0, u32::MAX, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        let handle = std::thread::spawn(thread_main);
        if let Ok(mut j) = JOIN.lock() {
            *j = Some(handle);
        }
    }
}

fn stop() -> Option<JoinHandle<()>> {
    let tid = THREAD.swap(0, Ordering::AcqRel);
    if tid != 0 && tid != u32::MAX {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    JOIN.lock().ok().and_then(|mut j| j.take())
}

/// Saída do dock: fecha os alertas (a thread fecha os dela) e devolve todos os diálogos.
pub fn shutdown() {
    if let Some(handle) = stop() {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    restore_all();
}

fn state_file() -> std::path::PathBuf {
    crate::apps::config_path().with_file_name("alerts_hidden")
}

/// Grava a lista dos escondidos (sem nenhum, apaga o arquivo).
fn save(list: &[Hidden]) {
    let file = state_file();
    if list.is_empty() {
        let _ = std::fs::remove_file(file);
    } else {
        let text: Vec<String> = list.iter().map(|h| h.hwnd.to_string()).collect();
        let _ = std::fs::write(file, text.join("\n"));
    }
}

/// Devolve os diálogos anotados em disco (dock que caiu). Usado também pelo vigia.
pub fn restore_saved() {
    let file = state_file();
    let Ok(text) = std::fs::read_to_string(&file) else { return };
    for n in text.split_whitespace().filter_map(|s| s.parse::<isize>().ok()) {
        restore(HWND(n as *mut c_void));
    }
    let _ = std::fs::remove_file(file);
}

fn restore_all() {
    let list = HIDDEN.lock().map(|mut l| std::mem::take(&mut *l)).unwrap_or_default();
    for h in &list {
        restore(HWND(h.hwnd as *mut c_void));
    }
    save(&[]);
}

/// Tira a transparência de um diálogo. Só mexe no que está como nós deixamos (`#32770` em
/// camadas com alfa 0): o número da janela pode ter sido reaproveitado por outra.
fn restore(hwnd: HWND) {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || class_name(hwnd) != "#32770" {
            return;
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex & WS_EX_LAYERED.0 == 0 {
            return;
        }
        let mut alpha = 255u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        let ours = GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok()
            && flags.contains(LWA_ALPHA)
            && alpha == 0;
        if ours {
            // Tirar a camada (e redesenhar) devolve a janela exatamente como era.
            SetWindowLongW(hwnd, GWL_EXSTYLE, (ex & !WS_EX_LAYERED.0) as i32);
            let _ = RedrawWindow(Some(hwnd), None, None, RDW_ERASE | RDW_INVALIDATE | RDW_FRAME | RDW_ALLCHILDREN);
        }
    }
}

fn phase(hwnd: HWND) -> Option<Phase> {
    let list = HIDDEN.lock().ok()?;
    list.iter().find(|h| h.hwnd == hwnd.0 as isize).map(|h| h.phase)
}

fn set_phase(hwnd: HWND, phase: Phase) {
    let Ok(mut list) = HIDDEN.lock() else { return };
    match list.iter_mut().find(|h| h.hwnd == hwnd.0 as isize) {
        Some(h) => {
            h.phase = phase;
            h.since = Instant::now();
        }
        None => list.push(Hidden { hwnd: hwnd.0 as isize, phase, since: Instant::now() }),
    }
    save(&list);
}

fn forget(hwnd: HWND) -> bool {
    let Ok(mut list) = HIDDEN.lock() else { return false };
    let before = list.len();
    list.retain(|h| h.hwnd != hwnd.0 as isize);
    let changed = list.len() != before;
    if changed {
        save(&list);
    }
    changed
}

/// Deixa o diálogo transparente (e anota antes, para a saída do dock achar).
fn hide(dialog: HWND) {
    set_phase(dialog, Phase::Marked);
    unsafe {
        let ex = GetWindowLongW(dialog, GWL_EXSTYLE) as u32;
        SetWindowLongW(dialog, GWL_EXSTYLE, (ex | WS_EX_LAYERED.0) as i32);
        let _ = SetLayeredWindowAttributes(dialog, COLORREF(0), 0, LWA_ALPHA);
    }
    ensure_timer();
}

fn unhide(dialog: HWND) {
    forget(dialog);
    restore(dialog);
}

// ---------------------------------------------------------------------------------------------
// Thread e ganchos.

fn thread_main() {
    unsafe {
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE); // cria a fila antes de publicar o id
        if THREAD.compare_exchange(u32::MAX, GetCurrentThreadId(), Ordering::AcqRel, Ordering::Acquire).is_err() {
            return; // desligado enquanto subia
        }
        // Ícones (Shell) e vidro (Composition) precisam do COM nesta thread.
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let hooks = [
            SetWinEventHook(EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, None, Some(on_event), 0, 0, flags),
            SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, Some(on_foreground), 0, 0, flags),
        ];
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        for h in hooks.into_iter().filter(|h| !h.is_invalid()) {
            let _ = UnhookWinEvent(h);
        }
        let open: Vec<HWND> = alerts(|v| v.iter().map(|a| a.dialog).collect()).unwrap_or_default();
        for dialog in open {
            close_alert(dialog);
        }
        kill_timer();
        restore_all();
        // O que esta thread criou sob demanda: fila do vidro e o par Direct2D/DirectWrite.
        crate::glass::shutdown();
        crate::topbar::reset_shared_d2d();
        if com {
            CoUninitialize();
        }
    }
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, event: u32, hwnd: HWND, object: i32, child: i32, _: u32, _: u32) {
    if object != OBJID_WINDOW.0 || child != CHILDID_SELF as i32 || hwnd.is_invalid() {
        return;
    }
    match event {
        EVENT_OBJECT_CREATE => on_create(hwnd),
        EVENT_OBJECT_SHOW => on_show(hwnd),
        EVENT_OBJECT_DESTROY => on_destroy(hwnd),
        _ => {}
    }
}

/// O texto de uma caixa nasceu: se o diálogo ainda não apareceu, fica transparente já.
fn on_create(hwnd: HWND) {
    unsafe {
        // Primeiro o teste mais barato: o evento chega para toda janela criada no sistema.
        if GetDlgCtrlID(hwnd) != TEXT_ID || GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_CHILD.0 == 0 {
            return;
        }
        if class_name(hwnd) != "Static" {
            return;
        }
        let dialog = GetAncestor(hwnd, GA_PARENT);
        if !top_dialog(dialog) || IsWindowVisible(dialog).as_bool() || phase(dialog).is_some() || !eligible(dialog) {
            return;
        }
        hide(dialog);
    }
}

/// Diálogo apareceu: se é MessageBox, mostra o alerta; se não, devolve a opacidade.
fn on_show(hwnd: HWND) {
    let marked = phase(hwnd);
    if matches!(marked, Some(Phase::Shown | Phase::Chosen)) {
        return;
    }
    if marked.is_none() && !top_dialog(hwnd) {
        return;
    }
    if shift_down() {
        if marked.is_some() {
            unhide(hwnd);
        }
        return;
    }
    let Some(info) = read_box(hwnd) else {
        if marked.is_some() {
            unhide(hwnd);
        }
        return;
    };
    if marked.is_none() {
        // O aviso de criação chegou atrasado (a caixa já apareceu): esconde agora.
        if !eligible(hwnd) {
            return;
        }
        hide(hwnd);
    }
    if open_alert(hwnd, info) {
        set_phase(hwnd, Phase::Shown);
    } else {
        unhide(hwnd);
    }
}

fn on_destroy(hwnd: HWND) {
    forget(hwnd);
    if alerts(|v| v.iter().any(|a| a.dialog == hwnd)).unwrap_or(false) {
        close_alert(hwnd);
    }
}

/// O diálogo escondido ganhou o primeiro plano (clique na janela dona, Alt+Tab): o alerta
/// vem para a frente no lugar dele.
unsafe extern "system" fn on_foreground(_: HWINEVENTHOOK, _: u32, hwnd: HWND, _: i32, _: i32, _: u32, _: u32) {
    let alert = alerts(|v| v.iter().find(|a| a.dialog == hwnd).map(|a| a.hwnd)).flatten();
    if let Some(alert) = alert {
        bring_front(alert);
    }
}

fn ensure_timer() {
    if TIMER.get() == 0 {
        TIMER.set(unsafe { SetTimer(None, 0, 1000, Some(on_timer)) });
    }
}

fn kill_timer() {
    let id = TIMER.replace(0);
    if id != 0 {
        unsafe {
            let _ = KillTimer(None, id);
        }
    }
}

/// Uma vez por segundo, só enquanto há diálogo escondido ou alerta aberto.
unsafe extern "system" fn on_timer(_: HWND, _: u32, _: usize, _: u32) {
    let mut back = Vec::new();
    let empty = {
        let Ok(mut list) = HIDDEN.lock() else { return };
        let before = list.len();
        list.retain(|h| {
            let hwnd = HWND(h.hwnd as *mut c_void);
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return false;
            }
            let late = match h.phase {
                Phase::Marked => h.since.elapsed() > MARK_TIMEOUT,
                Phase::Chosen => h.since.elapsed() > CHOSEN_TIMEOUT,
                Phase::Shown => false,
            };
            if late {
                back.push(hwnd);
            }
            !late
        });
        if list.len() != before {
            save(&list);
        }
        list.is_empty()
    };
    for hwnd in back {
        restore(hwnd);
    }
    let gone: Vec<HWND> = alerts(|v| {
        v.iter().filter(|a| !unsafe { IsWindow(Some(a.dialog)) }.as_bool()).map(|a| a.dialog).collect()
    })
    .unwrap_or_default();
    for dialog in gone {
        close_alert(dialog);
    }
    if empty && alerts(|v| v.is_empty()).unwrap_or(false) {
        kill_timer();
    }
}

// ---------------------------------------------------------------------------------------------
// Detecção.

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

fn window_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..n.min(len)])
    }
}

/// Janela de topo da classe dos diálogos.
fn top_dialog(hwnd: HWND) -> bool {
    unsafe {
        !hwnd.is_invalid()
            && IsWindow(Some(hwnd)).as_bool()
            && GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_CHILD.0 == 0
            && class_name(hwnd) == "#32770"
    }
}

fn shift_down() -> bool {
    unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 & 0x8000 != 0 }
}

/// Pode mexer: sem Shift, ainda sem camada, de outro processo que dá para abrir e não elevado.
fn eligible(dialog: HWND) -> bool {
    unsafe {
        if shift_down() || GetWindowLongW(dialog, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0 != 0 {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(dialog, Some(&mut pid));
        pid != 0 && pid != GetCurrentProcessId() && elevated(pid) == Some(false)
    }
}

/// Processo elevado (administrador)? `None` se não deu para abrir ou perguntar.
fn elevated(pid: u32) -> Option<bool> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token).is_ok();
        let _ = CloseHandle(process);
        if !opened {
            return None;
        }
        let mut info = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut info as *mut _ as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok.then_some(info.TokenIsElevated != 0)
    }
}

unsafe extern "system" fn collect_child(hwnd: HWND, lp: LPARAM) -> BOOL {
    unsafe { (*(lp.0 as *mut Vec<HWND>)).push(hwnd) };
    BOOL(1)
}

/// Lê o MessageBox. Detecção estrita: filhos diretos só `Static` (texto 0xFFFF e ícone 0x14)
/// e de 1 a 4 botões comuns visíveis. Qualquer outra coisa: `None` (não mexe).
fn read_box(dialog: HWND) -> Option<Info> {
    unsafe {
        let mut children: Vec<HWND> = Vec::new();
        let _ = EnumChildWindows(Some(dialog), Some(collect_child), LPARAM(&mut children as *mut _ as isize));
        let (mut text, mut icon) = (None, None);
        let mut buttons = Vec::new();
        let mut default = None;
        for child in children {
            if GetAncestor(child, GA_PARENT) != dialog {
                return None; // neto: não é a caixa simples
            }
            let id = GetDlgCtrlID(child);
            let style = GetWindowLongW(child, GWL_STYLE) as u32;
            match class_name(child).as_str() {
                "Static" if id == TEXT_ID && text.is_none() => text = Some(child),
                "Static" if id == ICON_ID && icon.is_none() => icon = Some(child),
                "Button" => {
                    let kind = style & 0xF;
                    if kind != PUSH && kind != DEFPUSH {
                        return None; // caixa de seleção, opção etc.
                    }
                    if style & WS_VISIBLE.0 == 0 {
                        continue;
                    }
                    if kind == DEFPUSH && default.is_none() {
                        default = Some(id);
                    }
                    let (label, key) = strip_mnemonic(&window_text(child));
                    let mut r = RECT::default();
                    let _ = GetWindowRect(child, &mut r);
                    buttons.push(Button { id, hwnd: child, text: label, key, left: r.left });
                }
                _ => return None,
            }
        }
        let text = text?;
        if buttons.is_empty() || buttons.len() > 4 {
            return None;
        }
        buttons.sort_by_key(|b| b.left);
        if default.is_none() {
            let mut res = 0usize;
            let ok = SendMessageTimeoutW(
                dialog,
                MSG_DM_GETDEFID,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                200,
                Some(&mut res),
            )
            .0 != 0;
            if ok && (res >> 16) & 0xFFFF == DC_HASDEFID {
                default = Some((res & 0xFFFF) as i32);
            }
        }
        let default = default.and_then(|id| buttons.iter().position(|b| b.id == id)).unwrap_or(0);
        Some(Info {
            title: window_text(dialog),
            text: window_text(text).replace("\r\n", "\n"),
            buttons,
            default,
            badge: icon.and_then(badge_of),
        })
    }
}

/// Qual ícone padrão a caixa usa (compara com os do sistema; se não bater, sem selo).
fn badge_of(icon: HWND) -> Option<Badge> {
    unsafe {
        let mut res = 0usize;
        let ok = SendMessageTimeoutW(
            icon,
            MSG_STM_GETICON,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            200,
            Some(&mut res),
        )
        .0 != 0;
        if !ok || res == 0 {
            return None;
        }
        [
            (IDI_WARNING, Badge::Warning),
            (IDI_ERROR, Badge::Error),
            (IDI_INFORMATION, Badge::Information),
            (IDI_QUESTION, Badge::Question),
        ]
        .into_iter()
        .find(|(name, _)| LoadIconW(None, *name).is_ok_and(|h| h.0 as usize == res))
        .map(|(_, b)| b)
    }
}

/// "&Sim" -> ("Sim", Some('S')); "&&" vira "&".
fn strip_mnemonic(s: &str) -> (String, Option<char>) {
    let mut out = String::with_capacity(s.len());
    let mut key = None;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('&') => out.push('&'),
            Some(n) => {
                if key.is_none() {
                    key = n.to_uppercase().next();
                }
                out.push(n);
            }
            None => {}
        }
    }
    (out, key)
}

/// Primeiro parágrafo (negrito) e o resto. Sem linha em branco, a primeira linha basta.
fn split_text(text: &str) -> (String, String) {
    let text = text.trim();
    let cut = text.find("\n\n").map(|i| (i, i + 2)).or_else(|| text.find('\n').map(|i| (i, i + 1)));
    match cut {
        Some((a, b)) => (text[..a].trim().to_string(), text[b..].trim().to_string()),
        None => (text.to_string(), String::new()),
    }
}

// ---------------------------------------------------------------------------------------------
// Alerta.

fn ensure_class() {
    unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return };
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        // Falha a partir da segunda vez (classe já existe): tudo bem.
        RegisterClassW(&wc);
    }
}

fn text_format(
    dwrite: &IDWriteFactory,
    size: f32,
    weight: DWRITE_FONT_WEIGHT,
) -> Option<windows::Win32::Graphics::DirectWrite::IDWriteTextFormat> {
    unsafe {
        let locale = HSTRING::from(crate::i18n::text_locale());
        let fmt = dwrite
            .CreateTextFormat(
                w!("Segoe UI"),
                None::<&IDWriteFontCollection>,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                PCWSTR::from_raw(locale.as_ptr()),
            )
            .ok()?;
        let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
        Some(fmt)
    }
}

/// Bloco de texto centralizado com quebra de linha; devolve o layout e a altura.
fn paragraph(dwrite: &IDWriteFactory, text: &str, size: f32, weight: DWRITE_FONT_WEIGHT, width: f32) -> Option<(IDWriteTextLayout, f32)> {
    let fmt = text_format(dwrite, size, weight)?;
    let wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        let layout = dwrite.CreateTextLayout(&wide, &fmt, width, 100_000.0).ok()?;
        let mut m = DWRITE_TEXT_METRICS::default();
        layout.GetMetrics(&mut m).ok()?;
        let _ = layout.SetMaxHeight(m.height.ceil());
        Some((layout, m.height.ceil()))
    }
}

/// Ícone do sistema (aviso, erro...) no tamanho pedido, como pixmap.
fn badge_pixmap(badge: Badge, px: u32) -> Option<Pixmap> {
    let name = match badge {
        Badge::Warning => IDI_WARNING,
        Badge::Error => IDI_ERROR,
        Badge::Information => IDI_INFORMATION,
        Badge::Question => IDI_QUESTION,
    };
    unsafe {
        // Cópia no tamanho certo (nítida); se falhar, o ícone compartilhado de 32 px, esticado.
        if let Ok(handle) = LoadImageW(None, name, IMAGE_ICON, px as i32, px as i32, IMAGE_FLAGS(0)) {
            let icon = HICON(handle.0);
            let pm = crate::tray::render_icon(icon, px);
            let _ = DestroyIcon(icon);
            if pm.is_some() {
                return pm;
            }
        }
        crate::tray::render_icon(LoadIconW(None, name).ok()?, px)
    }
}

fn monitor_of(dialog: HWND) -> (RECT, f32) {
    unsafe {
        let monitor = MonitorFromWindow(dialog, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(monitor, &mut mi);
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        (mi.rcWork, dx as f32 / 96.0)
    }
}

/// Centro do alerta: sobre a janela dona do diálogo, ou sobre o monitor dela.
fn center(dialog: HWND, work: RECT) -> POINT {
    unsafe {
        if let Ok(owner) = GetWindow(dialog, GW_OWNER)
            && IsWindowVisible(owner).as_bool()
            && !IsIconic(owner).as_bool()
        {
            let mut r = RECT::default();
            if GetWindowRect(owner, &mut r).is_ok() && r.right > r.left && r.bottom > r.top {
                return POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 };
            }
        }
        POINT { x: (work.left + work.right) / 2, y: (work.top + work.bottom) / 2 }
    }
}

/// Cria e mostra o alerta do diálogo. `false`: não deu (o diálogo volta como era).
fn open_alert(dialog: HWND, info: Info) -> bool {
    let Ok((_, dwrite)) = crate::topbar::shared_d2d() else { return false };
    let (work, s) = monitor_of(dialog);
    let light = crate::light_theme();
    let accent = crate::accent_color().unwrap_or([0, 103, 192, 255]);
    let (margin, bw) = ((MARGIN * s).round(), (WIDTH * s).round());
    let inner = bw - 2.0 * PAD * s;

    // Ícone do app dono (o do exe); sem ele, o selo ocupa o lugar.
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(dialog, Some(&mut pid)) };
    let icon_px = (ICON * s).round();
    let exe = crate::apps::process_path(pid);
    let mut icon = (!exe.is_empty()).then(|| crate::apps::load_icon(&exe, icon_px as i32)).flatten();
    let mut badge = info.badge.and_then(|b| badge_pixmap(b, (BADGE * s).round() as u32));
    if icon.is_none() {
        icon = info.badge.and_then(|b| badge_pixmap(b, icon_px as u32));
        badge = None;
    }

    // Conteúdo de cima para baixo.
    let mut texts = Vec::new();
    let mut y = margin + 20.0 * s;
    let icon_at = ((margin + (bw - icon_px) / 2.0).round(), y);
    if icon.is_some() {
        y += icon_px + 12.0 * s;
    }
    let (main, rest) = split_text(&info.text);
    let title = info.title.trim();
    let blocks = [
        (title, 11.5, DWRITE_FONT_WEIGHT_NORMAL, Ink::Dim, !title.is_empty() && title != main),
        (main.as_str(), 13.5, DWRITE_FONT_WEIGHT_BOLD, Ink::Main, !main.is_empty()),
        (rest.as_str(), 12.0, DWRITE_FONT_WEIGHT_NORMAL, Ink::Body, !rest.is_empty()),
    ];
    for (text, size, weight, ink, show) in blocks {
        if !show {
            continue;
        }
        let Some((layout, h)) = paragraph(&dwrite, text, size * s, weight, inner) else { return false };
        texts.push((layout, margin + PAD * s, y, ink));
        y += h + 6.0 * s;
    }
    y += 10.0 * s;
    let (bh, gap) = ((BUTTON_H * s).round(), (BUTTON_GAP * s).round());
    let Some(fmt) = text_format(&dwrite, 13.0 * s, DWRITE_FONT_WEIGHT_NORMAL) else { return false };
    unsafe {
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
    }
    let mut rects = Vec::new();
    for (i, b) in info.buttons.iter().enumerate() {
        let r = [margin + PAD * s, y.round(), inner, bh];
        let wide: Vec<u16> = b.text.encode_utf16().collect();
        let Ok(layout) = (unsafe { dwrite.CreateTextLayout(&wide, &fmt, r[2] - 16.0 * s, r[3]) }) else { return false };
        texts.push((layout, r[0] + 8.0 * s, r[1], Ink::Button(i)));
        rects.push(r);
        y += bh + gap;
    }
    y += PAD * s - gap;
    let box_h = y.ceil() - margin;
    let (w, h) = ((bw + 2.0 * margin) as i32, (box_h + 2.0 * margin) as i32);
    // Texto longo demais para a tela: fica a caixa original (sem cortar nada).
    if h - 2 * margin as i32 > work.bottom - work.top - (16.0 * s) as i32 {
        return false;
    }
    let c = center(dialog, work);
    let x = (c.x - w / 2).clamp(work.left - margin as i32, (work.right - w + margin as i32).max(work.left));
    let y = (c.y - h / 2).clamp(work.top - margin as i32, (work.bottom - h + margin as i32).max(work.top));
    let pos = POINT { x, y };

    // Janelas: vidro atrás do quadro e o conteúdo em camadas por cima, "dono" pelo vidro.
    ensure_class();
    let topmost = unsafe { GetWindowLongW(dialog, GWL_EXSTYLE) } as u32 & WS_EX_TOPMOST.0 != 0;
    let top = if topmost { WS_EX_TOPMOST } else { WINDOW_EX_STYLE(0) };
    let (glass, hwnd) = unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return false };
        let Ok(glass) = CreateWindowExW(
            top | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
            w!("ArcDockWinGlass"),
            w!("ArcDockWinAlertGlass"),
            WS_POPUP,
            x + margin as i32,
            y + margin as i32,
            bw as i32,
            box_h as i32,
            None,
            None,
            Some(module.into()),
            None,
        ) else {
            return false;
        };
        let name = HSTRING::from(info.text.as_str());
        let Ok(hwnd) = CreateWindowExW(
            top | WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            CLASS,
            &name,
            WS_POPUP,
            x,
            y,
            w,
            h,
            Some(glass),
            None,
            Some(module.into()),
            None,
        ) else {
            let _ = DestroyWindow(glass);
            return false;
        };
        (glass, hwnd)
    };
    let fx = crate::glass::Glass::new(glass, RADIUS * s).ok();
    if let Some(fx) = &fx {
        fx.resize(bw, box_h);
    }
    let alert = Alert {
        dialog,
        hwnd,
        glass,
        fx,
        info,
        scale: s,
        light,
        accent,
        pos,
        w,
        h,
        icon,
        badge,
        icon_at,
        texts,
        rects,
        hover: None,
        pressed: None,
        tracking: false,
    };
    if !paint(&alert) {
        destroy(alert);
        return false;
    }
    if let Err(alert) = ALERTS.with(|v| match v.try_borrow_mut() {
        Ok(mut v) => {
            v.push(alert);
            Ok(())
        }
        Err(_) => Err(alert),
    }) {
        destroy(alert);
        return false;
    }
    unsafe {
        let _ = ShowWindow(glass, SW_SHOWNOACTIVATE);
        let _ = ShowWindow(hwnd, SW_SHOW);
    }
    bring_front(hwnd);
    ensure_timer();
    true
}

/// Primeiro plano para o alerta. O dock não é dono do foco (o app da caixa é), então, se o
/// Windows negar, pega a fila de entrada da janela em foco emprestada, como o painel faz.
fn bring_front(hwnd: HWND) {
    unsafe {
        if GetForegroundWindow() != hwnd && !SetForegroundWindow(hwnd).as_bool() {
            let fg_thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
            let me = GetCurrentThreadId();
            if fg_thread != 0 && fg_thread != me && AttachThreadInput(me, fg_thread, true).as_bool() {
                let _ = SetForegroundWindow(hwnd);
                let _ = AttachThreadInput(me, fg_thread, false);
            }
        }
        let _ = SetFocus(Some(hwnd));
    }
}

fn destroy(alert: Alert) {
    unsafe {
        let Alert { hwnd, glass, fx, .. } = alert;
        drop(fx);
        let _ = DestroyWindow(hwnd);
        let _ = DestroyWindow(glass);
    }
}

fn close_alert(dialog: HWND) {
    let alert = alerts(|v| v.iter().position(|a| a.dialog == dialog).map(|i| v.remove(i))).flatten();
    if let Some(alert) = alert {
        destroy(alert);
    }
}

/// Botão escolhido: devolve o foco ao diálogo, manda o clique a ele e fecha o alerta.
fn choose(hwnd: HWND, index: usize) {
    let alert = alerts(|v| v.iter().position(|a| a.hwnd == hwnd).map(|i| v.remove(i))).flatten();
    let Some(alert) = alert else { return };
    let dialog = alert.dialog;
    if let Some(b) = alert.info.buttons.get(index)
        && unsafe { IsWindow(Some(dialog)) }.as_bool()
    {
        set_phase(dialog, Phase::Chosen);
        ensure_timer();
        unsafe {
            // Ainda em primeiro plano, podemos passá-lo: ao fechar, a caixa devolve o foco ao app.
            let _ = SetForegroundWindow(dialog);
            let wp = WPARAM((b.id as u16 as usize) | (BUTTON_CLICKED << 16));
            let _ = PostMessageW(Some(dialog), WM_COMMAND, wp, LPARAM(b.hwnd.0 as isize));
        }
    }
    destroy(alert);
}

/// Ctrl+C: o mesmo formato do Windows (título, texto e botões entre linhas de traços).
fn copy(info: &Info) {
    let line = "---------------------------";
    let buttons: String = info.buttons.iter().map(|b| format!("{}   ", b.text)).collect();
    let text = info.text.replace('\n', "\r\n");
    crate::launcher::copy_text(&format!(
        "{line}\r\n{}\r\n{line}\r\n{text}\r\n{line}\r\n{buttons}\r\n{line}\r\n",
        info.title
    ));
}

/// Tecla no alerta: `Some(i)` = botão escolhido.
fn key_button(info: &Info, vk: u32) -> Option<usize> {
    if vk == VK_RETURN.0 as u32 {
        return Some(info.default);
    }
    if vk == VK_ESCAPE.0 as u32 {
        return info.buttons.iter().position(|b| b.id == ID_CANCEL).or((info.buttons.len() == 1).then_some(0));
    }
    None
}

fn char_button(info: &Info, c: char) -> Option<usize> {
    let c = c.to_uppercase().next()?;
    info.buttons.iter().position(|b| b.key == Some(c))
}

fn hit(alert: &Alert, lp: LPARAM) -> Option<usize> {
    let (x, y) = ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
    alert.rects.iter().position(|r| x >= r[0] && x < r[0] + r[2] && y >= r[1] && y < r[1] + r[3])
}

/// Roda `f` na lista de alertas. `None` se ela já está emprestada mais acima: os eventos do
/// Windows podem chegar no meio de outra chamada, e um empréstimo duplo derrubaria o dock.
fn alerts<R>(f: impl FnOnce(&mut Vec<Alert>) -> R) -> Option<R> {
    ALERTS.with(|v| v.try_borrow_mut().ok().map(|mut v| f(&mut v)))
}

/// Roda `f` no alerta da janela.
fn with_alert<R>(hwnd: HWND, f: impl FnOnce(&mut Alert) -> R) -> Option<R> {
    alerts(|v| v.iter_mut().find(|a| a.hwnd == hwnd).map(f)).flatten()
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_MOUSEMOVE => {
                with_alert(hwnd, |a| {
                    if !a.tracking {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        a.tracking = TrackMouseEvent(&mut tme).is_ok();
                    }
                    let h = hit(a, lp);
                    if h != a.hover {
                        a.hover = h;
                        paint(a);
                    }
                });
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                with_alert(hwnd, |a| {
                    a.tracking = false;
                    if a.hover.take().is_some() {
                        paint(a);
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                with_alert(hwnd, |a| {
                    a.pressed = hit(a, lp);
                    if a.pressed.is_some() {
                        SetCapture(hwnd);
                        paint(a);
                    }
                });
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let picked = with_alert(hwnd, |a| {
                    let pressed = a.pressed.take();
                    let picked = pressed.filter(|&p| hit(a, lp) == Some(p));
                    if pressed.is_some() && picked.is_none() {
                        paint(a);
                    }
                    picked
                })
                .flatten();
                let _ = ReleaseCapture();
                if let Some(i) = picked {
                    choose(hwnd, i);
                }
                LRESULT(0)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                let vk = wp.0 as u32;
                if msg == WM_KEYDOWN && ctrl && vk == 'C' as u32 {
                    with_alert(hwnd, |a| copy(&a.info));
                    return LRESULT(0);
                }
                match with_alert(hwnd, |a| key_button(&a.info, vk)).flatten() {
                    Some(i) => {
                        choose(hwnd, i);
                        LRESULT(0)
                    }
                    None => DefWindowProcW(hwnd, msg, wp, lp),
                }
            }
            // Letra de atalho do botão, com ou sem Alt (como na caixa do Windows).
            WM_CHAR | WM_SYSCHAR => {
                let c = char::from_u32(wp.0 as u32).filter(|c| !c.is_control());
                match c.and_then(|c| with_alert(hwnd, |a| char_button(&a.info, c)).flatten()) {
                    Some(i) => {
                        choose(hwnd, i);
                        LRESULT(0)
                    }
                    None if msg == WM_SYSCHAR => DefWindowProcW(hwnd, msg, wp, lp),
                    None => LRESULT(0),
                }
            }
            // Alt+F4 vale como Esc; sem botão de cancelar, não fecha (a caixa espera uma resposta).
            WM_CLOSE => {
                if let Some(i) = with_alert(hwnd, |a| key_button(&a.info, VK_ESCAPE.0 as u32)).flatten() {
                    choose(hwnd, i);
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Desenho.

fn solid([r, g, b, a]: [u8; 4]) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(r, g, b, a);
    p.anti_alias = true;
    p
}

/// Mistura a cor com branco (`t` > 0) ou preto (`t` < 0).
fn shade([r, g, b, a]: [u8; 4], t: f32) -> [u8; 4] {
    let target = if t > 0.0 { 255.0 } else { 0.0 };
    let t = t.abs();
    let mix = |c: u8| (c as f32 + (target - c as f32) * t).round() as u8;
    [mix(r), mix(g), mix(b), a]
}

fn bright([r, g, b, _]: [u8; 4]) -> bool {
    0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32 > 160.0
}

fn color(rgb: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: rgb, g: rgb, b: rgb, a }
}

/// Desenha o alerta inteiro e entrega à janela em camadas. `false` se algo falhou.
fn paint(a: &Alert) -> bool {
    let s = a.scale;
    let Some(mut pm) = Pixmap::new(a.w as u32, a.h as u32) else { return false };
    let id = Transform::identity();
    let m = (MARGIN * s).round();
    let (bw, bh) = (a.w as f32 - 2.0 * m, a.h as f32 - 2.0 * m);
    let radius = RADIUS * s;

    // Sombra: camadas leves que crescem para fora, um pouco para baixo.
    for k in (1..=10).rev() {
        let e = m * k as f32 / 10.0 * 0.9;
        if let Some(p) = rounded_rect(m - e, m - e + 4.0 * s, bw + 2.0 * e, bh + 2.0 * e, radius + e) {
            pm.fill_path(&p, &solid([0, 0, 0, if a.light { 3 } else { 5 }]), FillRule::Winding, id, None);
        }
    }
    // Quadro: a tinta substitui a sombra por baixo (o vidro atrás é que dá o fundo).
    let (tint, border) = if a.light {
        ([244, 244, 246, 205], [0, 0, 0, 40])
    } else {
        ([36, 36, 40, 205], [255, 255, 255, 50])
    };
    if let Some(p) = rounded_rect(m, m, bw, bh, radius) {
        let mut paint = solid(tint);
        paint.blend_mode = BlendMode::Source;
        pm.fill_path(&p, &paint, FillRule::Winding, id, None);
    }
    if let Some(p) = rounded_rect(m + 0.5, m + 0.5, bw - 1.0, bh - 1.0, radius - 0.5) {
        let stroke = Stroke { width: s.max(1.0), ..Default::default() };
        pm.stroke_path(&p, &solid(border), &stroke, id, None);
    }

    // Ícone do app e o selo no canto de baixo à direita.
    let icon_px = (ICON * s).round();
    let quality = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
    let (ix, iy) = a.icon_at;
    if let Some(icon) = &a.icon {
        let (iw, ih) = (icon.width() as f32, icon.height() as f32);
        let k = icon_px / iw.max(ih);
        let tr = Transform::from_row(k, 0.0, 0.0, k, ix + (icon_px - iw * k) / 2.0, iy + (icon_px - ih * k) / 2.0);
        pm.draw_pixmap(0, 0, icon.as_ref(), &quality, tr, None);
        if let Some(badge) = &a.badge {
            let size = (BADGE * s).round();
            let k = size / badge.width().max(1) as f32;
            let (bx, by) = (ix + icon_px - size + 4.0 * s, iy + icon_px - size + 4.0 * s);
            let tr = Transform::from_row(k, 0.0, 0.0, k, bx, by);
            pm.draw_pixmap(0, 0, badge.as_ref(), &quality, tr, None);
        }
    }

    // Botões: o padrão na cor de destaque; passar o mouse clareia, apertar escurece.
    for (i, r) in a.rects.iter().enumerate() {
        let state = if a.pressed == Some(i) && a.hover == Some(i) {
            2
        } else if a.hover == Some(i) {
            1
        } else {
            0
        };
        let fill = if i == a.info.default {
            match state {
                2 => shade(a.accent, -0.18),
                1 => shade(a.accent, 0.12),
                _ => a.accent,
            }
        } else {
            let alpha = [22, 34, 52][state];
            if a.light { [0, 0, 0, alpha] } else { [255, 255, 255, alpha + 12] }
        };
        if let Some(p) = rounded_rect(r[0], r[1], r[2], r[3], 7.0 * s) {
            pm.fill_path(&p, &solid(fill), FillRule::Winding, id, None);
        }
    }

    // Texto por cima (Direct2D no DC da DIB), depois a janela em camadas.
    let Ok((target, _)) = crate::topbar::shared_d2d() else { return false };
    let (main, body, dim) = if a.light {
        (color(0.08, 1.0), color(0.18, 1.0), color(0.42, 1.0))
    } else {
        (color(0.97, 1.0), color(0.86, 1.0), color(0.62, 1.0))
    };
    let on_accent = if bright(a.accent) { color(0.0, 1.0) } else { color(1.0, 1.0) };
    unsafe {
        let (dib, bits) = crate::dib(a.w, a.h);
        let memdc = CreateCompatibleDC(None);
        let old = SelectObject(memdc, dib);
        // RGBA (tiny-skia) -> BGRA (GDI), ambos pré-multiplicados.
        let src = pm.data();
        let dst = std::slice::from_raw_parts_mut(bits, src.len());
        for (d, px) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            d.copy_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        let mut ok = target.BindDC(memdc, &RECT { left: 0, top: 0, right: a.w, bottom: a.h }).is_ok();
        if ok {
            target.BeginDraw();
            for (layout, x, y, ink) in &a.texts {
                let c = match ink {
                    Ink::Main => main,
                    Ink::Body => body,
                    Ink::Dim => dim,
                    Ink::Button(i) if *i == a.info.default => on_accent,
                    Ink::Button(_) => main,
                };
                if let Ok(brush) = target.CreateSolidColorBrush(&c, None) {
                    target.DrawTextLayout(Vector2 { X: *x, Y: *y }, layout, &brush, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                }
            }
            ok = target.EndDraw(None, None).is_ok();
            if !ok {
                // Alvo perdido: o próximo desenho cria outro.
                crate::topbar::reset_shared_d2d();
            }
        }
        if ok {
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let size = SIZE { cx: a.w, cy: a.h };
            ok = UpdateLayeredWindow(
                a.hwnd,
                None,
                Some(&a.pos),
                Some(&size),
                Some(memdc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .is_ok();
        }
        SelectObject(memdc, old);
        let _ = DeleteDC(memdc);
        let _ = DeleteObject(dib);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mnemonic_is_removed_and_kept_as_key() {
        assert_eq!(strip_mnemonic("&Sim"), ("Sim".to_string(), Some('S')));
        assert_eq!(strip_mnemonic("Salvar && sair"), ("Salvar & sair".to_string(), None));
        assert_eq!(strip_mnemonic("OK"), ("OK".to_string(), None));
    }

    #[test]
    fn first_paragraph_is_the_main_text() {
        assert_eq!(split_text("a.txt já existe.\nDeseja substituir?"), ("a.txt já existe.".into(), "Deseja substituir?".into()));
        assert_eq!(split_text("Um\ndois\n\nTrês"), ("Um\ndois".into(), "Três".into()));
        assert_eq!(split_text("Só isto"), ("Só isto".into(), String::new()));
    }
}
