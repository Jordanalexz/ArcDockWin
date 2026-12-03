//! Opções da janela de Configurações: `%APPDATA%\ArcDockWin\settings.txt` com linhas
//! `chave=valor`, lido uma vez e guardado em memória. Sem o arquivo (ou sem a chave), vale o
//! padrão, que é o comportamento de antes das Configurações.

use std::collections::HashMap;
use std::sync::Mutex;

static CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn path() -> std::path::PathBuf {
    crate::apps::config_path().with_file_name("settings.txt")
}

fn get(key: &str) -> Option<String> {
    let mut cache = CACHE.lock().ok()?;
    let map = cache.get_or_insert_with(|| {
        std::fs::read_to_string(path())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
            .collect()
    });
    map.get(key).cloned()
}

/// Esquece o que foi lido: a próxima consulta relê o arquivo. Para o processo do Finder, que
/// vê as opções mudarem nas Configurações do dock (outro processo).
pub fn reload() {
    if let Ok(mut cache) = CACHE.lock() {
        *cache = None;
    }
}

fn set(key: &str, value: String) {
    get(key); // carrega o arquivo antes de mexer
    let Ok(mut cache) = CACHE.lock() else { return };
    let Some(map) = cache.as_mut() else { return };
    map.insert(key.to_string(), value);
    let mut lines: Vec<String> = map.iter().map(|(k, v)| format!("{k}={v}")).collect();
    lines.sort();
    let p = path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(p, lines.join("\n") + "\n");
}

/// Ação de um canto ativo (`hotcorners.rs`); vazio = nada.
pub fn corner_action(corner: &str) -> String {
    get(&format!("corner_{corner}")).unwrap_or_default()
}

pub fn set_corner_action(corner: &str, action: &str) {
    set(&format!("corner_{corner}"), action.to_string());
}

fn flag(key: &str) -> bool {
    get(key).is_none_or(|v| v != "0")
}

fn set_flag(key: &str, on: bool) {
    set(key, (on as u8).to_string());
}

fn number(key: &str, default: f32, min: f32, max: f32) -> f32 {
    get(key).and_then(|v| v.parse().ok()).unwrap_or(default).clamp(min, max)
}

/// Plano de fundo animado: chave do estilo (veja `wallpaper::STYLES`); `None` = desligado (padrão).
pub fn wallpaper() -> Option<String> {
    get("wallpaper").filter(|v| !v.is_empty() && v != "off")
}

pub fn set_wallpaper(style: Option<&str>) {
    if let Some(s) = style {
        set("wallpaper_last", s.to_string());
    }
    set("wallpaper", style.unwrap_or("off").to_string());
}

/// Último estilo ligado (o círculo do cartão religa nele).
pub fn wallpaper_last() -> Option<String> {
    get("wallpaper_last")
}

/// Plano de fundo segue o horário (claro de dia, dourado no nascer e pôr do sol, escuro à noite);
/// desligado, segue o tema claro/escuro do Windows. Padrão: ligado.
pub fn wallpaper_dynamic() -> bool {
    flag("wallpaper_dynamic")
}

pub fn set_wallpaper_dynamic(on: bool) {
    set_flag("wallpaper_dynamic", on);
}

/// Pausa o plano de fundo animado fora da tomada (padrão: ligado).
pub fn wallpaper_battery_pause() -> bool {
    flag("wallpaper_battery_pause")
}

pub fn set_wallpaper_battery_pause(on: bool) {
    set_flag("wallpaper_battery_pause", on);
}

/// Tamanho dos ícones do dock (px antes da escala do monitor): 32 a 72, padrão 48.
pub fn icon_size() -> f32 {
    number("icon_size", 48.0, 32.0, 72.0).round()
}

pub fn set_icon_size(px: f32) {
    set("icon_size", px.round().to_string());
}

/// Aparência do dock (px antes da escala; transparência em %). Padrões: o visual clássico
/// do dock, com ícones de 48 px.
pub fn dock_radius() -> f32 {
    number("dock_radius", 20.0, 0.0, 40.0).round()
}

