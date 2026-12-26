// tm.rs —— Windows 任务管理器等价功能：进程详情采样 / 系统性能快照 / 启动项 / 服务 / 用户会话 / 进程操作
#![allow(dead_code)]
#![allow(non_snake_case)]
use std::collections::HashMap;
use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::ProcessStatus::{GetPerformanceInfo, K32GetProcessMemoryInfo, PERFORMANCE_INFORMATION, PROCESS_MEMORY_COUNTERS_EX};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegEnumValueW, RegGetValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_BINARY, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_DWORD,
};
use windows_sys::Win32::System::RemoteDesktop::{WTSEnumerateSessionsW, WTSFreeMemory, WTSQuerySessionInformationW, WTS_SESSION_INFOW};
use windows_sys::Win32::System::Services::{
    CloseServiceHandle, ControlService, EnumServicesStatusExW, OpenSCManagerW, OpenServiceW, QueryServiceConfigW, StartServiceW,
    ENUM_SERVICE_STATUS_PROCESSW, QUERY_SERVICE_CONFIGW, SC_MANAGER_CONNECT, SC_MANAGER_ENUMERATE_SERVICE, SERVICE_CONTROL_STOP, SERVICE_QUERY_CONFIG,
    SERVICE_START, SERVICE_STATE_ALL, SERVICE_STATUS, SERVICE_STOP, SERVICE_WIN32,
};
use windows_sys::Win32::System::Threading::{GetProcessTimes, GetSystemTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ};

use crate::sys::{wide, Msg, GB, MB};

// ------------------------------------------------------------------ 手写 kernel32 接口（避免 feature 差异）

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct IoCounters {
    ReadOperationCount: u64,
    WriteOperationCount: u64,
    OtherOperationCount: u64,
    ReadTransferCount: u64,
    WriteTransferCount: u64,
    OtherTransferCount: u64,
}

#[repr(C)]
struct PowerThrottlingState {
    Version: u32,
    ControlMask: u32,
    StateMask: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetProcessHandleCount(h: HANDLE, count: *mut u32) -> i32;
    fn GetProcessIoCounters(h: HANDLE, io: *mut IoCounters) -> i32;
    fn QueryFullProcessImageNameW(h: HANDLE, flags: u32, buf: *mut u16, size: *mut u32) -> i32;
    fn ProcessIdToSessionId(pid: u32, sid: *mut u32) -> i32;
    fn GetPriorityClass(h: HANDLE) -> u32;
    fn SetPriorityClass(h: HANDLE, cls: u32) -> i32;
    fn SetProcessAffinityMask(h: HANDLE, mask: usize) -> i32;
    fn SetProcessInformation(h: HANDLE, cls: i32, info: *const c_void, size: u32) -> i32;
}

const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
const PROCESS_SET_INFORMATION: u32 = 0x0200;
const PRIO_IDLE: u32 = 0x40;
const PRIO_BELOW: u32 = 0x4000;
const PRIO_NORMAL: u32 = 0x20;
const PRIO_ABOVE: u32 = 0x8000;
const PRIO_HIGH: u32 = 0x80;
const PRIO_REALTIME: u32 = 0x100;

// ------------------------------------------------------------------ 数据类型

#[derive(Clone, Default)]
pub struct ProcDetail {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub cpu: f32,
    pub mem_mb: f64,
    pub priv_mb: f64,
    pub threads: u32,
    pub handles: u32,
    pub disk_mbs: f64,
    pub io_r_mb: f64,
    pub io_w_mb: f64,
    pub prio: String,
    pub path: String,
    pub session: u32,
}

#[derive(Clone, Default)]
pub struct PerfSnap {
    pub uptime_s: u64,
    pub proc_count: u32,
    pub thread_count: u32,
    pub handle_count: u32,
    pub commit_used_gb: f64,
    pub commit_limit_gb: f64,
    pub cache_gb: f64,
    pub paged_pool_mb: f64,
    pub nonpaged_pool_mb: f64,
    pub cpu_mhz: u32,
    pub disk_r_mbs: f64,
    pub disk_w_mbs: f64,
    pub net_rx_kbs: f64,
    pub net_tx_kbs: f64,
    pub phys_total_gb: f64,
    pub phys_avail_gb: f64,
}

