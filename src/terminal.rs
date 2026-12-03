//! Perfil "Terminal" no Windows Terminal, com o visual do Terminal do macOS: fonte
//! monoespaçada menor, margem interna, cursor em bloco, sem a mensagem de abertura do
//! PowerShell e cores claras ou escuras que seguem o tema do Windows.
//!
//! O perfil entra por um fragmento do Windows Terminal (um JSON em
//! `%LOCALAPPDATA%\Microsoft\Windows Terminal\Fragments\ArcDockWin`), que é o jeito previsto
//! para um app acrescentar perfis sem reescrever as configurações do usuário. Ligada, a opção
//! também faz desse perfil o padrão do Windows Terminal; o padrão anterior fica guardado e
//! volta quando a opção é desligada, junto com a remoção do fragmento.
//!
//! O Windows Terminal só lê fragmentos ao abrir: a mudança vale na próxima janela dele.

use std::path::PathBuf;

use crate::config;

/// GUID fixo do perfil, para o Windows Terminal reconhecer o mesmo perfil entre versões.
const GUID: &str = "{7b5ae779-c216-45ce-8b21-3f0934d45b76}";
const NAME: &str = "Terminal";
const LIGHT: &str = "ArcDockWin Claro";
const DARK: &str = "ArcDockWin Escuro";

fn local_appdata() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

/// O Windows Terminal está instalado (o atalho de execução `wt.exe` existe).
pub fn installed() -> bool {
    local_appdata().is_some_and(|d| d.join(r"Microsoft\WindowsApps\wt.exe").exists())
}

fn fragment_dir() -> Option<PathBuf> {
    local_appdata().map(|d| d.join(r"Microsoft\Windows Terminal\Fragments\ArcDockWin"))
}

/// settings.json do Windows Terminal: versão da loja, Preview ou sem pacote, o que existir.
fn settings_json() -> Option<PathBuf> {
    let d = local_appdata()?;
    [
        r"Packages\Microsoft.WindowsTerminal_8wekyb3d8bbwe\LocalState\settings.json",
        r"Packages\Microsoft.WindowsTerminalPreview_8wekyb3d8bbwe\LocalState\settings.json",
        r"Microsoft\Windows Terminal\settings.json",
    ]
    .iter()
    .map(|p| d.join(p))
    .find(|p| p.exists())
}

/// PowerShell 7 se estiver instalado; senão, o Windows PowerShell que vem com o Windows.
fn shell() -> String {
    let pwsh = std::env::var_os("ProgramFiles")
        .map(|p| PathBuf::from(p).join(r"PowerShell\7\pwsh.exe"))
        .filter(|p| p.exists());
    match pwsh {
        Some(p) => format!("{} -NoLogo", p.display()),
        None => r"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe -NoLogo".into(),
    }
}

/// Esquema de cores no formato do Windows Terminal. `c` traz as 16 cores ANSI na ordem
/// preto, vermelho, verde, amarelo, azul, roxo, ciano, branco e as mesmas em versão clara.
fn scheme(name: &str, bg: &str, fg: &str, cursor: &str, sel: &str, c: [&str; 16]) -> String {
    const KEYS: [&str; 16] = [
        "black", "red", "green", "yellow", "blue", "purple", "cyan", "white", "brightBlack", "brightRed",
        "brightGreen", "brightYellow", "brightBlue", "brightPurple", "brightCyan", "brightWhite",
    ];
    let colors: Vec<String> = KEYS.iter().zip(c).map(|(k, v)| format!("      \"{k}\": \"{v}\"")).collect();
    format!(
        "    {{\n      \"name\": \"{name}\",\n      \"background\": \"{bg}\",\n      \"foreground\": \"{fg}\",\n      \
         \"cursorColor\": \"{cursor}\",\n      \"selectionBackground\": \"{sel}\",\n{}\n    }}",
        colors.join(",\n")
    )
}

fn fragment() -> String {
    let light = scheme(
        LIGHT,
        "#FFFFFF",
        "#1D1D1F",
        "#7F7F7F",
        "#B3D7FF",
        [
            "#1D1D1F", "#C4302B", "#2E8B3A", "#9A7B00", "#1F5FCC", "#8E3FB0", "#1A8A99", "#BFBFBF", "#6E6E73",
            "#E0443E", "#3DA84B", "#B89400", "#2F74E6", "#A552C8", "#22A3B5", "#F5F5F7",
        ],
    );
    let dark = scheme(
        DARK,
        "#1E1E1E",
        "#E6E6E6",
        "#A6A6A6",
        "#3A5A8C",
        [
            "#3A3A3A", "#E5534B", "#5BBF6A", "#D9B44A", "#4C8CEB", "#B072D1", "#45B5C4", "#D0D0D0", "#6E6E6E",
            "#FF6B63", "#77D982", "#F2CF63", "#6FA8FF", "#C990E8", "#62D0DE", "#FFFFFF",
        ],
    );
    // Barras invertidas do caminho do shell precisam de escape no JSON.
    let cmd = shell().replace('\\', "\\\\");
    format!(
        r#"{{
  "profiles": [
    {{
      "guid": "{GUID}",
      "name": "{NAME}",
      "commandline": "{cmd}",
      "startingDirectory": "%USERPROFILE%",
      "colorScheme": {{ "light": "{LIGHT}", "dark": "{DARK}" }},
      "font": {{ "face": "Cascadia Mono", "size": 11 }},
      "padding": "10, 8",
      "cursorShape": "filledBox",
      "antialiasingMode": "grayscale",
      "hidden": false
    }}
  ],
  "schemes": [
{light},
{dark}
  ]
}}
"#
    )
}

/// Faixa do valor de `"defaultProfile"` (o GUID entre aspas) no texto do settings.json.
fn default_span(text: &str) -> Option<(usize, usize)> {
    let key = text.find("\"defaultProfile\"")? + "\"defaultProfile\"".len();
    let open = key + text[key..].find('"')? + 1;
    let close = open + text[open..].find('"')?;
    // Só um GUID: se o valor não for desse jeito, não mexe.
    text[open..close].starts_with('{').then_some((open, close))
}

/// Troca o perfil padrão do Windows Terminal e devolve o que estava antes.
fn set_default(guid: &str) -> Option<String> {
    let path = settings_json()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let (a, b) = default_span(&text)?;
    let old = text[a..b].to_string();
    if !old.eq_ignore_ascii_case(guid) {
        let new = format!("{}{guid}{}", &text[..a], &text[b..]);
        std::fs::write(&path, new).ok()?;
    }
    Some(old)
}

fn current_default() -> Option<String> {
    let text = std::fs::read_to_string(settings_json()?).ok()?;
    let (a, b) = default_span(&text)?;
    Some(text[a..b].to_string())
}

/// Liga: grava o fragmento e faz dele o perfil padrão (guardando o anterior).
/// Desliga: apaga o fragmento e devolve o padrão anterior, se o nosso ainda for o padrão.
pub fn apply() {
    let Some(dir) = fragment_dir() else { return };
    if config::terminal_profile() && installed() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("terminal.json"), fragment());
        if let Some(old) = set_default(GUID)
            && !old.eq_ignore_ascii_case(GUID)
        {
            config::set_terminal_prev_default(&old);
        }
    } else {
        let _ = std::fs::remove_dir_all(&dir);
        let prev = config::terminal_prev_default();
        if !prev.is_empty() && current_default().is_some_and(|g| g.eq_ignore_ascii_case(GUID)) {
            set_default(&prev);
        }
    }
}
