//! Coleta do Monitor de Atividade (`activity.rs`): processos pelo Toolhelp32 e, de cada um,
//! tempo de CPU, memória e E/S com `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`; CPU do
//! sistema (`GetSystemTimes`), memória (`GlobalMemoryStatusEx` / `GetPerformanceInfo`) e rede
//! por adaptador (`GetIfTable2`). Tudo roda numa thread que só existe com a janela aberta, lê a
//! cada 2 s, fica parada enquanto a janela está minimizada e entrega cada leitura pronta como
//! um [`Sample`]. Os ícones dos .exe são carregados por outra thread, num cache por caminho.
//! Processo sem acesso fica com os campos em `None` (a janela mostra "—").

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetActiveProcessorCount, GetProcessIoCounters, GetProcessTimes, GetSystemTimes, IO_COUNTERS, OpenProcess,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows::core::{BOOL, PWSTR};

/// Pontos guardados nos gráficos (2 minutos com a leitura a cada 2 s).
pub const HISTORY: usize = 60;
const INTERVAL: Duration = Duration::from_secs(2);
/// Primeira volta curta: CPU e taxas precisam de duas leituras.
const FIRST: Duration = Duration::from_millis(500);
/// Postada à janela quando há uma leitura nova.
pub const WM_SAMPLE: u32 = WM_APP + 1;
/// Postada à janela quando ícones novos ficaram prontos.
pub const WM_ICONS: u32 = WM_APP + 2;
/// Tipo de interface de loopback (IF_TYPE_SOFTWARE_LOOPBACK).
const IF_LOOPBACK: u32 = 24;

/// PROCESS_MEMORY_COUNTERS_EX2 (psapi.h), declarado à mão: o crate não liga ProcessStatus.
/// Os campos não lidos existem só pelo layout.
#[allow(dead_code)]
#[repr(C)]
#[derive(Default)]
struct MemCounters {
    cb: u32,
    page_fault_count: u32,
    peak_working_set: usize,
    working_set: usize,
    quota_peak_paged_pool: usize,
    quota_paged_pool: usize,
    quota_peak_non_paged_pool: usize,
    quota_non_paged_pool: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_usage: usize,
    /// Só no EX2 (Windows 10 21H2 em diante).
    private_working_set: usize,
    shared_commit_usage: u64,
}

/// PERFORMANCE_INFORMATION (psapi.h): valores em páginas.
#[allow(dead_code)]
#[repr(C)]
#[derive(Default)]
struct PerfInfo {
    cb: u32,
    commit_total: usize,
    commit_limit: usize,
    commit_peak: usize,
    physical_total: usize,
    physical_available: usize,
    system_cache: usize,
    kernel_total: usize,
    kernel_paged: usize,
    kernel_nonpaged: usize,
    page_size: usize,
    handle_count: u32,
    process_count: u32,
    thread_count: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn K32GetProcessMemoryInfo(process: HANDLE, counters: *mut MemCounters, cb: u32) -> BOOL;
    fn K32GetPerformanceInfo(info: *mut PerfInfo, cb: u32) -> BOOL;
}

#[derive(Clone, Default)]
pub struct Proc {
    pub pid: u32,
    pub name: String,
    /// Caminho do .exe (vazio sem acesso).
    pub path: String,
    pub threads: u32,
    /// % de CPU (100% = todos os núcleos).
    pub cpu: Option<f64>,
    /// Tempo de CPU acumulado, em unidades de 100 ns.
    pub cpu_time: Option<u64>,
    /// Conjunto de trabalho privado (bytes privados em Windows sem esse dado).
    pub mem: Option<u64>,
    pub read_rate: Option<f64>,
    pub write_rate: Option<f64>,
    pub read_total: Option<u64>,
    pub write_total: Option<u64>,
}

#[derive(Clone, Default)]
pub struct Adapter {
    pub name: String,
    pub rx_rate: Option<f64>,
    pub tx_rate: Option<f64>,
    pub rx: u64,
    pub tx: u64,
}

/// Uso da CPU do sistema em % do tempo de todos os núcleos.
#[derive(Clone, Copy, Default)]
pub struct Cpu {
    pub system: f64,
    pub user: f64,
    pub idle: f64,
}