#[derive(Clone, Default)]
pub struct StartupItem {
    pub name: String,
    pub cmd: String,
    pub source: String,
    pub hive: u8, // 0 = HKCU, 1 = HKLM
    pub approved_path: String,
    pub enabled: bool,
}

#[derive(Clone, Default)]
pub struct SvcInfo {
    pub name: String,
    pub display: String,
    pub state: String,
    pub running: bool,
    pub start_type: String,
    pub pid: u32,
}

#[derive(Clone, Default)]
pub struct UserSession {
    pub id: u32,
    pub user: String,
    pub state: String,
    pub active: bool,
}

// ------------------------------------------------------------------ 基础小工具

fn ft_u64(f: &FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | (f.dwLowDateTime as u64)
}

fn read_sys_cpu() -> (u64, u64, u64) {
    unsafe {
        let mut i: FILETIME = std::mem::zeroed();
        let mut k: FILETIME = std::mem::zeroed();
        let mut u: FILETIME = std::mem::zeroed();
        if GetSystemTimes(&mut i, &mut k, &mut u) == 0 {
            return (0, 0, 0);
        }
        (ft_u64(&i), ft_u64(&k), ft_u64(&u))
    }
}

fn sys_cpu_pct(prev: (u64, u64, u64), cur: (u64, u64, u64)) -> f32 {
    let dk = cur.1.saturating_sub(prev.1);
    let du = cur.2.saturating_sub(prev.2);
    let di = cur.0.saturating_sub(prev.0);
    let total = dk + du;
    if total == 0 {
        return 0.0;
    }
    (((total.saturating_sub(di)) as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
}

fn reg_dword(subkey: &str, value: &str) -> Option<u32> {
    unsafe {
        let sk = wide(subkey);
        let vl = wide(value);
        let mut d: u32 = 0;
        let mut sz: u32 = 4;
        let r = RegGetValueW(HKEY_LOCAL_MACHINE, sk.as_ptr(), vl.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), &mut d as *mut u32 as *mut _, &mut sz);
        if r == 0 {
            Some(d)
        } else {
            None
        }
    }
}

fn prio_name(c: u32) -> &'static str {
    match c {
        PRIO_IDLE => "低",
        PRIO_BELOW => "低于正常",
        PRIO_NORMAL => "正常",
        PRIO_ABOVE => "高于正常",
        PRIO_HIGH => "高",
        PRIO_REALTIME => "实时",
        _ => "未知",
    }
}

// ------------------------------------------------------------------ 进程详情采样

struct ProcRaw {
    pid: u32,
    ppid: u32,
    name: String,
    threads: u32,
}