pub fn set_dock_radius(px: f32) {
    set("dock_radius", px.round().to_string());
}

/// Opacidade da tinta do vidro: 0 (só o desfoque) a 100 (sólido).
pub fn dock_opacity() -> f32 {
    number("dock_opacity", 45.0, 0.0, 100.0).round()
}

pub fn set_dock_opacity(pct: f32) {
    set("dock_opacity", pct.round().to_string());
}

/// Espaço entre os ícones e a borda do dock (em cima e embaixo; nas pontas é 1,5×).
pub fn dock_padding() -> f32 {
    number("dock_padding", 8.0, 2.0, 24.0).round()
}

pub fn set_dock_padding(px: f32) {
    set("dock_padding", px.round().to_string());
}

/// Espaço entre um ícone e outro.
pub fn icon_gap() -> f32 {
    number("icon_gap", 9.0, 0.0, 24.0).round()
}

pub fn set_icon_gap(px: f32) {
    set("icon_gap", px.round().to_string());
}

/// Distância do dock até a borda de baixo da tela.
pub fn dock_margin() -> f32 {
    number("dock_margin", 6.0, 0.0, 32.0).round()
}

pub fn set_dock_margin(px: f32) {
    set("dock_margin", px.round().to_string());
}

/// Folga entre as janelas maximizadas e o dock no modo barra de tarefas (px, 0 a 24).
pub fn dock_max_gap() -> f32 {
    get("dock_max_gap").and_then(|v| v.parse().ok()).unwrap_or(0.0)
}

pub fn set_dock_max_gap(px: f32) {
    set("dock_max_gap", px.round().to_string());
}

/// Cor do vidro do dock: "auto" (tema do Windows), "light", "dark" ou "accent".
pub fn dock_glass() -> String {
    get("dock_glass").unwrap_or_else(|| "auto".into())
}

pub fn set_dock_glass(key: &str) {
    set("dock_glass", key.into());
}

/// Indicador de app aberto: "dot" (ponto) ou "line" (traço de ~1/3 do ícone).
pub fn dock_indicator() -> String {
    get("dock_indicator").unwrap_or_else(|| "dot".into())
}

pub fn set_dock_indicator(key: &str) {
    set("dock_indicator", key.into());
}

/// Os fixados da barra de tarefas do Windows já foram trazidos para o dock (uma vez só).
pub fn pins_imported() -> bool {
    get("pins_imported").is_some_and(|v| v == "1")
}

pub fn set_pins_imported() {
    set_flag("pins_imported", true);
}

/// Diálogos Abrir/Salvar dos apps no Finder (finder/dialogs.rs). Desligado por padrão: mexe
/// nos diálogos de todos os apps.
pub fn finder_dialogs() -> bool {
    get("finder_dialogs").is_some_and(|v| v == "1")
}

pub fn set_finder_dialogs(on: bool) {
    set_flag("finder_dialogs", on);
}

/// Pastas abertas de fora (Win+E, dock, Explorador) viram aba na janela do Finder já aberta, em
/// vez de janela nova. Ligado por padrão, como no Finder do Mac.
pub fn finder_tabs() -> bool {
    flag("finder_tabs")
}

pub fn set_finder_tabs(on: bool) {
    set_flag("finder_tabs", on);
}

/// O Finder já foi posto no dock uma vez (se o usuário tirar, não volta).
pub fn finder_pinned() -> bool {
    get("finder_pinned").is_some_and(|v| v == "1")
}

pub fn set_finder_pinned() {
    set_flag("finder_pinned", true);
}

/// Pastas (Win+E e janelas novas do Explorador) abrem no Finder. Desligado por padrão.
pub fn finder_folders() -> bool {
    get("finder_folders").is_some_and(|v| v == "1")
}

pub fn set_finder_folders(on: bool) {
    set_flag("finder_folders", on);
}

/// Ampliação ao passar o mouse.
pub fn magnify() -> bool {
    flag("magnify")
}

pub fn set_magnify(on: bool) {
    set_flag("magnify", on);
}

