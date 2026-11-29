//! The desktop UI: search box, live result list, status bar and settings.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Key, Label, Layout,
    Margin, Modifiers, RichText, ScrollArea, Sense, TextEdit, TextStyle, UiBuilder, Vec2,
};

use fs_clean::{self as clean, CleanReport, Safety, ScanOptions, delete::DeleteMode};
use fs_core::index::IndexSource;
use fs_platform as platform;
use fs_core::query::{self, Kind, PinyinMode, SearchOutcome};
use fs_service::service::{self, IndexStore, Phase};
use fs_core::store::{self, Config};
use fs_util as util;

const BG: Color32 = Color32::from_rgb(0x1e, 0x1e, 0x1e);
const PANEL: Color32 = Color32::from_rgb(0x28, 0x28, 0x28);
const EDIT_BG: Color32 = Color32::from_rgb(0x33, 0x33, 0x33);
const TEXT: Color32 = Color32::from_rgb(0xe6, 0xe6, 0xe6);
const DIM: Color32 = Color32::from_rgb(0x9a, 0x9a, 0x9a);
const DIM2: Color32 = Color32::from_rgb(0x77, 0x77, 0x77);
const ACCENT: Color32 = Color32::from_rgb(0x60, 0xcd, 0xff);
const SELECTED: Color32 = Color32::from_rgb(0x0d, 0x4a, 0x6e);
const HOVER: Color32 = Color32::from_rgb(0x36, 0x36, 0x36);
const DIR_COLOR: Color32 = Color32::from_rgb(0xff, 0xc8, 0x6b);
const FILE_COLOR: Color32 = Color32::from_rgb(0x5c, 0x9e, 0xd8);
const GREEN: Color32 = Color32::from_rgb(0x6c, 0xcb, 0x5f);
const AMBER: Color32 = Color32::from_rgb(0xff, 0xc8, 0x3c);
const RED: Color32 = Color32::from_rgb(0xff, 0x6b, 0x6b);

const ROW_HEIGHT: f32 = 28.0;

pub fn run() -> eframe::Result {
    let config = Config::load();
    let store = Arc::new(IndexStore::new(config.clone()));

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("文件搜索")
        .with_inner_size([1000.0, 700.0])
        .with_min_inner_size([660.0, 420.0])
        .with_icon(Arc::new(make_icon()));
    if let Some([w, h]) = config.window_size
        && w >= 660.0
        && h >= 420.0
    {
        viewport = viewport.with_inner_size([w, h]);
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "文件搜索",
        options,
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx);
            apply_theme(&cc.egui_ctx);
            service::scan::start(store.clone(), repaint_for(&cc.egui_ctx));
            Ok(Box::new(SearchApp::new(store)))
        }),
    )
}

