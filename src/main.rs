#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::borrow::Cow;

use gpui::*;

#[cfg(any(target_os = "windows", target_os = "macos"))]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

// --- Core modules are UI-framework independent — keep them ---
mod core;
// --- Platform modules are UI-framework independent — keep them ---
mod platform;
// --- GPUI state layer (new) ---
mod state;
// --- GPUI UI components (new) ---
mod ui;
// --- GPUI polling and services ---
mod services;

// Root view lives in ui::root — use that instead of inline ClippiApp
use core::settings::AppSettings;
use state::app::AppState;
use ui::quick_paste::{quick_window_height, QuickPasteView, QUICK_WINDOW_WIDTH};
use ui::root::RootView;
use ui::window_manager::WindowManager;

/// When the process started, for startup phase timings in `clippi.log`.
///
/// The reported "the first ~30 s after launch are laggy / the panel does not
/// answer" could not be measured from the old log, which had no timing at all.
/// Every startup milestone now prints `+Nms`, so a slow phase is identifiable
/// without a profiler on the user's machine.
static STARTUP_AT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Milliseconds since the process started (0 if called before `main`).
pub(crate) fn startup_ms() -> u128 {
    STARTUP_AT
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis()
}

fn is_restart() -> bool {
    std::env::args().any(|arg| arg == "--restart")
}

fn ensure_single_instance() -> bool {
    // Bind a TCP port and leak the listener so the port stays held for the
    // entire process lifetime.  Without the leak the listener is dropped
    // immediately after is_ok(), the OS reclaims the port, and the next
    // instance can bind it — defeating the single-instance guard.
    match std::net::TcpListener::bind("127.0.0.1:19876") {
        Ok(listener) => {
            Box::leak(Box::new(listener));
            true
        }
        Err(_) => false,
    }
}

fn init_logging() {
    let log_path = core::paths::log_path();
    if let Some(parent) = log_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(&log_path) {
        if meta.len() > 1_000_000 {
            let old = log_path.with_extension("log.old");
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(&log_path, &old);
        }
    }
    if let Ok(file) = std::fs::File::create(&log_path) {
        // Local time in the log: the previous timestamps were UTC, which made
        // "when did this happen" impossible to line up with the wall clock next
        // to it (a 20:51 launch appeared as 12:51 in clippi.log).
        let mut config = simplelog::ConfigBuilder::new();
        let _ = config.set_time_offset_to_local();
        let _ = simplelog::WriteLogger::init(simplelog::LevelFilter::Info, config.build(), file);
    }
}

/// Local wall-clock time the binary was built, from the epoch embedded by
/// `build.rs`; `unknown` when the build script could not determine it.
fn build_time_local() -> String {
    option_env!("CLIPPI_BUILD_EPOCH")
        .and_then(|epoch| epoch.parse::<i64>().ok())
        .and_then(|epoch| chrono::DateTime::from_timestamp(epoch, 0))
        .map(|built| {
            built
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string()
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// Send panics to the log file as well as stderr.
///
/// GPUI does not catch panics, so a panic anywhere in startup terminates the
/// process; without a hook the log ends at the last line before it and the
/// failure looks like the app never started.
fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("Panic: {info}");
        default_hook(info);
    }));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeferredStartupAction {
    InitializeHotkey,
    /// Release items list + checkpoint + trim working set.
    /// Used when the window starts hidden (silent_start) to keep
    /// memory low without calling hide() (which would be redundant).
    ReleaseMemory,
}

fn deferred_startup_actions(silent_start: bool, _auto_check: bool) -> Vec<DeferredStartupAction> {
    let mut actions = vec![DeferredStartupAction::InitializeHotkey];
    if silent_start {
        actions.push(DeferredStartupAction::ReleaseMemory);
    }
    actions
}