/// Memória do sistema em bytes; `load` em % (o "uso de memória" do Windows).
#[derive(Clone, Copy, Default)]
pub struct Memory {
    pub total: u64,
    pub used: u64,
    pub cached: u64,
    pub commit: u64,
    pub commit_limit: u64,
    pub load: f64,
}

/// Uma leitura completa. As taxas são `None` na primeira (falta a anterior).
#[derive(Default)]
pub struct Sample {
    pub procs: Vec<Proc>,
    pub adapters: Vec<Adapter>,
    pub cpu: Option<Cpu>,
    pub threads: u64,
    pub mem: Option<Memory>,
    /// Leituras e gravações por segundo (operações) somadas de todos os processos com acesso.
    pub disk_ops: Option<(f64, f64)>,
    /// Bytes lidos e gravados por segundo, idem.
    pub disk_bytes: Option<(f64, f64)>,
    /// Bytes recebidos e enviados por segundo e os totais desde que os adaptadores subiram.
    pub net: Option<(f64, f64)>,
    pub net_total: (u64, u64),
    /// Histórico (do mais velho ao mais novo): CPU (sistema, usuário) em 0..1.
    pub cpu_hist: Vec<(f32, f32)>,
    /// Pressão (uso) da memória em 0..1.
    pub mem_hist: Vec<f32>,
    /// Disco (lidos, gravados) e rede (recebidos, enviados) em bytes/s.
    pub disk_hist: Vec<(f32, f32)>,
    pub net_hist: Vec<(f32, f32)>,
}

pub type Icons = Arc<Mutex<HashMap<String, Option<Pixmap>>>>;

/// Thread de coleta: para e solta tudo quando a janela fecha (no `Drop`).
pub struct Collector {
    pub sample: Arc<Mutex<Arc<Sample>>>,
    pub icons: Icons,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    /// Um [`WM_ICONS`] já a caminho (vários ícones viram um redesenho só).
    pub icons_posted: Arc<AtomicBool>,
    worker: std::thread::Thread,
}

impl Collector {
    /// Começa a ler; avisa `hwnd` a cada leitura. `icon_px`: tamanho dos ícones dos .exe.
    pub fn start(hwnd: HWND, icon_px: i32) -> Self {
        let sample = Arc::new(Mutex::new(Arc::new(Sample::default())));
        let icons: Icons = Arc::default();
        let (stop, paused, posted) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        let (tx, rx) = channel::<String>();
        let target = hwnd.0 as isize;
        {
            let (icons, posted) = (icons.clone(), posted.clone());
            std::thread::spawn(move || load_icons(rx, icons, posted, target, icon_px));
        }
        let worker = {
            let (sample, stop, paused) = (sample.clone(), stop.clone(), paused.clone());
            std::thread::spawn(move || run(sample, stop, paused, tx, target)).thread().clone()
        };
        Self { sample, icons, stop, paused, icons_posted: posted, worker }
    }

    /// Minimizada: para de ler. Ao voltar, lê na hora.
    pub fn pause(&self, on: bool) {
        if self.paused.swap(on, Ordering::AcqRel) && !on {
            self.worker.unpark();
        }
    }

    /// Lê de novo agora (ex.: depois de encerrar um processo).
    pub fn refresh(&self) {
        self.worker.unpark();
    }
}

impl Drop for Collector {
    fn drop(&mut self) {
        // A thread acorda, vê o pedido e sai; com ela sai o canal e a thread dos ícones.
        self.stop.store(true, Ordering::Release);
        self.worker.unpark();
    }
}

fn post(hwnd: isize, msg: u32) {
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as *mut c_void)), msg, WPARAM(0), LPARAM(0));
    }
}

/// Carrega os ícones pedidos pela coleta (um por caminho, uma vez só).
fn load_icons(rx: Receiver<String>, icons: Icons, posted: Arc<AtomicBool>, hwnd: isize, px: i32) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    for path in rx {
        if icons.lock().map(|m| m.contains_key(&path)).unwrap_or(true) {
            continue;
        }
        // A DIB da janela é BGRA: troca vermelho e azul uma vez aqui.
        let icon = crate::apps::load_icon(&path, px).map(|mut pm| {
            for p in pm.data_mut().chunks_exact_mut(4) {
                p.swap(0, 2);
            }
            pm
        });
        if let Ok(mut m) = icons.lock() {
            m.insert(path, icon);
        }
        if !posted.swap(true, Ordering::AcqRel) {
            post(hwnd, WM_ICONS);
        }
    }
}

