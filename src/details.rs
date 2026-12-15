//! The details window of an operation in the queue: what it is, how it
//! went, and its log, kept up to date while it runs.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use adw::prelude::*;
use gtk::glib;

use crate::s3::{Log, LogLevel, LogLine};

/// How often an open details window catches up with the operation.
const REFRESH: Duration = Duration::from_millis(500);

/// Facts about an operation, as (label, value) rows, in the order shown.
pub type Facts = Vec<(&'static str, String)>;

/// "2026-12-15 14:03:27".
pub fn format_time(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    glib::DateTime::from_unix_local(secs)
        .and_then(|t| t.format("%Y-%m-%d %H:%M:%S"))
        .map(|t| t.to_string())
        .unwrap_or_default()
}

/// "14:03:27.512", for log lines.
fn format_log_time(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let clock = glib::DateTime::from_unix_local(since.as_secs() as i64)
        .and_then(|t| t.format("%H:%M:%S"))
        .map(|t| t.to_string())
        .unwrap_or_default();
    format!("{clock}.{:03}", since.subsec_millis())
}

/// Shows the details of an operation. `facts` is called again while the
/// window is open; it returns None once the operation is gone from the
/// queue, and the window then keeps what it last showed.
pub fn present(
    parent: &impl IsA<gtk::Widget>,
    title: &str,
    subtitle: &str,
    facts: impl Fn() -> Option<Facts> + 'static,
    log: Log,
) {
    let copy_button = gtk::Button::builder()
        .icon_name("edit-copy-symbolic")
        .tooltip_text("Copy Log")
        .build();
    let header = adw::HeaderBar::builder()
        .title_widget(&adw::WindowTitle::new(title, subtitle))
        .build();
    header.pack_start(&copy_button);

    let facts_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();

    let buffer = gtk::TextBuffer::new(None);
    let error_tag = gtk::TextTag::builder()
        .name("error")
        .foreground("#e01b24")
        .build();
    let time_tag = gtk::TextTag::builder()
        .name("time")
        .foreground_rgba(&gtk::gdk::RGBA::new(0.5, 0.5, 0.5, 1.0))
        .build();
    buffer.tag_table().add(&error_tag);
    buffer.tag_table().add(&time_tag);
    let text_view = gtk::TextView::builder()
        .buffer(&buffer)
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(8)
        .bottom_margin(8)
        .left_margin(10)
        .right_margin(10)
        .build();
    let scrolled = gtk::ScrolledWindow::builder()
        .child(&text_view)
        .vexpand(true)
        .min_content_height(200)
        .css_classes(["card"])
        .build();
    // The card's rounded corners would otherwise be cut square.
    scrolled.set_overflow(gtk::Overflow::Hidden);

    let log_heading = gtk::Label::builder()
        .label("Log")
        .xalign(0.0)
        .css_classes(["heading"])
        .build();
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();
    content.append(&facts_list);
    content.append(&log_heading);
    content.append(&scrolled);

    let facts_scroller = gtk::ScrolledWindow::builder()
        .child(&content)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_height(true)
        .build();
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&facts_scroller));

    let dialog = adw::Dialog::builder()
        .title(title)
        .content_width(720)
        .content_height(640)
        .child(&toolbar)
        .build();

    {
        let buffer = buffer.clone();
        copy_button.connect_clicked(move |button| {
            let (start, end) = buffer.bounds();
            button
                .clipboard()
                .set_text(&buffer.text(&start, &end, false));
        });
    }

    let rows: RefCell<Vec<(&'static str, adw::ActionRow)>> = RefCell::new(Vec::new());
    let update_facts = move |facts: Facts| {
        let mut rows = rows.borrow_mut();
        for (_, row) in rows.iter() {
            row.set_visible(false);
        }
        for (label, value) in facts {
            let row = match rows.iter().find(|(l, _)| *l == label) {
                Some((_, row)) => row.clone(),
                None => {
                    let row = adw::ActionRow::builder()
                        .title(label)
                        .subtitle_selectable(true)
                        .css_classes(["property"])
                        .build();
                    facts_list.append(&row);
                    rows.push((label, row.clone()));
                    row
                }
            };
            // Leave the text alone when it did not change, so a selection
            // in it survives the refresh.
            let value = glib::markup_escape_text(&value);
            if row.subtitle().as_deref() != Some(value.as_str()) {
                row.set_subtitle(&value);
            }
            row.set_visible(true);
        }
    };

    // Lines are numbered from the first ever written; `next` is the first
    // one not shown yet.
    let next = Cell::new(0u64);
    let append_log = {
        let text_view = text_view.clone();
        let scrolled = scrolled.clone();
        move || {
            let (first, lines) = log.since(next.get());
            if lines.is_empty() {
                return;
            }
            // Follow the end only if it was in view.
            let adjustment = scrolled.vadjustment();
            let at_end = adjustment.value() + adjustment.page_size() >= adjustment.upper() - 4.0;
            if first > next.get() {
                let skipped = first - next.get();
                append_line(
                    &buffer,
                    None,
                    &format!("… {skipped} older line(s) not kept"),
                    LogLevel::Info,
                );
            }
            for LogLine { time, level, text } in &lines {
                append_line(&buffer, Some(*time), text, *level);
            }
            next.set(first + lines.len() as u64);
            if at_end {
                let mark = buffer.create_mark(None, &buffer.end_iter(), false);
                text_view.scroll_mark_onscreen(&mark);
                buffer.delete_mark(&mark);
            }
        }
    };

    let refresh = move || match facts() {
        Some(facts) => {
            update_facts(facts);
            append_log();
            true
        }
        None => {
            // The operation was removed: show its last lines, then stop.
            append_log();
            false
        }
    };
    refresh();

    let open = Rc::new(Cell::new(true));
    {
        let open = open.clone();
        dialog.connect_closed(move |_| open.set(false));
    }
    glib::timeout_add_local(REFRESH, move || {
        if open.get() && refresh() {
            glib::ControlFlow::Continue
        } else {
            glib::ControlFlow::Break
        }
    });

    dialog.present(Some(parent));
}

fn append_line(buffer: &gtk::TextBuffer, time: Option<SystemTime>, text: &str, level: LogLevel) {
    let mut end = buffer.end_iter();
    if end.offset() > 0 {
        buffer.insert(&mut end, "\n");
    }
    if let Some(time) = time {
        buffer.insert_with_tags_by_name(&mut end, &format_log_time(time), &["time"]);
        buffer.insert(&mut end, "  ");
    }
    match level {
        LogLevel::Info => buffer.insert(&mut end, text),
        LogLevel::Error => buffer.insert_with_tags_by_name(&mut end, text, &["error"]),
    }
}
