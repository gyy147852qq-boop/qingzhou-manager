// sys.rs —— Win32 底层：性能采样、进程列表、垃圾清理、磁盘整理
#![allow(dead_code)]
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, FILETIME, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    DEVICE_SEEK_PENALTY_DESCRIPTOR, STORAGE_PROPERTY_QUERY, VOLUME_DISK_EXTENTS, IOCTL_STORAGE_QUERY_PROPERTY,
    PropertyStandardQuery, StorageDeviceSeekPenaltyProperty,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorCount, GetProcessTimes, GetSystemTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
};
use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, SHEmptyRecycleBinW, ShellExecuteW};

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const MB: f64 = 1024.0 * 1024.0;
pub const GB: f64 = MB * 1024.0;

// ------------------------------------------------------------------ 通用小工具

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn fmt_size(b: f64) -> String {
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= 1024.0 {
        format!("{:.0} KB", b / 1024.0)
    } else {
        format!("{:.0} B", b)
    }
}

// ------------------------------------------------------------------ 消息定义

#[derive(Clone, Copy, Default)]
pub struct Sample {
    pub cpu: f32,
    pub gpu: f32,
    pub gpu_temp: f32,
    pub gpu_has: bool,
    pub vram_used_mb: f64,
    pub vram_total_mb: f64,
    pub mem_pct: f32,
    pub mem_used_gb: f64,
    pub mem_total_gb: f64,
    pub cpu_cores: u32,
}

#[derive(Clone, Default)]
pub struct ProcInfo {
    pub pid: u32,
    pub name: String,
    pub cpu: f32,
    pub mem_mb: f64,
}

#[derive(Clone, Debug)]
pub struct BigFile {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub modified: String,
}

#[derive(Clone, Debug, Default)]
pub struct MoveReport {
    pub moved: usize,
    pub freed: u64,
    /// 压缩迁移后写入目标盘的压缩包总大小（普通迁移为 0）
    pub packed: u64,
    pub failed: Vec<String>,
}

pub enum Msg {
    Sample(Sample),
    Details(Vec<crate::tm::ProcDetail>),
    Perf(crate::tm::PerfSnap),
    Hw(String),
    Procs(Vec<ProcInfo>),
    JunkProgress(String),
    JunkRow(usize, u64),
    JunkDone,
    JunkCleanProgress(String),
    JunkCleanRow(usize, u64),
    JunkCleanDone(u64),
    BigProgress(u64, u64),
    BigDone(Vec<BigFile>),
    MoveProgress(usize, usize, String),
    MoveDone(MoveReport),
    /// 目录占用扫描：已扫目录数 / 总目录数 / 当前目录
    DirProgress(usize, usize, String),
    DirDone(Vec<(String, u64)>, bool),
}

// ------------------------------------------------------------------ 基础系统信息

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin() != 0 }
}

fn ft(f: &FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | (f.dwLowDateTime as u64)
}

fn read_cpu_times() -> (u64, u64, u64) {
    unsafe {
        let mut idle: FILETIME = std::mem::zeroed();
        let mut kern: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        if GetSystemTimes(&mut idle, &mut kern, &mut user) == 0 {
            return (0, 0, 0);
        }
        (ft(&idle), ft(&kern), ft(&user))
    }
}

fn cpu_pct(prev: (u64, u64, u64), cur: (u64, u64, u64)) -> f32 {
    let dk = cur.1.saturating_sub(prev.1);
    let du = cur.2.saturating_sub(prev.2);
    let di = cur.0.saturating_sub(prev.0);
    let total = dk + du;
    if total == 0 {
        return 0.0;
    }
    let busy = total.saturating_sub(di);
    ((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
}

fn mem_info() -> (f32, f64, f64) {
    unsafe {
        let mut ms: MEMORYSTATUSEX = std::mem::zeroed();
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut ms) != 0 {
            let tot = ms.ullTotalPhys as f64 / GB;
            let avail = ms.ullAvailPhys as f64 / GB;
            return (ms.dwMemoryLoad as f32, tot - avail, tot);
        }
    }
    (0.0, 0.0, 0.0)
}

fn reg_sz(subkey: &str, value: &str) -> Option<String> {
    let sub = wide(subkey);
    let val = wide(value);
    let mut buf = [0u16; 512];
    let mut sz = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            sub.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut sz,
        )
    };
    if r == 0 {
        let n = ((sz as usize) / 2).min(buf.len());
        let end = buf[..n].iter().position(|&c| c == 0).unwrap_or(n);
        let s = String::from_utf16_lossy(&buf[..end]).trim().to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

pub fn cpu_name() -> String {
    reg_sz(
        "HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0",
        "ProcessorNameString",
    )
    .unwrap_or_else(|| "未知处理器".to_string())
}

#[derive(Clone, Default)]
struct GpuSample {
    has: bool,
    name: String,
    util: f32,
    temp: f32,
    used: f64,
    total: f64,
}

fn nvidia_smi() -> GpuSample {
    let out = std::process::Command::new("nvidia-smi")
        .args([
            "--query-gpu=name,utilization.gpu,temperature.gpu,memory.used,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            let s = String::from_utf8_lossy(&o.stdout);
            if let Some(line) = s.lines().find(|l| !l.trim().is_empty()) {
                let parts: Vec<&str> = line.split(',').map(|x| x.trim()).collect();
                if parts.len() >= 5 {
                    return GpuSample {
                        has: true,
                        name: parts[0].to_string(),
                        util: parts[1].parse::<f32>().unwrap_or(0.0),
                        temp: parts[2].parse::<f32>().unwrap_or(-1.0),
                        used: parts[3].parse::<f64>().unwrap_or(0.0),
                        total: parts[4].parse::<f64>().unwrap_or(0.0),
                    };
                }
            }
        }
    }
    GpuSample {
        has: false,
        name: String::new(),
        util: 0.0,
        temp: -1.0,
        used: 0.0,
        total: 0.0,
    }
}

// ------------------------------------------------------------------ 进程列表

fn proc_cpu_ticks(pid: u32) -> u64 {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return 0;
        }
        let mut c: FILETIME = std::mem::zeroed();
        let mut e: FILETIME = std::mem::zeroed();
        let mut k: FILETIME = std::mem::zeroed();
        let mut u: FILETIME = std::mem::zeroed();
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u);
        CloseHandle(h);
        if ok == 0 {
            0
        } else {
            ft(&k).saturating_add(ft(&u))
        }
    }
}