/// O que é preciso guardar de cada processo para a próxima leitura.
struct Prev {
    cpu: u64,
    io: IO_COUNTERS,
    path: String,
}

/// Estado da coleta entre uma leitura e outra.
struct State {
    /// Por (pid, hora de criação): um pid reaproveitado não herda os números do antigo.
    procs: HashMap<(u32, u64), Prev>,
    system: Option<(u64, u64, u64)>,
    net: HashMap<u64, (u64, u64)>,
    at: Option<Instant>,
    cores: f64,
    cpu_hist: VecDeque<(f32, f32)>,
    mem_hist: VecDeque<f32>,
    disk_hist: VecDeque<(f32, f32)>,
    net_hist: VecDeque<(f32, f32)>,
    /// Caminhos já pedidos à thread dos ícones.
    asked: std::collections::HashSet<String>,
}

fn run(sample: Arc<Mutex<Arc<Sample>>>, stop: Arc<AtomicBool>, paused: Arc<AtomicBool>, tx: Sender<String>, hwnd: isize) {
    // ALL_PROCESSOR_GROUPS: os tempos dos processos somam todos os núcleos.
    let cores = unsafe { GetActiveProcessorCount(0xffff) }.max(1) as f64;
    let mut st = State {
        procs: HashMap::new(),
        system: None,
        net: HashMap::new(),
        at: None,
        cores,
        cpu_hist: VecDeque::new(),
        mem_hist: VecDeque::new(),
        disk_hist: VecDeque::new(),
        net_hist: VecDeque::new(),
        asked: Default::default(),
    };
    while !stop.load(Ordering::Acquire) {
        if paused.load(Ordering::Acquire) {
            std::thread::park();
            continue;
        }
        let s = st.read();
        let first = s.cpu.is_none();
        for p in &s.procs {
            if !p.path.is_empty() && !st.asked.contains(&p.path) {
                st.asked.insert(p.path.clone());
                let _ = tx.send(p.path.clone());
            }
        }
        if let Ok(mut cur) = sample.lock() {
            *cur = Arc::new(s);
        }
        post(hwnd, WM_SAMPLE);
        std::thread::park_timeout(if first { FIRST } else { INTERVAL });
    }
}

