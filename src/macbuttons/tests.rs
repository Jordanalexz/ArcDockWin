//! Teste de ponta a ponta sem tocar em programas do usuário: o próprio processo de teste cria
//! uma janela com barra padrão fora da tela (x = -32000), possuída por uma janela que nunca
//! aparece (não entra na barra de tarefas nem no Alt+Tab) e mostrada sem ativar. O gancho é
//! instalado com a carregadora na thread do teste, como o shell faz com os outros
//! programas, e confere: DLL carregada, estilos tirados, sobreposta na mesma thread, teste de
//! acerto e desfazer. Sem mover o mouse nem simular entrada. Rode com o recurso desligado
//! no dock (o teste publica na mesma memória compartilhada da sessão).
//!
//! O teste de 32 bits faz o mesmo num processo de 32 bits próprio: compila com `rustc
//! --target i686-pc-windows-msvc` um programinha que só cria a mesma janela fora da tela, e
//! pede o gancho ao hospedeiro de verdade (`rundll32` de 32 bits), como o shell faria.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumThreadWindows, FindWindowExW, GW_OWNER, GWL_STYLE,
    GetClassNameW, GetPropW, GetWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, MSG, PM_REMOVE, PeekMessageW, PostMessageW, RegisterClassW, RegisterWindowMessageW,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetWindowPos,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_GETMESSAGE, WINDOW_EX_STYLE, WM_CLOSE, WM_NCHITTEST,
    WM_NULL, WNDCLASSW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_OVERLAPPEDWINDOW, WS_SYSMENU,
};
use windows::core::{BOOL, PCSTR, PCWSTR, w};

use super::shared::{BAR_CLASS, LOADER_PROC, PROP_W, UNDO_MSG_W};
use super::host::{Host, Reply, WM_HOST_READY};
use super::{EncodeWideNul, files};

/// Os testes publicam na mesma memória compartilhada: um de cada vez.
static SERIAL: Mutex<()> = Mutex::new(());
const NATIVE: u32 = WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0 | WS_SYSMENU.0;

