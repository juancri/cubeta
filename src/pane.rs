//! A file list with its toolbar, used for both the local and the remote side
//! of the window: sortable columns that can be shown or hidden, multiple
//! selection, an editable location with history, a filter and a summary line.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};

/// Called on a secondary click on a cell: the row's item, the clicked
/// widget and the click position in that widget.
type SecondaryClick = Rc<dyn Fn(&gtk::ListItem, &gtk::Widget, f64, f64)>;

/// A context menu action and which selections it applies to.
type ContextAction = (gio::SimpleAction, fn(&[Entry]) -> bool);

type Handler<T> = Rc<RefCell<Option<Box<dyn Fn(T)>>>>;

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
    /// Local files: Unix mode, owner and group.
    pub mode: Option<u32>,
    pub owner: Option<String>,
    pub group: Option<String>,
    /// Remote objects.
    pub storage_class: Option<String>,
    pub etag: Option<String>,
}

impl Entry {
    pub fn new(name: &str, kind: EntryKind) -> Self {
        Self {
            name: name.to_string(),
            kind,
            size: None,
            modified: None,
            mode: None,
            owner: None,
            group: None,
            storage_class: None,
            etag: None,
        }
    }

    pub fn is_file(&self) -> bool {
        self.kind == EntryKind::File
    }

    /// A file or a folder: something that can be transferred, renamed or
    /// deleted.
    pub fn is_item(&self) -> bool {
        matches!(self.kind, EntryKind::File | EntryKind::Dir)
    }

    fn content_type(&self) -> glib::GString {
        gio::content_type_guess(Some(&self.name), None).0
    }

    fn icon(&self) -> gio::Icon {
        let name = match self.kind {
            EntryKind::Parent => "go-up-symbolic",
            EntryKind::Bucket => "cubeta-bucket-symbolic",
            EntryKind::Dir => "folder-symbolic",
            EntryKind::File => return gio::content_type_get_symbolic_icon(&self.content_type()),
        };
        gio::ThemedIcon::new(name).upcast()
    }

    fn type_description(&self) -> String {
        match self.kind {
            EntryKind::Parent => String::new(),
            EntryKind::Bucket => "Bucket".into(),
            EntryKind::Dir => "Folder".into(),
            EntryKind::File => gio::content_type_get_description(&self.content_type()).to_string(),
        }
    }
}

/// A column of the file list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Column {
    Name,
    Size,
    Modified,
    Type,
    Permissions,
    Owner,
    Group,
    StorageClass,
    ETag,
}

impl Column {
    pub fn id(self) -> &'static str {
        match self {
            Column::Name => "name",
            Column::Size => "size",
            Column::Modified => "modified",
            Column::Type => "type",
            Column::Permissions => "permissions",
            Column::Owner => "owner",
            Column::Group => "group",
            Column::StorageClass => "storage-class",
            Column::ETag => "etag",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Column::Name => "Name",
            Column::Size => "Size",
            Column::Modified => "Modified",
            Column::Type => "Type",
            Column::Permissions => "Permissions",
            Column::Owner => "Owner",
            Column::Group => "Group",
            Column::StorageClass => "Storage Class",
            Column::ETag => "ETag",
        }
    }

    fn width(self) -> i32 {
        match self {
            Column::Name => -1,
            Column::Size => 95,
            Column::Modified => 165,
            Column::Type => 150,
            Column::Permissions => 105,
            Column::Owner | Column::Group => 90,
            Column::StorageClass => 130,
            Column::ETag => 260,
        }
    }

    fn text(self, entry: &Entry) -> String {
        match self {
            Column::Name => entry.name.clone(),
            Column::Size => match (entry.is_file(), entry.size) {
                (true, Some(size)) => glib::format_size(size).to_string(),
                _ => String::new(),
            },
            Column::Modified => entry
                .modified
                .and_then(|secs| glib::DateTime::from_unix_local(secs).ok())
                .and_then(|date| date.format("%Y-%m-%d %H:%M").ok())
                .map(|s| s.to_string())
                .unwrap_or_default(),
            Column::Type => entry.type_description(),
            Column::Permissions => entry.mode.map(format_mode).unwrap_or_default(),
            Column::Owner => entry.owner.clone().unwrap_or_default(),
            Column::Group => entry.group.clone().unwrap_or_default(),
            Column::StorageClass => entry.storage_class.clone().unwrap_or_default(),
            Column::ETag => entry.etag.clone().unwrap_or_default(),
        }
    }

    fn compare(self, a: &Entry, b: &Entry) -> Ordering {
        let by_name = || natural_cmp(&a.name, &b.name);
        match self {
            Column::Name => by_name(),
            Column::Size => a.size.cmp(&b.size).then_with(by_name),
            Column::Modified => a.modified.cmp(&b.modified).then_with(by_name),
            Column::Permissions => a.mode.cmp(&b.mode).then_with(by_name),
            _ => self
                .text(a)
                .to_lowercase()
                .cmp(&self.text(b).to_lowercase())
                .then_with(by_name),
        }
    }
}