fn proc_mem_mb(pid: u32) -> f64 {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid);
        if h.is_null() {
            return 0.0;
        }
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let ok = K32GetProcessMemoryInfo(h, &mut pmc, pmc.cb);
        CloseHandle(h);
        if ok == 0 {
            0.0
        } else {
            pmc.WorkingSetSize as f64 / MB
        }
    }
}

pub fn kill_pid(pid: u32) -> Result<(), String> {
    let out = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

// ------------------------------------------------------------------ 采样线程

pub fn spawn_sampler(tx: Sender<Msg>, wake: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        let mut prev = read_cpu_times();
        let mut prev_procs: HashMap<u32, (u64, String, f64)> = HashMap::new();
        let mut hw_sent = false;
        let cores = unsafe { GetActiveProcessorCount(0xFFFF) }.max(1);
        loop {
            std::thread::sleep(Duration::from_millis(900));
            let cur = read_cpu_times();
            let cpu = cpu_pct(prev, cur);
            prev = cur;
            let (mem_pct, mem_used, mem_total) = mem_info();
            let g = nvidia_smi();
            let sample = Sample {
                cpu,
                gpu: g.util,
                gpu_temp: g.temp,
                gpu_has: g.has,
                vram_used_mb: g.used,
                vram_total_mb: g.total,
                mem_pct,
                mem_used_gb: mem_used,
                mem_total_gb: mem_total,
                cpu_cores: cores,
            };
            let _ = tx.send(Msg::Sample(sample));

            // 进程快照
            let mut procs: Vec<ProcInfo> = Vec::new();
            let mut next_map: HashMap<u32, (u64, String, f64)> = HashMap::new();
            unsafe {
                let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
                if snap != INVALID_HANDLE_VALUE && !snap.is_null() {
                    let mut pe: PROCESSENTRY32W = std::mem::zeroed();
                    pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
                    if Process32FirstW(snap, &mut pe) != 0 {
                        loop {
                            let pid = pe.th32ProcessID;
                            let end = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                            let name = OsString::from_wide(&pe.szExeFile[..end]).to_string_lossy().to_string();
                            let ticks = proc_cpu_ticks(pid);
                            let mem_mb = proc_mem_mb(pid);
                            let prev_ticks = prev_procs.get(&pid).map(|x| x.0).unwrap_or(ticks);
                            let dt = ticks.saturating_sub(prev_ticks) as f64;
                            let pct = (dt / (10_000_000.0 * cores as f64) * 100.0) as f32;
                            procs.push(ProcInfo { pid, name: name.clone(), cpu: pct, mem_mb });
                            next_map.insert(pid, (ticks, name, mem_mb));
                            if Process32NextW(snap, &mut pe) == 0 {
                                break;
                            }
                        }
                    }
                    CloseHandle(snap);
                }
            }
            prev_procs = next_map;
            procs.sort_by(|a, b| {
                b.cpu.partial_cmp(&a.cpu).unwrap_or(std::cmp::Ordering::Equal)
                    .then(b.mem_mb.partial_cmp(&a.mem_mb).unwrap_or(std::cmp::Ordering::Equal))
            });
            procs.truncate(10);
            let _ = tx.send(Msg::Procs(procs));

            if !hw_sent {
                hw_sent = true;
                let gpu_n = if g.has { g.name.clone() } else { "未知显卡".to_string() };
                let line = format!("{}  ·  {}  ·  {:.1} GB 内存  ·  {} 线程", cpu_name(), gpu_n, mem_total, cores);
                let _ = tx.send(Msg::Hw(line));
            }
            wake();
        }
    });
}

// ------------------------------------------------------------------ 磁盘列表

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MediaKind {
    Ssd,
    Hdd,
    Usb,
    Unknown,
}