/// 编排层不依赖 GUI 框架：把 egui Context 包装成通用 repaint 回调。
fn repaint_for(ctx: &egui::Context) -> service::RepaintFn {
    let ctx = ctx.clone();
    Some(Arc::new(move || ctx.request_repaint()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Search,
    Clean,
}

#[derive(Default)]
struct CleanState {
    report: Option<CleanReport>,
    rx: Option<Receiver<Result<CleanReport, String>>>,
    delete_rx: Option<Receiver<clean::delete::DeleteOutcome>>,
    scanning: bool,
    deleting: bool,
    selected: HashSet<String>,
    include_review: bool,
    confirm: bool,
    message: Option<String>,
}

#[derive(Clone, Copy)]
enum Action {
    Open(usize),
    Reveal(usize),
    Copy(usize),
}

struct SearchApp {
    store: Arc<IndexStore>,
    tab: Tab,
    clean: CleanState,
    query_text: String,
    outcome: SearchOutcome,
    searched_for: String,
    searched_kind: Kind,
    searched_fuzzy: bool,
    searched_pinyin: PinyinMode,
    last_generation: u64,
    kind_filter: Kind,
    fuzzy: bool,
    limit: usize,
    selected: usize,
    scroll_to_selected: bool,
    focus_search: bool,
    show_settings: bool,
    settings_roots: String,
    settings_excludes: String,
    settings_skip_system: bool,
    settings_limit: usize,
    settings_use_mft: bool,
    use_mft: bool,
    elevated: bool,
    toast: Option<(String, Instant)>,
    config: Config,
    last_size_save: Instant,
}

impl SearchApp {
    fn new(store: Arc<IndexStore>) -> Self {
        let config = store.config_snapshot();
        Self {
            settings_roots: config.roots.join("\n"),
            settings_excludes: config.excludes.join("\n"),
            settings_skip_system: config.skip_system_dirs,
            settings_limit: config.limit,
            settings_use_mft: config.use_mft,
            use_mft: config.use_mft,
            elevated: platform::is_elevated(),
            limit: config.limit,
            fuzzy: config.fuzzy,
            store,
            tab: Tab::Search,
            clean: CleanState::default(),
            config,
            query_text: String::new(),
            outcome: SearchOutcome::default(),
            searched_for: String::new(),
            searched_kind: Kind::Any,
            searched_fuzzy: false,
            searched_pinyin: PinyinMode::Off,
            last_generation: 0,
            kind_filter: Kind::Any,
            selected: 0,
            scroll_to_selected: false,
            focus_search: true,
            show_settings: false,
            toast: None,
            last_size_save: Instant::now(),
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let mut delta = 0i64;
        let mut open = false;
        let mut reveal = false;
        ctx.input_mut(|i| {
            if !self.show_settings {
                if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                    delta += 1;
                }
                if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                    delta -= 1;
                }
                if i.consume_key(Modifiers::NONE, Key::PageDown) {
                    delta += 10;
                }
                if i.consume_key(Modifiers::NONE, Key::PageUp) {
                    delta -= 10;
                }
                if i.consume_key(Modifiers::NONE, Key::Enter) {
                    open = true;
                }
                if i.consume_key(Modifiers::COMMAND, Key::Enter) {
                    reveal = true;
                }
            }
            if i.consume_key(Modifiers::COMMAND, Key::F) {
                self.focus_search = true;
            }
            if i.consume_key(Modifiers::NONE, Key::Escape) {
                if self.show_settings {
                    self.show_settings = false;
                } else if !self.query_text.is_empty() {
                    self.query_text.clear();
                    self.focus_search = true;
                }
            }
        });

        let len = self.outcome.hits.len();
        if delta != 0 && len > 0 {
            let next = (self.selected as i64 + delta).clamp(0, len as i64 - 1) as usize;
            if next != self.selected {
                self.selected = next;
                self.scroll_to_selected = true;
            }
        }
        if open {
            self.perform(Action::Open(self.selected));
        }
        if reveal {
            self.perform(Action::Reveal(self.selected));
        }
    }

    fn maybe_search(&mut self) {
        let generation = self.store.generation.load(Ordering::Relaxed);
        let changed = generation != self.last_generation
            || self.query_text != self.searched_for
            || self.kind_filter != self.searched_kind
            || self.fuzzy != self.searched_fuzzy;
        if !changed {
            return;
        }
        self.last_generation = generation;
        self.searched_for.clone_from(&self.query_text);
        self.searched_kind = self.kind_filter;
        self.searched_fuzzy = self.fuzzy;

        let mut q = query::parse(&self.query_text, self.fuzzy);
        self.searched_pinyin = q.pinyin_mode;
        if self.kind_filter != Kind::Any {
            q.kind = self.kind_filter;
        }
        q.limit = self.limit;
        self.outcome = self.store.search(&q);
        self.selected = self.selected.min(self.outcome.hits.len().saturating_sub(1));
        self.scroll_to_selected = false;
    }

    fn perform(&mut self, action: Action) {
        let Some(hit) = self.outcome.hits.get(match action {
            Action::Open(i) | Action::Reveal(i) | Action::Copy(i) => i,
        }) else {
            return;
        };
        let path = hit.path.clone();
        let is_dir = hit.is_dir;
        let result = match action {
            Action::Open(_) => platform::open_path(&path),
            Action::Reveal(_) => platform::reveal_in_explorer(&path),
            Action::Copy(_) => {
                // Clipboard work is done by the caller with the egui context.
                return;
            }
        };
        if let Err(err) = result {
            let _ = is_dir;
            self.toast = Some((format!("无法打开: {err}"), Instant::now()));
        }
    }

    fn top_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("search_bar")
            .frame(
                Frame::NONE
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(14, 10)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.tab, Tab::Search, RichText::new("搜索").size(13.0));
                    ui.selectable_value(&mut self.tab, Tab::Clean, RichText::new("磁盘清理").size(13.0));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("只统计，不自动删除")
                                .color(DIM2)
                                .size(11.0),
                        );
                    });
                });
                ui.add_space(6.0);
                if self.tab == Tab::Clean {
                    self.clean_toolbar(ui);
                    return;
                }
                ui.horizontal(|ui| {
                    let button_w = 72.0;
                    let edit_w = (ui.available_width() - button_w - 12.0).max(120.0);
                    Frame::NONE
                        .fill(EDIT_BG)
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(12, 7))
                        .show(ui, |ui| {
                            let hint = "搜索文件…  例: report ext:pdf · size:>10mb · in:D:\\work";
                            let edit = TextEdit::singleline(&mut self.query_text)
                                .hint_text(RichText::new(hint).color(DIM2))
                                .font(FontId::proportional(18.0))
                                .text_color(TEXT)
                                .frame(Frame::NONE)
                                .margin(Margin::ZERO)
                                .desired_width(edit_w - 30.0);
                            let resp = ui.add(edit);
                            if self.focus_search {
                                resp.request_focus();
                                self.focus_search = false;
                            }
                        });
                    if ui
                        .add_sized(
                            [button_w, 30.0],
                            egui::Button::new(RichText::new("设置").color(TEXT)),
                        )
                        .clicked()
                    {
                        self.open_settings();
                    }
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.kind_filter, Kind::Any, "全部");
                    ui.selectable_value(&mut self.kind_filter, Kind::File, "文件");
                    ui.selectable_value(&mut self.kind_filter, Kind::Dir, "文件夹");
                    ui.separator();
                    if ui
                        .checkbox(&mut self.fuzzy, RichText::new("模糊匹配").color(DIM))
                        .changed()
                    {
                        self.config.fuzzy = self.fuzzy;
                        let _ = self.config.save();
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let busy = self.store.is_busy();
                        let button = egui::Button::new(RichText::new("重建索引").color(TEXT));
                        if ui.add_enabled(!busy, button).clicked() {
                            self.store.rebuild(repaint_for(ui.ctx()));
                            self.toast = Some(("正在重建索引…".into(), Instant::now()));
                        }
                        if busy {
                            ui.spinner();
                        }
                    });
                });

                if self.use_mft && !self.elevated {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(
                                "当前为普通权限，使用目录遍历索引；以管理员身份重启可启用 NTFS MFT 秒级索引。",
                            )
                            .color(AMBER)
                            .size(12.0),
                        );
                        if ui
                            .button(RichText::new("以管理员身份重启").size(12.0))
                            .clicked()
                        {
                            match platform::relaunch_elevated() {
                                Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                                Err(err) => {
                                    self.toast =
                                        Some((format!("提权失败: {err}"), Instant::now()));
                                }
                            }
                        }
                    });
                }
            });
    }

    fn open_settings(&mut self) {
        self.settings_roots = self.config.roots.join("\n");
        self.settings_excludes = self.config.excludes.join("\n");
        self.settings_skip_system = self.config.skip_system_dirs;
        self.settings_limit = self.config.limit;
        self.settings_use_mft = self.config.use_mft;
        self.show_settings = true;
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::right("settings")
            .default_size(330.0)
            .min_size(280.0)
            .frame(
                Frame::NONE
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(14, 12)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading(RichText::new("设置").color(TEXT));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("关闭").clicked() {
                            self.show_settings = false;
                        }
                    });
                });
                ui.add_space(8.0);
                ui.label(RichText::new("索引目录（每行一个）").color(DIM));
                ui.add(
                    TextEdit::multiline(&mut self.settings_roots)
                        .font(FontId::monospace(13.0))
                        .text_color(TEXT)
                        .desired_rows(5)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(6.0);
                ui.label(RichText::new("排除目录（前缀匹配，每行一个）").color(DIM));
                ui.add(
                    TextEdit::multiline(&mut self.settings_excludes)
                        .font(FontId::monospace(13.0))
                        .text_color(TEXT)
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(8.0);
                ui.checkbox(
                    &mut self.settings_skip_system,
                    RichText::new("跳过系统缓存目录 (WinSxS / servicing / Installer)").color(DIM),
                );
                let mft_label = if self.elevated {
                    RichText::new("使用 NTFS MFT 快速索引（全盘约 1–2 秒）").color(DIM)
                } else {
                    RichText::new("使用 NTFS MFT 快速索引（需管理员权限）").color(DIM2)
                };
                if ui.checkbox(&mut self.settings_use_mft, mft_label).changed()
                    && self.settings_use_mft
                    && !self.elevated
                {
                    self.toast = Some((
                        "MFT 索引需要管理员权限：保存后请用「以管理员身份重启」".into(),
                        Instant::now(),
                    ));
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new("最大结果数").color(DIM));
                    ui.add(egui::DragValue::new(&mut self.settings_limit).range(50..=5000));
                });
                ui.add_space(10.0);
                if ui
                    .add_sized(
                        [ui.available_width(), 32.0],
                        egui::Button::new(RichText::new("保存并重建索引").color(Color32::BLACK))
                            .fill(ACCENT),
                    )
                    .clicked()
                {
                    self.save_settings(ui.ctx());
                }
                ui.add_space(12.0);
                ui.separator();
                ui.label(RichText::new("索引缓存").color(DIM2).small());
                ui.label(
                    RichText::new(store::cache_index_path().display().to_string())
                        .color(DIM2)
                        .small(),
                );
                ui.label(RichText::new("配置文件").color(DIM2).small());
                ui.label(
                    RichText::new(store::config_path().display().to_string())
                        .color(DIM2)
                        .small(),
                );
            });
    }

    fn save_settings(&mut self, ctx: &egui::Context) {
        let roots: Vec<String> = self
            .settings_roots
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.replace('/', "\\"))
            .collect();
        if roots.is_empty() {
            self.toast = Some(("至少需要一个索引目录".into(), Instant::now()));
            return;
        }
        let excludes: Vec<String> = self
            .settings_excludes
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.replace('/', "\\"))
            .collect();
        let mut config = self.store.config_snapshot();
        config.roots = roots;
        config.excludes = excludes;
        config.skip_system_dirs = self.settings_skip_system;
        config.limit = self.settings_limit.clamp(50, 5000);
        config.fuzzy = self.fuzzy;
        config.use_mft = self.settings_use_mft;
        self.use_mft = self.settings_use_mft;
        *self.store.config.write() = config.clone();
        self.limit = config.limit;
        self.config = config.clone();
        if let Err(err) = config.save() {
            self.toast = Some((format!("配置保存失败: {err}"), Instant::now()));
        }
        self.store.rebuild(repaint_for(&ctx));
        self.show_settings = false;
        self.toast = Some(("已开始重建索引".into(), Instant::now()));
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let stats = self.store.stats.read().clone();
        let status = self.store.status.read().clone();

        egui::Panel::bottom("status_bar")
            .frame(
                Frame::NONE
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(14, 6)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let (dot, color, text) = match status.phase {
                        Phase::Loading => ("●", AMBER, "正在加载索引缓存…".to_string()),
                        Phase::Scanning => (
                            "●",
                            AMBER,
                            format!(
                                "扫描中 {} 项 · {}",
                                util::thousands(status.scanned),
                                util::human_duration(status.elapsed)
                            ),
                        ),
                        Phase::Error => (
                            "●",
                            RED,
                            status.error.clone().unwrap_or_else(|| "错误".into()),
                        ),
                        Phase::Ready | Phase::Idle => (
                            "●",
                            if stats.watching { GREEN } else { AMBER },
                            format!(
                                "已索引 {} 项 · {} 个目录 · {} · {}",
                                util::thousands(stats.entries),
                                util::thousands(stats.dirs),
                                if stats.watching {
                                    "实时监听"
                                } else {
                                    "未监听"
                                },
                                match stats.source {
                                    IndexSource::Mft => "MFT",
                                    IndexSource::Walker => "遍历",
                                    IndexSource::Mixed => "混合",
                                }
                            ),
                        ),
                    };
                    ui.label(RichText::new(dot).color(color).size(11.0));
                    let status_label = ui.label(RichText::new(text).color(DIM).size(12.0));
                    if !status.message.is_empty() {
                        status_label
                            .on_hover_text(RichText::new(&status.message).color(TEXT).size(12.0));
                    }
                    if status.message.contains("回退") {
                        ui.label(RichText::new("MFT 回退").color(AMBER).size(11.0))
                            .on_hover_text(RichText::new(&status.message).color(TEXT).size(12.0));
                    }
                    if let Some(msg) = &status.error
                        && status.phase == Phase::Error
                    {
                        ui.label(RichText::new(msg).color(RED).size(12.0));
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        match self.searched_pinyin {
                            PinyinMode::Off => {}
                            PinyinMode::Auto => {
                                ui.label(RichText::new("拼音").color(AMBER).size(11.0))
                                    .on_hover_text(RichText::new(
                                        "纯字母词自动尝试拼音首字母匹配（如 jdzj → 季度总结）\npy: 前缀可强制仅按拼音匹配",
                                    )
                                    .color(TEXT)
                                    .size(12.0));
                                ui.separator();
                            }
                            PinyinMode::Forced => {
                                ui.label(RichText::new("拼音").color(GREEN).size(11.0))
                                    .on_hover_text(RichText::new(
                                        "py: 前缀生效：仅按拼音首字母匹配文件名，不匹配原名",
                                    )
                                    .color(TEXT)
                                    .size(12.0));
                                ui.separator();
                            }
                        }
                        ui.label(
                            RichText::new(format!(
                                "结果 {} · 搜索 {}",
                                util::thousands(self.outcome.hits.len()),
                                util::human_duration(self.outcome.elapsed)
                            ))
                            .color(DIM)
                            .size(12.0),
                        );
                        ui.separator();
                        ui.label(
                            RichText::new(format!(
                                "内存 {}",
                                util::human_size(stats.memory_bytes as u64)
                            ))
                            .color(DIM2)
                            .size(12.0),
                        );
                        if let Some(t) = stats.built_at {
                            let secs = t
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs() as u32)
                                .unwrap_or(0);
                            ui.label(
                                RichText::new(format!("更新 {}", util::format_unix_time(secs)))
                                    .color(DIM2)
                                    .size(12.0),
                            );
                        }
                    });
                });
            });
    }

    fn empty_hint(&self, ui: &mut egui::Ui, title: &str, subtitle: &str) {
        ui.add_space(ui.available_height() * 0.28);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(title).size(18.0).color(DIM));
            ui.add_space(6.0);
            ui.label(RichText::new(subtitle).size(13.0).color(DIM2));
        });
    }

    fn results(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(BG).inner_margin(Margin::symmetric(6, 6)))
            .show(ui, |ui| {
                if self.query_text.trim().is_empty() {
                    let phase = self.store.status.read().phase;
                    if phase == Phase::Scanning || phase == Phase::Loading {
                        let status = self.store.status.read().clone();
                        self.empty_hint(
                            ui,
                            "正在扫描磁盘…",
                            &format!(
                                "已发现 {} 项，稍后即可搜索",
                                util::thousands(status.scanned)
                            ),
                        );
                    } else {
                        self.empty_hint(
                            ui,
                            "输入关键词开始搜索",
                            "支持 ext:rs · size:>10mb · in:D:\\code · *.log · !排除 · type:dir",
                        );
                    }
                    return;
                }

                if self.outcome.hits.is_empty() {
                    let scanning = matches!(
                        self.store.status.read().phase,
                        Phase::Scanning | Phase::Loading
                    );
                    self.empty_hint(
                        ui,
                        "没有匹配的结果",
                        if scanning {
                            "索引仍在构建中，完成后会自动刷新结果"
                        } else {
                            "试试更短的关键词，或开启模糊匹配"
                        },
                    );
                    return;
                }

                let total = self.outcome.total;
                let shown = self.outcome.hits.len();
                ui.horizontal(|ui| {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(if total > shown {
                            format!(
                                "找到 {} 个结果（显示前 {}）",
                                util::thousands(total),
                                util::thousands(shown)
                            )
                        } else {
                            format!("找到 {} 个结果", util::thousands(total))
                        })
                        .color(DIM2)
                        .size(12.0),
                    );
                });
                ui.add_space(2.0);

                let mut action: Option<Action> = None;
                let total_rows = self.outcome.hits.len();
                let selected = self.selected;
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show_rows(ui, ROW_HEIGHT, total_rows, |ui, range| {
                        for i in range {
                            let Some(hit) = self.outcome.hits.get(i) else {
                                continue;
                            };
                            let (rect, resp) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), ROW_HEIGHT),
                                Sense::click(),
                            );
                            let is_selected = i == selected;
                            if is_selected {
                                ui.painter().rect_filled(
                                    rect.shrink2(Vec2::new(2.0, 1.0)),
                                    CornerRadius::same(4),
                                    SELECTED,
                                );
                            } else if resp.hovered() {
                                ui.painter().rect_filled(
                                    rect.shrink2(Vec2::new(2.0, 1.0)),
                                    CornerRadius::same(4),
                                    HOVER,
                                );
                            }
                            if is_selected && self.scroll_to_selected {
                                ui.scroll_to_rect(rect, Some(Align::Center));
                                self.scroll_to_selected = false;
                            }

                            let inner = ui.new_child(
                                UiBuilder::new()
                                    .max_rect(rect.shrink2(Vec2::new(12.0, 2.0)))
                                    .layout(Layout::left_to_right(Align::Center)),
                            );
                            let mut inner = inner;
                            inner.spacing_mut().item_spacing.x = 8.0;
                            inner.label(
                                RichText::new(if hit.is_dir { "▸" } else { "•" })
                                    .color(if hit.is_dir { DIR_COLOR } else { FILE_COLOR })
                                    .size(15.0),
                            );
                            let avail = inner.available_width();
                            let name_w = (avail * 0.42).max(110.0);
                            inner.add_sized(
                                [name_w, ROW_HEIGHT - 6.0],
                                Label::new(RichText::new(&hit.name).size(14.0).color(TEXT))
                                    .truncate(),
                            );
                            inner.add_sized(
                                [inner.available_width().max(0.0), ROW_HEIGHT - 6.0],
                                Label::new(
                                    RichText::new(util::parent_of(&hit.path))
                                        .size(12.0)
                                        .color(DIM2),
                                )
                                .truncate(),
                            );

                            if resp.clicked() {
                                self.selected = i;
                            }
                            if resp.double_clicked() {
                                self.selected = i;
                                action = Some(Action::Open(i));
                            }
                            resp.context_menu(|ui| {
                                if ui.button("打开").clicked() {
                                    action = Some(Action::Open(i));
                                    ui.close();
                                }
                                if ui.button("打开所在文件夹").clicked() {
                                    action = Some(Action::Reveal(i));
                                    ui.close();
                                }
                                if ui.button("复制路径").clicked() {
                                    action = Some(Action::Copy(i));
                                    ui.close();
                                }
                            });
                            resp.on_hover_ui(|ui| {
                                ui.label(RichText::new(&hit.path).color(TEXT).size(13.0));
                                ui.label(
                                    RichText::new(format!(
                                        "{}  ·  {}",
                                        if hit.is_dir {
                                            "文件夹".to_string()
                                        } else {
                                            util::human_size(hit.size)
                                        },
                                        util::format_unix_time(hit.mtime)
                                    ))
                                    .color(DIM)
                                    .size(12.0),
                                );
                            });
                        }
                    });

                match action {
                    Some(Action::Open(i)) => {
                        if let Some(hit) = self.outcome.hits.get(i) {
                            let path = hit.path.clone();
                            if let Err(err) = platform::open_path(&path) {
                                self.toast = Some((format!("无法打开: {err}"), Instant::now()));
                            }
                        }
                    }
                    Some(Action::Reveal(i)) => {
                        if let Some(hit) = self.outcome.hits.get(i) {
                            let path = hit.path.clone();
                            if let Err(err) = platform::reveal_in_explorer(&path) {
                                self.toast = Some((format!("无法定位: {err}"), Instant::now()));
                            }
                        }
                    }
                    Some(Action::Copy(i)) => {
                        if let Some(hit) = self.outcome.hits.get(i) {
                            ui.ctx().copy_text(hit.path.clone());
                            self.toast = Some(("已复制路径".into(), Instant::now()));
                        }
                    }
                    None => {}
                }
            });
    }

    fn show_toast(&mut self, ctx: &egui::Context) {
        let Some((text, at)) = &self.toast else {
            return;
        };
        if at.elapsed() > Duration::from_secs(4) {
            self.toast = None;
            return;
        }
        egui::Area::new(egui::Id::unique("toast"))
            .anchor(Align2::CENTER_BOTTOM, [0.0, -44.0])
            .order(egui::Order::Tooltip)
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(Color32::from_rgb(0x3a, 0x3a, 0x3a))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.label(RichText::new(text).color(TEXT).size(13.0));
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    fn save_window_size(&mut self, ctx: &egui::Context) {
        if self.last_size_save.elapsed() < Duration::from_secs(3) {
            return;
        }
        let Some(rect) = ctx.input(|i| i.viewport().inner_rect) else {
            return;
        };
        let size = [rect.width(), rect.height()];
        if size[0] < 660.0 || size[1] < 420.0 {
            return;
        }
        let changed = self
            .config
            .window_size
            .map(|s| (s[0] - size[0]).abs() > 4.0 || (s[1] - size[1]).abs() > 4.0)
            .unwrap_or(true);
        if changed {
            self.config.window_size = Some(size);
            let _ = self.config.save();
            self.last_size_save = Instant::now();
        }
    }
}

