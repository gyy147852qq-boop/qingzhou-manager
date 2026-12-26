#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod sys;
mod tm;
mod ui;

use eframe::egui;

fn load_font(candidates: &str) -> Option<Vec<u8>> {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    for f in candidates.split('|') {
        let p = format!("{}\\Fonts\\{}", root, f);
        if let Ok(b) = std::fs::read(&p) {
            if !b.is_empty() {
                return Some(b);
            }
        }
    }
    None
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(b) = load_font("msyh.ttc|Deng.ttf|simhei.ttf|simsun.ttc") {
        fonts.font_data.insert("zh".to_string(), std::sync::Arc::new(egui::FontData::from_owned(b)));
        if let Some(fam) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            fam.insert(0, "zh".to_string());
        }
        if let Some(fam) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
            fam.insert(0, "zh".to_string());
        }
        // 粗体字族（界面标题 / 数值 / 按钮使用）
        let bold = load_font("msyhbd.ttc|msyh.ttc|simhei.ttf").or_else(|| load_font("msyh.ttc|Deng.ttf|simhei.ttf|simsun.ttc"));
        if let Some(bb) = bold {
            fonts.font_data.insert("zhb".to_string(), std::sync::Arc::new(egui::FontData::from_owned(bb)));
            fonts.families.insert(egui::FontFamily::Name("bold".into()), vec!["zhb".to_string(), "zh".to_string()]);
        }
    }
    ctx.set_fonts(fonts);
}

fn setup_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    let mut v = egui::Visuals::dark();
    v.panel_fill = egui::Color32::from_rgb(24, 25, 28);
    v.window_fill = egui::Color32::from_rgb(33, 35, 40);
    v.faint_bg_color = egui::Color32::from_rgb(38, 41, 47);
    v.extreme_bg_color = egui::Color32::from_rgb(24, 26, 30);
    v.window_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(74, 80, 94));
    v.window_shadow = egui::epaint::Shadow { offset: [0, 10], blur: 30, spread: 0, color: egui::Color32::from_black_alpha(110) };
    v.selection.bg_fill = egui::Color32::from_rgb(37, 99, 235);
    v.selection.stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
    // 原生控件（ComboBox / 滚动条 / 弹窗标题）与深色工具箱统一
    {
        use eframe::egui::{Color32, CornerRadius, Stroke};
        let border = Stroke::new(1.0_f32, Color32::from_rgb(74, 80, 94));
        let fg = Stroke::new(1.0_f32, Color32::from_rgb(232, 235, 242));
        let wv = &mut v.widgets;
        wv.inactive.weak_bg_fill = Color32::from_rgb(50, 54, 62);
        wv.inactive.bg_fill = Color32::from_rgb(50, 54, 62);
        wv.inactive.bg_stroke = border;
        wv.inactive.fg_stroke = fg;
        wv.inactive.corner_radius = CornerRadius::same(6);
        wv.inactive.expansion = 0.0;
        wv.hovered.weak_bg_fill = Color32::from_rgb(62, 68, 80);
        wv.hovered.bg_fill = Color32::from_rgb(62, 68, 80);
        wv.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(59, 130, 246));
        wv.hovered.fg_stroke = fg;
        wv.hovered.corner_radius = CornerRadius::same(6);
        wv.hovered.expansion = 0.0;
        wv.active.weak_bg_fill = Color32::from_rgb(37, 99, 235);
        wv.active.bg_fill = Color32::from_rgb(37, 99, 235);
        wv.active.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(96, 165, 250));
        wv.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
        wv.active.corner_radius = CornerRadius::same(6);
        wv.active.expansion = 0.0;
        wv.noninteractive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(56, 61, 72));
        wv.noninteractive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(232, 235, 242));
        wv.noninteractive.bg_fill = Color32::from_rgb(33, 35, 40);
        wv.noninteractive.weak_bg_fill = Color32::from_rgb(33, 35, 40);
        wv.noninteractive.corner_radius = CornerRadius::same(6);
        wv.open.bg_fill = Color32::from_rgb(42, 45, 52);
    }
    style.visuals = v;
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    style.spacing.combo_width = 84.0;
    style.spacing.scroll = egui::style::ScrollStyle::thin();
    ctx.set_style(style);
}
fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mut shot_dir: Option<std::path::PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--shot" && i + 1 < args.len() {
            shot_dir = Some(std::path::PathBuf::from(&args[i + 1]));
            i += 2;
        } else {
            i += 1;
        }
    }
    // 命令行模式：--junk-clean [日志路径]  复用与界面「清理选中项」完全相同的扫描/清理后端
    if args.iter().any(|a| a == "--junk-clean") {
        let log = args.iter().position(|a| a == "--junk-clean").and_then(|i| args.get(i + 1)).cloned().unwrap_or_default();
        let mut out = String::new();
        let admin = sys::is_admin();
        out.push_str(&format!("admin={} time={}\n", admin, chrono::Local::now().format("%Y-%m-%d %H:%M:%S")));
        let defs = sys::junk_defs();
        let mut total = 0u64;
        for d in &defs {
            let before = sys::def_size(d);
            out.push_str(&format!("SCAN {} | {} | {} | need_admin={} recycle={}\n", d.id, d.name, sys::fmt_size(before as f64), d.admin, d.recycle));
            if d.recycle || (d.admin && !admin) || before == 0 {
                continue;
            }
            let freed = sys::clear_def(d);
            let after = sys::def_size(d);
            total = total.saturating_add(freed);
            out.push_str(&format!("CLEAN {} | freed {} | remain {}\n", d.id, sys::fmt_size(freed as f64), sys::fmt_size(after as f64)));
        }
        out.push_str(&format!("TOTAL freed {}\n", sys::fmt_size(total as f64)));
        if !log.is_empty() {
            let _ = std::fs::write(&log, out.as_bytes());
        }
        return Ok(());
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1140.0, 720.0])
            .with_resizable(false)
            .with_title("轻舟电脑管家"),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "轻舟电脑管家",
        options,
        Box::new(move |cc| {
            setup_fonts(&cc.egui_ctx);
            setup_style(&cc.egui_ctx);
            Ok(Box::new(ui::App::new(cc.egui_ctx.clone(), shot_dir)))
        }),
    )
}