/// Tamanho da ampliação: 1,1× a 2,0×, padrão 1,35×.
pub fn magnify_scale() -> f32 {
    number("magnify_scale", 1.35, 1.1, 2.0)
}

pub fn set_magnify_scale(v: f32) {
    set("magnify_scale", format!("{v:.2}"));
}

/// Perfil "Terminal" no Windows Terminal (desligado por padrão).
pub fn terminal_profile() -> bool {
    get("terminal_profile").is_some_and(|v| v == "1")
}

pub fn set_terminal_profile(on: bool) {
    set_flag("terminal_profile", on);
}

/// Perfil padrão do Windows Terminal antes de o nosso assumir (para devolver ao desligar).
pub fn terminal_prev_default() -> String {
    get("terminal_prev_default").unwrap_or_default()
}

pub fn set_terminal_prev_default(guid: &str) {
    set("terminal_prev_default", guid.into());
}

/// Tecla Windows sozinha abre o lançador em vez do menu Iniciar.
pub fn win_key_launcher() -> bool {
    flag("win_key_launcher")
}

pub fn set_win_key_launcher(on: bool) {
    set_flag("win_key_launcher", on);
}

/// Modo jogo: com um jogo na frente, pausa o plano de fundo animado, os ganchos globais e
/// baixa a prioridade do ArcDockWin.
pub fn game_mode() -> bool {
    flag("game_mode")
}

pub fn set_game_mode(on: bool) {
    set_flag("game_mode", on);
}

/// Win+D próprio (desktop.rs): minimiza as janelas sem animação e traz de volta no segundo.
/// Desligado, o Win+D (e o botão da mesa) é o do Windows.
pub fn own_win_d() -> bool {
    flag("own_win_d")
}

pub fn set_own_win_d(on: bool) {
    set_flag("own_win_d", on);
}

/// Alt+Tab no estilo do macOS (switcher.rs): um ícone por app. Desligado por padrão.
pub fn mac_alt_tab() -> bool {
    get("mac_alt_tab").is_some_and(|v| v == "1")
}

pub fn set_mac_alt_tab(on: bool) {
    set_flag("mac_alt_tab", on);
}

/// Esconder o dock quando uma janela encosta nele.
/// Lado da tela do dock: "bottom", "left" ou "right" (side.rs).
pub fn dock_side() -> String {
    get("dock_side").unwrap_or_else(|| "bottom".into())
}

pub fn set_dock_side(side: &str) {
    set("dock_side", side.into());
}

pub fn autohide() -> bool {
    flag("autohide")
}

pub fn set_autohide(on: bool) {
    set_flag("autohide", on);
}

/// Clicar no papel de parede logo acima do dock mostra a área de trabalho.
pub fn desktop_click() -> bool {
    flag("desktop_click")
}

pub fn set_desktop_click(on: bool) {
    set_flag("desktop_click", on);
}

/// Chave antiga ("Mostrar Downloads e Lixeira"): vale como padrão das duas opções novas.
fn stacks() -> bool {
    flag("stacks")
}

/// Pasta Downloads na ponta direita do dock (antes da Lixeira).
pub fn show_downloads() -> bool {
    get("show_downloads").map_or_else(stacks, |v| v != "0")
}

pub fn set_show_downloads(on: bool) {
    set_flag("show_downloads", on);
}

/// Estilo dos ícones do dock (`iconstyle.rs`): default, dark, clear ou tinted.
pub fn icon_style() -> String {
    get("icon_style").unwrap_or_default()
}

pub fn set_icon_style(key: &str) {
    set("icon_style", key.to_string());
}

/// Janelas minimizadas como miniaturas no dock, antes da Lixeira (desligado: minimizam para o
/// ícone do app, como antes).
pub fn dock_minimized() -> bool {
    get("dock_minimized").is_none_or(|v| v != "0")
}

pub fn set_dock_minimized(on: bool) {
    set_flag("dock_minimized", on);
}

/// Lixeira como último item do dock.
pub fn show_trash() -> bool {
    get("show_trash").map_or_else(stacks, |v| v != "0")
}

