mod breadbug;
mod css;
mod screenshot;

use bread_theme::load_palette;
use breadclip_core::{ClipEntry, HistoryDb};
use gtk4::{
    glib, pango::EllipsizeMode, prelude::*, Application, Box as GBox, Button, ContentFit,
    EventControllerKey, Label, ListBox, Orientation, Overlay, Picture, PolicyType, ScrolledWindow,
    SearchEntry, SelectionMode,
};
use std::{
    cell::Cell,
    fs,
    io::Write,
    process::{Command, Stdio},
    rc::Rc,
    time::Duration,
};

// Pinned entries are exempt from trimming, so the fetch limit can't be
// derived from the retention caps alone. History stays tiny in practice:
// fetching it all keeps every pinned row reachable regardless of count.
const FETCH_ALL: usize = 10_000;
// Fixed thumbnail box. GTK4 CSS has min-* but no max-*, so the hard cap is a
// fixed-size overlay around the Picture (see `build_thumbnail`).
const THUMBNAIL_SIZE: i32 = 48;
const PANEL_GAP: i32 = 8; // gap between focused window bottom and panel top
                          // Fallback panel height, used only if measuring the panel before it's shown
                          // reports nothing sensible.
const PANEL_HEIGHT_ESTIMATE: i32 = 580;
// The popup is a layer-shell surface with KeyboardMode::Exclusive (needed so
// Escape/Enter/arrow keys reach it instead of the client behind it), and
// Hyprland does not hand keyboard focus back to whatever was focused before
// the surface unmaps. The unmap itself is a Wayland round-trip that hasn't
// necessarily finished by the time our own `window.close()` call returns,
// so the explicit refocus dispatch (see `close_all` in `run_ui`) is fired
// after a short delay rather than immediately.
const REFOCUS_DELAY_MS: u64 = 80;

#[derive(Clone, Copy, PartialEq)]
enum Filter {
    All,
    Text,
    Images,
}

// ---- Helpers ----------------------------------------------------------------