fn snapshot_procs() -> Vec<ProcRaw> {
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return out;
        }
        let mut pe: PROCESSENTRY32W = std::mem::zeroed();
        pe.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut pe) != 0 {
            loop {
                let end = pe.szExeFile.iter().position(|&c| c == 0).unwrap_or(pe.szExeFile.len());
                out.push(ProcRaw {
                    pid: pe.th32ProcessID,
                    ppid: pe.th32ParentProcessID,
                    name: OsString::from_wide(&pe.szExeFile[..end]).to_string_lossy().to_string(),
                    threads: pe.cntThreads,
                });
                if Process32NextW(snap, &mut pe) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

struct ProcAcc {
    ticks: u64,
    io_r: u64,
    io_w: u64,
}

fn proc_detail_one(raw: &ProcRaw, prev: Option<(u64, u64, u64)>, cores: u32, dt: f64) -> (ProcDetail, ProcAcc) {
    let mut d = ProcDetail {
        pid: raw.pid,
        ppid: raw.ppid,
        name: raw.name.clone(),
        threads: raw.threads,
        ..Default::default()
    };
    let mut acc = ProcAcc { ticks: 0, io_r: 0, io_w: 0 };
    unsafe {
        let mut sid: u32 = 0;
        if ProcessIdToSessionId(raw.pid, &mut sid) != 0 {
            d.session = sid;
        }
        let mut h = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, raw.pid);
        if h.is_null() {
            h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, raw.pid);
        }
        if h.is_null() {
            return (d, acc);
        }
        let mut c: FILETIME = std::mem::zeroed();
        let mut e: FILETIME = std::mem::zeroed();
        let mut k: FILETIME = std::mem::zeroed();
        let mut u: FILETIME = std::mem::zeroed();
        if GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0 {
            let ticks = ft_u64(&k).saturating_add(ft_u64(&u));
            acc.ticks = ticks;
            if let Some((pt, _, _)) = prev {
                let dtk = ticks.saturating_sub(pt) as f64;
                d.cpu = (dtk / (10_000_000.0 * cores as f64 * dt.max(0.05)) * 100.0).clamp(0.0, 100.0) as f32;
            }
        }
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if K32GetProcessMemoryInfo(h, &mut pmc as *mut _ as *mut _, pmc.cb) != 0 {
            d.mem_mb = pmc.WorkingSetSize as f64 / MB;
            d.priv_mb = pmc.PrivateUsage as f64 / MB;
        }
        let mut hc: u32 = 0;
        if GetProcessHandleCount(h, &mut hc) != 0 {
            d.handles = hc;
        }
        let mut io = IoCounters::default();
        if GetProcessIoCounters(h, &mut io) != 0 {
            acc.io_r = io.ReadTransferCount;
            acc.io_w = io.WriteTransferCount;
            d.io_r_mb = io.ReadTransferCount as f64 / MB;
            d.io_w_mb = io.WriteTransferCount as f64 / MB;
            if let Some((_, pr, pw)) = prev {
                let dr = io.ReadTransferCount.saturating_sub(pr) as f64;
                let dw = io.WriteTransferCount.saturating_sub(pw) as f64;
                d.disk_mbs = (dr + dw) / MB / dt.max(0.05);
            }
        }
        let pc = GetPriorityClass(h);
        if pc != 0 {
            d.prio = prio_name(pc).to_string();
        }
        let mut buf = [0u16; 520];
        let mut sz = buf.len() as u32;
        if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut sz) != 0 {
            d.path = String::from_utf16_lossy(&buf[..sz as usize]);
        }
        CloseHandle(h);
    }
    (d, acc)
}

fn net_totals() -> (u64, u64) {
    unsafe {
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        if GetIfTable2(&mut table) != 0 || table.is_null() {
            return (0, 0);
        }
        let n = (*table).NumEntries as usize;
        let rows = std::ptr::addr_of!((*table).Table) as *const MIB_IF_ROW2;
        let mut rx = 0u64;
        let mut tx = 0u64;
        for i in 0..n {
            let r = &*rows.add(i);
            if r.Type == 6 || r.Type == 71 || r.Type == 23 || r.Type == 131 || r.Type == 243 {
                rx = rx.saturating_add(r.InOctets);
                tx = tx.saturating_add(r.OutOctets);
            }
        }
        FreeMibTable(table as *const c_void);
        (rx, tx)
    }
}