impl SearchApp {
    fn clean_toolbar(&mut self, ui: &mut egui::Ui) {
        let report = self.clean.report.clone();
        ui.horizontal(|ui| {
            let label = if self.clean.scanning {
                "扫描中…"
            } else if report.is_some() {
                "重新扫描"
            } else {
                "开始扫描"
            };
            let button = egui::Button::new(RichText::new(label).color(Color32::BLACK))
                .fill(if self.clean.scanning { HOVER } else { ACCENT });
            if ui
                .add_enabled(!self.clean.scanning && !self.clean.deleting, button)
                .clicked()
            {
                self.start_clean_scan(ui.ctx());
            }
            if self.clean.scanning || self.clean.deleting {
                ui.spinner();
            }
            ui.separator();
            ui.checkbox(
                &mut self.clean.include_review,
                RichText::new("包括需确认项").color(DIM).size(12.0),
            );
            if report.is_some() {
                if ui.button(RichText::new("全选安全项").size(12.0)).clicked()
                    && let Some(report) = &report
                {
                    self.clean.selected = report
                        .junk
                        .iter()
                        .filter(|hit| hit.safety == Safety::Safe && hit.bytes > 0)
                        .map(|hit| hit.id.clone())
                        .collect();
                }
                if ui.button(RichText::new("全不选").size(12.0)).clicked() {
                    self.clean.selected.clear();
                }
            }

            ui.separator();
            let bytes = report
                .as_ref()
                .map(|report| self.selected_bytes(report))
                .unwrap_or(0);
            let count = self.clean.selected.len();
            ui.label(
                RichText::new(format!("已选 {} 项 · {}", count, util::human_size(bytes)))
                    .color(DIM)
                    .size(12.0),
            );
            let button =
                egui::Button::new(RichText::new("清理选中 → 回收站").color(Color32::BLACK))
                    .fill(ACCENT);
            if ui
                .add_enabled(
                    count > 0 && !self.clean.deleting && !self.clean.scanning,
                    button,
                )
                .clicked()
            {
                self.clean.confirm = true;
            }
        });
        if let Some(msg) = &self.clean.message {
            ui.add_space(4.0);
            ui.label(RichText::new(msg).color(GREEN).size(12.0));
        }
    }

