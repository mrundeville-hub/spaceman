use std::path::{Path, PathBuf};

use serde::Serialize;
use spaceman::{
    config::{
        HudPosition, HudStyle, LabFeature, LayoutMode, MenuBarIcon, MouseFollowsFocus,
        UpdateChannel, load_path,
    },
    spacing::{self, SpacingKey},
    swipe::{Fingers, SwipeThreshold},
};

use super::{
    Outcome,
    document::{
        ConfigDoc, EffectiveSettings, LabsDoc, RuleView, SettingsDoc, ShortcutsDoc, WorkspaceDoc,
        resolve_config_path, to_json_pretty,
    },
    help,
    workspaces::split_json_flag,
};

#[derive(Serialize)]
struct PathOutput {
    path: String,
    exists: bool,
}

#[derive(Serialize)]
struct ShowOutput {
    path: String,
    exists: bool,
    version: u32,
    settings: EffectiveSettings,
    #[serde(skip_serializing_if = "Option::is_none")]
    labs: Option<LabsDoc>,
    rules: Vec<RuleView>,
    workspaces: Vec<WorkspaceDoc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    shortcuts: Option<ShortcutsDoc>,
}

#[derive(Serialize)]
struct SettingOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    key: &'static str,
    value: serde_json::Value,
}

#[derive(Serialize)]
struct CheckOutput {
    path: String,
    exists: bool,
    valid: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SettingKey {
    Hud,
    HudStyle,
    HudPosition,
    Layout,
    UpdateChannel,
    MouseFollowsFocus,
    TrackpadSwipe,
    TrackpadSwipeFingers,
    TrackpadSwipeThreshold,
    TrackpadSwipeSuppressScroll,
    MenuBarIcon,
    PauseOnBuiltinDisplay,
    PerDisplayWorkspaces,
    FloatNewWindows,
    Outer,
    Spacing(SpacingKey),
}

impl SettingKey {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.strip_prefix("settings.").unwrap_or(raw) {
            "hud" => Ok(Self::Hud),
            "hud_style" => Ok(Self::HudStyle),
            "hud_position" => Ok(Self::HudPosition),
            "layout" => Ok(Self::Layout),
            "update_channel" => Ok(Self::UpdateChannel),
            "mouse_follows_focus" => Ok(Self::MouseFollowsFocus),
            "trackpad_swipe" => Ok(Self::TrackpadSwipe),
            "trackpad_swipe_fingers" => Ok(Self::TrackpadSwipeFingers),
            "trackpad_swipe_threshold" => Ok(Self::TrackpadSwipeThreshold),
            "trackpad_swipe_suppress_scroll" => Ok(Self::TrackpadSwipeSuppressScroll),
            "menu_bar_icon" => Ok(Self::MenuBarIcon),
            "pause_on_builtin_display" => Ok(Self::PauseOnBuiltinDisplay),
            "per_display_workspaces" => Ok(Self::PerDisplayWorkspaces),
            "float_new_windows" => Ok(Self::FloatNewWindows),
            spacing::OUTER => Ok(Self::Outer),
            other => SpacingKey::parse(other).map(Self::Spacing).ok_or_else(|| {
                format!(
                    "unknown setting {raw:?}; valid keys: hud, hud_style, hud_position, layout, \
                     update_channel, mouse_follows_focus, trackpad_swipe, \
                     trackpad_swipe_fingers, trackpad_swipe_threshold, \
                     trackpad_swipe_suppress_scroll, menu_bar_icon, pause_on_builtin_display, \
                     per_display_workspaces, float_new_windows, gaps.inner, gaps.outer, gaps.top, gaps.bottom, \
                     gaps.left, gaps.right, single_window_max_width, single_window_max_height, \
                     single_window_width_builtin, single_window_width_external"
                )
            }),
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Hud => "hud",
            Self::HudStyle => "hud_style",
            Self::HudPosition => "hud_position",
            Self::Layout => "layout",
            Self::UpdateChannel => "update_channel",
            Self::MouseFollowsFocus => "mouse_follows_focus",
            Self::TrackpadSwipe => "trackpad_swipe",
            Self::TrackpadSwipeFingers => "trackpad_swipe_fingers",
            Self::TrackpadSwipeThreshold => "trackpad_swipe_threshold",
            Self::TrackpadSwipeSuppressScroll => "trackpad_swipe_suppress_scroll",
            Self::MenuBarIcon => "menu_bar_icon",
            Self::PauseOnBuiltinDisplay => "pause_on_builtin_display",
            Self::PerDisplayWorkspaces => "per_display_workspaces",
            Self::FloatNewWindows => "float_new_windows",
            Self::Outer => spacing::OUTER,
            Self::Spacing(key) => key.path(),
        }
    }