/// Parse an ICO file from embedded bytes and create an HICON.
///
/// The ICO format structure:
/// - Header (6 bytes): reserved(u16) + type(u16) + count(u16)
/// - Directory entries (16 bytes each): width, height, colors, reserved,
///   planes, bpp, image_size, image_offset
/// - At each image_offset: raw DIB image data that `CreateIconFromResourceEx`
///   accepts directly.
///
/// Picks the largest embedded icon for best visual quality.
#[cfg(target_os = "windows")]
fn load_icon_from_embedded_bytes(ico_data: &[u8]) -> Option<isize> {
    use windows_sys::Win32::UI::WindowsAndMessaging::CreateIconFromResourceEx;

    // Parse ICO header
    if ico_data.len() < 6 {
        return None;
    }
    let _reserved = u16::from_le_bytes([ico_data[0], ico_data[1]]);
    let img_type = u16::from_le_bytes([ico_data[2], ico_data[3]]);
    let count = u16::from_le_bytes([ico_data[4], ico_data[5]]) as usize;
    if img_type != 1 {
        return None;
    } // 1 = ICO

    let dir_start = 6;
    let dir_size = count * 16;
    if ico_data.len() < dir_start + dir_size {
        return None;
    }

    // Find the entry with the largest image data (best quality icon)
    let mut best_offset = 0u32;
    let mut best_size = 0u32;

    for i in 0..count {
        let entry = dir_start + i * 16;
        let img_size = u32::from_le_bytes([
            ico_data[entry + 8],
            ico_data[entry + 9],
            ico_data[entry + 10],
            ico_data[entry + 11],
        ]);
        if img_size > best_size {
            best_size = img_size;
            best_offset = u32::from_le_bytes([
                ico_data[entry + 12],
                ico_data[entry + 13],
                ico_data[entry + 14],
                ico_data[entry + 15],
            ]);
        }
    }

    if best_size == 0 || best_offset == 0 {
        return None;
    }
    let offset = best_offset as usize;
    let size = best_size as usize;
    if offset + size > ico_data.len() {
        return None;
    }

    // CreateIconFromResourceEx expects the raw icon image bits
    // (BITMAPINFOHEADER + pixels + mask) — exactly what's stored
    // at the directory entry's offset in an .ico file.
    let hicon = unsafe {
        CreateIconFromResourceEx(
            ico_data[offset..].as_ptr(),
            size as u32,
            1,          // fIcon = TRUE
            0x00030000, // version (standard for all Windows icons)
            0,          // cxDesired (use size from data)
            0,          // cyDesired (use size from data)
            0,          // flags (LR_DEFAULTCOLOR)
        )
    };

    if hicon.is_null() {
        None
    } else {
        Some(hicon as isize)
    }
}

/// Log one line describing the data shape that predicts keyword-search cost.
///
/// The reported "typing is laggy / the panel stops appearing" bug could not be
/// reproduced, and `clippi.log` carried no record of the history size or of the
/// settings that multiply the per-keystroke work. On a large history one
/// keyword filter pass reads `keyword_scan_limit` full rows, so these values
/// are what turn a future report into a diagnosis.
///
/// `query_limit`/`keyword_scan_limit` mirror `AppState::query_limit()` and the
/// `KEYWORD_SEARCH_*` constants in `state::app` (private there); they are
/// computed for the log only and change no behaviour. Nothing here may abort
/// startup: a missing database file reports 0 bytes and metadata errors are
/// ignored.
fn log_startup_data_shape(cx: &mut App, state: &Entity<AppState>) {
    let app = state.read(cx);
    let settings = &app.settings;
    let db_path = settings.resolve_db_path();
    let db_bytes = std::fs::metadata(&db_path)
        .map(|meta| meta.len())
        .unwrap_or(0);
    // Same aggregate `AppState::new` loaded for the titlebar: non-transfer
    // history rows (transfer backing rows are internal, not user history).
    let history_rows = app.clearable_history_count();
    let query_limit = if settings.max_items == 0 {
        200usize
    } else {
        (settings.max_items as usize).saturating_mul(2).max(200)
    };
    let keyword_scan_limit = query_limit.saturating_mul(8).clamp(1_000, 10_000);
    log::info!(
        "startup: data db=\"{}\" db_bytes={} history_rows={} max_items={} card_height_mode={} auto_detect_links={} search_favorites_first={} source_app_filter={} quick_hotkey_enabled={} query_limit={} keyword_scan_limit={}",
        db_path.display(),
        db_bytes,
        history_rows,
        settings.max_items,
        settings.card_height_mode,
        settings.auto_detect_links,
        settings.search_favorites_first,
        settings.show_source_app && settings.source_app_filter_enabled,
        settings.quick_hotkey_enabled,
        query_limit,
        keyword_scan_limit,
    );
}

