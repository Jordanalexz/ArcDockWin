//! As DLLs em disco e a memória compartilhada com elas.
//!
//! As DLLs vêm embutidas no .exe (o `build.rs` compila os crates de `macbuttons/`). Ao ligar
//! a opção, são gravadas em `%LOCALAPPDATA%\ArcDockWin\macbuttons\` com um nome derivado do
//! conteúdo: o mesmo binário gera sempre o mesmo arquivo (a carregadora ocupa sempre o mesmo
//! lugar na tabela de DLLs de gancho do Windows) e uma versão diferente nunca reaproveita o
//! caminho de outra (um programa com a antiga presa receberia o endereço da nova). Cópias
//! velhas são apagadas; as que ainda estão presas em programas abertos o Windows não deixa
//! apagar, e ficam para a próxima vez.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE, UnmapViewOfFile,
};
use windows::core::PCWSTR;

use super::shared::{ADMIN_MARK, MAGIC, MAP_NAME_ADMIN_W, MAP_NAME_W, PATH_LEN, SIZE, Shared};

const LOADER64: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/macbuttons/loader64.dll"));
const HOOK64: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/macbuttons/hook64.dll"));
const LOADER32: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/macbuttons/loader32.dll"));
const HOOK32: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/macbuttons/hook32.dll"));

/// Caminhos das DLLs gravadas.
pub struct Dlls {
    pub loader64: PathBuf,
    pub hook64: PathBuf,
    /// Carregadora de 32 bits (só o hospedeiro a carrega) e DLL de 32 bits (que também é o
    /// hospedeiro, rodando no `rundll32` de 32 bits).
    pub loader32: PathBuf,
    pub hook32: PathBuf,
}

/// No ajudante de administrador, a pasta protegida em `%ProgramFiles%`.
pub fn dir() -> PathBuf {
    if super::admin::is_admin() {
        return super::admin::dll_dir();
    }
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    base.join("ArcDockWin").join("macbuttons")
}

/// FNV-1a de 64 bits: basta para distinguir versões (não é segurança).
fn hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3))
}

fn write_copy(dir: &Path, prefix: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    // As cópias do ajudante levam a marca no nome: é por ela que as DLLs sabem qual memória ler.
    let mark = if super::admin::is_admin() { ADMIN_MARK.trim_end_matches('-') } else { "" };
    let path = dir.join(format!("{prefix}{mark}-{:016x}.dll", hash(bytes)));
    if std::fs::read(&path).is_ok_and(|old| old == bytes) {
        return Ok(path);
    }
    std::fs::write(&path, bytes)?;
    Ok(path)
}

/// Grava as DLLs (se ainda não estão lá) e apaga as cópias velhas que não estão em uso.
pub fn prepare() -> std::io::Result<Dlls> {
    let dir = dir();
    std::fs::create_dir_all(&dir)?;
    let dlls = Dlls {
        loader64: write_copy(&dir, "macbuttons-loader64", LOADER64)?,
        hook64: write_copy(&dir, "macbuttons-hook64", HOOK64)?,
        loader32: write_copy(&dir, "macbuttons-loader32", LOADER32)?,
        hook32: write_copy(&dir, "macbuttons-hook32", HOOK32)?,
    };
    let keep = [&dlls.loader64, &dlls.hook64, &dlls.loader32, &dlls.hook32];
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_lowercase();
            if name.starts_with("macbuttons-") && name.ends_with(".dll") && !keep.contains(&&p) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    Ok(dlls)
}

/// Memória compartilhada `Local\` lida pelas carregadoras e pelas DLLs.
pub struct SharedMap {
    handle: HANDLE,
    view: *mut Shared,
}

impl SharedMap {
    pub fn create() -> Option<SharedMap> {
        unsafe {
            let name = if super::admin::is_admin() { MAP_NAME_ADMIN_W.as_ptr() } else { MAP_NAME_W.as_ptr() };
            let handle = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, SIZE, PCWSTR(name)).ok()?;
            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, SIZE as usize).Value as *mut Shared;
            if view.is_null() {
                let _ = CloseHandle(handle);
                return None;
            }
            // Pode já existir (carregadoras de uma sessão anterior do dock a mantêm aberta):
            // tamanho e marca são reescritos iguais, a geração continua de onde estava.
            (*view).size = SIZE;
            (*view).magic = MAGIC;
            Some(SharedMap { handle, view })
        }
    }

    fn generation(&self) -> &AtomicU32 {
        // SAFETY: u32 alinhado na memória mapeada; AtomicU32 tem o mesmo layout.
        unsafe { &*(std::ptr::addr_of_mut!((*self.view).generation) as *const AtomicU32) }
    }

    /// Publica os caminhos (vazio = desligado) e sobe a geração depois de tudo escrito.
    pub fn publish(&self, dlls: Option<&Dlls>) {
        unsafe {
            write_path(std::ptr::addr_of_mut!((*self.view).hook64), dlls.map(|d| d.hook64.as_path()));
            write_path(std::ptr::addr_of_mut!((*self.view).hook32), dlls.map(|d| d.hook32.as_path()));
            write_path(std::ptr::addr_of_mut!((*self.view).loader32), dlls.map(|d| d.loader32.as_path()));
        }
        std::sync::atomic::fence(Ordering::SeqCst);
        let g = self.generation();
        let next = match g.load(Ordering::Acquire).wrapping_add(1) {
            0 => 1,
            n => n,
        };
        g.store(next, Ordering::Release);
    }
}

unsafe fn write_path(field: *mut [u16; PATH_LEN], path: Option<&Path>) {
    let mut buf = [0u16; PATH_LEN];
    if let Some(p) = path {
        let w: Vec<u16> = p.as_os_str().encode_wide().collect();
        if w.len() < PATH_LEN {
            buf[..w.len()].copy_from_slice(&w);
        }
    }
    unsafe { std::ptr::write_volatile(field, buf) };
}

impl Drop for SharedMap {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view.cast() });
            let _ = CloseHandle(self.handle);
        }
    }
}
