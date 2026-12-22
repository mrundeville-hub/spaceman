use serde_json::Value;
use spaceman::config::{Config, HudPosition, HudStyle, MouseFollowsFocus};

use super::TempConfig;

#[test]
fn config_path_show_get_set_and_check_round_trip() {
    let temp = TempConfig::new("config");

    let path_out = temp.run(&["config", "path"]);
    assert_eq!(path_out.exit_code, 0);
    assert_eq!(
        path_out.stdout.as_deref(),
        Some(temp.path.display().to_string().as_str())
    );

    let path_json: Value = serde_json::from_str(
        temp.run(&["config", "path", "--json"])
            .stdout
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(path_json["exists"], false);

    // Defaults when config file does not exist yet
    assert_eq!(
        temp.run(&["config", "get", "hud"]).stdout.as_deref(),
        Some("true")
    );
    assert_eq!(
        temp.run(&["config", "get", "hud_style"]).stdout.as_deref(),
        Some("icons")
    );
    assert_eq!(
        temp.run(&["config", "get", "settings.hud_style"])
            .stdout
            .as_deref(),
        Some("icons")
    );

    let check_default = temp.run(&["config", "check", "--json"]);
    assert_eq!(check_default.exit_code, 0);
    let check_json: Value = serde_json::from_str(&check_default.stdout.unwrap()).unwrap();
    assert_eq!(check_json["valid"], true);
    assert_eq!(check_json["exists"], false);

    // Mutate hud and hud_style atomically
    let set_hud = temp.run(&["config", "set", "hud", "false", "--json"]);
    assert_eq!(set_hud.exit_code, 0);
    let set_hud_json: Value = serde_json::from_str(&set_hud.stdout.unwrap()).unwrap();
    assert_eq!(set_hud_json["key"], "hud");
    assert_eq!(set_hud_json["value"], false);

    let set_style = temp.run(&["config", "set", "hud_style", "layouts"]);
    assert_eq!(set_style.exit_code, 0);
    assert_eq!(set_style.stdout.as_deref(), Some("set hud_style = layouts"));

    // Verify strict Config::parse accepts what we wrote
    let parsed = Config::parse(&temp.read()).unwrap();
    assert!(!parsed.hud());
    assert_eq!(parsed.hud_style(), HudStyle::Layouts);

    // Verify get & show reflect changes
    let get_hud_json: Value = serde_json::from_str(
        temp.run(&["config", "get", "hud", "--json"])
            .stdout
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(get_hud_json["value"], false);

    let show_toml = temp.run(&["config", "show"]);
    assert_eq!(show_toml.exit_code, 0);
    let show_parsed = Config::parse(&show_toml.stdout.unwrap()).unwrap();
    assert!(!show_parsed.hud());
    assert_eq!(show_parsed.hud_style(), HudStyle::Layouts);

    let show_json: Value = serde_json::from_str(
        temp.run(&["config", "show", "--json"])
            .stdout
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(show_json["version"], 1);
    assert_eq!(show_json["exists"], true);
    assert_eq!(show_json["settings"]["hud"], false);
    assert_eq!(show_json["settings"]["hud_style"], "layouts");

    let check_explicit = temp.run(&["config", "check", temp.path.to_str().unwrap()]);
    assert_eq!(check_explicit.exit_code, 0);
    assert_eq!(
        check_explicit.stdout.as_deref(),
        Some("configuration is valid")
    );
}

#[test]
fn config_gets_sets_and_shows_mouse_follows_focus() {
    let temp = TempConfig::new("config-mff");
    assert_eq!(
        temp.run(&["config", "get", "mouse_follows_focus"])
            .stdout
            .as_deref(),
        Some("off")
    );
    assert_eq!(
        temp.run(&["config", "get", "settings.mouse_follows_focus"])
            .stdout
            .as_deref(),
        Some("off")
    );

    let set_display = temp.run(&["config", "set", "mouse_follows_focus", "display"]);
    assert_eq!(set_display.exit_code, 0);
    assert_eq!(
        set_display.stdout.as_deref(),
        Some("set mouse_follows_focus = display")
    );
    assert_eq!(
        Config::parse(&temp.read()).unwrap().mouse_follows_focus(),
        MouseFollowsFocus::Display
    );
    assert_eq!(
        temp.run(&["config", "get", "mouse_follows_focus"])
            .stdout
            .as_deref(),
        Some("display")
    );

    let set_window = temp.run(&[
        "config",
        "set",
        "settings.mouse_follows_focus",
        "window",
        "--json",
    ]);
    assert_eq!(set_window.exit_code, 0);
    let set_json: Value = serde_json::from_str(&set_window.stdout.unwrap()).unwrap();
    assert_eq!(set_json["key"], "mouse_follows_focus");
    assert_eq!(set_json["value"], "window");

    let show: Value = serde_json::from_str(
        temp.run(&["config", "show", "--json"])
            .stdout
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(show["settings"]["mouse_follows_focus"], "window");

    let bad = temp.run(&["config", "set", "mouse_follows_focus", "monitor"]);
    assert_eq!(bad.exit_code, 1);
    assert!(
        bad.stderr
            .unwrap()
            .contains("expected 'off', 'display', or 'window'")
    );
}

#[test]
fn config_gets_sets_and_resets_hud_position() {
    let temp = TempConfig::new("config-hud-position");
    temp.write("# Mine.\nversion = 1\n[settings]\nhud_style = \"layouts\"\n");
    assert_eq!(
        temp.run(&["config", "get", "hud_position"])
            .stdout
            .as_deref(),
        Some("bottom")
    );
    assert_eq!(
        temp.run(&["config", "get", "settings.hud_position"])
            .stdout
            .as_deref(),
        Some("bottom")
    );

    let set_top = temp.run(&["config", "set", "settings.hud_position", "top"]);
    assert_eq!(set_top.exit_code, 0);
    assert_eq!(set_top.stdout.as_deref(), Some("set hud_position = top"));
    assert_eq!(
        Config::parse(&temp.read()).unwrap().hud_position(),
        HudPosition::Top
    );
    assert!(temp.read().contains("hud_style = \"layouts\""));

    assert_eq!(
        temp.run(&["config", "get", "hud_position"])
            .stdout
            .as_deref(),
        Some("top")
    );
    let show: Value = serde_json::from_str(
        temp.run(&["config", "show", "--json"])
            .stdout
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(show["settings"]["hud_position"], "top");
    assert_eq!(show["settings"]["hud_style"], "layouts");

    let reset = temp.run(&["config", "reset", "hud_position"]);
    assert_eq!(reset.exit_code, 0);
    assert_eq!(reset.stdout.as_deref(), Some("reset hud_position = bottom"));
    let source = temp.read();
    assert!(!source.contains("hud_position"), "{source}");
    assert!(source.contains("hud_style = \"layouts\""), "{source}");
    assert_eq!(
        Config::parse(&source).unwrap().hud_position(),
        HudPosition::Bottom
    );

    // Resetting the only key also removes the table it emptied.
    temp.write("version = 1\n[settings]\nhud_position = \"top\"\n");
    let reset_json: Value = serde_json::from_str(
        temp.run(&["config", "reset", "settings.hud_position", "--json"])
            .stdout
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(reset_json["key"], "hud_position");
    assert_eq!(reset_json["value"], "bottom");
    assert!(!temp.read().contains("[settings]"), "{}", temp.read());

    let bad = temp.run(&["config", "set", "hud_position", "center"]);
    assert_eq!(bad.exit_code, 1);
    assert!(bad.stderr.unwrap().contains("expected 'bottom' or 'top'"));
}

#[test]
fn config_gets_sets_and_shows_spacing() {
    let temp = TempConfig::new("config-spacing");
    temp.write("# Mine.\nversion = 1\n[settings]\nhud = false\n");
    assert_eq!(
        temp.run(&["config", "get", "gaps.inner"]).stdout.as_deref(),
        Some("0")
    );
    for (key, value) in [
        ("gaps.inner", "8"),
        ("settings.gaps.top", "32"),
        ("gaps.right", "12"),
        ("single_window_max_width", "1600"),
        ("single_window_max_height", "1050"),
        ("single_window_width_builtin", "80"),
        ("single_window_width_external", "60"),
    ] {
        let set = temp.run(&["config", "set", key, value]);
        assert_eq!(set.exit_code, 0, "{:?}", set.stderr);
    }
    let spacing = Config::parse(&temp.read()).unwrap().spacing();
    assert_eq!(
        (spacing.inner, spacing.top, spacing.right, spacing.bottom),
        (8, 32, 12, 0)
    );
    assert_eq!(spacing.single_window_max_width, 1600);
    assert_eq!(spacing.single_window_max_height, 1050);
    assert_eq!(
        (
            spacing.single_window_width_builtin,
            spacing.single_window_width_external
        ),
        (80, 60)
    );
    assert!(!Config::parse(&temp.read()).unwrap().hud());
    assert_eq!(
        temp.run(&["config", "get", "gaps.top"]).stdout.as_deref(),
        Some("32")
    );

    let show: Value = serde_json::from_str(
        temp.run(&["config", "show", "--json"])
            .stdout
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(show["settings"]["gaps"]["inner"], 8);
    assert_eq!(show["settings"]["gaps"]["left"], 0);
    assert_eq!(show["settings"]["single_window_max_width"], 1600);
    assert_eq!(show["settings"]["single_window_max_height"], 1050);
    assert_eq!(show["settings"]["single_window_width_builtin"], 80);
    let shown = temp.run(&["config", "show"]).stdout.unwrap();
    assert_eq!(Config::parse(&shown).unwrap().spacing(), spacing);

    // Zero is the default and leaves the file.
    assert_eq!(temp.run(&["config", "set", "gaps.inner", "0"]).exit_code, 0);
    assert!(!temp.read().contains("inner"), "{}", temp.read());

    let too_big = temp.run(&["config", "set", "gaps.inner", "49"]);
    assert_eq!(too_big.exit_code, 1);
    assert!(
        too_big
            .stderr
            .unwrap()
            .contains("settings.gaps.inner must be between 0 and 48 px, got 49")
    );
    let not_a_number = temp.run(&["config", "set", "gaps.left", "wide"]);
    assert_eq!(not_a_number.exit_code, 1);
    assert!(not_a_number.stderr.unwrap().contains("whole number"));
    assert_eq!(Config::parse(&temp.read()).unwrap().spacing().right, 12);
}

/// `spaceman config get <key>`, which must succeed.
fn get(temp: &TempConfig, key: &str) -> String {
    let got = temp.run(&["config", "get", key]);
    assert_eq!(got.exit_code, 0, "{:?}", got.stderr);
    got.stdout.unwrap()
}

fn set(temp: &TempConfig, key: &str, value: &str) {
    let set = temp.run(&["config", "set", key, value]);
    assert_eq!(set.exit_code, 0, "{:?}", set.stderr);
    assert_eq!(get(temp, key), value);
}

/// `[settings.gaps]` as the file spells it.
fn written_gaps(temp: &TempConfig) -> Value {
    let file: toml::Table = toml::from_str(&temp.read()).unwrap();
    serde_json::to_value(&file["settings"]["gaps"]).unwrap()
}

#[test]
fn config_sets_outer_around_explicit_edges_and_reports_resolved_ones() {
    let temp = TempConfig::new("config-outer");
    assert_eq!(get(&temp, "gaps.outer"), "0");
    set(&temp, "gaps.outer", "8");
    assert_eq!(written_gaps(&temp), serde_json::json!({ "outer": 8 }));
    set(&temp, "gaps.inner", "6");
    set(&temp, "gaps.top", "32");
    assert_eq!(
        written_gaps(&temp),
        serde_json::json!({ "inner": 6, "outer": 8, "top": 32 })
    );
    assert_eq!(get(&temp, "gaps.top"), "32");
    assert_eq!(get(&temp, "settings.gaps.left"), "8");

    // A zero edge stays in the file: without it, `outer` would pad that edge again.
    set(&temp, "gaps.top", "0");
    set(&temp, "gaps.outer", "12");
    assert_eq!(
        written_gaps(&temp),
        serde_json::json!({ "inner": 6, "outer": 12, "top": 0 })
    );
    let edges = ["gaps.top", "gaps.bottom", "gaps.left", "gaps.right"];
    assert_eq!(edges.map(|key| get(&temp, key)), ["0", "12", "12", "12"]);

    let show = temp.run(&["config", "show", "--json"]).stdout.unwrap();
    let show: Value = serde_json::from_str(&show).unwrap();
    assert_eq!(
        show["settings"]["gaps"],
        serde_json::json!({ "inner": 6, "top": 0, "bottom": 12, "left": 12, "right": 12 })
    );
    let shown = temp.run(&["config", "show"]).stdout.unwrap();
    assert_eq!(
        Config::parse(&shown).unwrap().spacing(),
        Config::parse(&temp.read()).unwrap().spacing()
    );

    // An unrelated setting keeps the shorthand, and an edge can match `outer` on its own.
    set(&temp, "hud", "false");
    set(&temp, "gaps.left", "12");
    set(&temp, "gaps.outer", "20");
    assert_eq!(
        written_gaps(&temp),
        serde_json::json!({ "inner": 6, "outer": 20, "top": 0, "left": 12 })
    );

    // Resetting an explicit edge drops its key so it follows `outer` again.
    let reset_top = temp.run(&["config", "reset", "gaps.top"]);
    assert_eq!(reset_top.exit_code, 0, "{:?}", reset_top.stderr);
    assert_eq!(reset_top.stdout.as_deref(), Some("reset gaps.top = 20"));
    assert_eq!(
        written_gaps(&temp),
        serde_json::json!({ "inner": 6, "outer": 20, "left": 12 })
    );
    assert_eq!(edges.map(|key| get(&temp, key)), ["20", "20", "12", "20"]);

    // Back at its default, `outer` leaves the file and every explicit edge stays.
    set(&temp, "gaps.outer", "0");
    assert_eq!(
        written_gaps(&temp),
        serde_json::json!({ "inner": 6, "left": 12 })
    );
    assert_eq!(edges.map(|key| get(&temp, key)), ["0", "0", "12", "0"]);

    // Resetting `gaps.outer` also removes it without touching explicit edges.
    set(&temp, "gaps.outer", "8");
    let reset_outer = temp.run(&["config", "reset", "gaps.outer"]);
    assert_eq!(reset_outer.exit_code, 0, "{:?}", reset_outer.stderr);
    assert_eq!(reset_outer.stdout.as_deref(), Some("reset gaps.outer = 0"));
    assert_eq!(
        written_gaps(&temp),
        serde_json::json!({ "inner": 6, "left": 12 })
    );
}

#[test]
fn config_outer_reports_the_fallback_and_never_one_inferred_from_the_edges() {
    let temp = TempConfig::new("config-outer-get");
    temp.write("version = 1\n[settings.gaps]\ntop = 9\nbottom = 9\nleft = 9\nright = 9\n");
    assert_eq!(get(&temp, "gaps.outer"), "0");
    let json = temp.run(&["config", "get", "settings.gaps.outer", "--json"]);
    let json: Value = serde_json::from_str(&json.stdout.unwrap()).unwrap();
    assert_eq!(json, serde_json::json!({ "key": "gaps.outer", "value": 0 }));
    let json = temp.run(&["config", "set", "gaps.outer", "4", "--json"]);
    let json: Value = serde_json::from_str(&json.stdout.unwrap()).unwrap();
    assert_eq!(
        (&json["key"], &json["value"]),
        (&"gaps.outer".into(), &4.into())
    );
    assert_eq!(get(&temp, "gaps.outer"), "4");
    assert_eq!(get(&temp, "gaps.right"), "9");
}

#[test]
fn config_refuses_an_invalid_outer_and_leaves_the_file_alone() {
    let temp = TempConfig::new("config-outer-invalid");
    temp.write("version = 1\n[settings.gaps]\nouter = 8\ntop = 0\n");
    let before = temp.read();
    for (value, message) in [
        (
            "129",
            "settings.gaps.outer must be between 0 and 128 px, got 129",
        ),
        (
            "wide",
            "invalid value for gaps.outer: expected a whole number of points",
        ),
        (
            "1.5",
            "invalid value for gaps.outer: expected a whole number of points",
        ),
    ] {
        let refused = temp.run(&["config", "set", "gaps.outer", value]);
        assert_eq!(refused.exit_code, 1);
        let error = refused.stderr.unwrap();
        assert!(error.contains(message), "{error}");
    }
    assert_eq!(temp.read(), before);

    let unknown = temp.run(&["config", "get", "gaps.outside"]).stderr.unwrap();
    assert!(
        unknown.contains("gaps.inner, gaps.outer, gaps.top"),
        "{unknown}"
    );
    let help = temp.run(&["config", "--help"]).stdout.unwrap();
    assert!(help.contains("gaps.outer"), "{help}");
}

#[test]
fn config_without_outer_still_drops_a_zero_edge() {
    let temp = TempConfig::new("config-no-outer");
    temp.write("version = 1\n[settings.gaps]\ninner = 6\ntop = 32\nleft = 0\n");
    set(&temp, "gaps.top", "0");
    assert_eq!(
        written_gaps(&temp),
        serde_json::json!({ "inner": 6, "left": 0 })
    );
    set(&temp, "gaps.left", "0");
    assert_eq!(written_gaps(&temp), serde_json::json!({ "inner": 6 }));
}

#[test]
fn config_rejects_unknown_keys_invalid_values_and_corrupt_existing_file() {
    let temp = TempConfig::new("config-invalid");

    let bad_key = temp.run(&["config", "get", "gap"]);
    assert_eq!(bad_key.exit_code, 1);
    assert!(
        bad_key
            .stderr
            .unwrap()
            .contains("valid keys: hud, hud_style")
    );

    let bad_bool = temp.run(&["config", "set", "hud", "maybe"]);
    assert_eq!(bad_bool.exit_code, 1);
    assert!(
        bad_bool
            .stderr
            .unwrap()
            .contains("expected 'true' or 'false'")
    );
    assert!(!temp.path.exists());

    let bad_style = temp.run(&["config", "set", "hud_style", "grid"]);
    assert_eq!(bad_style.exit_code, 1);
    assert!(
        bad_style
            .stderr
            .unwrap()
            .contains("expected 'icons' or 'layouts'")
    );
    assert!(!temp.path.exists());

    // Refuse to overwrite an existing invalid config file
    temp.write(
        "version = 2
",
    );
    let refused = temp.run(&["config", "set", "hud", "false"]);
    assert_eq!(refused.exit_code, 1);
    assert!(
        refused
            .stderr
            .unwrap()
            .contains("unsupported config version")
    );
    assert_eq!(
        temp.read(),
        "version = 2
"
    );
}

#[test]
fn config_commands_accept_and_preserve_shortcuts_base_modifier() {
    let temp = TempConfig::new("shortcuts-modifier");
    temp.write("version = 1\n\n[shortcuts]\nmodifier = \"ctrl+alt\"\n");

    let explicit_path = temp.path.to_str().unwrap();
    let explicit_check = temp.run(&["config", "check", explicit_path]);
    assert_eq!(
        explicit_check.exit_code, 0,
        "stderr: {:?}",
        explicit_check.stderr
    );
    assert_eq!(
        explicit_check.stdout.as_deref(),
        Some("configuration is valid")
    );

    let implicit_check = temp.run(&["config", "check"]);
    assert_eq!(
        implicit_check.exit_code, 0,
        "stderr: {:?}",
        implicit_check.stderr
    );
    assert_eq!(
        implicit_check.stdout.as_deref(),
        Some("configuration is valid")
    );

    let hud = temp.run(&["config", "get", "hud"]);
    assert_eq!(hud.exit_code, 0, "stderr: {:?}", hud.stderr);
    assert_eq!(hud.stdout.as_deref(), Some("true"));

    let set_gap = temp.run(&["config", "set", "gaps.inner", "8"]);
    assert_eq!(set_gap.exit_code, 0, "stderr: {:?}", set_gap.stderr);
    assert_eq!(set_gap.stdout.as_deref(), Some("set gaps.inner = 8"));

    let gap = temp.run(&["config", "get", "gaps.inner"]);
    assert_eq!(gap.exit_code, 0, "stderr: {:?}", gap.stderr);
    assert_eq!(gap.stdout.as_deref(), Some("8"));

    let recheck = temp.run(&["config", "check"]);
    assert_eq!(recheck.exit_code, 0, "stderr: {:?}", recheck.stderr);

    let parsed = Config::parse(&temp.read()).expect("saved config stays valid");
    assert_eq!(parsed.spacing().inner, 8);
    assert!(parsed.shortcuts().modifier.control);
    assert!(parsed.shortcuts().modifier.option);
    assert!(!parsed.shortcuts().modifier.command);
    assert!(!parsed.shortcuts().modifier.shift);
}

#[test]
fn config_gets_sets_resets_and_validates_trackpad_swipe_threshold() {
    let temp = TempConfig::new("config-swipe-threshold");
    assert_eq!(get(&temp, "trackpad_swipe_threshold"), "15");
    assert_eq!(get(&temp, "settings.trackpad_swipe_threshold"), "15");

    for valid in ["3", "6", "15", "25", "40"] {
        set(&temp, "trackpad_swipe_threshold", valid);
        assert_eq!(
            Config::parse(&temp.read())
                .unwrap()
                .trackpad_swipe_threshold()
                .percent()
                .to_string(),
            valid
        );
    }

    let set_json: Value = serde_json::from_str(
        temp.run(&[
            "config",
            "set",
            "settings.trackpad_swipe_threshold",
            "6",
            "--json",
        ])
        .stdout
        .as_deref()
        .unwrap(),
    )
    .unwrap();
    assert_eq!(set_json["key"], "trackpad_swipe_threshold");
    assert_eq!(set_json["value"], 6);

    let show_json: Value = serde_json::from_str(
        temp.run(&["config", "show", "--json"])
            .stdout
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(show_json["settings"]["trackpad_swipe_threshold"], 6);
    let show_toml = temp.run(&["config", "show"]).stdout.unwrap();
    assert_eq!(
        Config::parse(&show_toml)
            .unwrap()
            .trackpad_swipe_threshold()
            .percent(),
        6
    );

    for (invalid, message) in [
        (
            "2",
            "settings.trackpad_swipe_threshold must be between 3 and 40%, got 2",
        ),
        (
            "41",
            "settings.trackpad_swipe_threshold must be between 3 and 40%, got 41",
        ),
        (
            "15.5",
            "invalid value for trackpad_swipe_threshold: expected a whole number between 3 and 40",
        ),
        (
            "short",
            "invalid value for trackpad_swipe_threshold: expected a whole number between 3 and 40",
        ),
    ] {
        let refused = temp.run(&["config", "set", "trackpad_swipe_threshold", invalid]);
        assert_eq!(refused.exit_code, 1, "{invalid}");
        let err = refused.stderr.unwrap();
        assert!(err.contains(message), "{invalid}: {err}");
    }
    assert_eq!(get(&temp, "trackpad_swipe_threshold"), "6");

    let reset = temp.run(&["config", "reset", "trackpad_swipe_threshold"]);
    assert_eq!(reset.exit_code, 0);
    assert_eq!(
        reset.stdout.as_deref(),
        Some("reset trackpad_swipe_threshold = 15")
    );
    assert!(!temp.read().contains("trackpad_swipe_threshold"));
    assert!(!temp.read().contains("[settings]"));
    assert_eq!(get(&temp, "trackpad_swipe_threshold"), "15");

    let help = temp.run(&["config", "--help"]).stdout.unwrap();
    assert!(help.contains("trackpad_swipe_threshold"), "{help}");
}
