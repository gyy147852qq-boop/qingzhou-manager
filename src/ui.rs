// ui.rs —— 界面（v2.2 图吧工具箱风格）：深色分类栏 + 硬件信息条 + 瓦片按钮 / 列表
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, CornerRadius, CursorIcon, FontFamily, FontId, Margin, RichText, Sense, Stroke, StrokeKind};

use crate::sys::{self, BigFile, DriveInfo, JunkDef, Msg, ProcInfo, Sample};
use crate::tm::{self, PerfSnap, ProcDetail, SvcInfo, StartupItem, UserSession};
use std::collections::{HashMap, HashSet, VecDeque};

const HIST: usize = 60;

// ------------------------------------------------------------------ 调色板（深色工具箱）
const BG: Color32 = Color32::from_rgb(24, 25, 28);
const PANEL: Color32 = Color32::from_rgb(33, 35, 40);
const PANEL2: Color32 = Color32::from_rgb(42, 45, 52);
const TILE: Color32 = Color32::from_rgb(50, 54, 62);
const TILE_HOVER: Color32 = Color32::from_rgb(62, 68, 80);
const TILE_BORDER: Color32 = Color32::from_rgb(74, 80, 94);
const LINE: Color32 = Color32::from_rgb(56, 61, 72);
const TEXT: Color32 = Color32::from_rgb(232, 235, 242);
const TEXT2: Color32 = Color32::from_rgb(158, 165, 180);
const MUTED: Color32 = Color32::from_rgb(112, 119, 134);
const ACCENT: Color32 = Color32::from_rgb(59, 130, 246);
const ACCENT_DARK: Color32 = Color32::from_rgb(37, 99, 235);
const ACCENT_SOFT: Color32 = Color32::from_rgb(25, 46, 84);
const GREEN: Color32 = Color32::from_rgb(52, 211, 153);
const GREEN_SOFT: Color32 = Color32::from_rgb(18, 56, 48);
const AMBER: Color32 = Color32::from_rgb(251, 191, 36);
const AMBER_SOFT: Color32 = Color32::from_rgb(62, 46, 20);
const RED: Color32 = Color32::from_rgb(248, 113, 113);
const RED_SOFT: Color32 = Color32::from_rgb(64, 30, 33);

const SIDEBAR_W: f32 = 196.0;
const HEADER_H: f32 = 128.0;

fn cr(n: u8) -> CornerRadius {
    CornerRadius::same(n)
}

fn font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

fn f_bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

/// 头像 / 图标片的配色（深底 + 亮字）
fn tint(idx: usize) -> (Color32, Color32) {
    const PAL: [(Color32, Color32); 6] = [
        (Color32::from_rgb(30, 58, 138), Color32::from_rgb(147, 197, 253)),
        (Color32::from_rgb(6, 78, 59), Color32::from_rgb(110, 231, 183)),
        (Color32::from_rgb(113, 63, 18), Color32::from_rgb(253, 230, 138)),
        (Color32::from_rgb(76, 29, 149), Color32::from_rgb(196, 181, 253)),
        (Color32::from_rgb(127, 29, 29), Color32::from_rgb(252, 165, 165)),
        (Color32::from_rgb(22, 78, 99), Color32::from_rgb(103, 232, 249)),
    ];
    PAL[idx % PAL.len()]
}

fn junk_glyph(i: usize) -> &'static str {
    match i {
        0 => "临",
        1 => "系",
        2 => "更",
        3 => "图",
        4 => "网",
        5 => "DX",
        6 => "E",
        7 => "C",
        8 => "崩",
        9 => "报",
        10 => "传",
        11 => "回",
        _ => "·",
    }
}

// ------------------------------------------------------------------ 状态类型

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Dash,
    Proc,
    Perf,
    Startup,
    Users,
    Details,
    Services,
    Junk,
    Disk,
    DiskGrow,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BtnKind {
    Primary,
    Secondary,
    Danger,
}

enum Action {
    Kill(u32, String),
    KillTree(u32, String),
    StopService(String),
    CleanJunk,
    EmptyRecycle,
    Move,
    MoveZip,
    Optimize(String),
}

struct Confirm {
    title: String,
    body: String,
    action: Action,
}

struct Shot {
    dir: PathBuf,
    step: u8,
    t0: f64,
    requested: bool,
    dbg_t: f64,
}

/// 磁盘增长监控：每 20 秒记录一次各盘已用空间，保留最近 7 天（同步落盘到 LOCALAPPDATA）
const DISK_WINDOW_S: f64 = 7.0 * 86400.0;
const DISK_MAX_POINTS: usize = 30240;
const DISK_SAMPLE_GAP: f64 = 20.0;

fn wall_now() -> f64 {
    chrono::Local::now().timestamp_millis() as f64 / 1000.0
}

#[derive(Clone, Default)]
struct DiskPt {
    t: f64,
    used_gb: f64,
    total_gb: f64,
}

#[derive(Clone)]
struct DiskGrowRow {
    letter: String,
    media: &'static str,
    total_gb: f64,
    used_gb: f64,
    free_gb: f64,
    used_pct: f32,
    points: usize,
    span_h: f64,
    first_gb: f64,
    total_delta: f64,
    d1h: Option<f64>,
    d24h: Option<f64>,
    /// 近期（最多最近 6 小时）折算的每天增长 GB
    rate_gb_day: f64,
    /// 0 快速增长 1 持续增长 2 平稳 3 采样中 4 空间释放
    verdict: u8,
    /// 按近期速率预计多少天后写满（速率过小则为 None）
    days_left: Option<f64>,
    spark: Vec<f32>,
}

#[derive(Clone)]
struct DirRow {
    path: String,
    bytes: u64,
    prev: Option<u64>,
    delta: Option<i64>,
}

pub struct App {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    is_admin: bool,
    page: Page,
    last_now: f64,
    hw_line: String,
    sample: Sample,
    samples: u64,
    procs: Vec<ProcInfo>,
    sel_pid: Option<u32>,
    // 任务管理器：进程详情 / 性能 / 启动项 / 用户 / 服务
    details: Vec<ProcDetail>,
    perf: PerfSnap,
    hist_cpu: Vec<f32>,
    hist_mem: Vec<f32>,
    hist_gpu: Vec<f32>,
    hist_disk: Vec<f32>,
    hist_net: Vec<f32>,
    startup: Vec<StartupItem>,
    services: Vec<SvcInfo>,
    users: Vec<UserSession>,
    sel_proc_pid: Option<u32>,
    sel_detail_pid: Option<u32>,
    sel_startup: Option<usize>,
    sel_svc: Option<String>,
    eco_pids: HashSet<u32>,
    loaded_page: Option<Page>,
    // 垃圾清理
    junk_defs: Vec<JunkDef>,
    junk_sizes: Vec<Option<u64>>,
    junk_checked: Vec<bool>,
    junk_scanning: bool,
    junk_cleaning: bool,
    junk_status: String,
    // 磁盘整理
    drives: Vec<DriveInfo>,
    sel_drive: usize,
    target_drive: String,
    drives_ts: f64,
    big_files: Vec<BigFile>,
    big_checked: Vec<bool>,
    big_scanning: bool,
    big_scanned: bool,
    big_progress: (u64, u64),
    big_cancel: Arc<AtomicBool>,
    disk_status: String,
    move_status: String,
    moving: bool,
    /// 迁移方式：true = 先无损压缩成 ZIP 再放到目标盘，false = 直接复制迁移
    zip_move: bool,
    /// 大文件扫描：true = 只列出「2 个月未使用」的大文件
    big_stale_only: bool,
    // 磁盘增长监控（固态 / 机械硬盘已用空间历史 + 目录占用快照）
    disk_hist: HashMap<String, VecDeque<DiskPt>>,
    disk_rows: Vec<DiskGrowRow>,
    disk_samples: u32,
    dir_rows: Vec<DirRow>,
    dir_prev: HashMap<String, u64>,
    dir_scanning: bool,
    dir_cancel: Arc<AtomicBool>,
    dir_status: String,
    dir_scanned_once: bool,
    // 对话框
    confirm: Option<Confirm>,
    alert: Option<(String, String)>,
    toast: Option<(String, f64)>,
    shot: Option<Shot>,
}

impl App {
    pub fn new(ctx: egui::Context, shot_dir: Option<PathBuf>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<Msg>();
        let defs = sys::junk_defs();
        let n = defs.len();
        let shot = shot_dir.map(|d| {
            let _ = std::fs::create_dir_all(&d);
            Shot { dir: d, step: 0, t0: 0.0, requested: false, dbg_t: -10.0 }
        });
        let mut app = Self {
            tx,
            rx,
            is_admin: sys::is_admin(),
            page: Page::Dash,
            last_now: 0.0,
            hw_line: String::new(),
            sample: Sample::default(),
            samples: 0,
            procs: Vec::new(),
            sel_pid: None,
            details: Vec::new(),
            perf: PerfSnap::default(),
            hist_cpu: Vec::new(),
            hist_mem: Vec::new(),
            hist_gpu: Vec::new(),
            hist_disk: Vec::new(),
            hist_net: Vec::new(),
            startup: Vec::new(),
            services: Vec::new(),
            users: Vec::new(),
            sel_proc_pid: None,
            sel_detail_pid: None,
            sel_startup: None,
            sel_svc: None,
            eco_pids: HashSet::new(),
            loaded_page: None,
            junk_defs: defs,
            junk_sizes: vec![None; n],
            junk_checked: vec![false; n],
            junk_scanning: false,
            junk_cleaning: false,
            junk_status: String::new(),
            drives: sys::list_drives(),
            sel_drive: 0,
            target_drive: String::new(),
            drives_ts: -100.0,
            big_files: Vec::new(),
            big_checked: Vec::new(),
            big_scanning: false,
            big_scanned: false,
            big_progress: (0, 0),
            big_cancel: Arc::new(AtomicBool::new(false)),
            disk_status: String::new(),
            move_status: String::new(),
            moving: false,
            zip_move: false,
            big_stale_only: false,
            disk_hist: HashMap::new(),
            disk_rows: Vec::new(),
            disk_samples: 0,
            dir_rows: Vec::new(),
            dir_prev: HashMap::new(),
            dir_scanning: false,
            dir_cancel: Arc::new(AtomicBool::new(false)),
            dir_status: String::new(),
            dir_scanned_once: false,
            confirm: None,
            alert: None,
            toast: None,
            shot,
        };
        app.pick_default_target();
        app.load_persisted();
        app.track_disks(false);
        let wake_ctx = ctx.clone();
        sys::spawn_sampler(app.tx.clone(), move || wake_ctx.request_repaint());
        let wake2 = ctx.clone();
        tm::spawn_ext_sampler(app.tx.clone(), move || wake2.request_repaint());
        app
    }

    fn pick_default_target(&mut self) {
        let sel = self.drives.get(self.sel_drive).map(|d| d.letter.clone()).unwrap_or_default();
        let best = self
            .drives
            .iter()
            .filter(|d| d.letter != sel)
            .max_by(|a, b| a.free_gb.partial_cmp(&b.free_gb).unwrap_or(std::cmp::Ordering::Equal))
            .map(|d| d.letter.clone());
        self.target_drive = best.unwrap_or_default();
    }

    fn refresh_drives(&mut self, now: f64) {
        let new = sys::list_drives();
        if !new.is_empty() {
            self.drives = new;
            if self.sel_drive >= self.drives.len() {
                self.sel_drive = 0;
            }
            let sel_letter = self.drives[self.sel_drive].letter.clone();
            let ok = !self.target_drive.is_empty() && self.target_drive != sel_letter && self.drives.iter().any(|d| d.letter == self.target_drive);
            if !ok {
                self.pick_default_target();
            }
        }
        self.drives_ts = now;
    }

