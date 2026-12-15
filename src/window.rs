//! The main window: local files on the left, the S3 connection on the right,
//! arrows between them and the transfer queue below. Double-clicking a file
//! or using the arrows copies the selection to the folder open on the other
//! side.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use aws_sdk_s3::Client;
use gtk::{gio, glib};

use crate::config::{self, Config, Connection};
use crate::conflicts::{self, Action, Conflict, Direction};
use crate::connections;
use crate::pane::{Column, Entry, EntryKind, FilePane};
use crate::queue::{JobSpec, Operation, Target, TransferQueue};
use crate::{plan, s3, upload_options, wizard};

const LOCAL_COLUMNS: &[Column] = &[
    Column::Name,
    Column::Size,
    Column::Modified,
    Column::Type,
    Column::Permissions,
    Column::Owner,
    Column::Group,
];
const LOCAL_DEFAULT: &[Column] = &[
    Column::Name,
    Column::Size,
    Column::Modified,
    Column::Permissions,
    Column::Owner,
    Column::Group,
];
const REMOTE_COLUMNS: &[Column] = &[
    Column::Name,
    Column::Size,
    Column::Modified,
    Column::Type,
    Column::StorageClass,
    Column::ETag,
];
const REMOTE_DEFAULT: &[Column] = &[
    Column::Name,
    Column::Size,
    Column::Modified,
    Column::Type,
    Column::StorageClass,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Local,
    Remote,
}

#[derive(Default)]
struct Remote {
    conn: Option<Connection>,
    client: Option<Client>,
    bucket_clients: HashMap<String, Client>,
    bucket: Option<String>,
    prefix: String,
    /// Where Back goes: the bucket and prefix shown before, newest last.
    /// Each with the row that was selected there, to select it again.
    back: Vec<(Option<String>, String, Option<String>)>,
    /// Bumped on every navigation so late answers are ignored.
    generation: u64,
}

impl Remote {
    fn has_parent(&self) -> bool {
        let fixed_bucket = self.conn.as_ref().is_some_and(|c| c.bucket.is_some());
        !self.prefix.is_empty() || (self.bucket.is_some() && !fixed_bucket)
    }

    fn client_for_bucket(&self) -> Option<(String, Client)> {
        let bucket = self.bucket.clone()?;
        let client = self
            .bucket_clients
            .get(&bucket)
            .cloned()
            .or_else(|| self.client.clone())?;
        Some((bucket, client))
    }
}

/// Where the remote side is: connection id, bucket, prefix and the client
/// for that bucket.
#[derive(Clone)]
struct Location {
    connection: String,
    bucket: String,
    prefix: String,
    client: Client,
}

pub struct Window {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    title: adw::WindowTitle,
    local: FilePane,
    remote: FilePane,
    upload_button: gtk::Button,
    download_button: gtk::Button,
    local_dir: RefCell<PathBuf>,
    /// Where Back goes on the local side, newest last.
    /// Each with the row that was selected there, to select it again.
    local_back: RefCell<Vec<(PathBuf, Option<String>)>>,
    show_hidden: Cell<bool>,
    state: RefCell<Remote>,
    config: RefCell<Config>,
    connections_menu: gio::Menu,
    open_action: gio::SimpleAction,
    queue: Rc<TransferQueue>,
    /// The last options used with "Upload With Options", offered again.
    upload_options: RefCell<s3::UploadOptions>,
    /// The side that last had the keyboard focus.
    active: Cell<Side>,
    /// A background reload of each side is already scheduled.
    local_refresh_pending: Cell<bool>,
    remote_refresh_pending: Cell<bool>,
    /// Counts background work outside the queue, such as listing folders
    /// before a transfer or a deletion.
    busy: Cell<u32>,
    /// A deletion is being checked or confirmed, so pressing Delete again
    /// does not start a second one.
    deleting: Cell<bool>,
    busy_spinner: adw::Spinner,
    /// Set once the person agreed to close while transfers were active.
    force_close: Cell<bool>,
}

impl Window {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let config = Config::load();
        let title = adw::WindowTitle::new("Cubeta", "");

        let connections_menu = gio::Menu::new();
        let connections_button = gtk::MenuButton::builder()
            .icon_name("network-server-symbolic")
            .tooltip_text("Connections")
            .menu_model(&connections_menu)
            .build();

        let primary_menu = gio::Menu::new();
        let view_section = gio::Menu::new();
        view_section.append(Some("Show _Hidden Files"), Some("win.show-hidden"));
        primary_menu.append_section(None, &view_section);
        let connection_section = gio::Menu::new();
        connection_section.append(Some("_New Connection…"), Some("win.new-connection"));
        connection_section.append(Some("_Manage Connections…"), Some("win.manage-connections"));
        primary_menu.append_section(None, &connection_section);
        let app_section = gio::Menu::new();
        app_section.append(Some("_About Cubeta"), Some("app.about"));
        primary_menu.append_section(None, &app_section);
        let menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("Main Menu")
            .menu_model(&primary_menu)
            .primary(true)
            .build();

        let busy_spinner = adw::Spinner::builder()
            .visible(false)
            .tooltip_text("Working")
            .build();

        let header = adw::HeaderBar::builder().title_widget(&title).build();
        header.pack_start(&connections_button);
        header.pack_end(&menu_button);
        header.pack_end(&busy_spinner);

        let columns = |side: &str| config.columns.get(side).cloned().unwrap_or_default();
        let local = FilePane::new(
            "computer-symbolic",
            "This Computer",
            LOCAL_COLUMNS,
            LOCAL_DEFAULT,
            &columns("local"),
        );
        let remote = FilePane::new(
            "network-server-symbolic",
            "Remote",
            REMOTE_COLUMNS,
            REMOTE_DEFAULT,
            &columns("remote"),
        );
        remote.root.set_hexpand(true);

        // The arrows between the panes, as in gftp.
        let upload_button = gtk::Button::builder()
            .icon_name("go-next-symbolic")
            .tooltip_text("Upload Selected (Ctrl+U)")
            .action_name("win.upload")
            .css_classes(["circular"])
            .build();
        let download_button = gtk::Button::builder()
            .icon_name("go-previous-symbolic")
            .tooltip_text("Download Selected (Ctrl+D)")
            .action_name("win.download")
            .css_classes(["circular"])
            .build();
        let arrows = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .valign(gtk::Align::Center)
            .margin_start(6)
            .margin_end(6)
            .build();
        arrows.append(&upload_button);
        arrows.append(&download_button);
        let right = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        right.append(&arrows);
        right.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        right.append(&remote.root);

        let panes = gtk::Paned::builder()
            .start_child(&local.root)
            .end_child(&right)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .position(680)
            .wide_handle(true)
            .build();

