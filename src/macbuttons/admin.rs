//! Botões estilo Mac nos programas abertos como administrador.
//!
//! O Windows não deixa um processo comum (o dock) mexer em processos elevados (UIPI): nem
//! gancho, nem mensagem. Quem cuida deles é um ajudante: o mesmo `arcdockwin.exe`, copiado
//! para `%ProgramFiles%\ArcDockWin` e iniciado elevado por uma tarefa agendada ("executar com
//! privilégios mais altos"), que o dock dispara sem pedir o UAC de novo.
//!
//! - **Instalar** (`--macbuttons-admin-install`, com UAC, uma vez, ao ligar a opção): copia o
//!   .exe e cria a tarefa, sem gatilho (só roda quando o dock pede).
//! - **Ajudante** (`--macbuttons-admin`): roda o mesmo shell do dock, mas só para processos
//!   elevados, com as DLLs em `%ProgramFiles%\ArcDockWin\macbuttons` e uma memória
//!   compartilhada própria. Sai junto com o dock (sem desfazer) ou quando a opção é desligada
//!   (desfazendo nas janelas elevadas).
//!
//! Segurança: tudo o que roda elevado vem de uma pasta que só administrador altera. As
//! carregadoras só carregam a DLL que estiver na mesma pasta delas; assim, nem uma memória
//! compartilhada forjada por um programa comum faz um processo elevado carregar outra DLL.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowThreadProcessId, SW_HIDE};
use windows::core::{PCWSTR, w};

/// Tarefa agendada que inicia o ajudante elevado.
const TASK: &str = "ArcDockWin\\BotoesMacAdmin";
const ARG_HELPER: &str = "--macbuttons-admin";
const ARG_INSTALL: &str = "--macbuttons-admin-install";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Intervalo das conferências do ajudante (dock vivo, opção ligada).
const POLL_MS: u32 = 2000;

/// Este processo é o ajudante de administrador.
static ADMIN: AtomicBool = AtomicBool::new(false);

pub fn is_admin() -> bool {
    ADMIN.load(Ordering::Relaxed)
}

/// `%ProgramFiles%\ArcDockWin` (o de 64 bits).
fn program_dir() -> PathBuf {
    let base = std::env::var_os("ProgramW6432")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Program Files"));
    base.join("ArcDockWin")
}

/// Pasta das DLLs do ajudante.
pub fn dll_dir() -> PathBuf {
    program_dir().join("macbuttons")
}

fn helper_exe() -> PathBuf {
    program_dir().join("arcdockwin.exe")
}

/// Trata as linhas de comando do ajudante; `true` se este processo era um deles (e já acabou).
pub fn run_if_requested() -> bool {
    match std::env::args().nth(1).as_deref() {
        Some(ARG_HELPER) => {
            helper();
            true
        }
        Some(ARG_INSTALL) => std::process::exit(install()),
        _ => false,
    }
}