    // ------------------------------------------------------------ 消息处理
    fn pump(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Sample(s) => {
                    self.sample = s;
                    self.samples += 1;
                    push_hist(&mut self.hist_cpu, s.cpu);
                    push_hist(&mut self.hist_mem, s.mem_pct);
                    push_hist(&mut self.hist_gpu, if s.gpu_has { s.gpu } else { 0.0 });
                }
                Msg::Hw(l) => self.hw_line = l,
                Msg::Procs(p) => self.procs = p,
                Msg::Details(d) => {
                    self.details = d;
                }
                Msg::Perf(pf) => {
                    push_hist(&mut self.hist_disk, (pf.disk_r_mbs + pf.disk_w_mbs) as f32);
                    push_hist(&mut self.hist_net, (pf.net_rx_kbs + pf.net_tx_kbs) as f32);
                    self.perf = pf;
                }
                Msg::JunkProgress(t) => self.junk_status = t,
                Msg::JunkRow(i, n) => {
                    if i < self.junk_sizes.len() {
                        self.junk_sizes[i] = Some(n);
                    }
                }
                Msg::JunkDone => {
                    self.junk_scanning = false;
                    let mut total = 0u64;
                    let mut cnt = 0usize;
                    for i in 0..self.junk_defs.len() {
                        let allowed = !self.junk_defs[i].admin || self.is_admin;
                        let sz = self.junk_sizes[i].unwrap_or(0);
                        if allowed && sz > 0 {
                            total = total.saturating_add(sz);
                            self.junk_checked[i] = true;
                            cnt += 1;
                        }
                    }
                    self.junk_status = format!("扫描完成 · 找到 {} 项可清理垃圾，合计 {}", cnt, sys::fmt_size(total as f64));
                }
                Msg::JunkCleanProgress(t) => self.junk_status = t,
                Msg::JunkCleanRow(i, freed) => {
                    if i < self.junk_sizes.len() {
                        self.junk_sizes[i] = self.junk_sizes[i].map(|x| x.saturating_sub(freed));
                        self.junk_checked[i] = false;
                    }
                }
                Msg::JunkCleanDone(total) => {
                    self.junk_cleaning = false;
                    self.junk_status = format!("清理完成 · 本次共释放 {} 空间", sys::fmt_size(total as f64));
                    self.toast = Some((format!("垃圾清理完成，释放 {}", sys::fmt_size(total as f64)), self.last_now + 4.0));
                    self.refresh_drives(self.last_now);
                }
                Msg::BigProgress(nf, nd) => self.big_progress = (nf, nd),
                Msg::BigDone(files) => {
                    self.big_scanning = false;
                    self.big_scanned = true;
                    let total: u64 = files.iter().map(|f| f.size).sum();
                    self.big_checked = vec![false; files.len()];
                    let cond = big_cond_text(if self.big_stale_only { 60 } else { 0 });
                    self.disk_status = if files.is_empty() {
                        format!("没有找到 {}", cond)
                    } else {
                        format!("找到 {} 个大文件（{}），合计 {}", files.len(), cond, sys::fmt_size(total as f64))
                    };
                    self.big_files = files;
                }
                Msg::MoveProgress(i, n, name) => {
                    self.move_status = format!("正在迁移（{}/{}）：{}", i, n, name);
                }
                Msg::MoveDone(rep) => {
                    self.moving = false;
                    let mut nf = Vec::new();
                    for f in self.big_files.iter() {
                        if Path::new(&f.path).exists() {
                            nf.push(f.clone());
                        }
                    }
                    self.big_files = nf;
                    self.big_checked = vec![false; self.big_files.len()];
                    let zip_note = if rep.packed > 0 && rep.freed > 0 {
                        format!(
                            "，压缩后占用 {}（省 {:.0}%）",
                            sys::fmt_size(rep.packed as f64),
                            ((1.0 - rep.packed as f64 / rep.freed as f64) * 100.0).clamp(0.0, 99.0)
                        )
                    } else {
                        String::new()
                    };
                    self.move_status = format!(
                        "迁移完成：成功 {} 个文件，释放 {} 空间{}{}",
                        rep.moved,
                        sys::fmt_size(rep.freed as f64),
                        zip_note,
                        if rep.failed.is_empty() { String::new() } else { format!("，失败 {} 个", rep.failed.len()) }
                    );
                    let mut body = if rep.packed > 0 {
                        format!(
                            "成功无损压缩迁移 {} 个文件：源盘释放 {}，目标盘压缩包占用 {}（已解压校验 CRC32 一致）。\n压缩包位于目标盘「整理归档\\压缩件」目录，可直接用资源管理器、7-Zip 或 WinRAR 解压还原。",
                            rep.moved,
                            sys::fmt_size(rep.freed as f64),
                            sys::fmt_size(rep.packed as f64)
                        )
                    } else {
                        format!("成功迁移 {} 个文件，释放源盘 {} 空间。", rep.moved, sys::fmt_size(rep.freed as f64))
                    };
                    if !rep.failed.is_empty() {
                        body.push_str("\n\n以下文件未能迁移：\n");
                        for f in rep.failed.iter().take(6) {
                            body.push_str(&format!("· {}\n", f));
                        }
                        if rep.failed.len() > 6 {
                            body.push_str(&format!("…… 共 {} 个失败\n", rep.failed.len()));
                        }
                    }
                    self.alert = Some(("迁移结果".to_string(), body));
                    self.refresh_drives(self.last_now);
                }
                Msg::DirProgress(i, n, path) => {
                    self.dir_status = format!("正在扫描目录占用（{}/{}）：{}", i + 1, n, trunc_chars(&path, 56));
                }
                Msg::DirDone(out, complete) => {
                    self.dir_scanning = false;
                    self.dir_scanned_once = true;
                    let prev = self.dir_prev.clone();
                    let n = out.len();
                    let sum: u64 = out.iter().map(|x| x.1).sum();
                    let mut rows: Vec<DirRow> = out
                        .iter()
                        .map(|(p, b)| {
                            let pv = prev.get(p).copied();
                            DirRow { path: p.clone(), bytes: *b, prev: pv, delta: pv.map(|x| *b as i64 - x as i64) }
                        })
                        .collect();
                    rows.sort_by(|a, b| match (a.delta, b.delta) {
                        (Some(x), Some(y)) => y.cmp(&x),
                        (Some(_), None) => std::cmp::Ordering::Less,
                        (None, Some(_)) => std::cmp::Ordering::Greater,
                        (None, None) => b.bytes.cmp(&a.bytes),
                    });
                    if complete {
                        sys::save_dir_snapshot(&out);
                        self.dir_prev = out.into_iter().collect();
                        self.dir_status = if prev.is_empty() {
                            format!("扫描完成：共 {} 个目录，合计 {}。已保存快照，下次再扫描即可对比出增长最多的目录", n, sys::fmt_size(sum as f64))
                        } else {
                            let up = rows.iter().filter(|r| r.delta.unwrap_or(0) > 0).count();
                            format!("扫描完成：共 {} 个目录，合计 {}；其中 {} 个目录比上次快照变大（按增长量降序排列）", n, sys::fmt_size(sum as f64), up)
                        };
                    } else {
                        self.dir_status = format!("本次已统计 {} 个目录（已手动停止或限时），为部分结果，未覆盖上次完整快照；可重新点「扫描目录占用」完整统计", n);
                    }
                    self.dir_rows = rows;
                }
            }
        }
    }

    // ------------------------------------------------------------ 后台任务
    fn start_junk_scan(&mut self) {
        if self.junk_scanning || self.junk_cleaning {
            return;
        }
        self.junk_scanning = true;
        for s in self.junk_sizes.iter_mut() {
            *s = None;
        }
        for c in self.junk_checked.iter_mut() {
            *c = false;
        }
        self.junk_status = "正在扫描垃圾文件…".to_string();
        let tx = self.tx.clone();
        let defs = self.junk_defs.clone();
        std::thread::spawn(move || {
            for (i, d) in defs.iter().enumerate() {
                let _ = tx.send(Msg::JunkProgress(format!("正在扫描：{}", d.name)));
                let n = sys::def_size(d);
                let _ = tx.send(Msg::JunkRow(i, n));
            }
            let _ = tx.send(Msg::JunkDone);
        });
    }

    // 一键清空回收站（后台线程；与「清理选中项」共用 JunkCleanRow/JunkCleanDone 消息流）
    fn start_empty_recycle(&mut self) {
        if self.junk_scanning || self.junk_cleaning {
            return;
        }
        let Some(ri) = self.junk_defs.iter().position(|d| d.recycle) else { return };
        let before = self.junk_sizes.get(ri).and_then(|x| *x).unwrap_or(0);
        self.junk_cleaning = true;
        self.junk_status = "正在清空回收站…".to_string();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::JunkCleanProgress("正在清空回收站…".to_string()));
            let before = if before == 0 { sys::recycle_bytes() } else { before };
            sys::empty_recycle_bin();
            let after = sys::recycle_bytes();
            let freed = before.saturating_sub(after);
            let _ = tx.send(Msg::JunkCleanRow(ri, freed));
            let _ = tx.send(Msg::JunkRow(ri, after));
            let _ = tx.send(Msg::JunkCleanDone(freed));
        });
    }

    fn start_junk_clean(&mut self) {
        if self.junk_scanning || self.junk_cleaning {
            return;
        }
        let items: Vec<(usize, JunkDef)> = self
            .junk_defs
            .iter()
            .enumerate()
            .filter(|(i, d)| self.junk_checked[*i] && (!d.admin || self.is_admin))
            .map(|(i, d)| (i, d.clone()))
            .collect();
        if items.is_empty() {
            return;
        }
        self.junk_cleaning = true;
        self.junk_status = "正在清理…".to_string();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut total = 0u64;
            for (i, d) in items {
                let _ = tx.send(Msg::JunkCleanProgress(format!("正在清理：{}", d.name)));
                let freed = sys::clear_def(&d);
                total = total.saturating_add(freed);
                let _ = tx.send(Msg::JunkCleanRow(i, freed));
            }
            let _ = tx.send(Msg::JunkCleanDone(total));
        });
    }

    fn start_big_scan(&mut self) {
        if self.big_scanning || self.moving {
            return;
        }
        let Some(d) = self.drives.get(self.sel_drive).cloned() else { return };
        self.big_scanning = true;
        self.big_scanned = false;
        self.big_files.clear();
        self.big_checked.clear();
        self.big_progress = (0, 0);
        self.big_cancel.store(false, Ordering::Relaxed);
        let idle_days = if self.big_stale_only { 60 } else { 0 };
        self.disk_status = format!("正在扫描 {} 的大文件（{}）…", d.letter, big_cond_text(idle_days));
        let tx = self.tx.clone();
        let cancel = self.big_cancel.clone();
        let root = format!("{}\\", d.letter);
        std::thread::spawn(move || {
            let mut last = Instant::now();
            let files = sys::scan_big(Path::new(&root), 10 * 1024 * 1024, idle_days, &cancel, |nf, nd| {
                if last.elapsed() > Duration::from_millis(120) {
                    last = Instant::now();
                    let _ = tx.send(Msg::BigProgress(nf, nd));
                }
            });
            let _ = tx.send(Msg::BigDone(files));
        });
    }

    fn start_move(&mut self) {
        if self.moving {
            return;
        }
        let sel: Vec<(String, u64)> = self
            .big_files
            .iter()
            .zip(self.big_checked.iter())
            .filter(|(_, c)| **c)
            .map(|(f, _)| (f.path.clone(), f.size))
            .collect();
        if sel.is_empty() {
            return;
        }
        let target = self.target_drive.clone();
        if target.is_empty() {
            self.alert = Some(("提示".to_string(), "请先选择目标磁盘".to_string()));
            return;
        }
        self.moving = true;
        self.move_status = "正在迁移…".to_string();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut last = Instant::now();
            let rep = sys::move_files(&sel, &target, |i, n, name| {
                if last.elapsed() > Duration::from_millis(150) || i == n {
                    last = Instant::now();
                    let _ = tx.send(Msg::MoveProgress(i, n, name.to_string()));
                }
            });
            let _ = tx.send(Msg::MoveDone(rep));
        });
    }

    fn start_zip_move(&mut self) {
        if self.moving {
            return;
        }
        let sel: Vec<(String, u64)> = self
            .big_files
            .iter()
            .zip(self.big_checked.iter())
            .filter(|(_, c)| **c)
            .map(|(f, _)| (f.path.clone(), f.size))
            .collect();
        if sel.is_empty() {
            return;
        }
        let target = self.target_drive.clone();
        if target.is_empty() {
            self.alert = Some(("提示".to_string(), "请先选择目标磁盘".to_string()));
            return;
        }
        self.moving = true;
        self.move_status = "正在无损压缩并迁移…".to_string();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut last = Instant::now();
            let rep = sys::zip_move_files(&sel, &target, |i, n, name| {
                if last.elapsed() > Duration::from_millis(150) || i == n {
                    last = Instant::now();
                    let _ = tx.send(Msg::MoveProgress(i, n, format!("压缩 {}", name)));
                }
            });
            let _ = tx.send(Msg::MoveDone(rep));
        });
    }

    fn run_confirm(&mut self, ctx: &egui::Context, action: Action) {
        match action {
            Action::Kill(pid, name) => match sys::kill_pid(pid) {
                Ok(()) => {
                    self.sel_pid = None;
                    self.sel_proc_pid = None;
                    self.sel_detail_pid = None;
                    self.toast = Some((format!("已结束进程 {}（PID {}）", name, pid), self.last_now + 4.0));
                }
                Err(e) => self.alert = Some(("结束进程失败".to_string(), format!("无法结束 {}（PID {}）：\n{}", name, pid, e))),
            },
            Action::CleanJunk => self.start_junk_clean(),
            Action::EmptyRecycle => self.start_empty_recycle(),
            Action::Move => self.start_move(),
            Action::MoveZip => self.start_zip_move(),
            Action::Optimize(letter) => match sys::optimize_volume(&letter) {
                Ok(()) => self.alert = Some((
                    "已启动磁盘优化".to_string(),
                    format!("系统已弹出磁盘优化窗口并开始处理 {}（/O：SSD 执行 TRIM 重修剪，HDD 执行碎片整理）。\n优化期间可以继续使用电脑。", letter),
                )),
                Err(e) => self.alert = Some(("无法启动磁盘优化".to_string(), e)),
            },
            Action::KillTree(pid, name) => match tm::kill_tree(pid) {
                Ok(()) => {
                    self.sel_pid = None;
                    self.sel_proc_pid = None;
                    self.sel_detail_pid = None;
                    self.toast = Some((format!("已结束进程树 {}（PID {}）", name, pid), self.last_now + 4.0));
                }
                Err(e) => self.alert = Some(("结束进程树失败".to_string(), format!("无法结束 {}（PID {}）的进程树：\n{}", name, pid, e))),
            },
            Action::StopService(name) => match tm::svc_control(&name, false) {
                Ok(()) => {
                    self.toast = Some((format!("已发送停止指令：{}", name), self.last_now + 4.0));
                    self.services = tm::list_services();
                    self.sel_svc = None;
                }
                Err(e) => self.alert = Some(("停止服务失败".to_string(), e)),
            },
        }
        let _ = ctx;
    }

    fn restart_as_admin(&mut self, ctx: &egui::Context) {
        let exe = std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
        let ps = format!("Start-Process -FilePath '{}' -Verb RunAs", exe.replace('\'', "''"));
        let _ = std::process::Command::new("powershell")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
            .creation_flags(sys::CREATE_NO_WINDOW)
            .spawn();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    // ------------------------------------------------------------ 诊断
    fn issues(&self) -> Vec<(u8, String)> {
        let mut v = Vec::new();
        let s = self.sample;
        if s.cpu >= 85.0 {
            v.push((1, format!("CPU 占用率偏高（{:.0}%），请在下方进程列表查看占用最高的程序", s.cpu)));
        }
        if !s.gpu_has {
            v.push((0, "未检测到 NVIDIA 显卡信息（nvidia-smi 不可用），GPU 占用率暂无法显示".to_string()));
        } else if s.gpu_temp >= 80.0 {
            v.push((2, format!("显卡温度偏高（{:.0}℃），建议降低画质或暂停大型游戏、渲染任务", s.gpu_temp)));
        }
        if s.mem_pct >= 85.0 {
            v.push((1, format!("内存占用率偏高（{:.0}%，已用 {:.1} GB），建议关闭暂时不用的程序", s.mem_pct, s.mem_used_gb)));
        }
        for d in &self.drives {
            if d.used_pct >= 90.0 {
                let lvl = if d.used_pct >= 95.0 { 2 } else { 1 };
                v.push((lvl, format!("磁盘 {} 空间不足（剩余 {:.1} GB，已用 {:.0}%），可到「垃圾清理」清垃圾或到「磁盘整理」迁移大文件", d.letter, d.free_gb, d.used_pct)));
            }
        }
        if !self.is_admin {
            v.push((0, "当前为普通权限：部分系统垃圾项与磁盘优化不可用，可点击左下角「以管理员身份重启」".to_string()));
        }
        v
    }
    // ------------------------------------------------------------ 顶部硬件信息条（图吧风）
    fn header(&mut self, ui: &mut egui::Ui) {
        let w = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(egui::vec2(w, HEADER_H), Sense::hover());
        let p = ui.painter_at(rect);
        p.rect_filled(rect, CornerRadius::ZERO, PANEL);
        p.rect_filled(egui::Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - 1.0), rect.right_bottom()), CornerRadius::ZERO, LINE);
        // 顶行：运行状态 + 时钟
        let top_cy = rect.top() + 17.0;
        p.circle_filled(egui::pos2(rect.left() + 20.0, top_cy), 3.2, GREEN);
        p.text(egui::pos2(rect.left() + 31.0, top_cy), Align2::LEFT_CENTER, "实时监控中", font(11.2), TEXT2);
        p.text(egui::pos2(rect.left() + 112.0, top_cy), Align2::LEFT_CENTER, "采样间隔 1 秒", font(11.0), MUTED);
        let now_txt = chrono::Local::now().format("%H:%M:%S").to_string();
        p.text(egui::pos2(rect.right() - 16.0, top_cy), Align2::RIGHT_CENTER, now_txt, f_bold(13.0), TEXT);
        // 硬件信息三行
        let s = self.sample;
        let parts: Vec<String> = self.hw_line.split('·').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
        let cpu_name = parts.first().cloned().unwrap_or_default();
        let gpu_name = parts.get(1).cloned().unwrap_or_default();
        let thr = parts.get(3).cloned().unwrap_or_default();
        let cpu_txt = if cpu_name.is_empty() {
            "正在识别硬件…".to_string()
        } else if thr.is_empty() {
            cpu_name.clone()
        } else {
            format!("{}  ·  {}", cpu_name, thr)
        };
        let gpu_txt = if !s.gpu_has {
            "未检测到 NVIDIA 显卡".to_string()
        } else if gpu_name.is_empty() {
            "NVIDIA 显卡".to_string()
        } else if s.gpu_temp >= 0.0 {
            format!("{}  ·  {}℃  ·  显存 {:.1}/{:.1} GB", gpu_name, s.gpu_temp.round() as i32, s.vram_used_mb / 1024.0, s.vram_total_mb / 1024.0)
        } else {
            format!("{}  ·  显存 {:.1}/{:.1} GB", gpu_name, s.vram_used_mb / 1024.0, s.vram_total_mb / 1024.0)
        };
        let mem_txt = format!("已用 {:.1} / {:.1} GB", s.mem_used_gb, s.mem_total_gb);
        let rows: [(&str, Color32, Color32, String, f32, bool); 3] = [
            ("CPU", Color32::from_rgb(29, 78, 216), Color32::from_rgb(96, 165, 250), cpu_txt, s.cpu, true),
            ("GPU", Color32::from_rgb(13, 110, 90), Color32::from_rgb(52, 211, 153), gpu_txt, s.gpu, s.gpu_has),
            ("内存", Color32::from_rgb(146, 84, 16), Color32::from_rgb(251, 191, 36), mem_txt, s.mem_pct, true),
        ];
        for (i, (tag, tag_bg, col, txt, pct, has)) in rows.iter().enumerate() {
            let cy = rect.top() + 44.0 + i as f32 * 30.0;
            let tag_rect = egui::Rect::from_min_size(egui::pos2(rect.left() + 16.0, cy - 9.0), egui::vec2(42.0, 18.0));
            p.rect_filled(tag_rect, cr(4), *tag_bg);
            let tg = p.layout_no_wrap(tag.to_string(), f_bold(10.5), Color32::WHITE);
            p.galley(tag_rect.center() - tg.size() * 0.5, tg, Color32::WHITE);
            p.text(egui::pos2(rect.left() + 68.0, cy), Align2::LEFT_CENTER, txt, font(12.5), TEXT);
            let pct_txt = if *has { format!("{:.0}%", pct) } else { "—".to_string() };
            p.text(egui::pos2(rect.right() - 16.0, cy), Align2::RIGHT_CENTER, pct_txt, f_bold(13.5), *col);
            let bw = 150.0;
            let bar = egui::Rect::from_min_size(egui::pos2(rect.right() - 16.0 - 76.0 - bw, cy - 4.0), egui::vec2(bw, 8.0));
            p.rect_filled(bar, cr(4), Color32::from_rgb(54, 58, 68));
            if *has {
                let f = (pct / 100.0).clamp(0.0, 1.0);
                if f > 0.0 {
                    p.rect_filled(egui::Rect::from_min_size(bar.min, egui::vec2((bw * f).max(6.0), 8.0)), cr(4), *col);
                }
            }
        }
    }

    // ------------------------------------------------------------ 左侧分类栏（图吧工具箱式列表）
    fn side_nav(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let rect = ui.max_rect();
        let p = ui.painter_at(rect);
        p.rect_filled(rect, CornerRadius::ZERO, PANEL);
        p.rect_filled(egui::Rect::from_min_max(egui::pos2(rect.right() - 1.0, rect.top()), rect.right_bottom()), CornerRadius::ZERO, LINE);
        // 品牌
        let logo = egui::Rect::from_min_size(rect.min + egui::vec2(14.0, 16.0), egui::vec2(32.0, 32.0));
        p.rect_filled(logo, cr(7), ACCENT_DARK);
        let lg = p.layout_no_wrap("舟".to_string(), f_bold(17.0), Color32::WHITE);
        p.galley(logo.center() - lg.size() * 0.5, lg, Color32::WHITE);
        p.text(rect.min + egui::vec2(54.0, 25.0), Align2::LEFT_CENTER, "轻舟电脑管家", f_bold(14.8), TEXT);
        p.text(rect.min + egui::vec2(54.0, 43.0), Align2::LEFT_CENTER, "v2.2 · 工具箱风格", font(10.2), MUTED);
        p.rect_filled(egui::Rect::from_min_max(egui::pos2(rect.left(), rect.top() + 62.0), egui::pos2(rect.right() - 1.0, rect.top() + 63.0)), CornerRadius::ZERO, LINE);
        p.text(rect.min + egui::vec2(16.0, 80.0), Align2::LEFT_CENTER, "功能分类", font(10.5), MUTED);
        // 分类项
        let items = [
            (Page::Dash, "系统概览"),
            (Page::Proc, "进程"),
            (Page::Perf, "性能"),
            (Page::Startup, "启动应用"),
            (Page::Users, "用户"),
            (Page::Details, "详细信息"),
            (Page::Services, "服务"),
            (Page::Junk, "垃圾清理"),
            (Page::Disk, "磁盘整理"),
            (Page::DiskGrow, "磁盘增长"),
        ];
        let mut nav_y = rect.top() + 94.0;
        let mut go: Option<Page> = None;
        for (idx, (page, name)) in items.iter().enumerate() {
            let item_rect = egui::Rect::from_min_size(egui::pos2(rect.left() + 8.0, nav_y), egui::vec2(rect.width() - 17.0, 36.0));
            // --shot 自动截图模式下锁定侧栏，免受真实鼠标点击干扰
            let resp = if self.shot.is_some() {
                ui.interact(item_rect, ui.id().with(("nav_item", idx)), Sense::hover())
            } else {
                ui.interact(item_rect, ui.id().with(("nav_item", idx)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand)
            };
            let sel = self.page == *page;
            if sel {
                p.rect_filled(item_rect, cr(6), ACCENT_DARK);
            } else if resp.hovered() {
                p.rect_filled(item_rect, cr(6), Color32::from_rgb(45, 48, 57));
            }
            let fg = if sel { Color32::WHITE } else { TEXT };
            paint_nav_icon(&p, idx, item_rect.left_center() + egui::vec2(22.0, 0.0), if sel { Color32::WHITE } else { TEXT2 });
            p.text(egui::pos2(item_rect.left() + 42.0, item_rect.center().y), Align2::LEFT_CENTER, *name, if sel { f_bold(13.4) } else { font(13.4) }, fg);
            if resp.clicked() {
                go = Some(*page);
            }
            nav_y += 40.0;
        }
        if let Some(g) = go {
            self.page = g;
        }
        // 底部：权限状态 + 版本
        let box_top = rect.bottom() - 108.0;
        if self.is_admin {
            p.circle_filled(egui::pos2(rect.left() + 20.0, box_top + 16.0), 3.6, GREEN);
            p.text(egui::pos2(rect.left() + 32.0, box_top + 16.0), Align2::LEFT_CENTER, "管理员模式已开启", f_bold(12.2), TEXT);
            p.text(egui::pos2(rect.left() + 16.0, box_top + 38.0), Align2::LEFT_CENTER, "系统垃圾与磁盘优化可用", font(10.4), TEXT2);
        } else {
            p.circle_filled(egui::pos2(rect.left() + 20.0, box_top + 16.0), 3.6, AMBER);
            p.text(egui::pos2(rect.left() + 32.0, box_top + 16.0), Align2::LEFT_CENTER, "当前为普通权限", f_bold(12.2), TEXT);
            let b = egui::Rect::from_min_size(egui::pos2(rect.left() + 12.0, box_top + 32.0), egui::vec2(rect.width() - 25.0, 34.0));
            let resp = ui.interact(b, ui.id().with("admin_btn"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
            paint_button(&p, b, "以管理员身份重启", BtnKind::Primary, true, resp.hovered());
            if resp.clicked() {
                self.restart_as_admin(ctx);
            }
        }
        p.text(egui::pos2(rect.center().x, rect.bottom() - 14.0), Align2::CENTER_CENTER, "轻舟电脑管家 v2.2 · Rust + egui", font(10.0), MUTED);
    }

    // ------------------------------------------------------------ 页面一：系统概览
    fn page_dash(&mut self, ui: &mut egui::Ui) {
        let issues = self.issues();
        let hint = if issues.is_empty() { "一切正常".to_string() } else { format!("共 {} 条", issues.len()) };
        title_block(ui, "问题诊断", Some(&hint));
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            if issues.is_empty() {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), Sense::hover());
                let p = ui.painter_at(rect);
                let cc = rect.left_center() + egui::vec2(16.0, 0.0);
                p.circle_filled(cc, 10.0, GREEN_SOFT);
                p.add(egui::Shape::line(vec![cc + egui::vec2(-4.5, 0.0), cc + egui::vec2(-1.2, 3.4), cc + egui::vec2(5.0, -3.6)], Stroke::new(2.0_f32, GREEN)));
                p.text(egui::pos2(rect.left() + 38.0, rect.center().y), Align2::LEFT_CENTER, "未发现明显问题，系统运行正常", font(13.5), TEXT);
            } else {
                for (k, (lvl, txt)) in issues.iter().enumerate() {
                    let (bg, dot) = if *lvl >= 2 { (RED_SOFT, RED) } else if *lvl == 1 { (AMBER_SOFT, AMBER) } else { (Color32::from_rgb(40, 43, 50), MUTED) };
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 30.0), Sense::hover());
                    let p = ui.painter_at(rect);
                    p.rect_filled(rect, cr(6), bg);
                    p.circle_filled(rect.left_center() + egui::vec2(16.0, 0.0), 4.0, dot);
                    p.text(egui::pos2(rect.left() + 30.0, rect.center().y), Align2::LEFT_CENTER, txt, font(13.2), TEXT);
                    if k + 1 < issues.len() {
                        ui.add_space(5.0);
                    }
                }
            }
        });
        ui.add_space(10.0);
        // 进程 TOP 10
        let sel_info = self.sel_pid.and_then(|pid| self.procs.iter().find(|p| p.pid == pid).map(|p| (p.pid, p.name.clone())));
        let kill_label: String = match &sel_info {
            Some((pid, name)) => format!("结束进程 {}（{}）", trunc_chars(name, 12), pid),
            None => "结束选中进程".to_string(),
        };
        let btns: [(&str, BtnKind, bool); 1] = [(kill_label.as_str(), BtnKind::Danger, sel_info.is_some())];
        let clicked = title_buttons_row(ui, "进程占用 TOP 10", Some("每秒采样 · 点击行选中进程"), &btns);
        if clicked[0] {
            if let Some((pid, name)) = sel_info {
                self.confirm = Some(Confirm {
                    title: "结束进程".to_string(),
                    body: format!("确定强制结束进程 {}（PID {}）吗？\n未保存的数据可能会丢失。", name, pid),
                    action: Action::Kill(pid, name),
                });
            }
        }
        let procs = self.procs.clone();
        let mut toggle: Option<Option<u32>> = None;
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let cw = ui.available_width();
            // 表头
            let (hrect, _) = ui.allocate_exact_size(egui::vec2(cw, 22.0), Sense::hover());
            let hp = ui.painter_at(hrect);
            let hy = hrect.center().y;
            hp.text(egui::pos2(hrect.left() + 42.0, hy), Align2::LEFT_CENTER, "进程", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 300.0, hy), Align2::RIGHT_CENTER, "PID", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 340.0, hy), Align2::LEFT_CENTER, "CPU", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 540.0, hy), Align2::RIGHT_CENTER, "占用", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.right() - 14.0, hy), Align2::RIGHT_CENTER, "内存", font(11.3), MUTED);
            if procs.is_empty() {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(cw, 36.0), Sense::hover());
                ui.painter_at(rect).text(rect.left_center() + egui::vec2(42.0, 0.0), Align2::LEFT_CENTER, "正在采集进程数据…", font(13.0), MUTED);
            }
            for (i, p) in procs.iter().enumerate() {
                let sel = self.sel_pid == Some(p.pid);
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(cw, 27.0), Sense::click());
                let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                let pnt = ui.painter_at(rect);
                let bg = if sel { ACCENT_SOFT } else if resp.hovered() { Color32::from_rgb(42, 46, 54) } else if i % 2 == 1 { Color32::from_rgb(28, 30, 35) } else { Color32::TRANSPARENT };
                if bg != Color32::TRANSPARENT {
                    pnt.rect_filled(rect, cr(6), bg);
                }
                if sel {
                    pnt.rect_filled(egui::Rect::from_min_size(rect.left_center() + egui::vec2(2.0, -9.0), egui::vec2(3.0, 18.0)), cr(1), ACCENT);
                }
                let cy = rect.center().y;
                // 首字母圆片
                let av = rect.left_center() + egui::vec2(20.0, 0.0);
                let (abg, afg) = tint(i);
                pnt.circle_filled(av, 11.0, abg);
                let ch = p.name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
                let ag = pnt.layout_no_wrap(ch, f_bold(12.0), afg);
                pnt.galley(av - ag.size() * 0.5, ag, afg);
                // 进程名
                let ncol = if sel { Color32::from_rgb(147, 197, 253) } else { TEXT };
                let nf = if sel { f_bold(13.2) } else { font(13.2) };
                pnt.text(egui::pos2(rect.left() + 42.0, cy), Align2::LEFT_CENTER, trunc_chars(&p.name, 26), nf, ncol);
                pnt.text(egui::pos2(rect.left() + 300.0, cy), Align2::RIGHT_CENTER, p.pid.to_string(), font(12.4), MUTED);
                // CPU 条
                let bar = egui::Rect::from_min_size(egui::pos2(rect.left() + 340.0, cy - 3.0), egui::vec2(108.0, 6.0));
                pnt.rect_filled(bar, cr(3), Color32::from_rgb(54, 58, 68));
                let cf = (p.cpu / 100.0).clamp(0.0, 1.0);
                if cf > 0.0 {
                    let cc = if p.cpu >= 20.0 { AMBER } else { Color32::from_rgb(96, 165, 250) };
                    pnt.rect_filled(egui::Rect::from_min_size(bar.min, egui::vec2((108.0 * cf).max(5.0), 6.0)), cr(3), cc);
                }
                pnt.text(egui::pos2(rect.left() + 540.0, cy), Align2::RIGHT_CENTER, format!("{:.1}%", p.cpu), font(12.8), if p.cpu >= 20.0 { AMBER } else if p.cpu >= 1.0 { TEXT } else { MUTED });
                pnt.text(egui::pos2(rect.right() - 14.0, cy), Align2::RIGHT_CENTER, format!("{:.1} MB", p.mem_mb), font(12.8), TEXT);
                if resp.clicked() {
                    toggle = Some(if sel { None } else { Some(p.pid) });
                }
            }
        });
        if let Some(t) = toggle {
            self.sel_pid = t;
        }
    }

    // ============================================================ 任务管理器页面
    fn reload_startup(&mut self) {
        self.startup = tm::list_startup();
        self.sel_startup = None;
    }

    fn reload_services(&mut self) {
        self.services = tm::list_services();
        if let Some(s) = &self.sel_svc {
            if !self.services.iter().any(|x| &x.name == s) {
                self.sel_svc = None;
            }
        }
    }

    fn reload_users(&mut self) {
        self.users = tm::list_users();
    }

    fn page_proc(&mut self, ui: &mut egui::Ui) {
        let details = self.details.clone();
        let sel = self.sel_proc_pid.and_then(|pid| details.iter().find(|d| d.pid == pid).cloned());
        let hint = format!("共 {} 个进程 · 按 CPU 降序 · 点击行选中", details.len());
        let kill_l = sel.as_ref().map(|d| format!("结束任务 {}", d.pid)).unwrap_or_else(|| "结束任务".to_string());
        let tree_l = sel.as_ref().map(|d| format!("结束进程树 {}", d.pid)).unwrap_or_else(|| "结束进程树".to_string());
        let eco_l = match &sel {
            Some(d) => {
                if self.eco_pids.contains(&d.pid) {
                    format!("退出效率模式 {}", d.pid)
                } else {
                    format!("效率模式 {}", d.pid)
                }
            }
            None => "效率模式".to_string(),
        };
        let btns: [(&str, BtnKind, bool); 3] = [
            (kill_l.as_str(), BtnKind::Danger, sel.is_some()),
            (tree_l.as_str(), BtnKind::Danger, sel.is_some()),
            (eco_l.as_str(), BtnKind::Secondary, sel.is_some()),
        ];
        let clicked = title_buttons_row(ui, "进程", Some(&hint), &btns);
        if clicked[0] {
            if let Some(d) = sel.clone() {
                self.confirm = Some(Confirm {
                    title: "结束任务".to_string(),
                    body: format!("确定强制结束进程 {}（PID {}）吗？\n未保存的数据可能会丢失。", d.name, d.pid),
                    action: Action::Kill(d.pid, d.name.clone()),
                });
            }
        }
        if clicked[1] {
            if let Some(d) = sel.clone() {
                self.confirm = Some(Confirm {
                    title: "结束进程树".to_string(),
                    body: format!("确定结束进程 {}（PID {}）及其所有子进程吗？", d.name, d.pid),
                    action: Action::KillTree(d.pid, d.name.clone()),
                });
            }
        }
        if clicked[2] {
            if let Some(d) = sel.clone() {
                let on = !self.eco_pids.contains(&d.pid);
                match tm::set_efficiency(d.pid, on) {
                    Ok(()) => {
                        if on {
                            self.eco_pids.insert(d.pid);
                        } else {
                            self.eco_pids.remove(&d.pid);
                        }
                        self.toast = Some((
                            format!("{} {}（PID {}）", if on { "已开启效率模式：" } else { "已退出效率模式：" }, d.name, d.pid),
                            self.last_now + 4.0,
                        ));
                    }
                    Err(e) => self.alert = Some(("效率模式".to_string(), e)),
                }
            }
        }
        ui.add_space(4.0);
        let mut toggle: Option<Option<u32>> = None;
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let cw = ui.available_width();
            let (hrect, _) = ui.allocate_exact_size(egui::vec2(cw, 24.0), Sense::hover());
            let hp = ui.painter_at(hrect);
            let hy = hrect.center().y;
            hp.text(egui::pos2(hrect.left() + 38.0, hy), Align2::LEFT_CENTER, "名称", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 330.0, hy), Align2::RIGHT_CENTER, "PID", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 356.0, hy), Align2::LEFT_CENTER, "CPU", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 610.0, hy), Align2::RIGHT_CENTER, "内存", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 706.0, hy), Align2::RIGHT_CENTER, "磁盘", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 762.0, hy), Align2::RIGHT_CENTER, "线程", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.right() - 8.0, hy), Align2::RIGHT_CENTER, "优先级", font(11.3), MUTED);
            egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(404.0).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if details.is_empty() {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(cw, 40.0), Sense::hover());
                    ui.painter_at(rect).text(rect.left_center() + egui::vec2(38.0, 0.0), Align2::LEFT_CENTER, "正在采集进程数据…", font(13.0), MUTED);
                }
                for (i, d) in details.iter().enumerate() {
                    let s = self.sel_proc_pid == Some(d.pid);
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(cw - 4.0, 28.0), Sense::click());
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let pnt = ui.painter_at(rect);
                    let bg = if s {
                        ACCENT_SOFT
                    } else if resp.hovered() {
                        Color32::from_rgb(42, 46, 54)
                    } else if i % 2 == 1 {
                        Color32::from_rgb(28, 30, 35)
                    } else {
                        Color32::TRANSPARENT
                    };
                    if bg != Color32::TRANSPARENT {
                        pnt.rect_filled(rect, cr(5), bg);
                    }
                    if s {
                        pnt.rect_filled(egui::Rect::from_min_size(rect.left_center() + egui::vec2(2.0, -9.0), egui::vec2(3.0, 18.0)), cr(1), ACCENT);
                    }
                    let cy = rect.center().y;
                    let av = rect.left_center() + egui::vec2(18.0, 0.0);
                    let (abg, afg) = tint(i);
                    pnt.circle_filled(av, 10.0, abg);
                    let ch = d.name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
                    let ag = pnt.layout_no_wrap(ch, f_bold(11.0), afg);
                    pnt.galley(av - ag.size() * 0.5, ag, afg);
                    let ncol = if s { Color32::from_rgb(147, 197, 253) } else { TEXT };
                    pnt.text(egui::pos2(rect.left() + 38.0, cy), Align2::LEFT_CENTER, trunc_chars(&d.name, 24), if s { f_bold(12.8) } else { font(12.8) }, ncol);
                    pnt.text(egui::pos2(rect.left() + 330.0, cy), Align2::RIGHT_CENTER, d.pid.to_string(), font(12.2), MUTED);
                    let bar = egui::Rect::from_min_size(egui::pos2(rect.left() + 356.0, cy - 3.0), egui::vec2(108.0, 6.0));
                    pnt.rect_filled(bar, cr(3), Color32::from_rgb(54, 58, 68));
                    let cf = (d.cpu / 100.0).clamp(0.0, 1.0);
                    if cf > 0.0 {
                        let cc = if d.cpu >= 20.0 { AMBER } else { Color32::from_rgb(96, 165, 250) };
                        pnt.rect_filled(egui::Rect::from_min_size(bar.min, egui::vec2((108.0 * cf).max(5.0), 6.0)), cr(3), cc);
                    }
                    pnt.text(egui::pos2(rect.left() + 474.0, cy), Align2::RIGHT_CENTER, format!("{:.1}%", d.cpu), font(12.2), if d.cpu >= 20.0 { AMBER } else if d.cpu >= 1.0 { TEXT } else { MUTED });
                    pnt.text(egui::pos2(rect.left() + 610.0, cy), Align2::RIGHT_CENTER, format!("{:.1} MB", d.mem_mb), font(12.2), TEXT);
                    let dk = if d.disk_mbs >= 0.05 { format!("{:.1} MB/s", d.disk_mbs) } else { "0".to_string() };
                    pnt.text(egui::pos2(rect.left() + 706.0, cy), Align2::RIGHT_CENTER, dk, font(12.0), if d.disk_mbs >= 0.05 { TEXT } else { MUTED });
                    pnt.text(egui::pos2(rect.left() + 762.0, cy), Align2::RIGHT_CENTER, d.threads.to_string(), font(12.2), TEXT2);
                    pnt.text(egui::pos2(rect.right() - 8.0, cy), Align2::RIGHT_CENTER, if d.prio.is_empty() { "—" } else { d.prio.as_str() }, font(12.0), TEXT2);
                    if resp.clicked() {
                        toggle = Some(if s { None } else { Some(d.pid) });
                    }
                }
            });
        });
        if let Some(t) = toggle {
            self.sel_proc_pid = t;
        }
    }

    fn page_perf(&mut self, ui: &mut egui::Ui) {
        let s = self.sample;
        let pf = self.perf.clone();
        title_block(ui, "性能", Some("实时曲线 · 最近 60 秒 · 每秒刷新"));
        ui.add_space(6.0);
        let w = ui.available_width();
        let gap = 10.0;
        let cw = ((w - gap) / 2.0).floor();
        let ch = 182.0;
        let rows_h = ch * 2.0 + gap;
        let (area, _) = ui.allocate_exact_size(egui::vec2(w, rows_h), Sense::hover());
        let p = ui.painter_at(area);
        let uptime = format!("{}:{:02}:{:02}", pf.uptime_s / 3600, (pf.uptime_s % 3600) / 60, pf.uptime_s % 60);
        let h_disk = self.hist_disk.clone();
        let h_net = self.hist_net.clone();
        let cards: [(String, String, String, Vec<f32>, f32, Color32); 4] = [
            (
                "CPU".to_string(),
                format!("{:.0}%", s.cpu),
                format!("速度 {:.2} GHz · 进程 {} · 线程 {} · 句柄 {} · 运行 {}", pf.cpu_mhz as f64 / 1024.0, pf.proc_count, pf.thread_count, pf.handle_count, uptime),
                self.hist_cpu.clone(),
                100.0,
                ACCENT,
            ),
            (
                "内存".to_string(),
                format!("{:.1} / {:.1} GB", s.mem_used_gb, s.mem_total_gb),
                format!("占用 {:.0}% · 提交 {:.1}/{:.1} GB · 缓存 {:.1} GB · 分页 {:.0} MB · 非分页 {:.0} MB", s.mem_pct, pf.commit_used_gb, pf.commit_limit_gb, pf.cache_gb, pf.paged_pool_mb, pf.nonpaged_pool_mb),
                self.hist_mem.clone(),
                100.0,
                AMBER,
            ),
            (
                "磁盘".to_string(),
                format!("读 {:.1} MB/s · 写 {:.1} MB/s", pf.disk_r_mbs, pf.disk_w_mbs),
                "速率为各进程 I/O 增量之和 · 进程数 / 句柄数见 CPU 卡片".to_string(),
                h_disk.clone(),
                h_disk.iter().cloned().fold(10.0_f32, f32::max) * 1.25,
                GREEN,
            ),
            (
                "网络".to_string(),
                format!("接收 {:.1} KB/s · 发送 {:.1} KB/s", pf.net_rx_kbs, pf.net_tx_kbs),
                "以太网 / 无线网卡实时收发速率。".to_string(),
                h_net.clone(),
                h_net.iter().cloned().fold(10.0_f32, f32::max) * 1.25,
                Color32::from_rgb(56, 189, 248),
            ),
        ];
        for (i, (name, big, sub, hist, max, col)) in cards.iter().enumerate() {
            let x = area.left() + (i % 2) as f32 * (cw + gap);
            let y = area.top() + (i / 2) as f32 * (ch + gap);
            let r = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(cw, ch));
            p.rect_filled(r, cr(8), PANEL);
            p.rect_stroke(r, cr(8), Stroke::new(1.0_f32, LINE), StrokeKind::Inside);
            p.text(egui::pos2(r.left() + 14.0, r.top() + 18.0), Align2::LEFT_CENTER, name, f_bold(15.0), TEXT);
            p.text(egui::pos2(r.left() + 14.0, r.top() + 46.0), Align2::LEFT_CENTER, big, f_bold(19.5), *col);
            p.text(egui::pos2(r.left() + 14.0, r.top() + 70.0), Align2::LEFT_CENTER, trunc_chars(sub, 56), font(10.8), TEXT2);
            let gr = egui::Rect::from_min_max(egui::pos2(r.left() + 14.0, r.top() + 90.0), egui::pos2(r.right() - 14.0, r.bottom() - 12.0));
            p.rect_filled(gr, cr(4), Color32::from_rgb(25, 27, 32));
            spark(&p, gr.shrink2(egui::vec2(4.0, 4.0)), hist, *max, *col);
            p.text(egui::pos2(r.right() - 14.0, r.top() + 18.0), Align2::RIGHT_CENTER, format!("峰值 {:.0}", hist.iter().cloned().fold(0.0_f32, f32::max)), font(11.0), MUTED);
        }
        ui.add_space(8.0);
        let tip = format!(
            "GPU：{} · 正常运行时间 {} · 已提交内存 {:.1}/{:.1} GB · 物理内存可用 {:.1} GB",
            if s.gpu_has { format!("{:.0}% / {:.0}℃ / 显存 {:.1}/{:.1} GB", s.gpu, s.gpu_temp, s.vram_used_mb / 1024.0, s.vram_total_mb / 1024.0) } else { "未检测到 NVIDIA 显卡".to_string() },
            uptime,
            pf.commit_used_gb,
            pf.commit_limit_gb,
            pf.phys_avail_gb
        );
        ui.label(RichText::new(tip).color(MUTED).size(11.6));
    }

    fn page_startup(&mut self, ui: &mut egui::Ui) {
        let items = self.startup.clone();
        let sel = self.sel_startup.and_then(|i| items.get(i).cloned());
        let enabled_n = items.iter().filter(|x| x.enabled).count();
        let hint = format!("共 {} 项 · 已启用 {} 项 · 点击行选中，再点右侧按钮启用/禁用", items.len(), enabled_n);
        let toggle_l = match &sel {
            Some(it) => {
                if it.enabled {
                    "禁用所选启动项".to_string()
                } else {
                    "启用所选启动项".to_string()
                }
            }
            None => "启用 / 禁用所选".to_string(),
        };
        let btns: [(&str, BtnKind, bool); 2] = [("刷新", BtnKind::Secondary, true), (toggle_l.as_str(), BtnKind::Primary, sel.is_some())];
        let clicked = title_buttons_row(ui, "启动应用", Some(&hint), &btns);
        if clicked[0] {
            self.reload_startup();
            return;
        }
        if clicked[1] {
            if let Some(it) = sel.clone() {
                let want = !it.enabled;
                match tm::set_startup_enabled(&it, want) {
                    Ok(()) => {
                        self.toast = Some((format!("已{}启动项：{}", if want { "启用" } else { "禁用" }, trunc_chars(&it.name, 20)), self.last_now + 4.0));
                        self.reload_startup();
                    }
                    Err(e) => self.alert = Some(("启动项设置失败".to_string(), e)),
                }
            }
        }
        ui.add_space(4.0);
        let mut pick: Option<usize> = None;
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let cw = ui.available_width();
            let (hrect, _) = ui.allocate_exact_size(egui::vec2(cw, 24.0), Sense::hover());
            let hp = ui.painter_at(hrect);
            let hy = hrect.center().y;
            hp.text(egui::pos2(hrect.left() + 14.0, hy), Align2::LEFT_CENTER, "名称", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 200.0, hy), Align2::LEFT_CENTER, "命令", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.right() - 250.0, hy), Align2::RIGHT_CENTER, "位置", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.right() - 14.0, hy), Align2::RIGHT_CENTER, "状态", font(11.3), MUTED);
            egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(420.0).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if items.is_empty() {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(cw, 40.0), Sense::hover());
                    ui.painter_at(rect).text(rect.left_center() + egui::vec2(14.0, 0.0), Align2::LEFT_CENTER, "没有发现启动项", font(13.0), MUTED);
                }
                for (i, it) in items.iter().enumerate() {
                    let s = self.sel_startup == Some(i);
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(cw - 4.0, 36.0), Sense::click());
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let pnt = ui.painter_at(rect);
                    let bg = if s {
                        ACCENT_SOFT
                    } else if resp.hovered() {
                        Color32::from_rgb(42, 46, 54)
                    } else if i % 2 == 1 {
                        Color32::from_rgb(28, 30, 35)
                    } else {
                        Color32::TRANSPARENT
                    };
                    if bg != Color32::TRANSPARENT {
                        pnt.rect_filled(rect, cr(5), bg);
                    }
                    let cy = rect.center().y;
                    pnt.text(egui::pos2(rect.left() + 14.0, cy), Align2::LEFT_CENTER, trunc_chars(&it.name, 20), if s { f_bold(13.0) } else { font(13.0) }, TEXT);
                    pnt.text(egui::pos2(rect.left() + 200.0, cy), Align2::LEFT_CENTER, trunc_chars(&it.cmd, 34), font(11.4), TEXT2);
                    pnt.text(egui::pos2(rect.right() - 250.0, cy), Align2::RIGHT_CENTER, &it.source, font(11.2), MUTED);
                    if it.enabled {
                        chip_right(&pnt, egui::pos2(rect.right() - 10.0, cy), "已启用", GREEN_SOFT, GREEN);
                    } else {
                        chip_right(&pnt, egui::pos2(rect.right() - 10.0, cy), "已禁用", Color32::from_rgb(48, 52, 62), MUTED);
                    }
                    if resp.clicked() {
                        pick = Some(i);
                    }
                }
            });
        });
        if let Some(i) = pick {
            self.sel_startup = Some(i);
        }
    }

    fn page_users(&mut self, ui: &mut egui::Ui) {
        let users = self.users.clone();
        let details = self.details.clone();
        let hint = format!("共 {} 个会话 · 进程数 / CPU / 内存 / 磁盘按会话内进程汇总", users.len());
        let btns: [(&str, BtnKind, bool); 1] = [("刷新", BtnKind::Secondary, true)];
        let clicked = title_buttons_row(ui, "用户", Some(&hint), &btns);
        if clicked[0] {
            self.reload_users();
        }
        ui.add_space(4.0);
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let cw = ui.available_width();
            let (hrect, _) = ui.allocate_exact_size(egui::vec2(cw, 24.0), Sense::hover());
            let hp = ui.painter_at(hrect);
            let hy = hrect.center().y;
            hp.text(egui::pos2(hrect.left() + 38.0, hy), Align2::LEFT_CENTER, "用户", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 300.0, hy), Align2::RIGHT_CENTER, "会话 ID", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 330.0, hy), Align2::LEFT_CENTER, "状态", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 560.0, hy), Align2::RIGHT_CENTER, "进程数", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 660.0, hy), Align2::RIGHT_CENTER, "CPU", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 760.0, hy), Align2::RIGHT_CENTER, "内存", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.right() - 12.0, hy), Align2::RIGHT_CENTER, "磁盘", font(11.3), MUTED);
            egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(420.0).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if users.is_empty() {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(cw, 40.0), Sense::hover());
                    ui.painter_at(rect).text(rect.left_center() + egui::vec2(14.0, 0.0), Align2::LEFT_CENTER, "未读取到用户会话", font(13.0), MUTED);
                }
                for (i, u) in users.iter().enumerate() {
                    let mine: Vec<&ProcDetail> = details.iter().filter(|d| d.session == u.id).collect();
                    let cpu: f32 = mine.iter().map(|d| d.cpu).sum();
                    let mem: f64 = mine.iter().map(|d| d.mem_mb).sum();
                    let disk: f64 = mine.iter().map(|d| d.disk_mbs).sum();
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(cw, 38.0), Sense::hover());
                    let pnt = ui.painter_at(rect);
                    if i % 2 == 1 {
                        pnt.rect_filled(rect, cr(5), Color32::from_rgb(28, 30, 35));
                    }
                    let cy = rect.center().y;
                    let av = rect.left_center() + egui::vec2(18.0, 0.0);
                    let (abg, afg) = tint(i + 1);
                    pnt.circle_filled(av, 11.0, abg);
                    let ch = u.user.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "·".to_string());
                    let ag = pnt.layout_no_wrap(ch, f_bold(12.0), afg);
                    pnt.galley(av - ag.size() * 0.5, ag, afg);
                    let uname = if u.user.is_empty() { "（无登录用户）".to_string() } else { trunc_chars(&u.user, 22) };
                    pnt.text(egui::pos2(rect.left() + 38.0, cy), Align2::LEFT_CENTER, uname, f_bold(13.2), if u.user.is_empty() { MUTED } else { TEXT });
                    pnt.text(egui::pos2(rect.left() + 300.0, cy), Align2::RIGHT_CENTER, u.id.to_string(), font(12.4), MUTED);
                    let (sbg, sfg) = if u.active { (GREEN_SOFT, GREEN) } else { (Color32::from_rgb(48, 52, 62), TEXT2) };
                    let cg = pnt.layout_no_wrap(u.state.clone(), font(11.0), sfg);
                    let chip = egui::Rect::from_min_size(egui::pos2(rect.left() + 330.0, cy - 9.0), egui::vec2(cg.size().x + 14.0, 18.0));
                    pnt.rect_filled(chip, cr(4), sbg);
                    pnt.galley(egui::pos2(chip.left() + 7.0, cy - cg.size().y * 0.5), cg, sfg);
                    pnt.text(egui::pos2(rect.left() + 560.0, cy), Align2::RIGHT_CENTER, mine.len().to_string(), font(12.6), TEXT);
                    pnt.text(egui::pos2(rect.left() + 660.0, cy), Align2::RIGHT_CENTER, format!("{:.1}%", cpu), font(12.6), if cpu >= 20.0 { AMBER } else { TEXT });
                    pnt.text(egui::pos2(rect.left() + 760.0, cy), Align2::RIGHT_CENTER, format!("{:.0} MB", mem), font(12.6), TEXT);
                    pnt.text(egui::pos2(rect.right() - 12.0, cy), Align2::RIGHT_CENTER, if disk >= 0.05 { format!("{:.1} MB/s", disk) } else { "0".to_string() }, font(12.2), if disk >= 0.05 { TEXT } else { MUTED });
                    let _ = resp;
                }
            });
        });
        ui.add_space(8.0);
        ui.label(RichText::new("说明：会话信息来自 Windows 终端服务（WTS）；CPU / 内存 / 磁盘为当前采样时刻该会话下所有进程汇总。部分系统会话可能因权限看不到用户名。").color(MUTED).size(11.4));
    }

    fn page_details(&mut self, ui: &mut egui::Ui) {
        let details = self.details.clone();
        let sel = self.sel_detail_pid.and_then(|pid| details.iter().find(|d| d.pid == pid).cloned());
        let hint = format!("共 {} 个进程 · 支持结束任务 / 结束进程树 / 打开文件位置 / 优先级 / CPU 相关性", details.len());
        let kill_l = sel.as_ref().map(|d| format!("结束任务 {}", d.pid)).unwrap_or_else(|| "结束任务".to_string());
        let tree_l = sel.as_ref().map(|d| format!("结束进程树 {}", d.pid)).unwrap_or_else(|| "结束进程树".to_string());
        let btns: [(&str, BtnKind, bool); 3] = [
            (kill_l.as_str(), BtnKind::Danger, sel.is_some()),
            (tree_l.as_str(), BtnKind::Danger, sel.is_some()),
            ("打开文件位置", BtnKind::Secondary, sel.is_some()),
        ];
        let clicked = title_buttons_row(ui, "详细信息", Some(&hint), &btns);
        if clicked[0] {
            if let Some(d) = sel.clone() {
                self.confirm = Some(Confirm {
                    title: "结束任务".to_string(),
                    body: format!("确定强制结束进程 {}（PID {}）吗？\n未保存的数据可能会丢失。", d.name, d.pid),
                    action: Action::Kill(d.pid, d.name.clone()),
                });
            }
        }
        if clicked[1] {
            if let Some(d) = sel.clone() {
                self.confirm = Some(Confirm {
                    title: "结束进程树".to_string(),
                    body: format!("确定结束进程 {}（PID {}）及其所有子进程吗？", d.name, d.pid),
                    action: Action::KillTree(d.pid, d.name.clone()),
                });
            }
        }
        if clicked[2] {
            if let Some(d) = sel.clone() {
                if let Err(e) = tm::open_file_location(&d.path) {
                    self.alert = Some(("打开文件位置".to_string(), e));
                }
            }
        }
        ui.add_space(3.0);
        let mut prio_pick: Option<(u32, usize)> = None;
        let mut aff_pick: Option<(u32, usize)> = None;
        let sel_for_ui = sel.clone();
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                ui.label(RichText::new("优先级").color(TEXT2).size(12.4));
                let cur = sel_for_ui.as_ref().map(|d| if d.prio.is_empty() { "—".to_string() } else { d.prio.clone() }).unwrap_or_else(|| "未选择".to_string());
                ui.add_enabled_ui(sel_for_ui.is_some(), |ui| {
                    egui::ComboBox::from_id_salt("prio_combo").selected_text(cur).width(100.0).height(180.0).show_ui(ui, |ui| {
                        for (i, name) in ["低", "低于正常", "正常", "高于正常", "高", "实时"].iter().enumerate() {
                            if ui.selectable_label(false, *name).clicked() {
                                if let Some(d) = &sel_for_ui {
                                    prio_pick = Some((d.pid, i));
                                }
                            }
                        }
                    });
                });
                ui.add_space(8.0);
                ui.label(RichText::new("CPU 相关性").color(TEXT2).size(12.4));
                ui.add_enabled_ui(sel_for_ui.is_some(), |ui| {
                    egui::ComboBox::from_id_salt("aff_combo").selected_text("设置核心范围").width(116.0).height(190.0).show_ui(ui, |ui| {
                        for (i, name) in ["全部核心", "仅 CPU 0", "CPU 0-1", "CPU 0-3", "CPU 0-7", "CPU 0-15"].iter().enumerate() {
                            if ui.selectable_label(false, *name).clicked() {
                                if let Some(d) = &sel_for_ui {
                                    aff_pick = Some((d.pid, i));
                                }
                            }
                        }
                    });
                });
                ui.add_space(8.0);
                let path_txt = sel_for_ui
                    .as_ref()
                    .map(|d| if d.path.is_empty() { "路径：无权限读取".to_string() } else { format!("路径：{}", d.path) })
                    .unwrap_or_else(|| "未选择进程".to_string());
                ui.label(RichText::new(trunc_chars(&path_txt, 46)).color(MUTED).size(11.4));
            });
        });
        if let Some((pid, idx)) = prio_pick {
            let names = ["低", "低于正常", "正常", "高于正常", "高", "实时"];
            match tm::set_priority(pid, idx) {
                Ok(()) => self.toast = Some((format!("已把 PID {} 的优先级设为「{}」", pid, names[idx]), self.last_now + 4.0)),
                Err(e) => self.alert = Some(("设置优先级失败".to_string(), e)),
            }
        }
        if let Some((pid, idx)) = aff_pick {
            let cores = (self.sample.cpu_cores as usize).clamp(1, 62);
            let full: usize = (1usize << cores) - 1;
            let raw: usize = match idx {
                0 => full,
                1 => 0x1,
                2 => 0x3,
                3 => 0xf,
                4 => 0xff,
                _ => 0xffff,
            };
            let mask = raw & full;
            match tm::set_affinity(pid, mask) {
                Ok(()) => self.toast = Some((format!("已把 PID {} 的 CPU 相关性设为掩码 0x{:X}", pid, mask), self.last_now + 4.0)),
                Err(e) => self.alert = Some(("设置 CPU 相关性失败".to_string(), e)),
            }
        }
        ui.add_space(4.0);
        let mut toggle: Option<Option<u32>> = None;
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let cw = ui.available_width();
            let (hrect, _) = ui.allocate_exact_size(egui::vec2(cw, 24.0), Sense::hover());
            let hp = ui.painter_at(hrect);
            let hy = hrect.center().y;
            hp.text(egui::pos2(hrect.left() + 14.0, hy), Align2::LEFT_CENTER, "名称", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 254.0, hy), Align2::RIGHT_CENTER, "PID", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 314.0, hy), Align2::RIGHT_CENTER, "CPU", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 394.0, hy), Align2::RIGHT_CENTER, "内存", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 474.0, hy), Align2::RIGHT_CENTER, "私有内存", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 522.0, hy), Align2::RIGHT_CENTER, "线程", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 574.0, hy), Align2::RIGHT_CENTER, "句柄", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 654.0, hy), Align2::RIGHT_CENTER, "优先级", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 700.0, hy), Align2::RIGHT_CENTER, "会话", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 722.0, hy), Align2::LEFT_CENTER, "路径", font(11.3), MUTED);
            egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(330.0).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if details.is_empty() {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(cw, 40.0), Sense::hover());
                    ui.painter_at(rect).text(rect.left_center() + egui::vec2(14.0, 0.0), Align2::LEFT_CENTER, "正在采集进程数据…", font(13.0), MUTED);
                }
                for (i, d) in details.iter().enumerate() {
                    let s = self.sel_detail_pid == Some(d.pid);
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(cw - 4.0, 26.0), Sense::click());
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let pnt = ui.painter_at(rect);
                    let bg = if s {
                        ACCENT_SOFT
                    } else if resp.hovered() {
                        Color32::from_rgb(42, 46, 54)
                    } else if i % 2 == 1 {
                        Color32::from_rgb(28, 30, 35)
                    } else {
                        Color32::TRANSPARENT
                    };
                    if bg != Color32::TRANSPARENT {
                        pnt.rect_filled(rect, cr(5), bg);
                    }
                    let cy = rect.center().y;
                    let ncol = if s { Color32::from_rgb(147, 197, 253) } else { TEXT };
                    pnt.text(egui::pos2(rect.left() + 14.0, cy), Align2::LEFT_CENTER, trunc_chars(&d.name, 22), if s { f_bold(12.6) } else { font(12.6) }, ncol);
                    pnt.text(egui::pos2(rect.left() + 254.0, cy), Align2::RIGHT_CENTER, d.pid.to_string(), font(12.0), MUTED);
                    pnt.text(egui::pos2(rect.left() + 314.0, cy), Align2::RIGHT_CENTER, format!("{:.1}%", d.cpu), font(12.0), if d.cpu >= 20.0 { AMBER } else { TEXT });
                    pnt.text(egui::pos2(rect.left() + 394.0, cy), Align2::RIGHT_CENTER, format!("{:.1} MB", d.mem_mb), font(12.0), TEXT);
                    pnt.text(egui::pos2(rect.left() + 474.0, cy), Align2::RIGHT_CENTER, format!("{:.1} MB", d.priv_mb), font(12.0), TEXT2);
                    pnt.text(egui::pos2(rect.left() + 522.0, cy), Align2::RIGHT_CENTER, d.threads.to_string(), font(12.0), TEXT2);
                    pnt.text(egui::pos2(rect.left() + 574.0, cy), Align2::RIGHT_CENTER, d.handles.to_string(), font(12.0), TEXT2);
                    pnt.text(egui::pos2(rect.left() + 654.0, cy), Align2::RIGHT_CENTER, if d.prio.is_empty() { "—" } else { d.prio.as_str() }, font(12.0), TEXT2);
                    pnt.text(egui::pos2(rect.left() + 700.0, cy), Align2::RIGHT_CENTER, d.session.to_string(), font(12.0), TEXT2);
                    let short_path = d.path.rsplit('\\').next().unwrap_or("");
                    pnt.text(egui::pos2(rect.left() + 722.0, cy), Align2::LEFT_CENTER, trunc_chars(short_path, 16), font(11.2), MUTED);
                    if resp.clicked() {
                        toggle = Some(if s { None } else { Some(d.pid) });
                    }
                }
            });
        });
        if let Some(t) = toggle {
            self.sel_detail_pid = t;
        }
    }

    fn page_services(&mut self, ui: &mut egui::Ui) {
        let items = self.services.clone();
        let sel = self.sel_svc.as_ref().and_then(|n| items.iter().find(|s| &s.name == n).cloned());
        let running_n = items.iter().filter(|s| s.running).count();
        let hint = format!("共 {} 个服务 · 正在运行 {} 个 · 点击行选中", items.len(), running_n);
        let start_l = match &sel {
            Some(s) => {
                if s.running {
                    "启动服务（已在运行）".to_string()
                } else {
                    format!("启动服务 {}", trunc_chars(&s.name, 14))
                }
            }
            None => "启动服务".to_string(),
        };
        let stop_l = match &sel {
            Some(s) => {
                if s.running {
                    format!("停止服务 {}", trunc_chars(&s.name, 14))
                } else {
                    "停止服务（未运行）".to_string()
                }
            }
            None => "停止服务".to_string(),
        };
        let btns: [(&str, BtnKind, bool); 3] = [
            ("刷新", BtnKind::Secondary, true),
            (start_l.as_str(), BtnKind::Primary, sel.as_ref().map(|s| !s.running).unwrap_or(false)),
            (stop_l.as_str(), BtnKind::Danger, sel.as_ref().map(|s| s.running).unwrap_or(false)),
        ];
        let clicked = title_buttons_row(ui, "服务", Some(&hint), &btns);
        if clicked[0] {
            self.reload_services();
            return;
        }
        if clicked[1] {
            if let Some(s) = sel.clone() {
                match tm::svc_control(&s.name, true) {
                    Ok(()) => {
                        self.toast = Some((format!("已启动服务：{}", s.name), self.last_now + 4.0));
                        self.reload_services();
                    }
                    Err(e) => self.alert = Some(("启动服务失败".to_string(), e)),
                }
            }
        }
        if clicked[2] {
            if let Some(s) = sel.clone() {
                self.confirm = Some(Confirm {
                    title: "停止服务".to_string(),
                    body: format!("确定停止服务「{}」（{}）吗？\n停止系统服务可能影响正在运行的程序或网络功能。", s.display, s.name),
                    action: Action::StopService(s.name),
                });
            }
        }
        ui.add_space(4.0);
        let mut pick: Option<String> = None;
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let cw = ui.available_width();
            let (hrect, _) = ui.allocate_exact_size(egui::vec2(cw, 24.0), Sense::hover());
            let hp = ui.painter_at(hrect);
            let hy = hrect.center().y;
            hp.text(egui::pos2(hrect.left() + 14.0, hy), Align2::LEFT_CENTER, "服务名称", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.left() + 200.0, hy), Align2::LEFT_CENTER, "显示名称", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.right() - 160.0, hy), Align2::RIGHT_CENTER, "状态", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.right() - 58.0, hy), Align2::RIGHT_CENTER, "启动类型", font(11.3), MUTED);
            hp.text(egui::pos2(hrect.right() - 8.0, hy), Align2::RIGHT_CENTER, "PID", font(11.3), MUTED);
            egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(420.0).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                if items.is_empty() {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(cw, 40.0), Sense::hover());
                    ui.painter_at(rect).text(rect.left_center() + egui::vec2(14.0, 0.0), Align2::LEFT_CENTER, "正在读取服务列表…", font(13.0), MUTED);
                }
                for (i, s) in items.iter().enumerate() {
                    let is_sel = self.sel_svc.as_deref() == Some(s.name.as_str());
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(cw - 4.0, 30.0), Sense::click());
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let pnt = ui.painter_at(rect);
                    let bg = if is_sel {
                        ACCENT_SOFT
                    } else if resp.hovered() {
                        Color32::from_rgb(42, 46, 54)
                    } else if i % 2 == 1 {
                        Color32::from_rgb(28, 30, 35)
                    } else {
                        Color32::TRANSPARENT
                    };
                    if bg != Color32::TRANSPARENT {
                        pnt.rect_filled(rect, cr(5), bg);
                    }
                    let cy = rect.center().y;
                    pnt.text(egui::pos2(rect.left() + 14.0, cy), Align2::LEFT_CENTER, trunc_chars(&s.name, 24), if is_sel { f_bold(12.4) } else { font(12.4) }, TEXT);
                    pnt.text(egui::pos2(rect.left() + 200.0, cy), Align2::LEFT_CENTER, trunc_chars(&s.display, 34), font(11.8), TEXT2);
                    if s.running {
                        chip_right(&pnt, egui::pos2(rect.right() - 104.0, cy), &s.state, GREEN_SOFT, GREEN);
                    } else {
                        chip_right(&pnt, egui::pos2(rect.right() - 104.0, cy), &s.state, Color32::from_rgb(48, 52, 62), TEXT2);
                    }
                    pnt.text(egui::pos2(rect.right() - 58.0, cy), Align2::RIGHT_CENTER, &s.start_type, font(11.8), TEXT2);
                    let pidtxt = if s.pid == 0 { "—".to_string() } else { s.pid.to_string() };
                    pnt.text(egui::pos2(rect.right() - 8.0, cy), Align2::RIGHT_CENTER, pidtxt, font(11.8), MUTED);
                    if resp.clicked() {
                        pick = Some(s.name.clone());
                    }
                }
            });
        });
        if let Some(n) = pick {
            self.sel_svc = if self.sel_svc.as_deref() == Some(n.as_str()) { None } else { Some(n) };
        }
        ui.add_space(8.0);
        ui.label(RichText::new("说明：启动 / 停止系统服务需要管理员权限；普通权限下操作失败会给出错误码提示。").color(MUTED).size(11.4));
    }
    fn toggle_all_junk(&mut self) {
        let idx: Vec<usize> = self.junk_defs.iter().enumerate().filter(|(_, d)| !d.admin || self.is_admin).map(|(i, _)| i).collect();
        let all = idx.iter().all(|&i| self.junk_checked[i]);
        for i in idx {
            self.junk_checked[i] = !all;
        }
    }

    // ------------------------------------------------------------ 页面二：垃圾清理
    fn page_junk(&mut self, ui: &mut egui::Ui) {
        let checked_cnt = self.junk_checked.iter().filter(|x| **x).count();
        let checked_bytes: u64 = self.junk_sizes.iter().enumerate().filter(|(i, _)| self.junk_checked[*i]).filter_map(|(_, s)| *s).sum();
        let busy = self.junk_scanning || self.junk_cleaning;
        let scan_label = if self.junk_scanning { "正在扫描…" } else { "重新扫描" };
        let clean_label = if self.junk_cleaning {
            "正在清理…".to_string()
        } else if checked_cnt > 0 {
            format!("清理选中项 · {} 项 / {}", checked_cnt, sys::fmt_size(checked_bytes as f64))
        } else {
            "清理选中项".to_string()
        };
        let btns: [(&str, BtnKind, bool); 4] = [
            (scan_label, BtnKind::Primary, !busy),
            ("全选 / 取消全选", BtnKind::Secondary, !busy),
            (clean_label.as_str(), BtnKind::Danger, checked_cnt > 0 && !busy),
            ("一键清空回收站", BtnKind::Danger, !busy),
        ];
        let clicked = title_buttons_row(ui, "垃圾清理", None, &btns);
        if clicked[0] {
            self.start_junk_scan();
        }
        if clicked[1] {
            self.toggle_all_junk();
        }
        if clicked[2] {
            self.confirm = Some(Confirm {
                title: "确认清理".to_string(),
                body: format!("将永久删除选中的 {} 项垃圾，合计约 {}。\n其中「回收站」会被清空。\n\n确定继续吗？", checked_cnt, sys::fmt_size(checked_bytes as f64)),
                action: Action::CleanJunk,
            });
        }
        if clicked[3] {
            let rb = self.junk_defs.iter().position(|d| d.recycle).and_then(|i| self.junk_sizes.get(i).copied().flatten());
            let sz_txt = match rb {
                Some(n) => format!("当前统计到的回收站占用约 {}", sys::fmt_size(n as f64)),
                None => "尚未统计回收站占用".to_string(),
            };
            self.confirm = Some(Confirm {
                title: "确认清空回收站".to_string(),
                body: format!("将永久清空所有固定磁盘（如 C:、D:、E:）的回收站，里面的文件会被直接删除且无法恢复。\n{}。\n\n确定要一键清空吗？", sz_txt),
                action: Action::EmptyRecycle,
            });
        }
        // 状态行
        let (srect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), Sense::hover());
        let sp = ui.painter_at(srect);
        let mut sx = srect.left() + 2.0;
        if busy {
            sp.circle_filled(egui::pos2(sx + 4.0, srect.center().y), 4.0, if self.junk_cleaning { RED } else { ACCENT });
            sx += 16.0;
        }
        let st = if self.junk_status.is_empty() { "点击「重新扫描」统计各类垃圾大小".to_string() } else { self.junk_status.clone() };
        sp.text(egui::pos2(sx, srect.center().y), Align2::LEFT_CENTER, st, font(12.4), TEXT2);
        // 列表
        let defs = self.junk_defs.clone();
        let sizes = self.junk_sizes.clone();
        let checked = self.junk_checked.clone();
        let scanning = self.junk_scanning;
        let mut toggled: Option<usize> = None;
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let cw = ui.available_width();
            for i in 0..defs.len() {
                let d = &defs[i];
                let allowed = !d.admin || self.is_admin;
                let enabled = allowed && !busy;
                let is_checked = checked[i];
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(cw, 39.0), if enabled { Sense::click() } else { Sense::hover() });
                let resp = if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
                let p = ui.painter_at(rect);
                let bg = if is_checked { ACCENT_SOFT } else if enabled && resp.hovered() { Color32::from_rgb(42, 46, 54) } else { Color32::TRANSPARENT };
                if bg != Color32::TRANSPARENT {
                    p.rect_filled(rect, cr(6), bg);
                }
                let cy = rect.center().y;
                checkbox_at(&p, egui::pos2(rect.left() + 26.0, cy), 18.0, is_checked, enabled);
                // 图标片
                let (tbg, tfg) = tint(i);
                let chip_rect = egui::Rect::from_center_size(egui::pos2(rect.left() + 66.0, cy), egui::vec2(30.0, 30.0));
                p.rect_filled(chip_rect, cr(7), if allowed { tbg } else { Color32::from_rgb(38, 41, 48) });
                let glyph = junk_glyph(i);
                let gcol = if allowed { tfg } else { MUTED };
                let gg = p.layout_no_wrap(glyph.to_string(), f_bold(12.0), gcol);
                p.galley(chip_rect.center() - gg.size() * 0.5, gg, gcol);
                // 名称 + 描述
                p.text(egui::pos2(rect.left() + 92.0, cy - 8.5), Align2::LEFT_CENTER, d.name, f_bold(13.4), if allowed { TEXT } else { MUTED });
                p.text(egui::pos2(rect.left() + 92.0, cy + 9.5), Align2::LEFT_CENTER, d.desc, font(11.2), MUTED);
                // 右侧：大小 + 标签
                let sz_txt = match sizes[i] {
                    Some(n) => sys::fmt_size(n as f64),
                    None => if scanning { "扫描中…".to_string() } else { "—".to_string() },
                };
                let sz_col = if sizes[i].unwrap_or(0) > 0 { TEXT } else { MUTED };
                let sg = p.layout_no_wrap(sz_txt, f_bold(13.4), sz_col);
                let sz_x = rect.right() - 14.0 - sg.size().x;
                p.galley(egui::pos2(sz_x, cy - sg.size().y * 0.5), sg.clone(), sz_col);
                let mut rx = sz_x - 12.0;
                if d.admin && !self.is_admin {
                    rx = chip_right(&p, egui::pos2(rx, cy), "需管理员", AMBER_SOFT, AMBER) - 8.0;
                }
                if d.recycle {
                    rx = chip_right(&p, egui::pos2(rx, cy), "清空回收站", Color32::from_rgb(48, 52, 62), TEXT2) - 8.0;
                }
                let _ = rx;
                if resp.clicked() {
                    toggled = Some(i);
                }
            }
        });
        if let Some(i) = toggled {
            if i < self.junk_checked.len() {
                self.junk_checked[i] = !self.junk_checked[i];
            }
        }
    }

    // ------------------------------------------------------------ 页面三：磁盘整理
    fn page_disk(&mut self, ui: &mut egui::Ui) {
        title_block(ui, "磁盘", Some("点击卡片切换当前磁盘"));
        ui.add_space(4.0);
        let drives = self.drives.clone();
        let mut clicked: Option<usize> = None;
        let w = ui.available_width();
        let gap = 10.0;
        let min_w = 156.0;
        let per_row = (((w + gap) / (min_w + gap)).floor() as usize).max(1);
        let card_w = ((w - gap * (per_row as f32 - 1.0)) / per_row as f32).floor();
        let card_h = 86.0;
        let mut start = 0usize;
        while start < drives.len() {
            let end = (start + per_row).min(drives.len());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for i in start..end {
                    let d = &drives[i];
                    let sel = i == self.sel_drive;
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(card_w, card_h), Sense::click());
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let p = ui.painter_at(rect);
                    p.rect_filled(rect, cr(8), if sel { Color32::from_rgb(23, 40, 72) } else { PANEL2 });
                    let bc = if sel { ACCENT } else if resp.hovered() { Color32::from_rgb(92, 112, 150) } else { LINE };
                    p.rect_stroke(rect, cr(8), Stroke::new(if sel { 2.0_f32 } else { 1.0_f32 }, bc), StrokeKind::Inside);
                    p.text(rect.min + egui::vec2(12.0, 8.0), Align2::LEFT_TOP, &d.letter, f_bold(18.0), TEXT);
                    let (tag, tbg, tfg): (&str, Color32, Color32) = if d.used_pct >= 90.0 {
                        ("空间紧张", RED_SOFT, RED)
                    } else if d.letter.eq_ignore_ascii_case("C:") {
                        ("系统盘", Color32::from_rgb(48, 52, 62), TEXT2)
                    } else {
                        ("", Color32::TRANSPARENT, TEXT2)
                    };
                    if !tag.is_empty() {
                        chip_right(&p, rect.right_top() + egui::vec2(-10.0, 17.0), tag, tbg, tfg);
                    }
                    p.text(rect.min + egui::vec2(12.0, 35.0), Align2::LEFT_TOP, format!("已用 {:.1} / {:.1} GB", (d.size_gb - d.free_gb).max(0.0), d.size_gb), font(11.2), TEXT2);
                    let bw = card_w - 24.0;
                    let bar = egui::Rect::from_min_size(rect.min + egui::vec2(12.0, 56.0), egui::vec2(bw, 7.0));
                    p.rect_filled(bar, cr(4), Color32::from_rgb(58, 63, 74));
                    let f = (d.used_pct / 100.0).clamp(0.0, 1.0);
                    let col = if d.used_pct >= 90.0 { RED } else if d.used_pct >= 75.0 { AMBER } else { ACCENT };
                    if f > 0.0 {
                        p.rect_filled(egui::Rect::from_min_size(bar.min, egui::vec2((bw * f).max(8.0), 7.0)), cr(4), col);
                    }
                    p.text(rect.min + egui::vec2(12.0, 67.0), Align2::LEFT_TOP, format!("剩余 {:.1} GB · 已用 {:.0}%", d.free_gb, d.used_pct), font(11.0), if d.used_pct >= 90.0 { RED } else { MUTED });
                    if resp.clicked() {
                        clicked = Some(i);
                    }
                }
            });
            ui.add_space(8.0);
            start = end;
        }
        if let Some(i) = clicked {
            if i != self.sel_drive {
                self.sel_drive = i;
                self.big_files.clear();
                self.big_checked.clear();
                self.big_scanned = false;
                self.big_scanning = false;
                self.big_cancel.store(true, Ordering::Relaxed);
                self.disk_status.clear();
                self.move_status.clear();
                self.pick_default_target();
            }
        }
        let sel_letter = self.drives.get(self.sel_drive).map(|d| d.letter.clone()).unwrap_or_default();
        let targets: Vec<String> = self.drives.iter().filter(|d| d.letter != sel_letter).map(|d| d.letter.clone()).collect();
        // 操作面板
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.horizontal(|ui| {
                let scan_label = if self.big_stale_only { "扫描闲置大文件" } else { "扫描大文件（≥10MB）" };
                let scan_txt = if self.big_scanning { "停止扫描" } else { scan_label };
                let kind = if self.big_scanning { BtnKind::Secondary } else { BtnKind::Primary };
                if button(ui, scan_txt, kind, !self.moving).clicked() {
                    if self.big_scanning {
                        self.big_cancel.store(true, Ordering::Relaxed);
                    } else {
                        self.start_big_scan();
                    }
                }
                ui.add_space(6.0);
                // 扫描范围：只统计 2 个月未使用的大文件，不列出最近用过的大文件
                let stale_col = if self.big_stale_only { ACCENT } else { TEXT2 };
                ui.add_enabled(
                    !self.big_scanning && !self.moving,
                    egui::Checkbox::new(&mut self.big_stale_only, RichText::new("仅 2 个月未使用").color(stale_col).size(12.8)),
                )
                .on_hover_text("勾选后只扫描「≥10MB 且 2 个月未使用（按最后修改/访问时间）」的文件，最近用过的大文件不列出、不参与迁移");
                ui.add_space(6.0);
                ui.add_space(8.0);
                if self.big_scanning {
                    ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
                    ui.label(RichText::new(format!("正在扫描 {}：已扫描 {} 个文件 / {} 个目录…", sel_letter, self.big_progress.0, self.big_progress.1)).color(TEXT2).size(12.6));
                } else {
                    let st = if self.disk_status.is_empty() { format!("当前磁盘 {} · 尚未扫描", sel_letter) } else { self.disk_status.clone() };
                    ui.label(RichText::new(st).color(TEXT2).size(12.6));
                }
            });
            ui.add_space(10.0);
            let sel_cnt = self.big_checked.iter().filter(|x| **x).count();
            let sel_bytes: u64 = self.big_files.iter().zip(self.big_checked.iter()).filter(|(_, c)| **c).map(|(f, _)| f.size).sum();
            ui.horizontal(|ui| {
                ui.label(RichText::new("迁移到").color(TEXT2).size(12.8));
                egui::ComboBox::from_id_salt("dst_drive")
                    .selected_text(if self.target_drive.is_empty() { "选择".to_string() } else { self.target_drive.clone() })
                    .width(64.0)
                    .height(160.0)
                    .show_ui(ui, |ui| {
                        for t in &targets {
                            ui.selectable_value(&mut self.target_drive, t.clone(), t.clone());
                        }
                    });
                ui.add_space(6.0);
                // 迁移方式：直接复制 / 无损压缩（ZIP）后放到目标盘
                let zip_col = if self.zip_move { ACCENT } else { TEXT2 };
                ui.add_enabled(
                    !self.moving,
                    egui::Checkbox::new(&mut self.zip_move, RichText::new("无损压缩（ZIP）").color(zip_col).size(12.8)),
                )
                .on_hover_text("勾选后：先把文件逐个压缩成 ZIP 包（Deflate 无损压缩）放到目标盘，解压校验 CRC32 一致后再删除源文件");
                ui.add_space(6.0);
                let mlabel = if self.moving {
                    if self.zip_move { "正在压缩迁移…".to_string() } else { "正在迁移…".to_string() }
                } else if sel_cnt > 0 {
                    format!(
                        "{} · {} 个 / {}",
                        if self.zip_move { "压缩迁移选中项" } else { "迁移选中项" },
                        sel_cnt,
                        sys::fmt_size(sel_bytes as f64)
                    )
                } else if self.zip_move {
                    "压缩迁移选中项".to_string()
                } else {
                    "迁移选中项".to_string()
                };
                let can_move = sel_cnt > 0 && !self.moving && !self.big_scanning && !self.target_drive.is_empty();
                if button(ui, &mlabel, BtnKind::Primary, can_move).clicked() {
                    if self.zip_move {
                        let body = format!(
                            "将把选中的 {} 个文件（{}）逐个无损压缩为 ZIP 放到 {}:\\整理归档\\压缩件\\ 下，保留原目录结构（如 C:\\路径\\a.mp4 → 压缩件\\路径\\a.mp4.zip）。\n写完后会重新打开压缩包完整解压校验 CRC32 与大小，确认无误才删除源文件；压缩包可用资源管理器 / 7-Zip / WinRAR 直接解压还原。\n\n确定继续吗？",
                            sel_cnt,
                            sys::fmt_size(sel_bytes as f64),
                            self.target_drive
                        );
                        self.confirm = Some(Confirm { title: "确认压缩迁移".to_string(), body, action: Action::MoveZip });
                    } else {
                        let body = format!(
                            "将把选中的 {} 个文件（{}）复制到 {}:\\整理归档\\ 下并保留原目录结构，\n校验大小一致后再删除源文件。\n\n确定继续吗？",
                            sel_cnt,
                            sys::fmt_size(sel_bytes as f64),
                            self.target_drive
                        );
                        self.confirm = Some(Confirm { title: "确认迁移".to_string(), body, action: Action::Move });
                    }
                }
                ui.add_space(8.0);
                if button(ui, "优化此磁盘（TRIM / 碎片整理）", BtnKind::Secondary, !sel_letter.is_empty() && !self.moving).clicked() {
                    let body = format!("将对 {} 执行系统磁盘优化（SSD 为 TRIM 重修剪，机械硬盘为碎片整理）。\n该操作需要管理员权限，会弹出 UAC 授权提示。\n\n确定继续吗？", sel_letter);
                    self.confirm = Some(Confirm { title: "优化磁盘".to_string(), body, action: Action::Optimize(sel_letter.clone()) });
                }
            });
            if !self.move_status.is_empty() {
                ui.add_space(8.0);
                ui.label(RichText::new(&self.move_status).color(TEXT2).size(12.4));
            }
        });
        ui.add_space(12.0);
        // 大文件列表
        if !self.big_files.is_empty() {
            let total: u64 = self.big_files.iter().map(|f| f.size).sum();
            let hint = format!("{} 个 · 合计 {}", self.big_files.len(), sys::fmt_size(total as f64));
            title_block(ui, "大文件列表", Some(&hint));
            let files = self.big_files.clone();
            let checked = self.big_checked.clone();
            let enabled = !self.moving;
            let mut toggled: Option<usize> = None;
            group_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 0.0;
                let cw = ui.available_width();
                egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(214.0).show(ui, |ui| {
                    for (i, f) in files.iter().enumerate() {
                        let is_checked = checked.get(i).copied().unwrap_or(false);
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(cw - 6.0, 30.0), if enabled { Sense::click() } else { Sense::hover() });
                        let resp = if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
                        let p = ui.painter_at(rect);
                        let bg = if is_checked { ACCENT_SOFT } else if enabled && resp.hovered() { Color32::from_rgb(42, 46, 54) } else { Color32::TRANSPARENT };
                        if bg != Color32::TRANSPARENT {
                            p.rect_filled(rect, cr(6), bg);
                        }
                        let cy = rect.center().y;
                        checkbox_at(&p, egui::pos2(rect.left() + 18.0, cy), 16.0, is_checked, enabled);
                        p.text(egui::pos2(rect.left() + 36.0, cy), Align2::LEFT_CENTER, trunc_chars(&f.name, 26), font(12.8), TEXT);
                        p.text(egui::pos2(rect.left() + 262.0, cy), Align2::LEFT_CENTER, trunc_chars(&f.path, 40), font(11.2), MUTED);
                        let sg = p.layout_no_wrap(sys::fmt_size(f.size as f64), f_bold(12.8), TEXT);
                        p.galley(egui::pos2(rect.right() - 12.0 - sg.size().x, cy - sg.size().y * 0.5), sg.clone(), TEXT);
                        // 最后修改时间（闲置判断依据）
                        if !f.modified.is_empty() {
                            p.text(egui::pos2(rect.right() - 12.0 - sg.size().x - 16.0, cy), Align2::RIGHT_CENTER, &f.modified, font(11.0), MUTED);
                        }
                        if resp.clicked() {
                            toggled = Some(i);
                        }
                    }
                });
            });
            if let Some(i) = toggled {
                if i < self.big_checked.len() {
                    self.big_checked[i] = !self.big_checked[i];
                }
            }
        } else if self.big_scanned {
            ui.label(RichText::new(format!("没有找到 {}", big_cond_text(if self.big_stale_only { 60 } else { 0 }))).color(MUTED).size(12.6));
        }
    }