    fn start_clean_scan(&mut self, ctx: &egui::Context) {
        let store = self.store.clone();
        let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".to_string());
        let root = if drive.ends_with('\\') {
            drive
        } else {
            format!("{drive}\\")
        };
        let opts = ScanOptions {
            roots: vec![std::path::PathBuf::from(root)],
            min_large: 500 * 1024 * 1024,
            top: 20,
            depth: 2,
            skip_junk: false,
        };
        let (tx, rx) = mpsc::channel();
        self.clean.rx = Some(rx);
        self.clean.scanning = true;
        self.clean.message = None;
        self.clean.report = None;
        self.clean.selected.clear();
        std::thread::spawn(move || {
            // Wait for the initial index build so software sizes are not measured
            // against an empty index.
            while store.is_busy() {
                std::thread::sleep(Duration::from_millis(250));
            }
            let result = store.read_index(|index| clean::scan(index, &opts));
            let _ = tx.send(Ok(result));
        });
        ctx.request_repaint_after(Duration::from_millis(150));
    }

    fn poll_clean(&mut self, ctx: &egui::Context) {
        let mut repaint = false;
        if let Some(rx) = &self.clean.rx {
            match rx.try_recv() {
                Ok(Ok(report)) => {
                    self.clean.selected = report
                        .junk
                        .iter()
                        .filter(|hit| hit.safety == Safety::Safe && hit.bytes > 0)
                        .map(|hit| hit.id.clone())
                        .collect();
                    self.clean.report = Some(report);
                    self.clean.scanning = false;
                    self.clean.rx = None;
                }
                Ok(Err(err)) => {
                    self.clean.message = Some(format!("扫描失败: {err}"));
                    self.clean.scanning = false;
                    self.clean.rx = None;
                }
                Err(TryRecvError::Empty) => repaint = true,
                Err(TryRecvError::Disconnected) => {
                    self.clean.scanning = false;
                    self.clean.rx = None;
                }
            }
        }
        if let Some(rx) = &self.clean.delete_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    let mut text = format!(
                        "清理完成：{} 个文件，释放 {}",
                        util::thousands(outcome.files as usize),
                        util::human_size(outcome.bytes)
                    );
                    if outcome.errors > 0 {
                        text.push_str(&format!("；{} 项失败（可能被占用）", outcome.errors));
                    }
                    if outcome.recycle_bin_emptied {
                        text.push_str("；回收站已清空");
                    } else {
                        text.push_str("；已移入回收站，清空回收站后空间才会释放");
                    }
                    self.clean.message = Some(text);
                    self.clean.deleting = false;
                    self.clean.delete_rx = None;
                    self.clean.report = None;
                    self.clean.selected.clear();
                }
                Err(TryRecvError::Empty) => repaint = true,
                Err(TryRecvError::Disconnected) => {
                    self.clean.deleting = false;
                    self.clean.delete_rx = None;
                }
            }
        }
        if repaint {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }

    fn selected_bytes(&self, report: &CleanReport) -> u64 {
        report
            .junk
            .iter()
            .filter(|hit| self.clean.selected.contains(&hit.id))
            .map(|hit| hit.bytes)
            .sum()
    }

    fn start_delete(&mut self, ctx: &egui::Context) {
        let Some(report) = self.clean.report.clone() else {
            return;
        };
        let ids: Vec<String> = self.clean.selected.iter().cloned().collect();
        let plan = clean::delete::plan(&report.junk, self.clean.include_review, Some(&ids));
        if plan.is_empty() {
            self.clean.message = Some("没有可清理的项目（请勾选「可安全清理」项）".to_string());
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.clean.delete_rx = Some(rx);
        self.clean.deleting = true;
        std::thread::spawn(move || {
            let outcome = clean::delete::execute(&plan, DeleteMode::Recycle);
            let _ = tx.send(outcome);
        });
        ctx.request_repaint_after(Duration::from_millis(150));
    }

    fn confirm_modal(&mut self, ctx: &egui::Context) {
        if !self.clean.confirm {
            return;
        }
        let bytes = self
            .clean
            .report
            .as_ref()
            .map(|report| self.selected_bytes(report))
            .unwrap_or(0);
        let mut confirm = false;
        let mut cancel = false;
        egui::Window::new("确认清理")
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(format!(
                        "将把 {} 项（{}）移入回收站。",
                        self.clean.selected.len(),
                        util::human_size(bytes)
                    ))
                    .color(TEXT)
                    .size(13.0),
                );
                ui.label(
                    RichText::new("正在使用的文件会被跳过；清空回收站后空间才会释放。")
                        .color(DIM)
                        .size(12.0),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(RichText::new("移入回收站").color(Color32::BLACK))
                                .fill(ACCENT),
                        )
                        .clicked()
                    {
                        confirm = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel = true;
                    }
                });
            });
        if confirm {
            self.clean.confirm = false;
            self.start_delete(ctx);
        } else if cancel {
            self.clean.confirm = false;
        }
    }

    fn clean_panel(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        self.poll_clean(&ctx);
        if self.clean.report.is_none()
            && !self.clean.scanning
            && !self.clean.deleting
            && self.clean.message.is_none()
        {
            self.start_clean_scan(&ctx);
        }
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(BG).inner_margin(Margin::symmetric(14, 10)))
            .show(ui, |ui| {
                if self.clean.scanning {
                    self.empty_hint(
                        ui,
                        "正在扫描…",
                        "统计清理位置、大文件与软件占用，通常需要数秒",
                    );
                    return;
                }
                if self.clean.deleting {
                    self.empty_hint(ui, "正在清理…", "文件正在移入回收站，请稍候");
                    return;
                }
                let Some(report) = self.clean.report.clone() else {
                    self.empty_hint(
                        ui,
                        "磁盘清理",
                        "点击上方「开始扫描」：只统计可清理项、大文件与软件占用，不会删除任何文件",
                    );
                    return;
                };
                let elevated = platform::is_elevated();
                ScrollArea::vertical()
                    .id_salt("clean_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if report.total_bytes > 0 {
                            let used = report.total_bytes.saturating_sub(report.free_bytes);
                            ui.label(
                                RichText::new(format!(
                                    "{}  ·  已用 {} / {}  ·  剩余 {}",
                                    report.volume,
                                    util::human_size(used),
                                    util::human_size(report.total_bytes),
                                    util::human_size(report.free_bytes)
                                ))
                                .color(TEXT)
                                .size(13.0),
                            );
                        }
                        if !elevated {
                            ui.label(
                                RichText::new(
                                    "普通权限：Windows 目录下的项目可能无法统计；以管理员身份运行可看到完整结果。",
                                )
                                .color(AMBER)
                                .size(11.0),
                            );
                        }
                        ui.add_space(6.0);

                        for safety in [Safety::Safe, Safety::Review, Safety::Risky] {
                            let rows: Vec<&clean::JunkHit> = report
                                .junk
                                .iter()
                                .filter(|hit| hit.safety == safety && hit.bytes > 0)
                                .collect();
                            if rows.is_empty() {
                                continue;
                            }
                            let total: u64 = rows.iter().map(|hit| hit.bytes).sum();
                            let color = match safety {
                                Safety::Safe => GREEN,
                                Safety::Review => AMBER,
                                Safety::Risky => RED,
                            };
                            let header =
                                format!("{} · {}", safety.label(), util::human_size(total));
                            egui::CollapsingHeader::new(
                                RichText::new(header).color(color).size(13.0),
                            )
                            .default_open(safety != Safety::Risky)
                            .show(ui, |ui| {
                                for hit in rows {
                                    let selectable = safety == Safety::Safe
                                        || (safety == Safety::Review
                                            && self.clean.include_review);
                                    let mut checked = self.clean.selected.contains(&hit.id);
                                    ui.horizontal(|ui| {
                                        if selectable {
                                            if ui.checkbox(&mut checked, "").changed() {
                                                if checked {
                                                    self.clean.selected.insert(hit.id.clone());
                                                } else {
                                                    self.clean.selected.remove(&hit.id);
                                                }
                                            }
                                        } else {
                                            ui.add_space(18.0);
                                        }
                                        ui.label(
                                            RichText::new(util::human_size(hit.bytes))
                                                .color(TEXT)
                                                .monospace()
                                                .size(12.0),
                                        );
                                        ui.label(RichText::new(&hit.name).color(TEXT).size(13.0));
                                        if hit.needs_admin() {
                                            ui.label(
                                                RichText::new("需要管理员权限")
                                                    .color(AMBER)
                                                    .size(11.0),
                                            );
                                        }
                                    });
                                    let path = hit.paths.first().cloned().unwrap_or_default();
                                    ui.label(
                                        RichText::new(format!("      {path}"))
                                            .color(DIM2)
                                            .size(11.0),
                                    )
                                    .on_hover_text(hit.paths.join("\n"));
                                    ui.label(
                                        RichText::new(format!("      {}", hit.note))
                                            .color(DIM2)
                                            .size(11.0),
                                    );
                                }
                            });
                        }

                        ui.add_space(8.0);
                        if !report.large_files.is_empty() {
                            egui::CollapsingHeader::new(
                                RichText::new(format!(
                                    "大文件 Top {}（≥ 500 MB）",
                                    report.large_files.len()
                                ))
                                .color(TEXT)
                                .size(13.0),
                            )
                            .show(ui, |ui| {
                                for file in &report.large_files {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(util::human_size(file.bytes))
                                                .color(TEXT)
                                                .monospace()
                                                .size(12.0),
                                        );
                                        ui.label(RichText::new(&file.path).color(DIM).size(12.0));
                                    });
                                }
                            });
                        }
                        if !report.top_dirs.is_empty() {
                            egui::CollapsingHeader::new(
                                RichText::new("目录占用").color(TEXT).size(13.0),
                            )
                            .show(ui, |ui| {
                                for dir in &report.top_dirs {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(util::human_size(dir.bytes))
                                                .color(TEXT)
                                                .monospace()
                                                .size(12.0),
                                        );
                                        ui.label(RichText::new(&dir.path).color(DIM).size(12.0));
                                    });
                                }
                            });
                        }
                        if !report.apps.is_empty() {
                            egui::CollapsingHeader::new(
                                RichText::new("软件占用（安装 + 数据）").color(TEXT).size(13.0),
                            )
                            .show(ui, |ui| {
                                for app in &report.apps {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(util::human_size(app.total_bytes()))
                                                .color(TEXT)
                                                .monospace()
                                                .size(12.0),
                                        );
                                        ui.label(RichText::new(&app.name).color(TEXT).size(12.0));
                                        ui.label(
                                            RichText::new(if app.size_is_estimate() {
                                                "≈注册表估算"
                                            } else {
                                                "实测"
                                            })
                                            .color(DIM2)
                                            .size(11.0),
                                        );
                                    });
                                    if !app.data_paths.is_empty() {
                                        ui.label(
                                            RichText::new(format!(
                                                "      数据: {}",
                                                app.data_paths.join(" ｜ ")
                                            ))
                                            .color(DIM2)
                                            .size(11.0),
                                        );
                                    }
                                }
                            });
                        }
                        if !report.data_dirs.is_empty() {
                            egui::CollapsingHeader::new(
                                RichText::new("用户数据目录").color(TEXT).size(13.0),
                            )
                            .show(ui, |ui| {
                                for dir in &report.data_dirs {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(util::human_size(dir.bytes))
                                                .color(TEXT)
                                                .monospace()
                                                .size(12.0),
                                        );
                                        ui.label(RichText::new(&dir.path).color(DIM).size(12.0));
                                    });
                                }
                            });
                        }
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(
                                "清理只针对勾选的项，且默认移入回收站；谨慎项不会自动清理。",
                            )
                            .color(DIM2)
                            .size(11.0),
                        );
                    });
            });
        self.confirm_modal(&ctx);
    }
}

