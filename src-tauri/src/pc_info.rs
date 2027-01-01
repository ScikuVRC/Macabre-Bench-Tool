//! `pc-info.json` for freecam results ZIPs, with the same fields the Activity Kit
//! writes in `results\pc-info.json`: CPU, GPUs and drivers, RAM, Windows,
//! laptop, PresentMon and kit date. No user name, PC name or serial numbers.

use std::sync::OnceLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hw_meta::{gpu_names_match, hidden_command, nvidia_smi_path, run_with_timeout_for, utf8_script, windows_tool};

const WMI_QUERY: &str = r#"$ErrorActionPreference = 'SilentlyContinue'
$cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
$gpus = @(Get-CimInstance Win32_VideoController | Where-Object { $_.Name -and $_.Name -notmatch 'Basic Display|Virtual|Remote' })
$os = Get-CimInstance Win32_OperatingSystem
$cs = Get-CimInstance Win32_ComputerSystem
$sticks = @(Get-CimInstance Win32_PhysicalMemory)
$speed = if ($sticks.Count -gt 0) { ($sticks | Measure-Object -Property Speed -Maximum).Maximum } else { $null }
$info = [ordered]@{
    cpu = if ($cpu -and $cpu.Name) { "$($cpu.Name)".Trim() } else { '' }
    cores = if ($cpu -and $cpu.NumberOfCores) { [int]$cpu.NumberOfCores } else { 0 }
    threads = if ($cpu -and $cpu.NumberOfLogicalProcessors) { [int]$cpu.NumberOfLogicalProcessors } else { 0 }
    gpus = @($gpus | ForEach-Object { [ordered]@{ name = "$($_.Name)".Trim(); driver = "$($_.DriverVersion)".Trim() } })
    ramBytes = if ($cs -and $cs.TotalPhysicalMemory) { [int64]$cs.TotalPhysicalMemory } else { [int64]0 }
    ramSpeedMhz = $speed
    windows = if ($os) { "$("$($os.Caption)".Trim()) $("$($os.Version)".Trim())".Trim() } else { '' }
    laptop = [bool](Get-CimInstance Win32_Battery -ErrorAction SilentlyContinue)
}
$info | ConvertTo-Json -Depth 4 -Compress"#;
const WMI_TIMEOUT: Duration = Duration::from_secs(12);
const NVIDIA_TIMEOUT: Duration = Duration::from_secs(5);
const KIT_SCRIPT: &str = include_str!("../../assets/activity-kit/scripts/pc_info.ps1");
const PRESENTMON_RELATIVE: &str = "tools/PresentMon.exe";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
struct GpuInfo {
    name: String,
    driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vram_mb: Option<u64>,
}

/// Same fields as the Activity Kit's `results\pc-info.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PcInfo {
    cpu: String,
    cores: u32,
    threads: u32,
    gpus: Vec<GpuInfo>,
    nvidia_smi: Option<String>,
    ram_gb: f64,
    ram_speed_mhz: Option<u32>,
    windows: String,
    laptop: bool,
    present_mon: bool,
    kit_date: String,
}

#[derive(Clone, Default)]
struct Base {
    cpu: String,
    cores: u32,
    threads: u32,
    gpus: Vec<GpuInfo>,
    nvidia_smi: Option<String>,
    ram_gb: f64,
    ram_speed_mhz: Option<u32>,
    windows: String,
    laptop: bool,
}

impl PcInfo {
    pub(crate) fn collect(project: &Value) -> Self {
        let base = base();
        Self {
            cpu: base.cpu.clone(),
            cores: base.cores,
            threads: base.threads,
            gpus: base.gpus.clone(),
            nvidia_smi: base.nvidia_smi.clone(),
            ram_gb: base.ram_gb,
            ram_speed_mhz: base.ram_speed_mhz,
            windows: base.windows.clone(),
            laptop: base.laptop,
            present_mon: present_mon_available(project),
            kit_date: kit_date().to_string(),
        }
    }
}