// ------------------------------------------------------------ 磁盘增长（固态 / 机械硬盘空间变化统计）

    /// 启动时加载落盘的历史（保留 7 天）与上次目录占用快照
    fn load_persisted(&mut self) {
        let now = wall_now();
        let cutoff = now - DISK_WINDOW_S;
        let rows = sys::load_disk_hist();
        let had_bad = rows.iter().any(|r| r.1 < cutoff || r.1 > now + 300.0);
        let mut kept: Vec<(String, f64, f64, f64)> = Vec::new();
        for (l, t, u, tot) in rows {
            if t < cutoff || t > now + 300.0 {
                continue;
            }
            let q = self.disk_hist.entry(l.clone()).or_default();
            if q.back().map(|p| t - p.t >= 1.0).unwrap_or(true) {
                q.push_back(DiskPt { t, used_gb: u, total_gb: tot });
                kept.push((l, t, u, tot));
            }
        }
        for q in self.disk_hist.values_mut() {
            let mut v: Vec<DiskPt> = q.drain(..).collect();
            v.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
            q.extend(v);
            while q.len() > DISK_MAX_POINTS {
                q.pop_front();
            }
        }
        if had_bad {
            sys::rewrite_disk_hist(&kept);
        }
        let prev = sys::load_dir_snapshot();
        if !prev.is_empty() {
            let mut rows: Vec<DirRow> = prev
                .iter()
                .map(|(p, b)| DirRow { path: p.clone(), bytes: *b, prev: None, delta: None })
                .collect();
            rows.sort_by(|a, b| b.bytes.cmp(&a.bytes));
            self.dir_status = format!(
                "显示上次保存的目录快照（{} 个目录，合计 {}）；点右上角「扫描目录占用」重新统计并对比增长",
                rows.len(),
                sys::fmt_size(rows.iter().map(|r| r.bytes).sum::<u64>() as f64)
            );
            self.dir_rows = rows;
        }
        self.dir_prev = prev;
    }

    /// 每隔 20 秒记录一次各盘已用空间（写入内存历史 + 追加到落盘文件）
    fn track_disks(&mut self, force: bool) {
        let now = wall_now();
        let mut changed = false;
        let mut recs: Vec<(String, f64, f64, f64)> = Vec::new();
        for d in self.drives.iter().filter(|d| d.size_gb >= 4.0) {
            let q = self.disk_hist.entry(d.letter.clone()).or_default();
            let due = force || q.back().map(|p| now - p.t >= DISK_SAMPLE_GAP || now < p.t).unwrap_or(true);
            if due && d.size_gb > 0.0 {
                q.push_back(DiskPt { t: now, used_gb: d.used_gb, total_gb: d.size_gb });
                recs.push((d.letter.clone(), now, d.used_gb, d.size_gb));
                changed = true;
            }
            let cutoff = now - DISK_WINDOW_S;
            while q.len() > 2 && q.front().map(|p| p.t < cutoff).unwrap_or(false) {
                q.pop_front();
            }
            while q.len() > DISK_MAX_POINTS {
                q.pop_front();
            }
        }
        for (l, t, u, tot) in recs {
            sys::append_disk_hist(&l, t, u, tot);
        }
        if changed {
            self.disk_samples = self.disk_hist.values().map(|q| q.len() as u32).max().unwrap_or(0);
            self.rebuild_disk_rows();
        }
    }

    fn rebuild_disk_rows(&mut self) {
        let mut rows: Vec<DiskGrowRow> = Vec::new();
        for d in &self.drives {
            if d.size_gb < 4.0 {
                continue;
            }
            let Some(q) = self.disk_hist.get(&d.letter) else { continue };
            let n = q.len();
            if n == 0 {
                continue;
            }
            let first = q.front().unwrap().clone();
            let last = q.back().unwrap().clone();
            let span_s = (last.t - first.t).max(0.0);
            let total_delta = last.used_gb - first.used_gb;
            let win_delta = |w: f64| -> Option<f64> {
                if span_s < w * 0.5 {
                    return None;
                }
                let target = last.t - w;
                let base = q.iter().filter(|p| p.t <= target).last().or_else(|| q.front())?;
                Some(last.used_gb - base.used_gb)
            };
            let d1h = win_delta(3600.0);
            let d24h = win_delta(86400.0);
            // 近期趋势：最近 ≤ 6 小时，首尾各 20% 样本求均值差，抵消单次采样抖动
            let t_lo = last.t - 6.0 * 3600.0;
            let pts: Vec<&DiskPt> = q.iter().filter(|p| p.t >= t_lo).collect();
            let k = (pts.len() / 5).clamp(1, 10).min(pts.len().max(1));
            let base = pts.iter().take(k).map(|p| p.used_gb).sum::<f64>() / k as f64;
            let cur = pts.iter().rev().take(k).map(|p| p.used_gb).sum::<f64>() / k as f64;
            let tspan_h = if pts.len() >= 2 { (pts[pts.len() - 1].t - pts[0].t) / 3600.0 } else { 0.0 };
            let growth = cur - base;
            // 至少 3 个采样点、跨度 ≥ 90 秒且趋势窗口 ≥ 6 分钟才下判定，避免把几分钟的波动外推成“每天几百 GB”
            let ready = n >= 3 && span_s >= 90.0 && tspan_h >= 0.10;
            let rate_gb_day = if ready { growth / tspan_h * 24.0 } else { 0.0 };
            let verdict = if !ready {
                3
            } else if growth >= 2.0 && rate_gb_day >= 0.5 {
                0
            } else if growth >= 0.3 && rate_gb_day >= 0.1 {
                1
            } else if growth <= -0.3 {
                4
            } else {
                2
            };
            let days_left = if (verdict == 0 || verdict == 1 || (ready && rate_gb_day >= 0.1)) && rate_gb_day > 0.0 && d.free_gb > 0.0 {
                Some(d.free_gb / rate_gb_day)
            } else {
                None
            };
            let step = ((n as f32) / 160.0).ceil().max(1.0) as usize;
            let mut spark: Vec<f32> = Vec::new();
            let mut i = 0usize;
            while i < n {
                spark.push(q[i].used_gb as f32);
                i += step;
            }
            if spark.last().copied() != Some(last.used_gb as f32) {
                spark.push(last.used_gb as f32);
            }
            rows.push(DiskGrowRow {
                letter: d.letter.clone(),
                media: d.media.label(),
                total_gb: last.total_gb,
                used_gb: last.used_gb,
                free_gb: d.free_gb,
                used_pct: d.used_pct,
                points: n,
                span_h: span_s / 3600.0,
                first_gb: first.used_gb,
                total_delta,
                d1h,
                d24h,
                rate_gb_day,
                verdict,
                days_left,
                spark,
            });
        }
        self.disk_rows = rows;
    }

    /// 后台线程统计各主要目录占用；max_secs 为 Some 时限时返回部分结果（用于截图验证）
    fn start_dir_scan(&mut self, max_secs: Option<f64>) {
        if self.dir_scanning {
            return;
        }
        self.dir_scanning = true;
        self.dir_scanned_once = false;
        self.dir_cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.dir_cancel.clone();
        let tx = self.tx.clone();
        self.dir_status = "正在收集要统计的目录…".to_string();
        std::thread::spawn(move || {
            let dirs = sys::candidate_dirs();
            let total = dirs.len();
            let t0 = Instant::now();
            let deadline = max_secs.map(|s| t0 + Duration::from_secs_f64(s));
            let mut out: Vec<(String, u64)> = Vec::with_capacity(total);
            let mut complete = true;
            for (i, d) in dirs.iter().enumerate() {
                if cancel.load(Ordering::Relaxed) {
                    complete = false;
                    break;
                }
                if let Some(dl) = deadline {
                    if Instant::now() >= dl {
                        complete = false;
                        break;
                    }
                }
                let _ = tx.send(Msg::DirProgress(i, total, d.clone()));
                let b = sys::dir_size_until(Path::new(d), &cancel, deadline);
                if cancel.load(Ordering::Relaxed) || deadline.map(|dl| Instant::now() >= dl).unwrap_or(false) {
                    complete = false;
                }
                out.push((d.clone(), b));
            }
            let _ = tx.send(Msg::DirDone(out, complete));
        });
    }

    fn page_diskgrow(&mut self, ui: &mut egui::Ui) {
        let clicks = title_buttons_row(
            ui,
            "磁盘增长",
            Some("每 20 秒记录一次各硬盘（固态 / 机械）已用空间 · 历史保留 7 天且自动保存 · 找出是哪块盘、哪个目录在悄悄变大"),
            &[("立即采样", BtnKind::Secondary, true), ("重置历史", BtnKind::Secondary, !self.disk_hist.is_empty())],
        );
        if clicks[0] {
            self.refresh_drives(self.last_now);
            self.track_disks(true);
        }
        if clicks[1] {
            self.disk_hist.clear();
            self.disk_rows.clear();
            self.disk_samples = 0;
            sys::rewrite_disk_hist(&[]);
        }
        ui.add_space(4.0);
        let rows = self.disk_rows.clone();
        let sum_total: f64 = rows.iter().map(|r| r.total_gb).sum();
        let sum_used: f64 = rows.iter().map(|r| r.used_gb).sum();
        let sum_free: f64 = rows.iter().map(|r| r.free_gb).sum();
        let sum_pct = if sum_total > 0.0 { sum_used / sum_total * 100.0 } else { 0.0 };
        let sum_d1h: f64 = rows.iter().filter_map(|r| r.d1h).sum();
        let sum_d24h: f64 = rows.iter().filter_map(|r| r.d24h).sum();
        let max_span_h = rows.iter().map(|r| r.span_h).fold(0.0_f64, f64::max);

        // 汇总卡片
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.horizontal(|ui| {
                ui.label(RichText::new("全部硬盘").color(TEXT2).size(12.6));
                ui.label(
                    RichText::new(format!("已用 {:.1} / {:.1} GB（{:.0}%）", sum_used, sum_total, sum_pct))
                        .color(if sum_pct >= 85.0 { RED } else if sum_pct >= 70.0 { AMBER } else { TEXT })
                        .size(17.0)
                        .strong(),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "可用 {:.1} GB · 已记录 {} 次采样 · 最长连续记录 {:.1} 小时（保留 7 天）",
                        sum_free, self.disk_samples, max_span_h
                    ))
                    .color(TEXT2)
                    .size(12.0),
                );
            });
            ui.label(
                RichText::new(format!(
                    "近 1 小时合计 {:+.2} GB · 近 24 小时合计 {:+.2} GB · 历史保存 7 天（%LOCALAPPDATA%\\QingzhouManager\\disk_growth.tsv）",
                    sum_d1h, sum_d24h
                ))
                .color(TEXT2)
                .size(12.0),
            );
