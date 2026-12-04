//! Contrato entre o dock (o "shell") e as duas DLLs dos botões estilo Mac: nome da memória
//! compartilhada, layout dela, nomes exportados, mensagem de desfazer e propriedade de janela.
//!
//! Este arquivo é incluído (`#[path]`) pelos três crates. Só tipos de largura fixa: o layout
//! é o mesmo em 32 e 64 bits, porque o dock (64 bits) escreve e as DLLs de 32 bits leem.
//! Mudou o layout? Troque o nome da memória (sufixo `.v1`) e o `MAGIC`: a carregadora antiga
//! presa num programa aberto não pode ler um layout que não conhece.

#![allow(dead_code)]

/// Memória compartilhada (sessão do usuário: namespace `Local\`).
pub const MAP_NAME: &str = "Local\\ArcDockWin.MacButtons.v1\0";
/// Memória do ajudante de administrador (processos elevados). Criada por um processo
/// elevado, um programa comum não consegue escrever nela; e mesmo que alguém a crie antes, as
/// DLLs só carregam DLL da própria pasta (`same_dir`), que no modo administrador é protegida.
pub const MAP_NAME_ADMIN: &str = "Local\\ArcDockWin.MacButtons.Admin.v1\0";
/// Marca no nome dos arquivos das cópias do ajudante de administrador
/// (`macbuttons-loader64-admin-<hash>.dll`): a DLL sabe por ela qual memória ler.
pub const ADMIN_MARK: &str = "-admin-";
/// "AMB1".
pub const MAGIC: u32 = 0x3142_4D41;
/// Caminhos em UTF-16 com o zero final (MAX_PATH folgado).
pub const PATH_LEN: usize = 520;

#[repr(C)]
pub struct Shared {
    /// `size_of::<Shared>()`: confere a versão do layout.
    pub size: u32,
    pub magic: u32,
    /// Sobe a cada troca de caminhos; a carregadora recarrega quando muda. 0 = nada publicado.
    pub generation: u32,
    pub reserved: u32,
    /// DLL de verdade de 64 bits (vazio = recurso desligado).
    pub hook64: [u16; PATH_LEN],
    /// DLL de verdade de 32 bits (vazio = sem 32 bits).
    pub hook32: [u16; PATH_LEN],
    /// Carregadora de 32 bits (o hospedeiro de 32 bits instala os ganchos com ela).
    pub loader32: [u16; PATH_LEN],
}

pub const SIZE: u32 = core::mem::size_of::<Shared>() as u32;

/// Procedimento de gancho exportado pela carregadora (o módulo do `WH_GETMESSAGE`).
pub const LOADER_PROC: &[u8] = b"MacButtonsGetMsgProc\0";
/// Entrada exportada pela DLL de verdade, chamada pela carregadora a cada mensagem.
/// Assinatura: `extern "system" fn(code: i32, wparam: usize, lparam: isize)`.
pub const HOOK_ENTRY: &[u8] = b"MacButtonsOnMessage\0";

/// Mensagem registrada que desfaz tudo numa janela tratada (devolve 1).
pub const UNDO_MSG: &str = "ArcDockWin.MacButtons.Undo\0";
/// Mensagem registrada que pergunta à sobreposta qual círculo há no ponto da tela (`lparam`
/// como no `WM_NCHITTEST`). Devolve 0 (nenhum), 1 (fechar), 2 (minimizar) ou 3 (ampliar). O
/// dock usa para fotografar a janela antes de minimizar pela bolinha amarela.
pub const HIT_MSG: &str = "ArcDockWin.MacButtons.Hit\0";
/// Propriedade que marca uma janela tratada (o valor é o módulo da DLL que a tratou).
pub const PROP: &str = "ArcDockWin.MacButtons\0";
/// Classe da janela sobreposta com os botões.
pub const BAR_CLASS: &str = "ArcDockWin.MacButtons.Bar\0";