pub fn set_show_trash(on: bool) {
    set_flag("show_trash", on);
}

/// Dock como barra de tarefas: nunca se esconde e reserva o espaço dele (janelas maximizadas
/// param acima). Desligado por padrão (não muda nada para quem já usa).
pub fn taskbar_mode() -> bool {
    get("taskbar_mode").is_some_and(|v| v == "1")
}

pub fn set_taskbar_mode(on: bool) {
    set_flag("taskbar_mode", on);
}

/// Acabamento "Liquid Glass" no vidro do dock e dos painéis; desligado por padrão.
pub fn liquid_glass() -> bool {
    get("liquid_glass").is_some_and(|v| v == "1")
}

pub fn set_liquid_glass(on: bool) {
    set_flag("liquid_glass", on);
}

/// Barra superior (menus, relógio, bandeja, módulos). Padrão: ligada.
pub fn topbar_enabled() -> bool {
    flag("topbar_enabled")
}

pub fn set_topbar_enabled(on: bool) {
    set_flag("topbar_enabled", on);
}

/// Prévia das janelas ao parar o mouse num app com 2+ janelas.
pub fn window_previews() -> bool {
    flag("window_previews")
}

pub fn set_window_previews(on: bool) {
    set_flag("window_previews", on);
}

/// Dock em todos os monitores (padrão: desligado, só no principal).
pub fn dock_all_monitors() -> bool {
    get("dock_all_monitors").is_some_and(|v| v == "1")
}

pub fn set_dock_all_monitors(on: bool) {
    set_flag("dock_all_monitors", on);
}

/// Relógio em 24 horas (senão 12 h com AM/PM).
pub fn clock_24h() -> bool {
    flag("clock_24h")
}

pub fn set_clock_24h(on: bool) {
    set_flag("clock_24h", on);
}

/// Ícones da bandeja com as cores do app (`tray_color=1`); o padrão é tons de cinza.
pub fn tray_color() -> bool {
    get("tray_color").is_some_and(|v| v == "1")
}

/// Segundos no relógio (desligado por padrão: atualiza a cada minuto).
pub fn clock_seconds() -> bool {
    get("clock_seconds").is_some_and(|v| v == "1")
}

pub fn set_clock_seconds(on: bool) {
    set_flag("clock_seconds", on);
}

/// Data junto da hora.
pub fn clock_date() -> bool {
    flag("clock_date")
}

pub fn set_clock_date(on: bool) {
    set_flag("clock_date", on);
}

/// Barra do topo em todos os monitores (senão só no principal).
pub fn bar_all_monitors() -> bool {
    flag("bar_all_monitors")
}

pub fn set_bar_all_monitors(on: bool) {
    set_flag("bar_all_monitors", on);
}

/// Módulo da barra do topo. Módulo novo: um variant aqui (com chave, nome e posição padrão),
/// uma função de layout em `topbar.rs` e ele já aparece na lista das Configurações.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Module {
    Stats,
    Clock,
    /// Ícones da bandeja e a seta de ocultos, sempre juntos.
    Tray,
    Control,
    /// Uso do plano do Claude (sessão de 5 h); desligado por padrão.
    Claude,
    /// Uso do plano do Codex (sessão de 5 h); desligado por padrão.
    Codex,
    /// Botão que mostra a área de trabalho (Win+D), na ponta direita como no Windows.
    Desktop,
    /// Idioma de entrada (layout de teclado) do app em foco; o clique troca de layout.
    /// Só aparece com 2+ layouts instalados.
    Keyboard,
    /// Bateria (glifo e %) e o menu de energia: bloquear, suspender, sair, reiniciar e
    /// desligar. Sem bateria, só o botão de energia.
    Power,
    /// Dynamic Island: pílula ao lado do relógio com a mídia tocando e o volume quando muda;
    /// desligada por padrão.
    Island,
    /// Histórico da área de transferência (as últimas cópias); desligado por padrão.
    Clipboard,
    /// Nome do app em foco e os menus dele (Arquivo, Editar...), como no macOS; desligado por
    /// padrão.
    AppMenu,
}