// 每个盘的情况：只在有增长 / 释放 / 空间告急时提示
            let mut warned = false;
            for r in &rows {
                if r.verdict == 0 || r.verdict == 1 {
                    let days = r.days_left.map(|d| format!("；按此速度约 {:.0} 天后可用空间不足", d)).unwrap_or_default();
                    ui.label(
                        RichText::new(format!(
                            "⚠ {} {} 自开始记录 {:.1} → {:.1} GB（{:+.2} GB，{} 个采样点），近期平均每天 {:+.2} GB{}（当前可用 {:.1} GB）",
                            r.letter, r.media, r.first_gb, r.used_gb, r.total_delta, r.points, r.rate_gb_day, days, r.free_gb
                        ))
                        .color(if r.verdict == 0 { RED } else { AMBER })
                        .size(12.6)
                        .strong(),
                    );
                    warned = true;
                } else if r.verdict == 4 {
                    ui.label(
                        RichText::new(format!(
                            "{} {} 自开始记录 {:.1} → {:.1} GB（{:+.2} GB，{} 个采样点），空间在释放（当前可用 {:.1} GB）",
                            r.letter, r.media, r.first_gb, r.used_gb, r.total_delta, r.points, r.free_gb
                        ))
                        .color(GREEN)
                        .size(12.4),
                    );
                }
                if r.used_pct >= 92.0 {
                    ui.label(
                        RichText::new(format!(
                            "⚠ {} {} 已用 {:.0}%，仅剩 {:.1} GB 可用，建议到「垃圾清理 / 磁盘整理」处理",
                            r.letter, r.media, r.used_pct, r.free_gb
                        ))
                        .color(if r.used_pct >= 95.0 { RED } else { AMBER })
                        .size(12.6)
                        .strong(),
                    );
                    warned = true;
                }
                if let Some(days) = r.days_left {
                    if days < 60.0 && r.verdict != 0 && r.verdict != 1 {
                        ui.label(
                            RichText::new(format!(
                                "⚠ {} {} 近期平均每天约增长 {:.2} GB，按此速度约 {:.0} 天后可用空间不足",
                                r.letter, r.media, r.rate_gb_day, days
                            ))
                            .color(AMBER)
                            .size(12.6),
                        );
                        warned = true;
                    }
                }
            }
            if !warned {
                if max_span_h < 0.10 {
                    ui.label(RichText::new("正在积累采样（每 20 秒一次），连续记录满 6 分钟后开始给出「快速增长 / 持续增长 / 平稳」判定；历史会一直保存，重启后继续累计").color(MUTED).size(12.4));
                } else {
                    ui.label(RichText::new("暂无快速增长的硬盘；保持本软件运行（或每天打开一次）即可累计 7 天趋势").color(GREEN).size(12.4));
                }
            }
        });
        ui.add_space(10.0);