fn self_elevated() -> bool {
    unsafe { super::filter::elevated(GetCurrentProcess()) }.unwrap_or(false)
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// Processo do dock (a janela principal dele), se estiver aberto.
fn dock_pid() -> Option<u32> {
    unsafe {
        let hwnd = FindWindowW(w!("ArcDockWin"), PCWSTR::null()).ok()?;
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        (pid != 0).then_some(pid)
    }
}

/// Lê de novo as opções no arquivo (o ajudante não usa o cache de `config`, que é de quando
/// ele abriu). `None` se não deu para ler.
fn wanted() -> Option<bool> {
    let text = std::fs::read_to_string(crate::apps::config_path().with_file_name("settings.txt")).ok()?;
    let on = |key: &str| text.lines().filter_map(|l| l.split_once('=')).any(|(k, v)| k.trim() == key && v.trim() == "1");
    Some(on("mac_buttons") && on("mac_buttons_admin"))
}

fn helper() {
    // Só elevado e só da pasta protegida: senão este processo não tem o que fazer aqui.
    if !self_elevated() || !std::env::current_exe().is_ok_and(|p| same_path(&p, &helper_exe())) {
        return;
    }
    unsafe {
        let Ok(_single) = CreateMutexW(None, true, w!("Local\\ArcDockWin.MacButtons.AdminHelper")) else { return };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }
        // O dock pede a tarefa logo ao abrir: espera a janela dele aparecer.
        let mut dock = HANDLE::default();
        for _ in 0..30 {
            if let Some(pid) = dock_pid()
                && let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            {
                dock = h;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        if dock.is_invalid() {
            return;
        }
        // Dock elevado já cuida dos elevados: duas cópias brigariam pelas mesmas janelas.
        if super::filter::elevated(dock).unwrap_or(true) || wanted() != Some(true) {
            let _ = CloseHandle(dock);
            return;
        }
        ADMIN.store(true, Ordering::Relaxed);
        crate::log::line("botões Mac: ajudante de administrador iniciado");
        super::start();
        // Opção desligada só depois de duas leituras seguidas (o dock pode estar no meio de
        // gravar o arquivo).
        let mut off = 0;
        let undo = loop {
            let r = WaitForSingleObject(dock, POLL_MS);
            if r == WAIT_OBJECT_0 {
                break false;
            }
            if r != WAIT_TIMEOUT {
                break false;
            }
            off = if wanted() == Some(false) { off + 1 } else { 0 };
            if off >= 2 {
                break true;
            }
        };
        super::stop(undo);
        let _ = CloseHandle(dock);
        crate::log::line("botões Mac: ajudante de administrador saiu");
    }
}

/// Instalação, já elevado: copia o .exe para a pasta protegida e cria a tarefa. Devolve o
/// código de saída (0 = deu certo).
fn install() -> i32 {
    if !self_elevated() {
        return 5;
    }
    let dir = program_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return 3;
    }
    let target = helper_exe();
    let Ok(me) = std::env::current_exe() else { return 2 };
    if !same_path(&me, &target) && std::fs::copy(&me, &target).is_err() {
        // Ajudante antigo rodando: o .exe dele está preso, mas pode mudar de nome.
        let old = dir.join("arcdockwin.old.exe");
        let _ = std::fs::remove_file(&old);
        if std::fs::rename(&target, &old).is_err() || std::fs::copy(&me, &target).is_err() {
            return 4;
        }
    }
    // O XML fica na pasta protegida (no %TEMP% outro programa poderia trocá-lo antes de o
    // schtasks ler).
    let xml_path = dir.join("tarefa-botoes-mac.xml");
    let xml = task_xml(&target);
    let mut bytes = vec![0xFF, 0xFE];
    for u in xml.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    if std::fs::write(&xml_path, bytes).is_err() {
        return 3;
    }
    let code = std::process::Command::new("schtasks.exe")
        .args(["/Create", "/TN", TASK, "/XML"])
        .arg(&xml_path)
        .arg("/F")
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .ok()
        .and_then(|s| s.code())
        .unwrap_or(1);
    let _ = std::fs::remove_file(&xml_path);
    code
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn task_xml(exe: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>ArcDockWin: botões estilo Mac nos programas abertos como administrador. Iniciada pelo dock.</Description>
  </RegistrationInfo>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>false</StartWhenAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{}</Command>
      <Arguments>{ARG_HELPER}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        xml_escape(&exe.to_string_lossy())
    )
}

/// Ligar a opção: instala com UAC (bloqueia até o usuário responder). `true` se instalou.
pub fn enable() -> bool {
    unsafe {
        let Ok(me) = std::env::current_exe() else { return false };
        let file: Vec<u16> = me.as_os_str().encode_wide().chain(Some(0)).collect();
        let params: Vec<u16> = ARG_INSTALL.encode_utf16().chain(Some(0)).collect();
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: w!("runas"),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        // Recusou o UAC ou não deu para iniciar.
        if ShellExecuteExW(&mut info).is_err() || info.hProcess.is_invalid() {
            return false;
        }
        let waited = WaitForSingleObject(info.hProcess, 120_000);
        let mut code = 1u32;
        let ok = waited == WAIT_OBJECT_0 && GetExitCodeProcess(info.hProcess, &mut code).is_ok() && code == 0;
        let _ = CloseHandle(info.hProcess);
        if !ok {
            crate::log::line(&format!("botões Mac: instalação do ajudante de administrador falhou (código {code})"));
        }
        ok
    }
}

/// Com a opção ligada, pede à tarefa para iniciar o ajudante (fora da thread de quem chama).
/// Se ele já estiver rodando, a tarefa ignora o pedido.
pub fn launch() {
    if !crate::config::mac_buttons_admin() || self_elevated() {
        return;
    }
    std::thread::spawn(|| {
        if outdated() {
            crate::log::line(
                "botões Mac: o ajudante de administrador é de outra versão do dock; \
                 desligue e ligue a opção para atualizar",
            );
        }
        let _ = std::process::Command::new("schtasks.exe")
            .args(["/Run", "/TN", TASK])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    });
}

/// A cópia em `%ProgramFiles%` é diferente deste .exe?
fn outdated() -> bool {
    let Ok(me) = std::env::current_exe() else { return false };
    match (std::fs::read(&me), std::fs::read(helper_exe())) {
        (Ok(a), Ok(b)) => a != b,
        _ => true,
    }
}