impl eframe::App for SearchApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_keys(&ctx);
        if self.tab == Tab::Search {
            self.maybe_search();
        }

        self.top_panel(ui);
        if self.show_settings {
            self.settings_panel(ui);
        }
        self.status_bar(ui);
        if self.tab == Tab::Search {
            self.results(ui);
        } else {
            self.clean_panel(ui);
        }
        self.show_toast(&ctx);

        if matches!(
            self.store.status.read().phase,
            Phase::Scanning | Phase::Loading
        ) {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
        self.save_window_size(&ctx);
    }
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    let add =
        |fonts: &mut egui::FontDefinitions, name: &str, path: &str, index: u32, primary: bool| {
            let Ok(bytes) = std::fs::read(path) else {
                return false;
            };
            let data = egui::FontData::from_blob(Arc::new(bytes), index);
            fonts.font_data.insert(name.to_owned(), Arc::new(data));
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                let list = fonts.families.entry(family).or_default();
                if primary {
                    list.insert(0, name.to_owned());
                } else {
                    list.push(name.to_owned());
                }
            }
            true
        };

    // Prefer Segoe UI for a native Windows 11 look.
    add(
        &mut fonts,
        "segoeui",
        r"C:\Windows\Fonts\segoeui.ttf",
        0,
        true,
    );

    // One CJK fallback is enough; loading every candidate would cost ~60 MB.
    for (name, path) in [
        ("msyh", r"C:\Windows\Fonts\msyh.ttc"),
        ("msyhl", r"C:\Windows\Fonts\msyhl.ttc"),
        ("simhei", r"C:\Windows\Fonts\simhei.ttf"),
        ("simsun", r"C:\Windows\Fonts\simsun.ttc"),
        ("yugoth", r"C:\Windows\Fonts\YuGothR.ttc"),
        ("malgun", r"C:\Windows\Fonts\malgun.ttf"),
    ] {
        if add(&mut fonts, name, path, 0, false) {
            break;
        }
    }

    ctx.set_fonts(fonts);
}