// 硬盘排行表
        title_block(ui, "固态 / 机械硬盘空间变化", Some("已用空间 = 总容量 − 可用空间 · 每 20 秒一个采样点 · 趋势为最近 7 天已用空间曲线"));
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let cw = ui.available_width();
            let (hr, _) = ui.allocate_exact_size(egui::vec2(cw, 26.0), Sense::hover());
            let hp = ui.painter_at(hr);
            let hc = MUTED;
            let hy = hr.center().y;
            let hl = hr.left();
            hp.text(egui::pos2(hl + 12.0, hy), Align2::LEFT_CENTER, "磁盘", font(11.4), hc);
            hp.text(egui::pos2(hl + 252.0, hy), Align2::RIGHT_CENTER, "已用 / 可用", font(11.4), hc);
            hp.text(egui::pos2(hl + 390.0, hy), Align2::RIGHT_CENTER, "占用", font(11.4), hc);
            hp.text(egui::pos2(hl + 470.0, hy), Align2::RIGHT_CENTER, "近1小时", font(11.4), hc);
            hp.text(egui::pos2(hl + 560.0, hy), Align2::RIGHT_CENTER, "近24小时", font(11.4), hc);
            hp.text(egui::pos2(hl + 632.0, hy), Align2::RIGHT_CENTER, "速率/天", font(11.4), hc);
            hp.text(egui::pos2(hl + 646.0, hy), Align2::LEFT_CENTER, "趋势（已用空间）", font(11.4), hc);
            hp.text(egui::pos2(hr.right() - 8.0, hy), Align2::RIGHT_CENTER, "判定", font(11.4), hc);
            let fmt_d = |v: Option<f64>| -> (String, Color32) {
                match v {
                    None => ("—".to_string(), MUTED),
                    Some(x) if x.abs() < 0.01 => ("±0 GB".to_string(), MUTED),
                    Some(x) if x > 0.0 => (format!("+{:.2} GB", x), AMBER),
                    Some(x) => (format!("{:.2} GB", x), GREEN),
                }
            };
            egui::ScrollArea::vertical().auto_shrink([false, true]).max_height(360.0).show(ui, |ui| {
                if rows.is_empty() {
                    ui.add_space(10.0);
                    ui.label(RichText::new("正在等待第一次磁盘空间采样…").color(MUTED).size(12.6));
                }
                for r in &rows {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(cw - 6.0, 42.0), Sense::hover());
                    let p = ui.painter_at(rect);
                    let cy = rect.center().y;
                    let l = rect.left();
                    p.text(egui::pos2(l + 12.0, cy), Align2::LEFT_CENTER, &r.letter, f_bold(13.8), TEXT);
                    p.text(egui::pos2(l + 48.0, cy), Align2::LEFT_CENTER, r.media, font(11.4), TEXT2);
                    let pct_col = if r.used_pct >= 90.0 { RED } else if r.used_pct >= 75.0 { AMBER } else { TEXT };
                    p.text(egui::pos2(l + 252.0, cy), Align2::RIGHT_CENTER, format!("{:.1} / {:.1} GB", r.used_gb, r.free_gb), f_bold(12.0), pct_col);
                    // 占用条
                    let bar = egui::Rect::from_min_size(egui::pos2(l + 264.0, cy - 4.0), egui::vec2(86.0, 8.0));
                    p.rect_filled(bar, cr(4), Color32::from_rgb(54, 58, 68));
                    let f = (r.used_pct / 100.0).clamp(0.0, 1.0);
                    if f > 0.0 {
                        p.rect_filled(egui::Rect::from_min_size(bar.min, egui::vec2((86.0 * f).max(6.0), 8.0)), cr(4), if r.used_pct >= 90.0 { RED } else if r.used_pct >= 75.0 { AMBER } else { ACCENT });
                    }
                    p.text(egui::pos2(l + 390.0, cy), Align2::RIGHT_CENTER, format!("{:.0}%", r.used_pct), f_bold(12.0), pct_col);
                    let (t, c) = fmt_d(r.d1h);
                    p.text(egui::pos2(l + 470.0, cy), Align2::RIGHT_CENTER, t, font(11.6), c);
                    let (t, c) = fmt_d(r.d24h);
                    p.text(egui::pos2(l + 560.0, cy), Align2::RIGHT_CENTER, t, font(11.6), c);
                    let (rt, rc) = if r.verdict != 3 {
                        (format!("{:+.2}", r.rate_gb_day), if r.rate_gb_day > 0.05 { AMBER } else if r.rate_gb_day < -0.05 { GREEN } else { TEXT2 })
                    } else {
                        ("—".to_string(), MUTED)
                    };
                    p.text(egui::pos2(l + 632.0, cy), Align2::RIGHT_CENTER, rt, font(11.6), rc);
                    let srect = egui::Rect::from_min_max(egui::pos2(l + 646.0, cy - 13.0), egui::pos2(rect.right() - 104.0, cy + 13.0));
                    if srect.width() > 24.0 {
                        let scol = match r.verdict { 0 => RED, 1 => AMBER, 4 => GREEN, 3 => MUTED, _ => ACCENT };
                        spark_line(&p, srect, &r.spark, scol);
                    }
                    let (vt, vbg, vfg) = match r.verdict {
                        0 => ("快速增长", RED_SOFT, RED),
                        1 => ("持续增长", AMBER_SOFT, AMBER),
                        4 => ("空间释放", GREEN_SOFT, GREEN),
                        3 => ("采样中", Color32::from_rgb(40, 46, 56), MUTED),
                        _ => ("平稳", Color32::from_rgb(40, 46, 56), TEXT2),
                    };
                    chip_right(&p, egui::pos2(rect.right() - 6.0, cy), vt, vbg, vfg);
                }
            });
        });
        ui.add_space(10.0);

        // 目录占用与增长
        let btns: [(&str, BtnKind, bool); 2] = [("扫描目录占用", BtnKind::Primary, !self.dir_scanning), ("停止扫描", BtnKind::Secondary, self.dir_scanning)];
        let c2 = title_buttons_row(ui, "目录占用与增长（谁在吃硬盘）", Some("首次扫描存快照 · 之后每次扫描对比出增长 · 只统计大小不删文件"), &btns);
        if c2[0] {
            self.start_dir_scan(None);
        }
        if c2[1] {
            self.dir_cancel.store(true, Ordering::Relaxed);
            self.dir_status = "正在停止扫描…".to_string();
        }
        let dir_rows = self.dir_rows.clone();
        group_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            if !self.dir_status.is_empty() {
                ui.label(RichText::new(&self.dir_status).color(if self.dir_scanning { AMBER } else { TEXT2 }).size(12.4));
                ui.add_space(6.0);
            }
            let cw = ui.available_width();
            let (hr, _) = ui.allocate_exact_size(egui::vec2(cw, 24.0), Sense::hover());
            let hp = ui.painter_at(hr);
            let hc = MUTED;
            let hy = hr.center().y;
            let hl = hr.left();
            hp.text(egui::pos2(hl + 12.0, hy), Align2::LEFT_CENTER, "目录", font(11.4), hc);
            hp.text(egui::pos2(hl + 470.0, hy), Align2::RIGHT_CENTER, "当前占用", font(11.4), hc);
            hp.text(egui::pos2(hl + 570.0, hy), Align2::RIGHT_CENTER, "上次快照", font(11.4), hc);
            hp.text(egui::pos2(hl + 670.0, hy), Align2::RIGHT_CENTER, "增长", font(11.4), hc);
            hp.text(egui::pos2(hl + 684.0, hy), Align2::LEFT_CENTER, "占比（相对最大目录）", font(11.4), hc);
            egui::ScrollArea::vertical().auto_shrink([false, true]).max_height(320.0).show(ui, |ui| {
                if dir_rows.is_empty() {
                    ui.add_space(8.0);
                    ui.label(RichText::new("还没有目录快照：点击右上角「扫描目录占用」统计各主要目录（只统计大小，不删除任何文件）。扫描完成后保存快照，下次再扫即可看到哪些目录在变大。").color(MUTED).size(12.4));
                    ui.add_space(6.0);
                    return;
                }
                let sum: u64 = dir_rows.iter().map(|r| r.bytes).sum();
                let maxb: u64 = dir_rows.iter().map(|r| r.bytes).max().unwrap_or(1).max(1);
                for r in &dir_rows {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(cw - 6.0, 30.0), Sense::hover());
                    let p = ui.painter_at(rect);
                    let cy = rect.center().y;
                    let l = rect.left();
                    p.text(egui::pos2(l + 12.0, cy), Align2::LEFT_CENTER, trunc_chars(&r.path, 34), f_bold(12.0), TEXT);
                    p.text(egui::pos2(l + 470.0, cy), Align2::RIGHT_CENTER, sys::fmt_size(r.bytes as f64), f_bold(12.0), TEXT);
                    let pv_txt = r.prev.map(|v| sys::fmt_size(v as f64)).unwrap_or_else(|| "—".to_string());
                    p.text(egui::pos2(l + 570.0, cy), Align2::RIGHT_CENTER, pv_txt, font(11.2), TEXT2);
                    let (dt, dc) = match r.delta {
                        None => ("首次".to_string(), MUTED),
                        Some(d) if d > 1048576 => (format!("+{}", sys::fmt_size(d as f64)), if d >= 1073741824 { RED } else { AMBER }),
                        Some(d) if d < -1048576 => (format!("-{}", sys::fmt_size((-d) as f64)), GREEN),
                        Some(_) => ("±0".to_string(), MUTED),
                    };
                    p.text(egui::pos2(l + 670.0, cy), Align2::RIGHT_CENTER, dt, f_bold(11.8), dc);
                    let bar = egui::Rect::from_min_size(egui::pos2(l + 684.0, cy - 4.0), egui::vec2((cw - 684.0 - 56.0).max(20.0), 8.0));
                    p.rect_filled(bar, cr(4), Color32::from_rgb(54, 58, 68));
                    let f = (r.bytes as f32 / maxb as f32).clamp(0.0, 1.0);
                    if f > 0.0 && bar.width() > 20.0 {
                        p.rect_filled(egui::Rect::from_min_size(bar.min, egui::vec2((bar.width() * f).max(6.0), 8.0)), cr(4), ACCENT);
                    }
                    let share = if sum > 0 { r.bytes as f64 / sum as f64 * 100.0 } else { 0.0 };
                    p.text(egui::pos2(rect.right() - 8.0, cy), Align2::RIGHT_CENTER, format!("{:.1}%", share), font(11.2), TEXT2);
                }
            });
        });
    }

    // ------------------------------------------------------------ 弹窗 / 提示
    fn dialogs(&mut self, ctx: &egui::Context) {
        if let Some((title, body)) = self.alert.clone() {
            let mut close = false;
            let frame = egui::Frame::NONE.fill(PANEL).corner_radius(cr(10)).inner_margin(Margin::same(20)).stroke(Stroke::new(1.0_f32, TILE_BORDER));
            egui::Window::new(title).collapsible(false).resizable(false).anchor(Align2::CENTER_CENTER, egui::vec2(0.0, -30.0)).frame(frame).show(ctx, |ui| {
                ui.set_width(400.0);
                ui.label(RichText::new(body).color(TEXT).size(13.5));
                ui.add_space(16.0);
                if button(ui, "知道了", BtnKind::Primary, true).clicked() {
                    close = true;
                }
            });
            if close {
                self.alert = None;
            }
        }
        if let Some(c) = self.confirm.take() {
            let mut decision: Option<bool> = None;
            let frame = egui::Frame::NONE.fill(PANEL).corner_radius(cr(10)).inner_margin(Margin::same(20)).stroke(Stroke::new(1.0_f32, TILE_BORDER));
            egui::Window::new(c.title.clone()).collapsible(false).resizable(false).anchor(Align2::CENTER_CENTER, egui::vec2(0.0, -30.0)).frame(frame).show(ctx, |ui| {
                ui.set_width(400.0);
                ui.label(RichText::new(&c.body).color(TEXT).size(13.5));
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    if button(ui, "取消", BtnKind::Secondary, true).clicked() {
                        decision = Some(false);
                    }
                    if button(ui, "确定", BtnKind::Danger, true).clicked() {
                        decision = Some(true);
                    }
                });
            });
            match decision {
                Some(true) => self.run_confirm(ctx, c.action),
                Some(false) => {}
                None => self.confirm = Some(c),
            }
        }
    }

    fn toast_overlay(&mut self, ctx: &egui::Context, now: f64) {
        let mut expired = false;
        if let Some((msg, until)) = &self.toast {
            if now <= *until {
                egui::Area::new(egui::Id::new("toast")).anchor(Align2::CENTER_BOTTOM, egui::vec2(0.0, -30.0)).show(ctx, |ui| {
                    egui::Frame::NONE.fill(ACCENT_DARK).corner_radius(cr(8)).inner_margin(Margin { left: 18, right: 18, top: 11, bottom: 11 }).show(ui, |ui| {
                        ui.label(RichText::new(msg).color(Color32::WHITE).size(13.5));
                    });
                });
            } else {
                expired = true;
            }
        }
        if expired {
            self.toast = None;
        }
    }

    // ------------------------------------------------------------ 自动截图验证（--shot <目录>）
    fn handle_shot(&mut self, ctx: &egui::Context) {
        const TOTAL: u8 = 10;
        let names = [
            "shot_dash.png",
            "shot_proc.png",
            "shot_perf.png",
            "shot_startup.png",
            "shot_users.png",
            "shot_details.png",
            "shot_services.png",
            "shot_junk.png",
            "shot_disk.png",
            "shot_diskgrow.png",
        ];
        let Some((dir, step, requested, t0)) = self.shot.as_ref().map(|s| (s.dir.clone(), s.step, s.requested, s.t0)) else { return };
        let now = ctx.input(|i| i.time);
        if self.shot.as_ref().map(|s| s.t0 == 0.0 && s.step == 0).unwrap_or(false) {
            if let Some(s) = self.shot.as_mut() {
                s.t0 = now;
            }
        }
        let ev = ctx.input(|i| {
            i.events.iter().find_map(|e| {
                if let egui::Event::Screenshot { image, .. } = e {
                    Some(image.clone())
                } else {
                    None
                }
            })
        });
        if let Some(img) = ev {
            let name = names.get(step as usize).copied().unwrap_or("shot_x.png");
            let _ = save_png(&img, &dir.join(name));
            append_log(&dir, &format!("event: saved {} ({}x{}) step={}\n", name, img.size[0], img.size[1], step));
            let new_step = step + 1;
            if let Some(s) = self.shot.as_mut() {
                s.step = new_step;
                s.requested = false;
                s.t0 = now;
            }
            if new_step >= TOTAL {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                match new_step {
                    1 => self.page = Page::Proc,
                    2 => self.page = Page::Perf,
                    3 => self.page = Page::Startup,
                    4 => self.page = Page::Users,
                    5 => self.page = Page::Details,
                    6 => self.page = Page::Services,
                    7 => {
                        self.page = Page::Junk;
                        self.start_junk_scan();
                    }
                    8 => {
                        self.page = Page::Disk;
                        self.refresh_drives(now);
                        self.start_big_scan();
                    }
                    _ => {
                        self.page = Page::DiskGrow;
                        self.start_dir_scan(Some(5.0));
                    }
                }
            }
            ctx.request_repaint();
            return;
        }
        let dbg_due = self.shot.as_ref().map(|s| now - s.dbg_t > 1.5).unwrap_or(false);
        if dbg_due {
            if let Some(s) = self.shot.as_mut() {
                s.dbg_t = now;
            }
            append_log(
                &dir,
                &format!(
                    "t={:.1} step={} req={} samples={} details={} services={} startup={} users={} junk_scanning={} junk_any={} big_scanning={} big_scanned={} files={}\n",
                    now - t0,
                    step,
                    requested,
                    self.samples,
                    self.details.len(),
                    self.services.len(),
                    self.startup.len(),
                    self.users.len(),
                    self.junk_scanning,
                    self.junk_sizes.iter().any(|x| x.is_some()),
                    self.big_scanning,
                    self.big_scanned,
                    self.big_files.len()
                ),
            );
        }
        if requested {
            return;
        }
        let ready = match step {
            0 => now - t0 > 5.0 && self.samples >= 2,
            1 | 5 => (!self.details.is_empty() && now - t0 > 1.2) || now - t0 > 3.5,
            2 => now - t0 > 5.2,
            3 => now - t0 > 0.9,
            4 => now - t0 > 0.9,
            6 => now - t0 > 1.0,
            7 => !self.junk_scanning && self.junk_sizes.iter().any(|x| x.is_some()) && now - t0 > 0.8,
            8 => (self.big_scanned && !self.big_scanning && now - t0 > 0.8) || now - t0 > 14.0,
            9 => (self.dir_scanned_once && !self.dir_scanning && now - t0 > 0.8) || now - t0 > 9.5,
            _ => now - t0 > 1.0,
        };
        // 窗口被最小化时 inner_size 为 0，eframe 截屏会因 0 尺寸 panic：先还原窗口再截
        let sr = ctx.input(|i| i.screen_rect());
        if sr.width() < 16.0 || sr.height() < 16.0 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            append_log(&dir, &format!("screen_rect zero ({}x{}), restore window\n", sr.width(), sr.height()));
            ctx.request_repaint_after(Duration::from_millis(200));
            return;
        }
        if ready {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            append_log(&dir, &format!("request screenshot step={} t={:.1}\n", step, now - t0));
            if let Some(s) = self.shot.as_mut() {
                s.requested = true;
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = ctx.input(|i| i.time);
        self.last_now = now;
        self.pump();
        self.handle_shot(ctx);
        if self.loaded_page != Some(self.page) {
            self.loaded_page = Some(self.page);
            match self.page {
                Page::Startup => self.reload_startup(),
                Page::Services => self.reload_services(),
                Page::Users => self.reload_users(),
                _ => {}
            }
        }
        if now - self.drives_ts > 5.0 {
            self.refresh_drives(now);
        }
        // 磁盘增长：每 20 秒记一次各盘已用空间（无论当前在哪个页面都持续记录）
        if now - self.drives_ts < 0.5 {
            self.track_disks(false);
        }
        egui::SidePanel::left("nav")
            .exact_width(SIDEBAR_W)
            .resizable(false)
            .frame(egui::Frame::NONE.fill(PANEL).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                self.side_nav(ui, ctx);
            });
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(BG).inner_margin(Margin::ZERO)).show(ctx, |ui| {
            self.header(ui);
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                egui::Frame::NONE.inner_margin(Margin { left: 16, right: 16, top: 10, bottom: 10 }).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 0.0;
                    match self.page {
                        Page::Dash => self.page_dash(ui),
                        Page::Proc => self.page_proc(ui),
                        Page::Perf => self.page_perf(ui),
                        Page::Startup => self.page_startup(ui),
                        Page::Users => self.page_users(ui),
                        Page::Details => self.page_details(ui),
                        Page::Services => self.page_services(ui),
                        Page::Junk => self.page_junk(ui),
                        Page::Disk => self.page_disk(ui),
                        Page::DiskGrow => self.page_diskgrow(ui),
                    }
                });
            });
        });
        self.dialogs(ctx);
        self.toast_overlay(ctx, now);
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}
// ================================================================== 自绘组件

