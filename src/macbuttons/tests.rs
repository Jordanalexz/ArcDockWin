//! Teste de ponta a ponta sem tocar em programas do usuário: o próprio processo de teste cria
//! uma janela com barra padrão fora da tela (x = -32000), possuída por uma janela que nunca
//! aparece (não entra na barra de tarefas nem no Alt+Tab) e mostrada sem ativar. O gancho é
//! instalado com a carregadora na thread do teste, como o shell faz com os outros
//! programas, e confere: DLL carregada, estilos tirados, sobreposta na mesma thread, teste de
//! acerto e desfazer. Sem mover o mouse nem simular entrada. Rode com o recurso desligado
//! no dock (o teste publica na mesma memória compartilhada da sessão).

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumThreadWindows, GW_OWNER, GWL_STYLE,
    GetClassNameW, GetPropW, GetWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsWindow,
    IsWindowVisible, MSG, PM_REMOVE, PeekMessageW, PostMessageW, RegisterClassW, RegisterWindowMessageW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetWindowPos,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_GETMESSAGE, WINDOW_EX_STYLE, WM_NCHITTEST,
    WM_NULL, WNDCLASSW, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_OVERLAPPED, WS_OVERLAPPEDWINDOW, WS_SYSMENU,
};
use windows::core::{BOOL, PCSTR, PCWSTR, w};

use super::shared::{BAR_CLASS, LOADER_PROC, PROP_W, UNDO_MSG_W};
use super::{EncodeWideNul, files};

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

/// Sobrepostas da thread atual possuídas por `owner`.
fn bars_of(owner: HWND) -> Vec<HWND> {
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
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(collect), LPARAM(&mut all as *mut Vec<HWND> as isize));
        all.retain(|&b| GetWindow(b, GW_OWNER).ok() == Some(owner));
    }
    all
}

#[test]
fn barra_numa_janela_propria_fora_da_tela() {
    const NATIVE: u32 = WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0 | WS_SYSMENU.0;
    unsafe {
        let dlls = files::prepare().expect("gravar as DLLs");
        let map = files::SharedMap::create().expect("memória compartilhada");
        map.publish(Some(&dlls.hook64));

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
        assert_eq!(GetWindowLongW(hwnd, GWL_STYLE) as u32 & NATIVE, 0, "botões nativos tirados do estilo");
        assert!(!GetPropW(hwnd, PCWSTR(PROP_W.as_ptr())).is_invalid(), "janela marcada");

        let bars = bars_of(hwnd);
        assert_eq!(bars.len(), 1, "uma sobreposta possuída pela janela");
        let bar = bars[0];
        assert_eq!(GetWindowThreadProcessId(bar, None), GetCurrentThreadId(), "sobreposta na mesma thread");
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

        let _ = UnhookWindowsHookEx(hook);
        map.publish(None);
        let _ = DestroyWindow(hwnd);
        let _ = DestroyWindow(owner);
        pump(50);
    }
}