    /// What the file asks for, every unset key at its default, as text and as JSON.
    fn read(self, doc: &ConfigDoc) -> (String, serde_json::Value) {
        let settings = &doc.settings;
        match self {
            Self::Hud => {
                let hud = settings.effective_hud();
                (hud.to_string(), serde_json::Value::Bool(hud))
            }
            Self::HudStyle => {
                let style = settings.effective_hud_style().as_str();
                (
                    style.to_owned(),
                    serde_json::Value::String(style.to_owned()),
                )
            }
            Self::HudPosition => {
                let position = settings.effective_hud_position().as_str();
                (
                    position.to_owned(),
                    serde_json::Value::String(position.to_owned()),
                )
            }
            Self::Layout => {
                let layout = settings.effective_layout().as_str();
                (
                    layout.to_owned(),
                    serde_json::Value::String(layout.to_owned()),
                )
            }
            Self::UpdateChannel => {
                let channel = settings.effective_update_channel().as_str();
                (
                    channel.to_owned(),
                    serde_json::Value::String(channel.to_owned()),
                )
            }
            Self::MouseFollowsFocus => {
                let mode = settings.effective_mouse_follows_focus().as_str();
                (mode.to_owned(), serde_json::Value::String(mode.to_owned()))
            }
            Self::TrackpadSwipe => {
                let on = settings.effective_trackpad_swipe();
                (on.to_string(), serde_json::Value::Bool(on))
            }
            Self::TrackpadSwipeFingers => {
                let value = doc.effective_trackpad_swipe_fingers();
                (value.to_string(), serde_json::Value::from(value))
            }
            Self::TrackpadSwipeThreshold => {
                let value = settings.effective_trackpad_swipe_threshold();
                (value.to_string(), serde_json::Value::from(value))
            }
            Self::TrackpadSwipeSuppressScroll => {
                let on = settings.effective_trackpad_swipe_suppress_scroll();
                (on.to_string(), serde_json::Value::Bool(on))
            }
            Self::MenuBarIcon => {
                let icon = settings.effective_menu_bar_icon().as_str();
                (icon.to_owned(), serde_json::Value::String(icon.to_owned()))
            }
            Self::PauseOnBuiltinDisplay => {
                let on = settings.effective_pause_on_builtin_display();
                (on.to_string(), serde_json::Value::Bool(on))
            }
            Self::PerDisplayWorkspaces => {
                let on = settings.effective_per_display_workspaces();
                (on.to_string(), serde_json::Value::Bool(on))
            }
            Self::FloatNewWindows => {
                let on = settings.effective_float_new_windows();
                (on.to_string(), serde_json::Value::Bool(on))
            }
            Self::Outer => {
                let value = settings.effective_outer();
                (value.to_string(), serde_json::Value::from(value))
            }
            Self::Spacing(key) => {
                let value = key.get(&settings.effective_spacing());
                (value.to_string(), serde_json::Value::from(value))
            }
        }
    }

    /// Whether the file sets this key at all.
    fn is_set(self, settings: &SettingsDoc) -> bool {
        match self {
            Self::Hud => settings.hud.is_some(),
            Self::HudStyle => settings.hud_style.is_some(),
            Self::HudPosition => settings.hud_position.is_some(),
            Self::Layout => settings.layout.is_some(),
            Self::UpdateChannel => settings.update_channel.is_some(),
            Self::MouseFollowsFocus => settings.mouse_follows_focus.is_some(),
            Self::TrackpadSwipe => settings.trackpad_swipe.is_some(),
            Self::TrackpadSwipeFingers => settings.trackpad_swipe_fingers.is_some(),
            Self::TrackpadSwipeThreshold => settings.trackpad_swipe_threshold.is_some(),
            Self::TrackpadSwipeSuppressScroll => settings.trackpad_swipe_suppress_scroll.is_some(),
            Self::MenuBarIcon => settings.menu_bar_icon.is_some(),
            Self::PauseOnBuiltinDisplay => settings.pause_on_builtin_display.is_some(),
            Self::PerDisplayWorkspaces => settings.per_display_workspaces.is_some(),
            Self::FloatNewWindows => settings.float_new_windows.is_some(),
            Self::Outer => settings.gaps.outer.is_some(),
            Self::Spacing(key) => settings.has_spacing(key),
        }
    }