fn format_timestamp(ts: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let diff = now.saturating_sub(ts);
    if diff < 60 {
        "just now".to_string()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86400 {
        format!("{}h ago", diff / 3600)
    } else {
        format!("{}d ago", diff / 86400)
    }
}

fn get_row_entry(row: &gtk4::ListBoxRow) -> Option<ClipEntry> {
    unsafe { row.data::<ClipEntry>("entry").map(|p| p.as_ref().clone()) }
}

/// The Hyprland client address (e.g. `"0x55f2..."`) of whatever window is
/// focused right now. Must be queried before the popup grabs keyboard focus
/// (i.e. before `window.present()`), same timing constraint as
/// `bread_utils::hypr::active_window()`. `ActiveWindow` doesn't carry this
/// field, it only exposes what panel positioning needs, so this reads the
/// raw JSON directly instead of extending that shared type for one caller.
fn focused_window_address() -> Option<String> {
    bread_utils::hypr::request_json("j/activewindow")?
        .get("address")?
        .as_str()
        .map(str::to_string)
}

fn entry_matches(entry: &ClipEntry, query: &str, filter: Filter) -> bool {
    let is_image = entry.mime_type.starts_with("image/");
    let type_ok = match filter {
        Filter::All => true,
        Filter::Text => !is_image,
        Filter::Images => is_image,
    };
    if !type_ok {
        return false;
    }
    if query.is_empty() {
        return true;
    }
    if is_image {
        // Images are unsearchable by text; only show in Images filter
        return filter == Filter::Images;
    }
    entry
        .content
        .as_deref()
        .map(|t| t.to_lowercase().contains(&query.to_lowercase()))
        .unwrap_or(false)
}

fn refresh_list(list: &ListBox, query: &str, filter: Filter) {
    let mut i = 0i32;
    while let Some(row) = list.row_at_index(i) {
        let vis = get_row_entry(&row)
            .map(|e| entry_matches(&e, query, filter))
            .unwrap_or(false);
        row.set_visible(vis);
        i += 1;
    }
    let first = (0i32..).find_map(|j| list.row_at_index(j).filter(|r| r.is_visible()));
    list.select_row(first.as_ref());
}

/// A clipboard image thumbnail, clamped to exactly `THUMBNAIL_SIZE` square.
///
/// The Picture's natural size is the image's own size, and GTK4 CSS only has
/// `min-width`/`min-height` (no `max-*`). A fixed-size base child under a
/// `GtkOverlay` gives the thumbnail a 48x48 measured box that the Picture
/// cannot grow, and `can_shrink` scales the image down to that allocation.
fn build_thumbnail(path: Option<&str>) -> Overlay {
    let pic = Picture::new();
    if let Some(path) = path {
        pic.set_filename(Some(path));
    }
    pic.set_can_shrink(true);
    pic.set_content_fit(ContentFit::Contain);
    pic.add_css_class("clip-thumbnail");
    pic.set_hexpand(true);
    pic.set_vexpand(true);

    // The base child alone decides how much room the thumbnail takes. Overlay
    // children are not measured by GtkOverlay, so the Picture's own natural
    // size cannot widen the row; it is allocated the 48x48 box and
    // `can_shrink` scales the image down to fit.
    let base = GBox::new(Orientation::Vertical, 0);
    base.set_size_request(THUMBNAIL_SIZE, THUMBNAIL_SIZE);

    let overlay = Overlay::new();
    overlay.set_child(Some(&base));
    overlay.add_overlay(&pic);
    overlay.set_size_request(THUMBNAIL_SIZE, THUMBNAIL_SIZE);
    overlay.set_valign(gtk4::Align::Center);
    overlay
}

fn build_row(entry: &ClipEntry) -> gtk4::ListBoxRow {
    let row = gtk4::ListBoxRow::new();
    row.add_css_class("clip-row");

    let hbox = GBox::new(Orientation::Horizontal, 8);
    hbox.set_valign(gtk4::Align::Center);

    if entry.mime_type.starts_with("image/") {
        hbox.append(&build_thumbnail(entry.image_path.as_deref()));

        let type_lbl = Label::new(Some("image"));
        type_lbl.add_css_class("clip-meta");
        type_lbl.set_hexpand(true);
        type_lbl.set_xalign(0.0);
        hbox.append(&type_lbl);
    } else {
        // Text preview: first line, truncated
        let preview = entry
            .content
            .as_deref()
            .unwrap_or("")
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(120)
            .collect::<String>();

        let text_lbl = Label::new(Some(&preview));
        text_lbl.add_css_class("clip-text-preview");
        text_lbl.set_hexpand(true);
        text_lbl.set_xalign(0.0);
        text_lbl.set_ellipsize(EllipsizeMode::End);
        text_lbl.set_single_line_mode(true);
        hbox.append(&text_lbl);
    }

    // Pin / primary-selection badges
    if entry.pinned {
        let pin_lbl = Label::new(Some("★"));
        pin_lbl.add_css_class("clip-meta");
        pin_lbl.add_css_class("clip-pinned");
        pin_lbl.set_tooltip_text(Some("Pinned: Ctrl+P toggles"));
        hbox.append(&pin_lbl);
    }
    if entry.is_primary {
        let prim_lbl = Label::new(Some("primary"));
        prim_lbl.add_css_class("clip-meta");
        prim_lbl.set_tooltip_text(Some("Copied from the primary (middle-click) selection"));
        hbox.append(&prim_lbl);
    }

    let ts_lbl = Label::new(Some(&format_timestamp(entry.timestamp)));
    ts_lbl.add_css_class("clip-meta");
    ts_lbl.set_xalign(1.0);
    hbox.append(&ts_lbl);

    row.set_child(Some(&hbox));
    unsafe { row.set_data("entry", entry.clone()) };
    row
}

fn do_copy(entry: &ClipEntry) {
    if entry.mime_type.starts_with("image/") {
        // Re-paste with the same type we stored: a JPEG row must be offered
        // as image/jpeg, not relabeled as image/png.
        if let Some(ref path) = entry.image_path {
            if let Ok(file) = fs::File::open(path) {
                let _ = Command::new("wl-copy")
                    .args(["--type", entry.mime_type.as_str()])
                    .stdin(Stdio::from(file))
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
        }
        return;
    }
    if let Some(ref content) = entry.content {
        if let Ok(mut child) = Command::new("wl-copy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(content.as_bytes());
            }
        }
    }
}

// ---- UI ---------------------------------------------------------------------

fn run_ui(entries: Vec<ClipEntry>, screenshot_req: Option<screenshot::ScreenshotRequest>) {
    // Live snapshot of the entries backing the list: pinning re-reads the
    // DB (pinned rows sort first) and rebuilds the rows from this. Built
    // outside connect_activate because that handler is `Fn` (runs once per
    // activation) and can't consume the entries vector.
    let entries_rc: Rc<std::cell::RefCell<Vec<ClipEntry>>> =
        Rc::new(std::cell::RefCell::new(entries));

    let mut builder = Application::builder().application_id("com.breadway.breadclip");
    if screenshot_req.is_some() {
        // GApplication is single-instance by default; this machine typically
        // already has a real breadclip instance, so without this a
        // screenshot run would just message the *existing* instance instead
        // of starting a fresh one that ever sees `screenshot_req`.
        builder = builder.flags(gtk4::gio::ApplicationFlags::NON_UNIQUE);
    }
    let app = builder.build();
    let is_screenshot_run = screenshot_req.is_some();

    app.connect_activate(move |app| {
        bread_theme::gtk::apply_shared();
        bread_theme::gtk::apply_app_css(|| css::build_css(&load_palette()));

        // Full-screen transparent overlay; panel widget is positioned inside it.
        let window = bread_utils::gtk_popup::new_overlay_window(app, "breadclip");
        // Bind the *app* sheet, not just the shared one. `bind_window_auto`
        // alone re-broadcasts the shared component sheet (including
        // `window { background-color: @bg }`) at USER-10, which outranks the
        // APPLICATION-priority `window { background-color: transparent }` here
        // regardless of selector specificity: the "transparent overlay" then
        // paints a solid @bg rectangle over the whole screen (worst under a
        // VM's software renderer). `_with_app_css` rides our sheet at USER-9.
        // Same fix as breadbox.
        bread_theme::gtk::bind_window_auto_with_app_css(&window, css::build_css);

        let panel_width = breadclip_core::config::load().panel_width;
        let panel = GBox::new(Orientation::Vertical, 0);
        panel.add_css_class("clip-panel");
        panel.set_size_request(panel_width, -1);

        // ---- Search entry ----
        let search = SearchEntry::new();
        search.set_placeholder_text(Some("Search clipboard…"));
        panel.append(&search);

        // ---- Filter chips ----
        let chips_box = GBox::new(Orientation::Horizontal, 4);
        chips_box.add_css_class("chips-row");

        let chip_labels = ["All", "Text", "Images"];
        let chip_filters = [Filter::All, Filter::Text, Filter::Images];
        let chip_buttons: Vec<Button> = chip_labels
            .iter()
            .map(|lbl| {
                let b = Button::with_label(lbl);
                b.add_css_class("chip");
                b
            })
            .collect();
        chip_buttons[0].add_css_class("active");
        for btn in &chip_buttons {
            chips_box.append(btn);
        }
        panel.append(&chips_box);

        // ---- Scrolled list ----
        let scroll = ScrolledWindow::new();
        scroll.set_policy(PolicyType::Never, PolicyType::Automatic);
        scroll.set_max_content_height(480);
        scroll.set_propagate_natural_height(true);

        let list = ListBox::new();
        list.set_selection_mode(SelectionMode::Browse);

        for entry in entries_rc.borrow().iter() {
            list.append(&build_row(entry));
        }
        if let Some(first) = list.row_at_index(0) {
            list.select_row(Some(&first));
        }

        scroll.set_child(Some(&list));
        panel.append(&scroll);
        window.set_child(Some(&panel));

        // ---- Position panel relative to the active window ----
        // Measure the panel's natural height (a short history yields a short
        // panel) so the anchor math uses the real size instead of a
        // worst-case estimate. Falls back to the estimate if measurement
        // reports nothing sensible.
        let (_min_h, natural_h, _min_baseline, _natural_baseline) =
            panel.measure(gtk4::Orientation::Vertical, -1);
        let panel_height = if natural_h > 0 {
            natural_h
        } else {
            PANEL_HEIGHT_ESTIMATE
        };

        // If a non-fullscreen window is focused, anchor the panel just below it.
        // Otherwise, centre the panel on screen.
        let active_win = bread_utils::hypr::active_window();
        let monitor = bread_utils::hypr::focused_monitor();
        // Captured now, before `window.present()` below hands keyboard
        // focus to this popup, see `close_all`'s use of it.
        let refocus_address = focused_window_address();
        if let Some(ref win) = active_win {
            let (mon_x, mon_y, mon_w, mon_h) = monitor
                .as_ref()
                .map(|m| (m.x, m.y, m.width, m.height))
                .unwrap_or((0, 0, 1920, 1080));

            // Clamp horizontally so the panel never runs off the left/right
            // edge of the focused monitor.
            let clamped_left = win
                .x()
                .min(mon_x + mon_w - panel_width - PANEL_GAP)
                .max(mon_x + PANEL_GAP);

            // Prefer anchoring below the window, but flip above it when there
            // isn't enough room underneath (e.g. a maximized/tiled window
            // with a text box near the bottom of the screen); otherwise the
            // panel gets pushed off-screen and never becomes visible.
            let space_below = (mon_y + mon_h) - (win.y() + win.height() + PANEL_GAP);
            let space_above = win.y() - mon_y - PANEL_GAP;
            let top = if space_below >= panel_height || space_below >= space_above {
                win.y() + win.height() + PANEL_GAP
            } else {
                win.y() - PANEL_GAP - panel_height
            };
            let clamped_top = top
                .min(mon_y + mon_h - panel_height - PANEL_GAP)
                .max(mon_y + PANEL_GAP);

            panel.set_halign(gtk4::Align::Start);
            panel.set_valign(gtk4::Align::Start);
            panel.set_margin_top(clamped_top);
            panel.set_margin_start(clamped_left);
        } else {
            panel.set_halign(gtk4::Align::Center);
            panel.set_valign(gtk4::Align::Center);
        }

        // ---- Shared state ----
        let query_rc: Rc<std::cell::RefCell<String>> =
            Rc::new(std::cell::RefCell::new(String::new()));
        let filter_rc: Rc<Cell<Filter>> = Rc::new(Cell::new(Filter::All));

        let close_all: Rc<dyn Fn()> = Rc::new({
            let w = window.clone();
            let app = app.clone();
            let refocus_address = refocus_address.clone();
            move || {
                w.close();
                if let Some(addr) = refocus_address.clone() {
                    // `app.hold()` keeps the process alive for the delay
                    // below: this popup is the app's only window, and GTK
                    // would otherwise quit the instant it closes, before
                    // the timeout ever fires. Dropping the guard inside the
                    // callback releases the hold once the dispatch is sent.
                    let hold = app.hold();
                    glib::timeout_add_local_once(
                        Duration::from_millis(REFOCUS_DELAY_MS),
                        move || {
                            let _ = bread_utils::hypr::request(&format!(
                                "dispatch focuswindow address:{addr}"
                            ));
                            drop(hold);
                        },
                    );
                }
            }
        });

        // ---- Filter chip handlers ----
        let buttons_rc = Rc::new(chip_buttons);
        for (i, filter_val) in chip_filters.iter().enumerate() {
            let filter_r = Rc::clone(&filter_rc);
            let buttons_r = Rc::clone(&buttons_rc);
            let buttons_for_closure = Rc::clone(&buttons_rc);
            let list_r = list.clone();
            let query_r = Rc::clone(&query_rc);
            let fv = *filter_val;
            // Borrow buttons_r only for the index, move the separate clone into the closure
            buttons_r[i].connect_clicked(move |_| {
                filter_r.set(fv);
                for (j, b) in buttons_for_closure.iter().enumerate() {
                    if j == i {
                        b.add_css_class("active");
                    } else {
                        b.remove_css_class("active");
                    }
                }
                refresh_list(&list_r, &query_r.borrow(), fv);
            });
        }

        // ---- Search handler ----
        {
            let list_f = list.clone();
            let filter_f = Rc::clone(&filter_rc);
            let query_f = Rc::clone(&query_rc);
            search.connect_changed(move |entry| {
                let text = entry.text().to_string();
                *query_f.borrow_mut() = text.clone();
                refresh_list(&list_f, &text, filter_f.get());
            });
        }

        // ---- Keyboard handler (capture phase, same as breadbox) ----
        let key_ctrl = EventControllerKey::new();
        key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
        {
            let close_k = Rc::clone(&close_all);
            let list_k = list.clone();
            let search_k = search.clone();
            let entries_k = Rc::clone(&entries_rc);
            let query_k = Rc::clone(&query_rc);
            let filter_k = Rc::clone(&filter_rc);
            key_ctrl.connect_key_pressed(move |_, key, _, state| {
                use gtk4::gdk::Key;
                match key {
                    Key::Escape => {
                        close_k();
                        glib::Propagation::Stop
                    }
                    Key::Return | Key::KP_Enter => {
                        if let Some(row) = list_k.selected_row() {
                            if let Some(entry) = get_row_entry(&row) {
                                do_copy(&entry);
                                close_k();
                            }
                        }
                        glib::Propagation::Stop
                    }
                    Key::Delete => {
                        // Deleting a character in the search box must not
                        // delete the selected history row.
                        if search_k.has_focus() {
                            return glib::Propagation::Proceed;
                        }
                        if let Some(row) = list_k.selected_row() {
                            if let Some(entry) = get_row_entry(&row) {
                                if let Ok(db) = HistoryDb::open() {
                                    let _ = db.delete_entry(entry.id);
                                }
                                // Select adjacent row before hiding so focus doesn't vanish
                                let next = list_k
                                    .row_at_index(row.index() + 1)
                                    .filter(|r| r.is_visible())
                                    .or_else(|| {
                                        list_k
                                            .row_at_index((row.index() - 1).max(0))
                                            .filter(|r| r.is_visible())
                                    });
                                list_k.select_row(next.as_ref());
                                row.set_visible(false);
                            }
                        }
                        glib::Propagation::Stop
                    }
                    Key::Down => {
                        bread_utils::gtk_popup::select_next_visible(&list_k);
                        glib::Propagation::Stop
                    }
                    Key::Up => {
                        bread_utils::gtk_popup::select_prev_visible(&list_k);
                        glib::Propagation::Stop
                    }
                    // Pin/unpin the selected entry. Pinned rows sort to the
                    // top and survive trimming, so re-read the DB and rebuild
                    // the list, then re-select the row we just toggled.
                    Key::P if state.contains(gtk4::gdk::ModifierType::CONTROL_MASK) => {
                        if let Some(row) = list_k.selected_row() {
                            if let Some(entry) = get_row_entry(&row) {
                                if let Ok(db) = HistoryDb::open() {
                                    let _ = db.set_pinned(entry.id, !entry.pinned);
                                }
                                let target_id = entry.id;
                                let new_entries = HistoryDb::open()
                                    .and_then(|db| db.list_entries(FETCH_ALL))
                                    .unwrap_or_default();
                                *entries_k.borrow_mut() = new_entries;
                                while let Some(r) = list_k.row_at_index(0) {
                                    list_k.remove(&r);
                                }
                                {
                                    let rows = entries_k.borrow();
                                    for e in rows.iter() {
                                        list_k.append(&build_row(e));
                                    }
                                }
                                let query = query_k.borrow().clone();
                                refresh_list(&list_k, &query, filter_k.get());
                                // Prefer re-selecting the row we just toggled.
                                let mut i = 0;
                                while let Some(r) = list_k.row_at_index(i) {
                                    if get_row_entry(&r)
                                        .map(|e| e.id == target_id)
                                        .unwrap_or(false)
                                        && r.is_visible()
                                    {
                                        list_k.select_row(Some(&r));
                                        break;
                                    }
                                    i += 1;
                                }
                            }
                        }
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            });
        }
        window.add_controller(key_ctrl);

        // ---- Row click ----
        {
            let close_a = Rc::clone(&close_all);
            list.connect_row_activated(move |_, row| {
                if let Some(entry) = get_row_entry(row) {
                    do_copy(&entry);
                    close_a();
                }
            });
        }

        // ---- Click outside panel → close (same pattern as breadbox) ----
        {
            let close_outside = Rc::clone(&close_all);
            bread_utils::gtk_popup::close_on_outside_click(&window, &panel, move || {
                close_outside()
            });
        }

        if let Some(req) = screenshot_req.clone() {
            screenshot::dispatch(&window, req);
        }

        window.present();
        search.grab_focus();
    });

    if is_screenshot_run {
        // GLib's own option parser otherwise rejects --screenshot/--output
        // before clap ever sees them (`Cli::parse()` already ran in `main`,
        // over the real argv).
        app.run_with_args(&[] as &[&str]);
    } else {
        app.run();
    }
}

// ---- Main -------------------------------------------------------------------

fn main() {
    breadbug::enable(
        "clip",
        breadbug::strict_options(env!("CARGO_PKG_VERSION")),
        "BREADCLIP_TEST_PANIC_AFTER_TICKS",
    );
    // Surface `tracing::warn!`/`error!` from bread-theme / bread-utils:
    // dropped silently before (no subscriber). `RUST_LOG` overrides; default
    // is warn+ so a normal popup stays quiet.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    use clap::Parser;
    let cli = screenshot::Cli::parse();
    let screenshot_req = cli.screenshot_request();

    // `toggle_or_kill` kills whatever's holding the single-instance lock:
    // a real, already-running breadclip included. A screenshot run must
    // never touch it: it's a separate, disposable instance by design (same
    // reasoning as breadbar's `allow_multiple_instances`), not a toggle of
    // the operator's real clipboard panel.
    //
    // Kept alive for the rest of `main`: dropping it releases the
    // single-instance lock and removes the pid file, which happens
    // naturally once `run_ui` returns (after the window closes).
    let _singleton_guard = if screenshot_req.is_some() {
        None
    } else {
        match bread_utils::singleton::toggle_or_kill("breadclip") {
            Ok(bread_utils::singleton::Toggle::Started(guard)) => Some(guard),
            Ok(bread_utils::singleton::Toggle::KilledExisting) => return,
            Err(e) => {
                eprintln!(
                    "breadclip: single-instance lock unavailable ({e}); continuing without it"
                );
                None
            }
        }
    };

    let entries = HistoryDb::open()
        .and_then(|db| db.list_entries(FETCH_ALL))
        .unwrap_or_default();

    run_ui(entries, screenshot_req);
}