fn ft(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

fn push<T>(q: &mut VecDeque<T>, v: T) {
    if q.len() == HISTORY {
        q.pop_front();
    }
    q.push_back(v);
}

impl State {
    fn read(&mut self) -> Sample {
        let now = Instant::now();
        // Depois de muito tempo parada (janela minimizada), a média seria de minutos: recomeça.
        let dt = self.at.map(|t| now.duration_since(t).as_secs_f64()).filter(|&d| d > 0.05 && d < 3.0 * INTERVAL.as_secs_f64());
        self.at = Some(now);
        if dt.is_none() {
            self.system = None;
        }
        let mut s = Sample::default();
        self.read_procs(&mut s, dt);
        s.cpu = self.read_cpu();
        s.mem = memory();
        self.read_net(&mut s, dt);

        if let Some(c) = s.cpu {
            push(&mut self.cpu_hist, ((c.system / 100.0) as f32, (c.user / 100.0) as f32));
        }
        if let Some(m) = s.mem {
            push(&mut self.mem_hist, (m.load / 100.0) as f32);
        }
        if let Some((r, w)) = s.disk_bytes {
            push(&mut self.disk_hist, (r as f32, w as f32));
        }
        if let Some((r, t)) = s.net {
            push(&mut self.net_hist, (r as f32, t as f32));
        }
        s.cpu_hist = self.cpu_hist.iter().copied().collect();
        s.mem_hist = self.mem_hist.iter().copied().collect();
        s.disk_hist = self.disk_hist.iter().copied().collect();
        s.net_hist = self.net_hist.iter().copied().collect();
        s
    }

    fn read_procs(&mut self, s: &mut Sample, dt: Option<f64>) {
        let mut next = HashMap::with_capacity(self.procs.len());
        let (mut ops, mut bytes) = ((0.0, 0.0), (0.0, 0.0));
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return };
            let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(snap, &mut e).is_ok();
            while ok {
                s.threads += e.cntThreads as u64;
                // O pid 0 é o "processo ocioso": o ocioso já aparece no painel da CPU.
                if e.th32ProcessID != 0 {
                    let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                    let mut p = Proc {
                        pid: e.th32ProcessID,
                        name: String::from_utf16_lossy(&e.szExeFile[..n]),
                        threads: e.cntThreads,
                        ..Default::default()
                    };
                    if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, p.pid) {
                        if let Some(prev) = self.read_proc(h, &mut p, dt, &mut ops, &mut bytes) {
                            next.insert(prev.0, prev.1);
                        }
                        let _ = CloseHandle(h);
                    }
                    s.procs.push(p);
                }
                ok = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        // Quem saiu some do estado junto.
        self.procs = next;
        if dt.is_some() {
            s.disk_ops = Some(ops);
            s.disk_bytes = Some(bytes);
        }
    }

    /// Lê CPU, memória e E/S de um processo já aberto; devolve o estado para a próxima vez.
    unsafe fn read_proc(
        &mut self,
        h: HANDLE,
        p: &mut Proc,
        dt: Option<f64>,
        ops: &mut (f64, f64),
        bytes: &mut (f64, f64),
    ) -> Option<((u32, u64), Prev)> {
        unsafe {
            let (mut created, mut exit, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            let times = GetProcessTimes(h, &mut created, &mut exit, &mut kernel, &mut user).is_ok();
            p.mem = process_memory(h);
            let mut io = IO_COUNTERS::default();
            let has_io = GetProcessIoCounters(h, &mut io).is_ok();
            if has_io {
                p.read_total = Some(io.ReadTransferCount);
                p.write_total = Some(io.WriteTransferCount);
            }
            if !times {
                p.path = image_path(h);
                return None;
            }
            let cpu = ft(kernel) + ft(user);
            p.cpu_time = Some(cpu);
            let key = (p.pid, ft(created));
            let prev = self.procs.remove(&key);
            p.path = match &prev {
                Some(prev) => prev.path.clone(),
                None => image_path(h),
            };
            if let (Some(prev), Some(dt)) = (&prev, dt) {
                // Tempo de CPU em 100 ns sobre o tempo real de todos os núcleos.
                p.cpu = Some((cpu.saturating_sub(prev.cpu) as f64 / (dt * 1e7 * self.cores) * 100.0).clamp(0.0, 100.0));
                if has_io {
                    let rate = |now: u64, before: u64| now.saturating_sub(before) as f64 / dt;
                    let (r, w) = (rate(io.ReadTransferCount, prev.io.ReadTransferCount), rate(io.WriteTransferCount, prev.io.WriteTransferCount));
                    p.read_rate = Some(r);
                    p.write_rate = Some(w);
                    bytes.0 += r;
                    bytes.1 += w;
                    ops.0 += rate(io.ReadOperationCount, prev.io.ReadOperationCount);
                    ops.1 += rate(io.WriteOperationCount, prev.io.WriteOperationCount);
                }
            }
            let io = if has_io { io } else { prev.map(|p| p.io).unwrap_or_default() };
            Some((key, Prev { cpu, io, path: p.path.clone() }))
        }
    }

    /// Sistema, usuário e ocioso desde a última leitura (o tempo de kernel inclui o ocioso).
    fn read_cpu(&mut self) -> Option<Cpu> {
        let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
        unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.ok()?;
        let now = (ft(idle), ft(kernel), ft(user));
        let (i0, k0, u0) = self.system.replace(now)?;
        let (di, dk, du) = (now.0.saturating_sub(i0), now.1.saturating_sub(k0), now.2.saturating_sub(u0));
        let total = (dk + du) as f64;
        if total <= 0.0 {
            return None;
        }
        let pct = |v: u64| (v as f64 / total * 100.0).clamp(0.0, 100.0);
        Some(Cpu { system: pct(dk.saturating_sub(di)), user: pct(du), idle: pct(di) })
    }

    /// Adaptadores ligados (sem loopback nem as camadas de filtro do Windows). Os totais somam
    /// só os físicos, quando há algum: os virtuais (VPN, Hyper-V) repetem o mesmo tráfego.
    fn read_net(&mut self, s: &mut Sample, dt: Option<f64>) {
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        if unsafe { GetIfTable2(&mut table) }.0 != 0 || table.is_null() {
            return;
        }
        let rows = unsafe { std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize) };
        let mut next = HashMap::new();
        // Somas (recebidos/s, enviados/s, recebidos, enviados): de todos e só dos físicos.
        let (mut all, mut physical, mut any_physical) = ([0.0; 4], [0.0; 4], false);
        for r in rows {
            let flags = r.InterfaceAndOperStatusFlags._bitfield;
            let (hardware, filter) = (flags & 1 != 0, flags & 2 != 0);
            if r.Type == IF_LOOPBACK || filter || r.OperStatus != IfOperStatusUp {
                continue;
            }
            if !hardware && r.InOctets + r.OutOctets == 0 {
                continue;
            }
            let luid = unsafe { r.InterfaceLuid.Value };
            next.insert(luid, (r.InOctets, r.OutOctets));
            let rate = |now: u64, before: u64| dt.map(|dt| now.saturating_sub(before) as f64 / dt);
            let (rx_rate, tx_rate) = match self.net.get(&luid) {
                Some(&(i, o)) => (rate(r.InOctets, i), rate(r.OutOctets, o)),
                None => (None, None),
            };
            let n = r.Alias.iter().position(|&c| c == 0).unwrap_or(r.Alias.len());
            s.adapters.push(Adapter { name: String::from_utf16_lossy(&r.Alias[..n]), rx_rate, tx_rate, rx: r.InOctets, tx: r.OutOctets });
            let row = [rx_rate.unwrap_or(0.0), tx_rate.unwrap_or(0.0), r.InOctets as f64, r.OutOctets as f64];
            for k in 0..4 {
                all[k] += row[k];
                if hardware {
                    physical[k] += row[k];
                }
            }
            any_physical |= hardware;
        }
        unsafe { FreeMibTable(table as *const c_void) };
        self.net = next;
        let t = if any_physical { physical } else { all };
        if dt.is_some() {
            s.net = Some((t[0], t[1]));
        }
        s.net_total = (t[2] as u64, t[3] as u64);
    }
}

