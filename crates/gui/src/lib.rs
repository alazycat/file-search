//! The desktop UI: search box, live result list, status bar and settings.
//!
//! Reimplemented on top of gpui-kit (GPUI + the GPUI Component library).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use gpui_kit::assets::{AllAssets, IconName};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem, PopupMenu};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme, Disableable as _, Icon, Sizable as _, Selectable as _, Size, Theme, ThemeMode,
    TitleBar, WindowExt as _,
};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::prelude::*;
use gpui_kit::{
    actions, anchored, div, hsla, img, point, px, relative, size, uniform_list, AnchoredPositionMode,
    Anchor, AnyElement, App, AnyWindowHandle, Bounds, ClickEvent, ClipboardItem, Context, Entity,
    Focusable as _, FontWeight, HighlightStyle, KeyBinding, MouseButton, Pixels, Render,
    ScrollStrategy, SharedString, StyledText, TextStyle, TitlebarOptions, UniformListScrollHandle,
    Window, WindowBounds, WindowOptions,
};

use fs_clean::{self as clean, CleanReport, Safety, ScanOptions, delete::DeleteMode};
use fs_core::index::IndexSource;
use fs_core::query::{self, Hit, Kind, PinyinMode, SearchOutcome, SortKey, SortSpec};
use fs_core::store::{self, Config};
use fs_platform as platform;
use fs_service::service::{self, IndexStore, Phase};
use fs_util as util;

const ROW_HEIGHT: Pixels = px(28.);
const DIR_COLOR: gpui_kit::Hsla = hsla(36. / 360., 1.0, 0.71, 1.0);
const FILE_COLOR: gpui_kit::Hsla = hsla(209. / 360., 0.63, 0.60, 1.0);
const DIM_TEXT: gpui_kit::Hsla = hsla(0., 0., 0.60, 1.0);
const DIM2_TEXT: gpui_kit::Hsla = hsla(0., 0., 0.45, 1.0);
const SELECTED_BG: gpui_kit::Hsla = hsla(203. / 360., 0.79, 0.24, 1.0);
/// 查询命中片段的高亮色（琥珀色，与目录色同一色相族，深底上醒目）。
const MATCH_COLOR: gpui_kit::Hsla = hsla(48. / 360., 0.90, 0.62, 1.0);
/// 预览面板读取文本的最大字节数。
const PREVIEW_MAX_BYTES: u64 = 64 * 1024;

/// 常见图片扩展名（预览面板用 img 元素渲染；svg 需矢量管线，不在此列）。
/// 与 hit_icon 一致：空 stem（如 `.png` 隐藏文件）不参与分类。
fn is_image_path(name: &str) -> bool {
    matches!(
        name.rsplit_once('.')
            .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
            .map(|(_, e)| e.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico")
    )
}

/// 含空白的词用引号包裹（core 的引号感知分词器会把引号剥掉）。
fn quote_token(s: &str) -> String {
    if s.chars().any(|c| c == ' ' || c == '\t') {
        format!("\"{s}\"")
    } else {
        s.to_string()
    }
}

actions!(
    fsearch,
    [
        FocusSearch,
        NavDown,
        NavUp,
        NavPageDown,
        NavPageUp,
        OpenSelected,
        RevealSelected,
        CopySelected,
        ClearQuery,
        NewSessionTab,
        CloseSessionTab,
        NextSessionTab,
        PrevSessionTab,
        Pinned1,
        Pinned2,
        Pinned3,
        Pinned4,
        Pinned5,
        Pinned6,
        Pinned7,
        Pinned8,
        Pinned9,
    ]
);

/// 「关闭按钮最小化到托盘」运行时开关：`on_window_should_close` 回调（无实体
/// 访问）与设置面板共享；启动与保存设置时从配置写入。
static CLOSE_TO_TRAY: AtomicBool = AtomicBool::new(false);

pub fn run() {
    // 单实例：已有实例时唤起其主窗口并直接退出本进程。
    if !platform::acquire_single_instance() {
        return;
    }
    let config = Config::load();
    let theme_choice = ThemeChoice::parse(&config.theme);
    let store = Arc::new(IndexStore::new(config.clone()));
    let initial_size = restore_size(&config);

    gpui_kit::application()
        .with_assets(AllAssets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);

            // 深色/浅色/跟随系统（system 按注册表 AppsUseLightTheme 解析）。
            Theme::change(theme_choice.resolve(), None, cx);
            Theme::update(cx, |theme| {
                theme.font_size = px(14.);
            });

            let is_mac = cx.platform_info().is_mac();
            let key = |mac: &'static str, other: &'static str| -> &'static str {
                if is_mac { mac } else { other }
            };
            cx.bind_keys([
                KeyBinding::new(key("cmd-f", "ctrl-f"), FocusSearch, None),
                KeyBinding::new("down", NavDown, None),
                KeyBinding::new("up", NavUp, None),
                KeyBinding::new("pagedown", NavPageDown, None),
                KeyBinding::new("pageup", NavPageUp, None),
                KeyBinding::new("enter", OpenSelected, None),
                KeyBinding::new(key("cmd-enter", "ctrl-enter"), RevealSelected, None),
                KeyBinding::new("escape", ClearQuery, None),
                KeyBinding::new(key("cmd-t", "ctrl-t"), NewSessionTab, None),
                KeyBinding::new(key("cmd-w", "ctrl-w"), CloseSessionTab, None),
                KeyBinding::new("ctrl-tab", NextSessionTab, None),
                KeyBinding::new("shift-ctrl-tab", PrevSessionTab, None),
                KeyBinding::new("ctrl-1", Pinned1, None),
                KeyBinding::new("ctrl-2", Pinned2, None),
                KeyBinding::new("ctrl-3", Pinned3, None),
                KeyBinding::new("ctrl-4", Pinned4, None),
                KeyBinding::new("ctrl-5", Pinned5, None),
                KeyBinding::new("ctrl-6", Pinned6, None),
                KeyBinding::new("ctrl-7", Pinned7, None),
                KeyBinding::new("ctrl-8", Pinned8, None),
                KeyBinding::new("ctrl-9", Pinned9, None),
            ]);

            cx.on_window_closed(|cx, _window_id| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            // The orchestration layer repaints via the UI ticker task below,
            // so no framework-specific callback is needed here.
            service::scan::start(store.clone(), None);

            // 全局热键：回调直接 Win32 切换主窗口（不依赖 gpui 实体，无跨线程问题）；
            // 开机自启与配置双向同步（幂等自愈）。
            // 托盘：左键与热键同行为；菜单动作经 channel 交给 UI ticker 处理。
            let (tray_tx, tray_rx) = mpsc::channel();
            {
                let hotkey = store.config.read().hotkey.clone();
                let autostart = store.config.read().launch_on_startup;
                CLOSE_TO_TRAY.store(store.config.read().close_to_tray, Ordering::Relaxed);
                let toggle: Arc<dyn Fn() + Send + Sync> = Arc::new(platform::toggle_main_window);
                if let Err(err) = platform::register_global_hotkey(&hotkey, toggle.clone()) {
                    eprintln!("全局热键注册失败: {err}");
                }
                if let Err(err) = platform::set_launch_on_startup(autostart) {
                    eprintln!("开机自启同步失败: {err}");
                }
                let on_action: Arc<dyn Fn(platform::TrayAction) + Send + Sync> =
                    Arc::new(move |action| {
                        let _ = tray_tx.send(action);
                    });
                if let Err(err) = platform::init_tray(toggle, on_action) {
                    eprintln!("托盘初始化失败: {err}");
                }
            }

            let bounds = Bounds::centered(None, size(px(initial_size.0), px(initial_size.1)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(660.), px(420.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("文件搜索".into()),
                    ..TitleBar::title_bar_options()
                }),
                ..Default::default()
            };

            let store_for_app = store.clone();
            let (window_handle, app) = gpui_kit::open_window(options, cx, move |window, cx| {
                // 关闭按钮：开启「最小化到托盘」时拦截关闭并隐藏窗口，保持常驻。
                window.on_window_should_close(cx, |_window, _cx| {
                    if CLOSE_TO_TRAY.load(Ordering::Relaxed) {
                        platform::hide_main_window();
                        false
                    } else {
                        true
                    }
                });
                let query_input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder("搜索文件…  例: report ext:pdf · size:>10mb · in:D:\\work")
                });
                let settings_roots = cx.new(|cx| TextareaState::new(window, cx));
                let settings_excludes = cx.new(|cx| TextareaState::new(window, cx));
                let settings_limit = cx.new(|cx| InputState::new(window, cx));
                let settings_hotkey = cx.new(|cx| InputState::new(window, cx));
                cx.new(|cx| {
                    SearchApp::new(
                        store_for_app,
                        query_input,
                        settings_roots,
                        settings_excludes,
                        settings_limit,
                        settings_hotkey,
                        tray_rx,
                        window,
                        cx,
                    )
                })
            })
            .expect("failed to open main window");

            focus_search_input(&app, window_handle, cx);

            // UI ticker: polls the index store and background scan channels and
            // re-renders only while something is in flight.
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(200))
                        .await;
                    app.update(cx, |app, cx| app.tick(cx));
                }
            })
            .detach();

            cx.activate(true);
        });
}

fn restore_size(config: &Config) -> (f32, f32) {
    if let Some([w, h]) = config.window_size
        && w >= 660.0
        && h >= 420.0
    {
        (w, h)
    } else {
        (1000.0, 700.0)
    }
}

fn focus_search_input(app: &Entity<SearchApp>, window: AnyWindowHandle, cx: &mut App) {
    let input = app.read(cx).query_input.clone();
    let _ = window.update(cx, |_, window, cx| {
        input.update(cx, |state, cx| state.focus(window, cx));
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Search,
    Clean,
    Diag,
}

/// 设置面板的主题选择（持久化为字符串；system 在启动/保存时按注册表解析）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum ThemeChoice {
    #[default]
    Dark,
    Light,
    System,
}

impl ThemeChoice {
    fn parse(s: &str) -> Self {
        match s {
            "light" => Self::Light,
            "system" => Self::System,
            _ => Self::Dark,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
            Self::System => "system",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Dark => "深色",
            Self::Light => "浅色",
            Self::System => "跟随系统",
        }
    }

    /// 设置面板按钮的循环切换顺序。
    fn next(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::System,
            Self::System => Self::Dark,
        }
    }

    /// 解析为实际 ThemeMode：system 读注册表（键缺失/读取失败按深色）。
    fn resolve(self) -> ThemeMode {
        match self {
            Self::Dark => ThemeMode::Dark,
            Self::Light => ThemeMode::Light,
            Self::System => {
                if platform::apps_use_light_theme() {
                    ThemeMode::Light
                } else {
                    ThemeMode::Dark
                }
            }
        }
    }
}

/// 结果列表分组方式（纯展示，不参与搜索）。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum GroupBy {
    #[default]
    None,
    Ext,
    Dir,
}

/// 结果列表的渲染行：分组头或命中项（`Item` 存命中下标）。
#[derive(Clone)]
enum GroupRow {
    Header(String),
    Item(usize),
}

/// 一个搜索会话标签的完整状态：查询词、过滤、排序、分组与结果各自独立。
struct SearchSession {
    /// 会话唯一 id（跨关闭/新建稳定，供后台内容搜索回填定位）。
    id: u64,
    query_text: String,
    outcome: SearchOutcome,
    searched_for: String,
    searched_kind: Kind,
    searched_fuzzy: bool,
    searched_pinyin: PinyinMode,
    searched_content: bool,
    searched_sort: SortSpec,
    /// 本次结果对应的解析查询（供渲染时计算匹配高亮区间）。
    searched_query: query::SearchQuery,
    /// 无效正则提示（`re:` 编译失败被丢弃的模式）。
    regex_errors: Vec<String>,
    /// 内容搜索在后台线程执行中（完成后按 id 回填 outcome）。
    content_pending: bool,
    last_generation: u64,
    kind_filter: Kind,
    fuzzy: bool,
    sort: SortSpec,
    group_by: GroupBy,
    /// 分组渲染的行序列（不分组时与 hits 一一对应）。
    group_rows: Vec<GroupRow>,
    /// 命中下标 → 视觉行号（分组时两者错开，供键盘导航滚动）。
    row_of_hit: Vec<usize>,
    selected: usize,
    scroll_handle: UniformListScrollHandle,
}

impl SearchSession {
    fn new(id: u64) -> Self {
        Self {
            id,
            query_text: String::new(),
            outcome: SearchOutcome::default(),
            searched_for: String::new(),
            searched_kind: Kind::Any,
            searched_fuzzy: false,
            searched_pinyin: PinyinMode::Off,
            searched_content: false,
            searched_sort: SortSpec::default(),
            searched_query: query::SearchQuery::default(),
            regex_errors: Vec::new(),
            content_pending: false,
            last_generation: 0,
            kind_filter: Kind::Any,
            fuzzy: false,
            sort: SortSpec::default(),
            group_by: GroupBy::None,
            group_rows: Vec::new(),
            row_of_hit: Vec::new(),
            selected: 0,
            scroll_handle: UniformListScrollHandle::new(),
        }
    }

    /// 标签条标题：查询词前 16 个字符，空查询显示占位名。
    fn label(&self) -> String {
        let q = self.query_text.trim();
        if q.is_empty() {
            return "新标签".into();
        }
        let mut s: String = q.chars().take(16).collect();
        if q.chars().count() > 16 {
            s.push('…');
        }
        s
    }

    fn has_query(&self) -> bool {
        !self.query_text.trim().is_empty()
    }
}

/// 预览面板缓存：选中项变化时按 key 失效，文本在后台线程读取。
struct PreviewState {
    visible: bool,
    /// (会话 id, 命中下标, 路径)；None = 无选中项。
    key: Option<(u64, usize, String)>,
    is_dir: bool,
    is_image: bool,
    /// 文本预览；None = 读取中/目录/图片；Some(Err) = 读取失败原因。
    text: Option<Result<String, String>>,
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
    /// Expanded state of the collapsible report sections.
    expanded: HashSet<&'static str>,
}

impl CleanState {
    fn is_expanded(&self, key: &str) -> bool {
        self.expanded.contains(key)
    }

    fn toggle(&mut self, key: &'static str) {
        if !self.expanded.remove(key) {
            self.expanded.insert(key);
        }
    }
}

pub struct SearchApp {
    store: Arc<IndexStore>,
    query_input: Entity<InputState>,
    settings_roots: Entity<TextareaState>,
    settings_excludes: Entity<TextareaState>,
    settings_limit: Entity<InputState>,
    /// 设置面板暂存：全局热键描述。
    settings_hotkey: Entity<InputState>,
    /// 设置面板暂存：开机自启。
    settings_autostart: bool,
    /// 设置面板暂存：关闭按钮最小化到托盘。
    settings_close_to_tray: bool,
    /// 托盘菜单动作（tick 里轮询处理；quit/重建需在 gpui 上下文执行）。
    tray_rx: Receiver<platform::TrayAction>,
    settings_skip_system: bool,
    settings_use_mft: bool,
    /// 设置面板暂存：结果行大小列显隐。
    settings_show_size: bool,
    /// 设置面板暂存：结果行修改时间列显隐。
    settings_show_mtime: bool,
    /// 设置面板暂存：结果行父目录/内容列显隐。
    settings_show_path: bool,