fn main() {
    let _ = STARTUP_AT.set(std::time::Instant::now());
    // --- Detect portable mode before loading any settings (so config/log paths ---
    // --- are resolved correctly). Must run before init_logging() and ---
    // --- AppSettings::load(). ---
    core::paths::init_portable_mode();
    core::paths::migrate_legacy_files();
    // If running in portable mode for the first time after upgrading from
    // --- a non-portable install, migrate existing data from the system dir. ---
    core::paths::migrate_portable_data();
    init_logging();
    install_panic_hook();

    // Build identity + wall clock, first thing in the log: a report and its log
    // can then be tied to an exact binary (locally rebuilt debug vs shipped
    // release) and to the local time the run started.
    log::info!(
        "startup: clippi {} build={} built={} started={} pid={} exe={}",
        env!("CARGO_PKG_VERSION"),
        option_env!("CLIPPI_BUILD_ID").unwrap_or("unknown"),
        build_time_local(),
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f %:z"),
        std::process::id(),
        std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_default()
    );

    // --restart: 跳过单实例检测（旧进程 TCP 端口尚未被 OS 回收）
    // Below init_logging() so a rejected launch still leaves a line in the log.
    if !is_restart() && !ensure_single_instance() {
        log::warn!("Another instance already holds the single-instance port; exiting");
        return;
    }

    // Clean up leftover temp files from previous updates.
    crate::services::updater::cleanup_temp();

    log::info!("Starting Clippi (GPUI experiment)");

    gpui_platform::application().with_assets(ui::assets::PickerAssets).run(|cx: &mut App| {
        cx.on_app_quit(|_| {
            if !crate::services::usage_touch::flush() {
                log::warn!("Quitting before all usage timestamps could be saved");
            }
            async {}
        }).detach();
        gpui_component::init(cx);
        // --- iconfont.ttf has an 'm' glyph added (mapped to first icon ---
        // --- glyph) because GPUI's load_family skips any font without ---
        // --- glyph_for_char('m') — icon-only fonts would be silently ---
        // --- dropped and render as tofu (□). The CTFontManager path ---
        // --- registers with the system as a fallback. ---
        #[cfg(target_os = "macos")]
        {
            use objc2::AnyThread;
            use objc2_foundation::NSURL;
            use std::io::Write;

            let font_bytes = include_bytes!("../assets/fonts/iconfont.ttf");
            let tmp_dir = std::env::temp_dir();
            let font_path = tmp_dir.join("clippi_iconfont.ttf");
            if let Ok(mut f) = std::fs::File::create(&font_path) {
                if f.write_all(font_bytes).is_ok() {
                    let path_str = font_path.to_string_lossy();
                    let path_ns = objc2_foundation::NSString::from_str(&path_str);
                    let url = NSURL::initFileURLWithPath(NSURL::alloc(), &path_ns);
                    extern "C" {
                        fn CTFontManagerRegisterFontsForURL(
                            url: *const std::ffi::c_void,
                            scope: u32,
                            error: *mut *const std::ffi::c_void,
                        ) -> bool;
                    }
                    const K_CT_FONT_MANAGER_SCOPE_PROCESS: u32 = 1;
                    // Retained<T>::as_ptr is the safe way to get the inner
                    // pointer without transmute.
                    let url_ptr: *const std::ffi::c_void =
                        objc2::rc::Retained::as_ptr(&url) as *const std::ffi::c_void;
                    // SAFETY: `url_ptr` is a valid CFURLRef obtained from
                    // Retained::as_ptr. CTFontManagerRegisterFontsForURL is a
                    // read-only registration call — it makes the font available
                    // to the process and has no other side effects.
                    unsafe {
                        CTFontManagerRegisterFontsForURL(
                            url_ptr,
                            K_CT_FONT_MANAGER_SCOPE_PROCESS,
                            std::ptr::null_mut(),
                        );
                    }
                }
            }
        }

        // --- CGFont→Handle::from_native preserves PostScript name & ---
        // --- CoreText traits that GPUI's load_family requires. ---
        // --- (Handle::from_memory via Cow::Owned may lose PostScript ---
        // --- name, causing zed-font-kit to silently drop the font.) ---
        if let Err(err) = cx.text_system().add_fonts(vec![Cow::Borrowed(
            include_bytes!("../assets/fonts/iconfont.ttf").as_slice(),
        )]) {
            log::error!("Failed to load iconfont.ttf: {err}");
        }

        let settings = AppSettings::load();
        // The persisted flag cannot notice a moved exe or a registration removed
        // by a cleaner, which leaves auto-start silently dead; repair it before
        // the first window opens.
        if settings.auto_start {
            core::settings::sync_auto_start_path();
        }
        let effective_language = if settings.language.is_empty() {
            core::settings::detect_system_language()
        } else {
            settings.language.clone()
        };
        ui::i18n::set_language(&effective_language);

        // --- Warn if Accessibility permission is missing on macOS — ---
        // --- required for CGEventPost to HID (Cmd+V paste simulation). ---
        #[cfg(target_os = "macos")]
        {
            if !crate::platform::paste::request_accessibility_permission() {
                log::warn!(
                    "Accessibility 权限未授予，已请求 macOS 显示授权提示。请在 系统设置 → 隐私与安全性 → 辅助功能 中启用 Clippi。"
                );
            }
        }

        // Initialize images cache directory — follows db_path if set.
        core::paths::init_images_dir(&settings.db_path);

        // --- Set gpui_component theme based on user settings (not hardcoded Dark). ---
        let is_dark = match settings.theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => core::settings::is_system_dark_mode(),
        };
        let theme_mode = if is_dark {
            gpui_component::ThemeMode::Dark
        } else {
            gpui_component::ThemeMode::Light
        };
        gpui_component::Theme::change(theme_mode, None, cx);
        gpui_component::Theme::update(cx, |theme| {
            theme.background = Hsla::transparent_black();
        });

        // --- Apply the user's font scale + family. Must run after ---
        // --- `Theme::change` (which resets font_size/font_family to defaults). ---
        ui::font::apply_scale(
            settings
                .font_size_scale
                .unwrap_or_else(|| ui::font::level_scale(&settings.font_size_level)),
        );
        ui::font::set_family(&settings.font_family);
        ui::font::apply_to_global_theme(cx);

        // Calculate initial position (physical pixels) and size (logical pixels)
        // before the settings are moved into AppState.
        let initial_phys_pos = core::frontend::calculate_initial_position(&settings);
        #[cfg(not(target_os = "windows"))]
        let _ = &initial_phys_pos; // used only in the Windows cfg block below
        let (initial_logical_w, initial_logical_h) =
            core::frontend::effective_window_size(&settings);

        // --- Set window_bounds on all platforms so the window is created at the ---
        // --- correct size from the start — avoids a one-frame flash at default ---
        // --- size before SetWindowPos (Windows) or setFrameTopLeftPoint (macOS) ---
        // --- adjusts the position during show_and_focus. ---
        // --- Origin is centered on the primary monitor as a sensible default; ---
        // --- the platform-specific positioning in show_and_focus will move it ---
        // --- to the correct FollowMouse / Remember position on first show. ---
        // --- When silent_start is enabled, create the window hidden ---
        // --- (show: false, focus: false) to avoid a one-frame flash ---
        // --- of the window outline and taskbar icon before the deferred ---
        // --- hide takes effect.  The window is shown later via ---
        // --- WindowManager::show_and_focus() (hotkey / tray). ---
        let window_options = WindowOptions {
            window_background: if cfg!(target_os = "macos") {
                WindowBackgroundAppearance::Opaque
            } else {
                WindowBackgroundAppearance::Transparent
            },
            titlebar: Some(TitlebarOptions {
                title: Some("Clippi".into()),
                appears_transparent: true,
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                Bounds::centered(
                    None,
                    size(px(initial_logical_w), px(initial_logical_h)),
                    cx,
                )
                .origin,
                size(px(initial_logical_w), px(initial_logical_h)),
            ))),
            window_min_size: Some(size(
                px(core::frontend::MIN_WINDOW_WIDTH),
                px(core::frontend::MIN_WINDOW_HEIGHT),
            )),
            show: !settings.silent_start,
            focus: !settings.silent_start,
            ..Default::default()
        };

        let main_task = cx.open_window(
            window_options,
            move |window, cx| {
                #[cfg(target_os = "windows")]
                if let Ok(handle) = window.window_handle() {
                    if let RawWindowHandle::Win32(wh) = handle.as_raw() {
                        platform::window_frame::install(wh.hwnd.get());
                    }
                }
                let silent_start = settings.silent_start;
                let auto_check = settings.auto_check_updates;
                let state = cx.new(|_cx| AppState::new(settings));
                log_startup_data_shape(cx, &state);
                log::info!("startup: state ready at +{}ms", startup_ms());
                let window_manager = cx.new(|cx| WindowManager::new(state.clone(), cx));
                log::info!("startup: window manager ready at +{}ms", startup_ms());

                // --- ── Store raw window handle + set initial position/size ── ---
                #[cfg(target_os = "windows")]
                {
                    if let Ok(handle) = window.window_handle() {
                        if let RawWindowHandle::Win32(wh) = handle.as_raw() {
                            let hwnd = wh.hwnd.get();
                            window_manager.update(cx, |wm, _cx| wm.set_hwnd(hwnd));

                            // Apply the saved native geometry only after the
                            // open-window callback releases GPUI's AppCell borrow,
                            // so synchronous DPI/size callbacks can update GPUI.
                            let scale = initial_phys_pos
                                .map(|(x, y)| platform::monitor::get_scale_factor(x, y))
                                .unwrap_or_else(|| platform::monitor::get_scale_factor(0, 0));
                            let phys_w = (initial_logical_w * scale).round() as i32;
                            let phys_h = (initial_logical_h * scale).round() as i32;
                            cx.spawn(async move |_cx| {
                                use windows_sys::Win32::UI::WindowsAndMessaging::{
                                    SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                                };

                                // Moving and resizing across monitors in one call
                                // makes Windows scale the requested target-DPI size
                                // again while handling WM_DPICHANGED. Move first so
                                // GPUI and the HWND settle on the destination DPI.
                                if let Some((x, y)) = initial_phys_pos {
                                    unsafe {
                                        SetWindowPos(
                                            hwnd as _,
                                            HWND_TOP,
                                            x,
                                            y,
                                            0,
                                            0,
                                            SWP_NOACTIVATE | SWP_NOSIZE,
                                        );
                                    }
                                    cx.background_executor().timer(std::time::Duration::from_millis(1)).await;
                                }

                                // Saved dimensions are logical outer-window sizes;
                                // apply their destination-DPI physical equivalent
                                // only after the DPI transition has completed.
                                unsafe {
                                    SetWindowPos(
                                        hwnd as _,
                                        HWND_TOP,
                                        0,
                                        0,
                                        phys_w,
                                        phys_h,
                                        SWP_NOACTIVATE | SWP_NOMOVE,
                                    );
                                }
                            })
                            .detach();

                            // --- Set window icon via WM_SETICON using embedded ICO bytes. ---
                            // --- Parses the ICO binary directly to create an HICON — ---
                            // --- no filesystem dependency (unlike LoadImageW + temp file). ---
                            {
                                use windows_sys::Win32::UI::WindowsAndMessaging::{
                                    SendMessageW, ICON_BIG, ICON_SMALL, WM_SETICON,
                                };
                                const LOGO_ICO: &[u8] =
                                    include_bytes!("../assets/LOGO_notext.ico");
                                if let Some(hicon) = load_icon_from_embedded_bytes(LOGO_ICO)
                                {
                                    unsafe {
                                        SendMessageW(
                                            hwnd as _,
                                            WM_SETICON,
                                            ICON_BIG as usize,
                                            hicon,
                                        );
                                        SendMessageW(
                                            hwnd as _,
                                            WM_SETICON,
                                            ICON_SMALL as usize,
                                            hicon,
                                        );
                                    }
                                    log::info!("Window icon set from embedded bytes");
                                } else {
                                    log::warn!("Failed to parse embedded ICO data");
                                }
                            }

                        }
                    }
                }

                #[cfg(target_os = "macos")]
                {
                    if let Ok(handle) = window.window_handle() {
                        if let RawWindowHandle::AppKit(wh) = handle.as_raw() {
                            let ns_view =
                                wh.ns_view.as_ptr() as *mut objc2::runtime::AnyObject;
                            let ns_window: *mut objc2_app_kit::NSWindow =
                                unsafe { objc2::msg_send![ns_view, window] };
                            window_manager.update(cx, |wm, _cx| {
                                wm.set_ns_window(ns_window as isize)
                            });
                        }
                    }
                    // GPUI handle for hidden-surface compaction (doc §3.2):
                    // the compact/restore resize must go through the GPUI path
                    // so the MetalRenderer rebuilds its drawable-sized
                    // intermediate textures.
                    let main_handle = gpui::Window::window_handle(window);
                    window_manager.update(cx, |wm, _cx| {
                        wm.set_main_window(main_handle)
                    });
                }

                // --- Apply taskbar icon visibility based on settings ---
                {
                    let hide_taskbar = state.read(cx).settings.hide_taskbar_icon;
                    window_manager.update(cx, |wm, cx| {
                        wm.apply_taskbar_visibility(hide_taskbar, cx);
                    });
                }

                // --- Apply system window behaviors blocking based on settings ---
                {
                    let block_behaviors =
                        state.read(cx).settings.block_system_window_behaviors;
                    if block_behaviors {
                        window_manager.update(cx, |wm, cx| {
                            wm.set_block_system_window_behaviors(true, cx);
                        });
                    }
                }

                let view =
                    cx.new(|cx| RootView::new(window, state.clone(), window_manager.clone(), cx));

                #[cfg(any(target_os = "windows", target_os = "macos"))]
                if let Err(error) = ui::sidebar_window::open(window, view.read(cx).sidebar(), window_manager.clone(), cx) {
                    log::error!("Failed to create tag sidebar window: {error}");
                }

                let quick_h = quick_window_height(state.read(cx));

                let quick_options = WindowOptions {
                    window_background: WindowBackgroundAppearance::Transparent,
                    titlebar: Some(TitlebarOptions {
                        title: Some("Clippi Quick Paste".into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Bounds::centered(
                            None,
                            size(px(QUICK_WINDOW_WIDTH), px(quick_h)),
                            cx,
                        )
                        .origin,
                        size(px(QUICK_WINDOW_WIDTH), px(quick_h)),
                    ))),
                    // The popup is not user-resizable and WindowManager applies
                    // its exact client size whenever it is shown. On Windows,
                    // GPUI 0.2.2 calculates the minimum outer size with a cached
                    // non-client border offset. That offset can still belong to
                    // the previous (larger) DPI while moving between monitors,
                    // which clamps the window a few physical pixels too wide.
                    #[cfg(target_os = "windows")]
                    window_min_size: None,
                    #[cfg(not(target_os = "windows"))]
                    window_min_size: Some(size(
                        px(QUICK_WINDOW_WIDTH),
                        px(ui::quick_paste::calc_quick_window_height(false, false, false)),
                    )),
                    show: false,
                    focus: false,
                    kind: WindowKind::PopUp,
                    is_movable: false,
                    is_resizable: false,
                    is_minimizable: false,
                    ..Default::default()
                };
                let quick_state = state.clone();
                let quick_wm = window_manager.clone();
                let quick_task = cx.open_window(quick_options, move |quick_window, cx| {
                    let quick_view = cx.new(|cx| {
                        QuickPasteView::new(quick_state.clone(), quick_window, cx)
                    });
                    let quick_handle = gpui::Window::window_handle(quick_window);
                    quick_wm.update(cx, |wm, cx| {
                        wm.set_quick_window(quick_handle, quick_view.clone(), cx);
                    });

                    #[cfg(target_os = "windows")]
                    {
                        if let Ok(handle) =
                            raw_window_handle::HasWindowHandle::window_handle(quick_window)
                        {
                            if let RawWindowHandle::Win32(wh) = handle.as_raw() {
                                quick_wm.update(cx, |wm, _cx| wm.set_quick_hwnd(wh.hwnd.get()));
                            }
                        }
                    }

                    #[cfg(target_os = "macos")]
                    {
                        if let Ok(handle) =
                            raw_window_handle::HasWindowHandle::window_handle(quick_window)
                        {
                            if let RawWindowHandle::AppKit(wh) = handle.as_raw() {
                                let ns_view =
                                    wh.ns_view.as_ptr() as *mut objc2::runtime::AnyObject;
                                let ns_window: *mut objc2_app_kit::NSWindow =
                                    unsafe { objc2::msg_send![ns_view, window] };
                                quick_wm.update(cx, |wm, _cx| {
                                    wm.set_quick_ns_window(ns_window as isize)
                                });
                            }
                        }
                    }

                    cx.new(|cx| gpui_component::Root::new(quick_view, quick_window, cx))
                });

                let startup_wm = window_manager.clone();
                cx.spawn(async move |cx| {
                    if let Err(err) = quick_task.await {
                        log::error!("Failed to create quick paste window: {err}");
                    }
                    log::info!("startup: quick window ready at +{}ms", startup_ms());
                    cx.update(|cx| {
                        // Defer startup actions until GPUI has completed the first render.
                        // Hotkey registration must happen on every desktop platform after
                        // the input pipeline and native window handle are ready.
                        for action in deferred_startup_actions(silent_start, auto_check) {
                            let wm = startup_wm.clone();
                            cx.defer(move |cx| match action {
                                DeferredStartupAction::InitializeHotkey => {
                                    wm.update(cx, |wm, cx| wm.init_hotkey(cx));
                                }
                                DeferredStartupAction::ReleaseMemory => {
                                    // Trim the working set at startup in release builds
                                    // (the old low-memory idle behaviour). Debug builds
                                    // skip it: an 826 MB unoptimized binary would fault
                                    // most of itself back in on the first summon, which
                                    // is exactly the "the panel is slow right after
                                    // launch" complaint.
                                    wm.update(cx, |wm, cx| {
                                        wm.release_memory(!cfg!(debug_assertions), cx)
                                    });
                                }
                            });
                        }
                    });
                })
                .detach();

                // --- Intercept window close — hide to background instead of ---
                // --- destroying the window. Returns false to prevent GPUI ---
                // --- from closing the window and exiting the process. ---
                let wm_close = window_manager.clone();
                window.on_window_should_close(cx, move |_window, cx| {
                    wm_close.update(cx, |wm, cx| wm.hide(cx));
                    false
                });

                log::info!("startup: main view ready at +{}ms", startup_ms());
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            },
        );
        cx.spawn(async move |_| {
            main_task.await.expect("Failed to create main window");
        })
        .detach();
    });
}