impl MediaKind {
    pub fn label(self) -> &'static str {
        match self {
            MediaKind::Ssd => "固态硬盘",
            MediaKind::Hdd => "机械硬盘",
            MediaKind::Usb => "USB 外置盘",
            MediaKind::Unknown => "磁盘",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DriveInfo {
    pub letter: String,
    pub size_gb: f64,
    pub free_gb: f64,
    pub used_gb: f64,
    pub used_pct: f32,
    /// 所在物理磁盘编号（未知为 u32::MAX）
    pub disk_no: u32,
    /// 介质类型：固态 / 机械 / 未知
    pub media: MediaKind,
}

fn media_cache() -> &'static std::sync::Mutex<HashMap<String, (u32, MediaKind)>> {
    static C: std::sync::OnceLock<std::sync::Mutex<HashMap<String, (u32, MediaKind)>>> = std::sync::OnceLock::new();
    C.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// 查询盘符所在物理磁盘编号与介质类型（结果缓存；非管理员也能读取只读属性）
pub fn drive_media(letter: &str) -> (u32, MediaKind) {
    let key = letter.to_ascii_uppercase();
    if let Ok(c) = media_cache().lock() {
        if let Some(v) = c.get(&key) {
            return *v;
        }
    }
    let v = probe_drive_media(letter);
    if let Ok(mut c) = media_cache().lock() {
        c.insert(key, v);
    }
    v
}

fn probe_drive_media(letter: &str) -> (u32, MediaKind) {
    let path = wide(&format!("\\\\.\\{}", letter));
    let mut h = unsafe { CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        h = unsafe { CreateFileW(path.as_ptr(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
    }
    if h == INVALID_HANDLE_VALUE {
        return (u32::MAX, MediaKind::Unknown);
    }
    let mut raw = [0u64; 64];
    let mut ret: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS,
            std::ptr::null(),
            0,
            raw.as_mut_ptr() as *mut _,
            (raw.len() * 8) as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    unsafe { CloseHandle(h) };
    if ok == 0 {
        return (u32::MAX, MediaKind::Unknown);
    }
    let ve = unsafe { &*(raw.as_ptr() as *const VOLUME_DISK_EXTENTS) };
    if ve.NumberOfDiskExtents == 0 {
        return (u32::MAX, MediaKind::Unknown);
    }
    let no = ve.Extents[0].DiskNumber;
    (no, probe_physical_media(no))
}

fn probe_physical_media(no: u32) -> MediaKind {
    let path = wide(&format!("\\\\.\\PhysicalDrive{}", no));
    let mut h = unsafe { CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        h = unsafe { CreateFileW(path.as_ptr(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
    }
    if h == INVALID_HANDLE_VALUE {
        return MediaKind::Unknown;
    }
    let q = STORAGE_PROPERTY_QUERY { PropertyId: StorageDeviceSeekPenaltyProperty, QueryType: PropertyStandardQuery, AdditionalParameters: [0] };
    let mut out = DEVICE_SEEK_PENALTY_DESCRIPTOR::default();
    let mut ret: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            &q as *const _ as *const _,
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            &mut out as *mut _ as *mut _,
            std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    unsafe { CloseHandle(h) };
    if ok == 0 {
        return probe_bus_kind(no);
    }
    if out.IncursSeekPenalty {
        MediaKind::Hdd
    } else {
        MediaKind::Ssd
    }
}

/// 回退：USB 移动硬盘盒等设备不回报寻道惩罚，改按总线类型识别为「USB 外置盘」
fn probe_bus_kind(no: u32) -> MediaKind {
    let path = wide(&format!("\\\\.\\PhysicalDrive{}", no));
    let mut h = unsafe { CreateFileW(path.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
    if h == INVALID_HANDLE_VALUE {
        h = unsafe { CreateFileW(path.as_ptr(), GENERIC_READ, FILE_SHARE_READ | FILE_SHARE_WRITE, std::ptr::null(), OPEN_EXISTING, 0, std::ptr::null_mut()) };
    }
    if h == INVALID_HANDLE_VALUE {
        return MediaKind::Unknown;
    }
    // STORAGE_PROPERTY_QUERY: PropertyId = StorageDeviceProperty(0), QueryType = PropertyStandardQuery(0)
    let q = STORAGE_PROPERTY_QUERY { PropertyId: 0, QueryType: PropertyStandardQuery, AdditionalParameters: [0] };
    let mut raw = [0u8; 1024];
    let mut ret: u32 = 0;
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            &q as *const _ as *const _,
            std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            raw.as_mut_ptr() as *mut _,
            raw.len() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    unsafe { CloseHandle(h) };
    if ok == 0 || ret < 32 {
        return MediaKind::Unknown;
    }
    // STORAGE_DEVICE_DESCRIPTOR.BusType 位于偏移 28（u32）；BusTypeUsb = 7
    let bus = u32::from_le_bytes([raw[28], raw[29], raw[30], raw[31]]);
    if bus == 7 {
        MediaKind::Usb
    } else {
        MediaKind::Unknown
    }
}

pub fn list_drives() -> Vec<DriveInfo> {
    let mut out = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let letter = format!("{}:", (b'A' + i as u8) as char);
        let root = wide(&format!("{}\\", letter));
        let t = unsafe { GetDriveTypeW(root.as_ptr()) };
        if t != 3 {
            continue;
        }
        let mut free_avail: u64 = 0;
        let mut total: u64 = 0;
        let mut free_total: u64 = 0;
        let ok = unsafe { GetDiskFreeSpaceExW(root.as_ptr(), &mut free_avail, &mut total, &mut free_total) };
        if ok == 0 || total == 0 {
            continue;
        }
        let size_gb = total as f64 / GB;
        let free_gb = free_total as f64 / GB;
        let (disk_no, media) = drive_media(&letter);
        out.push(DriveInfo {
            letter,
            size_gb,
            free_gb,
            used_gb: (size_gb - free_gb).max(0.0),
            used_pct: ((1.0 - free_gb / size_gb) * 100.0).clamp(0.0, 100.0) as f32,
            disk_no,
            media,
        });
    }
    out
}

// ------------------------------------------------------------------ 垃圾清理

#[derive(Clone)]
pub struct JunkDef {
    pub id: &'static str,
    pub name: &'static str,
    pub desc: &'static str,
    pub admin: bool,
    pub recycle: bool,
    pub paths: Vec<PathBuf>,
}

fn env_dir(var: &str) -> PathBuf {
    PathBuf::from(std::env::var(var).unwrap_or_default())
}

pub fn junk_defs() -> Vec<JunkDef> {
    let local = env_dir("LOCALAPPDATA");
    let sysroot = PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string()));
    let programdata = PathBuf::from(std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".to_string()));
    let temp = env_dir("TEMP");
    vec![
        JunkDef { id: "user_temp", name: "用户临时文件", desc: "当前用户 TEMP 目录中的临时文件", admin: false, recycle: false, paths: vec![temp] },
        JunkDef { id: "sys_temp", name: "系统临时文件", desc: "Windows\\Temp 下的临时文件", admin: true, recycle: false, paths: vec![sysroot.join("Temp")] },
        JunkDef { id: "win_update", name: "Windows 更新缓存", desc: "已下载的系统更新安装包（SoftwareDistribution\\Download）", admin: true, recycle: false, paths: vec![sysroot.join("SoftwareDistribution").join("Download")] },
        JunkDef { id: "thumb_cache", name: "缩略图与图标缓存", desc: "资源管理器生成的 thumbcache_*.db / iconcache_*.db", admin: false, recycle: false, paths: vec![
            local.join("Microsoft\\Windows\\Explorer\\thumbcache_*.db"),
            local.join("Microsoft\\Windows\\Explorer\\iconcache_*.db"),
        ] },
        JunkDef { id: "inet_cache", name: "系统网页缓存（INetCache）", desc: "系统组件与旧版浏览器留下的网页缓存", admin: false, recycle: false, paths: vec![local.join("Microsoft\\Windows\\INetCache")] },
        JunkDef { id: "d3d_cache", name: "DirectX 着色器缓存", desc: "显卡驱动生成的 DX 着色器缓存（可自动重建）", admin: false, recycle: false, paths: vec![local.join("D3DSCache")] },
        JunkDef { id: "edge", name: "Microsoft Edge 缓存", desc: "Edge 浏览器的网页缓存与代码缓存", admin: false, recycle: false, paths: vec![
            local.join("Microsoft\\Edge\\User Data\\Default\\Cache"),
            local.join("Microsoft\\Edge\\User Data\\Default\\Code Cache"),
        ] },
        JunkDef { id: "chrome", name: "Google Chrome 缓存", desc: "Chrome 浏览器的网页缓存与代码缓存", admin: false, recycle: false, paths: vec![
            local.join("Google\\Chrome\\User Data\\Default\\Cache"),
            local.join("Google\\Chrome\\User Data\\Default\\Code Cache"),
        ] },
        JunkDef { id: "crash_dumps", name: "崩溃转储文件", desc: "程序崩溃时生成的转储文件（CrashDumps / Minidump）", admin: false, recycle: false, paths: vec![local.join("CrashDumps"), sysroot.join("Minidump")] },
        JunkDef { id: "wer", name: "Windows 错误报告", desc: "错误报告队列与归档（WER）", admin: true, recycle: false, paths: vec![
            programdata.join("Microsoft\\Windows\\WER\\ReportQueue"),
            programdata.join("Microsoft\\Windows\\WER\\ReportArchive"),
        ] },
        JunkDef { id: "delivery_opt", name: "传递优化缓存", desc: "Windows 更新的传递优化缓存文件", admin: true, recycle: false, paths: vec![sysroot.join("ServiceProfiles\\NetworkService\\AppData\\Local\\Microsoft\\Windows\\DeliveryOptimization")] },
        JunkDef { id: "recycle", name: "回收站", desc: "各固定磁盘回收站中的文件（统计最多耗时 1.5 秒，清理为永久删除）", admin: false, recycle: true, paths: vec![] },
    ]
}

fn wildcard_match(pat: &str, name: &str) -> bool {
    let p: Vec<char> = pat.to_ascii_lowercase().chars().collect();
    let n: Vec<char> = name.to_ascii_lowercase().chars().collect();
    let (mut i, mut j) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while j < n.len() {
        if i < p.len() && (p[i] == '?' || p[i] == n[j]) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == '*' {
            star = i;
            i += 1;
            mark = j;
        } else if star != usize::MAX {
            i = star + 1;
            mark += 1;
            j = mark;
        } else {
            return false;
        }
    }
    while i < p.len() && p[i] == '*' {
        i += 1;
    }
    i == p.len()
}

fn has_wildcard(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}

pub fn path_bytes(p: &Path) -> u64 {
    let far = Instant::now() + Duration::from_secs(3600);
    path_bytes_within(p, far).0
}

/// 限时统计占用的字节数；超过 deadline 立即返回已统计的数量
pub fn path_bytes_within(p: &Path, deadline: Instant) -> (u64, bool) {
    let s = p.to_string_lossy();
    if has_wildcard(&s) {
        let (Some(par), Some(pat)) = (p.parent(), p.file_name()) else { return (0, true) };
        let pat = pat.to_string_lossy().to_string();
        let Ok(rd) = std::fs::read_dir(par) else { return (0, true) };
        let mut sum = 0u64;
        for e in rd.flatten() {
            if wildcard_match(&pat, &e.file_name().to_string_lossy()) {
                if let Ok(m) = std::fs::symlink_metadata(e.path()) {
                    if m.is_file() {
                        sum = sum.saturating_add(m.len());
                    }
                }
            }
        }
        return (sum, true);
    }
    let Ok(md) = std::fs::symlink_metadata(p) else { return (0, true) };
    if md.is_file() {
        return (md.len(), true);
    }
    if !md.is_dir() {
        return (0, true);
    }
    let mut total = 0u64;
    let mut stack = vec![p.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if Instant::now() >= deadline {
            return (total, false);
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            if Instant::now() >= deadline {
                return (total, false);
            }
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                if let Ok(m) = e.metadata() {
                    total = total.saturating_add(m.len());
                }
            }
        }
    }
    (total, true)
}

/// 清空目录内容（保留目录本身）/ 删除通配符匹配的文件 / 删除单个文件
pub fn clear_path(p: &Path) {
    let s = p.to_string_lossy();
    if has_wildcard(&s) {
        let (Some(par), Some(pat)) = (p.parent(), p.file_name()) else { return };
        let pat = pat.to_string_lossy().to_string();
        let Ok(rd) = std::fs::read_dir(par) else { return };
        for e in rd.flatten() {
            if wildcard_match(&pat, &e.file_name().to_string_lossy()) {
                let _ = std::fs::remove_file(e.path());
            }
        }
        return;
    }
    let Ok(md) = std::fs::symlink_metadata(p) else { return };
    if md.is_file() {
        let _ = std::fs::remove_file(p);
        return;
    }
    if !md.is_dir() || p.parent().is_none() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(p) else { return };
    for e in rd.flatten() {
        let path = e.path();
        let Ok(m) = std::fs::symlink_metadata(&path) else { continue };
        if m.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// 统计所有固定磁盘回收站占用（总时限 1.5 秒，统计到多少算多少）
pub fn recycle_bytes() -> u64 {
    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut total = 0u64;
    for d in list_drives() {
        if Instant::now() >= deadline {
            break;
        }
        let p = PathBuf::from(format!("{}\\$Recycle.Bin", d.letter));
        total = total.saturating_add(path_bytes_within(&p, deadline).0);
    }
    total
}

/// 清空各固定磁盘回收站（后台线程执行，限时 15 秒等待）
pub fn empty_recycle_bin() {
    let letters: Vec<String> = list_drives().into_iter().map(|d| d.letter).collect();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        for letter in letters {
            let root = wide(&format!("{}\\", letter));
            unsafe {
                SHEmptyRecycleBinW(std::ptr::null_mut(), root.as_ptr(), 1 | 2 | 4);
            }
        }
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(Duration::from_secs(15));
}

pub fn def_size(def: &JunkDef) -> u64 {
    if def.recycle {
        return recycle_bytes();
    }
    def.paths.iter().map(|p| path_bytes(p)).sum()
}

pub fn clear_def(def: &JunkDef) -> u64 {
    let before = def_size(def);
    if before == 0 {
        return 0;
    }
    if def.recycle {
        empty_recycle_bin();
    } else {
        for p in &def.paths {
            clear_path(p);
        }
    }
    let after = def_size(def);
    before.saturating_sub(after)
}

// ------------------------------------------------------------------ 大文件扫描与迁移

const SKIP_NAMES: &[&str] = &["pagefile.sys", "hiberfil.sys", "swapfile.sys", "dumpstack.log.tmp"];

/// 文件「闲置天数」判断：取 最后修改时间 与 最后访问时间 中较新的一个，距今 ≥ min_idle_days 天视为闲置。
pub fn file_idle_days(md: &std::fs::Metadata, now: std::time::SystemTime) -> u64 {
    let mut newest = md.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    if let Ok(a) = md.accessed() {
        if a > newest {
            newest = a;
        }
    }
    match now.duration_since(newest) {
        Ok(d) => d.as_secs() / 86400,
        Err(_) => 0,
    }
}

/// 扫描大文件；min_idle_days > 0 时只保留「≥ min_idle_days 天未使用」的大文件（不列出最近用过的文件）
pub fn scan_big<F: FnMut(u64, u64)>(root: &Path, min_bytes: u64, min_idle_days: u64, cancel: &AtomicBool, mut progress: F) -> Vec<BigFile> {
    let now = std::time::SystemTime::now();
    let mut files: Vec<BigFile> = Vec::new();
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    let mut nfiles: u64 = 0;
    let mut ndirs: u64 = 0;
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut subdirs = 0u32;
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                let dlow = e.file_name().to_string_lossy().to_lowercase();
                if dlow == "$recycle.bin" || dlow == "system volume information" {
                    continue;
                }
                stack.push(e.path());
                ndirs += 1;
                subdirs += 1;
            } else if ft.is_file() {
                nfiles += 1;
                let Ok(md) = e.metadata() else { continue };
                let len = md.len();
                if len >= min_bytes {
                    let name = e.file_name().to_string_lossy().to_string();
                    if SKIP_NAMES.contains(&name.to_lowercase().as_str()) {
                        continue;
                    }
                    if min_idle_days > 0 && file_idle_days(&md, now) < min_idle_days {
                        continue;
                    }
                    let modified = md
                        .modified()
                        .ok()
                        .map(|t| {
                            let dt: chrono::DateTime<chrono::Local> = t.into();
                            dt.format("%Y-%m-%d %H:%M").to_string()
                        })
                        .unwrap_or_default();
                    files.push(BigFile { path: e.path().to_string_lossy().to_string(), name, size: len, modified });
                }
            }
        }
        if subdirs > 0 || nfiles % 200 == 0 {
            progress(nfiles, ndirs);
        }
    }
    progress(nfiles, ndirs);
    files.sort_by(|a, b| b.size.cmp(&a.size));
    files
}

fn strip_drive(path: &str) -> Option<&str> {
    if path.len() > 3 && path.as_bytes()[1] == b':' && (path.as_bytes()[2] == b'\\' || path.as_bytes()[2] == b'/') {
        Some(&path[3..])
    } else {
        None
    }
}

fn unique_dest(dest: &Path) -> PathBuf {
    if !dest.exists() {
        return dest.to_path_buf();
    }
    let parent = dest.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    let stem = dest.file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
    let ext = dest.extension().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
    for i in 1..100 {
        let name = if ext.is_empty() { format!("{stem} ({i})") } else { format!("{stem} ({i}).{ext}") };
        let cand = parent.join(name);
        if !cand.exists() {
            return cand;
        }
    }
    dest.to_path_buf()
}

/// 把文件迁到目标盘的「整理归档」目录，保留原目录结构：复制 → 校验大小 → 删除源文件
pub fn move_files<F: FnMut(usize, usize, &str)>(files: &[(String, u64)], target: &str, mut progress: F) -> MoveReport {
    let total = files.len();
    let mut rep = MoveReport::default();
    let dest_root = PathBuf::from(format!("{}\\整理归档", target));
    for (i, (path, _)) in files.iter().enumerate() {
        let name = Path::new(path).file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
        progress(i + 1, total, &name);
        let res: Result<u64, String> = (|| {
            let rel = strip_drive(path).ok_or_else(|| "路径异常".to_string())?;
            let dest = dest_root.join(rel);
            if let Some(par) = dest.parent() {
                std::fs::create_dir_all(par).map_err(|e| format!("创建目录失败：{e}"))?;
            }
            let dest = unique_dest(&dest);
            std::fs::copy(path, &dest).map_err(|e| format!("复制失败：{e}"))?;
            let src_len = std::fs::metadata(path).map_err(|e| format!("读取源文件失败：{e}"))?.len();
            let dst_len = std::fs::metadata(&dest).map_err(|e| format!("校验失败：{e}"))?.len();
            if src_len != dst_len {
                let _ = std::fs::remove_file(&dest);
                return Err(format!("校验不一致（源 {src_len} 字节 / 目标 {dst_len} 字节）"));
            }
            std::fs::remove_file(path).map_err(|e| format!("删除源文件失败：{e}"))?;
            Ok(src_len)
        })();
        match res {
            Ok(n) => {
                rep.moved += 1;
                rep.freed += n;
            }
            Err(e) => rep.failed.push(format!("{path} —— {e}")),
        }
    }
    rep
}

/// 无损压缩迁移：把文件逐个压缩为 ZIP（Deflate）放到目标盘「整理归档\压缩件」下并保留原目录结构；
/// 写完后重新打开压缩包完整解压读回，校验 CRC32 与原始大小都一致，才删除源文件。
pub fn zip_move_files<F: FnMut(usize, usize, &str)>(files: &[(String, u64)], target: &str, mut progress: F) -> MoveReport {
    let total = files.len();
    let mut rep = MoveReport::default();
    let dest_root = PathBuf::from(format!("{}\\整理归档\\压缩件", target));
    for (i, (path, _)) in files.iter().enumerate() {
        let name = Path::new(path).file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
        progress(i + 1, total, &name);
        match pack_one_zip(path, &dest_root) {
            Ok((freed, packed)) => {
                rep.moved += 1;
                rep.freed += freed;
                rep.packed += packed;
            }
            Err(e) => rep.failed.push(format!("{path} —— {e}")),
        }
    }
    rep
}

fn pack_one_zip(path: &str, dest_root: &Path) -> Result<(u64, u64), String> {
    let rel = strip_drive(path).ok_or_else(|| "路径异常".to_string())?;
    let mut dest = dest_root.join(rel);
    dest = PathBuf::from(format!("{}.zip", dest.to_string_lossy()));
    if let Some(par) = dest.parent() {
        std::fs::create_dir_all(par).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let dest = unique_dest(&dest);
    let r = pack_one_zip_inner(path, &dest);
    if r.is_err() {
        let _ = std::fs::remove_file(&dest);
    }
    r
}

fn pack_one_zip_inner(path: &str, dest: &Path) -> Result<(u64, u64), String> {
    use std::io::{Read, Write};
    let name = Path::new(path).file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
    let src_len;
    {
        let mut src = std::fs::File::open(path).map_err(|e| format!("打开源文件失败：{e}"))?;
        src_len = src.metadata().map_err(|e| format!("读取源文件失败：{e}"))?.len();
        let out = std::fs::File::create(dest).map_err(|e| format!("创建压缩包失败：{e}"))?;
        let mut zw = zip::ZipWriter::new(std::io::BufWriter::new(out));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(6))
            .large_file(src_len >= 0xF000_0000);
        zw.start_file(name.clone(), opts).map_err(|e| format!("写入压缩包失败：{e}"))?;
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = src.read(&mut buf).map_err(|e| format!("读取源文件失败：{e}"))?;
            if n == 0 {
                break;
            }
            zw.write_all(&buf[..n]).map_err(|e| format!("压缩写入失败：{e}"))?;
        }
        let inner = zw.finish().map_err(|e| format!("完成压缩包失败：{e}"))?;
        let f = inner.into_inner().map_err(|e| format!("刷新压缩包失败：{}", e.error()))?;
        f.sync_all().map_err(|e| format!("刷新压缩包失败：{e}"))?;
    }
    // 解压校验：全新打开压缩包，完整读回并比对 CRC32 与大小
    {
        let f = std::fs::File::open(dest).map_err(|e| format!("重新打开压缩包失败：{e}"))?;
        let mut za = zip::ZipArchive::new(f).map_err(|e| format!("压缩包损坏：{e}"))?;
        let mut entry = za.by_name(&name).map_err(|e| format!("压缩包内找不到条目：{e}"))?;
        if entry.size() != src_len {
            return Err(format!("校验失败：大小不一致（源 {src_len} / 包内 {}）", entry.size()));
        }
        let want_crc = entry.crc32();
        let mut hasher = crc32fast::Hasher::new();
        let mut buf = vec![0u8; 1024 * 1024];
        let mut got = 0u64;
        loop {
            let n = entry.read(&mut buf).map_err(|e| format!("解压校验失败：{e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            got += n as u64;
        }
        if got != src_len {
            return Err(format!("校验失败：解压后大小不一致（源 {src_len} / 解压 {got}）"));
        }
        if hasher.finalize() != want_crc {
            return Err("校验失败：CRC32 不一致".to_string());
        }
    }
    let packed = std::fs::metadata(dest).map_err(|e| format!("校验失败：{e}"))?.len();
    std::fs::remove_file(path).map_err(|e| format!("删除源文件失败：{e}"))?;
    Ok((src_len, packed))
}

/// 以管理员身份启动 defrag（/O：SSD 执行 TRIM 重修剪，HDD 执行碎片整理）
pub fn optimize_volume(letter: &str) -> Result<(), String> {
    let verb = wide("runas");
    let file = wide("defrag.exe");
    let params = wide(&format!("{} /O /H", letter));
    let r = unsafe {
        ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), params.as_ptr(), std::ptr::null(), 1)
    };
    if r as isize > 32 {
        Ok(())
    } else {
        Err(format!("提权启动失败（错误码 {}），可能取消了 UAC 授权", r as isize))
    }
}

// ------------------------------------------------------------------ 磁盘空间历史 / 目录占用快照（磁盘增长页）

/// 程序数据目录：%LOCALAPPDATA%\QingzhouManager
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let d = base.join("QingzhouManager");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn disk_hist_file() -> PathBuf {
    data_dir().join("disk_growth.tsv")
}

pub fn dir_snap_file() -> PathBuf {
    data_dir().join("dir_snapshot.tsv")
}

/// 追加一条磁盘空间记录：盘符 \t unix 秒 \t 已用GB \t 总GB
pub fn append_disk_hist(letter: &str, ts: f64, used_gb: f64, total_gb: f64) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(disk_hist_file()) {
        let _ = writeln!(f, "{}\t{:.1}\t{:.4}\t{:.4}", letter, ts, used_gb, total_gb);
    }
}

pub fn load_disk_hist() -> Vec<(String, f64, f64, f64)> {
    let mut out = Vec::new();
    let Ok(txt) = std::fs::read_to_string(disk_hist_file()) else { return out };
    for line in txt.lines() {
        let mut it = line.split('\t');
        let (Some(l), Some(t), Some(u), Some(tot)) = (it.next(), it.next(), it.next(), it.next()) else { continue };
        let (Ok(t), Ok(u), Ok(tot)) = (t.parse::<f64>(), u.parse::<f64>(), tot.parse::<f64>()) else { continue };
        if l.len() == 2 && l.ends_with(':') {
            out.push((l.to_string(), t, u, tot));
        }
    }
    out
}

/// 用给定行重写历史文件（裁剪过期数据时调用）
pub fn rewrite_disk_hist(rows: &[(String, f64, f64, f64)]) {
    let mut s = String::new();
    for (l, t, u, tot) in rows {
        s.push_str(&format!("{}\t{:.1}\t{:.4}\t{:.4}\n", l, t, u, tot));
    }
    let _ = std::fs::write(disk_hist_file(), s.as_bytes());
}

pub fn load_dir_snapshot() -> HashMap<String, u64> {
    let mut out = HashMap::new();
    let Ok(txt) = std::fs::read_to_string(dir_snap_file()) else { return out };
    for line in txt.lines() {
        let mut it = line.splitn(2, '\t');
        let (Some(b), Some(p)) = (it.next(), it.next()) else { continue };
        if let Ok(b) = b.parse::<u64>() {
            out.insert(p.to_string(), b);
        }
    }
    out
}

pub fn save_dir_snapshot(rows: &[(String, u64)]) {
    let mut s = String::new();
    for (p, b) in rows {
        s.push_str(&format!("{}\t{}\n", b, p));
    }
    let _ = std::fs::write(dir_snap_file(), s.as_bytes());
}

fn top_subdirs(dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return v };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
        if md.is_dir() && !md.file_type().is_symlink() && (md.file_attributes() & 0x400) == 0 {
            v.push(p);
        }
    }
    v.sort();
    v
}

/// 目录占用扫描候选：各固定盘根目录一级子目录 + C 盘每个用户配置的 AppData\Local / Roaming 一级子目录
pub fn candidate_dirs() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let add = |p: PathBuf, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        if p.is_dir() {
            let s = p.to_string_lossy().trim_end_matches('\\').to_string();
            if !s.is_empty() && seen.insert(s.to_ascii_lowercase()) {
                out.push(s);
            }
        }
    };
    for d in list_drives() {
        let root = PathBuf::from(format!("{}\\", d.letter));
        for sub in top_subdirs(&root) {
            add(sub, &mut out, &mut seen);
        }
        if d.letter.eq_ignore_ascii_case("C:") {
            let users = root.join("Users");
            for u in top_subdirs(&users) {
                for prof in ["AppData\\Local", "AppData\\Roaming"] {
                    for s in top_subdirs(&u.join(prof)) {
                        add(s, &mut out, &mut seen);
                    }
                }
            }
        }
    }
    out
}