fn perf_snapshot(disk_r_mbs: f64, disk_w_mbs: f64, net_rx_kbs: f64, net_tx_kbs: f64) -> PerfSnap {
    let mut p = PerfSnap {
        disk_r_mbs,
        disk_w_mbs,
        net_rx_kbs,
        net_tx_kbs,
        cpu_mhz: reg_dword("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "~MHz").unwrap_or(0),
        ..Default::default()
    };
    unsafe {
        let mut pi: PERFORMANCE_INFORMATION = std::mem::zeroed();
        pi.cb = std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32;
        if GetPerformanceInfo(&mut pi, pi.cb) != 0 {
            let ps = pi.PageSize as f64;
            p.proc_count = pi.ProcessCount as u32;
            p.thread_count = pi.ThreadCount as u32;
            p.handle_count = pi.HandleCount as u32;
            p.commit_used_gb = pi.CommitTotal as f64 * ps / GB;
            p.commit_limit_gb = pi.CommitLimit as f64 * ps / GB;
            p.cache_gb = pi.SystemCache as f64 * ps / GB;
            p.paged_pool_mb = pi.KernelPaged as f64 * ps / MB;
            p.nonpaged_pool_mb = pi.KernelNonpaged as f64 * ps / MB;
            p.phys_total_gb = pi.PhysicalTotal as f64 * ps / GB;
            p.phys_avail_gb = pi.PhysicalAvailable as f64 * ps / GB;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetTickCount64() -> u64;
        }
        p.uptime_s = GetTickCount64() / 1000;
    }
    p
}

/// 扩展采样线程：每秒发送 Msg::Details（全量进程）与 Msg::Perf（系统性能快照）
pub fn spawn_ext_sampler(tx: Sender<Msg>, wake: impl Fn() + Send + 'static) {
    std::thread::spawn(move || {
        let cores = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(8);
        let mut prev: HashMap<u32, ProcAcc> = HashMap::new();
        let mut prev_r: u64 = 0;
        let mut prev_w: u64 = 0;
        let mut prev_net = net_totals();
        let mut last_sys = read_sys_cpu();
        let mut first_round = true;
        loop {
            let t0 = Instant::now();
            std::thread::sleep(Duration::from_millis(1000));
            let dt = t0.elapsed().as_secs_f64();
            let raws = snapshot_procs();
            let mut details: Vec<ProcDetail> = Vec::with_capacity(raws.len());
            let mut next: HashMap<u32, ProcAcc> = HashMap::with_capacity(raws.len());
            let mut total_r = 0u64;
            let mut total_w = 0u64;
            for r in &raws {
                let pv = prev.get(&r.pid).map(|a| (a.ticks, a.io_r, a.io_w));
                let (d, acc) = proc_detail_one(r, pv, cores, dt);
                total_r = total_r.saturating_add(acc.io_r);
                total_w = total_w.saturating_add(acc.io_w);
                next.insert(r.pid, acc);
                details.push(d);
            }
            prev = next;
            details.sort_by(|a, b| {
                b.cpu
                    .partial_cmp(&a.cpu)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(b.mem_mb.partial_cmp(&a.mem_mb).unwrap_or(std::cmp::Ordering::Equal))
            });
            let (disk_r, disk_w) = if first_round {
                // 第一轮没有上一帧基线，进程累计 IO 会被误算成速率峰值，跳过
                first_round = false;
                (0.0, 0.0)
            } else {
                (total_r.saturating_sub(prev_r) as f64 / MB / dt.max(0.1), total_w.saturating_sub(prev_w) as f64 / MB / dt.max(0.1))
            };
            prev_r = total_r;
            prev_w = total_w;

            let cur_net = net_totals();
            let rx_kbs = cur_net.0.saturating_sub(prev_net.0) as f64 / 1024.0 / dt.max(0.1);
            let tx_kbs = cur_net.1.saturating_sub(prev_net.1) as f64 / 1024.0 / dt.max(0.1);
            prev_net = cur_net;

            let cur_sys = read_sys_cpu();
            let _cpu_pct = sys_cpu_pct(last_sys, cur_sys);
            last_sys = cur_sys;

            let _ = tx.send(Msg::Details(details));
            let _ = tx.send(Msg::Perf(perf_snapshot(disk_r, disk_w, rx_kbs, tx_kbs)));
            wake();
        }
    });
}

// ------------------------------------------------------------------ 进程操作

pub fn kill_tree(pid: u32) -> Result<(), String> {
    let out = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(crate::sys::CREATE_NO_WINDOW)
        .output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn open_file_location(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("未取到该进程的可执行文件路径（可能需要管理员权限）".to_string());
    }
    let mut cmd = std::process::Command::new("explorer.exe");
    cmd.raw_arg(format!("/select,\"{}\"", path));
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

pub fn set_priority(pid: u32, idx: usize) -> Result<(), String> {
    let cls = match idx {
        0 => PRIO_IDLE,
        1 => PRIO_BELOW,
        2 => PRIO_NORMAL,
        3 => PRIO_ABOVE,
        4 => PRIO_HIGH,
        _ => PRIO_REALTIME,
    };
    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(format!("无法打开进程（错误码 {}），可能需要管理员权限", GetLastError()));
        }
        let ok = SetPriorityClass(h, cls);
        let e = if ok == 0 { GetLastError() } else { 0 };
        CloseHandle(h);
        if ok == 0 {
            Err(format!("设置优先级失败（错误码 {}）", e))
        } else {
            Ok(())
        }
    }
}

pub fn set_affinity(pid: u32, mask: usize) -> Result<(), String> {
    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(format!("无法打开进程（错误码 {}），可能需要管理员权限", GetLastError()));
        }
        let ok = SetProcessAffinityMask(h, mask);
        let e = if ok == 0 { GetLastError() } else { 0 };
        CloseHandle(h);
        if ok == 0 {
            Err(format!("设置 CPU 相关性失败（错误码 {}）", e))
        } else {
            Ok(())
        }
    }
}

