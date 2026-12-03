//! Sem CRT (a entrada é a nossa `_DllMainCRTStartup`; `memcpy` e afins estão em `mem.rs`) e
//! com o carimbo de data do PE substituído por um hash do conteúdo (`/Brepro`).

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-cdylib-link-arg=/NODEFAULTLIB");
    println!("cargo:rustc-cdylib-link-arg=/Brepro");
    // A entrada sem CRT fica exportada (o rustc exporta todo `no_mangle`); é inofensivo.
    println!("cargo:rustc-cdylib-link-arg=/IGNORE:4216");
}