/// 统计目录字节数（不跟随符号链接 / 联接点），cancel 置位或到达 deadline 后尽快返回已统计值
pub fn dir_size_until(p: &Path, cancel: &AtomicBool, deadline: Option<Instant>) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![p.to_path_buf()];
    while let Some(d) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                break;
            }
        }
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    break;
                }
            }
            let Ok(md) = e.metadata() else { continue };
            let ft = md.file_type();
            if ft.is_symlink() || (md.file_attributes() & 0x400) != 0 {
                continue;
            }
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file() {
                total = total.saturating_add(md.len());
            }
        }
    }
    total
}

pub fn dir_size_cancel(p: &Path, cancel: &AtomicBool) -> u64 {
    dir_size_until(p, cancel, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_candidates_and_size() {
        let base = std::env::temp_dir().join(format!("qzm_dirs_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a").join("b")).unwrap();
        std::fs::write(base.join("a").join("b").join("x.bin"), vec![0u8; 5000]).unwrap();
        assert_eq!(dir_size_cancel(&base, &AtomicBool::new(false)), 5000);
        let subs = top_subdirs(&base);
        assert_eq!(subs.len(), 1);
        assert!(subs[0].ends_with("a"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn disk_hist_roundtrip() {
        // 直接验证解析与格式化逻辑（使用临时文件，不触碰真实数据）
        let base = std::env::temp_dir().join(format!("qzm_hist_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let f = base.join("disk_growth.tsv");
        let rows = [("C:".to_string(), 1735000000.0_f64, 120.5_f64, 476.9_f64), ("D:".to_string(), 1735000060.0, 640.25, 651.9)];
        let mut s = String::new();
        for (l, t, u, tot) in &rows {
            s.push_str(&format!("{}\t{:.1}\t{:.4}\t{:.4}\n", l, t, u, tot));
        }
        std::fs::write(&f, s).unwrap();
        let txt = std::fs::read_to_string(&f).unwrap();
        let mut got = Vec::new();
        for line in txt.lines() {
            let p: Vec<&str> = line.split('\t').collect();
            got.push((p[0].to_string(), p[1].parse::<f64>().unwrap(), p[2].parse::<f64>().unwrap(), p[3].parse::<f64>().unwrap()));
        }
        assert_eq!(got.len(), 2);
        assert!((got[0].2 - 120.5).abs() < 1e-3);
        assert!((got[1].3 - 651.9).abs() < 1e-3);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn wildcard_works() {
        assert!(wildcard_match("thumbcache_*.db", "thumbcache_96.db"));
        assert!(wildcard_match("THUMBCACHE_*.DB", "thumbcache_1.db"));
        assert!(!wildcard_match("iconcache_*.db", "thumbcache_96.db"));
    }

    #[test]
    fn size_scan_and_clear() {
        let root = std::env::temp_dir().join(format!("qzm_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub").join("a.bin"), vec![1u8; 4096]).unwrap();
        std::fs::write(root.join("big.dat"), vec![2u8; 8192]).unwrap();
        assert_eq!(path_bytes(&root), 4096 + 8192);
        let got = scan_big(&root, 4096, 0, &AtomicBool::new(false), |_, _| {});
        assert_eq!(got.len(), 2);
        // 刚写入的文件不足 1 天，按「闲置 ≥ 60 天」过滤应全部被排除
        let idle = scan_big(&root, 4096, 60, &AtomicBool::new(false), |_, _| {});
        assert_eq!(idle.len(), 0);
        let md = std::fs::metadata(root.join("sub").join("a.bin")).unwrap();
        assert!(file_idle_days(&md, std::time::SystemTime::now()) < 2);
        assert_eq!(got[0].size, 8192);
        clear_path(&root);
        assert_eq!(path_bytes(&root), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn zip_move_roundtrip() {
        use std::io::Read;
        let base = std::env::temp_dir().join("qzm_zipmove_test");
        let _ = std::fs::remove_dir_all(&base);
        let src_dir = base.join("src");
        let dst_dir = base.join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();
        // 可压缩的文本 + 不可压缩的伪随机数据，都要无损还原
        let text = "轻舟电脑管家 无损压缩测试\n".repeat(5000).into_bytes();
        let mut rnd = Vec::with_capacity(300_000);
        let mut x: u32 = 0x1234_5678;
        for _ in 0..300_000 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            rnd.push((x >> 16) as u8);
        }
        let f1 = src_dir.join("a.txt");
        let f2 = src_dir.join("b.bin");
        std::fs::write(&f1, &text).unwrap();
        std::fs::write(&f2, &rnd).unwrap();
        let files = vec![(f1.to_string_lossy().to_string(), text.len() as u64), (f2.to_string_lossy().to_string(), rnd.len() as u64)];
        let rep = zip_move_files(&files, &dst_dir.to_string_lossy(), |_, _, _| {});
        assert_eq!(rep.moved, 2, "failed: {:?}", rep.failed);
        assert!(rep.failed.is_empty());
        assert!(!f1.exists() && !f2.exists(), "源文件应已删除");
        assert!(rep.packed > 0 && rep.packed < (text.len() + rnd.len()) as u64);
        let zip1 = dst_dir.join("整理归档").join("压缩件").join(format!("{}.zip", strip_drive(&f1.to_string_lossy()).unwrap()));
        let zip2 = dst_dir.join("整理归档").join("压缩件").join(format!("{}.zip", strip_drive(&f2.to_string_lossy()).unwrap()));
        let mut z = zip::ZipArchive::new(std::fs::File::open(&zip1).unwrap()).unwrap();
        let mut out1 = Vec::new();
        z.by_name("a.txt").unwrap().read_to_end(&mut out1).unwrap();
        assert_eq!(out1, text, "文本文件需无损还原");
        let mut z = zip::ZipArchive::new(std::fs::File::open(&zip2).unwrap()).unwrap();
        let mut out2 = Vec::new();
        z.by_name("b.bin").unwrap().read_to_end(&mut out2).unwrap();
        assert_eq!(out2, rnd, "二进制文件需无损还原");
        let _ = std::fs::remove_dir_all(&base);
    }
}