    /// Removes the key from the file, back to its default, and any table it empties.
    fn clear(self, settings: &mut SettingsDoc) {
        match self {
            Self::Hud => settings.hud = None,
            Self::HudStyle => settings.hud_style = None,
            Self::HudPosition => settings.hud_position = None,
            Self::Layout => settings.layout = None,
            Self::UpdateChannel => settings.update_channel = None,
            Self::MouseFollowsFocus => settings.mouse_follows_focus = None,
            Self::TrackpadSwipe => settings.trackpad_swipe = None,
            Self::TrackpadSwipeFingers => settings.trackpad_swipe_fingers = None,
            Self::TrackpadSwipeThreshold => settings.trackpad_swipe_threshold = None,
            Self::TrackpadSwipeSuppressScroll => settings.trackpad_swipe_suppress_scroll = None,
            Self::MenuBarIcon => settings.menu_bar_icon = None,
            Self::PauseOnBuiltinDisplay => settings.pause_on_builtin_display = None,
            Self::PerDisplayWorkspaces => settings.per_display_workspaces = None,
            Self::FloatNewWindows => settings.float_new_windows = None,
            Self::Outer => settings.gaps.outer = None,
            Self::Spacing(key) => settings.clear_spacing(key),
        }
    }
}

/// A `config.toml` key the CLI can read and write: a `[settings]` key or a `[labs]` switch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Key {
    Setting(SettingKey),
    Lab(LabFeature),
}