    tab: Tab,
    clean: CleanState,

    /// 搜索会话标签（各标签独立查询与结果），`active` 为当前标签下标。
    sessions: Vec<SearchSession>,
    active: usize,
    next_session_id: u64,
    preview: PreviewState,
    /// 预览面板宽度（px；on_resize 实时更新，随窗口尺寸/开关预览持久化）。
    preview_width: f32,
    /// 拖动结束后的去抖落盘定时器是否已挂起（拖动期间只挂一个）。
    preview_save_pending: bool,

    /// 搜索历史/收藏下拉是否打开（聚焦输入框或点工具栏按钮时出现）。
    history_open: bool,
    /// 下拉内当前键盘选中条目（扁平下标：收藏在前、历史在后）。
    history_sel: Option<usize>,

    /// 诊断页缓存文件大小（字节, 读取时的索引代数）；None=尚未读到。
    diag_cache: Option<(u64, u64)>,
    /// 诊断页缓存大小后台读取进行中（防每帧重复 spawn）。
    diag_cache_pending: bool,
    /// 诊断页最近一次操作的提示文案（清空缓存结果等）。
    diag_message: Option<String>,

    limit: usize,

    show_settings: bool,
    use_mft: bool,
    elevated: bool,
    /// 设置面板暂存的主题选择（保存时持久化并即时生效）。
    settings_theme: ThemeChoice,

    config: Config,
    last_size_save: Instant,
}