/// 分组面板（深色卡片 + 细边框）
fn group_frame() -> egui::Frame {
    egui::Frame::NONE.fill(PANEL).corner_radius(cr(8)).stroke(Stroke::new(1.0_f32, LINE)).inner_margin(Margin::same(10))
}

/// 侧边分类线性图标（0 概览 1 进程 2 性能 3 启动 4 用户 5 详细 6 服务 7 垃圾 8 磁盘）
fn paint_nav_icon(p: &egui::Painter, idx: usize, c: egui::Pos2, col: Color32) {
    let st = Stroke::new(1.8_f32, col);
    match idx {
        0 => {
            p.circle_stroke(c, 8.0, st);
            p.line_segment([c, c + egui::vec2(4.4, -4.0)], st);
            p.circle_filled(c, 1.6, col);
        }
        1 => {
            // 列表
            for k in 0..3 {
                let y = c.y - 5.5 + k as f32 * 5.5;
                p.circle_filled(egui::pos2(c.x - 6.4, y), 1.4, col);
                p.line_segment([egui::pos2(c.x - 2.6, y), egui::pos2(c.x + 7.0, y)], st);
            }
        }
        2 => {
            // 折线图
            p.line_segment([c + egui::vec2(-7.5, 6.0), c + egui::vec2(7.5, 6.0)], st);
            p.add(egui::Shape::line(vec![c + egui::vec2(-7.0, 3.0), c + egui::vec2(-2.6, -1.6), c + egui::vec2(1.2, 1.8), c + egui::vec2(7.0, -5.4)], st));
        }
        3 => {
            // 启动：向上箭头
            p.line_segment([c + egui::vec2(0.0, 7.0), c + egui::vec2(0.0, -6.4)], st);
            p.line_segment([c + egui::vec2(-4.6, -2.0), c + egui::vec2(0.0, -6.6)], st);
            p.line_segment([c + egui::vec2(4.6, -2.0), c + egui::vec2(0.0, -6.6)], st);
            p.line_segment([c + egui::vec2(-6.0, 7.0), c + egui::vec2(6.0, 7.0)], st);
        }
        4 => {
            // 用户
            p.circle_stroke(c + egui::vec2(0.0, -3.8), 3.4, st);
            p.add(egui::Shape::line(vec![c + egui::vec2(-6.6, 6.4), c + egui::vec2(-5.2, 2.4), c + egui::vec2(0.0, 1.0), c + egui::vec2(5.2, 2.4), c + egui::vec2(6.6, 6.4)], st));
        }
        5 => {
            // 文档 + 行
            let body = egui::Rect::from_center_size(c, egui::vec2(13.0, 15.0));
            p.rect_stroke(body, cr(2), st, StrokeKind::Inside);
            for k in 0..3 {
                let y = c.y - 3.6 + k as f32 * 3.8;
                p.line_segment([egui::pos2(c.x - 4.2, y), egui::pos2(c.x + 4.2, y)], Stroke::new(1.4_f32, col));
            }
        }
        6 => {
            // 齿轮
            p.circle_stroke(c, 5.4, st);
            p.circle_stroke(c, 1.8, st);
            for k in 0..6 {
                let a = k as f32 * std::f32::consts::TAU / 6.0;
                let dir = egui::vec2(a.cos(), a.sin());
                p.line_segment([c + dir * 5.4, c + dir * 7.6], st);
            }
        }
        7 => {
            p.line_segment([c + egui::vec2(-7.0, -4.8), c + egui::vec2(7.0, -4.8)], st);
            p.line_segment([c + egui::vec2(-2.4, -7.4), c + egui::vec2(2.4, -7.4)], st);
            let body = egui::Rect::from_center_size(c + egui::vec2(0.0, 1.6), egui::vec2(10.8, 12.0));
            p.rect_stroke(body, cr(2), st, StrokeKind::Inside);
            p.line_segment([c + egui::vec2(-2.0, -1.8), c + egui::vec2(-2.0, 5.0)], Stroke::new(1.5_f32, col));
            p.line_segment([c + egui::vec2(2.0, -1.8), c + egui::vec2(2.0, 5.0)], Stroke::new(1.5_f32, col));
        }
        9 => {
            // 磁盘增长：三根递增柱 + 底线
            for (i, h) in [4.0_f32, 8.0, 12.0].iter().enumerate() {
                let x = c.x - 7.0 + i as f32 * 5.2;
                let r = egui::Rect::from_min_max(egui::pos2(x, c.y + 6.0 - h), egui::pos2(x + 3.6, c.y + 6.0));
                p.rect_filled(r, cr(1), col);
            }
            p.line_segment([c + egui::vec2(-8.0, 7.6), c + egui::vec2(8.0, 7.6)], Stroke::new(1.4_f32, col));
        }
        _ => {
            let body = egui::Rect::from_center_size(c + egui::vec2(0.0, -2.4), egui::vec2(16.0, 9.0));
            p.rect_stroke(body, cr(2), st, StrokeKind::Inside);
            p.circle_filled(c + egui::vec2(4.6, -2.4), 1.4, col);
            p.line_segment([c + egui::vec2(-6.6, 5.4), c + egui::vec2(6.6, 5.4)], st);
        }
    }
}
/// 瓦片按钮绘制（深色工具箱风格）
fn paint_button(p: &egui::Painter, rect: egui::Rect, text: &str, kind: BtnKind, enabled: bool, hovered: bool) {
    let (bg, fg, stroke): (Color32, Color32, Option<Color32>) = match kind {
        BtnKind::Primary => {
            if !enabled {
                (Color32::from_rgb(38, 41, 48), Color32::from_rgb(96, 103, 118), Some(Color32::from_rgb(52, 56, 66)))
            } else if hovered {
                (Color32::from_rgb(29, 78, 216), Color32::WHITE, Some(Color32::from_rgb(96, 165, 250)))
            } else {
                (ACCENT_DARK, Color32::WHITE, Some(Color32::from_rgb(59, 130, 246)))
            }
        }
        BtnKind::Danger => {
            if !enabled {
                (Color32::from_rgb(38, 41, 48), Color32::from_rgb(96, 103, 118), Some(Color32::from_rgb(52, 56, 66)))
            } else if hovered {
                (Color32::from_rgb(153, 27, 27), Color32::WHITE, Some(Color32::from_rgb(248, 113, 113)))
            } else {
                (Color32::from_rgb(185, 28, 28), Color32::WHITE, Some(Color32::from_rgb(220, 38, 38)))
            }
        }
        BtnKind::Secondary => {
            if !enabled {
                (Color32::from_rgb(34, 36, 42), Color32::from_rgb(96, 102, 118), Some(Color32::from_rgb(48, 52, 62)))
            } else if hovered {
                (TILE_HOVER, TEXT, Some(ACCENT))
            } else {
                (TILE, TEXT, Some(TILE_BORDER))
            }
        }
    };
    p.rect_filled(rect, cr(6), bg);
    if let Some(sc) = stroke {
        p.rect_stroke(rect, cr(6), Stroke::new(1.0_f32, sc), StrokeKind::Inside);
    }
    let g = p.layout_no_wrap(text.to_string(), f_bold(13.0), fg);
    p.galley(rect.center() - g.size() * 0.5, g, fg);
}