fn present_mon_available(project: &Value) -> bool {
    crate::find_bundled_assets_root(project)
        .map(|root| root.join(crate::KIT_DIR).join(PRESENTMON_RELATIVE).is_file())
        .unwrap_or(false)
}

fn kit_date() -> &'static str {
    static DATE: OnceLock<String> = OnceLock::new();
    DATE.get_or_init(|| kit_date_from_script(KIT_SCRIPT).unwrap_or_default())
        .as_str()
}

fn kit_date_from_script(script: &str) -> Option<String> {
    for line in script.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("kitDate") {
            let rest = rest.trim_start().strip_prefix('=')?.trim();
            let quote = rest.chars().next()?;
            if quote != '\'' && quote != '"' {
                return None;
            }
            return rest[1..]
                .split(quote)
                .next()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
        }
    }
    None
}

/// Only a reading that worked is kept: Windows can answer too late just after a start.
fn base() -> Base {
    static CACHE: OnceLock<Base> = OnceLock::new();
    if let Some(base) = CACHE.get() { return base.clone(); }
    let base = probe();
    if base.cpu.is_empty() { return base; }
    CACHE.get_or_init(|| base).clone()
}

/// This PC for the cards of the Benchmarks page, under the names of a result's system specification.
/// Empty when Windows gave no answer.
pub(crate) fn pc_spec_sync() -> Value {
    spec_of(&base())
}

fn spec_of(base: &Base) -> Value {
    let mut spec = serde_json::Map::new();
    let mut put = |key: &str, value: &str| if !value.is_empty() { spec.insert(key.to_string(), value.into()); };
    put("CPU Model", &base.cpu);
    put("OS Name", &base.windows);
    if let Some(gpu) = base.gpus.first() {
        put("GPU Model", &gpu.name);
        let memory = nvidia_smi_lines(base.nvidia_smi.as_deref()).into_iter()
            .find(|(name, _)| gpu_names_match(&gpu.name, name)).and_then(|(_, memory)| memory)
            .or_else(|| gpu.vram_mb.filter(|&mb| mb > 0).map(|mb| mb as f64));
        if let Some(mb) = memory { spec.insert("GPU Memory (MB)".to_string(), mb.into()); }
    }
    if base.ram_gb > 0.0 { spec.insert("System Memory (GB)".to_string(), base.ram_gb.into()); }
    Value::Object(spec)
}

fn probe() -> Base {
    #[cfg(target_os = "linux")]
    return linux::probe();
    #[cfg(not(target_os = "linux"))]
    windows_probe()
}

#[cfg(any(target_os = "linux", test))]
// With its path, because meridian-audit takes this file into its own folder.
#[path = "pc_info/linux.rs"]
mod linux;