/// Hospedeiro de 32 bits: janela só de mensagens, com classe e título fixos.
pub const HOST_CLASS: &str = "ArcDockWin.MacButtons.Host32\0";
/// Pedido ao hospedeiro: `wParam` = ID da thread, `lParam` = HWND. Devolve 0 ou o erro do Windows.
pub const HOST_HOOK: u32 = 0x8000 + 0x4D1; // WM_APP + n
/// Pedido ao hospedeiro: desfazer (`wParam` = 1) ou não (0) e sair.
pub const HOST_QUIT: u32 = 0x8000 + 0x4D2;
/// Entrada exportada pela DLL de 32 bits para o `rundll32.exe`.
pub const HOST_ENTRY: &str = "MacButtonsHost";

/// Texto ASCII com o zero final em UTF-16, em tempo de compilação.
pub const fn wide<const N: usize>(s: &str) -> [u16; N] {
    let b = s.as_bytes();
    let mut out = [0u16; N];
    let mut i = 0;
    while i < b.len() && i < N {
        out[i] = b[i] as u16;
        i += 1;
    }
    out
}

pub const MAP_NAME_W: [u16; MAP_NAME.len()] = wide(MAP_NAME);
pub const MAP_NAME_ADMIN_W: [u16; MAP_NAME_ADMIN.len()] = wide(MAP_NAME_ADMIN);

/// Até o primeiro zero (ou o fim).
fn until_nul(p: &[u16]) -> &[u16] {
    let mut n = 0;
    while n < p.len() && p[n] != 0 {
        n += 1;
    }
    &p[..n]
}

fn lower_ascii(c: u16) -> u16 {
    if c >= b'A' as u16 && c <= b'Z' as u16 { c + 32 } else { c }
}

/// O nome do arquivo (depois da última `\`) tem a marca do ajudante de administrador?
pub fn is_admin_path(path: &[u16]) -> bool {
    let p = until_nul(path);
    let mut start = 0;
    let mut i = 0;
    while i < p.len() {
        if p[i] == b'\\' as u16 || p[i] == b'/' as u16 {
            start = i + 1;
        }
        i += 1;
    }
    let name = &p[start..];
    let mark = ADMIN_MARK.as_bytes();
    if name.len() < mark.len() {
        return false;
    }
    let mut at = 0;
    while at + mark.len() <= name.len() {
        let mut k = 0;
        while k < mark.len() && lower_ascii(name[at + k]) == mark[k] as u16 {
            k += 1;
        }
        if k == mark.len() {
            return true;
        }
        at += 1;
    }
    false
}

/// `other` está direto na mesma pasta que `own` (sem subpasta, sem `..`, sem outra unidade)?
/// Os dois são caminhos completos; maiúsculas e minúsculas ASCII contam igual.
pub fn same_dir(own: &[u16], other: &[u16]) -> bool {
    let (a, b) = (until_nul(own), until_nul(other));
    let sep = |c: u16| c == b'\\' as u16 || c == b'/' as u16;
    let mut dir = None;
    let mut i = 0;
    while i < a.len() {
        if sep(a[i]) {
            dir = Some(i);
        }
        i += 1;
    }
    let Some(d) = dir else { return false };
    if b.len() <= d + 1 || !sep(b[d]) {
        return false;
    }
    let mut i = 0;
    while i < d {
        if lower_ascii(a[i]) != lower_ascii(b[i]) {
            return false;
        }
        i += 1;
    }
    let mut i = d + 1;
    while i < b.len() {
        if sep(b[i]) || b[i] == b':' as u16 {
            return false;
        }
        i += 1;
    }
    true
}
pub const UNDO_MSG_W: [u16; UNDO_MSG.len()] = wide(UNDO_MSG);
pub const PROP_W: [u16; PROP.len()] = wide(PROP);
pub const HIT_MSG_W: [u16; HIT_MSG.len()] = wide(HIT_MSG);
pub const BAR_CLASS_W: [u16; BAR_CLASS.len()] = wide(BAR_CLASS);
pub const HOST_CLASS_W: [u16; HOST_CLASS.len()] = wide(HOST_CLASS);