/// 在普通布局中放置一个瓦片按钮
fn button(ui: &mut egui::Ui, text: &str, kind: BtnKind, enabled: bool) -> egui::Response {
    let g = ui.painter().layout_no_wrap(text.to_string(), f_bold(13.0), Color32::WHITE);
    let w = (g.size().x + 30.0).max(72.0).ceil();
    let h = 32.0;
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), sense);
    let resp = if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
    paint_button(ui.painter(), rect, text, kind, enabled, enabled && resp.hovered());
    resp
}

/// 区块标题（左侧蓝色竖条 + 粗体标题 + 可选提示）
fn paint_title(p: &egui::Painter, rect: egui::Rect, title: &str, hint: Option<&str>) {
    p.rect_filled(egui::Rect::from_min_size(rect.left_center() + egui::vec2(0.0, -8.0), egui::vec2(3.5, 16.0)), cr(2), ACCENT);
    let tg = p.layout_no_wrap(title.to_string(), f_bold(15.0), TEXT);
    p.galley(egui::pos2(rect.left() + 11.0, rect.center().y - tg.size().y * 0.5), tg.clone(), TEXT);
    if let Some(h) = hint {
        let hg = p.layout_no_wrap(h.to_string(), font(11.8), MUTED);
        let hx = rect.left() + 11.0 + tg.size().x + 12.0;
        p.galley(egui::pos2(hx, rect.center().y - hg.size().y * 0.5), hg.clone(), MUTED);
    }
}