impl SearchApp {
    #[allow(clippy::too_many_arguments)]
    fn new(
        store: Arc<IndexStore>,
        query_input: Entity<InputState>,
        settings_roots: Entity<TextareaState>,
        settings_excludes: Entity<TextareaState>,
        settings_limit: Entity<InputState>,
        settings_hotkey: Entity<InputState>,
        tray_rx: Receiver<platform::TrayAction>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = store.config_snapshot();
        settings_limit.update(cx, |state, cx| {
            state.set_value(config.limit.to_string(), window, cx);
        });
        settings_hotkey.update(cx, |state, cx| {
            state.set_value(config.hotkey.clone(), window, cx);
        });

        cx.subscribe_in(&query_input, window, |this, input, event, window, cx| match event {
            InputEvent::Change => {
                this.session_mut().query_text = input.read(cx).value().to_string();
                if this.maybe_search(cx) {
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. } => {
                if this.history_open {
                    this.history_confirm(window, cx);
                } else {
                    let index = this.session().selected;
                    this.perform_open(index, window, cx);
                }
            }
            _ => {}
        })
        .detach();

        // 输入框聚焦时自动展示历史/收藏下拉（无条目则不出现）。
        let focus_handle = query_input.focus_handle(cx);
        cx.on_focus(&focus_handle, window, |this, _window, cx| {
            if !this.history_open && this.history_len() > 0 {
                this.history_open = true;
                this.history_sel = None;
                cx.notify();
            }
        })
        .detach();

        let mut first_session = SearchSession::new(0);
        first_session.fuzzy = config.fuzzy;
        let preview_width = config.preview_width.unwrap_or(320.).clamp(220., 100000.);
        Self {
            settings_skip_system: config.skip_system_dirs,
            settings_use_mft: config.use_mft,
            settings_autostart: config.launch_on_startup,
            settings_close_to_tray: config.close_to_tray,
            tray_rx,
            settings_show_size: config.show_size_col,
            settings_show_mtime: config.show_mtime_col,
            settings_show_path: config.show_path_col,
            use_mft: config.use_mft,
            elevated: platform::is_elevated(),
            limit: config.limit,
            store,
            query_input,
            settings_roots,
            settings_excludes,
            settings_limit,
            settings_hotkey,
            tab: Tab::Search,
            clean: CleanState {
                expanded: HashSet::from(["safe", "review", "large", "dirs", "apps", "data"]),
                ..CleanState::default()
            },
            sessions: vec![first_session],
            active: 0,
            next_session_id: 1,
            preview: PreviewState {
                visible: config.preview_visible,
                key: None,
                is_dir: false,
                is_image: false,
                text: None,
            },
            preview_width,
            preview_save_pending: false,
            history_open: false,
            history_sel: None,
            diag_cache: None,
            diag_cache_pending: false,
            diag_message: None,
            show_settings: false,
            settings_theme: ThemeChoice::parse(&config.theme),
            config,
            last_size_save: Instant::now(),
        }
    }

    fn session(&self) -> &SearchSession {
        &self.sessions[self.active]
    }

    fn session_mut(&mut self) -> &mut SearchSession {
        &mut self.sessions[self.active]
    }

    /// 依据当前会话的 group_by 重建结果列表的行序列（组头 + 命中行）。
    fn rebuild_rows(&mut self) {
        Self::rebuild_session_rows(self.session_mut());
    }

    /// 组按 key 排序（目录按路径、扩展名字母序），组内保持当前排序；
    /// `row_of_hit` 把命中下标映射到视觉行号，供键盘导航滚动。
    fn rebuild_session_rows(session: &mut SearchSession) {
        let hits = &session.outcome.hits;
        if session.group_by == GroupBy::None {
            session.group_rows = (0..hits.len()).map(GroupRow::Item).collect();
            session.row_of_hit = (0..hits.len()).collect();
            return;
        }
        let group_by = session.group_by;
        let keys: Vec<String> = hits
            .iter()
            .map(|hit| match group_by {
                GroupBy::Dir => util::parent_of(&hit.path).to_string(),
                GroupBy::Ext => group_ext_key(hit),
                GroupBy::None => String::new(),
            })
            .collect();
        // 稳定排序：同组内保持原有（相关度/排序键）顺序。
        let mut order: Vec<usize> = (0..hits.len()).collect();
        order.sort_by(|&a, &b| keys[a].cmp(&keys[b]));

        let mut rows: Vec<GroupRow> = Vec::with_capacity(hits.len() * 2);
        let mut row_of_hit = vec![0usize; hits.len()];
        let mut last_key: Option<&str> = None;
        for &h in &order {
            if last_key != Some(keys[h].as_str()) {
                rows.push(GroupRow::Header(keys[h].clone()));
                last_key = Some(&keys[h]);
            }
            row_of_hit[h] = rows.len();
            rows.push(GroupRow::Item(h));
        }
        session.group_rows = rows;
        session.row_of_hit = row_of_hit;
    }
    fn tick(&mut self, cx: &mut Context<Self>) {
        // 托盘菜单动作（须在 gpui 上下文中执行）。
        while let Ok(action) = self.tray_rx.try_recv() {
            match action {
                platform::TrayAction::Rebuild => {
                    self.store.rebuild(None);
                    cx.notify();
                }
                platform::TrayAction::Quit => {
                    cx.quit();
                    return;
                }
            }
        }

        let mut changed = self.maybe_search(cx);
        changed |= self.poll_clean();
        let busy = self.store.is_busy()
            || matches!(
                self.store.status.read().phase,
                Phase::Scanning | Phase::Loading
            )
            || self.clean.scanning
            || self.clean.deleting;
        if busy || changed {
            cx.notify();
        }
    }

    /// Re-run the query when the text, filters or index generation changed.
    /// Returns whether the outcome changed.
    ///
    /// 内容搜索（`content:`）要逐文件读磁盘（可达数秒），放到后台线程执行；
    /// 完成后按会话 id 回填结果（会话可能已被切走但未关闭），期间显示
    /// 「正在搜索文件内容」。
    fn maybe_search(&mut self, cx: &mut Context<Self>) -> bool {
        let generation = self.store.generation.load(Ordering::Relaxed);
        {
            let s = self.session();
            let changed = generation != s.last_generation
                || s.query_text != s.searched_for
                || s.kind_filter != s.searched_kind
                || s.fuzzy != s.searched_fuzzy
                || s.sort != s.searched_sort;
            if !changed {
                return false;
            }
        }
        let session_id = self.session().id;
        // 记录搜索历史（非空查询；最新在前去重，上限见 core）。
        let query_text = self.session().query_text.clone();
        if !query_text.trim().is_empty() {
            self.config.record_search(&query_text);
            let _ = self.config.save();
        }
        let q = {
            let s = self.session_mut();
            s.last_generation = generation;
            s.searched_for.clone_from(&s.query_text);
            s.searched_kind = s.kind_filter;
            s.searched_fuzzy = s.fuzzy;
            s.searched_sort = s.sort;

            let mut q = query::parse(&s.query_text, s.fuzzy);
            s.searched_query = q.clone();
            s.searched_pinyin = q.pinyin_mode;
            s.searched_content = q.has_content();
            if s.kind_filter != Kind::Any {
                q.kind = s.kind_filter;
            }
            // GUI 排序按钮优先于查询文本里的 sort: token（与 kind 覆盖同语义）。
            q.sort = s.sort;
            q.limit = self.limit;
            q
        };

        if q.has_content() {
            let regex_errors = q.regex_errors.clone();
            {
                let s = self.session_mut();
                s.content_pending = true;
                s.outcome = SearchOutcome::default();
                s.selected = 0;
            }
            Self::rebuild_session_rows(self.session_mut());
            self.refresh_preview(cx);
            let store = self.store.clone();
            let sig = (session_id, generation);
            cx.spawn(async move |this, cx| {
                let out = cx
                    .background_executor()
                    .spawn(async move { store.search(&q) })
                    .await;
                let _ = this.update(cx, |app, cx| {
                    // 回填到发起搜索的会话（可能已切走）；索引代数已变则丢弃。
                    if let Some(s) = app
                        .sessions
                        .iter_mut()
                        .find(|s| s.id == sig.0 && s.last_generation == sig.1)
                    {
                        s.content_pending = false;
                        s.outcome = out;
                        s.regex_errors = regex_errors;
                        s.selected = s.selected.min(s.outcome.hits.len().saturating_sub(1));
                        Self::rebuild_session_rows(s);
                        cx.notify();
                    }
                });
            })
            .detach();
            return true;
        }

        let out = self.store.search(&q);
        {
            let s = self.session_mut();
            s.content_pending = false;
            s.outcome = out;
            s.regex_errors = q.regex_errors;
            s.selected = s.selected.min(s.outcome.hits.len().saturating_sub(1));
        }
        self.rebuild_rows();
        self.refresh_preview(cx);
        true
    }

    fn perform_open(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.session().outcome.hits.get(index) else {
            return;
        };
        let path = hit.path.clone();
        self.session_mut().selected = index;
        self.refresh_preview(cx);
        if let Err(err) = platform::open_path(&path) {
            window.push_notification(Notification::error(format!("无法打开: {err}")), cx);
        }
        cx.notify();
    }

    fn perform_reveal(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.session().outcome.hits.get(index) else {
            return;
        };
        let path = hit.path.clone();
        self.session_mut().selected = index;
        self.refresh_preview(cx);
        if let Err(err) = platform::reveal_in_explorer(&path) {
            window.push_notification(Notification::error(format!("无法定位: {err}")), cx);
        }
        cx.notify();
    }

    fn copy_path(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.session().outcome.hits.get(index) else {
            return;
        };
        let path = hit.path.clone();
        self.session_mut().selected = index;
        self.refresh_preview(cx);
        cx.write_to_clipboard(ClipboardItem::new_string(path));
        window.push_notification(Notification::success("已复制路径"), cx);
        cx.notify();
    }

    /// 复制文件名到剪贴板。
    fn copy_name(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.session().outcome.hits.get(index) else {
            return;
        };
        let name = hit.name.clone();
        self.session_mut().selected = index;
        self.refresh_preview(cx);
        cx.write_to_clipboard(ClipboardItem::new_string(name));
        window.push_notification(Notification::success("已复制文件名"), cx);
        cx.notify();
    }

    /// 用默认编辑器打开选中项（edit verb，无编辑关联回退默认程序）。
    fn open_with_editor(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.session().outcome.hits.get(index) else {
            return;
        };
        let path = hit.path.clone();
        self.session_mut().selected = index;
        self.refresh_preview(cx);
        if let Err(err) = platform::open_with_editor(&path) {
            window.push_notification(Notification::error(format!("无法打开编辑器: {err}")), cx);
        }
        cx.notify();
    }

    /// 在选中项的父目录打开终端（Windows Terminal 优先，回退 cmd）。
    fn open_terminal(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(hit) = self.session().outcome.hits.get(index) else {
            return;
        };
        let dir = util::parent_of(&hit.path).to_string();
        self.session_mut().selected = index;
        self.refresh_preview(cx);
        if let Err(err) = platform::open_terminal(&dir) {
            window.push_notification(Notification::error(format!("无法打开终端: {err}")), cx);
        }
        cx.notify();
    }

    fn clear_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.history_open {
            self.history_open = false;
            self.history_sel = None;
            cx.notify();
            return;
        }
        if self.show_settings {
            self.show_settings = false;
            cx.notify();
            return;
        }
        self.session_mut().query_text.clear();
        self.query_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.focus(window, cx);
        });
        if self.maybe_search(cx) {
            cx.notify();
        }
    }

    /// 浮层条目总数（收藏在前、历史在后）。
    fn history_len(&self) -> usize {
        self.config.pinned_queries.len() + self.config.search_history.len()
    }

    /// ↑/↓ 在历史下拉里移动键盘选中项；未选中时从端点进入。
    fn history_nav(&mut self, delta: i64, cx: &mut Context<Self>) {
        let len = self.history_len();
        if len == 0 {
            return;
        }
        let cur = self
            .history_sel
            .map(|s| s as i64)
            .unwrap_or(if delta > 0 { -1 } else { len as i64 });
        let next = (cur + delta).clamp(0, len as i64 - 1) as usize;
        self.history_sel = Some(next);
        cx.notify();
    }

    /// Enter 确认当前键盘选中项。
    fn history_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sel) = self.history_sel else {
            return;
        };
        let pinned = self.config.pinned_queries.len();
        let text = if sel < pinned {
            self.config.pinned_queries[sel].clone()
        } else {
            self.config
                .search_history
                .get(sel - pinned)
                .cloned()
                .unwrap_or_default()
        };
        if text.is_empty() {
            return;
        }
        self.apply_query_entry(&text, window, cx);
    }

    /// 选中一条历史/收藏：回填查询词并立即执行搜索，关闭浮层。
    fn apply_query_entry(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.history_open = false;
        self.history_sel = None;
        self.session_mut().query_text = text.to_string();
        self.query_input.update(cx, |state, cx| {
            state.set_value(text, window, cx);
            state.focus(window, cx);
        });
        self.maybe_search(cx);
        cx.notify();
    }

    /// 工具栏按钮开关历史下拉（无条目时不开）。
    fn toggle_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.history_open {
            self.history_open = false;
            self.history_sel = None;
        } else if self.history_len() > 0 {
            self.history_open = true;
            self.history_sel = None;
            self.query_input.update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    fn pin_entry(&mut self, text: &str, cx: &mut Context<Self>) {
        self.config.pin_query(text);
        let _ = self.config.save();
        cx.notify();
    }

    fn unpin_entry(&mut self, text: &str, cx: &mut Context<Self>) {
        self.config.unpin_query(text);
        let _ = self.config.save();
        cx.notify();
    }

    /// `Ctrl+N` 恢复第 N 个收藏查询。
    fn select_pinned(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.config.pinned_queries.get(idx).cloned() {
            self.apply_query_entry(&text, window, cx);
        }
    }

    fn focus_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query_input
            .update(cx, |state, cx| state.focus(window, cx));
    }

    fn navigate(&mut self, delta: i64, cx: &mut Context<Self>) {
        let len = self.session().outcome.hits.len();
        if delta != 0 && len > 0 {
            let s = self.session_mut();
            let next = (s.selected as i64 + delta).clamp(0, len as i64 - 1) as usize;
            if next != s.selected {
                s.selected = next;
                // 分组时视觉行号 ≠ 命中下标，经 row_of_hit 映射。
                if let Some(&row) = s.row_of_hit.get(next) {
                    s.scroll_handle.scroll_to_item(row, ScrollStrategy::Nearest);
                }
                self.refresh_preview(cx);
                cx.notify();
            }
        }
    }

    // ---------- 搜索会话标签 ----------

    fn new_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.next_session_id;
        self.next_session_id += 1;
        self.sessions.push(SearchSession::new(id));
        self.active = self.sessions.len() - 1;
        self.sync_input_to_active(window, cx);
        self.refresh_preview(cx);
        cx.notify();
    }

    /// 关闭当前标签；只剩一个时重置为空会话。
    fn close_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_session_at(self.active, window, cx);
    }

    fn close_session_at(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.sessions.len() {
            return;
        }
        if self.sessions.len() == 1 {
            let id = self.next_session_id;
            self.next_session_id += 1;
            self.sessions = vec![SearchSession::new(id)];
            self.active = 0;
        } else {
            self.sessions.remove(index);
            if self.active >= self.sessions.len() {
                self.active = self.sessions.len() - 1;
            } else if self.active > index {
                self.active -= 1;
            } else if self.active == index {
                self.active = self.active.min(self.sessions.len() - 1);
            }
        }
        self.sync_input_to_active(window, cx);
        self.refresh_preview(cx);
        cx.notify();
    }

    fn switch_session(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.sessions.len() || index == self.active {
            return;
        }
        self.active = index;
        self.sync_input_to_active(window, cx);
        // 索引代数落后的会话自动重跑查询（set_value 触发 Change 也会兜底）。
        let generation = self.store.generation.load(Ordering::Relaxed);
        if self.session().last_generation != generation && self.session().has_query() {
            self.maybe_search(cx);
        }
        self.refresh_preview(cx);
        cx.notify();
    }

    fn switch_session_delta(&mut self, delta: i64, window: &mut Window, cx: &mut Context<Self>) {
        let n = self.sessions.len() as i64;
        let next = (self.active as i64 + delta).rem_euclid(n) as usize;
        self.switch_session(next, window, cx);
    }

    /// 把当前会话的查询词回填到共享输入框（触发 Change → query_text 同步）。
    fn sync_input_to_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.session().query_text.clone();
        self.query_input.update(cx, |state, cx| {
            state.set_value(&text, window, cx);
        });
    }

    // ---------- 预览面板 ----------

    fn set_preview_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.preview.visible = visible;
        self.config.preview_visible = visible;
        self.config.preview_width = Some(self.preview_width);
        let _ = self.config.save();
        if visible {
            self.refresh_preview(cx);
        }
        cx.notify();
    }

    /// 选中项变化后刷新预览缓存：key 变了才后台重读文本。
    fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        let sess = self.session();
        let hit = sess.outcome.hits.get(sess.selected);
        let key = hit.map(|h| (sess.id, sess.selected, h.path.clone()));
        if key == self.preview.key {
            return;
        }
        let (is_dir, is_image) = match hit {
            Some(h) => (h.is_dir, is_image_path(&h.name)),
            None => (false, false),
        };
        self.preview.key = key;
        self.preview.is_dir = is_dir;
        self.preview.is_image = is_image;
        self.preview.text = None;
        let Some((_, _, path)) = self.preview.key.clone() else {
            return;
        };
        if is_dir || is_image {
            return;
        }
        let key_path = self.preview.key.as_ref().unwrap().2.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { fs_core::content::read_text_preview(&path, PREVIEW_MAX_BYTES) })
                .await;
            let _ = this.update(cx, |app, cx| {
                // 快速切换选中时丢弃过期读取（预览仍指向同一文件才回填）。
                if app
                    .preview
                    .key
                    .as_ref()
                    .is_some_and(|(_, _, p)| *p == key_path)
                {
                    app.preview.text = Some(
                        result.ok_or_else(|| "二进制文件或读取失败，无法预览文本".to_string()),
                    );
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 预览面板：元数据 + 文本 / 图片预览。
    fn preview_panel(
        &self,
        entity: Entity<Self>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let sess = self.session();
        let hit = sess.outcome.hits.get(sess.selected);
        let name = hit.map(|h| h.name.clone()).unwrap_or_default();
        let path = hit.map(|h| h.path.clone()).unwrap_or_default();
        let ext = hit
            .filter(|h| !h.is_dir)
            .and_then(|h| h.name.rsplit_once('.'))
            .filter(|(stem, ext)| !stem.is_empty() && !ext.is_empty())
            .map(|(_, e)| e.to_ascii_uppercase())
            .unwrap_or_else(|| "文件".into());

        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(10.))
            .py(px(8.))
            .child(if let Some(h) = hit {
                Icon::new(hit_icon(h))
                    .small()
                    .text_color(if h.is_dir { DIR_COLOR } else { FILE_COLOR })
                    .into_any_element()
            } else {
                div().into_any_element()
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(13.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.foreground)
                    .child(SharedString::from(name.clone())),
            )
            .child(
                div()
                    .id("close-preview")
                    .px(px(6.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .hover(|s| s.bg(theme.border))
                    .child("×")
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |app, cx| app.set_preview_visible(false, cx));
                    }),
            );

        let meta = |label: &'static str, value: String| {
            div()
                .flex()
                .flex_row()
                .gap_2()
                .text_size(px(12.))
                .child(
                    div()
                        .w(px(52.))
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(theme.foreground)
                        .child(SharedString::from(value)),
                )
        };

        let mut meta_col = div().flex().flex_col().gap_1().px(px(10.)).pb(px(8.));
        meta_col = meta_col
            .child(meta("路径", path.clone()))
            .when_some(
                hit.filter(|h| !h.is_dir).map(|h| h.size),
                |col, size| col.child(meta("大小", util::human_size(size))),
            )
            .when_some(
                hit.filter(|h| h.mtime != 0).map(|h| h.mtime),
                |col, mtime| col.child(meta("修改", util::format_unix_time(mtime))),
            )
            .child(meta("类型", if hit.is_some_and(|h| h.is_dir) { "目录".into() } else { ext }));

        let mut body = div()
            .id("preview-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(10.))
            .pb(px(10.))
            .text_size(px(12.))
            .text_color(theme.muted_foreground);
        if hit.is_none() {
            body = body.child("在结果列表中选择一项查看详情");
        } else if self.preview.is_dir {
            body = body.child("目录没有文件预览；双击打开或右键「打开所在文件夹」");
        } else if self.preview.is_image {
            body = body.child(
                img(PathBuf::from(&path))
                    .max_w_full()
                    .max_h(px(420.))
                    .text_color(theme.muted_foreground),
            );
        } else {
            match &self.preview.text {
                None => body = body.child("正在读取…"),
                Some(Ok(text)) => {
                    let truncated = text.len() as u64 >= PREVIEW_MAX_BYTES;
                    body = body
                        .text_color(theme.foreground)
                        .child(SharedString::from(text.clone()))
                        .when(truncated, |b| {
                            b.child(div().pt(px(8.)).text_color(theme.muted_foreground).child(
                                format!("仅显示前 {} KB", PREVIEW_MAX_BYTES / 1024),
                            ))
                        });
                }
                Some(Err(err)) => body = body.child(SharedString::from(err.clone())),
            }
        }

        div()
            .flex()
            .flex_col()
            .h_full()
            .min_w_0()
            .overflow_hidden()
            .bg(theme.secondary)
            .border_l_1()
            .border_color(theme.border)
            .child(header)
            .child(meta_col)
            .child(div().h(px(1.)).bg(theme.border))
            .child(body)
    }

    // ---------- 拖入 ----------

    /// 外部文件拖入：设置面板打开时把路径追加进「索引目录」；否则把首个路径
    /// 转成 `in:` 查询词（文件取其父目录），替换已有 in:/path: 词。
    fn handle_drop(
        &mut self,
        paths: &Arc<Vec<PathBuf>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        if self.show_settings {
            let mut cur = self.settings_roots.read(cx).value().to_string();
            for p in paths.iter() {
                cur.push('\n');
                cur.push_str(&p.to_string_lossy());
            }
            self.settings_roots.update(cx, |state, cx| {
                state.set_value(&cur, window, cx);
            });
            window.push_notification(Notification::success("已把拖入路径加入索引目录"), cx);
            return;
        }
        // 多路径拖入：每个路径取目录（文件取父目录），去重保序，
        // 组合为多个 `in:` 词（查询层多目录 OR，任一命中即通过）。
        let mut dirs: Vec<String> = Vec::new();
        for p in paths.iter() {
            let d = if p.is_dir() {
                p.clone()
            } else {
                p.parent()
                    .map(|x| x.to_path_buf())
                    .unwrap_or_else(|| p.clone())
            };
            let s = d.to_string_lossy().to_string();
            if !dirs.contains(&s) {
                dirs.push(s);
            }
        }
        let tokens: Vec<String> = dirs
            .iter()
            .map(|d| quote_token(&format!("in:{d}")))
            .collect();
        // 引号感知分词，避免拆散已有的带引号 token。
        let terms: Vec<String> = query::split_tokens(&self.session().query_text)
            .into_iter()
            .map(|t| t.to_string())
            .filter(|t| {
                let low = t.to_ascii_lowercase();
                !low.starts_with("in:") && !low.starts_with("path:")
            })
            .collect();
        let new_query = format!("{} {}", terms.join(" "), tokens.join(" "))
            .trim()
            .to_string();
        self.session_mut().query_text = new_query.clone();
        self.query_input.update(cx, |state, cx| {
            state.set_value(&new_query, window, cx);
        });
        if self.maybe_search(cx) {
            cx.notify();
        }
    }

    fn save_window_size(&mut self, window: &mut Window) {
        if self.last_size_save.elapsed() < Duration::from_secs(3) {
            return;
        }
        let viewport = window.viewport_size();
        let (w, h) = (f32::from(viewport.width), f32::from(viewport.height));
        if w < 660.0 || h < 420.0 {
            return;
        }
        let changed = self
            .config
            .window_size
            .map(|s| (s[0] - w).abs() > 4.0 || (s[1] - h).abs() > 4.0)
            .unwrap_or(true);
        let width_changed = self
            .config
            .preview_width
            .map(|s| (s - self.preview_width).abs() > 1.0)
            .unwrap_or(true);
        if changed || width_changed {
            self.config.window_size = Some([w, h]);
            self.config.preview_width = Some(self.preview_width);
            let _ = self.config.save();
            self.last_size_save = Instant::now();
        }
    }

    fn open_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_roots.update(cx, |state, cx| {
            state.set_value(self.config.roots.join("\n"), window, cx);
        });
        self.settings_excludes.update(cx, |state, cx| {
            state.set_value(self.config.excludes.join("\n"), window, cx);
        });
        self.settings_limit.update(cx, |state, cx| {
            state.set_value(self.config.limit.to_string(), window, cx);
        });
        self.settings_skip_system = self.config.skip_system_dirs;
        self.settings_use_mft = self.config.use_mft;
        self.settings_theme = ThemeChoice::parse(&self.config.theme);
        self.settings_show_size = self.config.show_size_col;
        self.settings_show_mtime = self.config.show_mtime_col;
        self.settings_show_path = self.config.show_path_col;
        self.settings_autostart = self.config.launch_on_startup;
        self.settings_close_to_tray = self.config.close_to_tray;
        let hotkey_text = self.config.hotkey.clone();
        self.settings_hotkey.update(cx, |state, cx| {
            state.set_value(hotkey_text, window, cx);
        });
        self.show_settings = true;
        cx.notify();
    }

    fn save_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let roots_text = self.settings_roots.read(cx).value().to_string();
        let excludes_text = self.settings_excludes.read(cx).value().to_string();
        let limit_text = self.settings_limit.read(cx).value().to_string();
        let roots: Vec<String> = roots_text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.replace('/', "\\"))
            .collect();
        if roots.is_empty() {
            window.push_notification(Notification::warning("至少需要一个索引目录"), cx);
            return;
        }
        let excludes: Vec<String> = excludes_text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.replace('/', "\\"))
            .collect();
        let limit = limit_text
            .trim()
            .parse::<usize>()
            .unwrap_or(self.config.limit);
        let hotkey_text = self.settings_hotkey.read(cx).value().trim().to_string();
        if let Err(err) = platform::parse_hotkey(&hotkey_text) {
            window.push_notification(Notification::warning(format!("全局热键无效: {err}")), cx);
            return;
        }
        let mut config = self.store.config_snapshot();
        config.roots = roots;
        config.excludes = excludes;
        config.skip_system_dirs = self.settings_skip_system;
        config.limit = limit.clamp(50, 5000);
        config.fuzzy = self.session().fuzzy;
        config.use_mft = self.settings_use_mft;
        config.theme = self.settings_theme.as_str().to_string();
        config.show_size_col = self.settings_show_size;
        config.show_mtime_col = self.settings_show_mtime;
        config.show_path_col = self.settings_show_path;
        config.hotkey = hotkey_text;
        config.launch_on_startup = self.settings_autostart;
        config.close_to_tray = self.settings_close_to_tray;
        self.use_mft = self.settings_use_mft;
        *self.store.config.write() = config.clone();
        self.limit = config.limit;
        self.config = config.clone();
        if let Err(err) = config.save() {
            window.push_notification(Notification::error(format!("配置保存失败: {err}")), cx);
        }
        // 热键与开机自启即时生效（换键时内部自动注销旧线程）。
        let toggle: Arc<dyn Fn() + Send + Sync> = Arc::new(platform::toggle_main_window);
        if let Err(err) = platform::register_global_hotkey(&config.hotkey, toggle) {
            window.push_notification(Notification::warning(format!("全局热键注册失败: {err}")), cx);
        }
        if let Err(err) = platform::set_launch_on_startup(config.launch_on_startup) {
            window.push_notification(Notification::error(format!("开机自启设置失败: {err}")), cx);
        }
        // 关闭按钮行为立即生效（供 on_window_should_close 回调读取）。
        CLOSE_TO_TRAY.store(self.settings_close_to_tray, Ordering::Relaxed);
        self.store.rebuild(None);
        self.show_settings = false;
        // 主题选择即时生效（跟随系统按当前注册表值解析一次）。
        Theme::change(self.settings_theme.resolve(), None, cx);
        window.push_notification(Notification::success("已开始重建索引"), cx);
        cx.notify();
    }

    fn rebuild_index(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.store.rebuild(None);
        window.push_notification(Notification::info("正在重建索引…"), cx);
        cx.notify();
    }

    /// 诊断页：后台读缓存文件大小（索引代数变化或尚未读到时重新读）。
    fn refresh_diag_cache(&mut self, cx: &mut Context<Self>) {
        if self.diag_cache_pending {
            return;
        }
        let generation = self.store.generation.load(Ordering::Relaxed);
        if let Some((_, cached_gen)) = self.diag_cache {
            if cached_gen == generation {
                return;
            }
        }
        self.diag_cache_pending = true;
        let path = store::cache_index_path();
        cx.spawn(async move |this, cx| {
            let size = cx
                .background_executor()
                .spawn(async move { std::fs::metadata(&path).map(|m| m.len()).ok() })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.diag_cache = size.map(|bytes| (bytes, generation));
                app.diag_cache_pending = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// 诊断页：清空索引缓存（删除快照文件；不影响内存中的索引，下次启动全量扫描）。
    fn clear_cache(&mut self, cx: &mut Context<Self>) {
        let path = store::cache_index_path();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { std::fs::remove_file(&path) })
                .await;
            let _ = this.update(cx, |app, cx| {
                let message = match &result {
                    Ok(()) => "缓存已清空，下次启动将全量扫描".to_string(),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        "缓存文件不存在，无需清空".to_string()
                    }
                    Err(err) => format!("清空缓存失败: {err}"),
                };
                app.diag_message = Some(message);
                if result.is_ok() {
                    app.diag_cache = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 诊断页：索引状态与缓存信息的只读展示 + 重建/清空缓存操作。
    fn diag_content(
        &self,
        cx: &mut Context<Self>,
        entity: Entity<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let stats = self.store.stats.read().clone();
        let status = self.store.status.read().clone();
        let snapshot_id = self.store.read_index(|i| i.snapshot_id);
        let roots = self.config.root_paths();

        let meta = |label: &'static str, value: String| {
            div()
                .flex()
                .flex_row()
                .gap_2()
                .text_size(px(12.))
                .child(
                    div()
                        .w(px(88.))
                        .flex_shrink_0()
                        .text_color(theme.muted_foreground)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(theme.foreground)
                        .child(SharedString::from(value)),
                )
        };

        let built_secs = stats
            .built_at
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs().min(u32::MAX as u64) as u32);
        let cache_line = match self.diag_cache {
            Some((bytes, _)) => format!(
                "{} · {}",
                util::human_size(bytes),
                store::cache_index_path().display()
            ),
            None if self.diag_cache_pending => "读取中…".to_string(),
            None => "缓存文件不存在".to_string(),
        };

        let section = |title: &'static str, rows: Vec<AnyElement>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .child(title),
                )
                .children(rows)
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .px(px(14.))
            .py(px(10.))
            .gap_2()
            .child(self.diag_toolbar(cx, entity))
            .child(
                div()
                    .id("diag-body")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap_3()
                    .child(
                        section("运行状态", {
                            let mut rows = vec![
                                meta("阶段", phase_label(status.phase).to_string()).into_any_element(),
                            ];
                            if let Some(err) = &status.error {
                                rows.push(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(theme.danger)
                                        .child(SharedString::from(err.clone()))
                                        .into_any_element(),
                                );
                            }
                            if !status.message.is_empty() {
                                rows.push(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(theme.muted_foreground)
                                        .child(SharedString::from(status.message.clone()))
                                        .into_any_element(),
                                );
                            }
                            rows.push(
                                meta(
                                    "条目",
                                    format!(
                                        "{}（目录 {}）",
                                        util::thousands(stats.entries),
                                        util::thousands(stats.dirs)
                                    ),
                                )
                                .into_any_element(),
                            );
                            rows.push(
                                meta(
                                    "内存占用",
                                    util::human_size(stats.memory_bytes as u64),
                                )
                                .into_any_element(),
                            );
                            rows.push(
                                meta(
                                    "实时监听",
                                    if stats.watching { "开启" } else { "关闭" }.to_string(),
                                )
                                .into_any_element(),
                            );
                            rows
                        }),
                    )
                    .child(
                        section("构建与缓存", {
                            vec![
                                meta(
                                    "索引来源",
                                    source_label(stats.source).to_string(),
                                )
                                .into_any_element(),
                                meta(
                                    "USN 回放",
                                    usn_label(stats.journal_fresh, stats.update_batches),
                                )
                                .into_any_element(),
                                meta(
                                    "上次构建",
                                    format!(
                                        "耗时 {}{}",
                                        util::human_duration(stats.build_time),
                                        built_secs
                                            .map(|s| format!("，{}", util::format_unix_time(s)))
                                            .unwrap_or_default(),
                                    ),
                                )
                                .into_any_element(),
                                meta("快照 id", snapshot_id.to_string()).into_any_element(),
                                meta("缓存文件", cache_line).into_any_element(),
                            ]
                        }),
                    )
                    .child(
                        section(
                            "索引目录",
                            roots
                                .iter()
                                .map(|r| meta("", r.display().to_string()).into_any_element())
                                .collect(),
                        ),
                    ),
            )
            .when_some(self.diag_message.clone(), |d, msg| {
                d.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.success)
                        .child(SharedString::from(msg)),
                )
            })
    }

    fn diag_toolbar(
        &self,
        cx: &mut Context<Self>,
        entity: Entity<Self>,
    ) -> impl IntoElement + use<> {
        let busy = self.store.is_busy();
        let muted = cx.theme().muted_foreground;

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(
                Button::new("diag-rebuild")
                    .label(if busy { "重建中…" } else { "重建索引" })
                    .ghost()
                    .small()
                    .loading(busy)
                    .disabled(busy)
                    .on_click({
                        let entity = entity.clone();
                        move |_, window, cx| {
                            entity.update(cx, |app, cx| {
                                app.rebuild_index(window, cx);
                            })
                        }
                    }),
            )
            .child(
                Button::new("diag-clear-cache")
                    .label("清空缓存")
                    .ghost()
                    .small()
                    .disabled(busy)
                    .on_click({
                        let entity = entity.clone();
                        move |_, _, cx| {
                            entity.update(cx, |app, cx| {
                                app.clear_cache(cx);
                            })
                        }
                    }),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(muted)
                    .child("重建重新扫描全部索引目录；清空缓存只删除快照文件，下次启动全量扫描"),
            )
    }

    fn relaunch_elevated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match platform::relaunch_elevated() {
            Ok(()) => window.remove_window(),
            Err(err) => {
                window.push_notification(Notification::error(format!("提权失败: {err}")), cx)
            }
        }
    }

    // ---------- disk cleanup ----------

    fn start_clean_scan(&mut self) {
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
    }

    /// Poll the background scan/delete channels. Returns true while work is
    /// still pending so the ticker keeps repainting.
    fn poll_clean(&mut self) -> bool {
        let mut pending = false;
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
                Err(TryRecvError::Empty) => pending = true,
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
                Err(TryRecvError::Empty) => pending = true,
                Err(TryRecvError::Disconnected) => {
                    self.clean.deleting = false;
                    self.clean.delete_rx = None;
                }
            }
        }
        pending
    }

    fn selected_bytes(&self, report: &CleanReport) -> u64 {
        report
            .junk
            .iter()
            .filter(|hit| self.clean.selected.contains(&hit.id))
            .map(|hit| hit.bytes)
            .sum()
    }

    fn start_delete(&mut self) {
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
    }
}

