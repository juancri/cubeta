//! A file list with a small toolbar, used for both the local and the remote
//! side of the window.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

/// Called on a secondary click on a cell: the row's item, the clicked
/// widget and the click position in that widget.
type SecondaryClick = Rc<dyn Fn(&gtk::ListItem, &gtk::Widget, f64, f64)>;

/// A context menu action and which rows it applies to.
type ContextAction = (gio::SimpleAction, fn(&Entry) -> bool);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// The ".." row that goes to the parent folder.
    Parent,
    Bucket,
    Dir,
    File,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
    pub size: Option<u64>,
    /// Unix time in seconds.
    pub modified: Option<i64>,
}

impl Entry {
    fn parent() -> Self {
        Self {
            name: "..".into(),
            kind: EntryKind::Parent,
            size: None,
            modified: None,
        }
    }

    fn is_container(&self) -> bool {
        self.kind != EntryKind::File
    }

    fn icon(&self) -> gio::Icon {
        let name = match self.kind {
            EntryKind::Parent => "go-up-symbolic",
            EntryKind::Bucket => "folder-remote-symbolic",
            EntryKind::Dir => "folder-symbolic",
            EntryKind::File => {
                let (content_type, _) = gio::content_type_guess(Some(&self.name), None);
                return gio::content_type_get_symbolic_icon(&content_type);
            }
        };
        gio::ThemedIcon::new(name).upcast()
    }
}

pub struct FilePane {
    pub root: gtk::Box,
    pub heading: gtk::Label,
    pub path_label: gtk::Label,
    pub up_button: gtk::Button,
    pub refresh_button: gtk::Button,
    pub retry_button: gtk::Button,
    pub stack: gtk::Stack,
    error_page: adw::StatusPage,
    store: gio::ListStore,
    filtered: gtk::FilterListModel,
    selection: gtk::SingleSelection,
    search_bar: gtk::SearchBar,
    view: gtk::ColumnView,
    /// The row a context menu was opened on.
    context_entry: Rc<RefCell<Option<Entry>>>,
    context_menu: gio::Menu,
    /// The section new context actions go into.
    context_section: RefCell<gio::Menu>,
    context_actions: gio::SimpleActionGroup,
    context_filters: Rc<RefCell<Vec<ContextAction>>>,
}

impl FilePane {
    pub fn new(icon_name: &str, heading: &str) -> Self {
        let icon = gtk::Image::from_icon_name(icon_name);
        let heading = gtk::Label::builder()
            .label(heading)
            .css_classes(["heading"])
            .build();
        let path_label = gtk::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Start)
            .css_classes(["dim-label"])
            .build();
        let up_button = gtk::Button::builder()
            .icon_name("go-up-symbolic")
            .tooltip_text("Parent Folder")
            .css_classes(["flat"])
            .build();
        let refresh_button = gtk::Button::builder()
            .icon_name("view-refresh-symbolic")
            .tooltip_text("Reload")
            .css_classes(["flat"])
            .build();

        let bar = gtk::Box::builder()
            .spacing(6)
            .css_classes(["toolbar"])
            .build();
        bar.append(&icon);
        bar.append(&heading);
        bar.append(&path_label);
        bar.append(&up_button);
        bar.append(&refresh_button);

        let store = gio::ListStore::new::<glib::BoxedAnyObject>();

        // Typing filters the list by name.
        let query: Rc<RefCell<String>> = Rc::default();
        let filter = gtk::CustomFilter::new({
            let query = query.clone();
            move |object| {
                let query = query.borrow();
                if query.is_empty() {
                    return true;
                }
                let Some(object) = object.downcast_ref::<glib::BoxedAnyObject>() else {
                    return false;
                };
                let entry = object.borrow::<Entry>();
                entry.kind != EntryKind::Parent
                    && entry.name.to_lowercase().contains(query.as_str())
            }
        });
        let filtered = gtk::FilterListModel::new(Some(store.clone()), Some(filter.clone()));
        let selection = gtk::SingleSelection::builder()
            .model(&filtered)
            .autoselect(false)
            .build();
        let view = gtk::ColumnView::builder()
            .model(&selection)
            .css_classes(["data-table", "file-list"])
            .build();