/// "drwxr-xr-x", as `ls -l` shows it.
fn format_mode(mode: u32) -> String {
    let kind = match mode & 0o170000 {
        0o040000 => 'd',
        0o120000 => 'l',
        _ => '-',
    };
    let mut text = String::from(kind);
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 7;
        text.push(if bits & 4 != 0 { 'r' } else { '-' });
        text.push(if bits & 2 != 0 { 'w' } else { '-' });
        text.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    text
}

/// Case-insensitive comparison that orders "file2" before "file10".
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |chars: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut digits = String::new();
                    while let Some(c) = chars.peek().copied().filter(char::is_ascii_digit) {
                        digits.push(c);
                        chars.next();
                    }
                    digits
                };
                let (x, y) = (take(&mut a), take(&mut b));
                let (xt, yt) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
                let order = xt.len().cmp(&yt.len()).then_with(|| xt.cmp(yt));
                if order != Ordering::Equal {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                a.next();
                b.next();
            }
        }
    }
}

fn entry_of_object(object: &glib::Object) -> std::cell::Ref<'_, Entry> {
    object
        .downcast_ref::<glib::BoxedAnyObject>()
        .expect("rows hold entries")
        .borrow::<Entry>()
}

/// ".." first, then folders, then files, whatever the column sort.
fn rank(entry: &Entry) -> u8 {
    match entry.kind {
        EntryKind::Parent => 0,
        EntryKind::Bucket | EntryKind::Dir => 1,
        EntryKind::File => 2,
    }
}

pub struct FilePane {
    pub root: gtk::Box,
    pub heading: gtk::Label,
    pub up_button: gtk::Button,
    pub refresh_button: gtk::Button,
    pub new_folder_button: gtk::Button,
    pub retry_button: gtk::Button,
    pub stack: gtk::Stack,
    error_page: adw::StatusPage,
    store: gio::ListStore,
    filtered: gtk::FilterListModel,
    selection: gtk::MultiSelection,
    info_label: gtk::Label,
    /// The list had the keyboard focus when the spinner replaced it.
    refocus: std::cell::Cell<bool>,
    /// The row to select when the next folder is shown, such as the
    /// folder just left by going up.
    reveal: RefCell<Option<String>>,
    search_bar: gtk::SearchBar,
    view: gtk::ColumnView,
    path_stack: gtk::Stack,
    path_label: gtk::Label,
    path_entry: gtk::Entry,
    /// The location as typed in the location entry.
    location: Rc<RefCell<String>>,
    history_menu: gio::Menu,
    history_button: gtk::MenuButton,
    actions: gio::SimpleActionGroup,
    /// The rows a context menu was opened on.
    context_entries: Rc<RefCell<Vec<Entry>>>,
    context_menu: gio::Menu,
    /// The section new context actions go into.
    context_section: RefCell<gio::Menu>,
    context_filters: Rc<RefCell<Vec<ContextAction>>>,
    on_location: Handler<String>,
    on_columns_changed: Handler<Vec<String>>,
}