        let queue = TransferQueue::new();
        let layout = gtk::Paned::builder()
            .orientation(gtk::Orientation::Vertical)
            .start_child(&panes)
            .end_child(&queue.root)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .resize_end_child(false)
            .position(560)
            .wide_handle(true)
            .build();

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&layout));
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&toolbar));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Cubeta")
            .default_width(1400)
            .default_height(820)
            .width_request(800)
            .height_request(450)
            .content(&toasts)
            .build();

        let open_action = gio::SimpleAction::new_stateful(
            "open-connection",
            Some(glib::VariantTy::STRING),
            &"".to_variant(),
        );

        let this = Rc::new(Self {
            window,
            toasts,
            title,
            local,
            remote,
            upload_button,
            download_button,
            local_back: RefCell::new(Vec::new()),
            local_dir: RefCell::new(glib::home_dir()),
            show_hidden: Cell::new(false),
            state: RefCell::new(Remote::default()),
            config: RefCell::new(config),
            connections_menu,
            open_action,
            queue,
            upload_options: RefCell::default(),
            active: Cell::new(Side::Local),
            local_refresh_pending: Cell::new(false),
            remote_refresh_pending: Cell::new(false),
            busy: Cell::new(0),
            deleting: Cell::new(false),
            busy_spinner,
            force_close: Cell::new(false),
        });
        this.setup();
        this
    }

    fn pane(&self, side: Side) -> &FilePane {
        match side {
            Side::Local => &self.local,
            Side::Remote => &self.remote,
        }
    }

    fn setup(self: &Rc<Self>) {
        // Placeholder for when there is no connection yet.
        let add_button = gtk::Button::builder()
            .label("_Add Connection")
            .use_underline(true)
            .action_name("win.new-connection")
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let placeholder = adw::StatusPage::builder()
            .icon_name("network-server-symbolic")
            .title("No Connection")
            .description("Add an S3 connection to browse your buckets")
            .child(&add_button)
            .css_classes(["compact"])
            .build();
        self.remote
            .stack
            .add_named(&placeholder, Some("no-connection"));

        self.setup_local();
        self.setup_remote();
        self.setup_actions();

        // Remember which side the keyboard is on, for the shortcuts that
        // act on "the current pane".
        for side in [Side::Local, Side::Remote] {
            let focus = gtk::EventControllerFocus::new();
            let this = self.clone();
            focus.connect_enter(move |_| this.active.set(side));
            self.pane(side).root.add_controller(focus);
            let this = self.clone();
            self.pane(side)
                .connect_selection_changed(move || this.update_arrows());
        }

        // Tab and Shift+Tab switch between the two panes, like in classic
        // two-pane file managers. Elsewhere (dialogs, the queue) Tab works as
        // usual.
        let tab = gtk::EventControllerKey::new();
        tab.set_propagation_phase(gtk::PropagationPhase::Capture);
        let this = self.clone();
        tab.connect_key_pressed(move |_, key, _, modifiers| {
            let is_tab = matches!(
                key,
                gtk::gdk::Key::Tab | gtk::gdk::Key::ISO_Left_Tab | gtk::gdk::Key::KP_Tab
            );
            if !is_tab || !(modifiers & !gtk::gdk::ModifierType::SHIFT_MASK).is_empty() {
                return glib::Propagation::Proceed;
            }
            match gtk::prelude::GtkWindowExt::focus(&this.window) {
                Some(focus) if this.local.contains(&focus) => this.remote.focus_list(),
                Some(focus) if this.remote.contains(&focus) => this.local.focus_list(),
                // The focus was lost, for example with the row that had it.
                Some(focus) if focus == *this.window.upcast_ref::<gtk::Widget>() => {
                    this.local.focus_list()
                }
                None => this.local.focus_list(),
                Some(_) => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.window.add_controller(tab);

        // Reload the folder an operation changed if it is on screen.
        let this = self.clone();
        self.queue
            .connect_finished(move |target| this.refresh_target(target));

        let this = self.clone();
        self.window
            .connect_close_request(move |_| this.on_close_request());

        self.rebuild_connections_menu();
        self.local.set_history(&self.config.borrow().local_history);
        self.load_local();
        self.update_arrows();
    }

    fn setup_local(self: &Rc<Self>) {
        let pane = &self.local;
        let this = self.clone();
        pane.up_button.connect_clicked(move |_| this.local_up());
        let this = self.clone();
        pane.refresh_button
            .connect_clicked(move |_| this.load_local());
        let this = self.clone();
        pane.retry_button
            .connect_clicked(move |_| this.load_local());
        let this = self.clone();
        pane.new_folder_button
            .connect_clicked(move |_| this.new_folder(Side::Local));
        let this = self.clone();
        pane.connect_location(move |text| this.local_go(&text));
        let this = self.clone();
        pane.connect_columns_changed(move |ids| this.save_columns("local", ids));
        let this = self.clone();
        pane.connect_activate(move |entry| match entry.kind {
            EntryKind::Parent => this.local_up(),
            EntryKind::Dir | EntryKind::Bucket => {
                let path = this.local_dir.borrow().join(&entry.name);
                this.local_cd(path);
            }
            EntryKind::File => this.upload(vec![entry]),
        });

        let this = self.clone();
        pane.add_context_action(
            "open",
            "_Open",
            |e| e.len() == 1,
            move |entries| this.local_open(&entries[0]),
        );
        let this = self.clone();
        pane.add_context_action("transfer", "_Upload", all_items, move |entries| {
            this.upload(entries)
        });
        let this = self.clone();
        pane.add_context_action(
            "transfer-options",
            "Upload With O_ptions…",
            all_items,
            move |entries| this.upload_with_options(entries),
        );
        let this = self.clone();
        pane.add_context_action("rename", "Re_name…", single_item, move |entries| {
            this.rename(Side::Local, entries)
        });
        // Local files go to the trash, as in Files: recoverable, so no
        // confirmation. The destructive action goes last, in its own group.
        pane.add_context_section();
        let this = self.clone();
        pane.add_context_action("trash", "Move to _Trash", all_items, move |entries| {
            this.local_trash(entries)
        });

        let this = self.clone();
        pane.connect_key(DELETE_KEYS, move |entries| this.local_trash(entries));
        let this = self.clone();
        pane.connect_key(&[gtk::gdk::Key::F2], move |entries| {
            this.rename(Side::Local, entries)
        });
    }

    fn setup_remote(self: &Rc<Self>) {
        let pane = &self.remote;
        let this = self.clone();
        pane.up_button.connect_clicked(move |_| this.remote_up());
        let this = self.clone();
        pane.refresh_button
            .connect_clicked(move |_| this.remote_reload());
        let this = self.clone();
        pane.retry_button
            .connect_clicked(move |_| this.remote_reload());
        let this = self.clone();
        pane.new_folder_button
            .connect_clicked(move |_| this.new_folder(Side::Remote));
        let this = self.clone();
        pane.connect_location(move |text| this.remote_go(&text));
        let this = self.clone();
        pane.connect_columns_changed(move |ids| this.save_columns("remote", ids));
        let this = self.clone();
        pane.connect_activate(move |entry| match entry.kind {
            EntryKind::Parent => this.remote_up(),
            EntryKind::Bucket => this.remote_open(Some(entry.name), String::new()),
            EntryKind::Dir => {
                let (bucket, prefix) = {
                    let state = this.state.borrow();
                    (
                        state.bucket.clone(),
                        format!("{}{}/", state.prefix, entry.name),
                    )
                };
                this.remote_open(bucket, prefix);
            }
            EntryKind::File => this.download(vec![entry]),
        });

        let this = self.clone();
        pane.add_context_action("transfer", "_Download", all_items, move |entries| {
            this.download(entries)
        });
        let this = self.clone();
        pane.add_context_action("rename", "Re_name…", single_item, move |entries| {
            this.rename(Side::Remote, entries)
        });
        pane.add_context_section();
        let this = self.clone();
        pane.add_context_action("delete", "_Delete", deletable, move |entries| {
            this.remote_delete(entries)
        });

        let this = self.clone();
        pane.connect_key(DELETE_KEYS, move |entries| this.remote_delete(entries));
        let this = self.clone();
        pane.connect_key(&[gtk::gdk::Key::F2], move |entries| {
            this.rename(Side::Remote, entries)
        });
    }

    fn setup_actions(self: &Rc<Self>) {
        let add = |name: &str, f: Box<dyn Fn()>| {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(move |_, _| f());
            self.window.add_action(&action);
        };
        let this = self.clone();
        add("new-connection", Box::new(move || this.show_wizard()));
        let this = self.clone();
        add(
            "upload",
            Box::new(move || this.upload(this.local.selected_entries())),
        );
        let this = self.clone();
        add(
            "upload-with-options",
            Box::new(move || this.upload_with_options(this.local.selected_entries())),
        );
        let this = self.clone();
        add(
            "download",
            Box::new(move || this.download(this.remote.selected_entries())),
        );
        let this = self.clone();
        add(
            "new-folder",
            Box::new(move || this.new_folder(this.active.get())),
        );
        let this = self.clone();
        add(
            "edit-location",
            Box::new(move || this.pane(this.active.get()).edit_location()),
        );
        let this = self.clone();
        add(
            "go-back",
            Box::new(move || match this.active.get() {
                Side::Local => this.local_back(),
                Side::Remote => this.remote_back(),
            }),
        );
        let this = self.clone();
        add(
            "go-up",
            Box::new(move || match this.active.get() {
                Side::Local => this.local_up(),
                Side::Remote => this.remote_up(),
            }),
        );
        let this = self.clone();
        add(
            "reload",
            Box::new(move || {
                this.load_local();
                this.remote_reload();
            }),
        );

        let this = self.clone();
        self.open_action.connect_activate(move |_, parameter| {
            if let Some(id) = parameter.and_then(|p| p.str()) {
                this.open_connection(id);
            }
        });
        self.window.add_action(&self.open_action);

        let this = self.clone();
        let manage = gio::SimpleAction::new("manage-connections", None);
        manage.connect_activate(move |_, _| this.show_connections());
        self.window.add_action(&manage);

        let hidden_action =
            gio::SimpleAction::new_stateful("show-hidden", None, &false.to_variant());
        let this = self.clone();
        hidden_action.connect_activate(move |action, _| {
            let show = !this.show_hidden.get();
            action.set_state(&show.to_variant());
            this.show_hidden.set(show);
            this.load_local();
        });
        self.window.add_action(&hidden_action);
    }

    fn on_close_request(self: &Rc<Self>) -> glib::Propagation {
        if self.force_close.get() || !self.queue.needs_shut_down() {
            return glib::Propagation::Proceed;
        }
        let active = self.queue.active_count();
        if active == 0 {
            // Only partial transfers to clean up: nothing to ask about.
            self.shut_down_and_close();
            return glib::Propagation::Stop;
        }
        let body = if active == 1 {
            "1 transfer has not finished. It will be cancelled.".to_string()
        } else {
            format!("{active} transfers have not finished. They will be cancelled.")
        };
        let this = self.clone();
        let _ = self.confirm("Stop Transfers?", &body, "_Stop and Close", move || {
            this.shut_down_and_close();
        });
        glib::Propagation::Stop
    }

    /// Stops the queue, cleans up what it left in the bucket and on disk,
    /// then closes.
    fn shut_down_and_close(self: &Rc<Self>) {
        self.window.set_sensitive(false);
        let this = self.clone();
        self.queue.shut_down(move || {
            this.force_close.set(true);
            this.window.close();
        });
    }

    /// Reloads the folder `target` changed, if it is on screen. Reloads are
    /// grouped, so a queue of many small files does not reload for each.
    fn refresh_target(self: &Rc<Self>, target: &Target) {
        let side = match target {
            Target::Local(dir) => {
                if *self.local_dir.borrow() != *dir {
                    return;
                }
                Side::Local
            }
            Target::Remote {
                connection,
                bucket,
                prefix,
            } => {
                let state = self.state.borrow();
                let showing = state.conn.as_ref().is_some_and(|c| c.id == *connection)
                    && state.bucket.as_ref() == Some(bucket)
                    && state.prefix == *prefix;
                if !showing {
                    return;
                }
                Side::Remote
            }
            Target::Buckets { connection } => {
                let state = self.state.borrow();
                let showing = state.conn.as_ref().is_some_and(|c| c.id == *connection)
                    && state.bucket.is_none();
                if !showing {
                    return;
                }
                Side::Remote
            }
        };
        let pending = match side {
            Side::Local => &self.local_refresh_pending,
            Side::Remote => &self.remote_refresh_pending,
        };
        if pending.replace(true) {
            return;
        }
        let this = self.clone();
        glib::timeout_add_local_once(Duration::from_millis(400), move || match side {
            Side::Local => {
                this.local_refresh_pending.set(false);
                this.load_local_with(false);
            }
            Side::Remote => {
                this.remote_refresh_pending.set(false);
                let (bucket, prefix) = {
                    let state = this.state.borrow();
                    (state.bucket.clone(), state.prefix.clone())
                };
                this.remote_open_with(bucket, prefix, true);
            }
        });
    }

    pub fn present(self: &Rc<Self>) {
        self.window.present();

        let id = {
            let config = self.config.borrow();
            config
                .last_connection
                .clone()
                .filter(|id| config.find(id).is_some())
                .or_else(|| config.connections.first().map(|c| c.id.clone()))
        };
        match id {
            Some(id) => self.open_connection(&id),
            None => {
                self.show_no_connection();
                self.show_wizard();
            }
        }
    }

    // Feedback.

    fn toast(&self, message: &str) {
        self.toasts
            .add_toast(adw::Toast::new(&glib::markup_escape_text(message)));
    }

    fn alert(&self, heading: &str, body: &str) {
        let dialog = adw::AlertDialog::new(Some(heading), Some(body));
        dialog.add_response("close", "_Close");
        dialog.present(Some(&self.window));
    }

    fn confirm(
        &self,
        heading: &str,
        body: &str,
        verb: &str,
        on_confirm: impl FnOnce() + 'static,
    ) -> adw::AlertDialog {
        let dialog = adw::AlertDialog::new(Some(heading), Some(body));
        dialog.add_responses(&[("cancel", "_Cancel"), ("confirm", verb)]);
        dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let on_confirm = RefCell::new(Some(on_confirm));
        dialog.connect_response(None, move |_, response| {
            if response == "confirm"
                && let Some(f) = on_confirm.borrow_mut().take()
            {
                f();
            }
        });
        dialog.present(Some(&self.window));
        dialog
    }

    /// Like `confirm`, for what cannot be undone and is costly to lose: the
    /// confirm button only works once `expected` is typed.
    fn confirm_typed(
        &self,
        heading: &str,
        body: &str,
        expected: &str,
        verb: &str,
        on_confirm: impl FnOnce() + 'static,
    ) -> adw::AlertDialog {
        // The dialog's own body cannot be selected: the text goes in a
        // selectable label instead, so the name can be copied and pasted.
        let message = gtk::Label::builder()
            .label(body)
            .selectable(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .justify(gtk::Justification::Center)
            .build();
        let entry = gtk::Entry::builder().placeholder_text(expected).build();
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(18)
            .build();
        content.append(&message);
        content.append(&entry);
        let dialog = adw::AlertDialog::new(Some(heading), None);
        dialog.set_extra_child(Some(&content));
        dialog.add_responses(&[("cancel", "_Cancel"), ("confirm", verb)]);
        dialog.set_response_appearance("confirm", adw::ResponseAppearance::Destructive);
        dialog.set_response_enabled("confirm", false);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");

        let matches = {
            let expected = expected.to_string();
            move |entry: &gtk::Entry| entry.text() == expected
        };
        let on_confirm = Rc::new(RefCell::new(Some(on_confirm)));
        {
            let dialog = dialog.clone();
            let matches = matches.clone();
            entry.connect_changed(move |entry| {
                dialog.set_response_enabled("confirm", matches(entry));
            });
        }
        {
            // Enter confirms once the text matches; it never cancels.
            let dialog = dialog.clone();
            let on_confirm = on_confirm.clone();
            entry.connect_activate(move |entry| {
                if matches(entry)
                    && let Some(f) = on_confirm.borrow_mut().take()
                {
                    f();
                    dialog.close();
                }
            });
        }
        dialog.connect_response(None, move |_, response| {
            if response == "confirm"
                && let Some(f) = on_confirm.borrow_mut().take()
            {
                f();
            }
        });
        dialog.present(Some(&self.window));
        glib::idle_add_local_once(move || {
            entry.grab_focus();
        });
        dialog
    }

    /// Asks for a file or folder name. `taken` says whether a name is
    /// already used in the folder.
    fn prompt_name(
        &self,
        heading: &str,
        verb: &str,
        initial: &str,
        taken: impl Fn(&str) -> bool + 'static,
        on_ok: impl FnOnce(String) + 'static,
    ) {
        let entry = gtk::Entry::builder()
            .text(initial)
            .placeholder_text("Name")
            .activates_default(true)
            .build();
        let dialog = adw::AlertDialog::new(Some(heading), None);
        dialog.set_extra_child(Some(&entry));
        dialog.add_responses(&[("cancel", "_Cancel"), ("ok", verb)]);
        dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("ok"));
        dialog.set_close_response("cancel");

        let validate = {
            let dialog = dialog.clone();
            let initial = initial.to_string();
            move |text: &str| {
                let name = text.trim();
                let problem = if name.is_empty() || name == initial {
                    Some("")
                } else if name.contains('/') {
                    Some("Names cannot contain “/”.")
                } else if name == "." || name == ".." {
                    Some("“.” and “..” are not valid names.")
                } else if taken(name) {
                    Some("There is already a file or folder with that name.")
                } else {
                    None
                };
                dialog.set_response_enabled("ok", problem.is_none());
                dialog.set_body(problem.unwrap_or(""));
            }
        };
        validate(initial);
        entry.connect_changed(move |entry| validate(&entry.text()));

        let on_ok = RefCell::new(Some(on_ok));
        let value = entry.clone();
        dialog.connect_response(None, move |_, response| {
            if response == "ok"
                && let Some(f) = on_ok.borrow_mut().take()
            {
                f(value.text().trim().to_string());
            }
        });
        dialog.present(Some(&self.window));

        // Select the name without its extension, as Files does.
        let stem = match initial.rfind('.') {
            Some(dot) if dot > 0 => initial[..dot].chars().count(),
            _ => initial.chars().count(),
        };
        glib::idle_add_local_once(move || {
            entry.grab_focus();
            entry.select_region(0, stem as i32);
        });
    }

    fn set_busy(&self, delta: i32) {
        let count = self.busy.get().saturating_add_signed(delta);
        self.busy.set(count);
        self.busy_spinner.set_visible(count > 0);
    }

    fn save_columns(&self, side: &str, ids: Vec<String>) {
        let mut config = self.config.borrow_mut();
        config.columns.insert(side.to_string(), ids);
        let _ = config.save();
    }

    /// The arrows work when there is something selected and somewhere to
    /// copy it to.
    fn update_arrows(&self) {
        let bucket_open = self.state.borrow().bucket.is_some();
        let local = self.local.selected_entries();
        let remote = self.remote.selected_entries();
        self.upload_button
            .set_sensitive(bucket_open && all_items(&local));
        self.download_button
            .set_sensitive(bucket_open && all_items(&remote));
    }

    // Local side.

    fn load_local(&self) {
        self.load_local_with(true);
    }

    /// Lists the local folder; `reset_scroll` is false for a background
    /// refresh that should not move the view.
    fn load_local_with(&self, reset_scroll: bool) {
        let dir = self.local_dir.borrow().clone();
        let full = dir.to_string_lossy();
        self.local.set_location(&display_path(&dir), &full);
        let has_parent = dir.parent().is_some();
        self.local.up_button.set_sensitive(has_parent);
        match list_local(&dir, self.show_hidden.get()) {
            Ok(entries) => self.local.set_entries(entries, has_parent, reset_scroll),
            Err(error) => self
                .local
                .show_error("Could Not Open Folder", error.message()),
        }
    }

    fn local_cd(&self, path: PathBuf) {
        self.local_cd_revealing(path, None);
    }

    /// Opens a local folder and selects the row named `reveal` in it.
    fn local_cd_revealing(&self, path: PathBuf, reveal: Option<String>) {
        {
            let mut config = self.config.borrow_mut();
            config::remember(&mut config.local_history, &path.to_string_lossy());
            let _ = config.save();
            self.local.set_history(&config.local_history);
        }
        let previous = self.local_dir.replace(path);
        if previous != *self.local_dir.borrow() {
            let selected = self.local.current_name();
            self.local_back.borrow_mut().push((previous, selected));
        }
        self.local.reveal_next(reveal);
        self.load_local();
    }

    /// Goes back to the folder shown before.
    fn local_back(&self) {
        let Some((path, selected)) = self.local_back.borrow_mut().pop() else {
            return;
        };
        *self.local_dir.borrow_mut() = path;
        self.local.reveal_next(selected);
        self.load_local();
    }

    /// Opens a typed location: "~", "~/x", an absolute path or a path
    /// relative to the current folder.
    fn local_go(&self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let home = glib::home_dir();
        let path = if text == "~" {
            home
        } else if let Some(rest) = text.strip_prefix("~/") {
            home.join(rest)
        } else {
            self.local_dir.borrow().join(text)
        };
        if path.is_dir() {
            self.local_cd(path.canonicalize().unwrap_or(path));
        } else {
            self.alert(
                "Folder Not Found",
                &format!("“{text}” is not a folder on this computer."),
            );
        }
    }

    /// Opens a folder in the pane, or a file in its default app.
    fn local_open(&self, entry: &Entry) {
        let path = self.local_dir.borrow().join(&entry.name);
        if entry.kind != EntryKind::File {
            self.local_cd(path);
            return;
        }
        let window = self.window.clone();
        gtk::FileLauncher::new(Some(&gio::File::for_path(&path))).launch(
            Some(&self.window),
            gio::Cancellable::NONE,
            move |result| {
                if let Err(error) = result
                    && !error.matches(gtk::DialogError::Dismissed)
                {
                    let dialog =
                        adw::AlertDialog::new(Some("Could Not Open File"), Some(error.message()));
                    dialog.add_response("close", "_Close");
                    dialog.present(Some(&window));
                }
            },
        );
    }

    fn local_trash(self: &Rc<Self>, entries: Vec<Entry>) {
        let entries: Vec<Entry> = entries.into_iter().filter(Entry::is_item).collect();
        if entries.is_empty() {
            return;
        }
        let dir = self.local_dir.borrow().clone();
        let this = self.clone();
        glib::spawn_future_local(async move {
            let mut trashed = Vec::new();
            let mut errors = Vec::new();
            for entry in entries {
                let file = gio::File::for_path(dir.join(&entry.name));
                match file.trash_future(glib::Priority::DEFAULT).await {
                    Ok(()) => trashed.push(entry.name),
                    Err(error) => errors.push(format!("{}: {}", entry.name, error.message())),
                }
            }
            match trashed.as_slice() {
                [] => {}
                [name] => this.toast(&format!("“{name}” moved to trash")),
                names => this.toast(&format!("{} items moved to trash", names.len())),
            }
            if !errors.is_empty() {
                this.alert("Could Not Move to Trash", &errors.join("\n"));
            }
            if *this.local_dir.borrow() == dir {
                this.load_local_with(false);
            }
        });
    }

    /// Opens the parent folder, with the folder just left selected.
    fn local_up(&self) {
        let (parent, name) = {
            let dir = self.local_dir.borrow();
            let name = dir.file_name().map(|n| n.to_string_lossy().into_owned());
            (dir.parent().map(Path::to_path_buf), name)
        };
        if let Some(parent) = parent {
            self.local_cd_revealing(parent, name);
        }
    }

    // Folders and names.

    fn new_folder(self: &Rc<Self>, side: Side) {
        let pane_taken = {
            let this = self.clone();
            move |name: &str| this.pane(side).entry_named(name).is_some()
        };
        match side {
            Side::Local => {
                let dir = self.local_dir.borrow().clone();
                let this = self.clone();
                self.prompt_name("New Folder", "_Create", "", pane_taken, move |name| {
                    match std::fs::create_dir(dir.join(&name)) {
                        Ok(()) => this.load_local_with(false),
                        Err(error) => this.alert("Could Not Create Folder", &error.to_string()),
                    }
                });
            }
            Side::Remote => {
                let Some(location) = self.remote_location() else {
                    self.toast("Open a bucket to create folders");
                    return;
                };
                let this = self.clone();
                self.prompt_name("New Folder", "_Create", "", pane_taken, move |name| {
                    let Location {
                        bucket,
                        prefix,
                        client,
                        ..
                    } = location;
                    let key = format!("{prefix}{name}/");
                    glib::spawn_future_local(async move {
                        let result = s3::runtime()
                            .spawn(s3::create_folder(client, bucket, key))
                            .await
                            .unwrap_or_else(|e| Err(e.to_string()));
                        match result {
                            Ok(()) => this.remote_reload_quiet(),
                            Err(error) => this.alert("Could Not Create Folder", &error),
                        }
                    });
                });
            }
        }
    }

    fn rename(self: &Rc<Self>, side: Side, entries: Vec<Entry>) {
        let [entry] = entries.as_slice() else {
            return;
        };
        if !entry.is_item() {
            return;
        }
        let entry = entry.clone();
        let initial = entry.name.clone();
        let heading = if entry.is_file() {
            "Rename File"
        } else {
            "Rename Folder"
        };
        let taken = {
            let this = self.clone();
            move |name: &str| this.pane(side).entry_named(name).is_some()
        };
        let this = self.clone();
        match side {
            Side::Local => {
                let dir = self.local_dir.borrow().clone();
                self.prompt_name(heading, "_Rename", &initial, taken, move |name| {
                    match std::fs::rename(dir.join(&entry.name), dir.join(&name)) {
                        Ok(()) => this.load_local_with(false),
                        Err(error) => this.alert("Could Not Rename", &error.to_string()),
                    }
                });
            }
            Side::Remote => {
                let Some(location) = self.remote_location() else {
                    return;
                };
                self.prompt_name(heading, "_Rename", &initial, taken, move |name| {
                    this.remote_rename(location, entry, name);
                });
            }
        }
    }

    /// S3 has no rename: the queue copies each object to its new key and
    /// deletes the old one.
    fn remote_rename(self: &Rc<Self>, location: Location, entry: Entry, name: String) {
        let Location {
            connection,
            bucket,
            prefix,
            client,
        } = location;
        let old = format!("{prefix}{}", entry.name);
        let new = format!("{prefix}{name}");
        let label = format!("{} → {name}", entry.name);
        let this = self.clone();
        let enqueue = move |pairs: Vec<(String, String)>| {
            this.queue.add(JobSpec {
                client: client.clone(),
                detail: format!("s3://{bucket}/{prefix}"),
                operation: Operation::Rename {
                    bucket: bucket.clone(),
                    pairs,
                },
                name: label.clone(),
                target: Target::Remote {
                    connection: connection.clone(),
                    bucket: bucket.clone(),
                    prefix: prefix.clone(),
                },
            });
        };
        if entry.is_file() {
            enqueue(vec![(old, new)]);
            return;
        }
        let Some(location) = self.remote_location() else {
            return;
        };
        let (old_folder, new_folder) = (format!("{old}/"), format!("{new}/"));
        self.set_busy(1);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let listed = s3::runtime()
                .spawn(s3::list_keys(
                    location.client,
                    location.bucket,
                    old_folder.clone(),
                ))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            this.set_busy(-1);
            match listed {
                Ok(keys) => enqueue(
                    keys.into_iter()
                        .map(|key| {
                            let renamed = format!("{new_folder}{}", &key[old_folder.len()..]);
                            (key, renamed)
                        })
                        .collect(),
                ),
                Err(error) => this.alert("Could Not Rename", &error),
            }
        });
    }

    // Connections.

    fn show_wizard(self: &Rc<Self>) {
        let this = self.clone();
        wizard::present(&self.window, move |conn| this.add_connection(conn));
    }

    fn save_config(&self) {
        if let Err(error) = self.config.borrow().save() {
            self.alert("Could Not Save Connections", &error.to_string());
        }
    }

    fn add_connection(self: &Rc<Self>, conn: Connection) {
        let id = conn.id.clone();
        self.config.borrow_mut().connections.push(conn);
        self.save_config();
        self.rebuild_connections_menu();
        self.open_connection(&id);
    }

    fn rebuild_connections_menu(&self) {
        self.connections_menu.remove_all();
        let list = gio::Menu::new();
        for conn in &self.config.borrow().connections {
            // Menu labels treat "_" as a mnemonic marker.
            let label = conn.name.replace('_', "__");
            let item = gio::MenuItem::new(Some(&label), None);
            item.set_action_and_target_value(
                Some("win.open-connection"),
                Some(&conn.id.to_variant()),
            );
            list.append_item(&item);
        }
        self.connections_menu.append_section(None, &list);
        let extra = gio::Menu::new();
        extra.append(Some("_New Connection…"), Some("win.new-connection"));
        extra.append(Some("_Manage Connections…"), Some("win.manage-connections"));
        self.connections_menu.append_section(None, &extra);
    }

    fn open_connection(self: &Rc<Self>, id: &str) {
        let Some(conn) = self.config.borrow().find(id).cloned() else {
            return;
        };
        {
            let mut config = self.config.borrow_mut();
            config.last_connection = Some(id.to_string());
            let _ = config.save();
        }
        {
            let mut state = self.state.borrow_mut();
            state.conn = Some(conn.clone());
            state.client = None;
            state.bucket_clients.clear();
            state.back.clear();
        }
        self.open_action.set_state(&id.to_variant());
        self.title.set_subtitle(&conn.name);
        self.remote.heading.set_label(&conn.name);
        self.remote.set_history(&conn.history);
        self.remote_open_with(conn.bucket, String::new(), false);
    }

    fn show_no_connection(&self) {
        {
            let mut state = self.state.borrow_mut();
            let generation = state.generation + 1;
            *state = Remote {
                generation,
                ..Remote::default()
            };
        }
        self.open_action.set_state(&"".to_variant());
        self.title.set_subtitle("");
        self.remote.heading.set_label("Remote");
        self.remote.set_location("", "");
        self.remote.set_history(&[]);
        self.remote.up_button.set_sensitive(false);
        self.remote.refresh_button.set_sensitive(false);
        self.remote.new_folder_button.set_sensitive(false);
        self.remote.stack.set_visible_child_name("no-connection");
        self.update_arrows();
    }

    fn show_connections(self: &Rc<Self>) {
        let (list, save, remove) = (self.clone(), self.clone(), self.clone());
        connections::present(
            &self.window,
            connections::Handlers {
                list: Box::new(move || list.config.borrow().connections.clone()),
                save: Box::new(move |conn| save.save_connection(conn)),
                remove: Box::new(move |id| remove.remove_connection(id)),
            },
        );
    }

    /// Adds `conn`, or replaces the saved one with its id. The open
    /// connection is reopened if how it connects changed.
    fn save_connection(self: &Rc<Self>, conn: Connection) {
        let previous = {
            let mut config = self.config.borrow_mut();
            match config.connections.iter_mut().find(|c| c.id == conn.id) {
                Some(saved) => Some(std::mem::replace(saved, conn.clone())),
                None => {
                    config.connections.push(conn.clone());
                    None
                }
            }
        };
        self.save_config();
        self.rebuild_connections_menu();

        let current = self.state.borrow().conn.as_ref().map(|c| c.id.clone());
        match (current, previous) {
            // The first connection: open it.
            (None, _) => self.open_connection(&conn.id),
            (Some(id), Some(previous)) if id == conn.id => {
                let same_place = previous.credentials == conn.credentials
                    && previous.region == conn.region
                    && previous.endpoint == conn.endpoint
                    && previous.bucket == conn.bucket;
                if same_place {
                    // Only the name changed.
                    self.state.borrow_mut().conn = Some(conn.clone());
                    self.title.set_subtitle(&conn.name);
                    self.remote.heading.set_label(&conn.name);
                } else {
                    self.open_connection(&conn.id);
                }
            }
            _ => {}
        }
    }

    fn remove_connection(self: &Rc<Self>, id: &str) {
        let next = {
            let mut config = self.config.borrow_mut();
            config.connections.retain(|c| c.id != id);
            if config.last_connection.as_deref() == Some(id) {
                config.last_connection = None;
            }
            config.connections.first().map(|c| c.id.clone())
        };
        self.save_config();
        self.rebuild_connections_menu();
        let was_open = self
            .state
            .borrow()
            .conn
            .as_ref()
            .is_some_and(|c| c.id == id);
        if was_open {
            match next {
                Some(next) => self.open_connection(&next),
                None => self.show_no_connection(),
            }
        }
    }

    // Remote side.

    fn update_remote_location(&self) {
        let state = self.state.borrow();
        let (display, full) = match &state.bucket {
            Some(bucket) => {
                let path = format!("s3://{bucket}/{}", state.prefix);
                (path.clone(), path)
            }
            None => ("All Buckets".to_string(), "s3://".to_string()),
        };
        self.remote.set_location(&display, &full);
        self.remote.up_button.set_sensitive(state.has_parent());
        self.remote.refresh_button.set_sensitive(true);
        self.remote
            .new_folder_button
            .set_sensitive(state.bucket.is_some());
        drop(state);
        self.update_arrows();
    }

    /// Records a visited bucket folder in the connection's history.
    fn remember_remote(&self, bucket: &str, prefix: &str) {
        let location = format!("s3://{bucket}/{prefix}");
        let mut state = self.state.borrow_mut();
        let Some(conn) = state.conn.as_mut() else {
            return;
        };
        config::remember(&mut conn.history, &location);
        let history = conn.history.clone();
        let id = conn.id.clone();
        drop(state);
        let mut config = self.config.borrow_mut();
        if let Some(saved) = config.connections.iter_mut().find(|c| c.id == id) {
            saved.history = history.clone();
        }
        let _ = config.save();
        self.remote.set_history(&history);
    }

    /// Navigates to a remote location, which Back can return from.
    fn remote_open(self: &Rc<Self>, bucket: Option<String>, prefix: String) {
        self.remote_open_revealing(bucket, prefix, None);
    }

    /// Like `remote_open`, and selects the row named `reveal` there.
    fn remote_open_revealing(
        self: &Rc<Self>,
        bucket: Option<String>,
        prefix: String,
        reveal: Option<String>,
    ) {
        {
            let mut state = self.state.borrow_mut();
            if state.bucket != bucket || state.prefix != prefix {
                let selected = self.remote.current_name();
                let previous = (state.bucket.clone(), state.prefix.clone(), selected);
                state.back.push(previous);
            }
        }
        self.remote.reveal_next(reveal);
        self.remote_open_with(bucket, prefix, false);
    }

    /// Goes back to the remote location shown before.
    fn remote_back(self: &Rc<Self>) {
        let Some((bucket, prefix, selected)) = self.state.borrow_mut().back.pop() else {
            return;
        };
        self.remote.reveal_next(selected);
        self.remote_open_with(bucket, prefix, false);
    }

    fn remote_reload_quiet(self: &Rc<Self>) {
        let (bucket, prefix) = {
            let state = self.state.borrow();
            (state.bucket.clone(), state.prefix.clone())
        };
        self.remote_open_with(bucket, prefix, true);
    }

    /// Opens a typed location such as "s3://bucket/folder/" or "/folder".
    fn remote_go(self: &Rc<Self>, text: &str) {
        let (fixed, current) = {
            let state = self.state.borrow();
            let Some(conn) = state.conn.as_ref() else {
                return;
            };
            (conn.bucket.clone(), state.bucket.clone())
        };
        match parse_remote_location(text, fixed.as_deref(), current.as_deref()) {
            Ok((bucket, prefix)) => self.remote_open(bucket, prefix),
            Err(message) => self.alert("Invalid Location", &message),
        }
    }

    /// Lists a remote folder. A `quiet` reload keeps the current list on
    /// screen until the new one arrives.
    fn remote_open_with(self: &Rc<Self>, bucket: Option<String>, prefix: String, quiet: bool) {
        let (conn, client, cached, generation) = {
            let mut state = self.state.borrow_mut();
            let Some(conn) = state.conn.clone() else {
                return;
            };
            state.bucket = bucket.clone();
            state.prefix = prefix.clone();
            state.generation += 1;
            let cached = bucket
                .as_ref()
                .and_then(|b| state.bucket_clients.get(b).cloned());
            (conn, state.client.clone(), cached, state.generation)
        };
        self.update_remote_location();
        if !quiet {
            self.remote.show_loading();
            if let Some(bucket) = &bucket {
                self.remember_remote(bucket, &prefix);
            }
        }

        let this = self.clone();
        glib::spawn_future_local(async move {
            let task = s3::runtime().spawn(async move {
                let base = match client {
                    Some(client) => client,
                    None => s3::client(&conn).await,
                };
                match bucket {
                    None => {
                        let result = s3::list_buckets(&base).await;
                        (base, None, result)
                    }
                    Some(bucket) => {
                        let client = match cached {
                            Some(client) => client,
                            None => s3::bucket_client(&base, &conn, &bucket).await,
                        };
                        let result = s3::list(&client, &bucket, &prefix).await;
                        (base, Some((bucket, client)), result)
                    }
                }
            });
            let (base, bucket_client, result) = match task.await {
                Ok(value) => value,
                Err(error) => {
                    this.remote
                        .show_error("Could Not Load Folder", &error.to_string());
                    return;
                }
            };

            let has_parent = {
                let mut state = this.state.borrow_mut();
                if state.generation != generation {
                    return;
                }
                state.client = Some(base);
                if let Some((bucket, client)) = bucket_client {
                    state.bucket_clients.insert(bucket, client);
                }
                state.has_parent()
            };
            match result {
                Ok(entries) => this.remote.set_entries(entries, has_parent, !quiet),
                Err(error) => this.remote.show_error("Could Not Load Folder", &error),
            }
            this.update_arrows();
        });
    }

    fn remote_reload(self: &Rc<Self>) {
        let (bucket, prefix) = {
            let state = self.state.borrow();
            if state.conn.is_none() {
                return;
            }
            (state.bucket.clone(), state.prefix.clone())
        };
        self.remote_open_with(bucket, prefix, false);
    }

    fn remote_up(self: &Rc<Self>) {
        let (bucket, prefix, fixed_bucket) = {
            let state = self.state.borrow();
            let fixed = state.conn.as_ref().is_some_and(|c| c.bucket.is_some());
            (state.bucket.clone(), state.prefix.clone(), fixed)
        };
        // The folder or bucket just left is selected in its parent.
        if !prefix.is_empty() {
            let trimmed = prefix.trim_end_matches('/');
            let (parent, name) = match trimmed.rfind('/') {
                Some(index) => (&trimmed[..=index], &trimmed[index + 1..]),
                None => ("", trimmed),
            };
            self.remote_open_revealing(bucket, parent.to_string(), Some(name.to_string()));
        } else if bucket.is_some() && !fixed_bucket {
            self.remote_open_revealing(None, String::new(), bucket);
        }
    }

    // Transfers. They all go through the queue.

    fn remote_location(&self) -> Option<Location> {
        let state = self.state.borrow();
        let connection = state.conn.as_ref()?.id.clone();
        let (bucket, client) = state.client_for_bucket()?;
        Some(Location {
            connection,
            bucket,
            prefix: state.prefix.clone(),
            client,
        })
    }

    fn upload(self: &Rc<Self>, entries: Vec<Entry>) {
        self.upload_with(entries, s3::UploadOptions::default());
    }

    /// Asks for ACL, storage class, headers and so on, then uploads.
    fn upload_with_options(self: &Rc<Self>, entries: Vec<Entry>) {
        let entries: Vec<Entry> = entries.into_iter().filter(Entry::is_item).collect();
        if entries.is_empty() {
            return;
        }
        let Some(location) = self.remote_location() else {
            self.toast("Open a bucket to upload files");
            return;
        };
        let what = match entries.as_slice() {
            [entry] => format!("“{}”", entry.name),
            _ => format!("{} items", entries.len()),
        };
        let summary = format!("{what} to s3://{}/{}", location.bucket, location.prefix);
        let this = self.clone();
        upload_options::present(
            &self.window,
            &summary,
            self.upload_options.borrow().clone(),
            move |options| {
                *this.upload_options.borrow_mut() = options.clone();
                this.upload_with(entries, options);
            },
        );
    }

    fn upload_with(self: &Rc<Self>, entries: Vec<Entry>, options: s3::UploadOptions) {
        let entries: Vec<Entry> = entries.into_iter().filter(Entry::is_item).collect();
        if entries.is_empty() {
            return;
        }
        if self.state.borrow().conn.is_none() {
            self.toast("Add a connection to upload files");
            return;
        }
        let Some(location) = self.remote_location() else {
            self.toast("Open a bucket to upload files");
            return;
        };
        let dir = self.local_dir.borrow().clone();
        self.set_busy(1);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let planned = s3::runtime()
                .spawn(plan::upload(
                    location.client.clone(),
                    location.bucket.clone(),
                    location.prefix.clone(),
                    dir.clone(),
                    entries,
                ))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            this.set_busy(-1);
            match planned {
                Ok(items) if items.is_empty() => {
                    this.toast("Nothing to upload: the folders are empty")
                }
                Ok(items) => {
                    this.resolve_and_enqueue(Direction::Upload, items, location, dir, options)
                }
                Err(error) => this.alert("Could Not Upload", &error),
            }
        });
    }

    fn download(self: &Rc<Self>, entries: Vec<Entry>) {
        let entries: Vec<Entry> = entries.into_iter().filter(Entry::is_item).collect();
        if entries.is_empty() {
            return;
        }
        let Some(location) = self.remote_location() else {
            return;
        };
        let dir = self.local_dir.borrow().clone();
        self.set_busy(1);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let planned = s3::runtime()
                .spawn(plan::download(
                    location.client.clone(),
                    location.bucket.clone(),
                    location.prefix.clone(),
                    dir.clone(),
                    entries,
                ))
                .await
                .unwrap_or_else(|e| Err(e.to_string()));
            this.set_busy(-1);
            match planned {
                Ok((items, unsafe_keys)) => {
                    if unsafe_keys > 0 {
                        this.alert(
                            "Some Files Were Left Out",
                            &format!(
                                "{unsafe_keys} object(s) have keys that cannot be saved as local \
                                 paths, such as names with “..”, and will not be downloaded."
                            ),
                        );
                    }
                    if items.is_empty() {
                        if unsafe_keys == 0 {
                            this.toast("Nothing to download: the folders are empty");
                        }
                    } else {
                        this.resolve_and_enqueue(
                            Direction::Download,
                            items,
                            location,
                            dir,
                            s3::UploadOptions::default(),
                        );
                    }
                }
                Err(error) => this.alert("Could Not Download", &error),
            }
        });
    }

    /// Asks about files that already exist, if any, then queues the rest.
    fn resolve_and_enqueue(
        self: &Rc<Self>,
        direction: Direction,
        items: Vec<plan::Item>,
        location: Location,
        dir: PathBuf,
        options: s3::UploadOptions,
    ) {
        let conflicts: Vec<Conflict> = items
            .iter()
            .filter_map(|item| {
                Some(Conflict {
                    name: item.name.clone(),
                    source_size: item.size,
                    existing_size: item.existing?,
                })
            })
            .collect();
        if conflicts.is_empty() {
            let actions = vec![Action::Replace; items.len()];
            self.enqueue(direction, items, actions, &location, &dir, &options);
            return;
        }
        let this = self.clone();
        conflicts::present(&self.window, direction, conflicts, move |answers| {
            // Answers come only for conflicting items, in order.
            let mut answers = answers.into_iter();
            let actions = items
                .iter()
                .map(|item| match item.existing {
                    Some(_) => answers.next().unwrap_or(Action::Skip),
                    None => Action::Replace,
                })
                .collect();
            this.enqueue(direction, items, actions, &location, &dir, &options);
        });
    }

    fn enqueue(
        &self,
        direction: Direction,
        items: Vec<plan::Item>,
        actions: Vec<Action>,
        location: &Location,
        dir: &Path,
        options: &s3::UploadOptions,
    ) {
        let Location {
            connection,
            bucket,
            prefix,
            client,
        } = location;
        // What differs from the defaults, before the detected content
        // types are filled in.
        let extra = options.describe();
        for (item, action) in items.into_iter().zip(actions) {
            if action == Action::Skip {
                continue;
            }
            let spec = match direction {
                Direction::Upload => {
                    let mut options = options.clone();
                    if options.content_type.is_none() {
                        let (guess, _) = gio::content_type_guess(Some(&item.local), None);
                        options.content_type =
                            gio::content_type_get_mime_type(&guess).map(|m| m.to_string());
                    }
                    let mut detail = format!("{} → s3://{bucket}/{prefix}", display_path(dir));
                    if let Some(extra) = &extra {
                        detail.push_str(&format!(" · {extra}"));
                    }
                    JobSpec {
                        client: client.clone(),
                        detail,
                        operation: Operation::Upload {
                            path: item.local,
                            bucket: bucket.clone(),
                            key: item.key,
                            options,
                        },
                        name: item.name,
                        target: Target::Remote {
                            connection: connection.clone(),
                            bucket: bucket.clone(),
                            prefix: prefix.clone(),
                        },
                    }
                }
                Direction::Download => JobSpec {
                    client: client.clone(),
                    detail: format!("s3://{bucket}/{prefix} → {}", display_path(dir)),
                    operation: Operation::Download {
                        bucket: bucket.clone(),
                        key: item.key,
                        dest: item.local,
                        resume: action == Action::Resume,
                    },
                    name: item.name,
                    target: Target::Local(dir.to_path_buf()),
                },
            };
            self.queue.add(spec);
        }
    }

    fn remote_delete(self: &Rc<Self>, entries: Vec<Entry>) {
        if self.deleting.get() {
            return;
        }
        if self.state.borrow().bucket.is_none() {
            self.delete_buckets(entries);
            return;
        }
        let entries: Vec<Entry> = entries.into_iter().filter(Entry::is_item).collect();
        let Some(location) = self.remote_location() else {
            return;
        };
        if entries.is_empty() {
            return;
        }
        // List what folders hold first, so the confirmation can say how
        // much will be deleted.
        self.deleting.set(true);
        self.set_busy(1);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let Location {
                connection,
                bucket,
                prefix,
                client,
            } = location;
            let task = {
                let (client, bucket, prefix) = (client.clone(), bucket.clone(), prefix.clone());
                let entries = entries.clone();
                s3::runtime().spawn(async move {
                    let mut keys = Vec::new();
                    for entry in &entries {
                        let key = format!("{prefix}{}", entry.name);
                        if entry.is_file() {
                            keys.push(vec![key]);
                        } else {
                            keys.push(
                                s3::list_keys(client.clone(), bucket.clone(), format!("{key}/"))
                                    .await?,
                            );
                        }
                    }
                    Ok::<_, String>(keys)
                })
            };
            let listed = task.await.unwrap_or_else(|e| Err(e.to_string()));
            this.set_busy(-1);
            let keys = match listed {
                Ok(keys) => keys,
                Err(error) => {
                    this.deleting.set(false);
                    this.alert("Could Not Delete", &error);
                    return;
                }
            };

            let files: usize = keys.iter().flatten().filter(|k| !k.ends_with('/')).count();
            let (heading, body) = match entries.as_slice() {
                [entry] if entry.is_file() => (
                    "Delete File?".to_string(),
                    format!(
                        "“{}” will be permanently deleted from the bucket.",
                        entry.name
                    ),
                ),
                [entry] => (
                    "Delete Folder?".to_string(),
                    match files {
                        0 => format!(
                            "“{}” will be permanently deleted from the bucket.",
                            entry.name
                        ),
                        1 => format!(
                            "“{}” and the file in it will be permanently deleted from the bucket.",
                            entry.name
                        ),
                        n => format!(
                            "“{}” and the {n} files in it will be permanently deleted from the bucket.",
                            entry.name
                        ),
                    },
                ),
                _ => (
                    format!("Delete {} Items?", entries.len()),
                    format!(
                        "The selected items, {} in total, will be permanently deleted from the \
                         bucket.",
                        if files == 1 {
                            "1 file".to_string()
                        } else {
                            format!("{files} files")
                        }
                    ),
                ),
            };
            let queue = this.queue.clone();
            let dialog = this.confirm(&heading, &body, "_Delete", move || {
                for (entry, keys) in entries.into_iter().zip(keys) {
                    let mut detail = format!("s3://{bucket}/{prefix}{}", entry.name);
                    if !entry.is_file() {
                        detail.push('/');
                    }
                    queue.add(JobSpec {
                        client: client.clone(),
                        detail,
                        operation: Operation::Delete {
                            bucket: bucket.clone(),
                            keys,
                        },
                        name: entry.name,
                        target: Target::Remote {
                            connection: connection.clone(),
                            bucket: bucket.clone(),
                            prefix: prefix.clone(),
                        },
                    });
                }
            });
            dialog.connect_closed(move |_| this.deleting.set(false));
        });
    }

    /// Deletes buckets from the bucket list, with everything in them. Checks
    /// first whether they hold anything, so the confirmation can say so.
    fn delete_buckets(self: &Rc<Self>, entries: Vec<Entry>) {
        let names: Vec<String> = entries
            .into_iter()
            .filter(|e| e.kind == EntryKind::Bucket)
            .map(|e| e.name)
            .collect();
        let (connection, base) = {
            let state = self.state.borrow();
            let (Some(conn), Some(client)) = (state.conn.as_ref(), state.client.clone()) else {
                return;
            };
            (conn.clone(), client)
        };
        if names.is_empty() {
            return;
        }

        self.deleting.set(true);
        self.set_busy(1);
        let this = self.clone();
        glib::spawn_future_local(async move {
            let task = {
                let (names, conn) = (names.clone(), connection.clone());
                s3::runtime().spawn(async move {
                    let mut found = Vec::new();
                    for name in names {
                        let client = s3::bucket_client(&base, &conn, &name).await;
                        let empty = s3::bucket_is_empty(client.clone(), name.clone()).await?;
                        found.push((name, client, empty));
                    }
                    Ok::<_, String>(found)
                })
            };
            let checked = task.await.unwrap_or_else(|e| Err(e.to_string()));
            this.set_busy(-1);
            let buckets = match checked {
                Ok(buckets) => buckets,
                Err(error) => {
                    this.deleting.set(false);
                    this.alert("Could Not Delete", &error);
                    return;
                }
            };

            // Buckets with files in them only go once their name, or for
            // several buckets a phrase, is typed.
            let full: Vec<&str> = buckets
                .iter()
                .filter(|(_, _, empty)| !empty)
                .map(|(name, _, _)| name.as_str())
                .collect();
            let (heading, body, expected) = match (buckets.as_slice(), full.as_slice()) {
                ([(name, _, _)], []) => (
                    "Delete Bucket?".to_string(),
                    format!("The empty bucket “{name}” will be permanently deleted."),
                    None,
                ),
                ([(name, _, _)], _) => (
                    "Delete Bucket?".to_string(),
                    format!(
                        "“{name}” and every file in it, including any older versions, will be \
                         permanently deleted.\n\nType the bucket name to confirm."
                    ),
                    Some(name.clone()),
                ),
                (_, []) => (
                    format!("Delete {} Buckets?", buckets.len()),
                    format!(
                        "The {} selected buckets are empty and will be permanently deleted.",
                        buckets.len()
                    ),
                    None,
                ),
                (_, full) => (
                    format!("Delete {} Buckets?", buckets.len()),
                    format!(
                        "The selected buckets will be permanently deleted, with every file in \
                         them, including any older versions. These are not empty: {}.\n\n\
                         Type “permanently delete” to confirm.",
                        full.iter()
                            .map(|name| format!("“{name}”"))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    Some("permanently delete".to_string()),
                ),
            };
            let queue = this.queue.clone();
            let delete = move || {
                for (name, client, _) in buckets {
                    queue.add(JobSpec {
                        client,
                        detail: format!("s3://{name}"),
                        operation: Operation::DeleteBucket {
                            bucket: name.clone(),
                        },
                        name,
                        target: Target::Buckets {
                            connection: connection.id.clone(),
                        },
                    });
                }
            };
            let dialog = match expected {
                Some(expected) => this.confirm_typed(&heading, &body, &expected, "_Delete", delete),
                None => this.confirm(&heading, &body, "_Delete", delete),
            };
            dialog.connect_closed(move |_| this.deleting.set(false));
        });
    }
}