        // Context menu, filled in by add_context_action().
        let context_entry = Rc::new(RefCell::new(None));
        let context_menu = gio::Menu::new();
        let context_actions = gio::SimpleActionGroup::new();
        view.insert_action_group("pane", Some(&context_actions));
        let context_filters: Rc<RefCell<Vec<ContextAction>>> = Rc::default();
        let popover = gtk::PopoverMenu::builder()
            .menu_model(&context_menu)
            .has_arrow(false)
            .halign(gtk::Align::Start)
            .build();
        popover.set_parent(&view);
        let on_secondary: SecondaryClick = Rc::new({
            let view = view.clone();
            let selection = selection.clone();
            let context_entry = context_entry.clone();
            let context_filters = context_filters.clone();
            move |list_item, widget, x, y| {
                let Some(entry) = entry_of(list_item) else {
                    return;
                };
                if entry.kind == EntryKind::Parent {
                    return;
                }
                // Grey out what does not apply to this row; no menu at all if
                // nothing does.
                let mut any = false;
                for (action, applies) in context_filters.borrow().iter() {
                    let enabled = applies(&entry);
                    action.set_enabled(enabled);
                    any |= enabled;
                }
                if !any {
                    return;
                }
                let Some(point) =
                    widget.compute_point(&view, &gtk::graphene::Point::new(x as f32, y as f32))
                else {
                    return;
                };
                selection.select_item(list_item.position(), true);
                *context_entry.borrow_mut() = Some(entry);
                popover.set_pointing_to(Some(&gdk::Rectangle::new(
                    point.x() as i32,
                    point.y() as i32,
                    1,
                    1,
                )));
                popover.popup();
            }
        });

        view.append_column(&name_column(on_secondary.clone()));
        view.append_column(&text_column("Size", 100, on_secondary.clone(), |e| match (
            e.kind == EntryKind::File,
            e.size,
        ) {
            (true, Some(size)) => glib::format_size(size).to_string(),
            _ => String::new(),
        }));
        view.append_column(&text_column("Modified", 150, on_secondary, |e| {
            e.modified
                .and_then(|secs| glib::DateTime::from_unix_local(secs).ok())
                .and_then(|date| date.format("%Y-%m-%d %H:%M").ok())
                .map(|s| s.to_string())
                .unwrap_or_default()
        }));

        let scrolled = gtk::ScrolledWindow::builder()
            .child(&view)
            .vexpand(true)
            .build();

        let spinner = adw::Spinner::builder()
            .width_request(32)
            .height_request(32)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .build();

        let retry_button = gtk::Button::builder()
            .label("_Retry")
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        let error_page = adw::StatusPage::builder()
            .icon_name("dialog-warning-symbolic")
            .child(&retry_button)
            .css_classes(["compact"])
            .build();

        let stack = gtk::Stack::builder()
            .vexpand(true)
            .transition_type(gtk::StackTransitionType::Crossfade)
            .build();
        stack.add_named(&scrolled, Some("list"));
        stack.add_named(&spinner, Some("loading"));
        stack.add_named(&error_page, Some("error"));
        stack.add_named(
            &adw::StatusPage::builder()
                .icon_name("edit-find-symbolic")
                .title("No Results")
                .css_classes(["compact"])
                .build(),
            Some("no-results"),
        );

        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        let search_entry = gtk::SearchEntry::builder()
            .placeholder_text("Filter")
            .hexpand(true)
            .build();
        let search_bar = gtk::SearchBar::builder().child(&search_entry).build();
        search_bar.connect_entry(&search_entry);
        search_bar.set_key_capture_widget(Some(&root));

        root.append(&bar);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        root.append(&search_bar);
        root.append(&stack);