/// Zona da barra: a ordem dos módulos vale dentro de cada uma.
#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Zone {
    Left,
    Center,
    Right,
}

impl Zone {
    pub const ALL: [Zone; 3] = [Zone::Left, Zone::Center, Zone::Right];

    /// Rótulo em pt-BR (passa por `i18n::tr` na interface).
    pub fn label(self) -> &'static str {
        match self {
            Zone::Left => "Esquerda",
            Zone::Center => "Centro",
            Zone::Right => "Direita",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Zone::Left => "left",
            Zone::Center => "center",
            Zone::Right => "right",
        }
    }
}

impl Module {
    pub const ALL: [Module; 12] = [
        // Primeiro: com a mesma posição padrão do CPU/RAM, fica à esquerda dele.
        Module::AppMenu,
        Module::Stats,
        Module::Clock,
        Module::Tray,
        Module::Control,
        Module::Claude,
        Module::Codex,
        Module::Desktop,
        Module::Keyboard,
        Module::Power,
        Module::Island,
        Module::Clipboard,
    ];

    fn key(self) -> &'static str {
        match self {
            Module::Stats => "stats",
            Module::Clock => "clock",
            Module::Tray => "tray",
            Module::Control => "control",
            Module::Claude => "claude",
            Module::Codex => "codex",
            Module::Desktop => "desktop",
            Module::Keyboard => "keyboard",
            Module::Power => "power",
            Module::Island => "island",
            Module::Clipboard => "clipboard",
            Module::AppMenu => "appmenu",
        }
    }

    /// Nome em pt-BR (passa por `i18n::tr`) e versão curta para a prévia.
    pub fn label(self) -> &'static str {
        match self {
            Module::Stats => "CPU e RAM",
            Module::Clock => "Relógio",
            Module::Tray => "Bandeja",
            Module::Control => "Central de Controle",
            Module::Claude => "Uso do Claude",
            Module::Codex => "Uso do Codex",
            Module::Desktop => "Mostrar área de trabalho",
            Module::Keyboard => "Idioma do teclado",
            Module::Power => "Bateria e energia",
            Module::Island => "Dynamic Island",
            Module::Clipboard => "Histórico da área de transferência",
            Module::AppMenu => "Menus do app",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            Module::Stats => "CPU/RAM",
            Module::Control => "Central",
            Module::Claude => "Claude",
            Module::Codex => "Codex",
            Module::Desktop => "Área de trabalho",
            Module::Keyboard => "Teclado",
            Module::Power => "Energia",
            Module::Island => "Island",
            Module::Clipboard => "Cópias",
            Module::AppMenu => "Menus",
            m => m.label(),
        }
    }

    /// Zona e ordem padrão: o layout de antes dos módulos.
    fn default_slot(self) -> (Zone, u32) {
        match self {
            Module::Stats | Module::AppMenu => (Zone::Left, 0),
            Module::Clock => (Zone::Center, 0),
            Module::Tray => (Zone::Right, 0),
            Module::Control => (Zone::Right, 1),
            Module::Desktop => (Zone::Right, 2),
            Module::Island => (Zone::Center, 1),
            // Depois da bandeja e antes da Central, como na barra de tarefas do Windows.
            Module::Claude | Module::Codex | Module::Keyboard | Module::Power | Module::Clipboard => (Zone::Right, 0),
        }
    }
}

/// Módulo com a posição e se aparece.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Slot {
    pub module: Module,
    pub zone: Zone,
    pub on: bool,
}

/// `mod.<chave>=<zona>,<ordem>,<on|off>` (ex.: `mod.clock=center,0,on`); partes inválidas
/// caem no padrão. O antigo `stats=0` vale enquanto `mod.stats` não existir.
fn parse_slot(m: Module, value: Option<&str>, legacy_on: bool) -> (Zone, u32, bool) {
    let (dz, dorder) = m.default_slot();
    let Some(v) = value else { return (dz, dorder, legacy_on) };
    let mut parts = v.split(',').map(str::trim);
    let zone = parts.next().and_then(|z| Zone::ALL.into_iter().find(|x| x.key() == z)).unwrap_or(dz);
    let order = parts.next().and_then(|o| o.parse().ok()).unwrap_or(dorder);
    let on = parts.next().map_or(legacy_on, |o| o != "off");
    (zone, order, on)
}

