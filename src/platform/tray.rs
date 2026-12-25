//! --- System tray - platform implementation using tray-icon ---

use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem},
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

/// Tray action events
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrayAction {
    Show,
    OpenSettings,
    Restart,
    Quit,
    CheckUpdate,
}

use crate::core::i18n_keys::I18nKey;

/// System tray manager
pub struct TrayManager {
    #[allow(dead_code)]
    tray: TrayIcon,
    /// Keep menu item objects alive — dropping them may invalidate
    /// internal muda references and cause menu text to disappear.
    #[allow(dead_code)]
    _version_item: MenuItem,
    #[allow(dead_code)]
    _check_update_item: MenuItem,
    #[allow(dead_code)]
    _sep: PredefinedMenuItem,
    #[allow(dead_code)]
    _items: [MenuItem; 4],
    check_update_id: tray_icon::menu::MenuId,
    show_id: tray_icon::menu::MenuId,
    settings_id: tray_icon::menu::MenuId,
    restart_id: tray_icon::menu::MenuId,
    quit_id: tray_icon::menu::MenuId,
}

impl TrayManager {
    pub fn new() -> Result<Self, String> {
        let icon = create_icon()?;

        let menu = Menu::new();

        // --- Version label (disabled, gray) ---
        let version_text = format!("Clippi v{}", env!("CARGO_PKG_VERSION"));
        let version_item = MenuItem::new(&version_text, false, None);

        // --- Separator between version and functional items ---
        let sep = PredefinedMenuItem::separator();

        // Check for updates button
        let check_update_item = MenuItem::new(I18nKey::TrayCheckUpdate.text(), true, None);
        let check_update_id = check_update_item.id().clone();

        // --- Existing functional menu items ---
        let show_item = MenuItem::new(I18nKey::TrayShow.text(), true, None);
        let settings_item = MenuItem::new(I18nKey::TraySettings.text(), true, None);
        let restart_item = MenuItem::new(I18nKey::TrayRestart.text(), true, None);
        let quit_item = MenuItem::new(I18nKey::TrayQuit.text(), true, None);

        let show_id = show_item.id().clone();
        let settings_id = settings_item.id().clone();
        let restart_id = restart_item.id().clone();
        let quit_id = quit_item.id().clone();

        menu.append_items(&[
            &version_item,
            &sep,
            &check_update_item,
            &show_item,
            &settings_item,
            &restart_item,
            &quit_item,
        ])
        .map_err(|e| format!("Failed to append tray menu items: {e}"))?;

        let tray = TrayIconBuilder::new()
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_tooltip("Clippi")
            .build()
            .map_err(|e| format!("Failed to create tray icon: {e}"))?;

        Ok(Self {
            tray,
            _version_item: version_item,
            _check_update_item: check_update_item,
            _sep: sep,
            _items: [show_item, settings_item, restart_item, quit_item],
            check_update_id,
            show_id,
            settings_id,
            restart_id,
            quit_id,
        })
    }

    /// Poll for tray events - call this from main thread
    pub fn poll(&self) -> Option<TrayAction> {
        // --- Check double-click ---
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::DoubleClick { .. } = event {
                return Some(TrayAction::Show);
            }
        }

        // --- Check menu events ---
        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.show_id {
                return Some(TrayAction::Show);
            }
            if event.id == self.settings_id {
                return Some(TrayAction::OpenSettings);
            }
            if event.id == self.restart_id {
                return Some(TrayAction::Restart);
            }
            if event.id == self.quit_id {
                return Some(TrayAction::Quit);
            }
            if event.id == self.check_update_id {
                return Some(TrayAction::CheckUpdate);
            }
        }

        None
    }

    /// Toggle the red-dot indicator on the version label when an update is available.
    pub fn set_update_available(&mut self, available: bool) {
        let base = format!("Clippi v{}", env!("CARGO_PKG_VERSION"));
        let text = if available {
            format!("\u{25cf}  {}", base) // ● (U+25CF) + space
        } else {
            base
        };
        self._version_item.set_text(&text);
    }

    /// Update all menu item texts when language changes.
    /// muda supports live text updates — no tray recreation needed.
    pub fn update_language(&mut self) {
        self._check_update_item
            .set_text(I18nKey::TrayCheckUpdate.text());
        self._items[0].set_text(I18nKey::TrayShow.text());
        self._items[1].set_text(I18nKey::TraySettings.text());
        self._items[2].set_text(I18nKey::TrayRestart.text());
        self._items[3].set_text(I18nKey::TrayQuit.text());
    }
}

fn create_icon() -> Result<Icon, String> {
    #[cfg(target_os = "windows")]
    let icon_bytes = include_bytes!("../../assets/LOGO_notext.ico");
    #[cfg(target_os = "macos")]
    let icon_bytes = include_bytes!("../../assets/LOGO_notext.png");
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let icon_bytes = include_bytes!("../../assets/LOGO_notext.png");

    let img = image::load_from_memory(icon_bytes)
        .map_err(|e| format!("Failed to load logo icon: {e}"))?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Icon::from_rgba(rgba.into_raw(), width, height)
        .map_err(|e| format!("Failed to create icon from RGBA: {e}"))
}

#[cfg(test)]
mod tests {
    use super::create_icon;

    #[test]
    fn embedded_tray_icon_decodes() {
        assert!(create_icon().is_ok());
    }
}