impl Render for SearchApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.save_window_size(window);
        if self.tab == Tab::Clean {
            self.poll_clean();
        }
        if self.tab == Tab::Diag {
            self.refresh_diag_cache(cx);
        }

        let entity = cx.entity();

        div()
            .id("root")
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .on_action({
                let entity = entity.clone();
                move |_: &FocusSearch, window, cx| {
                    entity.update(cx, |app, cx| app.focus_search(window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &NavDown, _, cx| {
                    entity.update(cx, |app, cx| {
                        if app.history_open {
                            app.history_nav(1, cx);
                        } else {
                            app.navigate(1, cx);
                        }
                    });
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &NavUp, _, cx| {
                    entity.update(cx, |app, cx| {
                        if app.history_open {
                            app.history_nav(-1, cx);
                        } else {
                            app.navigate(-1, cx);
                        }
                    });
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &NavPageDown, _, cx| {
                    entity.update(cx, |app, cx| app.navigate(10, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &NavPageUp, _, cx| {
                    entity.update(cx, |app, cx| app.navigate(-10, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &ClearQuery, window, cx| {
                    entity.update(cx, |app, cx| app.clear_query(window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &OpenSelected, window, cx| {
                    entity.update(cx, |app, cx| {
                        if app.history_open {
                            app.history_confirm(window, cx);
                        } else {
                            let index = app.session().selected;
                            app.perform_open(index, window, cx);
                        }
                    });
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &RevealSelected, window, cx| {
                    entity.update(cx, |app, cx| {
                        let index = app.session().selected;
                        app.perform_reveal(index, window, cx);
                    });
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &CopySelected, window, cx| {
                    entity.update(cx, |app, cx| {
                        let index = app.session().selected;
                        app.copy_path(index, window, cx);
                    });
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &NewSessionTab, window, cx| {
                    entity.update(cx, |app, cx| app.new_session(window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &CloseSessionTab, window, cx| {
                    entity.update(cx, |app, cx| app.close_session(window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &NextSessionTab, window, cx| {
                    entity.update(cx, |app, cx| app.switch_session_delta(1, window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &PrevSessionTab, window, cx| {
                    entity.update(cx, |app, cx| app.switch_session_delta(-1, window, cx));
                }
            })
            // Ctrl+1..9 恢复收藏查询（收藏不足 N 条时忽略）。
            .on_action({
                let entity = entity.clone();
                move |_: &Pinned1, window, cx| {
                    entity.update(cx, |app, cx| app.select_pinned(0, window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &Pinned2, window, cx| {
                    entity.update(cx, |app, cx| app.select_pinned(1, window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &Pinned3, window, cx| {
                    entity.update(cx, |app, cx| app.select_pinned(2, window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &Pinned4, window, cx| {
                    entity.update(cx, |app, cx| app.select_pinned(3, window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &Pinned5, window, cx| {
                    entity.update(cx, |app, cx| app.select_pinned(4, window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &Pinned6, window, cx| {
                    entity.update(cx, |app, cx| app.select_pinned(5, window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &Pinned7, window, cx| {
                    entity.update(cx, |app, cx| app.select_pinned(6, window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &Pinned8, window, cx| {
                    entity.update(cx, |app, cx| app.select_pinned(7, window, cx));
                }
            })
            .on_action({
                let entity = entity.clone();
                move |_: &Pinned9, window, cx| {
                    entity.update(cx, |app, cx| app.select_pinned(8, window, cx));
                }
            })
            // 点击浮层外任意位置关闭历史下拉（浮层容器内点击已 stop_propagation）。
            .on_mouse_down(MouseButton::Left, {
                let entity = entity.clone();
                move |_, _, cx| {
                    entity.update(cx, |app, cx| {
                        if app.history_open {
                            app.history_open = false;
                            app.history_sel = None;
                            cx.notify();
                        }
                    })
                }
            })
            // 外部文件拖入：设置面板打开时追加索引目录，否则转为 in: 查询词。
            .on_drop({
                let entity = entity.clone();
                move |paths: &Arc<Vec<PathBuf>>, window, cx| {
                    entity.update(cx, |app, cx| app.handle_drop(paths, window, cx));
                }
            })
            .child(self.title_bar(cx, entity.clone()))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(match self.tab {
                        Tab::Search => self.search_content(cx, entity.clone()).into_any_element(),
                        Tab::Clean => self.clean_content(cx, entity.clone()).into_any_element(),
                        Tab::Diag => self.diag_content(cx, entity.clone()).into_any_element(),
                    })
                    .when(self.show_settings, |d| {
                        d.child(self.settings_panel(cx).into_any_element())
                    }),
            )
            .child(self.status_bar(cx))
            .when(self.clean.confirm, |d| {
                d.child(self.confirm_overlay(cx, entity.clone()))
            })
    }
}

impl SearchApp {
    fn title_bar(&self, cx: &mut Context<Self>, entity: Entity<Self>) -> impl IntoElement + use<> {
        TitleBar::new()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().foreground)
                            .child("文件搜索"),
                    )
                    .child(self.tab_button("tab-search", "搜索", Tab::Search, entity.clone()))
                    .child(self.tab_button("tab-clean", "磁盘清理", Tab::Clean, entity.clone()))
                    .child(self.tab_button("tab-diag", "诊断", Tab::Diag, entity)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .pr(px(8.))
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child("磁盘清理只统计，不自动删除"),
                    ),
            )
    }

    fn tab_button(
        &self,
        id: &'static str,
        label: &'static str,
        tab: Tab,
        entity: Entity<Self>,
    ) -> impl IntoElement + use<> {
        let current = self.tab;
        Button::new(id)
            .label(label)
            .ghost()
            .small()
            .selected(current == tab)
            .on_click(move |_, _, cx| {
                entity.update(cx, |app, cx| {
                    app.tab = tab;
                    cx.notify();
                })
            })
    }

    fn search_content(
        &self,
        cx: &mut Context<Self>,
        entity: Entity<Self>,
    ) -> impl IntoElement + use<> {
        let busy = self.store.is_busy();
        let warning = cx.theme().warning;

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .px(px(14.))
            .py(px(10.))
            .gap_2()
            .child(self.session_tabs(cx, entity.clone()))
            .child(
                // search row（relative 供历史下拉 anchored 定位）
                div()
                    .relative()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        Input::new(&self.query_input)
                            .cleanable(true)
                            .with_size(Size::Large)
                            .flex_grow(1.)
                            .max_w_full(),
                    )
                    .child(
                        Button::new("toggle-history")
                            .label("历史")
                            .ghost()
                            .selected(self.history_open)
                            .on_click({
                                let entity = entity.clone();
                                move |_, window, cx| {
                                    entity.update(cx, |app, cx| {
                                        app.toggle_history(window, cx);
                                    })
                                }
                            }),
                    )
                    .child(
                        Button::new("open-settings").label("设置").on_click({
                            let entity = entity.clone();
                            move |_, window, cx| {
                                entity.update(cx, |app, cx| {
                                    app.open_settings(window, cx);
                                })
                            }
                        }),
                    )
                    .when(self.history_open, |d| {
                        d.child(self.history_dropdown(entity.clone(), cx))
                    }),
            )
            .child(
                // filter row
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(self.kind_button("kind-any", "全部", Kind::Any, entity.clone()))
                    .child(self.kind_button("kind-file", "文件", Kind::File, entity.clone()))
                    .child(self.kind_button("kind-dir", "文件夹", Kind::Dir, entity.clone()))
                    .child(
                        Checkbox::new("fuzzy")
                            .checked(self.session().fuzzy)
                            .label("模糊匹配")
                            .on_click({
                                let entity = entity.clone();
                                move |checked, _, cx| {
                                    entity.update(cx, |app, cx| {
                                        app.session_mut().fuzzy = *checked;
                                        app.config.fuzzy = *checked;
                                        let _ = app.config.save();
                                        if app.maybe_search(cx) {
                                            cx.notify();
                                        }
                                    })
                                }
                            }),
                    )
                    .child(self.sort_button("sort-score", "相关度", SortKey::Score, entity.clone()))
                    .child(self.sort_button("sort-name", "名称", SortKey::Name, entity.clone()))
                    .child(self.sort_button("sort-size", "大小", SortKey::Size, entity.clone()))
                    .child(self.sort_button("sort-mtime", "时间", SortKey::Mtime, entity.clone()))
                    .child(self.group_button(entity.clone()))
                    .child({
                        let entity = entity.clone();
                        Button::new("toggle-preview")
                            .label("预览")
                            .ghost()
                            .small()
                            .selected(self.preview.visible)
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |app, cx| {
                                    app.set_preview_visible(!app.preview.visible, cx);
                                })
                            })
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("rebuild")
                            .label("重建索引")
                            .small()
                            .loading(busy)
                            .disabled(busy)
                            .on_click({
                                let entity = entity.clone();
                                move |_, window, cx| {
                                    entity.update(cx, |app, cx| {
                                        app.rebuild_index(window, cx);
                                    })
                                }
                            }),
                    ),
            )
            .when(self.use_mft && !self.elevated, |d| {
                let entity = entity.clone();
                d.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(12.))
                                .text_color(warning)
                                .child(
                                    "当前为普通权限，使用目录遍历索引；以管理员身份重启可启用 NTFS MFT 秒级索引。",
                                ),
                        )
                        .child(
                            Button::new("elevate")
                                .label("以管理员身份重启")
                                .ghost()
                                .small()
                                .on_click(move |_, window, cx| {
                                    entity.update(cx, |app, cx| {
                                        app.relaunch_elevated(window, cx);
                                    })
                                }),
                        ),
                )
            })
            .child(
                // 结果区 + 可调宽预览面板（水平分割，拖动分隔条调宽）
                div()
                    .flex_1()
                    .min_h_0()
                    .when(self.preview.visible, |d| {
                        d.child(
                            h_resizable("results-split")
                                .child(
                                    resizable_panel()
                                        .child(self.results_area(cx))
                                        .size_range(px(420.)..px(200000.)),
                                )
                                .child(
                                    resizable_panel()
                                        .child(self.preview_panel(entity.clone(), cx))
                                        .size(px(self.preview_width))
                                        .size_range(px(220.)..px(100000.)),
                                )
                                .on_resize({
                                    let entity = entity.clone();
                                    move |state, _window, cx| {
                                        // 预览面板是组内第 2 个（下标 1）；只更新
                                        // 内存，落盘走下面的去抖定时器（拖动结束后
                                        // 窗口静止不再渲染，save_window_size 的
                                        // 3 秒节流会错过最后一帧，必须主动保存）。
                                        let width = state
                                            .read(cx)
                                            .sizes()
                                            .get(1)
                                            .map(|p| f32::from(*p))
                                            .unwrap_or(320.);
                                        entity.update(cx, |app, cx| {
                                            app.preview_width = width;
                                            if app.preview_save_pending {
                                                return;
                                            }
                                            app.preview_save_pending = true;
                                            cx.spawn(async move |this, cx| {
                                                cx.background_executor()
                                                    .timer(Duration::from_secs(2))
                                                    .await;
                                                let _ = this.update(cx, |app, _cx| {
                                                    app.preview_save_pending = false;
                                                    app.config.preview_width =
                                                        Some(app.preview_width);
                                                    let _ = app.config.save();
                                                });
                                            })
                                            .detach();
                                        });
                                    }
                                }),
                        )
                    })
                    .when(!self.preview.visible, |d| d.child(self.results_area(cx))),
            )
    }

    /// 会话标签条：每个搜索会话一个 chip，末尾是「新建」按钮。
    fn session_tabs(&self, cx: &mut Context<Self>, entity: Entity<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .overflow_hidden();
        for (i, s) in self.sessions.iter().enumerate() {
            let theme = theme.clone();
            let active = i == self.active;
            let label = SharedString::from(s.label());
            let switch_entity = entity.clone();
            let close_entity = entity.clone();
            row = row.child(
                div()
                    .id(SharedString::from(format!("session-tab-{i}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .overflow_hidden()
                    .text_size(px(12.))
                    .map({
                        let theme = theme.clone();
                        move |d| {
                            if active {
                                d.bg(theme.secondary).text_color(theme.foreground)
                            } else {
                                d.text_color(theme.muted_foreground)
                                    .hover(|s| s.bg(theme.secondary))
                            }
                        }
                    })
                    .on_click(move |_, window, cx| {
                        switch_entity.update(cx, |app, cx| {
                            app.switch_session(i, window, cx);
                        })
                    })
                    .child(
                        div()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .max_w(px(140.))
                            .child(label),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("session-tab-close-{i}")))
                            .px(px(3.))
                            .rounded(px(3.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.border))
                            .child("×")
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                close_entity.update(cx, |app, cx| {
                                    app.close_session_at(i, window, cx);
                                })
                            }),
                    ),
            );
        }
        let new_entity = entity;
        row.child(
            div()
                .id("session-tab-new")
                .px(px(6.))
                .py(px(3.))
                .rounded(px(4.))
                .cursor_pointer()
                .text_size(px(12.))
                .text_color(theme.muted_foreground)
                .hover(|s| s.bg(theme.secondary))
                .child("＋")
                .on_click(move |_, window, cx| {
                    new_entity.update(cx, |app, cx| {
                        app.new_session(window, cx);
                    })
                }),
        )
    }

    fn kind_button(
        &self,
        id: &'static str,
        label: &'static str,
        kind: Kind,
        entity: Entity<Self>,
    ) -> impl IntoElement + use<> {
        let current = self.session().kind_filter;
        Button::new(id)
            .label(label)
            .ghost()
            .small()
            .selected(current == kind)
            .on_click(move |_, _, cx| {
                entity.update(cx, |app, cx| {
                    app.session_mut().kind_filter = kind;
                    if app.maybe_search(cx) {
                        cx.notify();
                    }
                })
            })
    }

    /// 排序按钮：选中后点击在自然方向（↓ 大/新在前）与反向（↑）间切换。
    fn sort_button(
        &self,
        id: &'static str,
        label: &'static str,
        key: SortKey,
        entity: Entity<Self>,
    ) -> impl IntoElement + use<> {
        let active = self.session().sort.key == key;
        let label = if active {
            let arrow = if self.session().sort.reverse { "↑" } else { "↓" };
            format!("{label} {arrow}")
        } else {
            label.to_string()
        };
        Button::new(id)
            .label(label)
            .ghost()
            .small()
            .selected(active)
            .on_click(move |_, _, cx| {
                entity.update(cx, |app, cx| {
                    let s = app.session_mut();
                    if s.sort.key == key {
                        s.sort.reverse = !s.sort.reverse;
                    } else {
                        s.sort = SortSpec {
                            key,
                            reverse: false,
                        };
                    }
                    if app.maybe_search(cx) {
                        cx.notify();
                    }
                })
            })
    }

    /// 分组切换按钮：循环 无 → 扩展名 → 目录。
    fn group_button(&self, entity: Entity<Self>) -> impl IntoElement + use<> {
        let label = match self.session().group_by {
            GroupBy::None => "分组: 无",
            GroupBy::Ext => "分组: 扩展名",
            GroupBy::Dir => "分组: 目录",
        };
        Button::new("group-by")
            .label(label)
            .ghost()
            .small()
            .selected(self.session().group_by != GroupBy::None)
            .on_click(move |_, _, cx| {
                entity.update(cx, |app, cx| {
                    app.session_mut().group_by = match app.session().group_by {
                        GroupBy::None => GroupBy::Ext,
                        GroupBy::Ext => GroupBy::Dir,
                        GroupBy::Dir => GroupBy::None,
                    };
                    app.rebuild_rows();
                    cx.notify();
                })
            })
    }

    fn results_area(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let phase = self.store.status.read().phase;
        let query_empty = self.session().query_text.trim().is_empty();
        let no_hits = self.session().outcome.hits.is_empty();

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .pt_1()
            .when(query_empty, |d| {
                d.child(if matches!(phase, Phase::Scanning | Phase::Loading) {
                    let status = self.store.status.read().clone();
                    empty_hint(
                        "正在扫描磁盘…",
                        format!("已发现 {} 项，稍后即可搜索", util::thousands(status.scanned)),
                    )
                    .into_any_element()
                } else {
                    empty_hint(
                        "输入关键词开始搜索",
                        "支持 ext:rs · size:>10mb · mtime:>7d · re:模式 · in:D:\\code · content:词 · sort:mtime · *.log · !排除".to_string(),
                    )
                    .into_any_element()
                })
            })
            .when(!query_empty && no_hits, |d| {
                let scanning = matches!(phase, Phase::Scanning | Phase::Loading);
                d.child(if self.session().content_pending {
                    empty_hint(
                        "正在搜索文件内容…",
                        "逐文件读取内容匹配关键词（UTF-8 / UTF-16 / GBK，二进制跳过）".to_string(),
                    )
                    .into_any_element()
                } else {
                    empty_hint(
                        "没有匹配的结果",
                        (if scanning {
                            "索引仍在构建中，完成后会自动刷新结果"
                        } else {
                            "试试更短的关键词，或开启模糊匹配"
                        })
                        .to_string(),
                    )
                    .into_any_element()
                })
            })
            .when(!query_empty && !self.session().regex_errors.is_empty(), |d| {
                let errs = self.session().regex_errors.join("；");
                d.child(
                    div()
                        .px(px(6.))
                        .pb(px(2.))
                        .text_size(px(12.))
                        .text_color(cx.theme().warning)
                        .child(format!("无效正则已忽略: {errs}")),
                )
            })
            .when(!query_empty && !no_hits, |d| {
                let total = self.session().outcome.total;
                let shown = self.session().outcome.hits.len();
                d.child(
                    div()
                        .px(px(6.))
                        .pb(px(2.))
                        .text_size(px(12.))
                        .text_color(cx.theme().muted_foreground)
                        .child(if total > shown {
                            format!(
                                "找到 {} 个结果（显示前 {}）",
                                util::thousands(total),
                                util::thousands(shown)
                            )
                        } else {
                            format!("找到 {} 个结果", util::thousands(total))
                        }),
                )
                .when(self.session().outcome.content_truncated, |d| {
                    d.child(
                        div()
                            .px(px(6.))
                            .pb(px(2.))
                            .text_size(px(12.))
                            .text_color(cx.theme().warning)
                            .child(format!(
                                "内容扫描达到预算（已读 {} 个文件），结果可能不完整；可加 ext:/in:/size: 或文件名关键词缩小范围",
                                util::thousands(self.session().outcome.content_scanned)
                            )),
                    )
                })
                .child(self.result_list(cx))
            })
    }

    fn result_list(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let entity = cx.entity();
        let theme = cx.theme().clone();
        let selected = self.session().selected;
        let total = self.session().group_rows.len();

        uniform_list("results", total, cx.processor(
            move |this: &mut SearchApp, range: std::ops::Range<usize>, _window, _cx| {
                let mut rows: Vec<gpui_kit::AnyElement> = Vec::new();
                for r in range {
                    let Some(GroupRow::Item(i)) = this.session().group_rows.get(r) else {
                        // 分组头行（不参与选中与点击）。
                        if let Some(GroupRow::Header(label)) = this.session().group_rows.get(r) {
                            let label = SharedString::from(label.clone());
                            rows.push(
                                div()
                                    .id(SharedString::from(format!("g{r}")))
                                    .h(ROW_HEIGHT)
                                    .flex()
                                    .items_center()
                                    .px(px(12.))
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.muted_foreground)
                                    .child(label)
                                    .into_any_element(),
                            );
                        }
                        continue;
                    };
                    let i = *i;
                    let Some(hit) = this.session().outcome.hits.get(i) else {
                        continue;
                    };
                    let is_dir = hit.is_dir;
                    let name = SharedString::from(hit.name.clone());
                    let parent = SharedString::from(util::parent_of(&hit.path));
                    // 匹配高亮区间：名称列按查询词条 + 拼音命中映射区间，内容
                    // 预览按 content 词（偏移加上「行N: 」前缀的字节长度）。
                    let name_ranges = query::merge_highlight_ranges({
                        let mut rs =
                            query::highlight_ranges(&hit.name, &this.session().searched_query);
                        rs.extend(hit.py_ranges.iter().map(|r| r.start as usize..r.end as usize));
                        rs
                    });
                    let (preview, preview_ranges) = match &hit.line {
                        Some(l) => {
                            let prefix = format!("行{}: ", l.no);
                            let off = prefix.len();
                            let mut text = prefix.clone();
                            text.push_str(&l.text);
                            let ranges = query::content_ranges(
                                &l.text,
                                &this.session().searched_query.content,
                            )
                            .into_iter()
                            .map(|rg| (rg.start + off)..(rg.end + off))
                            .collect();
                            (SharedString::from(text), ranges)
                        }
                        None => {
                            // 路径列：普通词条命中 + in:/path: 目录前缀高亮。
                            let ranges =
                                query::path_ranges(&parent, &this.session().searched_query);
                            (parent.clone(), ranges)
                        }
                    };
                    let tip = SharedString::from(match &hit.line {
                        Some(l) => format!("{}\n行{}: {}", hit.path, l.no, l.text),
                        None => hit.path.clone(),
                    });
                    // 结果列显隐（设置面板配置）。大小列目录不显示；mtime=0 无效不显示。
                    let show_path = this.config.show_path_col;
                    let show_size = this.config.show_size_col && !is_dir;
                    let show_mtime = this.config.show_mtime_col && hit.mtime != 0;
                    let size_text = util::human_size(hit.size);
                    let mtime_text = util::format_unix_time(hit.mtime);
                    let drag_path = hit.path.clone();
                    let click_entity = entity.clone();
                    let open_entity = entity.clone();
                    let reveal_entity = entity.clone();
                    let copy_entity = entity.clone();
                    let editor_entity = entity.clone();
                    let term_entity = entity.clone();
                    let name_entity = entity.clone();

                    rows.push(
                        div()
                            .id(i)
                            .h(ROW_HEIGHT)
                            .flex()
                            .flex_row()
                            .items_center()
                            .px(px(12.))
                            .rounded(px(4.))
                            .cursor_pointer()
                            .overflow_hidden()
                            .when(selected == i, |d| d.bg(SELECTED_BG))
                            .when(selected != i, |d| d.hover(|s| s.bg(theme.secondary)))
                            // 按下即启动拖出监视：保持按下并移动 → OLE 拖出到资源管理器。
                            .on_mouse_down(MouseButton::Left, move |_, _, _| {
                                platform::begin_drag_out(drag_path.clone());
                            })
                            .on_click(move |event: &ClickEvent, window, cx| {
                                click_entity.update(cx, |app, cx| {
                                    app.session_mut().selected = i;
                                    if event.click_count() >= 2 {
                                        app.perform_open(i, window, cx);
                                    } else {
                                        app.refresh_preview(cx);
                                        cx.notify();
                                    }
                                })
                            })
                            .tooltip(move |_, cx| {
                                cx.new(|_| Tooltip::new(tip.clone())).into()
                            })
                            .context_menu(move |menu: PopupMenu, _, _| {
                                menu.item(
                                    PopupMenuItem::new("打开").on_click({
                                        let entity = open_entity.clone();
                                        move |_, window, cx| {
                                            entity.update(cx, |app, cx| {
                                                app.perform_open(i, window, cx);
                                            })
                                        }
                                    }),
                                )
                                .item(
                                    PopupMenuItem::new("打开所在文件夹").on_click({
                                        let entity = reveal_entity.clone();
                                        move |_, window, cx| {
                                            entity.update(cx, |app, cx| {
                                                app.perform_reveal(i, window, cx);
                                            })
                                        }
                                    }),
                                )
                                .item(
                                    PopupMenuItem::new("用编辑器打开").on_click({
                                        let entity = editor_entity.clone();
                                        move |_, window, cx| {
                                            entity.update(cx, |app, cx| {
                                                app.open_with_editor(i, window, cx);
                                            })
                                        }
                                    }),
                                )
                                .item(
                                    PopupMenuItem::new("在终端中打开").on_click({
                                        let entity = term_entity.clone();
                                        move |_, window, cx| {
                                            entity.update(cx, |app, cx| {
                                                app.open_terminal(i, window, cx);
                                            })
                                        }
                                    }),
                                )
                                .item(
                                    PopupMenuItem::new("复制路径").on_click({
                                        let entity = copy_entity.clone();
                                        move |_, window, cx| {
                                            entity.update(cx, |app, cx| {
                                                app.copy_path(i, window, cx);
                                            })
                                        }
                                    }),
                                )
                                .item(
                                    PopupMenuItem::new("复制文件名").on_click({
                                        let entity = name_entity.clone();
                                        move |_, window, cx| {
                                            entity.update(cx, |app, cx| {
                                                app.copy_name(i, window, cx);
                                            })
                                        }
                                    }),
                                )
                            })
                            .child(
                                Icon::new(hit_icon(hit))
                                    .small()
                                    .text_color(if is_dir { DIR_COLOR } else { FILE_COLOR }),
                            )
                            .child(
                                div()
                                    .map(|d| {
                                        if show_path {
                                            d.w(relative(0.42)).min_w(px(110.))
                                        } else {
                                            d.flex_1()
                                        }
                                    })
                                    .mx(px(8.))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .child(styled_text(
                                        name,
                                        name_ranges,
                                        theme.font_family.clone(),
                                        px(14.),
                                        theme.foreground,
                                    )),
                            )
                            .when(show_path, |d| {
                                d.child(
                                    div()
                                        .flex_1()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(styled_text(
                                            preview,
                                            preview_ranges,
                                            theme.font_family.clone(),
                                            px(12.),
                                            theme.muted_foreground,
                                        )),
                                )
                            })
                            .when(show_size, |d| {
                                d.child(
                                    div()
                                        .min_w(px(72.))
                                        .justify_end()
                                        .text_size(px(12.))
                                        .text_color(theme.muted_foreground)
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(size_text.clone()),
                                )
                            })
                            .when(show_mtime, |d| {
                                d.child(
                                    div()
                                        .min_w(px(118.))
                                        .text_size(px(12.))
                                        .text_color(theme.muted_foreground)
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(mtime_text.clone()),
                                )
                            })
                            .into_any_element(),
                    );
                }
                rows
            },
        ))
        .track_scroll(&self.session().scroll_handle)
        .flex_1()
        .min_h_0()
    }

    fn settings_panel(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let secondary = cx.theme().secondary;
        let entity = cx.entity();

        div()
            .id("settings-scroll")
            .w(px(330.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .px(px(14.))
            .py(px(12.))
            .bg(secondary)
            .border_l_1()
            .border_color(border)
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("设置"),
                    )
                    .child({
                        let entity = entity.clone();
                        Button::new("close-settings")
                            .label("关闭")
                            .ghost()
                            .small()
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |app, cx| {
                                    app.show_settings = false;
                                    cx.notify();
                                })
                            })
                    }),
            )
            .child(field_label("索引目录（每行一个）", muted))
            .child(Textarea::new(&self.settings_roots).h(px(140.)))
            .child(field_label("排除目录（前缀匹配，每行一个）", muted))
            .child(Textarea::new(&self.settings_excludes).h(px(90.)))
            .child({
                let entity = entity.clone();
                Checkbox::new("skip-system")
                    .checked(self.settings_skip_system)
                    .label("跳过系统缓存目录 (WinSxS / servicing / Installer)")
                    .on_click(move |checked, _, cx| {
                        entity.update(cx, |app, cx| {
                            app.settings_skip_system = *checked;
                            cx.notify();
                        })
                    })
            })
            .child(field_label("结果列显示", muted))
            .child({
                let entity = entity.clone();
                Checkbox::new("show-size-col")
                    .checked(self.settings_show_size)
                    .label("大小列")
                    .on_click(move |checked, _, cx| {
                        entity.update(cx, |app, cx| {
                            app.settings_show_size = *checked;
                            cx.notify();
                        })
                    })
            })
            .child({
                let entity = entity.clone();
                Checkbox::new("show-mtime-col")
                    .checked(self.settings_show_mtime)
                    .label("修改时间列")
                    .on_click(move |checked, _, cx| {
                        entity.update(cx, |app, cx| {
                            app.settings_show_mtime = *checked;
                            cx.notify();
                        })
                    })
            })
            .child({
                let entity = entity.clone();
                Checkbox::new("show-path-col")
                    .checked(self.settings_show_path)
                    .label("路径 / 内容列（关闭后名称占满整行）")
                    .on_click(move |checked, _, cx| {
                        entity.update(cx, |app, cx| {
                            app.settings_show_path = *checked;
                            cx.notify();
                        })
                    })
            })
            .child({
                let entity = entity.clone();
                let label = if self.elevated {
                    "使用 NTFS MFT 快速索引（全盘约 1–2 秒）"
                } else {
                    "使用 NTFS MFT 快速索引（需管理员权限）"
                };
                Checkbox::new("use-mft")
                    .checked(self.settings_use_mft)
                    .label(label)
                    .on_click(move |checked, window, cx| {
                        entity.update(cx, |app, cx| {
                            app.settings_use_mft = *checked;
                            if *checked && !app.elevated {
                                window.push_notification(
                                    Notification::warning(
                                        "MFT 索引需要管理员权限：保存后请用「以管理员身份重启」",
                                    ),
                                    cx,
                                );
                            }
                            cx.notify();
                        })
                    })
            })
            .child({
                let entity = entity.clone();
                Checkbox::new("close-to-tray")
                    .checked(self.settings_close_to_tray)
                    .label("关闭按钮最小化到托盘（不退出，托盘菜单可退出）")
                    .on_click(move |checked, _, cx| {
                        entity.update(cx, |app, cx| {
                            app.settings_close_to_tray = *checked;
                            cx.notify();
                        })
                    })
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(field_label("最大结果数", muted))
                    .child(Input::new(&self.settings_limit).w(px(90.))),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(field_label("全局热键", muted))
                    .child(Input::new(&self.settings_hotkey).w(px(140.))),
            )
            .child(field_label("呼出/隐藏主窗口，如 ctrl+alt+f", muted))
            .child({
                let entity = entity.clone();
                Checkbox::new("launch-on-startup")
                    .checked(self.settings_autostart)
                    .label("开机自动启动")
                    .on_click(move |checked, _, cx| {
                        entity.update(cx, |app, cx| {
                            app.settings_autostart = *checked;
                            cx.notify();
                        })
                    })
            })
            .child({
                // 主题三态循环按钮（gpui-component 的 Select 为 delegate 黑盒，
                // 三选项用循环按钮更轻）。
                let entity = entity.clone();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(field_label("主题", muted))
                    .child(
                        Button::new("theme-choice")
                            .label(format!("{}（点击切换）", self.settings_theme.label()))
                            .ghost()
                            .small()
                            .on_click(move |_, _, cx| {
                                entity.update(cx, |app, cx| {
                                    app.settings_theme = app.settings_theme.next();
                                    cx.notify();
                                })
                            }),
                    )
            })
            .child({
                let entity = entity.clone();
                Button::new("save-settings")
                    .label("保存并重建索引")
                    .primary()
                    .on_click(move |_, window, cx| {
                        entity.update(cx, |app, cx| {
                            app.save_settings(window, cx);
                        })
                    })
            })
            .child(
                div()
                    .border_t_1()
                    .border_color(border)
                    .mt_1()
                    .text_size(px(11.))
                    .text_color(muted)
                    .child(format!("索引缓存\n{}", store::cache_index_path().display())),
            )
            .child(
                div()
                    .text_size(px(11.))
                    .text_color(muted)
                    .child(format!("配置文件\n{}", store::config_path().display())),
            )
    }

    /// 搜索历史/收藏下拉浮层（anchored 在搜索行下方）。
    fn history_dropdown(&self, entity: Entity<Self>, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let sel = self.history_sel;

        let mut list = div().flex().flex_col().gap(px(2.));
        if !self.config.pinned_queries.is_empty() {
            list = list.child(
                div()
                    .px(px(6.))
                    .pt(px(2.))
                    .text_size(px(11.))
                    .text_color(theme.muted_foreground)
                    .child("收藏（Ctrl+1..9）"),
            );
            for (i, text) in self.config.pinned_queries.iter().enumerate() {
                list = list.child(Self::history_entry_row(
                    &format!("pin-{i}"),
                    IconName::Pin,
                    text.clone(),
                    sel == Some(i),
                    true,
                    &theme,
                    entity.clone(),
                ));
            }
        }
        if !self.config.search_history.is_empty() {
            list = list.child(
                div()
                    .px(px(6.))
                    .pt(px(2.))
                    .text_size(px(11.))
                    .text_color(theme.muted_foreground)
                    .child("最近搜索"),
            );
            let base = self.config.pinned_queries.len();
            for (i, text) in self.config.search_history.iter().enumerate() {
                list = list.child(Self::history_entry_row(
                    &format!("hist-{i}"),
                    IconName::Clock,
                    text.clone(),
                    sel == Some(base + i),
                    false,
                    &theme,
                    entity.clone(),
                ));
            }
        }

        anchored()
            .position_mode(AnchoredPositionMode::Local)
            .anchor(Anchor::TopLeft)
            .position(point(px(0.), px(42.)))
            .child(
                div()
                    .id("history-pop")
                    .w(px(620.))
                    .max_h(px(340.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .bg(theme.background)
                    .border_1()
                    .border_color(theme.border)
                    .rounded(px(8.))
                    .p(px(6.))
                    .shadow_lg()
                    // 浮层内点击（含空白区）不触发 root 的「点外关闭」。
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(list),
            )
            .into_any_element()
    }

    /// 下拉里的单条查询行：图标 + 查询词 + 行尾钉住/取消钉住按钮。
    #[allow(clippy::too_many_arguments)]
    fn history_entry_row(
        base_id: &str,
        icon: IconName,
        text: String,
        selected: bool,
        is_pinned: bool,
        theme: &Theme,
        entity: Entity<Self>,
    ) -> AnyElement {
        let row = div()
            .id(SharedString::from(format!("row-{base_id}-{text}")))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(8.))
            .py(px(4.))
            .rounded(px(4.))
            .cursor_pointer()
            .map(|d| {
                if selected {
                    d.bg(SELECTED_BG)
                } else {
                    d.hover(|s| s.bg(theme.secondary))
                }
            })
            .on_mouse_down(MouseButton::Left, {
                let entity = entity.clone();
                let text = text.clone();
                move |_, window, cx| {
                    entity.update(cx, |app, cx| app.apply_query_entry(&text, window, cx));
                }
            })
            .child(
                Icon::new(icon)
                    .small()
                    .text_color(if is_pinned { MATCH_COLOR } else { DIM_TEXT }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(13.))
                    .child(text.clone()),
            );
        let (btn_icon, hint) = if is_pinned {
            (IconName::X, "取消收藏")
        } else {
            (IconName::Pin, "收藏")
        };
        row.child(
            div()
                .id(SharedString::from(format!("act-{base_id}-{text}")))
                .px(px(3.))
                .rounded(px(3.))
                .cursor_pointer()
                .text_color(theme.muted_foreground)
                .hover(|s| s.bg(theme.border))
                .tooltip(move |_, cx| cx.new(|_| Tooltip::new(SharedString::from(hint))).into())
                .child(Icon::new(btn_icon).small())
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    cx.stop_propagation();
                    if is_pinned {
                        entity.update(cx, |app, cx| app.unpin_entry(&text, cx));
                    } else {
                        entity.update(cx, |app, cx| app.pin_entry(&text, cx));
                    }
                }),
        )
        .into_any_element()
    }

    fn status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme().clone();
        let stats = self.store.stats.read().clone();
        let status = self.store.status.read().clone();

        let (dot_color, text) = match status.phase {
            Phase::Loading => (theme.warning, "正在加载索引缓存…".to_string()),
            Phase::Scanning => (
                theme.warning,
                format!(
                    "扫描中 {} 项 · {}",
                    util::thousands(status.scanned),
                    util::human_duration(status.elapsed)
                ),
            ),
            Phase::Error => (
                theme.danger,
                status.error.clone().unwrap_or_else(|| "错误".into()),
            ),
            Phase::Ready | Phase::Idle => (
                if stats.watching {
                    theme.success
                } else {
                    theme.warning
                },
                format!(
                    "已索引 {} 项 · {} 个目录 · {} · {}",
                    util::thousands(stats.entries),
                    util::thousands(stats.dirs),
                    if stats.watching { "实时监听" } else { "未监听" },
                    match stats.source {
                        IndexSource::Mft => "MFT",
                        IndexSource::Walker => "遍历",
                        IndexSource::Mixed => "混合",
                    }
                ),
            ),
        };

        let message = SharedString::from(status.message.clone());
        let has_message = !status.message.is_empty();
        let show_fallback = status.message.contains("回退");
        let fallback_tip = message.clone();

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px(px(14.))
            .py(px(6.))
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .child(
                div()
                    .size(px(7.))
                    .rounded_full()
                    .bg(dot_color)
                    .flex_shrink_0(),
            )
            .child(
                div()
                    .id("status-msg")
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .when(has_message, |d| {
                        d.tooltip(move |_, cx| {
                            cx.new(|_| Tooltip::new(message.clone())).into()
                        })
                    })
                    .child(text),
            )
            .when(show_fallback, |d| {
                d.child(
                    div()
                        .id("mft-fallback")
                        .text_size(px(11.))
                        .text_color(theme.warning)
                        .tooltip(move |_, cx| {
                            cx.new(|_| Tooltip::new(fallback_tip.clone())).into()
                        })
                        .child("MFT 回退"),
                )
            })
            .when(
                status.phase == Phase::Error && status.error.is_some(),
                |d| {
                    let err = SharedString::from(status.error.clone().unwrap_or_default());
                    d.child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme.danger)
                            .child(err),
                    )
                },
            )
            .child(div().flex_1())
            .children(self.pinyin_badge(cx))
            .children(self.content_badge(cx))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "结果 {} · 搜索 {}",
                        util::thousands(self.session().outcome.hits.len()),
                        util::human_duration(self.session().outcome.elapsed)
                    )),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme.muted_foreground)
                    .child(format!("内存 {}", util::human_size(stats.memory_bytes as u64))),
            )
            .when_some(stats.built_at, |d, t| {
                let secs = t
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as u32)
                    .unwrap_or(0);
                d.child(
                    div()
                        .text_size(px(12.))
                        .text_color(theme.muted_foreground)
                        .child(format!("更新 {}", util::format_unix_time(secs))),
                )
            })
    }

    fn pinyin_badge(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let theme = cx.theme().clone();
        let (color, tip) = match self.session().searched_pinyin {
            PinyinMode::Off => return None,
            PinyinMode::Auto => (
                theme.warning,
                "纯字母词自动尝试拼音首字母匹配（如 jdzj → 季度总结）\npy: 前缀可强制仅按拼音匹配",
            ),
            PinyinMode::Forced => (
                theme.success,
                "py: 前缀生效：仅按拼音首字母匹配文件名，不匹配原名",
            ),
        };
        let tip = SharedString::from(tip);
        Some(
            div()
                .id("pinyin-badge")
                .text_size(px(11.))
                .text_color(color)
                .tooltip(move |_, cx| cx.new(|_| Tooltip::new(tip.clone())).into())
                .child("拼音"),
        )
    }

    /// 内容搜索激活徽标（`content:` / `grep:` 词存在时显示）。
    fn content_badge(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        if !self.session().searched_content {
            return None;
        }
        let theme = cx.theme().clone();
        let tip = SharedString::from(
            "content:/grep: 生效：按文件内容匹配（UTF-8 / UTF-16 / GBK，二进制跳过）\n\
             受预算限制：单文件 ≤4MB、候选 ≤5 万、总读取 ≤256MB 或 5 秒，超限标记「可能不完整」",
        );
        Some(
            div()
                .id("content-badge")
                .text_size(px(11.))
                .text_color(theme.warning)
                .tooltip(move |_, cx| cx.new(|_| Tooltip::new(tip.clone())).into())
                .child("内容"),
        )
    }

    // ---------- clean tab rendering ----------

    fn clean_content(
        &self,
        cx: &mut Context<Self>,
        entity: Entity<Self>,
    ) -> impl IntoElement + use<> {
        let success = cx.theme().success;

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .px(px(14.))
            .py(px(10.))
            .gap_2()
            .child(self.clean_toolbar(cx, entity.clone()))
            .child(
                div().flex().flex_col().flex_1().min_h_0().child(
                    if self.clean.scanning {
                        empty_hint(
                            "正在扫描…",
                            "统计清理位置、大文件与软件占用，通常需要数秒".to_string(),
                        )
                        .into_any_element()
                    } else if self.clean.deleting {
                        empty_hint(
                            "正在清理…",
                            "文件正在移入回收站，请稍候".to_string(),
                        )
                        .into_any_element()
                    } else if self.clean.report.is_none() {
                        empty_hint(
                            "磁盘清理",
                            "点击上方「开始扫描」：只统计可清理项、大文件与软件占用，不会删除任何文件"
                                .to_string(),
                        )
                        .into_any_element()
                    } else {
                        self.clean_report(cx, entity)
                    },
                ),
            )
            .when_some(self.clean.message.clone(), |d, msg| {
                d.child(
                    div()
                        .text_size(px(12.))
                        .text_color(success)
                        .child(msg),
                )
            })
    }

    fn clean_toolbar(
        &self,
        cx: &mut Context<Self>,
        entity: Entity<Self>,
    ) -> impl IntoElement + use<> {
        let muted = cx.theme().muted_foreground;
        let scanning = self.clean.scanning;
        let deleting = self.clean.deleting;
        let has_report = self.clean.report.is_some();
        let bytes = self
            .clean
            .report
            .as_ref()
            .map(|report| self.selected_bytes(report))
            .unwrap_or(0);
        let count = self.clean.selected.len();

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child({
                let entity = entity.clone();
                Button::new("clean-scan")
                    .label(if scanning {
                        "扫描中…"
                    } else if has_report {
                        "重新扫描"
                    } else {
                        "开始扫描"
                    })
                    .primary()
                    .small()
                    .loading(scanning)
                    .disabled(scanning || deleting)
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |app, cx| {
                            app.start_clean_scan();
                            cx.notify();
                        })
                    })
            })
            .child({
                let entity = entity.clone();
                Checkbox::new("include-review")
                    .checked(self.clean.include_review)
                    .label("包括需确认项")
                    .on_click(move |checked, _, cx| {
                        entity.update(cx, |app, cx| {
                            app.clean.include_review = *checked;
                            cx.notify();
                        })
                    })
            })
            .when(has_report, |d| {
                d.child({
                    let entity = entity.clone();
                    Button::new("select-safe")
                        .label("全选安全项")
                        .ghost()
                        .small()
                        .on_click(move |_, _, cx| {
                            entity.update(cx, |app, cx| {
                                if let Some(report) = &app.clean.report {
                                    app.clean.selected = report
                                        .junk
                                        .iter()
                                        .filter(|hit| hit.safety == Safety::Safe && hit.bytes > 0)
                                        .map(|hit| hit.id.clone())
                                        .collect();
                                }
                                cx.notify();
                            })
                        })
                })
                .child({
                    let entity = entity.clone();
                    Button::new("select-none")
                        .label("全不选")
                        .ghost()
                        .small()
                        .on_click(move |_, _, cx| {
                            entity.update(cx, |app, cx| {
                                app.clean.selected.clear();
                                cx.notify();
                            })
                        })
                })
            })
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(muted)
                    .child(format!("已选 {} 项 · {}", count, util::human_size(bytes))),
            )
            .child({
                let entity = entity.clone();
                Button::new("clean-selected")
                    .label("清理选中 → 回收站")
                    .primary()
                    .small()
                    .disabled(count == 0 || deleting || scanning)
                    .on_click(move |_, _, cx| {
                        entity.update(cx, |app, cx| {
                            app.clean.confirm = true;
                            cx.notify();
                        })
                    })
            })
    }

    fn clean_report(
        &self,
        cx: &mut Context<Self>,
        entity: Entity<Self>,
    ) -> gpui_kit::AnyElement {
        let theme = cx.theme().clone();
        let Some(report) = self.clean.report.clone() else {
            return div().child("没有报告").into_any_element();
        };
        let elevated = platform::is_elevated();

        let mut sections: Vec<gpui_kit::AnyElement> = Vec::new();

        if report.total_bytes > 0 {
            let used = report.total_bytes.saturating_sub(report.free_bytes);
            sections.push(
                div()
                    .text_size(px(13.))
                    .text_color(theme.foreground)
                    .child(format!(
                        "{}  ·  已用 {} / {}  ·  剩余 {}",
                        report.volume,
                        util::human_size(used),
                        util::human_size(report.total_bytes),
                        util::human_size(report.free_bytes)
                    ))
                    .into_any_element(),
            );
        }
        if !elevated {
            sections.push(
                div()
                    .text_size(px(11.))
                    .text_color(theme.warning)
                    .child(
                        "普通权限：Windows 目录下的项目可能无法统计；以管理员身份运行可看到完整结果。",
                    )
                    .into_any_element(),
            );
        }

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
            let key = match safety {
                Safety::Safe => "safe",
                Safety::Review => "review",
                Safety::Risky => "risky",
            };
            let color = match safety {
                Safety::Safe => theme.success,
                Safety::Review => theme.warning,
                Safety::Risky => theme.danger,
            };
            let header = format!("{} · {}", safety.label(), util::human_size(total));
            let expanded = self.clean.is_expanded(key);

            let mut items: Vec<gpui_kit::AnyElement> = Vec::new();
            for hit in rows {
                let selectable = safety == Safety::Safe
                    || (safety == Safety::Review && self.clean.include_review);
                let checked = self.clean.selected.contains(&hit.id);
                let hit_id = hit.id.clone();
                let hit_name = SharedString::from(hit.name.clone());
                let hit_size = util::human_size(hit.bytes);
                let needs_admin = hit.needs_admin();
                let hit_path = SharedString::from(hit.paths.first().cloned().unwrap_or_default());
                let hit_paths_tip = SharedString::from(hit.paths.join("\n"));
                let hit_note = SharedString::from(hit.note.clone());
                let entity_for_check = entity.clone();

                items.push(
                    div()
                        .flex()
                        .flex_col()
                        .py(px(2.))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .when(selectable, |d| {
                                    d.child(
                                        Checkbox::new(SharedString::from(format!(
                                            "junk-{hit_id}"
                                        )))
                                        .checked(checked)
                                        .on_click(move |checked, _, cx| {
                                            entity_for_check.update(cx, |app, cx| {
                                                if *checked {
                                                    app.clean.selected.insert(hit_id.clone());
                                                } else {
                                                    app.clean.selected.remove(&hit_id);
                                                }
                                                cx.notify();
                                            })
                                        }),
                                    )
                                })
                                .when(!selectable, |d| d.w(px(18.)))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(theme.foreground)
                                        .child(hit_size),
                                )
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .text_color(theme.foreground)
                                        .child(hit_name),
                                )
                                .when(needs_admin, |d| {
                                    d.child(
                                        div()
                                            .text_size(px(11.))
                                            .text_color(theme.warning)
                                            .child("需要管理员权限"),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("junk-path-{}", hit.id)))
                                .pl(px(24.))
                                .text_size(px(11.))
                                .text_color(theme.muted_foreground)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .tooltip(move |_, cx| {
                                    cx.new(|_| Tooltip::new(hit_paths_tip.clone())).into()
                                })
                                .child(hit_path),
                        )
                        .child(
                            div()
                                .pl(px(24.))
                                .text_size(px(11.))
                                .text_color(theme.muted_foreground)
                                .child(hit_note),
                        )
                        .into_any_element(),
                );
            }

            sections.push(
                collapsible_section(
                    SharedString::from(format!("clean-section-{key}")),
                    header,
                    color,
                    expanded,
                    entity.clone(),
                    items,
                )
                .into_any_element(),
            );
        }

        if !report.large_files.is_empty() {
            let title = format!("大文件 Top {}（≥ 500 MB）", report.large_files.len());
            let items: Vec<gpui_kit::AnyElement> = report
                .large_files
                .iter()
                .map(|file| {
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.foreground)
                                .child(util::human_size(file.bytes)),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.muted_foreground)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(SharedString::from(file.path.clone())),
                        )
                        .into_any_element()
                })
                .collect();
            sections.push(
                collapsible_section(
                    "clean-section-large".into(),
                    title,
                    theme.foreground,
                    self.clean.is_expanded("large"),
                    entity.clone(),
                    items,
                )
                .into_any_element(),
            );
        }

        if !report.top_dirs.is_empty() {
            let items: Vec<gpui_kit::AnyElement> = report
                .top_dirs
                .iter()
                .map(|dir| {
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.foreground)
                                .child(util::human_size(dir.bytes)),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.muted_foreground)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(SharedString::from(dir.path.clone())),
                        )
                        .into_any_element()
                })
                .collect();
            sections.push(
                collapsible_section(
                    "clean-section-dirs".into(),
                    "目录占用".to_string(),
                    theme.foreground,
                    self.clean.is_expanded("dirs"),
                    entity.clone(),
                    items,
                )
                .into_any_element(),
            );
        }

        if !report.apps.is_empty() {
            let items: Vec<gpui_kit::AnyElement> = report
                .apps
                .iter()
                .flat_map(|app| {
                    let mut rows = Vec::new();
                    rows.push(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme.foreground)
                                    .child(util::human_size(app.total_bytes())),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(theme.foreground)
                                    .child(SharedString::from(app.name.clone())),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(theme.muted_foreground)
                                    .child(if app.size_is_estimate() {
                                        "≈注册表估算"
                                    } else {
                                        "实测"
                                    }),
                            )
                            .into_any_element(),
                    );
                    if !app.data_paths.is_empty() {
                        rows.push(
                            div()
                                .pl(px(24.))
                                .text_size(px(11.))
                                .text_color(theme.muted_foreground)
                                .child(format!("数据: {}", app.data_paths.join(" ｜ ")))
                                .into_any_element(),
                        );
                    }
                    rows
                })
                .collect();
            sections.push(
                collapsible_section(
                    "clean-section-apps".into(),
                    "软件占用（安装 + 数据）".to_string(),
                    theme.foreground,
                    self.clean.is_expanded("apps"),
                    entity.clone(),
                    items,
                )
                .into_any_element(),
            );
        }

        if !report.data_dirs.is_empty() {
            let items: Vec<gpui_kit::AnyElement> = report
                .data_dirs
                .iter()
                .map(|dir| {
                    div()
                        .flex()
                        .flex_row()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.foreground)
                                .child(util::human_size(dir.bytes)),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme.muted_foreground)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(SharedString::from(dir.path.clone())),
                        )
                        .into_any_element()
                })
                .collect();
            sections.push(
                collapsible_section(
                    "clean-section-data".into(),
                    "用户数据目录".to_string(),
                    theme.foreground,
                    self.clean.is_expanded("data"),
                    entity,
                    items,
                )
                .into_any_element(),
            );
        }

        sections.push(
            div()
                .text_size(px(11.))
                .text_color(theme.muted_foreground)
                .child("清理只针对勾选的项，且默认移入回收站；谨慎项不会自动清理。")
                .into_any_element(),
        );

        div()
            .id("clean-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .gap_2()
            .children(sections)
            .into_any_element()
    }

    fn confirm_overlay(&self, cx: &mut Context<Self>, entity: Entity<Self>) -> impl IntoElement + use<> {
        let overlay = hsla(0., 0., 0., 0.45);
        let card_bg = cx.theme().popover;
        let card_fg = cx.theme().popover_foreground;
        let muted = cx.theme().muted_foreground;
        let bytes = self
            .clean
            .report
            .as_ref()
            .map(|report| self.selected_bytes(report))
            .unwrap_or(0);
        let count = self.clean.selected.len();
        let confirm_entity = entity.clone();
        let cancel_entity = entity;

        div()
            .absolute()
            .inset_0()
            .bg(overlay)
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(420.))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p(px(18.))
                    .rounded(px(10.))
                    .bg(card_bg)
                    .text_color(card_fg)
                    .shadow_lg()
                    .child(
                        div().text_size(px(14.)).child(format!(
                            "将把 {} 项（{}）移入回收站。",
                            count,
                            util::human_size(bytes)
                        )),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(muted)
                            .child("正在使用的文件会被跳过；清空回收站后空间才会释放。"),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .mt_2()
                            .child(
                                Button::new("confirm-clean")
                                    .label("移入回收站")
                                    .primary()
                                    .on_click(move |_, _, cx| {
                                        confirm_entity.update(cx, |app, cx| {
                                            app.clean.confirm = false;
                                            app.start_delete();
                                            cx.notify();
                                        })
                                    }),
                            )
                            .child(
                                Button::new("cancel-clean")
                                    .label("取消")
                                    .on_click(move |_, _, cx| {
                                        cancel_entity.update(cx, |app, cx| {
                                            app.clean.confirm = false;
                                            cx.notify();
                                        })
                                    }),
                            ),
                    ),
            )
    }
}

fn field_label(text: &'static str, color: gpui_kit::Hsla) -> impl IntoElement + use<> {
    div().text_size(px(12.)).text_color(color).child(text)
}

/// 分组 key：文件取小写扩展名（无扩展名给占位名），目录单独一组。
fn group_ext_key(hit: &Hit) -> String {
    if hit.is_dir {
        return "(目录)".into();
    }
    match hit.name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => "(无扩展名)".into(),
    }
}

/// 命中项的行首图标：目录用 folder，文件按扩展名分类（Lucide 图标，
/// 由 `AllAssets` 全量资源内嵌）。
fn hit_icon(hit: &Hit) -> IconName {
    if hit.is_dir {
        return IconName::Folder;
    }
    let ext = match hit.name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => return IconName::File,
    };
    match ext.as_str() {
        "rs" | "py" | "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "c" | "h" | "cpp" | "hpp"
        | "cc" | "cxx" | "go" | "java" | "kt" | "swift" | "rb" | "php" | "cs" | "lua" | "sql"
        | "sh" | "ps1" | "bat" | "cmd" | "asm" | "r" | "dart" | "vue" | "svelte" => {
            IconName::FileCode
        }
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "ico" | "tif" | "tiff"
        | "heic" => IconName::FileImage,
        "mp4" | "mkv" | "avi" | "mov" | "wmv" | "flv" | "webm" | "m4v" => IconName::Video,
        "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" => IconName::FileMusic,
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" | "iso" | "cab" => {
            IconName::FileArchive
        }
        "xls" | "xlsx" | "csv" | "ods" => IconName::FileSpreadsheet,
        "pdf" | "doc" | "docx" | "ppt" | "pptx" | "txt" | "md" | "rtf" | "odt" | "log" => {
            IconName::FileText
        }
        "exe" | "dll" | "msi" | "sys" | "bin" | "so" | "dylib" => IconName::FileCog,
        _ => IconName::File,
    }
}