impl Key {
    fn parse(raw: &str) -> Result<Self, String> {
        if let Some(lab) = raw.strip_prefix("labs.") {
            return LabFeature::parse(lab).map(Self::Lab).ok_or_else(|| {
                let valid = LabFeature::ALL
                    .iter()
                    .map(|feature| format!("labs.{}", feature.key()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("unknown Lab {raw:?}; valid Labs: {valid}")
            });
        }
        SettingKey::parse(raw).map(Self::Setting)
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Setting(key) => key.as_str(),
            Self::Lab(LabFeature::Scratchpad) => "labs.scratchpad",
            Self::Lab(LabFeature::Activity) => "labs.activity",
            Self::Lab(LabFeature::FocusFollowsMouse) => "labs.focus_follows_mouse",
            Self::Lab(LabFeature::WindowOverlay) => "labs.window_overlay",
            Self::Lab(LabFeature::CommandTab) => "labs.command_tab",
            Self::Lab(LabFeature::SwipeScrub) => "labs.swipe_scrub",
            Self::Lab(LabFeature::FocusBorder) => "labs.focus_border",
            Self::Lab(LabFeature::DimInactiveDisplays) => "labs.dim_inactive_displays",
        }
    }

    /// What the file asks for, every unset key at its default, as text and as JSON.
    fn read(self, doc: &ConfigDoc) -> (String, serde_json::Value) {
        match self {
            Self::Setting(key) => key.read(doc),
            Self::Lab(feature) => {
                let on = doc.labs.is_some_and(|labs| labs.enabled(feature));
                (on.to_string(), serde_json::Value::Bool(on))
            }
        }
    }
}

pub(crate) fn run(executable: &str, args: &[&str], path_override: Option<&Path>) -> Outcome {
    let Some((&sub, rest)) = args.split_first() else {
        return Outcome::usage(help::config_help(executable));
    };
    if help::is_help_flag(sub) || sub == "help" || rest.iter().any(|arg| help::is_help_flag(arg)) {
        return Outcome::ok(help::config_help(executable));
    }

    let result = match sub {
        "path" => run_path(rest, path_override),
        "show" => run_show(rest, path_override),
        "get" => run_get(rest, path_override),
        "set" => run_set(rest, path_override),
        "reset" => run_reset(rest, path_override),
        "check" => run_check(rest, path_override),
        _ => {
            return Outcome::usage(format!(
                "unknown config subcommand: {sub}\n\n{}",
                help::config_help(executable)
            ));
        }
    };

    match result {
        Ok(output) => Outcome::ok(output),
        Err(error) => Outcome::err(error),
    }
}

fn run_path(args: &[&str], path_override: Option<&Path>) -> Result<String, String> {
    let (json, positional) = split_json_flag(args)?;
    if !positional.is_empty() {
        return Err(format!("unexpected argument: {}", positional[0]));
    }
    let path = resolve_config_path(path_override)?;
    if json {
        to_json_pretty(&PathOutput {
            path: path.display().to_string(),
            exists: path.exists(),
        })
    } else {
        Ok(path.display().to_string())
    }
}

fn run_show(args: &[&str], path_override: Option<&Path>) -> Result<String, String> {
    let (json, positional) = split_json_flag(args)?;
    if !positional.is_empty() {
        return Err(format!("unexpected argument: {}", positional[0]));
    }
    let path = resolve_config_path(path_override)?;
    let (doc, exists) = ConfigDoc::load_or_default(&path)?;
    if json {
        let settings = doc.effective_settings();
        let rules = doc.rule_views();
        to_json_pretty(&ShowOutput {
            path: path.display().to_string(),
            exists,
            version: doc.version,
            settings,
            labs: doc.labs.and_then(LabsDoc::active),
            rules,
            workspaces: doc.workspaces,
            shortcuts: doc.shortcuts,
        })
    } else {
        doc.render_effective_toml()
            .map(|rendered| rendered.trim_end().to_owned())
    }
}

fn run_get(args: &[&str], path_override: Option<&Path>) -> Result<String, String> {
    let (json, positional) = split_json_flag(args)?;
    let [raw_key] = positional.as_slice() else {
        return Err("usage: spaceman config get <key> [--json]".into());
    };
    let key = Key::parse(raw_key)?;
    let path = resolve_config_path(path_override)?;
    let (doc, _) = ConfigDoc::load_or_default(&path)?;
    let (text, value) = key.read(&doc);
    if json {
        to_json_pretty(&SettingOutput {
            path: None,
            key: key.as_str(),
            value,
        })
    } else {
        Ok(text)
    }
}

enum SettingValue {
    Hud(bool),
    HudStyle(HudStyle),
    HudPosition(HudPosition),
    Layout(LayoutMode),
    UpdateChannel(UpdateChannel),
    MouseFollowsFocus(MouseFollowsFocus),
    TrackpadSwipe(bool),
    TrackpadSwipeFingers(Fingers),
    TrackpadSwipeThreshold(SwipeThreshold),
    TrackpadSwipeSuppressScroll(bool),
    MenuBarIcon(MenuBarIcon),
    PauseOnBuiltinDisplay(bool),
    PerDisplayWorkspaces(bool),
    FloatNewWindows(bool),
    Outer(i64),
    Spacing(SpacingKey, i64),
    Lab(LabFeature, bool),
}

impl SettingValue {
    fn parse(key: SettingKey, raw_value: &str) -> Result<Self, String> {
        match key {
            SettingKey::Hud => parse_switch(Key::Setting(key), raw_value).map(Self::Hud),
            SettingKey::HudStyle => HudStyle::parse(raw_value)
                .map(Self::HudStyle)
                .ok_or_else(|| {
                    format!(
                        "invalid value for hud_style: expected 'icons' or 'layouts', got {raw_value:?}"
                    )
                }),
            SettingKey::HudPosition => HudPosition::parse(raw_value)
                .map(Self::HudPosition)
                .ok_or_else(|| {
                    format!(
                        "invalid value for hud_position: expected 'bottom' or 'top', got {raw_value:?}"
                    )
                }),
            SettingKey::Layout => LayoutMode::parse(raw_value)
                .map(Self::Layout)
                .ok_or_else(|| {
                    format!(
                        "invalid value for layout: expected 'dwindle', 'columns', or 'scrolling', got {raw_value:?}"
                    )
                }),
            SettingKey::UpdateChannel => UpdateChannel::parse(raw_value)
                .map(Self::UpdateChannel)
                .ok_or_else(|| {
                    format!(
                        "invalid value for update_channel: expected 'stable' or 'dev', got {raw_value:?}"
                    )
                }),
            SettingKey::MouseFollowsFocus => MouseFollowsFocus::parse(raw_value)
                .map(Self::MouseFollowsFocus)
                .ok_or_else(|| {
                    format!(
                        "invalid value for mouse_follows_focus: expected 'off', 'display', or 'window', got {raw_value:?}"
                    )
                }),
            SettingKey::TrackpadSwipe => {
                parse_switch(Key::Setting(key), raw_value).map(Self::TrackpadSwipe)
            }
            SettingKey::TrackpadSwipeFingers => {
                let parsed: i64 = raw_value.parse().map_err(|_| {
                    format!(
                        "invalid value for {}: expected 3 or 4, got {raw_value:?}",
                        key.as_str()
                    )
                })?;
                Fingers::check(parsed).map(Self::TrackpadSwipeFingers)
            }
            SettingKey::TrackpadSwipeThreshold => {
                let parsed = parse_percent(key, raw_value)?;
                SwipeThreshold::check(parsed).map(Self::TrackpadSwipeThreshold)
            }
            SettingKey::TrackpadSwipeSuppressScroll => parse_switch(Key::Setting(key), raw_value)
                .map(Self::TrackpadSwipeSuppressScroll),
            SettingKey::MenuBarIcon => MenuBarIcon::parse(raw_value)
                .map(Self::MenuBarIcon)
                .ok_or_else(|| {
                    format!(
                        "invalid value for menu_bar_icon: expected 'full', 'compact', or 'off', got {raw_value:?}"
                    )
                }),
            SettingKey::PauseOnBuiltinDisplay => {
                parse_switch(Key::Setting(key), raw_value).map(Self::PauseOnBuiltinDisplay)
            }
            SettingKey::PerDisplayWorkspaces => {
                parse_switch(Key::Setting(key), raw_value).map(Self::PerDisplayWorkspaces)
            }
            SettingKey::FloatNewWindows => {
                parse_switch(Key::Setting(key), raw_value).map(Self::FloatNewWindows)
            }
            SettingKey::Outer => {
                let parsed = parse_points(key, raw_value)?;
                spacing::check_outer(parsed)?;
                Ok(Self::Outer(parsed))
            }
            SettingKey::Spacing(spacing_key) => {
                let parsed = parse_points(key, raw_value)?;
                spacing_key.check(parsed)?;
                Ok(Self::Spacing(spacing_key, parsed))
            }
        }
    }
}

fn run_set(args: &[&str], path_override: Option<&Path>) -> Result<String, String> {
    let (json, positional) = split_json_flag(args)?;
    let [raw_key, raw_value] = positional.as_slice() else {
        return Err("usage: spaceman config set <key> <value> [--json]".into());
    };
    let key = Key::parse(raw_key)?;
    let parsed_value = match key {
        Key::Setting(setting) => SettingValue::parse(setting, raw_value)?,
        Key::Lab(feature) => SettingValue::Lab(feature, parse_switch(key, raw_value)?),
    };
    let path = resolve_config_path(path_override)?;

    let (text, value) = ConfigDoc::edit_locked(&path, |doc| {
        let output = match parsed_value {
            SettingValue::Hud(parsed) => {
                doc.settings.hud = Some(parsed);
                (
                    format!("set hud = {parsed}"),
                    serde_json::Value::Bool(parsed),
                )
            }
            SettingValue::HudStyle(parsed) => {
                doc.settings.hud_style = Some(parsed);
                (
                    format!("set hud_style = {}", parsed.as_str()),
                    serde_json::Value::String(parsed.as_str().to_owned()),
                )
            }
            SettingValue::HudPosition(parsed) => {
                doc.settings.hud_position = Some(parsed);
                (
                    format!("set hud_position = {}", parsed.as_str()),
                    serde_json::Value::String(parsed.as_str().to_owned()),
                )
            }
            SettingValue::Layout(parsed) => {
                doc.settings.layout = Some(parsed);
                (
                    format!("set layout = {}", parsed.as_str()),
                    serde_json::Value::String(parsed.as_str().to_owned()),
                )
            }
            SettingValue::UpdateChannel(parsed) => {
                doc.settings.update_channel = Some(parsed);
                (
                    format!("set update_channel = {}", parsed.as_str()),
                    serde_json::Value::String(parsed.as_str().to_owned()),
                )
            }
            SettingValue::MouseFollowsFocus(parsed) => {
                doc.settings.mouse_follows_focus = Some(parsed);
                (
                    format!("set mouse_follows_focus = {}", parsed.as_str()),
                    serde_json::Value::String(parsed.as_str().to_owned()),
                )
            }
            SettingValue::TrackpadSwipe(parsed) => {
                doc.settings.trackpad_swipe = Some(parsed);
                (
                    format!("set trackpad_swipe = {parsed}"),
                    serde_json::Value::Bool(parsed),
                )
            }
            SettingValue::TrackpadSwipeFingers(parsed) => {
                let count = parsed.count();
                doc.settings.trackpad_swipe_fingers = Some(i64::from(count));
                if let Some(labs) = &mut doc.labs {
                    labs.four_finger_swipe = None;
                }
                doc.prune_labs();
                (
                    format!("set trackpad_swipe_fingers = {count}"),
                    serde_json::Value::from(count),
                )
            }
            SettingValue::TrackpadSwipeThreshold(parsed) => {
                let percent = parsed.percent();
                doc.settings.trackpad_swipe_threshold = Some(i64::from(percent));
                (
                    format!("set trackpad_swipe_threshold = {percent}"),
                    serde_json::Value::from(percent),
                )
            }
            SettingValue::TrackpadSwipeSuppressScroll(parsed) => {
                doc.settings.trackpad_swipe_suppress_scroll = Some(parsed);
                (
                    format!("set trackpad_swipe_suppress_scroll = {parsed}"),
                    serde_json::Value::Bool(parsed),
                )
            }
            SettingValue::MenuBarIcon(parsed) => {
                doc.settings.menu_bar_icon = Some(parsed);
                (
                    format!("set menu_bar_icon = {}", parsed.as_str()),
                    serde_json::Value::String(parsed.as_str().to_owned()),
                )
            }
            SettingValue::PauseOnBuiltinDisplay(parsed) => {
                doc.settings.pause_on_builtin_display = Some(parsed);
                (
                    format!("set pause_on_builtin_display = {parsed}"),
                    serde_json::Value::Bool(parsed),
                )
            }
            SettingValue::PerDisplayWorkspaces(parsed) => {
                doc.settings.per_display_workspaces = Some(parsed);
                (
                    format!("set per_display_workspaces = {parsed}"),
                    serde_json::Value::Bool(parsed),
                )
            }
            SettingValue::FloatNewWindows(parsed) => {
                doc.settings.float_new_windows = Some(parsed);
                (
                    format!("set float_new_windows = {parsed}"),
                    serde_json::Value::Bool(parsed),
                )
            }
            SettingValue::Outer(parsed) => {
                let value = doc.settings.set_outer(parsed)?;
                (
                    format!("set {} = {value}", key.as_str()),
                    serde_json::Value::from(value),
                )
            }
            SettingValue::Spacing(spacing_key, parsed) => {
                let value = doc.settings.set_spacing(spacing_key, parsed)?;
                (
                    format!("set {} = {value}", key.as_str()),
                    serde_json::Value::from(value),
                )
            }
            SettingValue::Lab(feature, on) => {
                doc.labs_mut().set(feature, on);
                doc.prune_labs();
                (
                    format!("set {} = {on}", key.as_str()),
                    serde_json::Value::Bool(on),
                )
            }
        };
        Ok((output, true))
    })?;
    if json {
        to_json_pretty(&SettingOutput {
            path: Some(path.display().to_string()),
            key: key.as_str(),
            value,
        })
    } else {
        Ok(text)
    }
}

fn run_reset(args: &[&str], path_override: Option<&Path>) -> Result<String, String> {
    let (json, positional) = split_json_flag(args)?;
    let [raw_key] = positional.as_slice() else {
        return Err("usage: spaceman config reset <key> [--json]".into());
    };
    let key = Key::parse(raw_key)?;
    let path = resolve_config_path(path_override)?;
    let (text, value) = ConfigDoc::edit_locked(&path, |doc| {
        let changed = match key {
            Key::Setting(SettingKey::TrackpadSwipeFingers) => {
                let had_setting = doc.settings.trackpad_swipe_fingers.take().is_some();
                let had_legacy = doc
                    .labs
                    .as_mut()
                    .and_then(|labs| labs.four_finger_swipe.take())
                    .is_some();
                if had_legacy {
                    doc.prune_labs();
                }
                had_setting || had_legacy
            }
            Key::Setting(setting) => {
                let changed = setting.is_set(&doc.settings);
                if changed {
                    setting.clear(&mut doc.settings);
                }
                changed
            }
            Key::Lab(feature) => {
                let changed = doc.labs.is_some_and(|labs| labs.is_set(feature));
                if changed {
                    if let Some(labs) = &mut doc.labs {
                        labs.set(feature, false);
                    }
                    doc.prune_labs();
                }
                changed
            }
        };
        let (effective, value) = key.read(doc);
        Ok((
            (format!("reset {} = {effective}", key.as_str()), value),
            changed,
        ))
    })?;
    if json {
        to_json_pretty(&SettingOutput {
            path: Some(path.display().to_string()),
            key: key.as_str(),
            value,
        })
    } else {
        Ok(text)
    }
}

/// `true` or `false`, the only values a boolean `[settings]` or `[labs]` switch takes.
fn parse_switch(key: Key, raw: &str) -> Result<bool, String> {
    match raw {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!(
            "invalid value for {}: expected 'true' or 'false', got {raw:?}",
            key.as_str()
        )),
    }
}