#[cfg_attr(target_os = "linux", allow(dead_code))]
fn windows_probe() -> Base {
    let mut base = probe_wmi().unwrap_or_default();
    base.nvidia_smi = probe_nvidia_smi();
    #[cfg(windows)]
    let dxgi = probe_dxgi_gpus();
    #[cfg(not(windows))]
    let dxgi = Vec::new();
    base.gpus = real_gpus_first(merge_dxgi_gpus(std::mem::take(&mut base.gpus), dxgi), base.nvidia_smi.as_deref());
    base
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn decode_utf16_z(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn merge_dxgi_gpus(mut wmi: Vec<GpuInfo>, dxgi: Vec<GpuInfo>) -> Vec<GpuInfo> {
    if wmi.is_empty() {
        return dxgi;
    }
    let mut matched = vec![false; dxgi.len()];
    for gpu in &mut wmi {
        if let Some((idx, src)) = dxgi.iter().enumerate().find(|(idx, d)| !matched[*idx] && gpu_names_match(&gpu.name, &d.name)) {
            matched[idx] = true;
            if gpu.vram_mb.is_none() {
                gpu.vram_mb = src.vram_mb;
            }
            if gpu.driver.is_none() {
                gpu.driver = src.driver.clone();
            }
        }
    }
    for (idx, src) in dxgi.into_iter().enumerate() {
        if !matched[idx] {
            wmi.push(src);
        }
    }
    wmi
}

#[cfg(windows)]
fn probe_dxgi_gpus() -> Vec<GpuInfo> {
    use std::ffi::{c_void, CStr};

    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0800;
    const DXGI_ADAPTER_FLAG_SOFTWARE: u32 = 2;
    const KEY_READ: u32 = 0x0002_0019;
    const REG_SZ: u32 = 1;
    const MB: u64 = 1024 * 1024;
    let hkey_local_machine: *mut c_void = 0x8000_0002u32 as i32 as isize as *mut c_void;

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

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(library: *mut c_void, name: *const u8) -> *mut c_void;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegOpenKeyExW(key: *mut c_void, subkey: *const u16, options: u32, sam_desired: u32, result: *mut *mut c_void) -> i32;
        fn RegQueryValueExW(key: *mut c_void, value_name: *const u16, reserved: *mut u32, value_type: *mut u32, data: *mut u8, data_len: *mut u32) -> i32;
        fn RegCloseKey(key: *mut c_void) -> i32;
    }

    unsafe fn find<F: Copy>(library: *mut c_void, name: &CStr) -> Option<F> {
        let addr = GetProcAddress(library, name.as_ptr().cast());
        (!addr.is_null()).then(|| std::mem::transmute_copy(&addr))
    }

    unsafe fn com_release(obj: *mut c_void) {
        if obj.is_null() { return; }
        let vtbl = *(obj as *const *const *const c_void);
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
        let _ = release(obj);
    }

    unsafe fn query_reg_sz(hkey: *mut c_void, name: &str) -> Option<String> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        let mut val_type = 0u32;
        let mut byte_len = 0u32;
        if RegQueryValueExW(hkey, wide.as_ptr(), std::ptr::null_mut(), &mut val_type, std::ptr::null_mut(), &mut byte_len) != 0
            || val_type != REG_SZ
            || byte_len < 2
        {
            return None;
        }
        let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
        if RegQueryValueExW(hkey, wide.as_ptr(), std::ptr::null_mut(), &mut val_type, buf.as_mut_ptr().cast(), &mut byte_len) != 0
            || val_type != REG_SZ
        {
            return None;
        }
        Some(decode_utf16_z(&buf))
    }

    unsafe fn lookup_driver_version(hklm: *mut c_void, vendor_id: u32, device_id: u32) -> Option<String> {
        let needle = format!("ven_{vendor_id:04x}&dev_{device_id:04x}");
        for idx in 0..16u32 {
            let subkey: Vec<u16> = format!(
                "SYSTEM\\CurrentControlSet\\Control\\Class\\{{4d36e968-e325-11ce-bfc1-08002be10318}}\\{idx:04}\0"
            ).encode_utf16().collect();
            let mut hkey: *mut c_void = std::ptr::null_mut();
            if RegOpenKeyExW(hklm, subkey.as_ptr(), 0, KEY_READ, &mut hkey) != 0 || hkey.is_null() {
                continue;
            }
            let matched = query_reg_sz(hkey, "MatchingDeviceId")
                .is_some_and(|m| m.to_ascii_lowercase().contains(&needle));
            let version = if matched {
                query_reg_sz(hkey, "DriverVersion").filter(|s| !s.is_empty())
            } else {
                None
            };
            RegCloseKey(hkey);
            if version.is_some() {
                return version;
            }
        }
        None
    }

    let name: Vec<u16> = "dxgi.dll\0".encode_utf16().collect();
    // SAFETY: DXGI vtable slots (2 Release, 10 GetDesc1, 12 EnumAdapters1) and Win32 Registry APIs match Windows SDK headers.
    unsafe {
        let library = LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if library.is_null() { return Vec::new(); }
        let Some(create): Option<unsafe extern "system" fn(*const Guid, *mut *mut c_void) -> i32> = find(library, c"CreateDXGIFactory1") else {
            return Vec::new();
        };
        let mut factory: *mut c_void = std::ptr::null_mut();
        if create(&IID_IDXGI_FACTORY1, &mut factory) < 0 || factory.is_null() {
            return Vec::new();
        }
        let f_vtbl = *(factory as *const *const *const c_void);
        let enum_adapters1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = std::mem::transmute(*f_vtbl.add(12));
        let mut out = Vec::new();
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
                let gpu_name = decode_utf16_z(&desc.description);
                if !is_software && !gpu_name.is_empty() {
                    let driver = if desc.vendor_id != 0 || desc.device_id != 0 {
                        lookup_driver_version(hkey_local_machine, desc.vendor_id, desc.device_id)
                    } else {
                        None
                    };
                    let vram = (desc.dedicated_video_memory as u64) / MB;
                    out.push(GpuInfo {
                        name: gpu_name,
                        driver,
                        vram_mb: (vram > 0).then_some(vram),
                    });
                }
            }
            com_release(adapter);
            idx += 1;
        }
        com_release(factory);
        out
    }
}