impl FilePane {
    /// `columns` are the columns this side offers; `visible` the ids of
    /// those shown (`default_visible` when empty).
    pub fn new(
        icon_name: &str,
        heading: &str,
        columns: &[Column],
        default_visible: &[Column],
        visible: &[String],
    ) -> Self {
        let on_location: Handler<String> = Rc::default();
        let on_columns_changed: Handler<Vec<String>> = Rc::default();
        let actions = gio::SimpleActionGroup::new();

        // Toolbar: heading, location (a label that turns into an entry),
        // recent locations and folder buttons.
        let icon = gtk::Image::from_icon_name(icon_name);
        let heading = gtk::Label::builder()
            .label(heading)
            .css_classes(["heading"])
            .build();
        let path_label = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Start)
            .css_classes(["dim-label"])
            .build();
        let path_button = gtk::Button::builder()
            .child(&path_label)
            .tooltip_text("Edit Location (Ctrl+L)")
            .css_classes(["flat"])
            .build();
        let path_entry = gtk::Entry::builder()
            .input_purpose(gtk::InputPurpose::Url)
            .build();
        let path_stack = gtk::Stack::builder()
            .hexpand(true)
            .hhomogeneous(false)
            .build();
        path_stack.add_named(&path_button, Some("label"));
        path_stack.add_named(&path_entry, Some("entry"));

        let history_menu = gio::Menu::new();
        let history_button = gtk::MenuButton::builder()
            .icon_name("document-open-recent-symbolic")
            .tooltip_text("Recent Locations")
            .menu_model(&history_menu)
            .css_classes(["flat"])
            .sensitive(false)
            .build();
        let new_folder_button = gtk::Button::builder()
            .icon_name("folder-new-symbolic")
            .tooltip_text("New Folder (Ctrl+Shift+N)")
            .css_classes(["flat"])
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
        bar.append(&path_stack);
        bar.append(&history_button);
        bar.append(&new_folder_button);
        bar.append(&up_button);
        bar.append(&refresh_button);

        // Model: entries → filter → sort → selection.
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let query: Rc<RefCell<String>> = Rc::default();
        let filter = gtk::CustomFilter::new({
            let query = query.clone();
            move |object| {
                let query = query.borrow();
                if query.is_empty() {
                    return true;
                }
                let entry = entry_of_object(object);
                entry.kind != EntryKind::Parent
                    && entry.name.to_lowercase().contains(query.as_str())
            }
        });
        let filtered = gtk::FilterListModel::new(Some(store.clone()), Some(filter.clone()));
        let sorted = gtk::SortListModel::new(Some(filtered.clone()), None::<gtk::Sorter>);
        let selection = gtk::MultiSelection::new(Some(sorted.clone()));
        let view = gtk::ColumnView::builder()
            .model(&selection)
            .css_classes(["data-table", "file-list"])
            .build();