fn parse_points(key: SettingKey, raw: &str) -> Result<i64, String> {
    raw.parse().map_err(|_| {
        format!(
            "invalid value for {}: expected a whole number of points, got {raw:?}",
            key.as_str()
        )
    })
}

fn parse_percent(key: SettingKey, raw: &str) -> Result<i64, String> {
    raw.parse().map_err(|_| {
        format!(
            "invalid value for {}: expected a whole number between {} and {}, got {raw:?}",
            key.as_str(),
            SwipeThreshold::MIN.percent(),
            SwipeThreshold::MAX.percent(),
        )
    })
}

fn run_check(args: &[&str], path_override: Option<&Path>) -> Result<String, String> {
    let (json, positional) = split_json_flag(args)?;
    let (path, explicit): (PathBuf, bool) = match positional.as_slice() {
        [] => (resolve_config_path(path_override)?, false),
        [target] => (PathBuf::from(target), true),
        _ => return Err("usage: spaceman config check [path] [--json]".into()),
    };

    let exists = if explicit {
        load_path(&path)?;
        true
    } else {
        let (_, exists) = ConfigDoc::load_or_default(&path)?;
        exists
    };

    if json {
        to_json_pretty(&CheckOutput {
            path: path.display().to_string(),
            exists,
            valid: true,
        })
    } else if exists {
        Ok("configuration is valid".into())
    } else {
        Ok(format!(
            "configuration is valid (using defaults; no file at {})",
            path.display()
        ))
    }
}