/// 查询命中片段的高亮样式：琥珀色 + 半粗（选中深蓝底上同样可读）。
fn match_highlight() -> HighlightStyle {
    HighlightStyle {
        color: Some(MATCH_COLOR),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    }
}

/// 名称/预览列的文本元素：有高亮区间时用 `StyledText` 分段着色加粗（单次
/// shaping、单行裁剪与原文本路径一致）；无高亮时退回普通文本子节点，保持
/// 原有的继承样式渲染。
fn styled_text(
    text: SharedString,
    ranges: Vec<std::ops::Range<usize>>,
    font_family: SharedString,
    size: Pixels,
    color: gpui_kit::Hsla,
) -> gpui_kit::AnyElement {
    if ranges.is_empty() {
        return div()
            .text_size(size)
            .text_color(color)
            .child(text)
            .into_any_element();
    }
    let style = TextStyle {
        font_family,
        font_size: size.into(),
        color,
        ..TextStyle::default()
    };
    StyledText::new(text)
        .with_default_highlights(
            &style,
            ranges
                .into_iter()
                .map(|r| (r, match_highlight()))
                .collect::<Vec<_>>(),
        )
        .into_any_element()
}

/// 诊断页：索引阶段中文文案。
fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Idle => "待机",
        Phase::Loading => "加载缓存中",
        Phase::Scanning => "扫描中",
        Phase::Ready => "就绪",
        Phase::Error => "出错",
    }
}

