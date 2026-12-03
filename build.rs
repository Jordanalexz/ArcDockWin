//! Embute o ícone do app (assets/arcdockwin.ico) no .exe: barra de título, Alt+Tab, dock e
//! Explorer usam ele.
//!
//! Também compila as DLLs dos botões estilo Mac (crates próprios em `macbuttons/`, fora do
//! workspace deste) para o `src/macbuttons` embutir com `include_bytes!`. O executável
//! continua sendo um só.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/arcdockwin.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    embed_resource::compile("assets/app.rc", embed_resource::NONE).manifest_optional().unwrap();
    macbuttons();
}

/// Crates das DLLs e o nome do arquivo que cada um gera.
const DLL_CRATES: [(&str, &str); 2] = [("loader", "arcdock_mb_loader"), ("hook", "arcdock_mb_hook")];
/// Alvos e o sufixo do arquivo copiado para `OUT_DIR/macbuttons`. O de 32 bits atende os
/// programas de 32 bits (precisa de `rustup target add i686-pc-windows-msvc`).
const DLL_TARGETS: [(&str, &str); 2] = [("x86_64-pc-windows-msvc", "64"), ("i686-pc-windows-msvc", "32")];

fn macbuttons() {
    println!("cargo:rerun-if-changed=macbuttons/shared.rs");
    for (dir, _) in DLL_CRATES {
        for f in ["Cargo.toml", "Cargo.lock", "build.rs", "src"] {
            println!("cargo:rerun-if-changed=macbuttons/{dir}/{f}");
        }
    }
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let dest = out.join("macbuttons");
    // Pasta de compilação separada: o cargo de fora segura a trava da pasta dele.
    let target_dir = dest.join("target");
    std::fs::create_dir_all(&dest).expect("pasta das DLLs");
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    for (dir, name) in DLL_CRATES {
        for (target, bits) in DLL_TARGETS {
            let manifest = root.join("macbuttons").join(dir).join("Cargo.toml");
            build_dll(&cargo, &manifest, target, &target_dir);
            let built = target_dir.join(target).join("release").join(format!("{name}.dll"));
            let copy = dest.join(format!("{dir}{bits}.dll"));
            std::fs::copy(&built, &copy).unwrap_or_else(|e| panic!("copiar {}: {e}", built.display()));
        }
    }
}

fn build_dll(cargo: &std::ffi::OsStr, manifest: &Path, target: &str, target_dir: &Path) {
    let output = Command::new(cargo)
        .args(["build", "--release", "--locked", "--offline", "--target", target])
        .arg("--manifest-path")
        .arg(manifest)
        .arg("--target-dir")
        .arg(target_dir)
        // As flags do crate principal (e de quem chamou o cargo) não valem para as DLLs.
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_BUILD_RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET")
        .output()
        .unwrap_or_else(|e| panic!("rodar o cargo para {}: {e}", manifest.display()));
    if !output.status.success() {
        panic!(
            "falhou a compilação de {} ({target}):\n{}",
            manifest.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