unsafe extern "system" fn test_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn pump(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    let mut msg = MSG::default();
    while Instant::now() < end {
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn lparam(x: i32, y: i32) -> LPARAM {
    LPARAM(((x as u16 as u32) | ((y as u16 as u32) << 16)) as i32 as isize)
}

/// Sobrepostas da thread `tid` possuídas por `owner`.
fn bars_of(tid: u32, owner: HWND) -> Vec<HWND> {
    unsafe extern "system" fn collect(hwnd: HWND, lp: LPARAM) -> BOOL {
        let mut buf = [0u16; 64];
        let n = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
        if String::from_utf16_lossy(&buf[..n]) == BAR_CLASS.trim_end_matches('\0') {
            unsafe { (*(lp.0 as *mut Vec<HWND>)).push(hwnd) };
        }
        BOOL(1)
    }
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumThreadWindows(tid, Some(collect), LPARAM(&mut all as *mut Vec<HWND> as isize));
        all.retain(|&b| GetWindow(b, GW_OWNER).ok() == Some(owner));
    }
    all
}

/// Confere a janela tratada (sobreposta, teste de acerto) e o desfazer; serve para as duas
/// arquiteturas (as mensagens atravessam processos).
unsafe fn check_and_undo(hwnd: HWND, tid: u32) {
    unsafe {
        assert_eq!(GetWindowLongW(hwnd, GWL_STYLE) as u32 & NATIVE, 0, "botões nativos tirados do estilo");
        assert!(!GetPropW(hwnd, PCWSTR(PROP_W.as_ptr())).is_invalid(), "janela marcada");

        let bars = bars_of(tid, hwnd);
        assert_eq!(bars.len(), 1, "uma sobreposta possuída pela janela");
        let bar = bars[0];
        assert_eq!(GetWindowThreadProcessId(bar, None), tid, "sobreposta na mesma thread");
        assert!(IsWindowVisible(bar).as_bool(), "sobreposta visível");

        let mut r = RECT::default();
        GetWindowRect(bar, &mut r).expect("retângulo da sobreposta");
        let mid = (r.top + r.bottom) / 2;
        let on_red = SendMessageW(bar, WM_NCHITTEST, Some(WPARAM(0)), Some(lparam(r.left + 23, mid))).0;
        let on_title = SendMessageW(bar, WM_NCHITTEST, Some(WPARAM(0)), Some(lparam(r.right - 5, mid))).0;
        assert_eq!(on_red, 1, "HTCLIENT nos círculos");
        assert_eq!(on_title, -1, "HTTRANSPARENT fora da zona dos botões");

        let undo = RegisterWindowMessageW(PCWSTR(UNDO_MSG_W.as_ptr()));
        assert_eq!(SendMessageW(hwnd, undo, None, None).0, 1, "desfazer respondeu");
        assert_eq!(GetWindowLongW(hwnd, GWL_STYLE) as u32 & NATIVE, NATIVE, "estilos de volta");
        assert!(GetPropW(hwnd, PCWSTR(PROP_W.as_ptr())).is_invalid(), "marca removida");
        assert!(!IsWindow(Some(bar)).as_bool(), "sobreposta destruída");
    }
}

#[test]
fn barra_numa_janela_propria_fora_da_tela() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let dlls = files::prepare().expect("gravar as DLLs");
        let map = files::SharedMap::create().expect("memória compartilhada");
        map.publish(Some(&dlls));

        let hinst = GetModuleHandleW(None).expect("módulo").into();
        let class = w!("ArcDockWin.MacButtons.Teste");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(test_proc), hInstance: hinst, lpszClassName: class, ..Default::default() });
        // Dono que nunca aparece: a janela de teste não entra na barra de tarefas.
        let owner = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("dono"), WS_OVERLAPPED, -32000, -32000, 100, 100, None, None, Some(hinst), None)
            .expect("dono");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Teste dos botões"),
            WS_OVERLAPPEDWINDOW,
            -32000,
            -32000,
            640,
            320,
            Some(owner),
            None,
            Some(hinst),
            None,
        )
        .expect("janela de teste");
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
        assert_eq!(GetWindowLongW(hwnd, GWL_STYLE) as u32 & NATIVE, NATIVE);

        // O que o shell faz com os outros programas, aqui na thread do teste.
        let loader = LoadLibraryW(PCWSTR(dlls.loader64.as_os_str().encode_wide_nul().as_ptr())).expect("carregadora");
        let proc = GetProcAddress(loader, PCSTR(LOADER_PROC.as_ptr())).expect("entrada da carregadora");
        let hook = SetWindowsHookExW(WH_GETMESSAGE, std::mem::transmute(proc), Some(loader.into()), GetCurrentThreadId())
            .expect("gancho");
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        pump(600);

        let hook_path = dlls.hook64.as_os_str().encode_wide_nul();
        assert!(GetModuleHandleW(PCWSTR(hook_path.as_ptr())).is_ok(), "DLL de verdade carregada");
        check_and_undo(hwnd, GetCurrentThreadId());

        let _ = UnhookWindowsHookEx(hook);
        map.publish(None);
        let _ = DestroyWindow(hwnd);
        let _ = DestroyWindow(owner);
        pump(50);
    }
}