/// 诊断页：索引来源中文文案（MFT 快扫 / 目录遍历回退）。
fn source_label(source: IndexSource) -> &'static str {
    match source {
        IndexSource::Mft => "MFT 快扫",
        IndexSource::Walker => "目录遍历",
        IndexSource::Mixed => "混合（部分卷 MFT + 部分遍历）",
    }
}

/// 诊断页：USN 回放状态（缓存是否被日志确认新鲜 + 累计回放批次）。
fn usn_label(journal_fresh: bool, batches: u64) -> String {
    let state = if journal_fresh {
        "已确认新鲜"
    } else {
        "未确认/不可用"
    };
    format!("{state}（累计 {batches} 批次）")
}

fn empty_hint(title: &'static str, subtitle: String) -> impl IntoElement + use<> {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .gap_1p5()
        .child(
            div()
                .text_size(px(18.))
                .text_color(DIM_TEXT)
                .child(title),
        )
        .child(
            div()
                .text_size(px(13.))
                .text_color(DIM2_TEXT)
                .child(SharedString::from(subtitle)),
        )
}

fn collapsible_section(
    id: SharedString,
    header: String,
    color: gpui_kit::Hsla,
    expanded: bool,
    entity: Entity<SearchApp>,
    items: Vec<gpui_kit::AnyElement>,
) -> impl IntoElement + use<> {
    let chevron = if expanded {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    };
    let key: &'static str = match id.as_ref() {
        "clean-section-safe" => "safe",
        "clean-section-review" => "review",
        "clean-section-risky" => "risky",
        "clean-section-large" => "large",
        "clean-section-dirs" => "dirs",
        "clean-section-apps" => "apps",
        _ => "data",
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .id(id)
                .flex()
                .flex_row()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .py(px(2.))
                .on_click(move |_, _, cx| {
                    entity.update(cx, |app, cx| {
                        app.clean.toggle(key);
                        cx.notify();
                    })
                })
                .child(Icon::new(chevron).small().text_color(color))
                .child(div().text_size(px(13.)).text_color(color).child(header)),
        )
        .when(expanded, |d| {
            d.child(div().flex().flex_col().pl(px(16.)).children(items))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::AssetSource as _;

    /// `hit_icon` 用到的每个图标都必须能从内嵌资源加载，否则行首会渲染成
    /// 空白（gpui 对无法解析的 SVG 路径静默不画）。
    #[test]
    fn hit_icon_assets_are_bundled() {
        let used = [
            IconName::Folder,
            IconName::File,
            IconName::FileCode,
            IconName::FileImage,
            IconName::Video,
            IconName::FileMusic,
            IconName::FileArchive,
            IconName::FileSpreadsheet,
            IconName::FileText,
            IconName::FileCog,
        ];
        for icon in used {
            assert!(
                AllAssets.load(&icon.path()).unwrap().is_some(),
                "missing bundled icon: {}",
                icon.path()
            );
        }
    }

    /// 图标分类的基本覆盖：目录、常见扩展名、无扩展名、隐藏文件。
    #[test]
    fn hit_icon_classification() {
        let hit = |name: &str, is_dir: bool| Hit {
            idx: 0,
            score: 0,
            path: format!(r"C:\{name}"),
            name: name.to_string(),
            size: 0,
            mtime: 0,
            is_dir,
            line: None,
            py_ranges: Vec::new(),
        };
        assert_eq!(hit_icon(&hit("", true)), IconName::Folder);
        assert_eq!(hit_icon(&hit("main.rs", false)), IconName::FileCode);
        assert_eq!(hit_icon(&hit("photo.PNG", false)), IconName::FileImage);
        assert_eq!(hit_icon(&hit("movie.mp4", false)), IconName::Video);
        assert_eq!(hit_icon(&hit("song.flac", false)), IconName::FileMusic);
        assert_eq!(hit_icon(&hit("backup.tar.gz", false)), IconName::FileArchive);
        assert_eq!(hit_icon(&hit("data.csv", false)), IconName::FileSpreadsheet);
        assert_eq!(hit_icon(&hit("manual.pdf", false)), IconName::FileText);
        assert_eq!(hit_icon(&hit("app.exe", false)), IconName::FileCog);
        assert_eq!(hit_icon(&hit("README", false)), IconName::File);
        // 隐藏文件（stem 为空）与以点结尾的名称都归为通用文件。
        assert_eq!(hit_icon(&hit(".gitignore", false)), IconName::File);
        assert_eq!(hit_icon(&hit("weird.", false)), IconName::File);
    }

    #[test]
    fn session_label_and_helpers() {
        let mut s = SearchSession::new(7);
        assert_eq!(s.label(), "新标签");
        s.query_text = "report ext:pdf size:>10mb".into();
        assert_eq!(s.label(), "report ext:pdf s…");
        s.query_text = "这是个特别长的查询词用来测试截断行为".into();
        assert_eq!(s.label().chars().count(), 17); // 16 + 省略号
        assert!(s.has_query());
        s.query_text = "  ".into();
        assert!(!s.has_query());
        assert_eq!(s.label(), "新标签");
    }

    #[test]
    fn image_ext_and_quote_token() {
        for n in ["a.png", "B.JPG", "c.jpeg", "d.webp", "e.ico"] {
            assert!(is_image_path(n), "{n}");
        }
        for n in ["a.svg", "b.txt", "c", "d.mp4", ".png"] {
            assert!(!is_image_path(n), "{n}");
        }
        assert_eq!(quote_token("C:\\plain\\path"), r"C:\plain\path");
        assert_eq!(quote_token(r"D:\My Files"), r#""D:\My Files""#);
    }

    #[test]
    fn drop_query_replaces_in_token() {
        // 模拟 handle_drop 的查询词替换逻辑：保留非 in: 词，引号 token 不被拆散。
        let existing = r#"report ext:pdf in:"D:\old dir""#;
        let terms: Vec<String> = query::split_tokens(existing)
            .into_iter()
            .map(|t| t.to_string())
            .filter(|t| {
                let low = t.to_ascii_lowercase();
                !low.starts_with("in:") && !low.starts_with("path:")
            })
            .collect();
        let new_query = format!(
            "{} {}",
            terms.join(" "),
            quote_token(&format!("in:{}", r#"E:\new folder"#))
        );
        assert_eq!(new_query, r#"report ext:pdf "in:E:\new folder""#);
        let q = query::parse(&new_query, false);
        assert_eq!(q.unders, vec![r#"e:\new folder"#]);
        assert_eq!(q.exts, vec!["pdf"]);
        // 多路径拖入：两个目录组合为两个 in: 词，解析为多目录 OR。
        let multi = format!(
            "{} {}",
            terms.join(" "),
            vec![
                quote_token(&format!("in:{}", r#"D:\work"#)),
                quote_token(&format!("in:{}", r#"E:\new folder"#)),
            ]
            .join(" ")
        );
        let q2 = query::parse(&multi, false);
        assert_eq!(q2.unders, vec![r#"d:\work"#, r#"e:\new folder"#]);
    }

    #[test]
    fn diag_labels() {
        // 诊断页文案映射：阶段、来源、USN 状态。
        assert_eq!(phase_label(Phase::Idle), "待机");
        assert_eq!(phase_label(Phase::Loading), "加载缓存中");
        assert_eq!(phase_label(Phase::Scanning), "扫描中");
        assert_eq!(phase_label(Phase::Ready), "就绪");
        assert_eq!(phase_label(Phase::Error), "出错");
        assert_eq!(source_label(IndexSource::Mft), "MFT 快扫");
        assert_eq!(source_label(IndexSource::Walker), "目录遍历");
        assert_eq!(source_label(IndexSource::Mixed), "混合（部分卷 MFT + 部分遍历）");
        assert_eq!(usn_label(true, 0), "已确认新鲜（累计 0 批次）");
        assert_eq!(usn_label(false, 12), "未确认/不可用（累计 12 批次）");
    }

    #[test]
    fn theme_choice_parse_cycle_and_resolve() {
        // 解析：未知/缺失值回落深色（旧配置兼容）。
        assert_eq!(ThemeChoice::parse("dark"), ThemeChoice::Dark);
        assert_eq!(ThemeChoice::parse("light"), ThemeChoice::Light);
        assert_eq!(ThemeChoice::parse("system"), ThemeChoice::System);
        assert_eq!(ThemeChoice::parse(""), ThemeChoice::Dark);
        assert_eq!(ThemeChoice::parse("nonsense"), ThemeChoice::Dark);
        // 循环切换三态闭合。
        assert_eq!(ThemeChoice::Dark.next(), ThemeChoice::Light);
        assert_eq!(ThemeChoice::Light.next(), ThemeChoice::System);
        assert_eq!(ThemeChoice::System.next(), ThemeChoice::Dark);
        // 显式深色/浅色直接映射；system 依赖注册表不在单测范围。
        assert_eq!(ThemeChoice::Dark.resolve(), ThemeMode::Dark);
        assert_eq!(ThemeChoice::Light.resolve(), ThemeMode::Light);
        // 持久化字符串往返。
        assert_eq!(ThemeChoice::parse(ThemeChoice::System.as_str()), ThemeChoice::System);
    }
}
