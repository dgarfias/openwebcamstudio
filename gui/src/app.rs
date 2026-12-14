use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::ApplicationWindow;
use adw::glib;
use adw::prelude::*;
use gtk::gio;
use shared::dbus::{EFFECT_IDS, VariantMap, value_as_bool, value_as_str_array, value_as_string};

use crate::about;
use crate::config::GuiConfig;
use crate::dbus_client::{CameraInfo, CmdTx, GuiCommand, UiUpdate};
use crate::pages::background;
use crate::preferences;
use crate::preview::{self, Preview};
use crate::update;

/// Width of the controls column beside the preview in the wide layout.
const CONTROLS_WIDTH: i32 = 420;
/// Preview height when the layout stacks it above the controls.
const NARROW_PREVIEW_HEIGHT: i32 = 224;
/// Below this window width the preview moves above the controls.
const NARROW_BREAKPOINT: &str = "max-width: 760sp";

struct Widgets {
    banner: adw::Banner,
    inference_banner: adw::Banner,
    background: background::Widgets,
    prefs: preferences::Widgets,
    preview: Rc<Preview>,
    bypass_switch: gtk::Switch,
    bypass_handler: glib::SignalHandlerId,
    /// The effect cards, dimmed while every effect is bypassed.
    cards: gtk::Box,
    /// True while "Hold to compare" is pressed; the resulting bypass echoes
    /// are transient and must not flip the master switch.
    comparing: Rc<Cell<bool>>,
}

pub fn build_window(
    app: &adw::Application,
    cmd_tx: CmdTx,
    update_rx: async_channel::Receiver<UiUpdate>,
    config: GuiConfig,
) {
    install_css();
    let gui_config = Rc::new(RefCell::new(config));

    let (prefs_dialog, prefs_widgets) = preferences::build(&cmd_tx, Rc::clone(&gui_config));

    let bg_widgets = background::build(&cmd_tx);
    bg_widgets.card.set_expanded(true);

    let cards = build_cards(&[&bg_widgets.card.list]);
    let controls = build_controls(&cards);

    let preview = preview::build(&cmd_tx, Rc::clone(&prefs_widgets.camera_ids));
    place_preview_frame(&preview.frame);

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .build();
    body.append(&preview.frame);
    body.append(&controls);

    let menu_button = build_primary_menu();

    let (bypass_box, bypass_switch, bypass_handler) = build_bypass_toggle(&cmd_tx);

    let header = adw::HeaderBar::new();
    header.pack_start(&bypass_box);
    header.pack_end(&menu_button);

    let (banner, inference_banner) = build_banners(&cmd_tx);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.add_top_bar(&banner);
    toolbar.add_top_bar(&inference_banner);
    toolbar.set_content(Some(&body));

    let window = ApplicationWindow::builder()
        .application(app)
        .title("Open Webcam Studio")
        .default_width(1120)
        .default_height(720)
        .width_request(360)
        .height_request(560)
        .content(&toolbar)
        .build();

    add_narrow_breakpoint(&window, &body, &preview, &controls, &cards);

    install_menu_actions(&window, prefs_dialog);
    app.set_accels_for_action("win.preferences", &["<Control>comma"]);
    // One window, so Quit and Close are the same; closing keeps the daemon rules above.
    app.set_accels_for_action("win.close", &["<Control>w", "<Control>q"]);

    let comparing = Rc::new(Cell::new(false));
    wire_compare(&preview.compare, &bypass_switch, &cmd_tx, &comparing);

    let widgets = Rc::new(Widgets {
        banner,
        inference_banner,
        background: bg_widgets,
        prefs: prefs_widgets,
        preview,
        bypass_switch,
        bypass_handler,
        cards,
        comparing,
    });

    connect_close_request(&window, &cmd_tx, &gui_config);
    spawn_update_loop(app, update_rx, widgets);

    window.present();
}

fn build_cards(lists: &[&gtk::ListBox]) -> gtk::Box {
    let cards = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .margin_top(16)
        .margin_bottom(16)
        .margin_start(8)
        .margin_end(16)
        .build();
    for list in lists {
        cards.append(*list);
    }
    cards
}