/// Janela de barra própria (como Chromium/WinUI): a área cliente ocupa tudo e os botões dela
/// ficam nos 138 px da direita, nos 32 px de cima (46 px cada: minimizar, ampliar, fechar).
unsafe extern "system" fn own_bar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    const WM_NCCALCSIZE: u32 = 0x0083;
    unsafe {
        match msg {
            WM_NCCALCSIZE if wp.0 != 0 => LRESULT(0),
            WM_NCHITTEST => {
                let (x, y) = ((lp.0 & 0xFFFF) as u16 as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32);
                let mut r = RECT::default();
                let _ = GetWindowRect(hwnd, &mut r);
                if y >= r.top && y < r.top + 32 && x < r.right && x >= r.right - 138 {
                    LRESULT(match (r.right - x - 1) / 46 {
                        0 => 20, // HTCLOSE
                        1 => 9,  // HTMAXBUTTON
                        _ => 8,  // HTMINBUTTON
                    })
                } else if y >= r.top && y < r.top + 32 {
                    LRESULT(2) // HTCAPTION
                } else {
                    LRESULT(1)
                }
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

#[test]
fn cobre_os_botoes_de_uma_barra_propria() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let dlls = files::prepare().expect("gravar as DLLs");
        let map = files::SharedMap::create().expect("memória compartilhada");
        map.publish(Some(&dlls));

        let hinst = GetModuleHandleW(None).expect("módulo").into();
        let class = w!("ArcDockWin.MacButtons.TesteBarraPropria");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(own_bar_proc), hInstance: hinst, lpszClassName: class, ..Default::default() });
        let owner = CreateWindowExW(WINDOW_EX_STYLE(0), w!("Static"), w!("dono"), WS_OVERLAPPED, -32000, -32000, 100, 100, None, None, Some(hinst), None)
            .expect("dono");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Barra própria"),
            WS_OVERLAPPEDWINDOW,
            -32000,
            -32000,
            640,
            320,
            Some(owner),
            None,
            Some(hinst),
            None,
        )
        .expect("janela de teste");
        // Como os programas de barra própria: a moldura nova vale depois de SWP_FRAMECHANGED.
        let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
        let before = GetWindowLongW(hwnd, GWL_STYLE) as u32;

        let loader = LoadLibraryW(PCWSTR(dlls.loader64.as_os_str().encode_wide_nul().as_ptr())).expect("carregadora");
        let proc = GetProcAddress(loader, PCSTR(LOADER_PROC.as_ptr())).expect("entrada da carregadora");
        let hook = SetWindowsHookExW(WH_GETMESSAGE, std::mem::transmute(proc), Some(loader.into()), GetCurrentThreadId())
            .expect("gancho");
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        pump(600);

        assert!(!GetPropW(hwnd, PCWSTR(PROP_W.as_ptr())).is_invalid(), "janela marcada (modo cobrir)");
        assert_eq!(GetWindowLongW(hwnd, GWL_STYLE) as u32, before, "nada muda no estilo do programa");
        let bars = bars_of(GetCurrentThreadId(), hwnd);
        assert_eq!(bars.len(), 1, "uma sobreposta possuída pela janela");
        // Fora da tela a cor da barra não pode ser lida: a sobreposta espera escondida.
        assert!(!IsWindowVisible(bars[0]).as_bool(), "sem cor lida, a sobreposta não aparece");
        assert_eq!(SendMessageW(bars[0], WM_NCHITTEST, Some(WPARAM(0)), Some(lparam(-31990, -31990))).0, 1, "a sobreposta inteira é HTCLIENT");

        let undo = RegisterWindowMessageW(PCWSTR(UNDO_MSG_W.as_ptr()));
        assert_eq!(SendMessageW(hwnd, undo, None, None).0, 1, "desfazer respondeu");
        assert!(GetPropW(hwnd, PCWSTR(PROP_W.as_ptr())).is_invalid(), "marca removida");
        assert!(!IsWindow(Some(bars[0])).as_bool(), "sobreposta destruída");
        assert_eq!(GetWindowLongW(hwnd, GWL_STYLE) as u32, before, "estilo intacto depois de desfazer");

        let _ = UnhookWindowsHookEx(hook);
        map.publish(None);
        let _ = DestroyWindow(hwnd);
        let _ = DestroyWindow(owner);
        pump(50);
    }
}

