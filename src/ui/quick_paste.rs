//! Quick paste popup — compact, non-focus clipboard candidate list.

use crate::ui::font::fs;
use std::time::Duration;

use gpui::prelude::*;
use gpui::*;
use gpui::{InteractiveElement, StatefulInteractiveElement};

use super::rich_preview;
use super::search_highlight;
use crate::core::color::detect_color;
use crate::core::secret::sensitive_preview_to_text_with_types;
use crate::core::types::{
    format_relative_time, path_is_native, url_domain, url_path, url_site_name, ClipboardItem,
    ContentType, DisplayKind, FileData, RichData,
};
use crate::services::favicon::favicon_cache_path;
use crate::state::app::AppState;
use crate::ui::clipboard_card::image_preview_path;
use crate::ui::filter_bar::{
    filter_type_display, source_app_chip_width, source_app_filter_bar, visible_filter_types,
};
use crate::ui::theme::ClippiTheme;
use gpui_component::tooltip::Tooltip;
use gpui_transitions::WindowUseTransition;

const VISIBLE_ROWS: usize = 5;
const ROW_HEIGHT: f32 = 44.0;
/// Pixel distance per advanced-menu step for precise touchpad scrolling.
const ADVANCED_SCROLL_STEP: f32 = 56.0;
pub const QUICK_WINDOW_WIDTH: f32 = 430.0;
// Dynamic height is computed by calc_quick_window_height().

const TYPE_BAR_HEIGHT: f32 = 30.0;
const TAG_ROW_HEIGHT: f32 = 26.0;
const SOURCE_ROW_HEIGHT: f32 = 26.0;
const TAG_INDICATOR_ANIM_DURATION: Duration = Duration::from_millis(180);
/// Width of the favorites filter button (icon is ~14px, 3px padding each side).
const FAV_BUTTON_SIZE: f32 = 20.0;
/// Gap between the type filter area and the favorites button.
const FAV_BUTTON_GAP: f32 = 6.0;

pub const QUICK_WINDOW_CORNER_RADIUS: f32 = 8.0;
const HORIZONTAL_PADDING: f32 = 10.0;
const LIST_INSET: f32 = 4.0;
/// Bottom hint bar. Tall enough to hold the search field on the right.
const HINT_BAR_HEIGHT: f32 = 34.0;
/// Search field inside the hint bar. Fixed width so the hints on the left can
/// never squeeze it out of the row.
const QUICK_SEARCH_WIDTH: f32 = 158.0;
const QUICK_SEARCH_HEIGHT: f32 = 22.0;
/// 光标闪烁半周期（可见 ↔ 不可见），接近 Windows 文本光标的默认节奏。
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);
/// 搜索命中预览的裁剪预算：行内最多保留这么多字符。
///
/// 行宽只有一条，命中点必须落在前 ~40 个字符里才看得见，所以先按「命中点前 N
/// 字，再加窗口总长」把预览裁到命中点附近，再交给主列表同一套高亮渲染器。主列表
/// 卡片那套 300 字预览在快速窗口里会把命中点推到行外。
const QUICK_HIGHLIGHT_CHARS: usize = 64;
/// 正文命中点前保留的字符数：给命中处留一点上下文。
const QUICK_HIGHLIGHT_LEADING_CHARS: usize = 12;
/// 副标题（完整路径 / 网址）与主列表一致，命中点前只留 3 个字。
const QUICK_HIGHLIGHT_SUBTITLE_LEADING_CHARS: usize = 3;
const TOOLTIP_ITEM_HEIGHT: f32 = 28.0;
const TOOLTIP_PADDING: f32 = 6.0;
const TOOLTIP_SEPARATOR_HEIGHT: f32 = 5.0;

fn advanced_modifier_pressed(modifiers: Modifiers) -> bool {
    #[cfg(target_os = "macos")]
    {
        modifiers.control || modifiers.platform
    }
    #[cfg(not(target_os = "macos"))]
    {
        modifiers.control
    }
}

fn advanced_modifier_label() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "\u{2318}"
    }
    #[cfg(not(target_os = "macos"))]
    {
        "Ctrl"
    }
}

/// Treat discrete mouse-wheel notches as one step and accumulate precise
/// touchpad movement. At most one step is emitted per event so coalesced or
/// inertial events cannot skip through the whole menu at once.
fn advanced_scroll_step(accumulator: &mut f32, delta: ScrollDelta) -> i32 {
    let (x, y) = match delta {
        ScrollDelta::Pixels(point) => (f32::from(point.x), f32::from(point.y)),
        // Windows reports high-resolution touchpad movement in fractional lines.
        ScrollDelta::Lines(point) => (
            point.x * ADVANCED_SCROLL_STEP,
            point.y * ADVANCED_SCROLL_STEP,
        ),
    };
    let amount = if x.abs() > y.abs() { x } else { y };
    if !amount.is_finite() || amount == 0.0 {
        return 0;
    }
    if *accumulator != 0.0 && amount.signum() != accumulator.signum() {
        *accumulator = 0.0;
    }
    *accumulator += amount;
    if accumulator.abs() < ADVANCED_SCROLL_STEP {
        return 0;
    }
    let direction = if *accumulator < 0.0 { 1 } else { -1 };
    *accumulator %= ADVANCED_SCROLL_STEP;
    direction
}

fn quick_tag_indicator_ease(delta: f32) -> f32 {
    1.0 - (1.0 - delta).powi(3)
}

/// 按快速窗口规则判定单个条目是否可用。
///
/// 判定规则与快速窗口现有语义一致：
/// - 非图片/文件条目直接保留，不解析 `RichData`；
/// - 带 `remote_host` 的远程图片/文件不做本地路径存在性检查；
/// - 本地图片在 `image_path` 非空时检查路径存在性；
/// - 本地单文件条目检查源路径存在性，多文件条目保留；
/// - 空 `image_path`、空/无法解析的 `file_data` 保留。
///
/// `path_exists` 为依赖注入：生产代码传 `std::path::Path::exists`，
/// 单元测试传可控闭包，使核心逻辑不依赖真实文件系统。
fn is_quick_item_available<F>(item: &ClipboardItem, path_exists: F) -> bool
where
    F: Fn(&std::path::Path) -> bool,
{
    let is_image = item.content_type == ContentType::Image;
    let is_file = item.content_type == ContentType::File;
    if !is_image && !is_file {
        return true;
    }
    // 仅图片/文件条目解析一次 RichData 判断远程来源。
    let is_remote = RichData::from_json(&item.rich_data).remote_host.is_some();
    if is_remote {
        return true;
    }
    if is_image {
        if item.image_path.is_empty() {
            return true;
        }
        return path_exists(std::path::Path::new(&item.image_path));
    }
    let fd = FileData::from_json(&item.file_data);
    // 只过滤单文件条目；多文件条目保持现状。
    if fd.files.len() == 1 {
        if let Some(fi) = fd.files.first() {
            return path_exists(std::path::Path::new(&fi.path));
        }
    }
    true
}

/// 按快速窗口规则返回可用条目在 `items` 中的源下标（保持原始顺序）。
fn collect_quick_item_indices<F>(items: &[ClipboardItem], path_exists: F) -> Vec<usize>
where
    F: Fn(&std::path::Path) -> bool,
{
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| is_quick_item_available(item, &path_exists))
        .map(|(index, _)| index)
        .collect()
}

/// 复验目标条目 ID 在 `items` 中仍存在且按快速窗口规则可用。
/// 粘贴入口在发送事件前调用：目标失效时由调用方刷新画面而非粘贴。
fn quick_item_available_by_id<F>(items: &[ClipboardItem], item_id: i64, path_exists: F) -> bool
where
    F: Fn(&std::path::Path) -> bool,
{
    items
        .iter()
        .find(|item| item.id == item_id)
        .map(|item| is_quick_item_available(item, path_exists))
        .unwrap_or(false)
}

/// 将选中/视口位置归一化到当前可用序列内，返回 `(selected_index, first_visible)`。
///
/// - 可用数量为 0 时返回 `(0, 0)`；
/// - 选中下标越界时收缩到最后一个有效条目；
/// - 视口起点越界时收缩到最后一个有效页面起点；
/// - 最后调整视口起点，保证选中项处于 `[first_visible, first_visible + VISIBLE_ROWS)`。
fn normalize_quick_selection(
    selected_index: usize,
    first_visible: usize,
    available_count: usize,
) -> (usize, usize) {
    if available_count == 0 {
        return (0, 0);
    }
    let selected = selected_index.min(available_count - 1);
    let last_page_start = ((available_count - 1) / VISIBLE_ROWS) * VISIBLE_ROWS;
    let mut first = first_visible.min(last_page_start);
    if selected < first {
        first = selected;
    } else if selected >= first + VISIBLE_ROWS {
        first = selected + 1 - VISIBLE_ROWS;
    }
    (selected, first)
}

/// 从画面快照中解析选中条目 ID。快照元素为 `(源下标, 稳定 ID)`，交互一律用 ID：
/// `state.items` 在渲染后重载/重排时，源下标会指向其他条目，而 ID 始终指向同一条目。
fn snapshot_selected_id(snapshot: &[(usize, i64)], selected_index: usize) -> Option<i64> {
    snapshot.get(selected_index).map(|&(_, id)| id)
}

/// 计算条目支持的高级粘贴模式，返回 `(模式列表, 当前模式下标, 当前模式)`。
/// 无高级模式的条目（文本、链接等）返回 `None`。
/// 提取为纯函数使模式计算可单测；默认图片模式由设置注入。
fn compute_alt_modes(
    item: &ClipboardItem,
    image_alt_mode: &str,
) -> Option<(Vec<String>, usize, String)> {
    let is_image = item.content_type == ContentType::Image;
    let is_file = item.content_type == ContentType::File && !item.file_data.is_empty();
    let is_color = item.meta_type == "color";
    if is_image {
        let modes = vec!["bitmap".to_string(), "path".to_string(), "ocr".to_string()];
        let index = modes.iter().position(|m| m == image_alt_mode).unwrap_or(0);
        let mode = modes[index].clone();
        Some((modes, index, mode))
    } else if is_file {
        Some((vec!["file_path".to_string()], 0, "file_path".to_string()))
    } else if is_color {
        let current_is_hex = detect_color(&item.full_text)
            .map(|_c| {
                item.full_text.starts_with('#')
                    || (item.full_text.len() == 6
                        && item.full_text.chars().all(|ch| ch.is_ascii_hexdigit()))
            })
            .unwrap_or(false);
        if current_is_hex {
            Some((vec!["rgb".to_string()], 0, "rgb".to_string()))
        } else {
            Some((vec!["hex".to_string()], 0, "hex".to_string()))
        }
    } else {
        None
    }
}

/// Keep the menu order the same regardless of the item's favorite state.
fn compute_advanced_actions(item: &ClipboardItem, image_alt_mode: &str) -> (Vec<String>, usize) {
    let (mut modes, default_index, _) = compute_alt_modes(item, image_alt_mode)
        .unwrap_or_else(|| (vec!["default".to_string()], 0, "default".to_string()));
    modes.push("favorite".to_string());
    modes.push("delete".to_string());
    (modes, default_index)
}

/// Resolve a stable item after a refresh that may reorder or remove rows.
fn selected_index_after_refresh(
    snapshot: &[(usize, i64)],
    previous_id: i64,
    fallback: usize,
) -> usize {
    snapshot
        .iter()
        .position(|(_, id)| *id == previous_id)
        .unwrap_or_else(|| fallback.min(snapshot.len().saturating_sub(1)))
}

/// Only image paste formats are saved as the default across menu sessions.
fn remembered_image_paste_mode(mode: &str) -> Option<&str> {
    match mode {
        "bitmap" | "path" | "ocr" => Some(mode),
        _ => None,
    }
}

/// A second activation of the same item's delete action confirms it.
fn confirm_quick_delete(pending: &mut Option<i64>, id: i64, confirmation_enabled: bool) -> bool {
    if !confirmation_enabled {
        *pending = None;
        return true;
    }
    if *pending == Some(id) {
        *pending = None;
        true
    } else {
        *pending = Some(id);
        false
    }
}

