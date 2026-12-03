//! Hospedeiro de 32 bits, visto do dock.
//!
//! O Windows só aceita um gancho com DLL de 32 bits vindo de um processo de 32 bits. O dock
//! inicia `SysWOW64\rundll32.exe "<DLL de 32 bits>",MacButtonsHost <pid do dock>` só quando
//! aparece o primeiro programa de 32 bits que merece a barra, numa thread à parte (a do shell
//! não espera processo nenhum). Pronto o hospedeiro, a thread do shell recebe
//! `WM_HOST_READY` e revê as janelas abertas; daí em diante pede cada gancho com
//! `SendMessageTimeout` (no máximo 200 ms, desistindo se o hospedeiro travar).
//!
//! O hospedeiro sai sozinho se o dock morrer. Se ele morrer, é reiniciado no próximo pedido,
//! no máximo `MAX_STARTS` vezes por execução do shell.

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, WPARAM};
use windows::Win32::System::SystemInformation::GetSystemWow64DirectoryW;
use windows::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcessId, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess,
    WaitForInputIdle,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowThreadProcessId, HWND_MESSAGE, IsWindow, PM_REMOVE, PeekMessageW, PostMessageW,
    PostThreadMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_APP,
};
use windows::core::{PCWSTR, PWSTR};

use super::shared::{HOST_CLASS_W, HOST_ENTRY, HOST_HOOK, HOST_QUIT};

/// Para a thread do shell: o hospedeiro ficou pronto (`wParam` = janela, 0 se falhou;
/// `lParam` = PID).
pub const WM_HOST_READY: u32 = WM_APP + 0x4D5;
const MAX_STARTS: u32 = 3;
const START_WAIT_MS: u32 = 5000;
const REQUEST_MS: u32 = 200;

enum State {
    Off,
    Starting,
    Ready { hwnd: HWND, pid: u32 },
}

/// Resposta a um pedido de gancho.
pub enum Reply {
    /// Ainda não há hospedeiro (pode estar iniciando); a janela é revista quando ficar pronto.
    NotReady,
    /// O hospedeiro morreu (os ganchos dele foram junto); um novo começa a iniciar.
    Died,
    /// Não respondeu a tempo.
    Busy,
    /// 0 ou o código de erro do Windows.
    Code(u32),
}

pub struct Host {
    state: State,
    starts: u32,
    starter: Option<JoinHandle<()>>,
    hook32: PathBuf,
    shell_tid: u32,
}

impl Host {
    pub fn new(hook32: PathBuf, shell_tid: u32) -> Host {
        Host { state: State::Off, starts: 0, starter: None, hook32, shell_tid }
    }

    /// PID do hospedeiro (0 se não está rodando), para o shell não tratar as janelas dele.
    pub fn pid(&self) -> u32 {
        match self.state {
            State::Ready { pid, .. } => pid,
            _ => 0,
        }
    }

    /// Pede o gancho na thread `tid` (de um programa de 32 bits); `hwnd` é acordada.
    pub fn hook(&mut self, tid: u32, hwnd: HWND) -> Reply {
        match self.state {
            State::Ready { hwnd: host, .. } => unsafe {
                let mut r = 0usize;
                let ok = SendMessageTimeoutW(
                    host,
                    HOST_HOOK,
                    WPARAM(tid as usize),
                    LPARAM(hwnd.0 as isize),
                    SMTO_ABORTIFHUNG,
                    REQUEST_MS,
                    Some(&mut r),
                );
                if ok.0 != 0 {
                    return Reply::Code(r as u32);
                }
                if IsWindow(Some(host)).as_bool() {
                    return Reply::Busy;
                }
                self.state = State::Off;
                self.start();
                Reply::Died
            },
            State::Starting => Reply::NotReady,
            State::Off => {
                self.start();
                Reply::NotReady
            }
        }
    }

    fn start(&mut self) {
        if self.starts >= MAX_STARTS {
            return;
        }
        self.starts += 1;
        if let Some(old) = self.starter.take() {
            let _ = old.join();
        }
        let path = self.hook32.clone();
        let tid = self.shell_tid;
        self.starter = Some(std::thread::spawn(move || starter(&path, tid)));
        self.state = State::Starting;
    }