/// 效率模式（EcoQoS：ProcessPowerThrottling）
pub fn set_efficiency(pid: u32, on: bool) -> Result<(), String> {
    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(format!("无法打开进程（错误码 {}），可能需要管理员权限", GetLastError()));
        }
        let st = PowerThrottlingState { Version: 1, ControlMask: 1, StateMask: if on { 1 } else { 0 } };
        let ok = SetProcessInformation(h, 4, &st as *const _ as *const c_void, std::mem::size_of::<PowerThrottlingState>() as u32);
        let e = if ok == 0 { GetLastError() } else { 0 };
        CloseHandle(h);
        if ok == 0 {
            Err(format!("切换效率模式失败（错误码 {}，需 Windows 11 或较新系统）", e))
        } else {
            Ok(())
        }
    }
}

// ------------------------------------------------------------------ 启动应用（Run 注册表 + 启动文件夹）

const STARTUP_APPROVED_RUN: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";
const STARTUP_APPROVED_FOLDER: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\StartupFolder";

fn reg_enum_sz(hive: HKEY, subkey: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        let sk = wide(subkey);
        if RegOpenKeyExW(hive, sk.as_ptr(), 0, KEY_READ, &mut h) != 0 {
            return out;
        }
        let mut idx = 0u32;
        loop {
            let mut name = [0u16; 512];
            let mut name_len = name.len() as u32;
            let mut ty = 0u32;
            let mut data = [0u8; 4096];
            let mut data_len = data.len() as u32;
            let r = RegEnumValueW(h, idx, name.as_mut_ptr(), &mut name_len, std::ptr::null(), &mut ty, data.as_mut_ptr(), &mut data_len);
            if r != 0 {
                break;
            }
            idx += 1;
            if (ty == REG_SZ || ty == REG_EXPAND_SZ) && name_len > 0 {
                let key = String::from_utf16_lossy(&name[..name_len as usize]);
                let wlen = (data_len as usize) / 2;
                let mut wv: Vec<u16> = Vec::with_capacity(wlen);
                for i in 0..wlen {
                    wv.push(u16::from_le_bytes([data[i * 2], data[i * 2 + 1]]));
                }
                let end = wv.iter().position(|&c| c == 0).unwrap_or(wv.len());
                let val = String::from_utf16_lossy(&wv[..end]);
                out.push((key, val));
            }
        }
        RegCloseKey(h);
    }
    out
}

fn approved_enabled(hive: HKEY, approved_path: &str, name: &str) -> bool {
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        let sk = wide(approved_path);
        if RegOpenKeyExW(hive, sk.as_ptr(), 0, KEY_READ, &mut h) != 0 {
            return true;
        }
        let nm = wide(name);
        let mut ty = 0u32;
        let mut data = [0u8; 16];
        let mut sz: u32 = data.len() as u32;
        let r = RegQueryValueExW(h, nm.as_ptr(), std::ptr::null(), &mut ty, data.as_mut_ptr(), &mut sz);
        RegCloseKey(h);
        if r != 0 || ty != REG_BINARY || sz == 0 {
            return true;
        }
        data[0] != 3
    }
}