/// Whoever reads the file may take the first adapter for the graphics card, and Windows can list the display driver of a
/// remote desktop or streaming program before it. Such adapters are left out when there is a real one, and the card that
/// NVIDIA's own program names, or else the only card beside integrated graphics, goes first.
fn real_gpus_first(gpus: Vec<GpuInfo>, nvidia_smi: Option<&str>) -> Vec<GpuInfo> {
    if !gpus.iter().any(|gpu| gpu_is_candidate(&gpu.name)) { return gpus; }
    let mut real: Vec<GpuInfo> = gpus.into_iter().filter(|gpu| gpu_is_candidate(&gpu.name)).collect();
    let values: Vec<Value> = real.iter().map(|gpu| serde_json::json!({"name": gpu.name})).collect();
    if let ReportedGpu::One(card) = pick_reported_gpu(&values, nvidia_smi, None, None) {
        real.sort_by_key(|gpu| card["name"] != gpu.name.as_str());
    }
    real
}

fn probe_wmi() -> Option<Base> {
    let mut command = hidden_command(&windows_tool("powershell"));
    command
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-Command")
        .arg(utf8_script(WMI_QUERY));
    let output = run_with_timeout_for(command, WMI_TIMEOUT)?;
    parse_wmi_json(&output)
}

fn probe_nvidia_smi() -> Option<String> {
    let path = if cfg!(target_os = "linux") { "nvidia-smi".into() } else { nvidia_smi_path()? };
    let mut command = hidden_command(&path);
    command
        .arg("--query-gpu=name,memory.total,driver_version")
        .arg("--format=csv,noheader");
    let output = run_with_timeout_for(command, NVIDIA_TIMEOUT)?;
    let trimmed = output.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn number_u32(value: Option<&Value>) -> Option<u32> {
    match value? {
        Value::Number(number) => number
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .or_else(|| number.as_f64().filter(|v| v.is_finite() && *v >= 0.0).map(|v| v.round() as u32)),
        Value::String(text) => text.trim().parse::<u32>().ok(),
        _ => None,
    }
}

fn number_f64(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn parse_gpu(value: &Value) -> Option<GpuInfo> {
    let object = value.as_object()?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())?
        .to_string();
    let driver = object
        .get("driver")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|driver| !driver.is_empty())
        .map(str::to_string);
    Some(GpuInfo { name, driver, vram_mb: None })
}

fn parse_gpus(value: Option<&Value>) -> Vec<GpuInfo> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(parse_gpu).collect(),
        Some(object @ Value::Object(_)) => parse_gpu(object).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// The adapter a results screen should name as the GPU that ran the game.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ReportedGpu {
    /// One adapter, identified.
    One(Value),
    /// Several adapters and no evidence which one rendered: surface them all by name
    /// instead of silently reporting whichever enumerated first.
    Ambiguous(Vec<String>),
    /// No adapter recorded at all.
    None,
}

