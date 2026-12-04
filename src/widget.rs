use std::cell::Cell;
use std::collections::HashMap;

use chrono::{Local, Locale};

use crate::config::{Config, RemoteControlConfig};

/// Detect the user's locale from the usual POSIX environment variables.
///
/// Returns `Locale::POSIX` if the environment says nothing or the name
/// is not recognised by chrono.
fn detect_locale() -> Locale {
    let raw = std::env::var("LC_TIME")
        .or_else(|_| std::env::var("LC_ALL"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default();
    // Strip encoding suffix: "de_CH.UTF-8" -> "de_CH"
    let name = raw.split('.').next().unwrap_or("");
    Locale::try_from(name).unwrap_or(Locale::POSIX)
}

/// Common interface for all dashboard widgets.
///
/// Each widget lives in its own module and implements this trait.
/// The [`create_widgets`] factory inspects the loaded [`Config`] and
/// returns only the widgets whose configuration section is present
/// (the Clock widget is always included).
pub trait Widget {
    /// Slint `current-widget` ID for this widget.
    fn id(&self) -> i32;

    /// Stable, lower-case identifier used by the remote-control HTTP API
    /// (e.g. `POST /widget/clock`).
    fn name(&self) -> &'static str;

    /// Called once at startup on the **main thread**.
    ///
    /// Use this for initial UI property setup, creating main-thread timers,
    /// and/or spawning background threads.
    fn init(&mut self, dashboard: &crate::Dashboard);

    /// Called each time this widget becomes the visible widget.
    ///
    /// Default implementation is a no-op.
    fn on_activate(&self, _dashboard: &crate::Dashboard) {}

    /// Called when another widget replaces this one on screen.
    ///
    /// Default implementation is a no-op.
    fn on_deactivate(&self) {}

    /// Whether automatic switches (auto-cycle, Snapcast) must leave this
    /// widget on screen.  Manual switches still work.  Default: no.
    fn holds_screen(&self) -> bool {
        false
    }

    /// Whether this widget is currently active.
    ///
    /// Inactive widgets are skipped by the auto-cycle timer but can still
    /// be reached via manual TAB switching.  Default: always active.
    fn is_active(&self) -> bool {
        true
    }
}

/// Owns the widget list and centralises all widget-switching logic.
///
/// Lives on the main thread as `Rc<WidgetController>`.  The Slint
/// callbacks (`next-widget`, `activate-widget`, `deactivate-widget`) and
/// the auto-cycle timer all delegate to methods on this struct.
///
/// The controller is the source of truth for which widget position is
/// currently displayed.  It tracks position internally via a `Cell<usize>`
/// so callers never need to look up the current widget from Slint.
///
/// Holds a [`slint::Weak`] reference to the dashboard so callbacks don't
/// have to thread it through every call.  Methods are no-ops when the
/// dashboard has been dropped.
pub struct WidgetController {
    widgets: Vec<Box<dyn Widget>>,
    current: Cell<usize>,
    locale: Locale,
    dashboard: slint::Weak<crate::Dashboard>,
    start_blanked: bool,
}

impl WidgetController {
    /// Set the initial widget and initialise every widget
    /// (main-thread setup + background thread spawning).
    pub fn init_all(&mut self) {
        let Some(dashboard) = self.dashboard.upgrade() else {
            return;
        };
        self.current.set(0);
        dashboard.set_current_widget(self.widgets[0].id());
        dashboard.set_blanked(self.start_blanked);
        for w in self.widgets.iter_mut() {
            w.init(&dashboard);
        }
    }

    /// Update the shared `current-time` and `current-date` Slint properties
    /// using the controller's locale.
    pub fn update_time(&self) {
        let Some(dashboard) = self.dashboard.upgrade() else {
            return;
        };
        let now = Local::now();
        dashboard.set_current_time(now.format("%H:%M").to_string().into());
        dashboard.set_current_date(
            now.format_localized("%a %d %b %Y", self.locale)
                .to_string()
                .into(),
        );
    }

    /// Number of enabled widgets.
    pub fn len(&self) -> usize {
        self.widgets.len()
    }

    /// Switch directly to the widget with the given `id`.
    ///
    /// Used by the `activate-widget` Slint callback so that background
    /// threads (e.g. Snapcast) can request a specific widget.  Updates
    /// internal position, sets the Slint property, and calls `on_activate`.
    pub fn switch_to(&self, id: i32) {
        if let Some(pos) = self.widgets.iter().position(|w| w.id() == id) {
            self.show(pos);
        }
    }

    /// Like [`Self::switch_to`], but for switches the user did not ask for:
    /// ignored while the current widget holds the screen.
    pub fn auto_switch_to(&self, id: i32) {
        if !self.widgets[self.current.get()].holds_screen() {
            self.switch_to(id);
        }
    }

    /// Snapshot of `name → id` for every enabled widget.
    ///
    /// Used by the remote-control HTTP server to translate the widget
    /// name in `POST /widget/<name>` into the numeric id consumed by the
    /// `activate-widget` Slint callback.
    fn widget_name_map(&self) -> HashMap<String, i32> {
        self.widgets
            .iter()
            .map(|w| (w.name().to_string(), w.id()))
            .collect()
    }

    /// Spawn the remote-control HTTP server if `config` is `Some` and
    /// `DASHBOARD_REMOTE_TOKEN` is set.  A token is required: without
    /// it any LAN host could drive the dashboard, so the section is
    /// skipped with a warning when the env var is missing.
    fn spawn_remote_control(&self, config: Option<RemoteControlConfig>) {
        let Some(config) = config else {
            return;
        };
        let Some(token) = crate::config::remote_control_token() else {
            log::warn!(
                "Remote control config present but DASHBOARD_REMOTE_TOKEN not set – skipping"
            );
            return;
        };
        crate::remote::spawn(
            config,
            token,
            self.widget_name_map(),
            self.dashboard.clone(),
        );
    }

    /// Advance to the next widget, wrapping around.
    ///
    /// When `active_only` is true, inactive widgets are skipped (used by
    /// the auto-cycle timer and `deactivate_current`).  When false, all
    /// enabled widgets are candidates (used by manual TAB switching).
    pub fn advance(&self, active_only: bool) {
        let cur = self.current.get();
        if active_only && self.widgets[cur].holds_screen() {
            return;
        }
        let len = self.widgets.len();
        for offset in 1..=len {
            let pos = (cur + offset) % len;
            if !active_only || self.widgets[pos].is_active() {
                self.show(pos);
                return;
            }
        }
        // All widgets inactive (unlikely) — stay on current.
    }

    /// If the currently displayed widget is inactive, advance to the
    /// next active widget.
    pub fn deactivate_current(&self) {
        if !self.widgets[self.current.get()].is_active() {
            self.advance(true);
        }
    }

    /// Internal helper: switch to the widget at `pos`.
    fn show(&self, pos: usize) {
        let previous = self.current.replace(pos);
        if previous != pos {
            self.widgets[previous].on_deactivate();
        }
        let Some(dashboard) = self.dashboard.upgrade() else {
            return;
        };
        let w = &self.widgets[pos];
        dashboard.set_current_widget(w.id());
        w.on_activate(&dashboard);
    }
}

/// Build the list of enabled widgets from the application config and
/// return a [`WidgetController`] that owns them.
///
/// Widget order: HomeAssistant (0), NowPlaying/Snapcast (1), Clock (2),
/// DailyVerse (3), Quotes (4), Weather (5), YouTube (6).  Optional widgets are only
/// included when their config section is present.
pub fn create_widgets(
    config: Config,
    dashboard: slint::Weak<crate::Dashboard>,
) -> WidgetController {
    let mut widgets: Vec<Box<dyn Widget>> = Vec::new();
    let ha_token = crate::config::homeassistant_token();

    if let Some(ha_config) = config.homeassistant {
        if let Some(token) = ha_token.clone() {
            widgets.push(Box::new(crate::homeassistant::HomeAssistantWidget::new(
                ha_config, token,
            )));
        } else {
            log::warn!(
                "HomeAssistant config present but HOMEASSISTANT_TOKEN not set – skipping widget"
            );
        }
    }
    if let Some(sc_config) = config.snapcast {
        widgets.push(Box::new(crate::snapcast::SnapcastWidget::new(sc_config)));
    }
    widgets.push(Box::new(crate::clock::ClockWidget::new()));
    if let Some(dv_config) = config.daily_verse {
        widgets.push(Box::new(crate::dailyverse::DailyVerseWidget::new(
            dv_config,
        )));
    }
    if let Some(quotes_config) = config.quotes {
        widgets.push(Box::new(crate::quotes::QuotesWidget::new(quotes_config)));
    }
    if let Some(weather_config) = config.weather {
        if let Some(token) = ha_token {
            widgets.push(Box::new(crate::weather::WeatherWidget::new(
                weather_config,
                token,
            )));
        } else {
            log::warn!("Weather config present but HOMEASSISTANT_TOKEN not set – skipping widget");
        }
    }
    #[cfg(feature = "youtube")]
    if let Some(youtube_config) = config.youtube {
        widgets.push(Box::new(crate::youtube::YoutubeWidget::new(youtube_config)));
    }
    #[cfg(not(feature = "youtube"))]
    if config.youtube.is_some() {
        log::warn!("YouTube config present but built without the youtube feature – skipping");
    }

    let controller = WidgetController {
        widgets,
        current: Cell::new(0),
        locale: detect_locale(),
        dashboard,
        start_blanked: config.start_blanked,
    };
    controller.spawn_remote_control(config.remote_control);
    controller
}

#[cfg(test)]
mod tests {
    use super::*;

    impl WidgetController {
        fn for_test(widgets: Vec<Box<dyn Widget>>) -> Self {
            Self {
                widgets,
                current: Cell::new(0),
                locale: Locale::POSIX,
                dashboard: slint::Weak::default(),
                start_blanked: false,
            }
        }
    }

    struct TestWidget {
        widget_id: i32,
        widget_name: &'static str,
    }

    impl Widget for TestWidget {
        fn id(&self) -> i32 {
            self.widget_id
        }
        fn name(&self) -> &'static str {
            self.widget_name
        }
        fn init(&mut self, _dashboard: &crate::Dashboard) {}
    }

    #[test]
    fn widget_name_map_builds_correctly() {
        let widgets: Vec<Box<dyn Widget>> = vec![
            Box::new(TestWidget {
                widget_id: 0,
                widget_name: "homeassistant",
            }),
            Box::new(TestWidget {
                widget_id: 1,
                widget_name: "nowplaying",
            }),
            Box::new(TestWidget {
                widget_id: 2,
                widget_name: "clock",
            }),
        ];
        let controller = WidgetController::for_test(widgets);
        let map = controller.widget_name_map();
        assert_eq!(map.get("homeassistant"), Some(&0));
        assert_eq!(map.get("nowplaying"), Some(&1));
        assert_eq!(map.get("clock"), Some(&2));
        assert_eq!(map.len(), 3);
    }

    /// A widget that holds the screen until it is deactivated.
    struct HoldingWidget {
        holding: Cell<bool>,
    }

    impl Widget for HoldingWidget {
        fn id(&self) -> i32 {
            6
        }
        fn name(&self) -> &'static str {
            "youtube"
        }
        fn init(&mut self, _dashboard: &crate::Dashboard) {}
        fn on_deactivate(&self) {
            self.holding.set(false);
        }
        fn is_active(&self) -> bool {
            self.holding.get()
        }
        fn holds_screen(&self) -> bool {
            self.holding.get()
        }
    }

    /// Controller showing a holding widget, next to a plain widget with ID 1.
    fn holding_controller() -> WidgetController {
        WidgetController::for_test(vec![
            Box::new(HoldingWidget {
                holding: Cell::new(true),
            }),
            Box::new(TestWidget {
                widget_id: 1,
                widget_name: "snapcast",
            }),
        ])
    }

    #[test]
    fn automatic_switches_do_not_replace_holding_widget() {
        let controller = holding_controller();
        controller.auto_switch_to(1);
        controller.advance(true);
        controller.deactivate_current();
        assert_eq!(controller.current.get(), 0);
    }

    #[test]
    fn manual_switches_replace_and_deactivate_holding_widget() {
        let controller = holding_controller();
        controller.advance(false);
        assert_eq!(controller.current.get(), 1);
        assert!(!controller.widgets[0].is_active());

        let controller = holding_controller();
        controller.switch_to(1);
        assert_eq!(controller.current.get(), 1);
        assert!(!controller.widgets[0].is_active());
    }

    #[test]
    fn automatic_switch_works_once_released() {
        let controller = holding_controller();
        controller.widgets[0].on_deactivate();
        controller.auto_switch_to(1);
        assert_eq!(controller.current.get(), 1);
    }

    #[test]
    fn widget_name_map_empty() {
        let controller = WidgetController::for_test(vec![]);
        let map = controller.widget_name_map();
        assert!(map.is_empty());
    }
}