/// Caminho do .exe de um processo aberto.
unsafe fn image_path(h: HANDLE) -> String {
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    match unsafe { QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) } {
        Ok(()) => String::from_utf16_lossy(&buf[..len as usize]),
        Err(_) => String::new(),
    }
}

/// Conjunto de trabalho privado (o que o Gerenciador de Tarefas mostra em "Memória"); sem o
/// EX2 (Windows antigo), os bytes privados.
fn process_memory(h: HANDLE) -> Option<u64> {
    let mut m = MemCounters { cb: size_of::<MemCounters>() as u32, ..Default::default() };
    if unsafe { K32GetProcessMemoryInfo(h, &mut m, m.cb) }.as_bool() {
        return Some(m.private_working_set as u64);
    }
    // PROCESS_MEMORY_COUNTERS_EX: até `private_usage`.
    let ex = (size_of::<MemCounters>() - size_of::<usize>() - size_of::<u64>()) as u32;
    m = MemCounters { cb: ex, ..Default::default() };
    unsafe { K32GetProcessMemoryInfo(h, &mut m, ex) }.as_bool().then_some(m.private_usage as u64)
}

fn memory() -> Option<Memory> {
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    unsafe { GlobalMemoryStatusEx(&mut m) }.ok()?;
    let mut out = Memory {
        total: m.ullTotalPhys,
        used: m.ullTotalPhys - m.ullAvailPhys,
        load: m.dwMemoryLoad.min(100) as f64,
        ..Default::default()
    };
    let mut p = PerfInfo { cb: size_of::<PerfInfo>() as u32, ..Default::default() };
    if unsafe { K32GetPerformanceInfo(&mut p, p.cb) }.as_bool() {
        let page = p.page_size as u64;
        out.cached = p.system_cache as u64 * page;
        out.commit = p.commit_total as u64 * page;
        out.commit_limit = p.commit_limit as u64 * page;
    }
    Some(out)
}