/// Calculate the quick window height based on visible bars.
/// Used by window_manager for positioning and main.rs for initial window size.
fn quick_bars_height(has_tag_row: bool, has_type_bar: bool, has_source_bar: bool) -> f32 {
    TYPE_BAR_HEIGHT
        + if has_type_bar { 1.0 } else { 0.0 }
        + if has_source_bar {
            SOURCE_ROW_HEIGHT + 1.0
        } else {
            0.0
        }
        + if has_tag_row {
            TAG_ROW_HEIGHT + 1.0
        } else {
            0.0
        }
}

pub fn calc_quick_window_height(
    has_tag_row: bool,
    has_type_bar: bool,
    has_source_bar: bool,
) -> f32 {
    let mut h = VISIBLE_ROWS as f32 * ROW_HEIGHT + LIST_INSET * 2.0;
    h += quick_bars_height(has_tag_row, has_type_bar, has_source_bar);
    h + HINT_BAR_HEIGHT // always: bottom hint bar
}

pub fn quick_window_height(state: &AppState) -> f32 {
    let has_tag_row = state.tags.iter().any(|tag| {
        state.settings.pinned_tag_ids.contains(&tag.id)
            || state.quick_filters().tag_ids.contains(&tag.id)
    });
    calc_quick_window_height(
        has_tag_row,
        !state.settings.type_filter_config.is_empty(),
        state.settings.show_source_app_filter(),
    )
}

/// (slot, id, is_favorite, icon, color_swatch, preview_text, preview_subtitle, note, relative_time, preview_img_path, favicon_path, file_icon_path, path_color, styled_first_line)
type RowData = (
    usize,
    i64,
    bool,
    &'static str,
    Option<Rgba>,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<Rgba>,
    Option<Vec<rich_preview::StyledHtmlSpan>>,
);

pub enum QuickPasteEvent {
    Paste(i64),
    PastePlain(i64),       // Shift+click → force plain text
    PasteAlt(i64, String), // advanced modifier click / tooltip click → advanced mode
}

pub struct QuickPasteView {
    state: Entity<AppState>,
    selected_index: usize,
    first_visible: usize,
    /// Hover tracking — when set, drives selection in single-item mode.
    hovered_index: Option<usize>,
    /// 搜索框文本。快速窗口是 `WS_EX_NOACTIVATE` 窗口，永远不会获得焦点，
    /// 键盘输入由 `platform::keyboard_hook` 转发到 `push_query_char`。
    query: String,
    /// 搜索框是否已聚焦：只有点击搜索框（或按 Tab，或开始输入）后光标才出现在框内。
    /// 快速窗口是 `WS_EX_NOACTIVATE` 窗口，这里记录的是「用户把输入目标指向了
    /// 搜索框」这一界面状态，决定光标与边框高亮。把按键从前景应用手里接过来的
    /// 是钩子的搜索态（`keyboard_hook::set_search_armed`），二者不是同一件事。
    query_focused: bool,
    /// 光标闪烁相位：`true` 表示这一帧光标可见。
    cursor_blink_on: bool,
    /// 光标闪烁循环的代号：重新聚焦时自增，旧循环据此自行退出。
    cursor_blink_generation: u64,
    /// 当前光标闪烁任务；离开搜索框聚焦时放弃它。
    _cursor_blink_task: Option<Task<()>>,
    /// 当前画面快照：最近一次 render 构建的过滤后 `(源下标, 稳定 ID)` 序列。
    /// 渲染用源下标取数据，交互用稳定 ID 解析条目身份——`state.items` 重载/重排后
    /// 源下标会指向其他条目，而 ID 始终指向同一条目。每帧渲染与搜索词/过滤
    /// 条件变化时重建，不长期缓存。
    display_indices: Vec<(usize, i64)>,
    /// 最近一次计算高级粘贴模式时对应的条目 ID。
    /// render 归一化改变选中身份后据此决定是否刷新浮层模式。
    alt_mode_item_id: Option<i64>,
    advanced_favorite: bool,
    pending_delete: Option<i64>,
    mutation_blocked: bool,
    /// Per-view image cache so thumbnails/favicons/file icons are released
    /// when the popup hides instead of living forever in the global asset cache.
    image_cache: Entity<RetainAllImageCache>,
    _appearance_subscription: Subscription,
    // Modifier key state (updated by WindowManager poll)
    pub(crate) shift_held: bool,
    pub(crate) ctrl_held: bool,
    /// Which advanced paste mode is currently selected for the current item type.
    current_alt_index: usize,
    pub(crate) current_alt_mode: String,
    pub(crate) available_alt_modes: Vec<String>,
    /// Accumulated scroll delta for page-flip threshold (prevents touchpad over-scroll).
    scroll_accumulator: f32,
    advanced_scroll_accumulator: f32,
    source_scroll: ScrollHandle,
    source_scroll_left: std::cell::Cell<bool>,
}

impl EventEmitter<QuickPasteEvent> for QuickPasteView {}