#[cfg(test)]
mod tests {
    use super::{deferred_startup_actions, DeferredStartupAction};

    /// The startup line must be able to identify the binary: a user report and
    /// its log are only comparable when the log carries the build.
    #[test]
    fn startup_log_carries_a_build_identity_and_wall_clock() {
        let build = option_env!("CLIPPI_BUILD_ID").unwrap_or_default();
        assert!(!build.is_empty(), "build identity must not be empty");
        assert!(
            option_env!("CLIPPI_BUILD_EPOCH").is_some(),
            "build.rs embeds the compile time"
        );
        assert_ne!(
            super::build_time_local(),
            "unknown",
            "the embedded compile time must format as a local date"
        );
    }

    #[test]
    fn startup_always_initializes_hotkey_after_window_setup() {
        // When silent_start is false, no auto_check: only InitializeHotkey.
        assert_eq!(
            deferred_startup_actions(false, false),
            vec![DeferredStartupAction::InitializeHotkey]
        );
        // When silent_start is true, no auto_check: ReleaseMemory follows.
        assert_eq!(
            deferred_startup_actions(true, false),
            vec![
                DeferredStartupAction::InitializeHotkey,
                DeferredStartupAction::ReleaseMemory,
            ]
        );
        // Auto update checks are scheduled by WindowManager's update poller.
        assert_eq!(
            deferred_startup_actions(false, true),
            vec![DeferredStartupAction::InitializeHotkey]
        );
    }
}