        // Context menu, filled in by add_context_action().
        let context_entries: Rc<RefCell<Vec<Entry>>> = Rc::default();
        let context_menu = gio::Menu::new();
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
            let context_entries = context_entries.clone();
            let context_filters = context_filters.clone();
            move |list_item, widget, x, y| {
                let position = list_item.position();
                // A right click on a row outside the selection selects it
                // alone, as in Files.
                if !selection.is_selected(position) {
                    selection.select_item(position, true);
                }
                let entries = selected_entries(&selection);
                if entries.is_empty() {
                    return;
                }
                // Grey out what does not apply; no menu if nothing does.
                let mut any = false;
                for (action, applies) in context_filters.borrow().iter() {
                    let enabled = applies(&entries);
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
                *context_entries.borrow_mut() = entries;
                popover.set_pointing_to(Some(&gdk::Rectangle::new(
                    point.x() as i32,
                    point.y() as i32,
                    1,
                    1,
                )));
                popover.popup();
            }
        });

        // Columns, with a header menu (right click on a header) to show or
        // hide them.
        let columns_menu = gio::Menu::new();
        let mut view_columns = Vec::new();
        for &column in columns {
            let view_column = make_column(column, on_secondary.clone());
            view_column.set_header_menu(Some(&columns_menu));
            let shown = column == Column::Name
                || if visible.is_empty() {
                    default_visible.contains(&column)
                } else {
                    visible.iter().any(|id| id == column.id())
                };
            view_column.set_visible(shown);
            view.append_column(&view_column);
            view_columns.push((column, view_column));
        }
        for (column, view_column) in &view_columns {
            if *column == Column::Name {
                continue;
            }
            let name = format!("column-{}", column.id());
            let action = gio::SimpleAction::new_stateful(
                &name,
                None,
                &view_column.is_visible().to_variant(),
            );
            let view_column = view_column.clone();
            let all = view_columns.clone();
            let on_columns_changed = on_columns_changed.clone();
            action.connect_activate(move |action, _| {
                let shown = !view_column.is_visible();
                view_column.set_visible(shown);
                action.set_state(&shown.to_variant());
                if let Some(f) = on_columns_changed.borrow().as_ref() {
                    f(all
                        .iter()
                        .filter(|(_, c)| c.is_visible())
                        .map(|(column, _)| column.id().to_string())
                        .collect());
                }
            });
            actions.add_action(&action);
            columns_menu.append(Some(column.title()), Some(&format!("pane.{name}")));
        }

        // Sorting: by the clicked column, but always ".." and folders first.
        let sorter = gtk::MultiSorter::new();
        sorter.append(gtk::CustomSorter::new(|a, b| {
            rank(&entry_of_object(a))
                .cmp(&rank(&entry_of_object(b)))
                .into()
        }));
        if let Some(column_sorter) = view.sorter() {
            sorter.append(column_sorter);
        }
        sorted.set_sorter(Some(&sorter));
        if let Some((_, name_column)) = view_columns.iter().find(|(c, _)| *c == Column::Name) {
            view.sort_by_column(Some(name_column), gtk::SortType::Ascending);
        }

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

        // Summary line: what the folder holds and what is selected.
        let info_label = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .margin_start(12)
            .margin_end(12)
            .margin_top(4)
            .margin_bottom(4)
            .css_classes(["caption", "dim-label"])
            .build();
        let update_info = {
            let selection = selection.clone();
            let info_label = info_label.clone();
            move || info_label.set_label(&summary(&selection))
        };
        selection.connect_items_changed({
            let update = update_info.clone();
            move |_, _, _, _| update()
        });
        selection.connect_selection_changed(move |_, _, _| update_info());

        let root = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .build();
        root.insert_action_group("pane", Some(&actions));
        let search_entry = gtk::SearchEntry::builder()
            .placeholder_text("Filter")
            .hexpand(true)
            .build();
        let search_bar = gtk::SearchBar::builder().child(&search_entry).build();
        search_bar.connect_entry(&search_entry);
        search_bar.set_key_capture_widget(Some(&scrolled));

        root.append(&bar);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        root.append(&search_bar);
        root.append(&stack);
        root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        root.append(&info_label);

        search_entry.connect_search_changed({
            let stack = stack.clone();
            let filtered = filtered.clone();
            let selection = selection.clone();
            move |entry| {
                *query.borrow_mut() = entry.text().trim().to_lowercase();
                filter.changed(gtk::FilterChange::Different);
                show_list_or_no_results(&stack, &filtered, !query.borrow().is_empty());
                // Select the first match so Enter and Delete act on it.
                if selection.n_items() > 0 {
                    selection.select_item(0, true);
                }
            }
        });
        // Enter opens or transfers the first selected match, like a double
        // click.
        search_entry.connect_activate({
            let view = view.clone();
            let selection = selection.clone();
            move |_| {
                if let Some(position) = first_selected(&selection) {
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

        // Location editing.
        let location: Rc<RefCell<String>> = Rc::default();
        let stop_editing = {
            let path_stack = path_stack.clone();
            move || path_stack.set_visible_child_name("label")
        };
        path_button.connect_clicked({
            let path_stack = path_stack.clone();
            let path_entry = path_entry.clone();
            let location = location.clone();
            move |_| start_editing(&path_stack, &path_entry, &location.borrow())
        });
        path_entry.connect_activate({
            let stop_editing = stop_editing.clone();
            let on_location = on_location.clone();
            let view = view.clone();
            move |entry| {
                let text = entry.text().to_string();
                stop_editing();
                view.grab_focus();
                if let Some(f) = on_location.borrow().as_ref() {
                    f(text);
                }
            }
        });
        let escape = gtk::EventControllerKey::new();
        escape.connect_key_pressed({
            let stop_editing = stop_editing.clone();
            let view = view.clone();
            move |_, key, _, _| {
                if key == gdk::Key::Escape {
                    stop_editing();
                    view.grab_focus();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        });
        path_entry.add_controller(escape);
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(move |_| stop_editing());
        path_entry.add_controller(focus);

        let go_to = gio::SimpleAction::new("go-to", Some(glib::VariantTy::STRING));
        go_to.connect_activate({
            let on_location = on_location.clone();
            move |_, parameter| {
                if let Some(location) = parameter.and_then(|p| p.str())
                    && let Some(f) = on_location.borrow().as_ref()
                {
                    f(location.to_string());
                }
            }
        });
        actions.add_action(&go_to);

        Self {
            root,
            heading,
            up_button,
            refresh_button,
            new_folder_button,
            retry_button,
            stack,
            error_page,
            store,
            filtered,
            selection,
            info_label,
            refocus: std::cell::Cell::new(false),
            reveal: RefCell::new(None),
            search_bar,
            view,
            path_stack,
            path_label,
            path_entry,
            location,
            history_menu,
            history_button,
            actions,
            context_entries,
            context_section: RefCell::new(gio::Menu::new()),
            context_menu,
            context_filters,
            on_location,
            on_columns_changed,
        }
    }

    /// Shows `display` as the location and offers `full` when editing it.
    pub fn set_location(&self, display: &str, full: &str) {
        self.path_label.set_label(display);
        self.path_label.set_tooltip_text(Some(full));
        *self.location.borrow_mut() = full.to_string();
    }

    /// Turns the location into an entry to type a path (Ctrl+L).
    pub fn edit_location(&self) {
        start_editing(&self.path_stack, &self.path_entry, &self.location.borrow());
    }

    /// Called with what the person typed in the location entry or picked
    /// from the recent locations.
    pub fn connect_location(&self, f: impl Fn(String) + 'static) {
        *self.on_location.borrow_mut() = Some(Box::new(f));
    }

    pub fn set_history(&self, locations: &[String]) {
        self.history_menu.remove_all();
        for location in locations {
            let item = gio::MenuItem::new(Some(&location.replace('_', "__")), None);
            item.set_action_and_target_value(Some("pane.go-to"), Some(&location.to_variant()));
            self.history_menu.append_item(&item);
        }
        self.history_button.set_sensitive(!locations.is_empty());
    }

    /// Called with the ids of the visible columns when they change.
    pub fn connect_columns_changed(&self, f: impl Fn(Vec<String>) + 'static) {
        *self.on_columns_changed.borrow_mut() = Some(Box::new(f));
    }

    /// Adds an item to the right-click menu of the rows. `applies` says for
    /// which selections it is enabled; `f` gets the selected rows.
    pub fn add_context_action(
        &self,
        name: &str,
        label: &str,
        applies: fn(&[Entry]) -> bool,
        f: impl Fn(Vec<Entry>) + 'static,
    ) {
        let action = gio::SimpleAction::new(name, None);
        let context_entries = self.context_entries.clone();
        action.connect_activate(move |_, _| {
            let entries = std::mem::take(&mut *context_entries.borrow_mut());
            if !entries.is_empty() {
                f(entries);
            }
        });
        self.actions.add_action(&action);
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

    /// The selected rows, without "..".
    pub fn selected_entries(&self) -> Vec<Entry> {
        selected_entries(&self.selection)
    }

    /// Calls `f` when the selection or the rows change.
    pub fn connect_selection_changed(&self, f: impl Fn() + 'static) {
        let f = Rc::new(f);
        let g = f.clone();
        self.selection.connect_selection_changed(move |_, _, _| f());
        self.selection.connect_items_changed(move |_, _, _, _| g());
    }

    /// The row with this name, if the folder on screen has one.
    pub fn entry_named(&self, name: &str) -> Option<Entry> {
        self.store
            .iter::<glib::BoxedAnyObject>()
            .flatten()
            .map(|object| object.borrow::<Entry>().clone())
            .find(|entry| entry.name == name && entry.kind != EntryKind::Parent)
    }

    /// Selects the row named `name`, if there is one, when the next folder
    /// is shown, and gives it the focus if the list has it.
    pub fn reveal_next(&self, name: Option<String>) {
        *self.reveal.borrow_mut() = name;
    }

    /// The name of the first selected row, the one the keyboard is on.
    pub fn current_name(&self) -> Option<String> {
        let position = first_selected(&self.selection)?;
        let object = self.selection.item(position)?;
        let entry = entry_of_object(&object);
        (entry.kind != EntryKind::Parent).then(|| entry.name.clone())
    }

    /// Moves the keyboard focus to the list, selecting the first row if
    /// nothing is selected so there is always a row to act on.
    pub fn focus_list(&self) {
        if first_selected(&self.selection).is_none() && self.selection.n_items() > 0 {
            self.selection.select_item(0, true);
        }
        if let Some(position) = first_selected(&self.selection) {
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

    /// Calls `f` with the selected rows when one of `keys` is pressed in the
    /// list.
    pub fn connect_key(&self, keys: &'static [gdk::Key], f: impl Fn(Vec<Entry>) + 'static) {
        let controller = gtk::EventControllerKey::new();
        let selection = self.selection.clone();
        controller.connect_key_pressed(move |_, key, _, _| {
            if !keys.contains(&key) {
                return glib::Propagation::Proceed;
            }
            let entries = selected_entries(&selection);
            if entries.is_empty() {
                return glib::Propagation::Proceed;
            }
            f(entries);
            glib::Propagation::Stop
        });
        self.view.add_controller(controller);
    }

    /// Shows `entries`, with a ".." row on top when `has_parent` is true.
    /// `reset_scroll` goes back to the top and clears the filter, as when
    /// opening another folder.
    pub fn set_entries(&self, mut entries: Vec<Entry>, has_parent: bool, reset_scroll: bool) {
        if has_parent {
            entries.insert(0, Entry::new("..", EntryKind::Parent));
        }
        let objects: Vec<glib::BoxedAnyObject> =
            entries.into_iter().map(glib::BoxedAnyObject::new).collect();
        // Replacing the rows drops the focused one: remember whether the list
        // had the keyboard focus and what was selected, to put them back.
        let had_focus = self.has_focus() | self.refocus.replace(false);
        let reveal = self.reveal.take();
        let previous = first_selected(&self.selection);
        let previous_names: Vec<String> = if reset_scroll {
            Vec::new()
        } else {
            self.selected_entries()
                .into_iter()
                .map(|e| e.name)
                .collect()
        };
        if reset_scroll {
            self.search_bar.set_search_mode(false);
        }
        self.store.remove_all();
        self.store.extend_from_slice(&objects);
        // Empty to empty changes no rows, so update the summary here too.
        self.info_label.set_label(&summary(&self.selection));
        self.stack.set_visible_child_name("list");
        let filtering = self.search_bar.is_search_mode();
        show_list_or_no_results(&self.stack, &self.filtered, filtering);
        let revealed = reveal.and_then(|name| {
            (0..self.selection.n_items()).find(|&position| {
                self.selection.item(position).is_some_and(|object| {
                    let entry = entry_of_object(&object);
                    entry.name == name && entry.kind != EntryKind::Parent
                })
            })
        });
        if let Some(position) = revealed {
            self.selection.select_item(position, true);
            self.view
                .scroll_to(position, None, gtk::ListScrollFlags::NONE, None);
        } else if reset_scroll && !objects.is_empty() {
            self.view
                .scroll_to(0, None, gtk::ListScrollFlags::NONE, None);
        }

        // Keep the rows that are still there selected.
        let mut reselected = revealed.is_some();
        if !previous_names.is_empty() {
            for position in 0..self.selection.n_items() {
                let Some(object) = self.selection.item(position) else {
                    continue;
                };
                let found = previous_names.contains(&entry_of_object(&object).name);
                if found {
                    self.selection.select_item(position, !reselected);
                    reselected = true;
                }
            }
        }
        if had_focus {
            let count = self.selection.n_items();
            if !reselected && count > 0 {
                let position = match previous {
                    Some(previous) if !reset_scroll => previous.min(count - 1),
                    _ => 0,
                };
                self.selection.select_item(position, true);
            }
            self.focus_list();
        }
    }

    fn has_focus(&self) -> bool {
        self.view
            .state_flags()
            .contains(gtk::StateFlags::FOCUS_WITHIN)
    }

    pub fn show_loading(&self) {
        self.refocus.set(self.refocus.get() || self.has_focus());
        self.stack.set_visible_child_name("loading");
    }

    pub fn show_error(&self, title: &str, message: &str) {
        self.refocus.set(false);
        self.reveal.take();
        self.error_page.set_title(title);
        self.error_page
            .set_description(Some(&glib::markup_escape_text(message)));
        self.stack.set_visible_child_name("error");
    }

    /// Calls `f` when a row is activated (double click or Enter).
    pub fn connect_activate(&self, f: impl Fn(Entry) + 'static) {
        self.view.connect_activate(move |view, position| {
            let Some(object) = view.model().and_then(|model| model.item(position)) else {
                return;
            };
            let entry = entry_of_object(&object).clone();
            f(entry);
        });
    }
}

fn start_editing(path_stack: &gtk::Stack, path_entry: &gtk::Entry, location: &str) {
    path_entry.set_text(location);
    path_stack.set_visible_child_name("entry");
    path_entry.grab_focus();
    path_entry.set_position(-1);
}

fn first_selected(selection: &gtk::MultiSelection) -> Option<u32> {
    let selected = selection.selection();
    (!selected.is_empty()).then(|| selected.minimum())
}

fn selected_entries(selection: &gtk::MultiSelection) -> Vec<Entry> {
    (0..selection.n_items())
        .filter(|&position| selection.is_selected(position))
        .filter_map(|position| selection.item(position))
        .map(|object| entry_of_object(&object).clone())
        .filter(|entry| entry.kind != EntryKind::Parent)
        .collect()
}

/// "3 folders, 12 files (1.2 GB) · 2 selected (34 MB)".
fn summary(selection: &gtk::MultiSelection) -> String {
    let (mut buckets, mut folders, mut files, mut size) = (0u32, 0u32, 0u32, 0u64);
    let (mut selected, mut selected_size) = (0u32, 0u64);
    for position in 0..selection.n_items() {
        let Some(object) = selection.item(position) else {
            continue;
        };
        let entry = entry_of_object(&object);
        let entry_size = if entry.is_file() {
            entry.size.unwrap_or(0)
        } else {
            0
        };
        match entry.kind {
            EntryKind::Parent => continue,
            EntryKind::File => {
                files += 1;
                size += entry_size;
            }
            EntryKind::Dir => folders += 1,
            EntryKind::Bucket => buckets += 1,
        }
        if selection.is_selected(position) {
            selected += 1;
            selected_size += entry_size;
        }
    }
    if buckets + folders + files == 0 {
        return "Empty folder".to_string();
    }
    let plural = |n: u32, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut parts = Vec::new();
    if buckets > 0 {
        parts.push(plural(buckets, "bucket", "buckets"));
    }
    if folders > 0 {
        parts.push(plural(folders, "folder", "folders"));
    }
    if files > 0 {
        parts.push(plural(files, "file", "files"));
    }
    let mut text = parts.join(", ");
    if files > 0 {
        text.push_str(&format!(" ({})", glib::format_size(size)));
    }
    if selected > 0 {
        text.push_str(&format!(" · {selected} selected"));
        if selected_size > 0 {
            text.push_str(&format!(" ({})", glib::format_size(selected_size)));
        }
    }
    text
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
        .map(|object| entry_of_object(&object).clone())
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

fn make_column(column: Column, on_secondary: SecondaryClick) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, object| {
        let list_item = object.downcast_ref::<gtk::ListItem>().unwrap();
        let label = gtk::Label::builder()
            .xalign(if column == Column::Size { 1.0 } else { 0.0 })
            .ellipsize(if column == Column::Name {
                gtk::pango::EllipsizeMode::Middle
            } else {
                gtk::pango::EllipsizeMode::End
            })
            .build();
        let child: gtk::Widget = if column == Column::Name {
            let row = gtk::Box::builder().spacing(9).build();
            row.append(&gtk::Image::new());
            row.append(&label);
            row.upcast()
        } else {
            label.add_css_class("dim-label");
            if matches!(
                column,
                Column::Size | Column::Modified | Column::Permissions | Column::ETag
            ) {
                label.add_css_class("numeric");
            }
            label.upcast()
        };
        add_secondary_click(&child, list_item, &on_secondary);
        list_item.set_child(Some(&child));
    });
    factory.connect_bind(move |_, object| {
        let list_item = object.downcast_ref::<gtk::ListItem>().unwrap();
        let Some(entry) = entry_of(list_item) else {
            return;
        };
        let child = list_item.child().unwrap();
        let label = if column == Column::Name {
            let image = child.first_child().and_downcast::<gtk::Image>().unwrap();
            image.set_from_gicon(&entry.icon());
            image.next_sibling().and_downcast::<gtk::Label>().unwrap()
        } else {
            child.downcast::<gtk::Label>().unwrap()
        };
        label.set_label(&column.text(&entry));
    });

    let sorter = gtk::CustomSorter::new(move |a, b| {
        column
            .compare(&entry_of_object(a), &entry_of_object(b))
            .into()
    });
    let view_column = gtk::ColumnViewColumn::builder()
        .title(column.title())
        .factory(&factory)
        .sorter(&sorter)
        .resizable(true)
        .build();
    if column == Column::Name {
        // Wide enough for most names; grows with the pane, and the list
        // scrolls sideways when the pane is narrow.
        view_column.set_fixed_width(220);
        view_column.set_expand(true);
    } else {
        view_column.set_fixed_width(column.width());
    }
    view_column
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut names = vec!["file10", "File2", "file1", "a", "file02b"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["a", "file1", "File2", "file02b", "file10"]);
    }

    #[test]
    fn mode_text() {
        assert_eq!(format_mode(0o040755), "drwxr-xr-x");
        assert_eq!(format_mode(0o100644), "-rw-r--r--");
    }
}