impl QuickPasteView {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance_subscription =
            cx.observe_window_appearance(window, |_this, _window, cx| cx.notify());
        let image_alt_mode = state.read(cx).settings.image_alt_mode.clone();
        Self {
            state,
            selected_index: 0,
            first_visible: 0,
            hovered_index: None,
            query: String::new(),
            query_focused: false,
            cursor_blink_on: false,
            cursor_blink_generation: 0,
            _cursor_blink_task: None,
            display_indices: Vec::new(),
            alt_mode_item_id: None,
            advanced_favorite: false,
            pending_delete: None,
            mutation_blocked: false,
            image_cache: RetainAllImageCache::new(cx),
            _appearance_subscription: appearance_subscription,
            shift_held: false,
            ctrl_held: false,
            current_alt_index: 0,
            current_alt_mode: image_alt_mode,
            available_alt_modes: Vec::new(),
            scroll_accumulator: 0.0,
            advanced_scroll_accumulator: 0.0,
            source_scroll: ScrollHandle::new(),
            source_scroll_left: std::cell::Cell::new(false),
        }
    }

    /// 基于当前画面快照归一化选中/视口位置，返回快照长度。
    /// 快照为空时清理 hover/高级模式并重绘，让画面立即进入空状态。
    fn normalize_with_display_snapshot(&mut self, cx: &mut Context<Self>) -> usize {
        let len = self.display_indices.len();
        let (selected, first) =
            normalize_quick_selection(self.selected_index, self.first_visible, len);
        self.selected_index = selected;
        self.first_visible = first;
        if len == 0 {
            self.hovered_index = None;
            self.available_alt_modes.clear();
            self.current_alt_index = 0;
            cx.notify();
        }
        len
    }

    /// 重建画面快照并归一化选中位置，触发重绘。
    /// 用于目标条目失效后的兜底刷新（本次不执行粘贴）。
    fn refresh_display_snapshot(&mut self, cx: &mut Context<Self>) {
        self.display_indices = self.quick_display_snapshot(cx);
        self.normalize_with_display_snapshot(cx);
        cx.notify();
    }

    /// 当前搜索词命中的 `(源下标, 稳定 ID)` 快照。
    ///
    /// 搜索结果由 AppState 的共用数据库查询提供；这里过滤不可用条目。
    fn quick_display_snapshot(&self, cx: &Context<Self>) -> Vec<(usize, i64)> {
        let state = self.state.read(cx);
        // 渲染与快照取自同一个列表（`quick_items()`：共用筛选时是主列表，独立时是
        // 快速窗口自身的一页），源下标因此始终指向本条快照对应的条目。
        let items = state.quick_items();
        collect_quick_item_indices(items, std::path::Path::exists)
            .into_iter()
            .map(|source_index| (source_index, items[source_index].id))
            .collect()
    }

    /// 当前搜索框文本。
    pub fn query(&self) -> &str {
        &self.query
    }

    /// 进入搜索态：点击搜索框、按 Tab，或设置里的「打开窗口时自动聚焦搜索框」。
    ///
    /// 搜索态**不借键盘焦点**。按键由键盘钩子独占并转发进搜索框，所以前台应用
    /// 既不会被打断输入，Listary、Quicker 这类启动器面板也不会把「焦点被拿走」
    /// 当成用户离开而自行关闭——那正是快速窗口存在的意义，也是这里不再借焦点的
    /// 原因。
    ///
    /// 中文搜索使用全拼与首字母，例如 `gzjh` 匹配「工作计划」。
    /// 快速窗口不接管系统输入法，任何搜索操作都不获取原生焦点。
    pub fn activate_search(&mut self, cx: &mut Context<Self>) {
        crate::platform::keyboard_hook::set_search_armed(true);
        self.focus_query(cx);
    }

    /// 在搜索态与列表态之间切换（Tab）。
    ///
    /// 进入搜索态不能只有鼠标点击一条路：Listary、Quicker 这类启动器面板会把自己
    /// 之外的点击当成「点到外面」而自行关闭——用户还没开始搜索，粘贴目标就先没了。
    /// 键盘这条入口不产生任何点击，且与点击共用同一个切换动作，两种入口不会
    /// 走出两种状态。
    pub fn toggle_search(&mut self, cx: &mut Context<Self>) {
        if self.query_focused {
            self.blur_query(cx);
        } else {
            self.activate_search(cx);
        }
    }

    /// 进入聚焦态：光标出现并开始闪烁。
    ///
    /// 已经聚焦时只把相位拉回「可见」并按真实文本光标的行为重置节奏，
    /// 不重建任务，避免连续输入时每敲一个字就重启一次闪烁循环。
    fn focus_query(&mut self, cx: &mut Context<Self>) {
        if !self.query_focused {
            self.query_focused = true;
            self.start_cursor_blink(cx);
            cx.notify();
            return;
        }
        if !self.cursor_blink_on {
            self.start_cursor_blink(cx);
            cx.notify();
        }
    }

    /// 离开搜索态并停止绘制光标；不改变任何原生窗口焦点。
    pub fn blur_query(&mut self, cx: &mut Context<Self>) {
        crate::platform::keyboard_hook::set_search_armed(false);
        if !self.query_focused {
            return;
        }
        self.query_focused = false;
        self.cursor_blink_on = false;
        // 代号失配让仍在跑的循环自行结束；同时放弃任务句柄。
        self.cursor_blink_generation = self.cursor_blink_generation.wrapping_add(1);
        self._cursor_blink_task = None;
        cx.notify();
    }

    /// 启动（或重启）光标闪烁循环。
    ///
    /// 每一轮只翻转一次相位；失去聚焦或再次聚焦时代号失配，旧循环据此退出，
    /// 因此不会有两个循环同时改同一份相位。
    fn start_cursor_blink(&mut self, cx: &mut Context<Self>) {
        self.cursor_blink_generation = self.cursor_blink_generation.wrapping_add(1);
        let generation = self.cursor_blink_generation;
        self.cursor_blink_on = true;
        self._cursor_blink_task = Some(cx.spawn(async move |weak_view, cx| loop {
            cx.background_executor().timer(CURSOR_BLINK_INTERVAL).await;
            let keep_going = weak_view
                .update(cx, |view, cx| {
                    if !view.query_focused || view.cursor_blink_generation != generation {
                        return false;
                    }
                    view.cursor_blink_on = !view.cursor_blink_on;
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        }));
    }

    /// 替换搜索框文本：回到列表顶部并重绘，同时同步键盘钩子所需的
    /// 「搜索框为空」状态（数字键在空搜索框下是槽位快捷键，否则是搜索输入）。
    fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        if self.query == query {
            return;
        }
        self.query = query;
        self.state
            .update(cx, |state, _cx| state.set_quick_keyword(&self.query));
        crate::platform::keyboard_hook::set_query_empty(self.query.is_empty());
        // 回到列表顶部并按新搜索词立即重建快照：一次轮询可能整批处理
        // 「连续输入字符 + 回车」，随后的粘贴必须已经看到过滤后的列表。
        self.reset_scroll(cx);
    }

    /// 追加一个字符（键盘钩子转发的可见字符）。
    ///
    /// 输入即说明用户把输入目标放在了搜索框上：光标随之出现并闪烁。这里既不借
    /// 键盘焦点，也不代用户进入搜索态——数字键的归属由点击、Tab 或设置里的自动
    /// 聚焦决定；系统输入法始终留在主窗口，快速窗口不接管候选框（0.5.2 起），
    /// 用户没表示之前什么都不动。
    pub fn push_query_char(&mut self, character: char, cx: &mut Context<Self>) {
        let mut query = self.query.clone();
        query.push(character);
        self.set_query(query, cx);
        self.focus_query(cx);
    }

    /// 删除最后一个字符（键盘钩子的退格键）。
    pub fn pop_query_char(&mut self, cx: &mut Context<Self>) {
        if self.query.is_empty() {
            return;
        }
        let mut query = self.query.clone();
        query.pop();
        self.set_query(query, cx);
    }

    /// 清空搜索框（Esc 第一步 / 每次窗口打开）。
    pub fn clear_query(&mut self, cx: &mut Context<Self>) {
        self.set_query(String::new(), cx);
    }

    /// 每次呼出快速窗口时复位：清空搜索框、收起光标、回到列表顶部。
    pub fn reset_for_show(&mut self, cx: &mut Context<Self>) {
        if self.state.read(cx).settings.reset_source_filter_on_show {
            self.source_scroll.set_offset(Point::default());
            self.source_scroll_left.set(false);
        }
        self.query.clear();
        crate::platform::keyboard_hook::set_query_empty(true);
        self.blur_query(cx);
        self.reset_scroll(cx);
    }

    /// 复验目标条目 ID 在当前状态下仍可用（判定规则与画面快照一致）。
    fn verify_paste_ready(&self, item_id: i64, cx: &Context<Self>) -> bool {
        quick_item_available_by_id(
            self.state.read(cx).quick_items(),
            item_id,
            std::path::Path::exists,
        )
    }

    pub fn select_next(&mut self, cx: &mut Context<Self>) {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return;
        }
        self.selected_index = (self.selected_index + 1).min(len - 1);
        self.ensure_selected_visible();
        if self.ctrl_held {
            self.update_alt_modes_for_selection(cx);
        }
        cx.notify();
    }

    pub fn select_previous(&mut self, cx: &mut Context<Self>) {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return;
        }
        self.selected_index = self.selected_index.saturating_sub(1);
        self.ensure_selected_visible();
        cx.notify();
    }

    pub fn select_next_page(&mut self, cx: &mut Context<Self>) {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return;
        }
        let current_page = self.selected_index / VISIBLE_ROWS;
        let offset = self.selected_index % VISIBLE_ROWS;
        let last_page = (len - 1) / VISIBLE_ROWS;
        if current_page >= last_page {
            return;
        }
        let next_page = current_page + 1;
        self.first_visible = next_page * VISIBLE_ROWS;
        self.selected_index = (self.first_visible + offset).min(len - 1);
        cx.notify();
    }

    pub fn select_previous_page(&mut self, cx: &mut Context<Self>) {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return;
        }
        let current_page = self.selected_index / VISIBLE_ROWS;
        if current_page == 0 {
            return;
        }
        let offset = self.selected_index % VISIBLE_ROWS;
        let previous_page = current_page - 1;
        self.first_visible = previous_page * VISIBLE_ROWS;
        self.selected_index = (self.first_visible + offset).min(len - 1);
        cx.notify();
    }

    pub fn select_visible_slot(&mut self, slot: usize, cx: &mut Context<Self>) -> Option<i64> {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return None;
        }
        if slot >= VISIBLE_ROWS {
            return None;
        }
        let index = self.first_visible + slot;
        if index >= len {
            return None;
        }
        self.selected_index = index;
        self.ensure_selected_visible();
        cx.notify();
        self.selected_item_id(cx)
    }

    /// Select a specific filtered logical index (for mouse click).
    pub fn select_index(&mut self, index: usize, cx: &mut Context<Self>) {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return;
        }
        if index >= len {
            return;
        }
        self.selected_index = index;
        self.ensure_selected_visible();
        if self.ctrl_held {
            self.update_alt_modes_for_selection(cx);
        }
        cx.notify();
    }

    /// 基于当前画面快照解析选中条目 ID 并复验可用性。
    /// 快照元素为 `(源下标, 稳定 ID)`，交互一律用 ID 解析条目身份，
    /// `state.items` 重载/重排后仍指向同一条目；目标条目已失效时重建快照
    /// 并重绘，返回 `None`，调用方不粘贴失效项。
    pub fn selected_item_id(&mut self, cx: &mut Context<Self>) -> Option<i64> {
        let id = snapshot_selected_id(&self.display_indices, self.selected_index)?;
        if self.verify_paste_ready(id, cx) {
            Some(id)
        } else {
            self.refresh_display_snapshot(cx);
            None
        }
    }

    fn ensure_selected_visible(&mut self) {
        if self.selected_index < self.first_visible {
            self.first_visible = self.selected_index;
        }
        if self.selected_index >= self.first_visible + VISIBLE_ROWS {
            self.first_visible = self.selected_index + 1 - VISIBLE_ROWS;
        }
    }

    /// Reset scroll to top (called on filter change / window open).
    pub fn reset_scroll(&mut self, cx: &mut Context<Self>) {
        self.hovered_index = None;
        self.selected_index = 0;
        self.first_visible = 0;
        self.alt_mode_item_id = None;
        self.pending_delete = None;
        self.advanced_scroll_accumulator = 0.0;
        // 立即按当前搜索词和最新列表重建快照。上一会话的快照源下标已失效
        // （窗口打开时 `state.items` 会先重载），而推迟到下一帧重建会让
        // 「刚打开就回车」「刚改完过滤条件就回车」读到空快照而丢失按键。
        self.display_indices = self.quick_display_snapshot(cx);
        cx.notify();
    }

    /// Replace the image cache so decoded thumbnails/favicons/file icons are
    /// released. Called when the popup hides or the app goes to background.
    pub(crate) fn release_images_for_hide(&mut self, cx: &mut Context<Self>) {
        self.image_cache = RetainAllImageCache::new(cx);
        cx.notify();
    }

    /// Redraw after a background asset (thumbnail, favicon) finished
    /// generating. The main list is refreshed via `ClipboardChanged` /
    /// `FaviconReady`; the popup needs an explicit notify.
    pub(crate) fn notify_asset_ready(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    fn row_data(&self, cx: &Context<Self>, available_indices: &[(usize, i64)]) -> Vec<RowData> {
        let state = self.state.read(cx);
        let auto_fetch_title = state.settings.auto_fetch_url_title;
        let items = state.quick_items();

        // 先过滤再分页：`slot` 始终是当前视口内的 0..4，数字徽标显示 slot + 1。
        available_indices
            .iter()
            .skip(self.first_visible)
            .take(VISIBLE_ROWS)
            .enumerate()
            .filter_map(|(slot, &(source_index, _))| {
                items.get(source_index).map(|item| (slot, item))
            })
            .map(|(slot, item)| {
                let remote_host = RichData::from_json(&item.rich_data).remote_host;
                let is_image =
                    item.content_type == ContentType::Image && !item.image_path.is_empty();
                // Use the shared 310px thumbnail when available; otherwise the
                // async thumbnail job is started and a placeholder is shown.
                // Never fall back to the full-size original.
                let preview_img_path = if is_image && remote_host.is_none() {
                    image_preview_path(item).map(|p| p.to_string_lossy().to_string())
                } else {
                    None
                };
                let color_swatch = if item.display_kind() == DisplayKind::Color {
                    detect_color(&item.full_text)
                        .map(|c| rgb(((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32))
                } else {
                    None
                };
                // Favicon cache path for link-type items
                let favicon_path = if item.meta_type == "link" {
                    let domain = url_domain(&item.full_text);
                    if !domain.is_empty() {
                        favicon_cache_path(&domain)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let (preview_label, preview_subtitle) = preview_parts(
                    item,
                    auto_fetch_title,
                    &state.settings.privacy_protection_types,
                );
                // File icon cache path for file-type items
                let file_icon_path = if item.content_type == ContentType::File
                    && remote_host.is_none()
                {
                    let data = FileData::from_json(&item.file_data);
                    data.files
                        .first()
                        .and_then(|fi| {
                            crate::ui::clipboard_card::cached_file_icon_path(&fi.path, fi.is_dir)
                        })
                        .map(|p| p.to_string_lossy().to_string())
                } else {
                    None
                };
                // Path color: invalid → danger, foreign → warn
                let path_color = if item.meta_type == "path" {
                    let foreign = !path_is_native(&item.full_text);
                    let invalid = !foreign && !crate::core::types::path_exists(&item.full_text);
                    if invalid {
                        Some(rgb(0xef4444)) // danger
                    } else if foreign {
                        Some(rgb(0xeab308)) // path_warn
                    } else {
                        None
                    }
                } else {
                    None
                };
                let styled_first_line = styled_preview(item);
                (
                    slot,
                    item.id,
                    item.is_favorite,
                    type_icon(item),
                    color_swatch,
                    preview_label,
                    preview_subtitle,
                    item.note.clone(),
                    format_relative_time(&item.updated_at),
                    preview_img_path,
                    favicon_path,
                    file_icon_path,
                    path_color,
                    styled_first_line,
                )
            })
            .collect()
    }

    // ── Modifier key & advanced paste ──

    /// Update modifier key state from external poll.
    pub fn set_modifiers(&mut self, shift: bool, ctrl: bool, cx: &mut Context<Self>) {
        let changed = self.shift_held != shift || self.ctrl_held != ctrl;
        if self.ctrl_held != ctrl {
            self.advanced_scroll_accumulator = 0.0;
        }
        self.shift_held = shift;
        self.ctrl_held = ctrl;
        if changed {
            if ctrl {
                self.update_alt_modes_for_selection(cx);
            } else {
                // Remember a paste choice only when the menu closes on one;
                // passing over paste modes to reach another action does not count.
                let mode = self.current_alt_mode.clone();
                self.remember_image_paste_mode(&mode, cx);
                self.pending_delete = None;
                self.mutation_blocked = false;
                self.alt_mode_item_id = None;
                self.available_alt_modes.clear();
                self.current_alt_mode.clear();
                self.current_alt_index = 0;
            }
            cx.notify();
        }
    }

    /// Rebuild the actions for the selected stable ID, preserving the chosen
    /// action only while the same item remains selected.
    fn update_alt_modes_for_selection(&mut self, cx: &Context<Self>) {
        let previous_id = self.alt_mode_item_id;
        let previous_mode = self.current_alt_mode.clone();
        let state = self.state.read(cx);
        let item_id = snapshot_selected_id(&self.display_indices, self.selected_index);
        let item = item_id.and_then(|id| state.quick_items().iter().find(|item| item.id == id));
        let Some(item) = item else {
            self.available_alt_modes.clear();
            self.alt_mode_item_id = None;
            self.pending_delete = None;
            return;
        };
        if previous_id != Some(item.id) {
            self.pending_delete = None;
            self.advanced_scroll_accumulator = 0.0;
        }
        let (modes, default_index) = compute_advanced_actions(item, &state.settings.image_alt_mode);
        let index = if previous_id == Some(item.id) {
            modes
                .iter()
                .position(|mode| *mode == previous_mode)
                .unwrap_or(default_index)
        } else {
            default_index
        };
        self.advanced_favorite = item.is_favorite;
        self.alt_mode_item_id = Some(item.id);
        self.current_alt_mode = modes[index].clone();
        self.current_alt_index = index;
        self.available_alt_modes = modes;
    }

    /// Resolve an advanced action against the current snapshot. Deletion needs
    /// a separate confirmation action so key repeat cannot delete an item.
    pub(crate) fn resolve_advanced_action(
        &mut self,
        mode: &str,
        cx: &mut Context<Self>,
    ) -> Option<(i64, String)> {
        if self.mutation_blocked {
            return None;
        }
        let id = self.selected_item_id(cx)?;
        self.update_alt_modes_for_selection(cx);
        if !self
            .available_alt_modes
            .iter()
            .any(|candidate| candidate == mode)
        {
            return None;
        }
        if mode == "delete" {
            // Keep confirmation on the same action and stable item.
            if let Some(index) = self.available_alt_modes.iter().position(|m| m == mode) {
                self.current_alt_index = index;
                self.current_alt_mode = mode.to_string();
            }
            let confirmation_enabled = self.state.read(cx).settings.confirm_delete;
            if confirm_quick_delete(&mut self.pending_delete, id, confirmation_enabled) {
                return Some((id, mode.to_string()));
            }
            cx.notify();
            return None;
        }
        self.pending_delete = None;
        self.remember_image_paste_mode(mode, cx);
        Some((id, mode.to_string()))
    }

    /// Image entries have multiple advanced paste choices. Other content types
    /// currently expose a single choice determined by the item itself.
    fn remember_image_paste_mode(&self, mode: &str, cx: &mut Context<Self>) {
        if let Some(mode) = remembered_image_paste_mode(mode) {
            self.state.update(cx, |state, _cx| {
                if state.settings.image_alt_mode != mode {
                    state.settings.image_alt_mode = mode.to_string();
                    state.settings.save();
                }
            });
        }
    }

    pub(crate) fn refresh_after_advanced_action(&mut self, item_id: i64, cx: &mut Context<Self>) {
        self.pending_delete = None;
        self.mutation_blocked = self.ctrl_held;
        self.alt_mode_item_id = None;
        self.advanced_scroll_accumulator = 0.0;
        self.display_indices = self.quick_display_snapshot(cx);
        self.selected_index =
            selected_index_after_refresh(&self.display_indices, item_id, self.selected_index);
        self.normalize_with_display_snapshot(cx);
        self.ensure_selected_visible();
        self.hovered_index = None;
        if self.ctrl_held {
            self.update_alt_modes_for_selection(cx);
        }
        cx.notify();
    }

    pub(crate) fn ensure_alt_modes_for_selection(&mut self, cx: &Context<Self>) -> bool {
        self.update_alt_modes_for_selection(cx);
        !self.available_alt_modes.is_empty()
    }

    /// Whether the currently selected item has any advanced paste modes.
    pub(crate) fn has_alt_modes(&self) -> bool {
        !self.available_alt_modes.is_empty()
    }

    /// Cycle the current action; paste choices are remembered on use or exit.
    pub fn cycle_alt_mode(&mut self, delta: i32, cx: &mut Context<Self>) {
        if self.mutation_blocked {
            return;
        }
        self.update_alt_modes_for_selection(cx);
        if self.available_alt_modes.is_empty() {
            return;
        }
        let len = self.available_alt_modes.len() as i32;
        let new_index = (self.current_alt_index as i32 + delta).rem_euclid(len) as usize;
        self.current_alt_index = new_index;
        self.current_alt_mode = self.available_alt_modes[new_index].clone();
        if self.current_alt_mode != "delete" {
            self.pending_delete = None;
        }
        cx.notify();
    }

    /// Items for the floating tooltip menu: (label, mode, is_selected).
    fn tooltip_items(&self) -> Vec<(&'static str, String, bool)> {
        if self.ctrl_held && self.mutation_blocked {
            return vec![("松开按键后继续", "blocked".to_string(), false)];
        }
        if self.ctrl_held && !self.available_alt_modes.is_empty() {
            return self
                .available_alt_modes
                .iter()
                .enumerate()
                .map(|(i, mode)| {
                    let label = match mode.as_str() {
                        "bitmap" => "粘贴为位图",
                        "path" => "粘贴图片路径",
                        "ocr" => "粘贴OCR文本",
                        "rgb" => "粘贴为RGB",
                        "hex" => "粘贴为HEX",
                        "file_path" => "粘贴文件路径",
                        "default" => "粘贴",
                        "favorite" if self.advanced_favorite => "取消收藏",
                        "favorite" => "收藏",
                        "delete" if self.pending_delete == self.alt_mode_item_id => "确认删除",
                        "delete" => "删除",
                        _ => "高级粘贴",
                    };
                    (label, mode.clone(), i == self.current_alt_index)
                })
                .collect();
        }
        Vec::new()
    }

    /// Computes the tooltip Y position (right edge is fixed at 8px inset).
    fn tooltip_position(
        &self,
        has_tag_row: bool,
        has_type_bar: bool,
        has_source_bar: bool,
        available_indices: &[(usize, i64)],
    ) -> Option<Pixels> {
        if available_indices.is_empty() {
            return None;
        }

        let visible_idx = self.selected_index.saturating_sub(self.first_visible);
        let bars_offset = quick_bars_height(has_tag_row, has_type_bar, has_source_bar);

        let row_top = visible_idx as f32 * ROW_HEIGHT + LIST_INSET + bars_offset;
        let items = self.tooltip_items();
        if items.is_empty() {
            return None;
        }
        let separator_h = if items.iter().any(|(_, mode, _)| mode == "favorite") {
            TOOLTIP_SEPARATOR_HEIGHT
        } else {
            0.0
        };
        let tooltip_h =
            items.len() as f32 * TOOLTIP_ITEM_HEIGHT + TOOLTIP_PADDING * 2.0 + separator_h;
        // Hint bar is always present now
        let content_h = VISIBLE_ROWS as f32 * ROW_HEIGHT + LIST_INSET * 2.0 + bars_offset;

        let space_below = content_h - row_top - ROW_HEIGHT;
        let space_above = row_top;

        let tooltip_y = if space_below >= tooltip_h {
            row_top + ROW_HEIGHT
        } else if space_above >= tooltip_h {
            row_top - tooltip_h
        } else {
            (content_h - tooltip_h).max(0.0)
        };

        Some(px(tooltip_y))
    }

    fn theme(&self, appearance: WindowAppearance, cx: &Context<Self>) -> ClippiTheme {
        ClippiTheme::from_settings(&self.state.read(cx).settings, Some(appearance))
    }
}

impl Render for QuickPasteView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme(window.appearance(), cx);
        let view_entity = cx.entity();

        // 搜索框内容与空状态文案。提示文本、输入内容与光标分属不同层级：
        // 未聚焦且没有输入时只显示提示文本，聚焦后提示文本让位给输入内容与光标。
        let query_text: SharedString = self.query.clone().into();
        let empty_text: SharedString = if self.query.is_empty() {
            "No clipboard items".into()
        } else {
            "没有匹配的条目".into()
        };

        // 搜索框文本层：空且未聚焦时是「搜索」提示文本，否则是用户输入。
        let query_text_layer: Option<AnyElement> = if self.query.is_empty() {
            (!self.query_focused).then(|| {
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(fs(11.0))
                    .text_color(theme.text_3)
                    .child("搜索")
                    .into_any_element()
            })
        } else {
            Some(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(fs(11.0))
                    .text_color(theme.text_1)
                    .child(query_text)
                    .into_any_element(),
            )
        };
        // 光标层：点击搜索框（或开始输入）后才出现，并按半周期闪烁。
        let caret_layer: Option<AnyElement> =
            (self.query_focused && self.cursor_blink_on).then(|| {
                div()
                    .w(px(1.0))
                    .h(px(11.0))
                    .flex_shrink_0()
                    .bg(theme.accent)
                    .into_any_element()
            });
        // ── 搜索词过滤后有效 `(源下标, 稳定 ID)` 快照 ──
        // 当次渲染的显示数量、空状态、行数据、选中态与高级粘贴浮层统一复用，
        // 同时存入 `display_indices` 供交互入口解析条目身份，避免同一帧内重复扫描。
        self.display_indices = self.quick_display_snapshot(cx);
        // 剪贴板刷新、排序变化或源文件失效后，把选中/视口位置收缩回有效序列内。
        let (selected, first) = normalize_quick_selection(
            self.selected_index,
            self.first_visible,
            self.display_indices.len(),
        );
        self.selected_index = selected;
        self.first_visible = first;
        if self
            .hovered_index
            .is_some_and(|h| h >= self.display_indices.len())
        {
            self.hovered_index = None;
        }
        // 归一化可能改变选中条目身份：按住高级键且浮层模式对应的条目已变化时，
        // 重新计算高级模式，避免浮层继续显示旧条目的模式（如图片模式配文本条目）。
        if self.ctrl_held {
            let current_id = snapshot_selected_id(&self.display_indices, self.selected_index);
            if current_id != self.alt_mode_item_id {
                self.update_alt_modes_for_selection(cx);
            }
        }

        let (type_config, filters, items_count, show_original_on_hover, pinned_tags) = {
            let state = self.state.read(cx);
            let filters = state.quick_filters();
            // 置顶标签，以及本窗口当前筛选的标签：未出现在标签栏中的筛选条件无法
            // 取消，此规则与主界面侧栏「置顶或当前筛选」一致。
            let mut row_tag_ids = state.settings.pinned_tag_ids.clone();
            for &id in &filters.tag_ids {
                if !row_tag_ids.contains(&id) {
                    row_tag_ids.push(id);
                }
            }
            // Only clone tag data for the tags this row shows (avoid cloning all
            // tags every frame)
            let pinned_tags: Vec<(i64, String, String)> = row_tag_ids
                .iter()
                .filter_map(|&id| {
                    state
                        .tags
                        .iter()
                        .find(|t| t.id == id)
                        .map(|t| (t.id, t.name.clone(), t.color.clone()))
                })
                .collect();
            (
                state.settings.type_filter_config.clone(),
                filters.clone(),
                self.display_indices.len(),
                state.settings.show_original_on_hover,
                pinned_tags,
            )
        };

        let has_type_bar = !type_config.is_empty();
        let has_tag_row = !pinned_tags.is_empty();
        let has_source_bar = self.state.read(cx).settings.show_source_app_filter();
        let fav_active = filters.is_favorites_active();

        // ── Tag compact mode detection ──
        // Estimate total tag width; if it overflows the row, switch to flex_1 equal division.
        let tag_avail = QUICK_WINDOW_WIDTH - HORIZONTAL_PADDING * 2.0;
        let tag_gap = 4.0;
        let char_est: f32 = 6.5; // rough char width at 10px font
        let tag_pad: f32 = 12.0; // px(6.0) * 2
        let total_est: f32 = pinned_tags
            .iter()
            .map(|(_, name, _)| name.chars().count() as f32 * char_est + tag_pad)
            .sum();
        let gaps = (pinned_tags.len().max(1) - 1) as f32 * tag_gap;
        let tag_compact = (total_est + gaps) > tag_avail * 0.88;

        // ── Dynamic type filter sizing ──
        let visible_type_entries = visible_filter_types(&type_config);
        let visible_count = visible_type_entries.len().max(1) as f32;
        // Use design width constant so sizing is deterministic — viewport
        // may vary on first paint before SetWindowPos enforces correct size.
        let fav_space = if has_type_bar {
            FAV_BUTTON_SIZE + FAV_BUTTON_GAP
        } else {
            0.0
        };
        let type_bar_avail = QUICK_WINDOW_WIDTH - HORIZONTAL_PADDING * 2.0 - fav_space;
        let text_gap_total = 4.0 * (visible_count - 1.0).max(0.0); // TYPE_FILTER_TEXT_GAP
        let type_slot_width = (type_bar_avail - text_gap_total).max(0.0) / visible_count;
        let icon_only = type_slot_width < 50.0; // TYPE_FILTER_TEXT_MIN_SLOT_WIDTH
        let filter_gap = if icon_only { 3.0 } else { 4.0 };
        let inactive_bg = if theme.bg == rgb(0x191a1b) {
            rgba(0xffffff0a)
        } else {
            rgba(0x00000008)
        };

        let window_h = calc_quick_window_height(has_tag_row, has_type_bar, has_source_bar);
        let source_bar = has_source_bar.then(|| {
            let state = self.state.clone();
            let view = view_entity.clone();
            source_app_filter_bar(
                self.state.read(cx),
                &filters,
                &theme,
                &self.source_scroll,
                view_entity.entity_id(),
                super::components::scroll_filter_bar::ScrollFilterLayout {
                    chip_width: source_app_chip_width(
                        QUICK_WINDOW_WIDTH,
                        visible_type_entries.len(),
                        filter_gap,
                    ),
                    chip_gap: filter_gap,
                    scroll_left: &self.source_scroll_left,
                },
                move |name, cx| {
                    state.update(cx, |state, cx| {
                        state.quick_set_source_app_filter(name);
                        cx.notify();
                    });
                    view.update(cx, |view, cx| view.reset_scroll(cx));
                },
            )
        });
        div()
            .w(px(QUICK_WINDOW_WIDTH))
            .h(px(window_h))
            // Paint the entire rectangular window. Windows clips it with the
            // DWM frame and macOS with the rounded `NSWindow` content layer, so
            // both are antialiased by the system. Only Linux has no frame to lean
            // on, so it keeps the app-drawn corner instead of exposing
            // transparent wedges.
            .when(
                cfg!(not(any(target_os = "windows", target_os = "macos"))),
                |popup| {
                    popup
                        .rounded(px(QUICK_WINDOW_CORNER_RADIUS))
                        .overflow_hidden()
                },
            )
            .bg(theme.bg)
            .flex()
            .flex_col()
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, _window, cx| {
                let pixel = ev.delta.pixel_delta(px(16.0));
                if advanced_modifier_pressed(ev.modifiers) {
                    if matches!(ev.touch_phase, TouchPhase::Started) {
                        this.advanced_scroll_accumulator = 0.0;
                    }
                    let step =
                        advanced_scroll_step(&mut this.advanced_scroll_accumulator, ev.delta);
                    if step != 0 {
                        this.cycle_alt_mode(step, cx);
                    }
                    if matches!(ev.touch_phase, TouchPhase::Ended) {
                        this.advanced_scroll_accumulator = 0.0;
                    }
                } else {
                    // Extract f32 from Pixels via Div (Pixels / Pixels = f32).
                    let dy = pixel.y / px(1.0);
                    // Reset accumulator on direction change to avoid momentum carry-over.
                    if dy.signum() != this.scroll_accumulator.signum()
                        && this.scroll_accumulator != 0.0
                    {
                        this.scroll_accumulator = 0.0;
                    }
                    this.scroll_accumulator += dy;
                    // Page-flip threshold: ROW_HEIGHT pixels triggers one page scroll.
                    let threshold = ROW_HEIGHT;
                    while this.scroll_accumulator <= -threshold {
                        this.scroll_accumulator += threshold;
                        this.select_next_page(cx);
                    }
                    while this.scroll_accumulator >= threshold {
                        this.scroll_accumulator -= threshold;
                        this.select_previous_page(cx);
                    }
                }
            }))
            // ── Top bar (always visible: type filters + favorites button) ──
            .child(
                div()
                    .h(px(TYPE_BAR_HEIGHT))
                    .px(px(HORIZONTAL_PADDING))
                    .flex()
                    .items_center()
                    .gap(px(filter_gap))
                    // Type filter buttons area (only when has_type_bar, takes remaining space)
                    .when(has_type_bar, |row| {
                        row.child(
                            div()
                                .flex_1()
                                .flex()
                                .items_center()
                                .gap(px(filter_gap))
                                .children(visible_type_entries.iter().map(|entry| {
                                    let active = filters.is_type_active(entry.key);
                                    let (icon, label) = filter_type_display(entry.key)
                                        .unwrap_or(("\u{e606}", "".into()));
                                    let key = entry.key;
                                    let t = theme.clone();
                                    let app_state = self.state.clone();
                                    let filter_text = if active { rgb(0xffffff) } else { t.text_2 };
                                    div()
                                        .h(px(22.0))
                                        .when(icon_only, |b| {
                                            b.flex_1().min_w(px(0.0)).justify_center()
                                        })
                                        .when(!icon_only, |b| {
                                            b.flex_1()
                                                .min_w(px(0.0))
                                                .justify_center()
                                                .px(px(5.0))
                                                .gap(px(2.0))
                                        })
                                        .rounded(px(5.0))
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .bg(if active { t.accent } else { inactive_bg })
                                        .cursor(CursorStyle::PointingHand)
                                        .on_mouse_down(MouseButton::Left, {
                                            let s = app_state.clone();
                                            let k = key;
                                            let v = view_entity.clone();
                                            move |_, _window, cx| {
                                                s.update(cx, |s, _cx| {
                                                    s.quick_toggle_type_filter(k);
                                                });
                                                v.update(cx, |view, cx| view.reset_scroll(cx));
                                            }
                                        })
                                        .child(
                                            div()
                                                .text_size(fs(12.0))
                                                .font_family("iconfont")
                                                .text_color(filter_text)
                                                .child(icon),
                                        )
                                        .when(!icon_only, |b| {
                                            b.child(
                                                div()
                                                    .text_size(fs(11.0))
                                                    .text_color(filter_text)
                                                    .child(label),
                                            )
                                        })
                                        .into_any_element()
                                })),
                        )
                    })
                    // Spacer to push fav button to the right when no type filters are shown.
                    .when(!has_type_bar, |row| row.child(div().flex_1()))
                    // Favorites filter button (always visible, fixed width, right-aligned)
                    .child(
                        div()
                            .w(px(FAV_BUTTON_SIZE))
                            .h(px(FAV_BUTTON_SIZE))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor(CursorStyle::PointingHand)
                            .on_mouse_down(MouseButton::Left, {
                                let s = self.state.clone();
                                let v = view_entity.clone();
                                move |_, _window, cx| {
                                    s.update(cx, |s, _cx| {
                                        s.quick_toggle_favorites_filter();
                                    });
                                    v.update(cx, |view, cx| view.reset_scroll(cx));
                                }
                            })
                            .child(
                                div()
                                    .text_size(fs(14.0))
                                    .font_family("iconfont")
                                    .text_color(if fav_active {
                                        theme.fav_color
                                    } else {
                                        theme.text_2
                                    })
                                    .child("\u{e630}"),
                            ),
                    ),
            )
            .when(has_type_bar, |parent| {
                parent.child(div().h(px(1.0)).w_full().bg(theme.divider))
            })
            .when_some(source_bar, |parent, bar| {
                parent
                    .child(
                        div()
                            .h(px(SOURCE_ROW_HEIGHT))
                            .flex()
                            .items_center()
                            .child(bar),
                    )
                    .child(div().h(px(1.)).w_full().bg(theme.divider))
            })
            // ── Pinned tag row ──
            .when(has_tag_row, |parent| {
                parent.child(
                    div()
                        .h(px(TAG_ROW_HEIGHT))
                        .px(px(HORIZONTAL_PADDING))
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .children(pinned_tags.iter().map(|(id, name, color_hex)| {
                            let active = filters.tag_ids.contains(id);
                            let tag_color = parse_hex_for_tag(color_hex);
                            let tag_id = *id;
                            let indicator_target: f32 = if active { 1.0 } else { 0.0 };
                            let indicator_transition = window
                                .use_keyed_transition(
                                    ("quick-tag-indicator", tag_id as u64),
                                    cx,
                                    TAG_INDICATOR_ANIM_DURATION,
                                    move |_, _| indicator_target,
                                )
                                .with_easing(quick_tag_indicator_ease);
                            indicator_transition.update(cx, |value, _cx| {
                                *value = indicator_target;
                            });
                            let indicator_progress = (*indicator_transition.evaluate(window, cx))
                                .clamp(0.0_f32, 1.0_f32);
                            let indicator_offset = (1.0_f32 - indicator_progress) / 2.0_f32;
                            let app_state = self.state.clone();
                            let tag_name = name.clone();
                            let tag_name_for_tip = name.clone();
                            div()
                                .id(("quick-tag", tag_id as u64))
                                .h(px(20.0))
                                .px(px(6.0))
                                .rounded(px(4.0))
                                .relative()
                                .flex()
                                .items_center()
                                .when(tag_compact, |d| d.flex_1().min_w(px(0.0)))
                                .when(!tag_compact, |d| d.max_w(px(120.0)))
                                .overflow_hidden()
                                .text_size(fs(10.0))
                                .font_weight(FontWeight::MEDIUM)
                                .bg(if active {
                                    theme.accent_overlay()
                                } else {
                                    tag_color
                                })
                                .text_color(if active { tag_color } else { rgb(0xffffff) })
                                .cursor(CursorStyle::PointingHand)
                                .when(tag_compact, move |d| {
                                    let tip = tag_name_for_tip;
                                    d.tooltip(move |window, cx| {
                                        let tip = tip.clone();
                                        Tooltip::element(move |_window, _cx| {
                                            div().text_size(fs(10.)).child(tip.clone())
                                        })
                                        .build(window, cx)
                                    })
                                })
                                .on_mouse_down(MouseButton::Left, {
                                    let s = app_state.clone();
                                    let v = view_entity.clone();
                                    move |_, _window, cx| {
                                        s.update(cx, |s, _cx| {
                                            s.quick_toggle_tag_filter(tag_id);
                                        });
                                        v.update(cx, |view, cx| view.reset_scroll(cx));
                                    }
                                })
                                .when(indicator_progress > 0.01, |d| {
                                    d.child(
                                        div()
                                            .absolute()
                                            .left(relative(indicator_offset))
                                            .bottom(px(0.0))
                                            .w(relative(indicator_progress))
                                            .h(px(4.0))
                                            .rounded_b(px(4.0))
                                            .bg(theme.accent),
                                    )
                                })
                                .child(
                                    div()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(tag_name),
                                )
                                .into_any_element()
                        })),
                )
            })
            .when(has_tag_row, |parent| {
                parent.child(div().h(px(1.0)).w_full().bg(theme.divider))
            })
            // ── List viewport ──
            // Outer container has overflow_hidden + rounded(10px) so all
            // corners are clipped uniformly — no separate inset radius needed.
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .mx(px(LIST_INSET))
                    .pt(px(LIST_INSET))
                    .flex()
                    .flex_col()
                    .pb(px(LIST_INSET))
                    .on_mouse_move({
                        let ve_clear = view_entity.clone();
                        move |_ev, _window, cx| {
                            ve_clear.update(cx, |view, cx| {
                                if view.hovered_index.is_some() {
                                    view.hovered_index = None;
                                    cx.notify();
                                }
                            });
                        }
                    })
                    .when(items_count == 0, |list| {
                        list.child(
                            div()
                                .flex_1()
                                .min_h(px(0.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(fs(13.0))
                                .text_color(theme.text_2)
                                .child(empty_text),
                        )
                    })
                    .children({
                        let t = theme.clone();
                        let selected_index = self.selected_index;
                        let first_visible = self.first_visible;
                        let image_cache = self.image_cache.clone();
                        let view_entity = cx.entity();
                        // 搜索词与高亮配色：分词用主列表那套 `split_keyword_terms`，
                        // 配色用同一组主题令牌（`accent_highlight` /
                        // `accent_highlight_text`，主列表卡片也取这两个）。
                        let terms = crate::core::search::split_keyword_terms(&self.query);
                        let highlight_bg = theme.accent_highlight();
                        let highlight_text = theme.accent_highlight_text();
                        self.row_data(cx, &self.display_indices)
                            .into_iter()
                            .map(
                                move |(
                                    slot,
                                    _item_id,
                                    is_favorite,
                                    icon,
                                    color_swatch,
                                    preview,
                                    preview_subtitle,
                                    note,
                                    time,
                                    img_path,
                                    favicon_path,
                                    file_icon_path,
                                    path_color,
                                    styled_first_line,
                                )| {
                                    // 过滤后逻辑下标：选中态、hover 与鼠标交互共用同一坐标系。
                                    let index = first_visible + slot;
                                    let selected = index == selected_index;
                                    let t = t.clone();
                                    let ve = view_entity.clone();

                                    let row_terms = terms.clone();
                                    let note_matches = !row_terms.is_empty()
                                        && crate::core::search::contains_match(&note, &row_terms);
                                    let content_matches = !row_terms.is_empty()
                                        && (crate::core::search::contains_match(
                                            &preview, &row_terms,
                                        ) || preview_subtitle.as_deref().is_some_and(
                                            |subtitle| {
                                                crate::core::search::contains_match(
                                                    subtitle, &row_terms,
                                                )
                                            },
                                        ));
                                    let show_note = shows_note_preview(
                                        &note,
                                        note_matches,
                                        content_matches,
                                        show_original_on_hover,
                                        selected,
                                    );
                                    let content_cell = if show_note {
                                        // Note takes precedence for every content type, including images.
                                        quick_line_cell(
                                            note,
                                            &row_terms,
                                            t.text_2,
                                            highlight_bg,
                                            highlight_text,
                                            12.0,
                                            QUICK_HIGHLIGHT_LEADING_CHARS,
                                        )
                                        .into_any_element()
                                    } else if let Some(ref path) = img_path {
                                        let thumb_h = ROW_HEIGHT - 6.0;
                                        div()
                                            .flex_1()
                                            .h(px(thumb_h))
                                            .rounded(px(4.0))
                                            .overflow_hidden()
                                            .flex()
                                            .items_center()
                                            .child(
                                                gpui::img(std::path::Path::new(path))
                                                    .image_cache(&image_cache)
                                                    .h(px(thumb_h))
                                                    .object_fit(ObjectFit::Contain),
                                            )
                                            .into_any_element()
                                    } else if let Some(subtitle) = preview_subtitle {
                                        // Rich label + dimmed subtitle (URL / Path / File)
                                        let label_color = path_color.unwrap_or(t.text_1);
                                        // 标签与副标题各自过一遍高亮渲染器：命中点只可能
                                        // 落在其中一个里，命中的那个会自己把命中点拉到可见
                                        // 范围内，另一个原样显示。
                                        let label = quick_line_cell(
                                            preview,
                                            &row_terms,
                                            label_color,
                                            highlight_bg,
                                            highlight_text,
                                            13.0,
                                            QUICK_HIGHLIGHT_LEADING_CHARS,
                                        )
                                        // Size the label to its text instead of sharing
                                        // unused width equally with the subtitle.
                                        .flex_initial()
                                        .min_w(px(0.0));
                                        let subtitle = quick_line_cell(
                                            subtitle,
                                            &row_terms,
                                            t.text_3,
                                            highlight_bg,
                                            highlight_text,
                                            13.0,
                                            QUICK_HIGHLIGHT_SUBTITLE_LEADING_CHARS,
                                        );
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .overflow_hidden()
                                            .child(label)
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_size(fs(13.0))
                                                    .text_color(t.text_3)
                                                    .whitespace_nowrap()
                                                    .child(" - "),
                                            )
                                            .child(subtitle)
                                            .into_any_element()
                                    } else if let Some(spans) = styled_first_line {
                                        // Rich text with inline colours — render styled spans inline.
                                        // 命中段由主列表那套富文本高亮切分并保留原本的行内
                                        // 颜色；没有搜索词时原样返回。
                                        let spans = rich_preview::highlight_styled_html_lines(
                                            vec![spans],
                                            &row_terms,
                                            highlight_bg,
                                            highlight_text,
                                        )
                                        .into_iter()
                                        .next()
                                        .unwrap_or_default();
                                        div()
                                            .flex_1()
                                            .overflow_hidden()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .whitespace_nowrap()
                                            .children(spans.into_iter().map(|span| {
                                                let mut d = div()
                                                    .text_size(fs(13.0))
                                                    .text_color(span.color.unwrap_or(t.text_1))
                                                    .font_weight(
                                                        span.font_weight.unwrap_or_default(),
                                                    );
                                                if span.font_style == Some(FontStyle::Italic) {
                                                    d = d.italic();
                                                }
                                                if let Some(bg) = span.background_color {
                                                    d = d.text_bg(bg);
                                                }
                                                d.child(span.text)
                                            }))
                                            .into_any_element()
                                    } else {
                                        // No note, or selected with show_original_on_hover → show original (masked)
                                        quick_line_cell(
                                            preview,
                                            &row_terms,
                                            t.text_1,
                                            highlight_bg,
                                            highlight_text,
                                            13.0,
                                            QUICK_HIGHLIGHT_LEADING_CHARS,
                                        )
                                        .into_any_element()
                                    };

                                    div()
                                        .relative()
                                        .h(px(ROW_HEIGHT))
                                        .flex_shrink_0()
                                        .px(px(HORIZONTAL_PADDING - LIST_INSET))
                                        .rounded(px(6.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .bg(if selected {
                                            t.accent_overlay()
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .when(is_favorite, |row| {
                                            row.child(
                                                div()
                                                    .absolute()
                                                    .left(px(0.0))
                                                    .top(px(4.0))
                                                    .bottom(px(4.0))
                                                    .w(px(3.0))
                                                    .rounded(px(2.0))
                                                    .bg(t.fav_color),
                                            )
                                        })
                                        .on_mouse_move({
                                            let ve_hover = ve.clone();
                                            move |_ev, _window, cx| {
                                                cx.stop_propagation();
                                                ve_hover.update(cx, |view, cx| {
                                                    if view.hovered_index != Some(index) {
                                                        view.hovered_index = Some(index);
                                                        view.selected_index = index;
                                                        view.ensure_selected_visible();
                                                        cx.notify();
                                                    }
                                                });
                                            }
                                        })
                                        .cursor(CursorStyle::PointingHand)
                                        .on_mouse_down(MouseButton::Left, {
                                            let ve2 = ve.clone();
                                            let ve3 = ve.clone();
                                            move |ev, _window, cx| {
                                                // Single-click: select + paste。
                                                // 不直接发送渲染时捕获的 item_id：由视图基于
                                                // 当前画面快照重新解析 ID 并复验，避免源文件在
                                                // 渲染后失效时仍粘贴已失效条目。
                                                if ev.click_count == 1 {
                                                    let paste_id = ve2.update(cx, |view, cx| {
                                                        view.select_index(index, cx);
                                                        view.selected_item_id(cx)
                                                    });
                                                    let Some(id) = paste_id else {
                                                        // 目标已失效：画面已刷新，不发送事件。
                                                        return;
                                                    };
                                                    if ev.modifiers.shift {
                                                        ve3.update(cx, |_, cx| {
                                                            cx.emit(QuickPasteEvent::PastePlain(
                                                                id,
                                                            ));
                                                        });
                                                    } else if advanced_modifier_pressed(
                                                        ev.modifiers,
                                                    ) {
                                                        let result = ve2.update(cx, |view, cx| {
                                                            view.ensure_alt_modes_for_selection(cx);
                                                            let mode =
                                                                view.current_alt_mode.clone();
                                                            view.resolve_advanced_action(&mode, cx)
                                                        });
                                                        if let Some((id, mode)) = result {
                                                            ve3.update(cx, |_, cx| {
                                                                cx.emit(QuickPasteEvent::PasteAlt(
                                                                    id, mode,
                                                                ));
                                                            });
                                                        }
                                                    } else {
                                                        ve3.update(cx, |_, cx| {
                                                            cx.emit(QuickPasteEvent::Paste(id));
                                                        });
                                                    }
                                                }
                                            }
                                        })
                                        // Slot number badge
                                        .child(
                                            div()
                                                .w(px(22.0))
                                                .h(px(22.0))
                                                .rounded(px(5.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .bg(if selected {
                                                    t.accent
                                                } else {
                                                    rgba(0x00000000)
                                                })
                                                .text_color(if selected {
                                                    rgb(0xffffff)
                                                } else {
                                                    t.text_2
                                                })
                                                .text_size(fs(11.0))
                                                .font_weight(FontWeight::BOLD)
                                                .child((slot + 1).to_string()),
                                        )
                                        // Type icon / color swatch
                                        .child(if let Some(swatch) = color_swatch {
                                            let swatch_border = color_border_for_swatch(swatch);
                                            div()
                                                .w(px(16.0))
                                                .h(px(16.0))
                                                .rounded(px(3.0))
                                                .bg(swatch)
                                                .border(px(1.0))
                                                .border_color(swatch_border)
                                                .into_any_element()
                                        } else if let Some(ref fav_path) = favicon_path {
                                            // Favicon image for link-type items
                                            gpui::img(std::path::Path::new(fav_path))
                                                .image_cache(&image_cache)
                                                .w(px(16.0))
                                                .h(px(16.0))
                                                .rounded(px(3.0))
                                                .into_any_element()
                                        } else if let Some(ref ficon_path) = file_icon_path {
                                            // File extension icon
                                            gpui::img(std::path::Path::new(ficon_path))
                                                .image_cache(&image_cache)
                                                .w(px(16.0))
                                                .h(px(16.0))
                                                .rounded(px(3.0))
                                                .into_any_element()
                                        } else {
                                            div()
                                                .w(px(16.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(fs(12.0))
                                                .font_family("iconfont")
                                                .text_color(if selected {
                                                    t.accent
                                                } else {
                                                    t.text_2
                                                })
                                                .child(icon)
                                                .into_any_element()
                                        })
                                        .child(content_cell)
                                        // Relative time
                                        .child(
                                            div()
                                                .text_size(fs(10.0))
                                                .text_color(t.text_3)
                                                .whitespace_nowrap()
                                                .child(time),
                                        )
                                        .into_any_element()
                                },
                            )
                            .collect::<Vec<_>>()
                    }),
            )
            // ── Floating tooltip (advanced modifier held only) ──
            .when(self.ctrl_held, |parent| {
                let items = self.tooltip_items();
                if items.is_empty() {
                    return parent;
                }
                let tooltip_y = self.tooltip_position(
                    has_tag_row,
                    has_type_bar,
                    has_source_bar,
                    &self.display_indices,
                );
                let Some(tip_y) = tooltip_y else {
                    return parent;
                };
                let t = theme.clone();
                parent.child(
                    div()
                        .absolute()
                        .top(tip_y)
                        .right(px(8.0))
                        .bg(t.surface)
                        .border(px(1.0))
                        .border_color(t.divider)
                        .rounded(px(6.0))
                        .px(px(TOOLTIP_PADDING))
                        .py(px(TOOLTIP_PADDING))
                        .flex()
                        .flex_col()
                        .children(items.iter().map(move |(label, mode, selected)| {
                            let selected = *selected;
                            let text_color = match mode.as_str() {
                                "favorite" => t.fav_color,
                                "delete" => t.danger,
                                _ if selected => t.accent,
                                _ => t.text_1,
                            };
                            div()
                                .flex()
                                .flex_col()
                                .when(mode == "favorite", |group| {
                                    group.child(
                                        div()
                                            .h(px(1.0))
                                            .my(px((TOOLTIP_SEPARATOR_HEIGHT - 1.0) / 2.0))
                                            .bg(t.divider),
                                    )
                                })
                                .child(
                                    div()
                                        .h(px(TOOLTIP_ITEM_HEIGHT))
                                        .px(px(8.0))
                                        .rounded(px(4.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .bg(if selected {
                                            t.accent_overlay()
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .text_color(text_color)
                                        .text_size(fs(12.0))
                                        .child(
                                            div()
                                                .w(px(14.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(if selected { "●" } else { "" }),
                                        )
                                        .child(*label),
                                )
                        })),
                )
            })
            // ── Bottom hint bar: hints on the left, search field on the right ──
            .child(
                div()
                    .h(px(HINT_BAR_HEIGHT))
                    .w_full()
                    .px(px(HORIZONTAL_PADDING))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .text_size(fs(10.0))
                    .text_color(theme.text_3)
                    .border_t(px(1.0))
                    .border_color(theme.divider)
                    // The hint group yields space first so the search field keeps
                    // its full width even when a held modifier lengthens a label.
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .overflow_hidden()
                            .child(
                                div()
                                    .font_family("iconfont")
                                    .text_size(fs(12.0))
                                    .child("\u{e66b}"),
                            )
                            .child(div().whitespace_nowrap().child("Enter 粘贴"))
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .when(self.shift_held, |s| {
                                        s.text_size(fs(10.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme.accent)
                                    })
                                    .child(if self.shift_held {
                                        "Shift 纯文本粘贴"
                                    } else {
                                        "Shift 纯文本"
                                    }),
                            )
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .when(self.ctrl_held, |s| {
                                        s.text_size(fs(10.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme.accent)
                                    })
                                    .child(if self.ctrl_held {
                                        format!("{} 高级功能", advanced_modifier_label())
                                    } else {
                                        format!("{} 高级功能", advanced_modifier_label())
                                    }),
                            ),
                    )
                    // Search field. The popup never takes focus, so this renders
                    // the hook-driven query instead of being an input widget.
                    // 点击后才进入聚焦态：聚焦前只显示「搜索」提示文本，聚焦后
                    // 提示文本让位给输入内容与闪烁光标。
                    .child(
                        div()
                            .w(px(QUICK_SEARCH_WIDTH))
                            .h(px(QUICK_SEARCH_HEIGHT))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .px(px(6.0))
                            .rounded(px(5.0))
                            .bg(theme.panel_input_bg)
                            .border(px(1.0))
                            .border_color(if self.query_focused {
                                theme.accent
                            } else {
                                theme.divider
                            })
                            .cursor(CursorStyle::IBeam)
                            .on_mouse_down(MouseButton::Left, {
                                let view = view_entity.clone();
                                move |_ev, _window, cx| {
                                    view.update(cx, |view, cx| view.activate_search(cx));
                                }
                            })
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family("iconfont")
                                    .text_size(fs(11.0))
                                    .text_color(theme.text_3)
                                    .child("\u{e688}"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .overflow_hidden()
                                    .children(query_text_layer)
                                    .children(caret_layer),
                            ),
                    ),
            )
    }
}

// ── Helpers (adapted from clipboard_card.rs) ──

fn type_icon(item: &ClipboardItem) -> &'static str {
    if item.meta_type == "email" {
        return "\u{e604}";
    }
    if item.meta_type == "phone" {
        return "\u{e966}";
    }
    if item.content_type == ContentType::Image
        && crate::core::types::RichData::from_json(&item.rich_data)
            .qr_text
            .is_some()
    {
        return "\u{e605}";
    }
    match item.display_kind() {
        DisplayKind::PlainText => "\u{e606}",
        DisplayKind::Html | DisplayKind::Markdown | DisplayKind::Rtf => "\u{e853}",
        DisplayKind::Image => "\u{e626}",
        DisplayKind::File => "\u{e68a}",
        DisplayKind::Link => "\u{e6d7}",
        DisplayKind::Path => "\u{e60f}",
        DisplayKind::Color => "\u{e608}",
        DisplayKind::Email => "\u{e604}",
        DisplayKind::Phone => "\u{e966}",
        DisplayKind::Secret => "\u{e612}",
    }
}

/// Split preview into (label, optional_subtitle) for rich display.
/// URL: (site/domain, page title or path)  Path: (leaf, full path)
/// Extract the first line of styled HTML for quick-window preview.
/// Returns `None` when the item has no styled HTML → falls back to plain text.
fn styled_preview(item: &ClipboardItem) -> Option<Vec<rich_preview::StyledHtmlSpan>> {
    let rich = RichData::from_json(&item.rich_data);
    let html = rich.html.as_deref()?;
    if html.trim().is_empty() {
        return None;
    }
    // The full entry parses the raw `rich.html` (including `<head>` /
    // `<style>` class rules) and returns the first line.
    let lines = rich_preview::parse_styled_html_lines_full(html)?;
    lines.into_iter().next()
}

fn preview_parts(
    item: &ClipboardItem,
    auto_fetch_title: bool,
    privacy_types: &[String],
) -> (String, Option<String>) {
    let remote_host = RichData::from_json(&item.rich_data).remote_host;
    let raw = match item.content_type {
        ContentType::Image => {
            if remote_host.is_some() {
                let path = item.image_path.clone();
                let name = std::path::Path::new(&path)
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("Image")
                    .to_string();
                return (name, Some(path));
            }
            let label = if item.image_width > 0 && item.image_height > 0 {
                format!("Image {}×{}", item.image_width, item.image_height)
            } else {
                "Image".to_string()
            };
            return (label, None);
        }
        ContentType::File => {
            let data = FileData::from_json(&item.file_data);
            if data.files.is_empty() {
                return (item.full_text.clone(), None);
            }
            let first_name = data.files[0].name.clone();
            if data.files.len() == 1 {
                let subtitle = remote_host.map(|_| data.files[0].path.clone());
                return (first_name, subtitle);
            }
            // Multiple files: first name as label, "等N个文件" as faded subtitle
            let count_label = crate::core::i18n_keys::I18nKey::QuickFileCount
                .fmt(&[&data.files.len().to_string()]);
            return (first_name, Some(count_label));
        }
        _ => {
            // ── URL: site name + page title (or domain + path fallback) ──
            if item.meta_type == "link" {
                let masked_url =
                    sensitive_preview_to_text_with_types(&item.full_text, "link", privacy_types);
                let domain = url_domain(&item.full_text);
                let path = url_path(&masked_url);
                if auto_fetch_title {
                    let rd = RichData::from_json(&item.rich_data);
                    if let Some(title) = rd.page_title {
                        let site = url_site_name(&item.full_text);
                        return (site, Some(title));
                    }
                }
                // Fallback: domain (label) + path (subtitle)
                if !domain.is_empty() && !path.is_empty() && path != "/" {
                    return (domain, Some(path));
                }
                return (masked_url, None);
            }
            // ── Path: leaf name (label) + full path (subtitle) ──
            if item.meta_type == "path" {
                let path_text = item.full_text.trim_end_matches(['\\', '/']);
                if let Some(pos) = path_text.rfind(['\\', '/']) {
                    if pos + 1 < path_text.len() {
                        return (
                            path_text[pos + 1..].to_string(),
                            Some(item.full_text.clone()),
                        );
                    }
                }
                return (item.full_text.clone(), None);
            }
            item.full_text.clone()
        }
    };
    // Normalize whitespace in a single pass (avoid intermediate Vec allocation)
    let raw: String = {
        let mut s = String::with_capacity(raw.len());
        let mut first = true;
        for token in raw.split_whitespace() {
            if !first {
                s.push(' ');
            }
            s.push_str(token);
            first = false;
        }
        s
    };
    // Mask sensitive content (email / phone / secret) in preview
    let masked = sensitive_preview_to_text_with_types(&raw, &item.meta_type, privacy_types);
    (masked, None)
}

/// 快速窗口的一行文本。
///
/// 没有搜索词时沿用原来的省略号截断；有搜索词时改走主列表的高亮渲染器
/// （`ui::search_highlight`）：先按快速窗口的窄行宽裁到命中点附近，再逐段着色，
/// 配色也取自同一套主题令牌，两条列表的高亮因此不会各自漂移。
fn quick_line_cell(
    text: String,
    terms: &[String],
    text_color: Rgba,
    highlight_bg: Rgba,
    highlight_text: Rgba,
    font_size: f32,
    leading_context_chars: usize,
) -> Div {
    let cell = div()
        .flex_1()
        .overflow_hidden()
        .text_size(fs(font_size))
        .text_color(text_color)
        .whitespace_nowrap();
    if terms.is_empty() {
        return cell.text_ellipsis().child(text);
    }
    let preview = search_highlight::focused_window_with_leading_context(
        &text,
        terms,
        QUICK_HIGHLIGHT_CHARS,
        leading_context_chars,
    );
    cell.child(search_highlight::render_highlighted_inline(
        preview,
        terms,
        text_color,
        highlight_bg,
        highlight_text,
        font_size,
        None,
    ))
}

/// 是否展示备注行。
///
/// 备注为空时不展示；按住「显示原文」查看选中项时不展示；搜索命中内容却没命中
/// 备注时不展示——否则这一行只显示备注，用户看不出它为什么命中。规则与主列表
/// 卡片一致（`clipboard_card` 的 `show_note_preview`）。
fn shows_note_preview(
    note: &str,
    note_matches: bool,
    content_matches: bool,
    show_original_on_hover: bool,
    selected: bool,
) -> bool {
    !(note.is_empty() || show_original_on_hover && selected || (content_matches && !note_matches))
}

fn parse_hex_for_tag(hex: &str) -> Rgba {
    use crate::core::types::parse_hex_color;
    parse_hex_color(hex)
        .map(|(r, g, b)| rgb(((r as u32) << 16) | ((g as u32) << 8) | b as u32))
        .unwrap_or(rgb(0x3b82f6))
}

/// Pick a border color that contrasts with the swatch's perceived brightness.
/// Light colors get a dark border, dark colors get a light border — so the
/// swatch is always visible regardless of theme or color value.
fn color_border_for_swatch(swatch: Rgba) -> Rgba {
    // ITU-R BT.601 perceived brightness (gpui Rgba uses 0.0–1.0 floats)
    let lum = 0.299 * swatch.r + 0.587 * swatch.g + 0.114 * swatch.b;
    if lum > 0.55 {
        // Light swatch → dark semi-transparent border
        rgba(0x00000030)
    } else {
        // Dark swatch → light semi-transparent border
        rgba(0xffffff30)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn source_row_expands_the_popup_without_shrinking_the_list() {
        for has_tag in [false, true] {
            for has_type in [false, true] {
                let without = super::calc_quick_window_height(has_tag, has_type, false);
                let with = super::calc_quick_window_height(has_tag, has_type, true);
                assert_eq!(with - without, super::SOURCE_ROW_HEIGHT + 1.);
                let bars = super::quick_bars_height(has_tag, has_type, true);
                assert_eq!(
                    with - bars - super::HINT_BAR_HEIGHT,
                    super::VISIBLE_ROWS as f32 * super::ROW_HEIGHT + super::LIST_INSET * 2.
                );
            }
        }
    }

    // 注意：不使用 `use super::*`——quick_paste.rs 顶层 `use gpui::*` 会带入
    // gpui 的 `test` 属性宏，与 `#[test]` 冲突导致递归展开错误。
    use super::{
        collect_quick_item_indices, compute_alt_modes, is_quick_item_available,
        normalize_quick_selection, quick_item_available_by_id, shows_note_preview,
        snapshot_selected_id, VISIBLE_ROWS,
    };
    use crate::core::types::FileInfo;
    use crate::core::types::{ClipboardItem, ContentType, FileData, RichData};
    use std::path::Path;

    fn make_item(
        id: i64,
        content_type: ContentType,
        image_path: &str,
        file_data: &str,
        rich_data: &str,
    ) -> ClipboardItem {
        ClipboardItem {
            id,
            content_type,
            full_text: format!("item {id}"),
            content_hash: 0x100 + id as u64,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            image_path: image_path.to_string(),
            image_width: 0,
            image_height: 0,
            rich_data: rich_data.to_string(),
            file_data: file_data.to_string(),
            is_favorite: false,
            note: String::new(),
            source_app_name: String::new(),
            source_app_icon: String::new(),
            size: 0,
            tags: Vec::new(),
            meta_type: String::new(),
            custom_hotkey: String::new(),
            custom_hotkey_format: String::new(),
            existence_observed_at: String::new(),
        }
    }

    fn text_item(id: i64) -> ClipboardItem {
        make_item(id, ContentType::PlainText, "", "", "")
    }

    fn local_image(id: i64, path: &str) -> ClipboardItem {
        make_item(id, ContentType::Image, path, "", "")
    }

    fn remote_image(id: i64, path: &str) -> ClipboardItem {
        let rich = RichData {
            remote_host: Some("NAS01".to_string()),
            ..Default::default()
        };
        make_item(id, ContentType::Image, path, "", &rich.to_json())
    }

    fn single_file(id: i64, path: &str) -> ClipboardItem {
        let fd = FileData {
            files: vec![FileInfo {
                name: "file".to_string(),
                path: path.to_string(),
                is_dir: false,
            }],
            ..Default::default()
        };
        make_item(id, ContentType::File, "", &fd.to_json(), "")
    }

    fn multi_file(id: i64, paths: &[&str]) -> ClipboardItem {
        let fd = FileData {
            files: paths
                .iter()
                .map(|p| FileInfo {
                    name: "file".to_string(),
                    path: p.to_string(),
                    is_dir: false,
                })
                .collect(),
            ..Default::default()
        };
        make_item(id, ContentType::File, "", &fd.to_json(), "")
    }

    /// 模拟行数据管道的页内槽位：(slot, item_id)。
    fn page_slots(
        indices: &[usize],
        items: &[ClipboardItem],
        first_visible: usize,
    ) -> Vec<(usize, i64)> {
        indices
            .iter()
            .skip(first_visible)
            .take(VISIBLE_ROWS)
            .enumerate()
            .filter_map(|(slot, &source_index)| items.get(source_index).map(|it| (slot, it.id)))
            .collect()
    }

    #[test]
    fn test_filter_before_pagination_compacts_first_page() {
        let items = vec![
            text_item(1),
            text_item(2),
            local_image(3, "/missing/3.png"),
            single_file(4, "/missing/4.txt"),
            text_item(5),
            text_item(6),
            text_item(7),
        ];
        let indices = collect_quick_item_indices(&items, |_| false);
        let ids: Vec<i64> = indices.iter().map(|&i| items[i].id).collect();
        assert_eq!(ids, vec![1, 2, 5, 6, 7]);
        // 第一页槽位从 0 重新编号，无空槽。
        assert_eq!(
            page_slots(&indices, &items, 0),
            vec![(0, 1), (1, 2), (2, 5), (3, 6), (4, 7)]
        );
    }

    #[test]
    fn test_compacted_sequence_paginates_without_gaps() {
        // 原始 8 条中 2、4 无效 → 6 条有效。
        let items = vec![
            text_item(1),
            local_image(2, "/missing/2.png"),
            text_item(3),
            single_file(4, "/missing/4.txt"),
            text_item(5),
            text_item(6),
            text_item(7),
            text_item(8),
        ];
        let indices = collect_quick_item_indices(&items, |_| false);
        let ids: Vec<i64> = indices.iter().map(|&i| items[i].id).collect();
        assert_eq!(ids, vec![1, 3, 5, 6, 7, 8]);
        // 第二页（first_visible = 5）从第 6 个有效项开始，无重复、无跳过。
        assert_eq!(page_slots(&indices, &items, 5), vec![(0, 8)]);
    }

    #[test]
    fn test_visible_slot_maps_to_compacted_item() {
        let items = vec![
            text_item(1),
            text_item(2),
            local_image(3, "/missing/3.png"),
            single_file(4, "/missing/4.txt"),
            text_item(5),
            text_item(6),
            text_item(7),
        ];
        let indices = collect_quick_item_indices(&items, |_| false);
        // 数字键 3 → 视口内槽位 2（0 基）→ 过滤后第 3 项 → 原始 ID 5。
        let source = indices[2];
        assert_eq!(items[source].id, 5);
    }

    #[test]
    fn test_all_invalid_items_produce_empty_sequence() {
        let items = vec![
            local_image(1, "/missing/1.png"),
            single_file(2, "/missing/2.txt"),
        ];
        let indices = collect_quick_item_indices(&items, |_| false);
        assert!(indices.is_empty());
        // 选中 ID 解析为 None（模拟 selected_item_id 的防御性读取）。
        let selected_id = indices
            .first()
            .and_then(|&si| items.get(si))
            .map(|it| it.id);
        assert_eq!(selected_id, None);
        // 空序列时选中位置归零。
        assert_eq!(normalize_quick_selection(0, 0, indices.len()), (0, 0));
    }

    #[test]
    fn test_existing_filter_semantics_are_preserved() {
        let items = vec![
            text_item(1),
            local_image(2, "/exists/2.png"),
            local_image(3, "/missing/3.png"),
            remote_image(4, "/missing/4.png"), // 远程缺失路径 → 保留
            local_image(5, ""),                // 空 image_path → 保留
            single_file(6, "/exists/6.txt"),
            single_file(7, "/missing/7.txt"),
            multi_file(8, &["/exists/8a.txt", "/missing/8b.txt"]), // 多文件 → 保留
            make_item(9, ContentType::File, "", "not-json", ""),   // 无法解析 file_data → 保留
        ];
        let indices = collect_quick_item_indices(&items, |p| {
            p == Path::new("/exists/2.png") || p == Path::new("/exists/6.txt")
        });
        let ids: Vec<i64> = indices.iter().map(|&i| items[i].id).collect();
        assert_eq!(ids, vec![1, 2, 4, 5, 6, 8, 9]);
        // 单条目判定与收集结果一致。
        assert!(is_quick_item_available(&items[0], |_| true)); // 文本
        assert!(!is_quick_item_available(&items[2], |_| false)); // 本地缺失图片
        assert!(is_quick_item_available(&items[3], |_| true)); // 远程缺失路径豁免
        assert!(is_quick_item_available(&items[7], |_| true)); // 多文件保留
    }

    #[test]
    fn test_selected_id_comes_from_display_snapshot_not_rebuilt_sequence() {
        // P1-1 回归保护：渲染快照 [1, 2, 3]，选中下标 1（ID 2）。
        // 渲染后更靠前的 ID 1 失效。动作若重建快照，下标 1 会映射到 ID 3（错项）；
        // 修复后基于画面快照解析出 ID 2，复验仍可用 → 粘贴 ID 2（与画面一致）。
        let items = vec![local_image(1, "/exists/1.png"), text_item(2), text_item(3)];
        // 画面快照：渲染时 ID 1 有效。
        let display = collect_quick_item_indices(&items, |_| true);
        assert_eq!(display, vec![0, 1, 2]);
        // 渲染后 ID 1 的源文件失效（无重绘）。
        let items_after = vec![local_image(1, "/missing/1.png"), text_item(2), text_item(3)];
        // 旧实现行为：重建快照后下标 1 → 原始下标 2 → ID 3（错项粘贴）。
        let rebuilt = collect_quick_item_indices(&items_after, |_| false);
        assert_eq!(rebuilt[1], 2);
        assert_eq!(items_after[rebuilt[1]].id, 3);
        // 新实现行为：画面快照解析 → ID 2，复验仍可用 → 粘贴 ID 2。
        let source = display[1];
        let id = items_after[source].id;
        assert_eq!(id, 2);
        assert!(quick_item_available_by_id(&items_after, id, |_| true));
    }

    #[test]
    fn test_invalidated_selected_item_is_rejected() {
        // 选中项自身失效：复验失败，粘贴入口应拒绝而非返回后继条目。
        let items = vec![text_item(1), single_file(2, "/missing/2.txt")];
        // 画面快照（渲染时有效）。
        let display = collect_quick_item_indices(&items, |_| true);
        assert_eq!(display.len(), 2);
        let id = items[display[1]].id;
        assert_eq!(id, 2);
        // 渲染后失效：复验拒绝。
        assert!(!quick_item_available_by_id(&items, id, |_| false));
        // ID 不存在：复验拒绝。
        assert!(!quick_item_available_by_id(&items, 999, |_| true));
    }

    #[test]
    fn test_snapshot_ids_survive_items_reorder() {
        // 9.2 回归保护：快照存 `(源下标, 稳定 ID)`，交互必须用 ID 解析条目身份。
        // 渲染时 items [1, 2, 3]，快照 (0,1),(1,2),(2,3)，选中下标 1 → ID 2。
        let snapshot = vec![(0usize, 1i64), (1, 2), (2, 3)];
        assert_eq!(snapshot_selected_id(&snapshot, 1), Some(2));
        // 渲染后列表头部插入新条目：源下标 1 现在指向 ID 1，但按 ID 仍解析到原条目 2。
        let items_after = vec![text_item(9), text_item(1), text_item(2), text_item(3)];
        let id = snapshot_selected_id(&snapshot, 1).unwrap();
        assert_eq!(id, 2);
        // 按 ID 复验仍指向原条目；旧行为（源下标直接读 items）会读到 ID 1。
        assert!(quick_item_available_by_id(&items_after, id, |_| true));
        let old_read = items_after[snapshot[1].0].id;
        assert_eq!(old_read, 1);
        assert_ne!(old_read, id);
        // 越界下标返回 None。
        assert_eq!(snapshot_selected_id(&snapshot, 5), None);
    }

    #[test]
    fn advanced_scroll_accumulates_precise_deltas_and_keeps_wheel_notches() {
        use gpui::{point, px, ScrollDelta};
        let mut accumulated = 0.0;
        let pixels = |x, y| ScrollDelta::Pixels(point(px(x), px(y)));
        let lines = |x, y| ScrollDelta::Lines(point(x, y));
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, pixels(0.0, -20.0)),
            0
        );
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, pixels(0.0, -20.0)),
            0
        );
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, pixels(0.0, -16.0)),
            1
        );
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, pixels(0.0, 0.0)),
            0
        );
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, pixels(-20.0, 2.0)),
            0
        );
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, pixels(20.0, 0.0)),
            0
        );
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, pixels(36.0, 0.0)),
            -1
        );
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, pixels(0.0, -500.0)),
            1
        );
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, lines(0.0, 3.0)),
            -1
        );
        assert_eq!(accumulated, 0.0);
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, lines(0.0, -0.25)),
            0
        );
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, lines(0.0, -0.25)),
            0
        );
        assert_eq!(
            super::advanced_scroll_step(&mut accumulated, lines(0.0, -0.5)),
            1
        );
    }

    #[test]
    fn advanced_menu_keeps_favorite_between_paste_and_delete_after_unfavorite() {
        let mut item = text_item(42);
        item.is_favorite = true;
        let (before, _) = super::compute_advanced_actions(&item, "bitmap");
        item.is_favorite = false;
        let (after, default) = super::compute_advanced_actions(&item, "bitmap");
        assert_eq!(before, after);
        assert_eq!(after, ["default", "favorite", "delete"]);
        assert_eq!(after[(default + 1) % after.len()], "favorite");
        assert_eq!(after[(2 + after.len() - 1) % after.len()], "favorite");
    }

    #[test]
    fn advanced_action_refresh_tracks_item_through_reorder_or_removal() {
        let reordered = [(0, 42), (1, 10), (2, 11)];
        assert_eq!(super::selected_index_after_refresh(&reordered, 42, 2), 0);
        assert_eq!(super::selected_index_after_refresh(&reordered, 99, 2), 2);
        assert_eq!(
            super::selected_index_after_refresh(&reordered[..1], 99, 2),
            0
        );
        assert_eq!(super::selected_index_after_refresh(&[], 99, 2), 0);
    }

    #[test]
    fn only_image_paste_formats_are_remembered() {
        for mode in ["bitmap", "path", "ocr"] {
            assert_eq!(super::remembered_image_paste_mode(mode), Some(mode));
        }
        for mode in [
            "favorite",
            "delete",
            "confirm_delete",
            "default",
            "file_path",
            "rgb",
            "hex",
        ] {
            assert_eq!(super::remembered_image_paste_mode(mode), None);
        }
    }

    #[test]
    fn deleting_requires_two_activations_for_the_same_item() {
        let mut pending = None;
        assert!(!super::confirm_quick_delete(&mut pending, 1, true));
        assert!(!super::confirm_quick_delete(&mut pending, 2, true));
        assert!(super::confirm_quick_delete(&mut pending, 2, true));
        assert!(!super::confirm_quick_delete(&mut pending, 2, true));
        assert!(super::confirm_quick_delete(&mut pending, 2, true));
        assert!(super::confirm_quick_delete(&mut pending, 1, false));
        assert_eq!(pending, None);
        assert!(!super::confirm_quick_delete(&mut pending, 1, true));
        assert!(super::confirm_quick_delete(&mut pending, 1, false));
        assert_eq!(pending, None);
    }

    #[test]
    fn test_compute_alt_modes_for_item_types() {
        // 图片：默认模式来自设置，模式列表固定。
        let image = local_image(1, "/exists/1.png");
        let (modes, index, mode) = compute_alt_modes(&image, "ocr").unwrap();
        assert_eq!(modes, vec!["bitmap", "path", "ocr"]);
        assert_eq!((index, mode.as_str()), (2, "ocr"));
        // 未知默认模式回退到第一个。
        assert_eq!(compute_alt_modes(&image, "nope").unwrap().0[0], "bitmap");
        // 单文件。
        let file = single_file(2, "/exists/2.txt");
        assert_eq!(
            compute_alt_modes(&file, "bitmap"),
            Some((vec!["file_path".to_string()], 0, "file_path".to_string()))
        );
        // 颜色：hex 文本 → rgb，非 hex → hex。
        let mut c = make_item(3, ContentType::PlainText, "", "", "");
        c.meta_type = "color".to_string();
        c.full_text = "#ff0000".to_string();
        assert_eq!(compute_alt_modes(&c, "bitmap").unwrap().0, vec!["rgb"]);
        c.full_text = "red".to_string();
        assert_eq!(compute_alt_modes(&c, "bitmap").unwrap().0, vec!["hex"]);
        // 文本等无高级模式。
        assert_eq!(compute_alt_modes(&text_item(4), "bitmap"), None);
    }

    #[test]
    fn test_selection_normalizes_after_count_shrinks() {
        // 可用数量为 0 → 归零。
        assert_eq!(normalize_quick_selection(2, 3, 0), (0, 0));
        // 选中越界 → 收缩到最后一个有效条目。
        assert_eq!(normalize_quick_selection(7, 0, 5), (4, 0));
        // 视口起点越界 → 收缩到最后一个有效页面起点。
        assert_eq!(normalize_quick_selection(6, 20, 7), (6, 5));
        // 选中在视口下方 → 视口跟随下移保证可见。
        assert_eq!(normalize_quick_selection(5, 0, 7), (5, 1));
        // 选中在视口上方 → 视口跟随上移。
        assert_eq!(normalize_quick_selection(2, 4, 7), (2, 2));
    }

    #[test]
    fn search_preview_prefers_the_side_that_matched() {
        // 没有搜索词：备注照常优先（现状不变）。
        assert!(shows_note_preview("my note", false, false, false, false));
        // 命中内容、备注不含搜索词：备注让位，否则这一行看不出为什么命中。
        assert!(!shows_note_preview("my note", false, true, false, false));
        // 备注自己命中：显示备注，高亮画在备注上。
        assert!(shows_note_preview("my note", true, true, false, false));
        // 内容与备注都命中：备注优先，与主列表卡片一致。
        assert!(shows_note_preview("my note", true, true, true, false));
        // 备注为空：永远不显示备注行。
        assert!(!shows_note_preview("", false, false, false, false));
        // 选中项按住「显示原文」：即使命中的是备注也显示内容。
        assert!(!shows_note_preview("my note", true, false, true, true));
        // 未选中时「显示原文」不生效。
        assert!(shows_note_preview("my note", false, false, true, false));
    }
}