fn apply_theme(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = PANEL;
    visuals.window_fill = PANEL;
    visuals.extreme_bg_color = EDIT_BG;
    visuals.faint_bg_color = Color32::from_rgb(0x2f, 0x2f, 0x2f);
    visuals.override_text_color = Some(TEXT);
    visuals.selection.bg_fill = SELECTED;
    visuals.selection.stroke.color = ACCENT;
    visuals.widgets.noninteractive.bg_fill = PANEL;
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(0x3a, 0x3a, 0x3a);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x45, 0x45, 0x45);
    visuals.widgets.active.bg_fill = Color32::from_rgb(0x50, 0x50, 0x50);
    visuals.window_corner_radius = CornerRadius::same(8);
    visuals.menu_corner_radius = CornerRadius::same(6);

    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = Vec2::new(8.0, 6.0);
        style.spacing.button_padding = Vec2::new(10.0, 5.0);
        style
            .text_styles
            .insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
        style.text_styles.insert(
            TextStyle::Button,
            FontId::new(13.5, FontFamily::Proportional),
        );
        style.text_styles.insert(
            TextStyle::Heading,
            FontId::new(17.0, FontFamily::Proportional),
        );
    });
}

fn make_icon() -> egui::IconData {
    let size = 64u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let idx = ((y * size + x) * 4) as usize;
            let in_bg = fx > 3.0 && fy > 3.0 && fx < 61.0 && fy < 61.0;
            if !in_bg {
                continue;
            }
            let mut color = [0x1e, 0x1e, 0x1e, 0xff];
            let d = ((fx - 26.0) * (fx - 26.0) + (fy - 26.0) * (fy - 26.0)).sqrt();
            let ring = (d - 14.0).abs() < 4.0;
            const DIAG: f32 = std::f32::consts::FRAC_1_SQRT_2;
            let t = ((fx - 36.0) * DIAG + (fy - 36.0) * DIAG).clamp(0.0, 24.0);
            let hx = 36.0 + t * DIAG;
            let hy = 36.0 + t * DIAG;
            let handle = t < 24.0 && ((fx - hx) * (fx - hx) + (fy - hy) * (fy - hy)).sqrt() < 3.4;
            if ring || handle {
                color = [0x60, 0xcd, 0xff, 0xff];
            }
            rgba[idx..idx + 4].copy_from_slice(&color);
        }
    }
    egui::IconData {
        rgba,
        width: size,
        height: size,
    }
}