#[cfg(test)]
mod tests {
    use spaceman::config::{Config, now};

    use super::*;

    #[test]
    fn every_lab_feature_round_trips_through_cli_config() {
        let nanos = now().as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "spaceman-cli-labs-round-trip-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        let help = help::config_help("spaceman");

        for feature in LabFeature::ALL {
            let key = format!("labs.{}", feature.key());
            assert_eq!(Key::parse(&key), Ok(Key::Lab(feature)));
            assert_eq!(Key::Lab(feature).as_str(), key);
            assert!(help.contains(&key), "config_help is missing {key}");

            let set = run("spaceman", &["set", &key, "true"], Some(&path));
            assert_eq!(set.exit_code, 0, "{key}: {set:?}");
            assert_eq!(
                set.stdout.as_deref(),
                Some(format!("set {key} = true").as_str())
            );

            let get = run("spaceman", &["get", &key], Some(&path));
            assert_eq!(get.exit_code, 0, "{key}: {get:?}");
            assert_eq!(get.stdout.as_deref(), Some("true"));

            let saved = std::fs::read_to_string(&path).unwrap();
            let parsed = Config::parse(&saved).unwrap();
            assert!(parsed.labs().enabled(feature), "{key} should be enabled");

            let reset = run("spaceman", &["reset", &key], Some(&path));
            assert_eq!(reset.exit_code, 0, "{key}: {reset:?}");
            assert_eq!(
                reset.stdout.as_deref(),
                Some(format!("reset {key} = false").as_str())
            );

            let get_after = run("spaceman", &["get", &key], Some(&path));
            assert_eq!(get_after.exit_code, 0, "{key}: {get_after:?}");
            assert_eq!(get_after.stdout.as_deref(), Some("false"));

            let saved_after = std::fs::read_to_string(&path).unwrap();
            let parsed_after = Config::parse(&saved_after).unwrap();
            assert!(
                !parsed_after.labs().enabled(feature),
                "{key} should be disabled after reset"
            );
        }

        drop(std::fs::remove_dir_all(dir));
    }
}