fn gpu_is_virtual(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["basic display", "virtual", "remote"].iter().any(|mark| lower.contains(mark))
}

/// A real-vendor adapter (the old vendor keyword test), excluding virtual ones.
fn gpu_is_candidate(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !gpu_is_virtual(name)
        && ["nvidia", "geforce", "amd", "radeon", "intel"].iter().any(|vendor| lower.contains(*vendor))
}

/// Whether the name denotes a discrete (card) GPU rather than integrated graphics.
/// Integrated parts it must not claim: Intel UHD/HD/Iris, AMD Radeon(TM) Graphics and
/// Vega iGPUs, which share a chip with the CPU and never render a game on their own.
pub(crate) fn is_discrete_gpu_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("geforce")
        || lower.contains("nvidia")
        || lower.contains("quadro")
        || lower.contains("radeon rx")
        || lower.contains("rx vega")
        || lower.contains("intel arc a")
        || lower.contains("intel arc b")
        // RTX/GTX alone, without the GeForce/NVIDIA words.
        || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| ["rtx", "gtx"].contains(&word))
}

/// `(name, memory MiB)` per line of an `nvidia-smi --query-gpu=name,memory.total,...` output.
fn nvidia_smi_lines(text: Option<&str>) -> Vec<(String, Option<f64>)> {
    let Some(text) = text else { return Vec::new() };
    text.lines().filter_map(|line| {
        let mut fields = line.split(',').map(str::trim);
        let name = fields.next().filter(|name| !name.is_empty())?.to_string();
        let memory = fields.next()
            .and_then(|field| field.split_whitespace().next())
            .and_then(|number| number.parse::<f64>().ok());
        Some((name, memory))
    }).collect()
}

/// Pick the adapter to report for a run, fail-closed. WMI list order is enumeration
/// order, not rendering order, so index 0 is never trusted when several real adapters
/// are present. Evidence, strongest first: a candidate whose `nvidiaSmi` memory total
/// matches the VRAM the run measured, a candidate named by the run's own records
/// (hw-meta `gpu_name`, then `nvidiaSmi`), and finally the sole discrete candidate
/// when every other candidate is integrated graphics. Anything else is `Ambiguous`.
pub(crate) fn pick_reported_gpu(gpus: &[Value], nvidia_smi: Option<&str>, hw_gpu_name: Option<&str>, vram_mb: Option<f64>) -> ReportedGpu {
    let named = |index: usize| gpus[index].get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let candidates: Vec<usize> = gpus.iter().enumerate()
        .map(|(index, _)| index)
        .filter(|&index| gpu_is_candidate(&named(index)))
        .collect();
    if candidates.is_empty() {
        return match gpus.len() {
            0 => ReportedGpu::None,
            1 => ReportedGpu::One(gpus[0].clone()),
            _ => ReportedGpu::Ambiguous(gpus.iter().map(|gpu| gpu.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string()).collect()),
        };
    }
    let one = |index: usize| ReportedGpu::One(gpus[index].clone());
    let smi = nvidia_smi_lines(nvidia_smi);
    // The run measured a total VRAM: the NVIDIA adapter whose total matches it is the
    // one the run's monitoring saw. MiB and MB readings of the same card differ by
    // about 5%, hence the tolerance.
    if let Some(vram) = vram_mb.filter(|vram| *vram > 0.0) {
        let matched: Vec<usize> = candidates.iter().copied().filter(|&index| {
            smi.iter().any(|(name, memory)| {
                gpu_names_match(&named(index), name)
                    && memory.is_some_and(|memory| (memory - vram).abs() <= (memory * 0.06).max(64.0))
            })
        }).collect();
        if let [index] = matched.as_slice() { return one(*index); }
    }
    // Names the run itself recorded for its GPU.
    let mut evidence: Vec<&str> = Vec::new();
    if let Some(name) = hw_gpu_name.filter(|name| !name.trim().is_empty()) { evidence.push(name); }
    evidence.extend(smi.iter().map(|(name, _)| name.as_str()));
    let matched: Vec<usize> = candidates.iter().copied()
        .filter(|&index| evidence.iter().any(|name| gpu_names_match(&named(index), name)))
        .collect();
    if let [index] = matched.as_slice() { return one(*index); }
    // No evidence: a sole discrete card beside integrated graphics is unambiguous.
    let discrete: Vec<usize> = candidates.iter().copied().filter(|&index| is_discrete_gpu_name(&named(index))).collect();
    if let [index] = discrete.as_slice() { return one(*index); }
    if discrete.is_empty() && candidates.len() == 1 { return one(candidates[0]); }
    ReportedGpu::Ambiguous(candidates.iter().map(|&index| named(index)).collect())
}