fn build_controls(cards: &gtk::Box) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .width_request(CONTROLS_WIDTH)
        .vexpand(true)
        .child(cards)
        .build()
}

fn place_preview_frame(frame: &gtk::Overlay) {
    frame.set_margin_top(16);
    frame.set_margin_bottom(16);
    frame.set_margin_start(16);
    frame.set_margin_end(8);
    frame.set_hexpand(true);
    frame.set_vexpand(true);
}

fn build_bypass_toggle(cmd_tx: &CmdTx) -> (gtk::Box, gtk::Switch, glib::SignalHandlerId) {
    let bypass_label = gtk::Label::builder()
        .label("Effects")
        .css_classes(["heading"])
        .build();
    let bypass_switch = gtk::Switch::builder()
        .valign(gtk::Align::Center)
        .active(true)
        .tooltip_text("Turn all effects on or off")
        .build();
    bypass_switch.update_property(&[gtk::accessible::Property::Label("All effects")]);
    let bypass_handler = {
        let cmd_tx = cmd_tx.clone();
        bypass_switch.connect_active_notify(move |sw| {
            let _ = cmd_tx.send(GuiCommand::SetBypass {
                on: !sw.is_active(),
            });
        })
    };
    let bypass_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(10)
        .build();
    bypass_box.append(&bypass_switch);
    bypass_box.append(&bypass_label);
    (bypass_box, bypass_switch, bypass_handler)
}

fn build_banners(cmd_tx: &CmdTx) -> (adw::Banner, adw::Banner) {
    let banner = adw::Banner::builder()
        .revealed(false)
        .button_label("Start")
        .build();
    {
        let cmd_tx = cmd_tx.clone();
        banner.connect_button_clicked(move |_| {
            let _ = cmd_tx.send(GuiCommand::Start);
        });
    }
    let inference_banner = adw::Banner::builder()
        .revealed(false)
        .button_label("Retry NPU")
        .build();
    {
        let cmd_tx = cmd_tx.clone();
        inference_banner.connect_button_clicked(move |_| {
            let _ = cmd_tx.send(GuiCommand::RetryInference);
        });
    }
    (banner, inference_banner)
}

fn connect_close_request(
    window: &ApplicationWindow,
    cmd_tx: &CmdTx,
    gui_config: &Rc<RefCell<GuiConfig>>,
) {
    let quitting = Rc::new(Cell::new(false));
    let cmd_tx = cmd_tx.clone();
    let gui_config = Rc::clone(gui_config);
    window.connect_close_request(move |_| {
        if quitting.get() {
            return glib::Propagation::Proceed;
        }
        let keep_running = gui_config.borrow().keep_running_in_background;
        if keep_running || shared::systemd::is_enabled() {
            return glib::Propagation::Proceed;
        }
        quitting.set(true);
        let _ = cmd_tx.send(GuiCommand::QuitDaemon);
        glib::Propagation::Stop
    });
}

fn spawn_update_loop(
    app: &adw::Application,
    update_rx: async_channel::Receiver<UiUpdate>,
    widgets: Rc<Widgets>,
) {
    let loop_app = app.clone();
    glib::MainContext::default().spawn_local(async move {
        while let Ok(update) = update_rx.recv().await {
            if matches!(update, UiUpdate::DaemonQuit) {
                // pipewiresrc must reach NULL before teardown, or PipeWire's thread hits freed memory.
                widgets.preview.drop_pipeline();
                loop_app.quit();
                continue;
            }
            apply_update(&widgets, update);
        }
    });
}

/// Holding `button` (or Space/Enter on it) bypasses every effect until
/// release. The gesture claims the press, so the release reaches it even off
/// the button.
fn wire_compare(
    button: &gtk::Button,
    bypass_switch: &gtk::Switch,
    cmd_tx: &CmdTx,
    comparing: &Rc<Cell<bool>>,
) {
    let start = compare_start(button, bypass_switch, cmd_tx, comparing);
    let end = compare_end(button, cmd_tx, comparing);

    add_compare_pointer(button, &start, &end);
    add_compare_keys(button, start, &end);

    // Tabbing away mid-hold never delivers the key release.
    let focus = gtk::EventControllerFocus::new();
    focus.connect_leave(move |_| end());
    button.add_controller(focus);
}