/// Programa de 32 bits do teste: a mesma janela fora da tela, com dono escondido e sem ativar;
/// sai quando a janela é fechada ou depois de 30 s.
const TEST32_SRC: &str = r#"
#![windows_subsystem = "windows"]
use std::time::{Duration, Instant};
#[repr(C)] struct WndClass { style: u32, proc_: unsafe extern "system" fn(isize, u32, usize, isize) -> isize,
    cls: i32, wnd: i32, inst: isize, icon: isize, cursor: isize, bg: isize, menu: *const u16, name: *const u16 }
#[repr(C)] struct Msg { hwnd: isize, msg: u32, wp: usize, lp: isize, time: u32, x: i32, y: i32, private: u32 }
#[link(name = "user32")]
unsafe extern "system" {
    fn RegisterClassW(c: *const WndClass) -> u16;
    fn CreateWindowExW(ex: u32, class: *const u16, name: *const u16, style: u32, x: i32, y: i32, w: i32, h: i32,
        parent: isize, menu: isize, inst: isize, p: *mut u8) -> isize;
    fn SetWindowPos(hwnd: isize, after: isize, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
    fn DefWindowProcW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize;
    fn PeekMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32, remove: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostQuitMessage(code: i32);
}
#[link(name = "kernel32")]
unsafe extern "system" { fn GetModuleHandleW(name: *const u16) -> isize; }
unsafe extern "system" fn wnd_proc(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize {
    unsafe {
        if msg == 0x0002 { PostQuitMessage(0); }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}
fn w(s: &str) -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() }
fn main() {
    unsafe {
        let inst = GetModuleHandleW(std::ptr::null());
        let class = w("ArcDockWin.MacButtons.Teste32");
        let wc = WndClass { style: 0, proc_: wnd_proc, cls: 0, wnd: 0, inst, icon: 0, cursor: 0, bg: 0,
            menu: std::ptr::null(), name: class.as_ptr() };
        RegisterClassW(&wc);
        let owner = CreateWindowExW(0, class.as_ptr(), w("dono").as_ptr(), 0, -32000, -32000, 100, 100, 0, 0, inst,
            std::ptr::null_mut());
        let hwnd = CreateWindowExW(0, class.as_ptr(), w("Teste dos botoes 32").as_ptr(), 0x00CF_0000, -32000, -32000,
            640, 320, owner, 0, inst, std::ptr::null_mut());
        SetWindowPos(hwnd, 0, 0, 0, 0, 0, 0x40 | 0x10 | 0x2 | 0x1 | 0x4);
        let end = Instant::now() + Duration::from_secs(30);
        let mut msg: Msg = std::mem::zeroed();
        while Instant::now() < end {
            while PeekMessageW(&mut msg, 0, 0, 0, 1) != 0 {
                if msg.msg == 0x0012 { return; }
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
"#;

/// Compila o programa de 32 bits do teste numa pasta temporária.
fn build_test32() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join("arcdockwin-macbuttons-teste32");
    std::fs::create_dir_all(&dir).expect("pasta do teste de 32 bits");
    let src = dir.join("teste32.rs");
    let exe = dir.join("arcdock-teste32.exe");
    std::fs::write(&src, TEST32_SRC).expect("fonte do teste de 32 bits");
    let out = std::process::Command::new("rustc")
        .args(["--edition", "2024", "-O", "--target", "i686-pc-windows-msvc", "-o"])
        .arg(&exe)
        .arg(&src)
        .current_dir(&dir)
        .output()
        .expect("rodar o rustc");
    assert!(out.status.success(), "compilar o teste de 32 bits:\n{}", String::from_utf8_lossy(&out.stderr));
    exe
}

#[test]
fn barra_numa_janela_de_32_bits_fora_da_tela() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let exe = build_test32();
    unsafe {
        let dlls = files::prepare().expect("gravar as DLLs");
        let map = files::SharedMap::create().expect("memória compartilhada");
        map.publish(Some(&dlls));

        let mut child = std::process::Command::new(&exe).spawn().expect("iniciar o programa de 32 bits");
        let class = "ArcDockWin.MacButtons.Teste32".encode_wide_nul_str();
        let title = "Teste dos botoes 32".encode_wide_nul_str();
        let end = Instant::now() + Duration::from_secs(10);
        let hwnd = loop {
            if let Ok(h) = FindWindowExW(None, None, PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr())) {
                break h;
            }
            assert!(Instant::now() < end, "a janela de 32 bits não apareceu");
            std::thread::sleep(Duration::from_millis(20));
        };
        let tid = GetWindowThreadProcessId(hwnd, None);
        assert_eq!(GetWindowLongW(hwnd, GWL_STYLE) as u32 & NATIVE, NATIVE);

        // O que o shell faz: o primeiro pedido inicia o hospedeiro; pronto, pede de novo.
        let mut host = Host::new(dlls.hook32.clone(), GetCurrentThreadId());
        assert!(matches!(host.hook(tid, hwnd), Reply::NotReady), "hospedeiro iniciando");
        let end = Instant::now() + Duration::from_secs(10);
        let mut msg = MSG::default();
        loop {
            if PeekMessageW(&mut msg, None, WM_HOST_READY, WM_HOST_READY, PM_REMOVE).as_bool() {
                break;
            }
            assert!(Instant::now() < end, "o hospedeiro não avisou que ficou pronto");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(host.ready(HWND(msg.wParam.0 as *mut _), msg.lParam.0 as u32), "hospedeiro de 32 bits pronto");
        assert!(host.pid() != 0);
        assert!(matches!(host.hook(tid, hwnd), Reply::Code(0)), "gancho instalado pelo hospedeiro");
        std::thread::sleep(Duration::from_millis(600));

        check_and_undo(hwnd, tid);

        host.quit(true);
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        let end = Instant::now() + Duration::from_secs(5);
        while child.try_wait().ok().flatten().is_none() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill(); // o programa do próprio teste
        }
        map.publish(None);
    }
}

trait WideStr {
    fn encode_wide_nul_str(&self) -> Vec<u16>;
}

impl WideStr for str {
    fn encode_wide_nul_str(&self) -> Vec<u16> {
        self.encode_utf16().chain(Some(0)).collect()
    }
}

/// O ajudante de administrador depende destas duas conferências para não carregar DLL de fora
/// da pasta protegida.
#[test]
fn caminhos_do_ajudante() {
    use super::shared::{is_admin_path, same_dir};
    let w = |s: &str| -> Vec<u16> { s.encode_utf16().chain(Some(0)).collect() };
    let own = w(r"C:\Program Files\ArcDockWin\macbuttons\macbuttons-loader64-admin-0123.dll");
    assert!(is_admin_path(&own));
    assert!(!is_admin_path(&w(r"C:\Users\x\AppData\Local\ArcDockWin\macbuttons\macbuttons-loader64-0123.dll")));
    assert!(!is_admin_path(&w(r"C:\pasta-admin-\macbuttons-loader64-0123.dll")), "a marca só vale no nome do arquivo");
    assert!(same_dir(&own, &w(r"c:\program files\arcdockwin\MACBUTTONS\macbuttons-hook64-admin-9.dll")));
    assert!(!same_dir(&own, &w(r"C:\Program Files\ArcDockWin\macbuttons\sub\x.dll")), "subpasta");
    assert!(!same_dir(&own, &w(r"C:\Program Files\ArcDockWin\macbuttons\..\x.dll")), "subir de pasta");
    assert!(same_dir(&own, &w(r"C:\Program Files\ArcDockWin\macbuttons/x.dll")), "barra normal é a mesma pasta");
    assert!(!same_dir(&own, &w(r"C:\Program Files\ArcDockWin\macbuttons\sub/x.dll")), "subpasta com barra normal");
    assert!(!same_dir(&own, &w(r"C:\Users\x\macbuttons\x.dll")), "outra pasta");
    assert!(!same_dir(&own, &w("")), "vazio");
}