/// Módulos na ordem visual (zona esquerda, centro e direita; cada uma pela ordem).
pub fn modules() -> Vec<Slot> {
    let legacy = flag("stats");
    let mut list: Vec<(Zone, u32, usize, Slot)> = Module::ALL
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            let legacy_on = match m {
                Module::Stats => legacy,
                Module::Claude | Module::Codex | Module::Island | Module::Clipboard | Module::AppMenu => false,
                _ => true,
            };
            let (zone, order, on) = parse_slot(m, get(&format!("mod.{}", m.key())).as_deref(), legacy_on);
            (zone, order, i, Slot { module: m, zone, on })
        })
        .collect();
    list.sort_by_key(|&(z, o, i, _)| (z, o, i));
    list.into_iter().map(|t| t.3).collect()
}

fn save_modules(list: &[Slot]) {
    for zone in Zone::ALL {
        for (order, s) in list.iter().filter(|s| s.zone == zone).enumerate() {
            let on = if s.on { "on" } else { "off" };
            set(&format!("mod.{}", s.module.key()), format!("{},{order},{on}", zone.key()));
        }
    }
}

pub fn module_on(m: Module) -> bool {
    modules().iter().any(|s| s.module == m && s.on)
}

pub fn set_module_on(m: Module, on: bool) {
    let mut list = modules();
    list.iter_mut().filter(|s| s.module == m).for_each(|s| s.on = on);
    save_modules(&list);
}

/// Leva o módulo para o fim de outra zona.
pub fn set_module_zone(m: Module, zone: Zone) {
    let mut list = modules();
    let Some(i) = list.iter().position(|s| s.module == m && s.zone != zone) else { return };
    let mut s = list.remove(i);
    s.zone = zone;
    let at = list.iter().rposition(|x| x.zone <= zone).map_or(0, |p| p + 1);
    list.insert(at, s);
    save_modules(&list);
}

/// Troca o módulo de lugar com o vizinho da mesma zona (`dir` -1 sobe, +1 desce).
pub fn move_module(m: Module, dir: i32) {
    let mut list = modules();
    let Some(i) = list.iter().position(|s| s.module == m) else { return };
    let j = i as i32 + dir;
    if j >= 0 && (j as usize) < list.len() && list[j as usize].zone == list[i].zone {
        list.swap(i, j as usize);
        save_modules(&list);
    }
}

/// Caixas de mensagem dos apps viram alerta no estilo do macOS (alerts.rs). Padrão: desligado.
pub fn mac_alerts() -> bool {
    get("mac_alerts").is_some_and(|v| v == "1")
}

pub fn set_mac_alerts(on: bool) {
    set_flag("mac_alerts", on);
}

/// Botões estilo Mac (semáforo) nas janelas dos outros programas. Desligado por padrão: o
/// recurso injeta uma DLL nos programas.
pub fn mac_buttons() -> bool {
    get("mac_buttons").is_some_and(|v| v == "1")
}

pub fn set_mac_buttons(on: bool) {
    set_flag("mac_buttons", on);
}

/// Opção de segurança para testes, sem interface: `mac_buttons_only=notepad.exe,mspaint.exe`.
/// Não vazia, só esses .exe recebem a DLL. Em minúsculas.
pub fn mac_buttons_only() -> Vec<String> {
    get("mac_buttons_only")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Iniciar com o Windows.
pub fn autostart() -> bool {
    flag("autostart")
}

pub fn set_autostart(on: bool) {
    set_flag("autostart", on);
}

/// Procurar atualizações no GitHub sozinho (instalar só com um clique).
pub fn auto_update() -> bool {
    flag("auto_update")
}

pub fn set_auto_update(on: bool) {
    set_flag("auto_update", on);
}
