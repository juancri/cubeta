//! The dialog shown when a transfer would overwrite files, like gftp's
//! "Transfer Files": one row per file that already exists, each with its own
//! choice, and buttons to set them all at once.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

/// At most this many rows are shown; the rest follow "Set All".
const MAX_ROWS: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Replace,
    Skip,
    /// Download only what the local copy is missing.
    Resume,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Action::Replace => "Replace",
            Action::Skip => "Skip",
            Action::Resume => "Resume",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

pub struct Conflict {
    /// Path relative to the folder being transferred into.
    pub name: String,
    pub source_size: u64,
    pub existing_size: u64,
}

impl Conflict {
    fn choices(&self, direction: Direction) -> Vec<Action> {
        let mut choices = vec![Action::Replace, Action::Skip];
        if direction == Direction::Download && self.existing_size < self.source_size {
            choices.push(Action::Resume);
        }
        choices
    }

    /// As gftp: same size → skip, a shorter local copy → resume, otherwise
    /// replace.
    fn default_action(&self, direction: Direction) -> Action {
        if self.existing_size == self.source_size {
            Action::Skip
        } else if direction == Direction::Download && self.existing_size < self.source_size {
            Action::Resume
        } else {
            Action::Replace
        }
    }
}

/// Asks what to do with each conflict. `on_done` gets one action per
/// conflict, in order, or is not called if the person cancels.
pub fn present(
    parent: &impl IsA<gtk::Widget>,
    direction: Direction,
    conflicts: Vec<Conflict>,
    on_done: impl FnOnce(Vec<Action>) + 'static,
) {
    let actions: Rc<RefCell<Vec<Action>>> = Rc::new(RefCell::new(
        conflicts
            .iter()
            .map(|c| c.default_action(direction))
            .collect(),
    ));

    let (here, there) = match direction {
        Direction::Upload => ("Local", "In bucket"),
        Direction::Download => ("In bucket", "Local"),
    };
    let count = conflicts.len();
    let group = adw::PreferencesGroup::builder()
        .title(if count == 1 {
            "1 file already exists".to_string()
        } else {
            format!("{count} files already exist")
        })
        .description("Choose what to do with each one. Other files are transferred as usual.")
        .build();

    // One row per conflict: a combo with the choices that apply to it.
    let mut rows: Vec<(adw::ComboRow, Vec<Action>)> = Vec::new();
    for (index, conflict) in conflicts.iter().enumerate().take(MAX_ROWS) {
        let choices = conflict.choices(direction);
        let labels: Vec<&str> = choices.iter().map(|a| a.label()).collect();
        let row = adw::ComboRow::builder()
            .title(glib::markup_escape_text(&conflict.name))
            .subtitle(format!(
                "{here}: {} · {there}: {}",
                glib::format_size(conflict.source_size),
                glib::format_size(conflict.existing_size)
            ))
            .model(&gtk::StringList::new(&labels))
            .build();
        let current = actions.borrow()[index];
        row.set_selected(choices.iter().position(|a| *a == current).unwrap_or(0) as u32);
        let actions = actions.clone();
        let row_choices = choices.clone();
        row.connect_selected_notify(move |row| {
            if let Some(action) = row_choices.get(row.selected() as usize) {
                actions.borrow_mut()[index] = *action;
            }
        });
        group.add(&row);
        rows.push((row, choices));
    }
    if count > MAX_ROWS {
        group.add(
            &adw::ActionRow::builder()
                .title(format!("And {} more, set with “Set All”", count - MAX_ROWS))
                .build(),
        );
    }
    let rows = Rc::new(rows);

    // "Set All" menu.
    let set_all = gio::SimpleActionGroup::new();
    let conflicts = Rc::new(conflicts);
    let add_set_all = |name: &str, pick: fn(&Conflict, Direction) -> Option<Action>| {
        let action = gio::SimpleAction::new(name, None);
        let actions = actions.clone();
        let rows = rows.clone();
        let conflicts = conflicts.clone();
        action.connect_activate(move |_, _| {
            for (index, conflict) in conflicts.iter().enumerate() {
                if let Some(choice) = pick(conflict, direction)
                    && conflict.choices(direction).contains(&choice)
                {
                    actions.borrow_mut()[index] = choice;
                    if let Some((row, choices)) = rows.get(index) {
                        let position = choices.iter().position(|a| *a == choice).unwrap_or(0);
                        row.set_selected(position as u32);
                    }
                }
            }
        });
        set_all.add_action(&action);
    };
    add_set_all("replace", |_, _| Some(Action::Replace));
    add_set_all("skip", |_, _| Some(Action::Skip));
    add_set_all("skip-same-size", |c, _| {
        (c.existing_size == c.source_size).then_some(Action::Skip)
    });
    add_set_all("resume", |_, _| Some(Action::Resume));
    let menu = gio::Menu::new();
    menu.append(Some("_Replace All"), Some("set-all.replace"));
    menu.append(Some("_Skip All"), Some("set-all.skip"));
    menu.append(
        Some("Skip All With the Same _Size"),
        Some("set-all.skip-same-size"),
    );
    if direction == Direction::Download {
        menu.append(Some("Resume All _Shorter Files"), Some("set-all.resume"));
    }
    let set_all_button = gtk::MenuButton::builder()
        .label("Set All")
        .menu_model(&menu)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    group.set_header_suffix(Some(&set_all_button));

    let page = adw::PreferencesPage::new();
    page.add(&group);

    let cancel = gtk::Button::with_mnemonic("_Cancel");
    let transfer = gtk::Button::builder()
        .label("_Transfer")
        .use_underline(true)
        .css_classes(["suggested-action"])
        .build();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&transfer);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&page));

    let dialog = adw::Dialog::builder()
        .title(match direction {
            Direction::Upload => "Replace Files in the Bucket?",
            Direction::Download => "Replace Local Files?",
        })
        .content_width(580)
        .content_height(520)
        .child(&toolbar)
        .build();
    dialog.insert_action_group("set-all", Some(&set_all));
    dialog.set_default_widget(Some(&transfer));

    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            dialog.close();
        }
    });
    let on_done = RefCell::new(Some(on_done));
    transfer.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            if let Some(f) = on_done.borrow_mut().take() {
                f(actions.borrow().clone());
            }
            dialog.close();
        }
    });
    dialog.present(Some(parent));
}
