//! Switches for the optional layers: the orthophoto, and the trees and buildings of the
//! surface model. [`crate::tiers::BevBaseState`] applies them, the HUD lists them.

/// What happens to the orthophoto. Hiding keeps its textures, so it is back at once;
/// unloading frees them, so it has to be read from disk again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhotoMode {
    Shown,
    Hidden,
    Unloaded,
}

impl PhotoMode {
    /// T key: show or hide. An unloaded photo gets loaded, because it was asked for.
    pub fn toggle_shown(self) -> Self {
        match self {
            PhotoMode::Shown => PhotoMode::Hidden,
            PhotoMode::Hidden | PhotoMode::Unloaded => PhotoMode::Shown,
        }
    }

    /// U key: free the textures, or load them again.
    pub fn toggle_loaded(self) -> Self {
        match self {
            PhotoMode::Shown | PhotoMode::Hidden => PhotoMode::Unloaded,
            PhotoMode::Unloaded => PhotoMode::Shown,
        }
    }

    pub fn is_loaded(self) -> bool {
        self != PhotoMode::Unloaded
    }
}

/// A layer as the settings panel names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerState {
    On,
    Off,
    /// Switched, but the window that shows it is still being read.
    Loading,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PhotoStatus {
    pub state: LayerState,
    pub loaded: bool,
    /// What its textures take in GPU memory.
    pub vram_bytes: u64,
}

/// The layers of the current view. `None` = the view has no such data, and the panel
/// leaves the rows out instead of listing keys that do nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LayerStatus {
    pub photo: Option<PhotoStatus>,
    pub trees: Option<LayerState>,
}

impl LayerStatus {
    /// Rows for the settings panel, in the format of the other settings.
    pub fn panel_rows(&self) -> Vec<String> {
        let name = |state| match state {
            LayerState::On => "On       ",
            LayerState::Off => "Off      ",
            LayerState::Loading => "Loading  ",
        };
        let mut rows = Vec::new();
        if let Some(photo) = self.photo {
            rows.push(format!("Photo: {} (Press T to toggle)", name(photo.state)));
            rows.push(format!(
                "Photo: {} MB     (Press U to {})",
                photo.vram_bytes / (1024 * 1024),
                if photo.loaded { "free" } else { "load" }
            ));
        }
        if let Some(state) = self.trees {
            rows.push(format!("Trees: {} (Press G to toggle)", name(state)));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_keys_bring_an_unloaded_photo_back_on_screen() {
        use PhotoMode::{Hidden, Shown, Unloaded};
        assert_eq!(Shown.toggle_shown(), Hidden);
        assert_eq!(Hidden.toggle_shown(), Shown);
        assert_eq!(Unloaded.toggle_shown(), Shown);

        assert_eq!(Shown.toggle_loaded(), Unloaded);
        assert_eq!(Hidden.toggle_loaded(), Unloaded);
        assert_eq!(Unloaded.toggle_loaded(), Shown);
    }

    #[test]
    fn panel_lists_only_layers_the_view_has() {
        assert!(LayerStatus::default().panel_rows().is_empty());

        let rows = LayerStatus {
            photo: Some(PhotoStatus {
                state: LayerState::Off,
                loaded: true,
                vram_bytes: 170 * 1024 * 1024,
            }),
            trees: Some(LayerState::Loading),
        }
        .panel_rows();
        assert_eq!(rows.len(), 3);
        assert!(rows[0].starts_with("Photo: Off") && rows[0].contains("Press T"));
        assert!(rows[1].contains("170 MB") && rows[1].contains("Press U to free"));
        // Longer rows would wrap in the panel.
        assert!(rows.iter().all(|r| r.len() <= 38), "{rows:?}");
        assert!(rows[2].starts_with("Trees: Loading") && rows[2].contains("Press G"));

        let unloaded = LayerStatus {
            photo: Some(PhotoStatus {
                state: LayerState::Off,
                loaded: false,
                vram_bytes: 8, // two 1×1 placeholders
            }),
            trees: None,
        }
        .panel_rows();
        assert!(unloaded[1].contains(" 0 MB") && unloaded[1].contains("Press U to load"));
    }
}