pub fn list_startup() -> Vec<StartupItem> {
    let mut out: Vec<StartupItem> = Vec::new();
    let runs: [(HKEY, u8, &str, &str, &str); 3] = [
        (HKEY_CURRENT_USER, 0, "HKCU\\Run", "Software\\Microsoft\\Windows\\CurrentVersion\\Run", STARTUP_APPROVED_RUN),
        (HKEY_LOCAL_MACHINE, 1, "HKLM\\Run", "Software\\Microsoft\\Windows\\CurrentVersion\\Run", STARTUP_APPROVED_RUN),
        (
            HKEY_LOCAL_MACHINE,
            1,
            "HKLM\\Run(32)",
            "Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Run",
            "Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run",
        ),
    ];
    for (hive, h, src, key, approved) in runs {
        for (name, cmd) in reg_enum_sz(hive, key) {
            let en = approved_enabled(hive, approved, &name);
            out.push(StartupItem { name: name.clone(), cmd, source: src.to_string(), hive: h, approved_path: approved.to_string(), enabled: en });
        }
    }
    let folders: [(bool, String, &str); 2] = [
        (false, std::env::var("APPDATA").unwrap_or_default() + "\\Microsoft\\Windows\\Start Menu\\Programs\\Startup", "用户启动文件夹"),
        (true, std::env::var("ProgramData").unwrap_or_default() + "\\Microsoft\\Windows\\Start Menu\\Programs\\Startup", "公共启动文件夹"),
    ];
    for (is_hklm, dir, src) in folders {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                let fname = e.file_name().to_string_lossy().to_string();
                if fname.eq_ignore_ascii_case("desktop.ini") {
                    continue;
                }
                let hive = if is_hklm { HKEY_LOCAL_MACHINE } else { HKEY_CURRENT_USER };
                let en = approved_enabled(hive, STARTUP_APPROVED_FOLDER, &fname);
                out.push(StartupItem {
                    name: fname,
                    cmd: e.path().to_string_lossy().to_string(),
                    source: src.to_string(),
                    hive: if is_hklm { 1 } else { 0 },
                    approved_path: STARTUP_APPROVED_FOLDER.to_string(),
                    enabled: en,
                });
            }
        }
    }
    out
}