fn title_block(ui: &mut egui::Ui, title: &str, hint: Option<&str>) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 24.0), Sense::hover());
    let p = ui.painter_at(rect);
    paint_title(&p, rect, title, hint);
}

/// 标题行 + 右侧按钮组（从右向左排），返回每个按钮是否被点击
fn title_buttons_row(ui: &mut egui::Ui, title: &str, hint: Option<&str>, btns: &[(&str, BtnKind, bool)]) -> Vec<bool> {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 34.0), Sense::hover());
    let p = ui.painter_at(rect);
    paint_title(&p, rect, title, hint);
    let mut out = vec![false; btns.len()];
    let mut x = rect.right();
    for (i, (text, kind, enabled)) in btns.iter().enumerate().rev() {
        let g = p.layout_no_wrap(text.to_string(), f_bold(13.0), Color32::WHITE);
        let bw = (g.size().x + 30.0).max(72.0).ceil();
        let bh = 32.0;
        let brect = egui::Rect::from_min_size(egui::pos2(x - bw, rect.center().y - bh * 0.5), egui::vec2(bw, bh));
        let bid = egui::Id::new(("qzm_title_btn", title, i));
        let resp = ui.interact(brect, bid, if *enabled { Sense::click() } else { Sense::hover() });
        let resp = if *enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
        paint_button(&p, brect, text, *kind, *enabled, *enabled && resp.hovered());
        out[i] = *enabled && resp.clicked();
        x -= bw + 8.0;
    }
    out
}

/// 自绘复选框（深色）
fn checkbox_at(p: &egui::Painter, center: egui::Pos2, size: f32, checked: bool, enabled: bool) {
    let r = egui::Rect::from_center_size(center, egui::vec2(size, size));
    if checked {
        p.rect_filled(r, cr(4), if enabled { ACCENT_DARK } else { Color32::from_rgb(64, 72, 88) });
        let pts = vec![
            egui::pos2(r.left() + size * 0.24, r.top() + size * 0.52),
            egui::pos2(r.left() + size * 0.43, r.top() + size * 0.71),
            egui::pos2(r.left() + size * 0.77, r.top() + size * 0.30),
        ];
        p.add(egui::Shape::line(pts, Stroke::new(2.0_f32, Color32::WHITE)));
    } else {
        p.rect_filled(r, cr(4), Color32::from_rgb(28, 30, 35));
        let bc = if enabled { Color32::from_rgb(98, 106, 122) } else { Color32::from_rgb(54, 58, 68) };
        p.rect_stroke(r, cr(4), Stroke::new(1.5_f32, bc), StrokeKind::Inside);
    }
}

/// 右对齐胶囊标签，返回其左边界 x
fn chip_right(p: &egui::Painter, right_center: egui::Pos2, text: &str, bg: Color32, fg: Color32) -> f32 {
    let g = p.layout_no_wrap(text.to_string(), font(11.0), fg);
    let w = g.size().x + 14.0;
    let h = 18.0;
    let rect = egui::Rect::from_min_max(
        egui::pos2(right_center.x - w, right_center.y - h * 0.5),
        egui::pos2(right_center.x, right_center.y + h * 0.5),
    );
    p.rect_filled(rect, cr(4), bg);
    p.galley(egui::pos2(rect.left() + 7.0, rect.center().y - g.size().y * 0.5), g.clone(), fg);
    rect.left()
}

fn trunc_chars(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

// ================================================================== 截图辅助

fn save_png(img: &egui::ColorImage, path: &Path) -> Result<(), String> {
    let (w, h) = (img.size[0] as u32, img.size[1] as u32);
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    let mut buf: Vec<u8> = Vec::with_capacity((w * h * 4) as usize);
    for px in &img.pixels {
        let a = px.to_array();
        buf.extend_from_slice(&a);
    }
    writer.write_image_data(&buf).map_err(|e| e.to_string())?;
    Ok(())
}

fn append_log(dir: &Path, line: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("shot.log")) {
        let _ = f.write_all(line.as_bytes());
    }
}
fn push_hist(v: &mut Vec<f32>, x: f32) {
    v.push(x);
    if v.len() > HIST {
        v.remove(0);
    }
}

/// 折线图（带网格 + 浅色面积填充）
fn spark(p: &egui::Painter, rect: egui::Rect, data: &[f32], max: f32, col: Color32) {
    let grid = Stroke::new(1.0_f32, Color32::from_rgb(46, 50, 60));
    for k in 1..4 {
        let y = rect.top() + rect.height() * k as f32 / 4.0;
        p.line_segment([egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)], grid);
    }
    if data.len() < 2 {
        return;
    }
    let n = data.len();
    let mx = max.max(1.0);
    let dx = rect.width() / (HIST - 1) as f32;
    let mut pts: Vec<egui::Pos2> = Vec::with_capacity(n);
    for (i, &v) in data.iter().enumerate() {
        let x = rect.right() - dx * (n - 1 - i) as f32;
        let y = rect.bottom() - (v / mx).clamp(0.0, 1.0) * rect.height();
        pts.push(egui::pos2(x, y));
    }
    for w in pts.windows(2) {
        let poly = vec![w[0], w[1], egui::pos2(w[1].x, rect.bottom()), egui::pos2(w[0].x, rect.bottom())];
        p.add(egui::Shape::convex_polygon(poly, col.gamma_multiply(0.16), Stroke::NONE));
    }
    p.add(egui::Shape::line(pts, Stroke::new(1.8_f32, col)));
}
/// 迷你趋势图（按自身最小/最大缩放，用于增长趋势）
fn spark_line(p: &egui::Painter, rect: egui::Rect, data: &[f32], col: Color32) {
    p.rect_filled(rect, cr(3), Color32::from_rgb(25, 27, 32));
    if data.len() < 2 {
        return;
    }
    let mn = data.iter().cloned().fold(f32::INFINITY, f32::min);
    let mx = data.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    let range = (mx - mn).max((mx.abs() * 0.02).max(1.0));
    let flat = (mx - mn) < 0.0015;
    let inner = rect.shrink2(egui::vec2(3.0, 3.0));
    let n = data.len();
    let dx = inner.width() / (n - 1) as f32;
    let mut pts: Vec<egui::Pos2> = Vec::with_capacity(n);
    for (i, &v) in data.iter().enumerate() {
        let x = inner.left() + dx * i as f32;
        let y = if flat { inner.center().y } else { inner.bottom() - ((v - mn) / range * 0.86 + 0.07) * inner.height() };
        pts.push(egui::pos2(x, y));
    }
    for w in pts.windows(2) {
        let poly = vec![w[0], w[1], egui::pos2(w[1].x, inner.bottom()), egui::pos2(w[0].x, inner.bottom())];
        p.add(egui::Shape::convex_polygon(poly, col.gamma_multiply(0.16), Stroke::NONE));
    }
    p.add(egui::Shape::line(pts, Stroke::new(1.6_f32, col)));
}

/// 大文件扫描条件文案（idle_days >= 60 表示只算 2 个月未使用的）
fn big_cond_text(idle_days: u64) -> String {
    if idle_days >= 60 {
        "≥10MB 且 2 个月未使用".to_string()
    } else {
        "≥10MB".to_string()
    }
}
