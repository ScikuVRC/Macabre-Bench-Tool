//! The memory and the graphics card during a flight, read once per second into `load.csv` beside the flight's `run`
//! folder. `flight_points` cuts it into the zones. Each row has the time by the performance counter, which is also
//! PresentMon's and the runner's clock. A value that could not be read stays empty: a flight never fails because of it.
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::background;

pub(crate) const FILE: &str = "load.csv";
pub(crate) const HEADER: &str = "qpc,unix_ms,pid,game_ws_mb,game_private_mb,system_commit_mb,free_ram_mb,gpu_util_pct,vram_used_mb,vram_total_mb,gpu_core_clock_mhz,gpu_mem_clock_mhz,board_power_w,gpu_temp_c,other_cpu_pct,other_gpu_pct";

/// What the graphics card says. Uses NVML on NVIDIA GPUs and falls back to DXGI + Windows PDH counters on AMD/Intel.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Gpu {
    util_pct: Option<u32>,
    vram_mb: Option<(u64, u64)>,
    core_mhz: Option<u32>,
    memory_mhz: Option<u32>,
    power_w: Option<u32>,
    temp_c: Option<u32>,
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DxgiAdapterSummary {
    dedicated_vram_mb: u64,
    is_software: bool,
    luid_high: i32,
    luid_low: u32,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn select_dxgi_adapter(adapters: &[DxgiAdapterSummary]) -> Option<usize> {
    adapters
        .iter()
        .enumerate()
        .filter(|(_, a)| !a.is_software)
        .max_by_key(|(idx, a)| (a.dedicated_vram_mb, std::cmp::Reverse(*idx)))
        .map(|(idx, _)| idx)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn format_luid_tag(high: i32, low: u32) -> String {
    format!("luid_0x{:08x}_0x{:08x}", high as u32, low)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn pdh_vram_used_mb(samples: &[(&str, f64)], preferred_luid: Option<&str>) -> Option<u64> {
    let valid = |(_, v): &(&str, f64)| v.is_finite() && *v >= 0.0;
    let preferred = preferred_luid.map(str::to_ascii_lowercase);
    let pick = |filter_luid: bool| -> Option<f64> {
        let mut best: Option<f64> = None;
        for sample @ (name, value) in samples {
            if !valid(sample) {
                continue;
            }
            if filter_luid {
                if let Some(ref luid) = preferred {
                    if !name.to_ascii_lowercase().contains(luid.as_str()) {
                        continue;
                    }
                }
            }
            best = Some(best.map_or(*value, |cur| cur.max(*value)));
        }
        best
    };
    let bytes = if preferred.is_some() {
        pick(true).or_else(|| pick(false))?
    } else {
        pick(false)?
    };
    Some((bytes / (1024.0 * 1024.0)).round() as u64)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn pdh_gpu_util_pct(samples: &[(&str, f64)], preferred_luid: Option<&str>) -> Option<u32> {
    use std::collections::HashMap;
    let preferred = preferred_luid.map(str::to_ascii_lowercase);
    let parse_instance = |name: &str| -> Option<(String, String)> {
        let lower = name.to_ascii_lowercase();
        let rest = lower.strip_prefix("pid_")?;
        let (_, after_luid) = rest.split_once("_luid_")?;
        let (luid_phys, eng_part) = after_luid.split_once("_eng_")?;
        let eng = eng_part.split('_').next().unwrap_or(eng_part);
        Some((luid_phys.to_string(), eng.to_string()))
    };
    let collect = |filter_luid: bool| -> HashMap<(String, String), f64> {
        let mut totals: HashMap<(String, String), f64> = HashMap::new();
        for (name, value) in samples {
            if !value.is_finite() || *value < 0.0 {
                continue;
            }
            let Some((luid_phys, eng)) = parse_instance(name) else {
                continue;
            };
            if filter_luid {
                if let Some(ref luid) = preferred {
                    let needle = luid.strip_prefix("luid_").unwrap_or(luid.as_str());
                    if !luid_phys.starts_with(needle) {
                        continue;
                    }
                }
            }
            *totals.entry((luid_phys, eng)).or_default() += *value;
        }
        totals
    };
    let totals = if preferred.is_some() {
        let matched = collect(true);
        if matched.is_empty() { collect(false) } else { matched }
    } else {
        collect(false)
    };
    totals
        .into_values()
        .reduce(f64::max)
        .map(|pct| pct.clamp(0.0, 100.0).round() as u32)
}

pub(crate) struct Sampler {
    latest_vram: Arc<Mutex<Option<u64>>>,
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

impl Sampler {
    /// Reads until `stop`, or until the process `root` ends. The game is the largest process that `root` started.
    pub(crate) fn start(root: u32, folder: &Path) -> Option<Self> {
        let mut file = fs::File::create(folder.join(FILE)).ok()?;
        writeln!(file, "{HEADER}").ok()?;
        let mut names = fs::File::create(folder.join(background::NAMES_FILE)).ok();
        let latest_vram = Arc::new(Mutex::new(None));
        let sample = latest_vram.clone();
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = thread::Builder::new().name("flight-load".into()).spawn(move || {
            let mut card = sys::Card::open();
            let mut others = background::Watch::new();
            loop {
                let processes = crate::memguard::process_snapshot();
                if !processes.iter().any(|process| process.pid == root) { break; }
                let game = below(&processes, root).into_iter()
                    .filter_map(|pid| sys::process_mb(pid).map(|(ws, private)| (pid, ws, private))).max_by_key(|(_, ws, _)| *ws);
                let gpu = card.as_mut().map(sys::Card::read).unwrap_or_default();
                if let Ok(mut used) = sample.lock() { *used = gpu.vram_mb.map(|(mb, _)| mb); }
                let other = others.read();
                if writeln!(file, "{}", row(game, sys::system_mb(), &gpu, &other)).is_err() { break; }
                if let (Some(names), Some(ticks), true) = (names.as_mut(), sys::ticks(), other.over()) {
                    for program in other.programs.iter().take(3) {
                        let _ = writeln!(names, "{ticks},{:.1},{:.1},{}", program.cpu, program.gpu, program.name);
                    }
                }
                match stopped.recv_timeout(Duration::from_secs(1)) {
                    Err(RecvTimeoutError::Timeout) => {}
                    _ => break,
                }
            }
        }).ok()?;
        Some(Self { stop, thread, latest_vram })
    }

    /// Reuse the existing GPU sample; the live strip needs no extra driver query.
    pub(crate) fn vram_mb(&self) -> Option<u64> {
        *self.latest_vram.lock().ok()?
    }

    pub(crate) fn stop(self) {
        let _ = self.stop.send(());
        let _ = self.thread.join();
    }
}

/// All processes that `root` started, and those that they started.
fn below(processes: &[crate::memguard::ProcInfo], root: u32) -> Vec<u32> {
    let mut found = vec![root];
    let mut next = 0;
    while next < found.len() {
        let parent = found[next];
        for process in processes.iter().filter(|process| process.parent_pid == parent) {
            if !found.contains(&process.pid) { found.push(process.pid); }
        }
        next += 1;
    }
    found.split_off(1)
}

fn row(game: Option<(u32, u64, u64)>, system: Option<(u64, u64)>, gpu: &Gpu, other: &background::Reading) -> String {
    fn cell<T: ToString>(value: Option<T>) -> String { value.map(|value| value.to_string()).unwrap_or_default() }
    let unix_ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|time| time.as_millis()).ok();
    [cell(sys::ticks()), cell(unix_ms), cell(game.map(|game| game.0)), cell(game.map(|game| game.1)), cell(game.map(|game| game.2)),
        cell(system.map(|system| system.0)), cell(system.map(|system| system.1)), cell(gpu.util_pct), cell(gpu.vram_mb.map(|vram| vram.0)),
        cell(gpu.vram_mb.map(|vram| vram.1)), cell(gpu.core_mhz), cell(gpu.memory_mhz), cell(gpu.power_w), cell(gpu.temp_c),
        cell(other.cpu.map(|cpu| format!("{cpu:.1}"))), cell(other.gpu.map(|gpu| format!("{gpu:.1}")))].join(",")
}

#[cfg(windows)]
mod sys {
    use super::Gpu;
    use std::ffi::{c_void, CStr};

    const MB: u64 = 1024 * 1024;
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    /// Only Windows' own folder, so no other nvml.dll can be loaded.
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemory {
        size: u32,
        page_faults: u32,
        peak_working_set: usize,
        working_set: usize,
        quotas: [usize; 4],
        pagefile: usize,
        peak_pagefile: usize,
        private: usize,
    }

    #[repr(C)]
    #[derive(Default)]
    struct Performance {
        size: u32,
        commit_total: usize,
        commit_limit: usize,
        commit_peak: usize,
        physical_total: usize,
        physical_available: usize,
        system_cache: usize,
        kernel: [usize; 3],
        page_size: usize,
        counts: [u32; 3],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn QueryPerformanceCounter(ticks: *mut i64) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn K32GetProcessMemoryInfo(process: *mut c_void, memory: *mut ProcessMemory, size: u32) -> i32;
        fn K32GetPerformanceInfo(info: *mut Performance, size: u32) -> i32;
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(library: *mut c_void, name: *const u8) -> *mut c_void;
    }

    pub(super) fn ticks() -> Option<i64> {
        let mut ticks = 0;
        (unsafe { QueryPerformanceCounter(&mut ticks) } != 0).then_some(ticks)
    }

    /// Working set and private memory of a process.
    pub(super) fn process_mb(pid: u32) -> Option<(u64, u64)> {
        let mut memory = ProcessMemory::default();
        let size = std::mem::size_of::<ProcessMemory>() as u32;
        let read = unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() { return None; }
            let read = K32GetProcessMemoryInfo(process, &mut memory, size);
            CloseHandle(process);
            read
        };
        (read != 0).then_some((memory.working_set as u64 / MB, memory.private as u64 / MB))
    }

    /// Committed memory of the whole PC, and its free RAM.
    pub(super) fn system_mb() -> Option<(u64, u64)> {
        let mut info = Performance::default();
        let size = std::mem::size_of::<Performance>() as u32;
        if unsafe { K32GetPerformanceInfo(&mut info, size) } == 0 { return None; }
        let mb = |pages: usize| pages as u64 * info.page_size as u64 / MB;
        Some((mb(info.commit_total), mb(info.physical_available)))
    }

    type Device = *mut c_void;

    #[repr(C)]
    #[derive(Default)]
    struct Utilization { gpu: u32, memory: u32 }

    #[repr(C)]
    #[derive(Default)]
    struct Vram { version: u32, total: u64, reserved: u64, free: u64, used: u64 }

    /// NVIDIA's first card, as in the Activity Kit.
    pub(super) struct NvmlCard {
        device: Device,
        utilization: Option<unsafe extern "C" fn(Device, *mut Utilization) -> i32>,
        vram: Option<unsafe extern "C" fn(Device, *mut Vram) -> i32>,
        clock: Option<unsafe extern "C" fn(Device, i32, *mut u32) -> i32>,
        power: Option<unsafe extern "C" fn(Device, *mut u32) -> i32>,
        temperature: Option<unsafe extern "C" fn(Device, i32, *mut u32) -> i32>,
        shutdown: Option<unsafe extern "C" fn() -> i32>,
    }

    /// SAFETY: `F` must be the type of the function `name`. `None` when the library does not have it.
    unsafe fn find<F: Copy>(library: *mut c_void, name: &CStr) -> Option<F> {
        let address = GetProcAddress(library, name.as_ptr().cast());
        (!address.is_null()).then(|| std::mem::transmute_copy(&address))
    }

    impl NvmlCard {
        fn open() -> Option<Self> {
            let name: Vec<u16> = "nvml.dll\0".encode_utf16().collect();
            // SAFETY: the types below are those of nvml.h. The library stays loaded, so its functions stay valid.
            unsafe {
                let library = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
                if library.is_null() { return None; }
                let init: Option<unsafe extern "C" fn() -> i32> = find(library, c"nvmlInit_v2");
                let by_index: Option<unsafe extern "C" fn(u32, *mut Device) -> i32> = find(library, c"nvmlDeviceGetHandleByIndex_v2");
                let mut card = Self {
                    device: std::ptr::null_mut(),
                    utilization: find(library, c"nvmlDeviceGetUtilizationRates"),
                    vram: find(library, c"nvmlDeviceGetMemoryInfo_v2"),
                    clock: find(library, c"nvmlDeviceGetClockInfo"),
                    power: find(library, c"nvmlDeviceGetPowerUsage"),
                    temperature: find(library, c"nvmlDeviceGetTemperature"),
                    shutdown: None,
                };
                if init?() != 0 { return None; }
                card.shutdown = find(library, c"nvmlShutdown");
                (by_index?(0, &mut card.device) == 0).then_some(card)
            }
        }

        fn read(&self) -> Gpu {
            let number = |ask: &dyn Fn(*mut u32) -> Option<i32>| {
                let mut value = 0;
                (ask(&mut value) == Some(0)).then_some(value)
            };
            let (mut utilization, mut vram) = (Utilization::default(), Vram::default());
            vram.version = std::mem::size_of::<Vram>() as u32 | 2 << 24;
            // SAFETY: `device` came from the same library, and every pointer is to a value of the type it writes.
            unsafe {
                Gpu {
                    util_pct: self.utilization.filter(|ask| ask(self.device, &mut utilization) == 0).map(|_| utilization.gpu),
                    vram_mb: self.vram.filter(|ask| ask(self.device, &mut vram) == 0).map(|_| (vram.used / MB, vram.total / MB)),
                    core_mhz: number(&|value| self.clock.map(|ask| ask(self.device, 0, value))),
                    memory_mhz: number(&|value| self.clock.map(|ask| ask(self.device, 2, value))),
                    power_w: number(&|value| self.power.map(|ask| ask(self.device, value))).map(|milliwatts| (milliwatts + 500) / 1000),
                    temp_c: number(&|value| self.temperature.map(|ask| ask(self.device, 0, value))),
                }
            }
        }
    }

    impl Drop for NvmlCard {
        fn drop(&mut self) {
            if let Some(shutdown) = self.shutdown { unsafe { shutdown() }; }
        }
    }

    const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;
    const PDH_MORE_DATA: u32 = 0x8000_07D2;
    const PDH_FMT_DOUBLE: u32 = 0x200;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const IID_IDXGI_FACTORY1: Guid = Guid {
        data1: 0x770a_ae78,
        data2: 0xf26f,
        data3: 0x4dba,
        data4: [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87],
    };

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Luid {
        low_part: u32,
        high_part: i32,
    }

    #[repr(C)]
    struct DxgiAdapterDesc1 {
        description: [u16; 128],
        vendor_id: u32,
        device_id: u32,
        sub_sys_id: u32,
        revision: u32,
        dedicated_video_memory: usize,
        dedicated_system_memory: usize,
        shared_system_memory: usize,
        adapter_luid: Luid,
        flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct PdhItem {
        name: *const u16,
        status: u32,
        value: f64,
    }

    #[link(name = "pdh")]
    extern "system" {
        fn PdhOpenQueryW(source: *const u16, user: usize, query: *mut *mut c_void) -> u32;
        fn PdhAddEnglishCounterW(query: *mut c_void, path: *const u16, user: usize, counter: *mut *mut c_void) -> u32;
        fn PdhCollectQueryData(query: *mut c_void) -> u32;
        fn PdhGetFormattedCounterArrayW(counter: *mut c_void, format: u32, size: *mut u32, count: *mut u32, items: *mut PdhItem) -> u32;
        fn PdhCloseQuery(query: *mut c_void) -> u32;
    }

    /// SAFETY: `obj` must be a valid COM interface pointer. Slot 2 is `IUnknown::Release`.
    unsafe fn com_release(obj: *mut c_void) {
        if obj.is_null() { return; }
        let vtbl = *(obj as *const *const *const c_void);
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
        let _ = release(obj);
    }

    fn probe_primary_dxgi() -> Option<super::DxgiAdapterSummary> {
        let name: Vec<u16> = "dxgi.dll\0".encode_utf16().collect();
        // SAFETY: CreateDXGIFactory1 and vtable slots 2 (Release), 10 (GetDesc1), and 12 (EnumAdapters1) match Windows SDK dxgi.h.
        unsafe {
            let library = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
            if library.is_null() { return None; }
            let create: Option<unsafe extern "system" fn(*const Guid, *mut *mut c_void) -> i32> = find(library, c"CreateDXGIFactory1");
            let mut factory: *mut c_void = std::ptr::null_mut();
            if create?(&IID_IDXGI_FACTORY1, &mut factory) < 0 || factory.is_null() {
                return None;
            }
            let f_vtbl = *(factory as *const *const *const c_void);
            let enum_adapters1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = std::mem::transmute(*f_vtbl.add(12));
            let mut adapters = Vec::new();
            let mut idx = 0u32;
            loop {
                let mut adapter: *mut c_void = std::ptr::null_mut();
                if enum_adapters1(factory, idx, &mut adapter) < 0 || adapter.is_null() {
                    break;
                }
                let a_vtbl = *(adapter as *const *const *const c_void);
                let get_desc1: unsafe extern "system" fn(*mut c_void, *mut DxgiAdapterDesc1) -> i32 = std::mem::transmute(*a_vtbl.add(10));
                let mut desc: DxgiAdapterDesc1 = std::mem::zeroed();
                if get_desc1(adapter, &mut desc) >= 0 {
                    let is_software = (desc.flags & DXGI_ADAPTER_FLAG_SOFTWARE) != 0 || desc.vendor_id == 0x1414;
                    adapters.push(super::DxgiAdapterSummary {
                        dedicated_vram_mb: (desc.dedicated_video_memory as u64) / MB,
                        is_software,
                        luid_high: desc.adapter_luid.high_part,
                        luid_low: desc.adapter_luid.low_part,
                    });
                }
                com_release(adapter);
                idx += 1;
            }
            com_release(factory);
            let best = super::select_dxgi_adapter(&adapters)?;
            Some(adapters[best])
        }
    }

    pub(super) struct PdhDxgiCard {
        vram_total_mb: u64,
        luid_tag: String,
        query: *mut c_void,
        vram_counter: *mut c_void,
        util_counter: *mut c_void,
        engine_ready: bool,
    }

    impl PdhDxgiCard {
        fn open() -> Option<Self> {
            let primary = probe_primary_dxgi()?;
            let vram_path: Vec<u16> = "\\GPU Adapter Memory(*)\\Dedicated Usage\0".encode_utf16().collect();
            let util_path: Vec<u16> = "\\GPU Engine(*)\\Utilization Percentage\0".encode_utf16().collect();
            let mut query: *mut c_void = std::ptr::null_mut();
            let mut vram_counter: *mut c_void = std::ptr::null_mut();
            let mut util_counter: *mut c_void = std::ptr::null_mut();
            // SAFETY: PDH pointers are initialized on success and query is closed on Drop or failure.
            unsafe {
                if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 || query.is_null() {
                    return None;
                }
                let ok_vram = PdhAddEnglishCounterW(query, vram_path.as_ptr(), 0, &mut vram_counter) == 0;
                let ok_util = PdhAddEnglishCounterW(query, util_path.as_ptr(), 0, &mut util_counter) == 0;
                if !ok_vram && !ok_util {
                    PdhCloseQuery(query);
                    return None;
                }
                Some(Self {
                    vram_total_mb: primary.dedicated_vram_mb,
                    luid_tag: super::format_luid_tag(primary.luid_high, primary.luid_low),
                    query,
                    vram_counter: if ok_vram { vram_counter } else { std::ptr::null_mut() },
                    util_counter: if ok_util { util_counter } else { std::ptr::null_mut() },
                    engine_ready: false,
                })
            }
        }

        fn read_array(counter: *mut c_void) -> Option<Vec<(String, f64)>> {
            if counter.is_null() { return None; }
            // SAFETY: counter belongs to an open PDH query; buffer lives while decoding UTF-16 names.
            unsafe {
                let (mut size, mut count) = (0u32, 0u32);
                let mut room: Vec<PdhItem> = Vec::new();
                for _ in 0..4 {
                    let target = if room.is_empty() { std::ptr::null_mut() } else { room.as_mut_ptr() };
                    match PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, target) {
                        0 => {
                            let out = room.iter().take(count as usize)
                                .filter(|item| item.status <= 1 && !item.name.is_null())
                                .map(|item| {
                                    let len = (0..512).take_while(|at| *item.name.add(*at) != 0).count();
                                    let name = String::from_utf16_lossy(std::slice::from_raw_parts(item.name, len));
                                    (name, item.value)
                                })
                                .collect();
                            return Some(out);
                        }
                        PDH_MORE_DATA => {
                            let needed = (size as usize / std::mem::size_of::<PdhItem>()) + 1;
                            room = vec![PdhItem { name: std::ptr::null(), status: 0, value: 0.0 }; needed];
                        }
                        _ => return None,
                    }
                }
                None
            }
        }

        fn read(&mut self) -> Gpu {
            // SAFETY: `self.query` remains valid until Drop.
            if unsafe { PdhCollectQueryData(self.query) } != 0 {
                return Gpu::default();
            }
            let vram_used_mb = Self::read_array(self.vram_counter).and_then(|rows| {
                let refs: Vec<(&str, f64)> = rows.iter().map(|(n, v)| (n.as_str(), *v)).collect();
                super::pdh_vram_used_mb(&refs, Some(&self.luid_tag))
            });
            let util_pct = if std::mem::replace(&mut self.engine_ready, true) {
                Self::read_array(self.util_counter).and_then(|rows| {
                    let refs: Vec<(&str, f64)> = rows.iter().map(|(n, v)| (n.as_str(), *v)).collect();
                    super::pdh_gpu_util_pct(&refs, Some(&self.luid_tag))
                })
            } else {
                None
            };
            Gpu {
                util_pct,
                vram_mb: vram_used_mb.map(|used| (used, self.vram_total_mb)),
                ..Gpu::default()
            }
        }
    }

    impl Drop for PdhDxgiCard {
        fn drop(&mut self) {
            if !self.query.is_null() {
                // SAFETY: owned PDH query handle opened in `PdhDxgiCard::open`.
                unsafe { PdhCloseQuery(self.query); }
            }
        }
    }

    pub(super) enum Card {
        Nvml(NvmlCard),
        PdhDxgi(PdhDxgiCard),
    }

    impl Card {
        pub(super) fn open() -> Option<Self> {
            NvmlCard::open().map(Self::Nvml).or_else(|| PdhDxgiCard::open().map(Self::PdhDxgi))
        }

        pub(super) fn read(&mut self) -> Gpu {
            match self {
                Self::Nvml(card) => card.read(),
                Self::PdhDxgi(card) => card.read(),
            }
        }
    }
}

#[cfg(not(windows))]
mod sys {
    pub(super) struct Card;
    impl Card {
        pub(super) fn open() -> Option<Self> { None }
        pub(super) fn read(&mut self) -> super::Gpu { super::Gpu::default() }
    }
    pub(super) fn ticks() -> Option<i64> { None }
    pub(super) fn process_mb(_: u32) -> Option<(u64, u64)> { None }
    pub(super) fn system_mb() -> Option<(u64, u64)> { None }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memguard::ProcInfo;

    #[test]
    fn a_row_has_all_columns_and_empty_ones_for_missing_values() {
        let columns = HEADER.split(',').count();
        let full = Gpu { util_pct: Some(65), vram_mb: Some((6741, 16303)), core_mhz: Some(3142), memory_mhz: Some(15501), power_w: Some(106), temp_c: Some(41) };
        let line = row(Some((42, 11275, 19192)), Some((40181, 32516)), &full, &background::Reading { cpu: Some(3.04), gpu: None, programs: Vec::new() });
        assert_eq!(line.split(',').count(), columns, "{line}");
        assert!(line.ends_with(",42,11275,19192,40181,32516,65,6741,16303,3142,15501,106,41,3.0,"), "{line}");
        let empty = row(None, None, &Gpu::default(), &background::Reading::default());
        assert_eq!(empty.split(',').count(), columns, "{empty}");
        assert!(empty.ends_with(&",".repeat(13)), "{empty}");
    }

    #[test]
    fn only_what_the_runner_started_counts() {
        let process = |pid, parent_pid| ProcInfo { pid, parent_pid, name: String::new() };
        let all = [process(1, 0), process(10, 1), process(11, 10), process(12, 11), process(20, 1), process(10, 12)];
        assert_eq!(below(&all, 10), [11, 12]);
        assert!(below(&all, 20).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_running_program_is_read_until_the_stop() {
        let dir = crate::build_repairs::ScratchFolder::new("flightload").unwrap();
        let mut child = std::process::Command::new("ping.exe").args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        // This test is the parent of the ping, so the ping is what it started.
        let sampler = Sampler::start(std::process::id(), &dir.0).unwrap();
        std::thread::sleep(Duration::from_millis(4000));
        sampler.stop();
        let _ = child.kill();
        let _ = child.wait();
        let text = fs::read_to_string(dir.0.join(FILE)).unwrap();
        let rows: Vec<Vec<&str>> = text.lines().skip(1).map(|line| line.split(',').collect()).collect();
        assert!(rows.len() >= 2, "{text}");
        for row in &rows {
            for column in [0, 1, 2, 3, 5, 6] { assert!(row[column].parse::<u64>().is_ok_and(|value| value > 0), "column {column}: {text}"); }
        }
        assert!(rows[1][0].parse::<u64>().unwrap() > rows[0][0].parse::<u64>().unwrap());
    }

    /// Prints the readings, to compare them with nvidia-smi: `cargo test the_card_says -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn the_card_says() { println!("{:?}", sys::Card::open().map(|mut card| card.read())); }

    #[test]
    fn dxgi_adapter_selection_and_pdh_parsers_handle_non_nvidia_gpus() {
        let adapters = [
            DxgiAdapterSummary { dedicated_vram_mb: 0, is_software: true, luid_high: 0, luid_low: 1 },
            DxgiAdapterSummary { dedicated_vram_mb: 512, is_software: false, luid_high: 0, luid_low: 0x100 },
            DxgiAdapterSummary { dedicated_vram_mb: 16304, is_software: false, luid_high: 0, luid_low: 0xc5e3 },
        ];
        assert_eq!(select_dxgi_adapter(&adapters), Some(2));
        assert_eq!(format_luid_tag(0, 0xc5e3), "luid_0x00000000_0x0000c5e3");
        assert_eq!(select_dxgi_adapter(&adapters[..1]), None);

        let vram_rows = [
            ("luid_0x00000000_0x00000100_phys_0", 256.0 * 1024.0 * 1024.0),
            ("luid_0x00000000_0x0000C5E3_phys_0", 6144.0 * 1024.0 * 1024.0),
            ("luid_0x00000000_0x0000C5E3_phys_1", f64::NAN),
        ];
        assert_eq!(pdh_vram_used_mb(&vram_rows, Some("luid_0x00000000_0x0000c5e3")), Some(6144));
        assert_eq!(pdh_vram_used_mb(&vram_rows, Some("luid_0x00000000_0x00009999")), Some(6144));
        assert_eq!(pdh_vram_used_mb(&[("bad", -1.0)], None), None);

        let util_rows = [
            ("pid_100_luid_0x00000000_0x0000C5E3_phys_0_eng_0_engtype_3D", 45.4),
            ("pid_200_luid_0x00000000_0x0000C5E3_phys_0_eng_0_engtype_3D", 32.0),
            ("pid_200_luid_0x00000000_0x0000C5E3_phys_0_eng_1_engtype_Copy", 12.0),
            ("pid_300_luid_0x00000000_0x00000100_phys_0_eng_0_engtype_3D", 99.0),
        ];
        assert_eq!(pdh_gpu_util_pct(&util_rows, Some("luid_0x00000000_0x0000c5e3")), Some(77));
        assert_eq!(pdh_gpu_util_pct(&[("pid_1_luid_0x00000000_0x0000C5E3_phys_0_eng_0_engtype_3D", 140.0)], None), Some(100));
    }
}