        search_entry.connect_search_changed({
            let stack = stack.clone();
            let filtered = filtered.clone();
            let selection = selection.clone();
            move |entry| {
                *query.borrow_mut() = entry.text().trim().to_lowercase();
                filter.changed(gtk::FilterChange::Different);
                show_list_or_no_results(&stack, &filtered, !query.borrow().is_empty());
                // Select the first match so Enter and Delete act on it.
                if filtered.n_items() > 0 {
                    selection.set_selected(0);
                }
            }
        });
        // Enter opens or transfers the selected match, like a double click.
        search_entry.connect_activate({
            let view = view.clone();
            let selection = selection.clone();
            move |_| {
                let position = selection.selected();
                if position != gtk::INVALID_LIST_POSITION {
                    view.emit_by_name::<()>("activate", &[&position]);
                }
            }
        });
        // Down moves from the filter to the list.
        let down = gtk::EventControllerKey::new();
        down.connect_key_pressed({
            let view = view.clone();
            move |_, key, _, _| {
                if key == gdk::Key::Down {
                    view.grab_focus();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        });
        search_entry.add_controller(down);
        // Escape or closing the bar clears the filter.
        search_bar.connect_search_mode_enabled_notify({
            let view = view.clone();
            move |bar| {
                if !bar.is_search_mode() {
                    search_entry.set_text("");
                    view.grab_focus();
                }
            }
        });

        Self {
            root,
            heading,
            path_label,
            up_button,
            refresh_button,
            retry_button,
            stack,
            error_page,
            store,
            filtered,
            selection,
            search_bar,
            view,
            context_entry,
            context_section: RefCell::new(gio::Menu::new()),
            context_menu,
            context_actions,
            context_filters,
        }
    }

    /// Adds an item to the right-click menu of the rows.
    /// `applies` says which rows it is enabled for.
    pub fn add_context_action(
        &self,
        name: &str,
        label: &str,
        applies: fn(&Entry) -> bool,
        f: impl Fn(Entry) + 'static,
    ) {
        let action = gio::SimpleAction::new(name, None);
        let context_entry = self.context_entry.clone();
        action.connect_activate(move |_, _| {
            if let Some(entry) = context_entry.borrow_mut().take() {
                f(entry);
            }
        });
        self.context_actions.add_action(&action);
        self.context_filters.borrow_mut().push((action, applies));
        let section = self.context_section.borrow();
        if section.n_items() == 0 {
            self.context_menu.append_section(None, &*section);
        }
        section.append(Some(label), Some(&format!("pane.{name}")));
    }

    /// Starts a new group in the context menu, shown after a separator.
    pub fn add_context_section(&self) {
        *self.context_section.borrow_mut() = gio::Menu::new();
    }

    /// Moves the keyboard focus to the list, selecting the first row if
    /// nothing is selected so there is always a row to act on.
    pub fn focus_list(&self) {
        if self.selection.selected() == gtk::INVALID_LIST_POSITION && self.selection.n_items() > 0 {
            self.selection.set_selected(0);
        }
        let position = self.selection.selected();
        if position != gtk::INVALID_LIST_POSITION {
            // Makes the selected row the focus row; grab_focus() then moves
            // the keyboard focus there.
            self.view
                .scroll_to(position, None, gtk::ListScrollFlags::FOCUS, None);
        }
        self.view.grab_focus();
    }

    /// Whether `widget` is this pane or inside it.
    pub fn contains(&self, widget: &gtk::Widget) -> bool {
        widget == self.root.upcast_ref::<gtk::Widget>() || widget.is_ancestor(&self.root)
    }

    /// Calls `f` with the selected row when Delete is pressed.
    pub fn connect_delete_key(&self, f: impl Fn(Entry) + 'static) {
        let controller = gtk::EventControllerKey::new();
        let selection = self.selection.clone();
        controller.connect_key_pressed(move |_, key, _, _| {
            if key != gdk::Key::Delete && key != gdk::Key::KP_Delete {
                return glib::Propagation::Proceed;
            }
            let Some(entry) = selection
                .selected_item()
                .and_downcast::<glib::BoxedAnyObject>()
                .map(|object| object.borrow::<Entry>().clone())
                .filter(|entry| entry.kind != EntryKind::Parent)
            else {
                return glib::Propagation::Proceed;
            };
            f(entry);
            glib::Propagation::Stop
        });
        self.view.add_controller(controller);
    }

    /// Shows `entries` sorted folders first, with a ".." row on top when
    /// `has_parent` is true. `reset_scroll` goes back to the top and clears
    /// the filter, as when opening another folder.
    pub fn set_entries(&self, mut entries: Vec<Entry>, has_parent: bool, reset_scroll: bool) {
        entries.sort_by(|a, b| {
            b.is_container()
                .cmp(&a.is_container())
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        if has_parent {
            entries.insert(0, Entry::parent());
        }
        let objects: Vec<glib::BoxedAnyObject> =
            entries.into_iter().map(glib::BoxedAnyObject::new).collect();
        // Replacing the rows drops the focused one: remember whether the list
        // had the keyboard focus and where, to put it back.
        let had_focus = self
            .view
            .state_flags()
            .contains(gtk::StateFlags::FOCUS_WITHIN);
        let previous = self.selection.selected();
        if reset_scroll {
            self.search_bar.set_search_mode(false);
        }
        self.store.remove_all();
        self.store.extend_from_slice(&objects);
        self.stack.set_visible_child_name("list");
        let filtering = self.search_bar.is_search_mode();
        show_list_or_no_results(&self.stack, &self.filtered, filtering);
        if reset_scroll && !objects.is_empty() {
            self.view
                .scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
        }
        if had_focus {
            let count = self.selection.n_items();
            if count > 0 {
                let position = if reset_scroll || previous == gtk::INVALID_LIST_POSITION {
                    0
                } else {
                    previous.min(count - 1)
                };
                self.selection.set_selected(position);
            }
            self.focus_list();
        }
    }

    pub fn show_loading(&self) {
        self.stack.set_visible_child_name("loading");
    }

    pub fn show_error(&self, title: &str, message: &str) {
        self.error_page.set_title(title);
        self.error_page
            .set_description(Some(&glib::markup_escape_text(message)));
        self.stack.set_visible_child_name("error");
    }

    pub fn contains_file(&self, name: &str) -> bool {
        self.store
            .iter::<glib::BoxedAnyObject>()
            .flatten()
            .any(|obj| {
                let entry = obj.borrow::<Entry>();
                entry.kind == EntryKind::File && entry.name == name
            })
    }

    /// Calls `f` when a row is activated (double click or Enter).
    pub fn connect_activate(&self, f: impl Fn(Entry) + 'static) {
        self.view.connect_activate(move |view, position| {
            let Some(object) = view
                .model()
                .and_then(|model| model.item(position))
                .and_downcast::<glib::BoxedAnyObject>()
            else {
                return;
            };
            let entry = object.borrow::<Entry>().clone();
            f(entry);
        });
    }
}

/// Switches between the list and "No Results" while a filter is active.
fn show_list_or_no_results(stack: &gtk::Stack, filtered: &gtk::FilterListModel, filtering: bool) {
    if !matches!(
        stack.visible_child_name().as_deref(),
        Some("list" | "no-results")
    ) {
        return;
    }
    let empty = filtering && filtered.n_items() == 0;
    stack.set_visible_child_name(if empty { "no-results" } else { "list" });
}

fn entry_of(list_item: &gtk::ListItem) -> Option<Entry> {
    list_item
        .item()
        .and_downcast::<glib::BoxedAnyObject>()
        .map(|object| object.borrow::<Entry>().clone())
}

fn add_secondary_click(
    widget: &gtk::Widget,
    list_item: &gtk::ListItem,
    on_secondary: &SecondaryClick,
) {
    let gesture = gtk::GestureClick::builder()
        .button(gdk::BUTTON_SECONDARY)
        .build();
    let list_item = list_item.downgrade();
    let on_secondary = on_secondary.clone();
    gesture.connect_pressed(move |gesture, _, x, y| {
        if let Some(list_item) = list_item.upgrade() {
            gesture.set_state(gtk::EventSequenceState::Claimed);
            on_secondary(&list_item, &gesture.widget().unwrap(), x, y);
        }
    });
    widget.add_controller(gesture);
}

fn name_column(on_secondary: SecondaryClick) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, object| {
        let list_item = object.downcast_ref::<gtk::ListItem>().unwrap();
        let row = gtk::Box::builder().spacing(9).build();
        row.append(&gtk::Image::new());
        row.append(
            &gtk::Label::builder()
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .build(),
        );
        add_secondary_click(row.upcast_ref(), list_item, &on_secondary);
        list_item.set_child(Some(&row));
    });
    factory.connect_bind(|_, object| {
        let list_item = object.downcast_ref::<gtk::ListItem>().unwrap();
        let Some(entry) = entry_of(list_item) else {
            return;
        };
        let row = list_item.child().and_downcast::<gtk::Box>().unwrap();
        let image = row.first_child().and_downcast::<gtk::Image>().unwrap();
        let label = image.next_sibling().and_downcast::<gtk::Label>().unwrap();
        image.set_from_gicon(&entry.icon());
        label.set_label(&entry.name);
    });
    gtk::ColumnViewColumn::builder()
        .title("Name")
        .factory(&factory)
        .expand(true)
        .resizable(true)
        .build()
}

fn text_column(
    title: &str,
    width: i32,
    on_secondary: SecondaryClick,
    text: fn(&Entry) -> String,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, object| {
        let list_item = object.downcast_ref::<gtk::ListItem>().unwrap();
        let label = gtk::Label::builder()
            .xalign(1.0)
            .css_classes(["dim-label", "numeric"])
            .build();
        add_secondary_click(label.upcast_ref(), list_item, &on_secondary);
        list_item.set_child(Some(&label));
    });
    factory.connect_bind(move |_, object| {
        let list_item = object.downcast_ref::<gtk::ListItem>().unwrap();
        let Some(entry) = entry_of(list_item) else {
            return;
        };
        let label = list_item.child().and_downcast::<gtk::Label>().unwrap();
        label.set_label(&text(&entry));
    });
    gtk::ColumnViewColumn::builder()
        .title(title)
        .factory(&factory)
        .fixed_width(width)
        .resizable(true)
        .build()
}