fn parse_wmi_json(raw: &str) -> Option<Base> {
    let text = raw.trim_start_matches('\u{feff}').trim();
    let value: Value = serde_json::from_str(text).ok()?;
    let object = value.as_object()?;
    let text_at = |key: &str| object.get(key).and_then(Value::as_str).unwrap_or("").trim().to_string();
    let ram_bytes = number_f64(object.get("ramBytes"));
    let ram_gb = ((ram_bytes / (1024.0 * 1024.0 * 1024.0)) * 10.0).round() / 10.0;
    Some(Base {
        cpu: text_at("cpu"),
        cores: number_u32(object.get("cores")).unwrap_or(0),
        threads: number_u32(object.get("threads")).unwrap_or(0),
        gpus: parse_gpus(object.get("gpus")),
        nvidia_smi: None,
        ram_gb,
        ram_speed_mhz: number_u32(object.get("ramSpeedMhz")),
        windows: text_at("windows"),
        laptop: object.get("laptop").and_then(Value::as_bool).unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn kit_date_is_read_from_the_bundled_kit_script() {
        assert_eq!(kit_date_from_script("\n    kitDate = '2026-12-19'\n"), Some("2026-12-19".to_string()));
        assert_eq!(kit_date_from_script("kitDate = \"2027-01-02\""), Some("2027-01-02".to_string()));
        assert_eq!(kit_date_from_script("nope"), None);
        assert_eq!(kit_date(), "2026-12-24");
    }

    #[test]
    fn parses_kit_style_wmi_json() {
        let raw = r#"{"cpu":"AMD Ryzen 9 7950X 16-Core Processor","cores":16,"threads":32,"gpus":[{"name":"NVIDIA GeForce RTX 5070","driver":"32.0.16.2147"},{"name":"JZFSDisplayDriver Device","driver":"13.54.7.798"}],"ramBytes":33930254336,"ramSpeedMhz":6200,"windows":"Microsoft Windows 11 Pro 10.0.26300","laptop":false}"#;
        let base = parse_wmi_json(raw).expect("valid pc info");
        assert_eq!(base.cpu, "AMD Ryzen 9 7950X 16-Core Processor");
        assert_eq!((base.cores, base.threads), (16, 32));
        assert_eq!(base.gpus.len(), 2);
        assert_eq!(base.gpus[0].name, "NVIDIA GeForce RTX 5070");
        assert_eq!(base.gpus[0].driver.as_deref(), Some("32.0.16.2147"));
        assert_eq!(base.ram_gb, 31.6);
        assert_eq!(base.ram_speed_mhz, Some(6200));
        assert_eq!(base.windows, "Microsoft Windows 11 Pro 10.0.26300");
        assert!(!base.laptop);
    }

    #[test]
    fn wmi_json_tolerates_single_gpu_and_missing_speed() {
        let raw = r#"{"cpu":"CPU","cores":"8","threads":16,"gpus":{"name":"GPU","driver":""},"ramBytes":17179869184,"ramSpeedMhz":null,"windows":"Windows","laptop":true}"#;
        let base = parse_wmi_json(raw).expect("valid pc info");
        assert_eq!((base.cores, base.threads), (8, 16));
        assert_eq!(base.gpus.len(), 1);
        assert_eq!(base.gpus[0].driver, None);
        assert_eq!(base.ram_gb, 16.0);
        assert_eq!(base.ram_speed_mhz, None);
        assert!(base.laptop);
    }

    #[test]
    fn the_page_gets_this_pc_without_any_result() {
        let mut base = Base { cpu: "CPU".into(), gpus: vec![GpuInfo { name: "NVIDIA GeForce RTX 5070".into(), driver: None, vram_mb: None }],
            nvidia_smi: Some("NVIDIA GeForce RTX 5070, 12227 MiB, 617.70".into()), ram_gb: 31.6, windows: "Windows 11".into(), ..Base::default() };
        assert_eq!(spec_of(&base), json!({"CPU Model": "CPU", "GPU Model": "NVIDIA GeForce RTX 5070", "GPU Memory (MB)": 12227.0,
            "System Memory (GB)": 31.6, "OS Name": "Windows 11"}));
        base.gpus[0].name = "AMD Radeon RX 7900 XTX".into();
        assert_eq!(spec_of(&base).get("GPU Memory (MB)"), None, "another card's memory");
        base.gpus[0] = GpuInfo { name: "AMD Radeon RX 9070 XT".into(), driver: Some("32.0.13031".into()), vram_mb: Some(16304) };
        base.nvidia_smi = None;
        assert_eq!(spec_of(&base).get("GPU Memory (MB)"), Some(&json!(16304.0)));
        assert_eq!(spec_of(&Base::default()), json!({}));
    }

    #[test]
    fn dxgi_merge_and_utf16_decoding_enrich_non_nvidia_gpus() {
        let utf16: Vec<u16> = "AMD Radeon RX 9070 XT  \0junk".encode_utf16().collect();
        assert_eq!(decode_utf16_z(&utf16), "AMD Radeon RX 9070 XT");

        let wmi = vec![GpuInfo { name: "AMD Radeon RX 9070 XT".into(), driver: None, vram_mb: None }];
        let dxgi = vec![
            GpuInfo { name: "AMD Radeon RX 9070 XT".into(), driver: Some("32.0.13031".into()), vram_mb: Some(16304) },
            GpuInfo { name: "Intel Arc B580".into(), driver: Some("32.0.101".into()), vram_mb: Some(12288) },
        ];
        let merged = merge_dxgi_gpus(wmi, dxgi.clone());
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].vram_mb, Some(16304));
        assert_eq!(merged[0].driver.as_deref(), Some("32.0.13031"));
        assert_eq!(merged[1].name, "Intel Arc B580");
        assert_eq!(merge_dxgi_gpus(Vec::new(), dxgi.clone()), dxgi);
    }

    #[test]
    fn the_real_card_is_the_first_one() {
        let order = |names: &[&str], smi: Option<&str>| real_gpus_first(names.iter().map(|name| GpuInfo { name: name.to_string(), driver: None, vram_mb: None }).collect(), smi)
            .into_iter().map(|gpu| gpu.name).collect::<Vec<_>>();
        let card = "NVIDIA GeForce RTX 5070";
        assert_eq!(order(&["JZFSDisplayDriver Device", card], Some("NVIDIA GeForce RTX 5070, 12227 MiB, 617.70")), [card]);
        assert_eq!(order(&["JZFSDisplayDriver Device", card], None), [card]);
        assert_eq!(order(&["AMD Radeon(TM) Graphics", card], None), [card, "AMD Radeon(TM) Graphics"]);
        assert_eq!(order(&["AMD Radeon RX 7900 XTX", card], None), ["AMD Radeon RX 7900 XTX", card], "nothing says which one");
        assert_eq!(order(&["Some new adapter"], None), ["Some new adapter"]);
    }

    #[test]
    fn amd_first_dual_gpu_picks_the_nvidia_card() {
        // AMD integrated graphics enumerates first; the old first-vendor-match picked it.
        // With an NVIDIA card beside it and no other evidence, the sole discrete card wins.
        let gpus = vec![
            json!({"name": "AMD Radeon(TM) Vega 8 Graphics", "driver": "31.0.1"}),
            json!({"name": "NVIDIA GeForce RTX 4070", "driver": "32.0.16"}),
        ];
        assert_eq!(pick_reported_gpu(&gpus, None, None, None),
            ReportedGpu::One(json!({"name": "NVIDIA GeForce RTX 4070", "driver": "32.0.16"})));
    }

    #[test]
    fn two_discrete_cards_without_evidence_are_ambiguous() {
        // AMD discrete first again: neither index 0 nor the vendor order may decide.
        let gpus = vec![
            json!({"name": "AMD Radeon RX 7900 XTX", "driver": "31.0.2"}),
            json!({"name": "NVIDIA GeForce RTX 4070", "driver": "32.0.16"}),
        ];
        assert_eq!(pick_reported_gpu(&gpus, None, None, None),
            ReportedGpu::Ambiguous(vec!["AMD Radeon RX 7900 XTX".to_string(), "NVIDIA GeForce RTX 4070".to_string()]));
        // The run's own nvidiaSmi record names the NVIDIA card: evidence decides.
        let smi = "NVIDIA GeForce RTX 4070, 12282 MiB, 32.0.16.1047";
        assert_eq!(pick_reported_gpu(&gpus, Some(smi), None, None),
            ReportedGpu::One(json!({"name": "NVIDIA GeForce RTX 4070", "driver": "32.0.16"})));
    }

    #[test]
    fn measured_vram_identifies_the_rendering_card() {
        // Two NVIDIA cards: the recorded hw-meta name is the first enumerated one, but
        // the run measured the second card's VRAM total, so the second card is reported.
        let gpus = vec![
            json!({"name": "NVIDIA GeForce RTX 4070", "driver": "32.0.16"}),
            json!({"name": "NVIDIA GeForce RTX 4080", "driver": "32.0.16"}),
        ];
        let smi = "NVIDIA GeForce RTX 4070, 12282 MiB, 32.0.16.1047\nNVIDIA GeForce RTX 4080, 16384 MiB, 32.0.16.1047";
        assert_eq!(pick_reported_gpu(&gpus, Some(smi), Some("NVIDIA GeForce RTX 4070"), Some(16384.0)),
            ReportedGpu::One(json!({"name": "NVIDIA GeForce RTX 4080", "driver": "32.0.16"})));
    }

    #[test]
    fn pc_info_json_uses_the_kit_field_names() {
        let info = PcInfo {
            cpu: "CPU".to_string(),
            cores: 8,
            threads: 16,
            gpus: vec![GpuInfo { name: "GPU".to_string(), driver: Some("1.2".to_string()), vram_mb: None }],
            nvidia_smi: Some("GPU, 8192 MiB, 1.2".to_string()),
            ram_gb: 32.0,
            ram_speed_mhz: Some(6000),
            windows: "Windows".to_string(),
            laptop: false,
            present_mon: true,
            kit_date: "2026-12-19".to_string(),
        };
        let value = serde_json::to_value(&info).expect("serialize");
        assert_eq!(value["cpu"], json!("CPU"));
        assert_eq!(value["gpus"][0]["driver"], json!("1.2"));
        assert_eq!(value["nvidiaSmi"], json!("GPU, 8192 MiB, 1.2"));
        assert_eq!(value["ramGb"], json!(32.0));
        assert_eq!(value["ramSpeedMhz"], json!(6000));
        assert_eq!(value["presentMon"], json!(true));
        assert_eq!(value["kitDate"], json!("2026-12-19"));
        assert_eq!(value.as_object().map(|o| o.len()), Some(11));
    }
}