pub fn set_startup_enabled(item: &StartupItem, enable: bool) -> Result<(), String> {
    let hive = if item.hive == 0 { HKEY_CURRENT_USER } else { HKEY_LOCAL_MACHINE };
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        let sk = wide(&item.approved_path);
        let mut disp: u32 = 0;
        let r = RegCreateKeyExW(hive, sk.as_ptr(), 0, std::ptr::null(), REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, std::ptr::null(), &mut h, &mut disp);
        if r != 0 {
            return Err(format!("无法写入启动项设置（错误码 {}，HKLM 项需要管理员权限）", r));
        }
        let nm = wide(&item.name);
        let mut data = [0u8; 12];
        data[0] = if enable { 2 } else { 3 };
        let r = RegSetValueExW(h, nm.as_ptr(), 0, REG_BINARY, data.as_ptr(), 12);
        RegCloseKey(h);
        if r != 0 {
            return Err(format!("写入注册表失败（错误码 {}）", r));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ 服务

fn svc_start_type(cfg: &QUERY_SERVICE_CONFIGW) -> &'static str {
    match cfg.dwStartType {
        0 => "引导启动",
        1 => "系统启动",
        2 => "自动",
        3 => "手动",
        4 => "已禁用",
        _ => "未知",
    }
}

pub fn list_services() -> Vec<SvcInfo> {
    let mut out = Vec::new();
    unsafe {
        let hscm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ENUMERATE_SERVICE | SC_MANAGER_CONNECT);
        if hscm.is_null() {
            return out;
        }
        // 两步枚举：先用小缓冲拿所需字节数（SCM 直接传超大缓冲可能返回 RPC_X_BAD_STUB_DATA），再按需分配 8 字节对齐缓冲
        let mut needed: u32 = 0;
        let mut returned: u32 = 0;
        let mut resume: u32 = 0;
        let mut tiny = [0u64; 32];
        let _ = EnumServicesStatusExW(hscm, 0, SERVICE_WIN32, SERVICE_STATE_ALL, tiny.as_mut_ptr() as *mut u8, 256, &mut needed, &mut returned, &mut resume, std::ptr::null());
        let cap = if needed > 0 { needed as usize + 16384 } else { 256 * 1024 };
        let mut buf: Vec<u64> = vec![0u64; cap / 8 + 1];
        returned = 0;
        resume = 0;
        let mut r = EnumServicesStatusExW(
            hscm,
            0,
            SERVICE_WIN32,
            SERVICE_STATE_ALL,
            buf.as_mut_ptr() as *mut u8,
            (buf.len() * 8) as u32,
            &mut needed,
            &mut returned,
            &mut resume,
            std::ptr::null(),
        );
        if r == 0 && needed as usize > buf.len() * 8 {
            buf = vec![0u64; needed as usize / 8 + 4096];
            returned = 0;
            resume = 0;
            r = EnumServicesStatusExW(hscm, 0, SERVICE_WIN32, SERVICE_STATE_ALL, buf.as_mut_ptr() as *mut u8, (buf.len() * 8) as u32, &mut needed, &mut returned, &mut resume, std::ptr::null());
        }
        if r != 0 {
            let items = buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW;
            for i in 0..returned as usize {
                let it = &*items.add(i);
                let get_str = |p: *const u16| -> String {
                    if p.is_null() {
                        return String::new();
                    }
                    let mut len = 0usize;
                    while *p.add(len) != 0 && len < 512 {
                        len += 1;
                    }
                    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                };
                let name = get_str(it.lpServiceName);
                let display = get_str(it.lpDisplayName);
                let st = &it.ServiceStatusProcess;
                let running = st.dwCurrentState == 4;
                let state = match st.dwCurrentState {
                    1 => "已停止",
                    2 => "正在启动",
                    3 => "正在停止",
                    4 => "正在运行",
                    5 => "继续挂起",
                    6 => "正在暂停",
                    7 => "已暂停",
                    _ => "未知",
                };
                let mut start_type = "未知".to_string();
                let wname = wide(&name);
                let hs = OpenServiceW(hscm, wname.as_ptr(), SERVICE_QUERY_CONFIG);
                if !hs.is_null() {
                    let mut cbuf = [0u8; 8192];
                    let mut cneed: u32 = 0;
                    if QueryServiceConfigW(hs, cbuf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW, cbuf.len() as u32, &mut cneed) != 0 {
                        let cfg = &*(cbuf.as_ptr() as *const QUERY_SERVICE_CONFIGW);
                        start_type = svc_start_type(cfg).to_string();
                    }
                    CloseServiceHandle(hs);
                }
                out.push(SvcInfo { name, display, state: state.to_string(), running, start_type, pid: st.dwProcessId });
            }
        }
        CloseServiceHandle(hscm);
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

pub fn svc_control(name: &str, start: bool) -> Result<(), String> {
    unsafe {
        let hscm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if hscm.is_null() {
            return Err("无法连接服务控制管理器".to_string());
        }
        let wname = wide(name);
        let h = OpenServiceW(hscm, wname.as_ptr(), if start { SERVICE_START } else { SERVICE_STOP | 0x0004 });
        if h.is_null() {
            let e = GetLastError();
            CloseServiceHandle(hscm);
            return Err(format!("无法打开服务「{}」（错误码 {}，可能需要管理员权限）", name, e));
        }
        let r = if start {
            StartServiceW(h, 0, std::ptr::null())
        } else {
            let mut st: SERVICE_STATUS = std::mem::zeroed();
            ControlService(h, SERVICE_CONTROL_STOP, &mut st)
        };
        let e = if r == 0 { GetLastError() } else { 0 };
        CloseServiceHandle(h);
        CloseServiceHandle(hscm);
        if r == 0 {
            Err(format!("操作服务「{}」失败（错误码 {}）", name, e))
        } else {
            Ok(())
        }
    }
}

// ------------------------------------------------------------------ 用户会话

pub fn list_users() -> Vec<UserSession> {
    let mut out = Vec::new();
    unsafe {
        let mut info: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
        let mut count: u32 = 0;
        if WTSEnumerateSessionsW(std::ptr::null_mut(), 0, 1, &mut info, &mut count) == 0 {
            return out;
        }
        for i in 0..count as usize {
            let s = &*info.add(i);
            let mut user = String::new();
            let mut buf: *mut u16 = std::ptr::null_mut();
            let mut bytes: u32 = 0;
            if WTSQuerySessionInformationW(std::ptr::null_mut(), s.SessionId, 5, &mut buf, &mut bytes) != 0 && !buf.is_null() {
                let wlen = bytes as usize / 2;
                let slice = std::slice::from_raw_parts(buf, wlen);
                let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                user = String::from_utf16_lossy(&slice[..end]);
                WTSFreeMemory(buf as *mut c_void);
            }
            let state = match s.State {
                0 => "活动",
                1 => "已连接",
                2 => "连接中",
                3 => "正在断开",
                4 => "已断开",
                5 => "侦听中",
                6 => "复位中",
                _ => "未知",
            };
            out.push(UserSession { id: s.SessionId, user, state: state.to_string(), active: s.State == 0 });
        }
        WTSFreeMemory(info as *mut c_void);
    }
    out
}