fn compare_start(
    button: &gtk::Button,
    bypass_switch: &gtk::Switch,
    cmd_tx: &CmdTx,
    comparing: &Rc<Cell<bool>>,
) -> impl Fn() + Clone + 'static {
    let button = button.clone();
    let bypass_switch = bypass_switch.clone();
    let cmd_tx = cmd_tx.clone();
    let comparing = Rc::clone(comparing);
    move || {
        if !bypass_switch.is_active() || comparing.get() {
            return;
        }
        comparing.set(true);
        button.add_css_class("oe-comparing");
        let _ = cmd_tx.send(GuiCommand::SetBypass { on: true });
    }
}

fn compare_end(
    button: &gtk::Button,
    cmd_tx: &CmdTx,
    comparing: &Rc<Cell<bool>>,
) -> impl Fn() + Clone + 'static {
    let button = button.clone();
    let cmd_tx = cmd_tx.clone();
    let comparing = Rc::clone(comparing);
    move || {
        if !comparing.replace(false) {
            return;
        }
        button.remove_css_class("oe-comparing");
        let _ = cmd_tx.send(GuiCommand::SetBypass { on: false });
    }
}

fn add_compare_pointer(
    button: &gtk::Button,
    start: &(impl Fn() + Clone + 'static),
    end: &(impl Fn() + Clone + 'static),
) {
    let gesture = gtk::GestureClick::new();
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let start = start.clone();
        gesture.connect_pressed(move |gesture, _, _, _| {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            start();
        });
    }
    {
        let end = end.clone();
        gesture.connect_released(move |_, _, _, _| end());
    }
    {
        let end = end.clone();
        gesture.connect_cancel(move |_, _| end());
    }
    button.add_controller(gesture);
}

fn add_compare_keys(
    button: &gtk::Button,
    start: impl Fn() + 'static,
    end: &(impl Fn() + Clone + 'static),
) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(move |_, key, _, _| {
        if !is_activate_key(key) {
            return glib::Propagation::Proceed;
        }
        start();
        glib::Propagation::Stop
    });
    {
        let end = end.clone();
        keys.connect_key_released(move |_, key, _, _| {
            if is_activate_key(key) {
                end();
            }
        });
    }
    button.add_controller(keys);
}

fn is_activate_key(key: gtk::gdk::Key) -> bool {
    matches!(
        key,
        gtk::gdk::Key::space | gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter
    )
}

/// App-wide styling for the preview frame, its floating pills and the
/// effect-card icons. Font sizes are relative so they follow text scaling;
/// `a11y_tests` checks the text colours' contrast, over any video frame.
pub(crate) const APP_CSS: &str = ".oe-preview-frame { border-radius: 18px; background-color: #0b0b0d; } \
     .oe-preview-status { color: #d8d8de; } \
     .oe-pill, .oe-pill-button, .oe-pill-dropdown > button { \
       border-radius: 999px; min-height: 34px; padding: 0 12px; \
       background-color: rgba(14, 14, 17, 0.66); color: #f2f2f5; \
       border: 1px solid rgba(255, 255, 255, 0.14); font-size: 0.9em; } \
     .oe-pill-button:hover, .oe-pill-dropdown > button:hover { \
       background-color: rgba(30, 30, 36, 0.8); } \
     .oe-pill-button.oe-comparing { background-color: rgba(60, 60, 70, 0.9); } \
     .oe-live-dot { min-width: 8px; min-height: 8px; border-radius: 50%; \
       background-color: @success_color; } \
     .oe-effect-icon { min-width: 38px; min-height: 38px; border-radius: 10px; \
       background-color: alpha(currentColor, 0.08); } \
     .oe-effect-icon.oe-on { background-color: alpha(@success_color, 0.16); \
       color: @success_color; } \
     .oe-emoji-btn { font-size: 1.65em; min-height: 52px; padding: 0; } \
     @media (prefers-contrast: more) { \
       .oe-pill, .oe-pill-button, .oe-pill-dropdown > button { \
         background-color: rgba(0, 0, 0, 0.9); color: #ffffff; \
         border: 1px solid #ffffff; } \
       .oe-preview-status { color: #ffffff; } }";

fn install_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(APP_CSS);
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

pub(crate) fn build_primary_menu() -> gtk::MenuButton {
    let menu = gio::Menu::new();
    menu.append(Some("Preferences"), Some("win.preferences"));
    menu.append(Some("Check for Updates"), Some("win.check-updates"));
    menu.append(Some("About Open Webcam Studio"), Some("win.about"));
    let button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .primary(true)
        .tooltip_text("Main Menu")
        .build();
    button.update_property(&[gtk::accessible::Property::Label("Main menu")]);
    button
}

fn add_narrow_breakpoint(
    window: &ApplicationWindow,
    body: &gtk::Box,
    preview: &Preview,
    controls: &gtk::ScrolledWindow,
    cards: &gtk::Box,
) {
    if let Ok(condition) = adw::BreakpointCondition::parse(NARROW_BREAKPOINT) {
        let breakpoint = adw::Breakpoint::new(condition);
        breakpoint.add_setter(
            body,
            "orientation",
            Some(&gtk::Orientation::Vertical.to_value()),
        );
        breakpoint.add_setter(&preview.frame, "vexpand", Some(&false.to_value()));
        breakpoint.add_setter(
            &preview.frame,
            "height-request",
            Some(&NARROW_PREVIEW_HEIGHT.to_value()),
        );
        breakpoint.add_setter(&preview.frame, "margin-end", Some(&16.to_value()));
        breakpoint.add_setter(&preview.frame, "margin-bottom", Some(&0.to_value()));
        breakpoint.add_setter(controls, "width-request", Some(&(-1).to_value()));
        breakpoint.add_setter(cards, "margin-start", Some(&16.to_value()));
        breakpoint.add_setter(&preview.live_label, "label", Some(&"Live".to_value()));
        breakpoint.add_setter(&preview.node_pill, "visible", Some(&false.to_value()));
        window.add_breakpoint(breakpoint);
    }
}

fn install_menu_actions(window: &ApplicationWindow, prefs_dialog: adw::PreferencesDialog) {
    let action_preferences = gio::SimpleAction::new("preferences", None);
    {
        let window = window.clone();
        action_preferences.connect_activate(move |_, _| prefs_dialog.present(Some(&window)));
    }
    window.add_action(&action_preferences);

    let action_about = gio::SimpleAction::new("about", None);
    {
        let window = window.clone();
        action_about.connect_activate(move |_, _| about::present(&window));
    }
    window.add_action(&action_about);

    let action_updates = gio::SimpleAction::new("check-updates", None);
    {
        let window = window.clone();
        action_updates.connect_activate(move |_, _| update::present(&window));
    }
    window.add_action(&action_updates);

    let action_close = gio::SimpleAction::new("close", None);
    {
        let window = window.clone();
        action_close.connect_activate(move |_, _| window.close());
    }
    window.add_action(&action_close);
}

fn apply_update(w: &Widgets, update: UiUpdate) {
    match update {
        UiUpdate::AllState(state) => {
            for id in EFFECT_IDS {
                let params = extract_effect_params(&state, id);
                apply_effect(w, id, &params);
            }
            if let Some(on) = state.get("bypass").and_then(value_as_bool) {
                apply_bypass(w, on);
            }
        }
        UiUpdate::EffectChanged { id, params } => apply_effect(w, &id, &params),
        UiUpdate::Bypass(on) => apply_bypass(w, on),
        UiUpdate::Status(status) => apply_status_banner(w, &status),
        UiUpdate::InferenceChanged { active, detail } => {
            apply_inference_changed(w, &active, &detail);
        }
        UiUpdate::Capabilities(caps) => apply_capabilities(w, &caps),
        UiUpdate::Cameras { cameras, active } => apply_cameras(w, &cameras, &active),
        UiUpdate::Disconnected => apply_status_banner(w, "disconnected"),
        UiUpdate::DaemonQuit => {}
    }
}

/// Route an effect's params to whichever page owns it.
fn apply_effect(w: &Widgets, id: &str, params: &VariantMap) {
    match id {
        "portrait_blur" | "bg_replace" => w.background.apply(id, params),
        _ => {}
    }
}

/// A daemon state the user should act on.
struct StatusBanner {
    title: &'static str,
    /// Whether the banner offers Start; "disconnected" reconnects on its own.
    startable: bool,
}

/// The banner for `status`; `None` for the normal states.
fn status_banner(status: &str) -> Option<StatusBanner> {
    let (title, startable) = match status {
        "stopped" => ("Virtual camera stopped", true),
        "error" => ("Virtual camera stopped unexpectedly", true),
        "disconnected" => ("Can't reach the camera service", false),
        _ => return None,
    };
    Some(StatusBanner { title, startable })
}

fn apply_status_banner(w: &Widgets, status: &str) {
    match status_banner(status) {
        Some(StatusBanner { title, startable }) => {
            let changed = !w.banner.is_revealed() || w.banner.title() != title;
            w.banner.set_title(title);
            w.banner.set_button_label(startable.then_some("Start"));
            w.banner.set_revealed(true);
            if changed {
                w.banner
                    .announce(title, gtk::AccessibleAnnouncementPriority::High);
            }
        }
        None => w.banner.set_revealed(false),
    }
}

fn apply_capabilities(w: &Widgets, caps: &VariantMap) {
    let ready = caps
        .get("models_ready")
        .and_then(value_as_bool)
        .unwrap_or(false);
    let vcam = caps
        .get("virtual_camera")
        .and_then(value_as_string)
        .unwrap_or_else(|| "—".into());

    w.prefs.virtual_cam_label.set_label(&vcam);
    w.prefs.models_group.set_description(if ready {
        None
    } else {
        Some("Some models are missing. Re-run the installer to download them.")
    });
    w.preview.node_pill.set_label(&vcam);

    let (pill_text, pill_class, stale_class) = if ready {
        ("Ready", "success", "warning")
    } else {
        ("Missing", "warning", "success")
    };
    for row in w.prefs.model_rows.values() {
        if let Some(pill) = unsafe { row.data::<gtk::Label>("pill") } {
            let pill = unsafe { pill.as_ref() };
            pill.set_label(pill_text);
            pill.remove_css_class("dim-label");
            pill.remove_css_class(stale_class);
            pill.add_css_class(pill_class);
        }
    }

    let inf_req = caps.get("inference_requested").and_then(value_as_string);
    let inf_act = caps
        .get("inference_active")
        .and_then(value_as_string)
        .unwrap_or_else(|| "cpu".into());
    let inf_avail = caps
        .get("inference_available")
        .and_then(value_as_str_array)
        .unwrap_or_default();
    let inf_detail = caps.get("inference_detail").and_then(value_as_string);
    let degraded = caps
        .get("inference_degraded")
        .and_then(value_as_bool)
        .unwrap_or(false);
    apply_inference_banner(w, degraded, inf_detail.as_deref());
    apply_inference(
        w,
        inf_req.as_deref(),
        &inf_act,
        &inf_avail,
        inf_detail.as_deref(),
    );
}

fn apply_inference(
    w: &Widgets,
    requested: Option<&str>,
    active: &str,
    available: &[String],
    detail: Option<&str>,
) {
    let has_npu = available.iter().any(|s| s == "npu");
    w.prefs.inference_toggle_npu.set_enabled(has_npu);
    if !has_npu {
        let tip = detail.unwrap_or("No Intel NPU available");
        w.prefs.inference_toggle_npu.set_tooltip(tip);
    } else {
        w.prefs.inference_toggle_npu.set_tooltip("");
    }

    if let Some(req) = requested {
        w.prefs
            .inference_group
            .block_signal(&w.prefs.inference_handler);
        w.prefs.inference_group.set_active_name(Some(req));
        w.prefs
            .inference_group
            .unblock_signal(&w.prefs.inference_handler);
    }

    set_inference_status(w, active, detail.unwrap_or_default());
}

/// Says when an NPU is present but unused, why, and offers a retry.
fn apply_inference_banner(w: &Widgets, degraded: bool, detail: Option<&str>) {
    if !degraded {
        w.inference_banner.set_revealed(false);
        return;
    }
    let reason = detail
        .filter(|d| !d.is_empty())
        .unwrap_or("the NPU is unavailable");
    let message = format!("Running effects on CPU: {reason}");
    let title = glib::markup_escape_text(&message);
    let changed = !w.inference_banner.is_revealed() || w.inference_banner.title() != title;
    w.inference_banner.set_title(&title);
    w.inference_banner.set_revealed(true);
    if changed {
        w.inference_banner
            .announce(&message, gtk::AccessibleAnnouncementPriority::Medium);
    }
}

fn apply_inference_changed(w: &Widgets, active: &str, detail: &str) {
    set_inference_status(w, active, detail);
}

/// The inference row's subtitle: where the models run now, or why not on the NPU.
fn set_inference_status(w: &Widgets, active: &str, detail: &str) {
    let status = if !detail.is_empty() {
        format!("Falling back to CPU: {detail}")
    } else {
        match active {
            "npu" => "Using NPU",
            "mixed" => "Using NPU and CPU",
            _ => "Using CPU",
        }
        .to_string()
    };
    w.prefs.inference_row.set_subtitle(&status);
}

fn apply_cameras(w: &Widgets, cameras: &[CameraInfo], active: &str) {
    let labels: Vec<&str> = if cameras.is_empty() {
        vec!["No cameras found"]
    } else {
        cameras.iter().map(|c| c.name.as_str()).collect()
    };
    let model = gtk::StringList::new(&labels);
    *w.prefs.camera_ids.borrow_mut() = cameras.iter().map(|c| c.id.clone()).collect();

    let active_idx = cameras.iter().position(|c| c.id == active).unwrap_or(0) as u32;
    w.prefs.camera_combo.block_signal(&w.prefs.camera_handler);
    w.prefs.camera_combo.set_model(Some(&model));
    w.prefs.camera_combo.set_selected(active_idx);
    w.prefs.camera_combo.unblock_signal(&w.prefs.camera_handler);

    w.prefs.camera_combo.set_sensitive(!cameras.is_empty());

    let dropdown = &w.preview.camera_dropdown;
    dropdown.set_sensitive(!cameras.is_empty());
    dropdown.block_signal(&w.preview.camera_handler);
    dropdown.set_model(Some(&model));
    dropdown.set_selected(active_idx);
    dropdown.unblock_signal(&w.preview.camera_handler);
}

/// `id`'s params from `GetAllState()`, unprefixed like an `EffectChanged` payload.
fn extract_effect_params(state: &VariantMap, id: &str) -> VariantMap {
    let prefix = format!("{id}.");
    state
        .iter()
        .filter_map(|(k, v)| {
            k.strip_prefix(prefix.as_str())
                .and_then(|key| v.try_clone().ok().map(|v| (key.to_string(), v)))
        })
        .collect()
}

fn apply_bypass(w: &Widgets, on: bool) {
    if w.comparing.get() {
        return;
    }
    w.bypass_switch.block_signal(&w.bypass_handler);
    w.bypass_switch.set_active(!on);
    w.bypass_switch.unblock_signal(&w.bypass_handler);
    w.cards.set_sensitive(!on);
    w.preview.compare.set_sensitive(!on);
}

#[cfg(test)]
mod widget_tests {
    use super::*;
    use crate::gtk_test::{channel_pair, children, drain, run, type_names};

    #[test]
    fn the_cards_column_holds_the_lists_in_the_order_given() {
        run(|| {
            let lists: Vec<gtk::ListBox> = (0..4).map(|_| gtk::ListBox::new()).collect();
            let refs: Vec<&gtk::ListBox> = lists.iter().collect();
            let cards = build_cards(&refs);
            assert_eq!(cards.orientation(), gtk::Orientation::Vertical);
            let held = children(&cards);
            assert_eq!(held.len(), 4);
            for (held, list) in held.iter().zip(&lists) {
                assert_eq!(held, list.upcast_ref::<gtk::Widget>());
            }
        });
    }

    #[test]
    fn the_controls_column_scrolls_only_vertically_at_a_fixed_width() {
        run(|| {
            let cards = build_cards(&[]);
            let controls = build_controls(&cards);
            assert_eq!(controls.width_request(), CONTROLS_WIDTH);
            assert_eq!(controls.hscrollbar_policy(), gtk::PolicyType::Never);
            assert!(controls.vexpands());
            let inner = controls.child().unwrap();
            assert!(inner.first_child().is_some_and(|c| c == cards));
        });
    }

    #[test]
    fn placing_the_preview_frame_sets_margins_and_expands_it() {
        run(|| {
            let frame = gtk::Overlay::new();
            place_preview_frame(&frame);
            assert_eq!(
                (
                    frame.margin_top(),
                    frame.margin_bottom(),
                    frame.margin_start(),
                    frame.margin_end()
                ),
                (16, 16, 16, 8)
            );
            assert!(frame.hexpands() && frame.vexpands());
        });
    }

    #[test]
    fn the_bypass_toggle_is_a_named_switch_before_its_label_and_starts_on() {
        run(|| {
            let (tx, _rx) = channel_pair();
            let (bypass_box, switch, _handler) = build_bypass_toggle(&tx);
            assert!(switch.is_active());
            assert!(gtk::test_accessible_has_property(
                &switch,
                gtk::AccessibleProperty::Label
            ));
            let parts = children(&bypass_box);
            assert_eq!(type_names(&parts), ["GtkSwitch", "GtkLabel"]);
            let label = parts[1].downcast_ref::<gtk::Label>().unwrap();
            assert_eq!(label.label(), "Effects");
        });
    }

    #[test]
    fn switching_effects_off_sends_bypass_on_and_back() {
        run(|| {
            let (tx, mut rx) = channel_pair();
            let (_box, switch, _handler) = build_bypass_toggle(&tx);
            switch.set_active(false);
            switch.set_active(true);
            let sent = drain(&mut rx);
            assert!(matches!(
                sent.as_slice(),
                [
                    GuiCommand::SetBypass { on: true },
                    GuiCommand::SetBypass { on: false }
                ]
            ));
        });
    }

    #[test]
    fn the_banners_start_hidden_and_their_buttons_send_start_and_retry() {
        run(|| {
            let (tx, mut rx) = channel_pair();
            let (banner, inference) = build_banners(&tx);
            assert!(!banner.is_revealed() && !inference.is_revealed());
            assert_eq!(banner.button_label().as_deref(), Some("Start"));
            assert_eq!(inference.button_label().as_deref(), Some("Retry NPU"));
            banner.emit_by_name::<()>("button-clicked", &[]);
            inference.emit_by_name::<()>("button-clicked", &[]);
            let sent = drain(&mut rx);
            assert!(matches!(
                sent.as_slice(),
                [GuiCommand::Start, GuiCommand::RetryInference]
            ));
        });
    }

    #[test]
    fn only_space_and_the_enter_keys_activate_the_compare_button() {
        use gtk::gdk::Key;
        for key in [Key::space, Key::Return, Key::KP_Enter] {
            assert!(is_activate_key(key));
        }
        for key in [Key::Tab, Key::a, Key::Escape] {
            assert!(!is_activate_key(key));
        }
    }

    #[test]
    fn effect_params_are_found_by_their_id_prefix() {
        let state: VariantMap = [
            (
                "studio_light.intensity".to_string(),
                shared::dbus::u32_value(7),
            ),
            (
                "studio_light.enabled".to_string(),
                shared::dbus::bool_value(true),
            ),
            (
                "portrait_blur.strength".to_string(),
                shared::dbus::u32_value(66),
            ),
            (
                "studio_lightx.other".to_string(),
                shared::dbus::u32_value(1),
            ),
        ]
        .into();
        let params = extract_effect_params(&state, "studio_light");
        let mut keys: Vec<_> = params.keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["enabled", "intensity"]);
    }

    #[test]
    fn status_banner_maps_actionable_states() {
        let stopped = status_banner("stopped").unwrap();
        assert_eq!(stopped.title, "Virtual camera stopped");
        assert!(stopped.startable);

        let error = status_banner("error").unwrap();
        assert_eq!(error.title, "Virtual camera stopped unexpectedly");
        assert!(error.startable);

        let disconnected = status_banner("disconnected").unwrap();
        assert_eq!(disconnected.title, "Can't reach the camera service");
        assert!(!disconnected.startable);

        assert!(status_banner("running").is_none());
    }
}