    /// `WM_HOST_READY` chegou; `true` se o hospedeiro está pronto (rever as janelas).
    pub fn ready(&mut self, hwnd: HWND, pid: u32) -> bool {
        if let Some(old) = self.starter.take() {
            let _ = old.join();
        }
        if hwnd.is_invalid() {
            if self.starts >= MAX_STARTS {
                crate::log::line("botões Mac: o hospedeiro de 32 bits não iniciou; programas de 32 bits ficam sem os botões");
            }
            self.state = State::Off;
            return false;
        }
        self.state = State::Ready { hwnd, pid };
        true
    }

    /// Fim do shell: manda o hospedeiro sair (soltando os ganchos com `undo`, ou deixando
    /// que sumam com o processo, o que dá no mesmo para as janelas já tratadas).
    pub fn quit(mut self, undo: bool) {
        if let Some(old) = self.starter.take() {
            let _ = old.join();
            // O aviso de pronto pode ter ficado na fila.
            let mut msg = Default::default();
            unsafe {
                while PeekMessageW(&mut msg, None, WM_HOST_READY, WM_HOST_READY, PM_REMOVE).as_bool() {
                    let hwnd = HWND(msg.wParam.0 as *mut _);
                    if !hwnd.is_invalid() {
                        self.state = State::Ready { hwnd, pid: msg.lParam.0 as u32 };
                    }
                }
            }
        }
        if let State::Ready { hwnd, .. } = self.state {
            unsafe {
                let _ = PostMessageW(Some(hwnd), HOST_QUIT, WPARAM(undo as usize), LPARAM(0));
            }
        }
    }
}

/// Thread à parte: inicia o hospedeiro e avisa a thread do shell.
fn starter(hook32: &Path, shell_tid: u32) {
    let (hwnd, pid) = launch(hook32).unwrap_or_default();
    unsafe {
        let sent = PostThreadMessageW(shell_tid, WM_HOST_READY, WPARAM(hwnd.0 as usize), LPARAM(pid as isize));
        if sent.is_err() && !hwnd.is_invalid() {
            let _ = PostMessageW(Some(hwnd), HOST_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn launch(hook32: &Path) -> Option<(HWND, u32)> {
    unsafe {
        let mut buf = [0u16; 260];
        let n = GetSystemWow64DirectoryW(Some(&mut buf)) as usize;
        if n == 0 || n >= buf.len() {
            return None; // Windows sem a camada de 32 bits
        }
        let dir = PathBuf::from(OsString::from_wide(&buf[..n]));
        let exe = dir.join("rundll32.exe");
        let mut cmd = OsString::from("\"");
        cmd.push(&exe);
        cmd.push("\" \"");
        cmd.push(hook32);
        cmd.push(format!("\",{HOST_ENTRY} {}", GetCurrentProcessId()));
        let mut cmd: Vec<u16> = cmd.encode_wide().chain(Some(0)).collect();
        let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
        let dir_w: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        let si = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..Default::default() };
        let mut pi = PROCESS_INFORMATION::default();
        CreateProcessW(
            PCWSTR(exe_w.as_ptr()),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(0),
            None,
            PCWSTR(dir_w.as_ptr()),
            &si,
            &mut pi,
        )
        .ok()?;
        let _ = CloseHandle(pi.hThread);
        WaitForInputIdle(pi.hProcess, START_WAIT_MS);
        let found = find_window(pi.dwProcessId);
        if found.is_none() {
            // Não chegou ao laço de mensagens: não deixa um processo nosso perdido.
            let _ = TerminateProcess(pi.hProcess, 1);
        }
        let _ = CloseHandle(pi.hProcess);
        found.map(|h| (h, pi.dwProcessId))
    }
}

/// A janela do hospedeiro com este PID (pode haver a de um dock anterior saindo).
fn find_window(pid: u32) -> Option<HWND> {
    unsafe {
        let mut after: Option<HWND> = None;
        loop {
            let hwnd = FindWindowExW(Some(HWND_MESSAGE), after, PCWSTR(HOST_CLASS_W.as_ptr()), PCWSTR::null()).ok()?;
            let mut owner = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut owner));
            if owner == pid {
                return Some(hwnd);
            }
            after = Some(hwnd);
        }
    }
}