const DELETE_KEYS: &[gtk::gdk::Key] = &[gtk::gdk::Key::Delete, gtk::gdk::Key::KP_Delete];

/// Files and folders only, and at least one.
fn all_items(entries: &[Entry]) -> bool {
    !entries.is_empty() && entries.iter().all(Entry::is_item)
}

/// Files and folders, or buckets at the bucket list.
fn deletable(entries: &[Entry]) -> bool {
    all_items(entries)
        || (!entries.is_empty() && entries.iter().all(|e| e.kind == EntryKind::Bucket))
}

fn single_item(entries: &[Entry]) -> bool {
    matches!(entries, [entry] if entry.is_item())
}

fn display_path(path: &Path) -> String {
    let home = glib::home_dir();
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Parses a typed remote location into a bucket and a prefix:
/// "s3://bucket/folder/", "/folder" (in the current or fixed bucket) or
/// "bucket/folder" when no bucket is open. Prefixes end with "/".
fn parse_remote_location(
    input: &str,
    fixed: Option<&str>,
    current: Option<&str>,
) -> Result<(Option<String>, String), String> {
    let input = input.trim();
    let split = |path: &str| -> (Option<String>, String) {
        let (bucket, rest) = path.split_once('/').unwrap_or((path, ""));
        let bucket = (!bucket.is_empty()).then(|| bucket.to_string());
        (bucket, rest.to_string())
    };
    let (bucket, path) = if let Some(rest) = input.strip_prefix("s3://") {
        split(rest)
    } else {
        let path = input.trim_start_matches('/');
        match fixed.or(current) {
            Some(bucket) => (Some(bucket.to_string()), path.to_string()),
            None => split(path),
        }
    };
    if let Some(fixed) = fixed
        && bucket.as_deref() != Some(fixed)
    {
        return Err(format!("This connection only opens the bucket “{fixed}”."));
    }
    let path = path.trim_start_matches('/');
    let prefix = if path.is_empty() || path.ends_with('/') {
        path.to_string()
    } else {
        format!("{path}/")
    };
    if bucket.is_none() && !prefix.is_empty() {
        return Err("Include the bucket, for example s3://bucket/folder/".to_string());
    }
    Ok((bucket, prefix))
}

fn list_local(dir: &Path, show_hidden: bool) -> Result<Vec<Entry>, glib::Error> {
    const ATTRIBUTES: &str = "standard::name,standard::type,standard::size,standard::is-hidden,\
                              time::modified,unix::mode,owner::user,owner::group";
    let enumerator = gio::File::for_path(dir).enumerate_children(
        ATTRIBUTES,
        gio::FileQueryInfoFlags::NONE,
        gio::Cancellable::NONE,
    )?;
    let mut entries = Vec::new();
    for info in enumerator {
        let info = info?;
        let name = info.name().to_string_lossy().to_string();
        if !show_hidden && (name.starts_with('.') || info.is_hidden()) {
            continue;
        }
        let kind = if info.file_type() == gio::FileType::Directory {
            EntryKind::Dir
        } else {
            EntryKind::File
        };
        entries.push(Entry {
            size: Some(info.size().max(0) as u64),
            modified: info.modification_date_time().map(|d| d.to_unix()),
            mode: info
                .has_attribute("unix::mode")
                .then(|| info.attribute_uint32("unix::mode")),
            owner: info.attribute_string("owner::user").map(|s| s.to_string()),
            group: info.attribute_string("owner::group").map(|s| s.to_string()),
            ..Entry::new(&name, kind)
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::parse_remote_location as parse;

    fn ok(bucket: Option<&str>, prefix: &str) -> Result<(Option<String>, String), String> {
        Ok((bucket.map(str::to_string), prefix.to_string()))
    }

    #[test]
    fn remote_locations() {
        assert_eq!(parse("s3://b/a/c", None, None), ok(Some("b"), "a/c/"));
        assert_eq!(parse("s3://b", None, None), ok(Some("b"), ""));
        assert_eq!(parse("s3://", None, None), ok(None, ""));
        assert_eq!(parse("/photos", None, Some("b")), ok(Some("b"), "photos/"));
        assert_eq!(parse("b/photos/", None, None), ok(Some("b"), "photos/"));
        assert_eq!(parse("/x", Some("f"), None), ok(Some("f"), "x/"));
        assert!(parse("s3://other/x", Some("f"), Some("f")).is_err());
    }
}
