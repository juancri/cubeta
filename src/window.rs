//! The main window: local files on the left, the S3 connection on the right.
//! Double-clicking a file copies it to the folder open on the other side.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::UNIX_EPOCH;

use adw::prelude::*;
use aws_sdk_s3::Client;
use gtk::{gio, glib};

use crate::config::{Config, Connection};
use crate::pane::{Entry, EntryKind, FilePane};
use crate::queue::{JobSpec, Operation, Target, TransferQueue};
use crate::{s3, wizard};

#[derive(Default)]
struct Remote {
    conn: Option<Connection>,
    client: Option<Client>,
    bucket_clients: HashMap<String, Client>,
    bucket: Option<String>,
    prefix: String,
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

pub struct Window {
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    title: adw::WindowTitle,
    local: FilePane,
    remote: FilePane,
    local_dir: RefCell<PathBuf>,
    show_hidden: Cell<bool>,
    state: RefCell<Remote>,
    config: RefCell<Config>,
    connections_menu: gio::Menu,
    open_action: gio::SimpleAction,
    remove_action: gio::SimpleAction,
    queue: Rc<TransferQueue>,
    /// Counts background work outside the queue, such as listing a folder
    /// before deleting it.
    busy: Cell<u32>,
    busy_spinner: adw::Spinner,
    /// Set once the person agreed to close while transfers were active.
    force_close: Cell<bool>,
}

impl Window {
    pub fn new(app: &adw::Application) -> Rc<Self> {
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
        connection_section.append(Some("_Remove Connection…"), Some("win.remove-connection"));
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

        let local = FilePane::new("computer-symbolic", "This Computer");
        let remote = FilePane::new("network-server-symbolic", "Remote");

        let panes = gtk::Paned::builder()
            .start_child(&local.root)
            .end_child(&remote.root)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .position(550)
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
            .position(520)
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
            .default_width(1100)
            .default_height(760)
            .width_request(700)
            .height_request(400)
            .content(&toasts)
            .build();

        let open_action = gio::SimpleAction::new_stateful(
            "open-connection",
            Some(glib::VariantTy::STRING),
            &"".to_variant(),
        );
        let remove_action = gio::SimpleAction::new("remove-connection", None);

        let this = Rc::new(Self {
            window,
            toasts,
            title,
            local,
            remote,
            local_dir: RefCell::new(glib::home_dir()),
            show_hidden: Cell::new(false),
            state: RefCell::new(Remote::default()),
            config: RefCell::new(Config::load()),
            connections_menu,
            open_action,
            remove_action,
            queue,
            busy: Cell::new(0),
            busy_spinner,
            force_close: Cell::new(false),
        });
        this.setup();
        this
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

        // Local side.
        let this = self.clone();
        self.local
            .up_button
            .connect_clicked(move |_| this.local_up());
        let this = self.clone();
        self.local
            .refresh_button
            .connect_clicked(move |_| this.load_local());
        let this = self.clone();
        self.local
            .retry_button
            .connect_clicked(move |_| this.load_local());
        let this = self.clone();
        self.local.connect_activate(move |entry| match entry.kind {
            EntryKind::Parent => this.local_up(),
            EntryKind::Dir | EntryKind::Bucket => {
                let path = this.local_dir.borrow().join(&entry.name);
                this.local_cd(path);
            }
            EntryKind::File => this.upload(entry),
        });
        let this = self.clone();
        self.local.add_context_action(
            "open",
            "_Open",
            |_| true,
            move |entry| this.local_open(entry),
        );
        let this = self.clone();
        self.local
            .add_context_action("transfer", "_Transfer", is_file, move |entry| {
                this.upload(entry)
            });
        // Local files go to the trash, as in Files: recoverable, so no
        // confirmation.
        self.local.add_context_section();
        let this = self.clone();
        self.local.add_context_action(
            "trash",
            "Move to _Trash",
            |entry| matches!(entry.kind, EntryKind::File | EntryKind::Dir),
            move |entry| this.local_trash(entry),
        );
        let this = self.clone();
        self.local
            .connect_delete_key(move |entry| this.local_trash(entry));

        // Remote side.
        let this = self.clone();
        self.remote
            .up_button
            .connect_clicked(move |_| this.remote_up());
        let this = self.clone();
        self.remote
            .refresh_button
            .connect_clicked(move |_| this.remote_reload());
        let this = self.clone();
        self.remote
            .retry_button
            .connect_clicked(move |_| this.remote_reload());
        let this = self.clone();
        self.remote.connect_activate(move |entry| match entry.kind {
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
            EntryKind::File => this.download(entry),
        });
        let this = self.clone();
        self.remote
            .add_context_action("transfer", "_Transfer", is_file, move |entry| {
                this.download(entry)
            });
        // The destructive action goes last, in its own group.
        self.remote.add_context_section();
        let this = self.clone();
        self.remote.add_context_action(
            "delete",
            "_Delete",
            |entry| matches!(entry.kind, EntryKind::File | EntryKind::Dir),
            move |entry| this.remote_delete(entry),
        );
        let this = self.clone();
        self.remote
            .connect_delete_key(move |entry| this.remote_delete(entry));

        // Actions.
        let new_action = gio::SimpleAction::new("new-connection", None);
        let this = self.clone();
        new_action.connect_activate(move |_, _| this.show_wizard());
        self.window.add_action(&new_action);

        let this = self.clone();
        self.open_action.connect_activate(move |_, parameter| {
            if let Some(id) = parameter.and_then(|p| p.str()) {
                this.open_connection(id);
            }
        });
        self.window.add_action(&self.open_action);

        let this = self.clone();
        self.remove_action
            .connect_activate(move |_, _| this.confirm_remove_connection());
        self.window.add_action(&self.remove_action);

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

        let reload_action = gio::SimpleAction::new("reload", None);
        let this = self.clone();
        reload_action.connect_activate(move |_, _| {
            this.load_local();
            this.remote_reload();
        });
        self.window.add_action(&reload_action);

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
        self.load_local();
    }

    fn on_close_request(self: &Rc<Self>) -> glib::Propagation {
        let active = self.queue.active_count();
        if active == 0 || self.force_close.get() {
            return glib::Propagation::Proceed;
        }
        let body = if active == 1 {
            "1 transfer has not finished. It will be cancelled.".to_string()
        } else {
            format!("{active} transfers have not finished. They will be cancelled.")
        };
        let this = self.clone();
        self.confirm("Stop Transfers?", &body, "_Stop and Close", move || {
            this.queue.cancel_all();
            this.force_close.set(true);
            this.window.close();
        });
        glib::Propagation::Stop
    }

    fn refresh_target(self: &Rc<Self>, target: &Target) {
        match target {
            Target::Local(dir) => {
                if *self.local_dir.borrow() == *dir {
                    self.load_local_with(false);
                }
            }
            Target::Remote {
                connection,
                bucket,
                prefix,
            } => {
                let showing = {
                    let state = self.state.borrow();
                    state.conn.as_ref().is_some_and(|c| c.id == *connection)
                        && state.bucket.as_ref() == Some(bucket)
                        && state.prefix == *prefix
                };
                if showing {
                    self.remote_open_with(Some(bucket.clone()), prefix.clone(), true);
                }
            }
        }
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

    fn confirm(&self, heading: &str, body: &str, verb: &str, on_confirm: impl FnOnce() + 'static) {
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
    }

    // Local side.

    fn load_local(&self) {
        self.load_local_with(true);
    }

    /// Lists the local folder; `reset_scroll` is false for a background
    /// refresh that should not move the view.
    fn load_local_with(&self, reset_scroll: bool) {
        let dir = self.local_dir.borrow().clone();
        self.local.path_label.set_label(&display_path(&dir));
        self.local.path_label.set_tooltip_text(dir.to_str());
        let has_parent = dir.parent().is_some();
        self.local.up_button.set_sensitive(has_parent);
        match list_local(&dir, self.show_hidden.get()) {
            Ok(entries) => self.local.set_entries(entries, has_parent, reset_scroll),
            Err(error) => self
                .local
                .show_error("Could Not Open Folder", &error.to_string()),
        }
    }

    fn local_cd(&self, path: PathBuf) {
        *self.local_dir.borrow_mut() = path;
        self.load_local();
    }

    /// Opens a folder in the pane, or a file in its default app.
    fn local_open(&self, entry: Entry) {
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

    fn local_trash(self: &Rc<Self>, entry: Entry) {
        if !matches!(entry.kind, EntryKind::File | EntryKind::Dir) {
            return;
        }
        let dir = self.local_dir.borrow().clone();
        let file = gio::File::for_path(dir.join(&entry.name));
        let this = self.clone();
        file.trash_async(
            glib::Priority::DEFAULT,
            gio::Cancellable::NONE,
            move |result| {
                match result {
                    Ok(()) => this.toast(&format!("“{}” moved to trash", entry.name)),
                    Err(error) => this.alert("Could Not Move to Trash", error.message()),
                }
                this.refresh_target(&Target::Local(dir));
            },
        );
    }

    fn local_up(&self) {
        let parent = self.local_dir.borrow().parent().map(Path::to_path_buf);
        if let Some(parent) = parent {
            self.local_cd(parent);
        }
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
        }
        self.open_action.set_state(&id.to_variant());
        self.remove_action.set_enabled(true);
        self.title.set_subtitle(&conn.name);
        self.remote.heading.set_label(&conn.name);
        self.remote_open(conn.bucket, String::new());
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
        self.remove_action.set_enabled(false);
        self.title.set_subtitle("");
        self.remote.heading.set_label("Remote");
        self.remote.path_label.set_label("");
        self.remote.up_button.set_sensitive(false);
        self.remote.refresh_button.set_sensitive(false);
        self.remote.stack.set_visible_child_name("no-connection");
    }

    fn confirm_remove_connection(self: &Rc<Self>) {
        let Some(conn) = self.state.borrow().conn.clone() else {
            return;
        };
        let this = self.clone();
        self.confirm(
            "Remove Connection?",
            &format!(
                "“{}” will be removed from Cubeta. Your AWS CLI configuration is not changed.",
                conn.name
            ),
            "_Remove",
            move || {
                let next = {
                    let mut config = this.config.borrow_mut();
                    config.connections.retain(|c| c.id != conn.id);
                    config.last_connection = None;
                    config.connections.first().map(|c| c.id.clone())
                };
                this.save_config();
                this.rebuild_connections_menu();
                match next {
                    Some(id) => this.open_connection(&id),
                    None => this.show_no_connection(),
                }
            },
        );
    }

    // Remote side.

    fn update_remote_location(&self) {
        let state = self.state.borrow();
        let path = match &state.bucket {
            Some(bucket) => format!("s3://{bucket}/{}", state.prefix),
            None => "All Buckets".to_string(),
        };
        self.remote.path_label.set_label(&path);
        self.remote.path_label.set_tooltip_text(Some(&path));
        self.remote.up_button.set_sensitive(state.has_parent());
        self.remote.refresh_button.set_sensitive(true);
    }

    fn remote_open(self: &Rc<Self>, bucket: Option<String>, prefix: String) {
        self.remote_open_with(bucket, prefix, false);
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
        self.remote_open(bucket, prefix);
    }

    fn remote_up(self: &Rc<Self>) {
        let (bucket, prefix, fixed_bucket) = {
            let state = self.state.borrow();
            let fixed = state.conn.as_ref().is_some_and(|c| c.bucket.is_some());
            (state.bucket.clone(), state.prefix.clone(), fixed)
        };
        if !prefix.is_empty() {
            let trimmed = prefix.trim_end_matches('/');
            let parent = match trimmed.rfind('/') {
                Some(index) => trimmed[..=index].to_string(),
                None => String::new(),
            };
            self.remote_open(bucket, parent);
        } else if bucket.is_some() && !fixed_bucket {
            self.remote_open(None, String::new());
        }
    }

    // Transfers. They all go through the queue.

    fn set_busy(&self, delta: i32) {
        let count = self.busy.get().saturating_add_signed(delta);
        self.busy.set(count);
        self.busy_spinner.set_visible(count > 0);
    }

    fn replace_or_run(&self, exists: bool, name: &str, run: impl FnOnce() + 'static) {
        if exists {
            self.confirm(
                "Replace File?",
                &format!("A file named “{name}” already exists. Replacing it will overwrite its contents."),
                "_Replace",
                run,
            );
        } else {
            run();
        }
    }

    /// What the remote side shows now: connection id, bucket, prefix and the
    /// client for that bucket.
    fn remote_location(&self) -> Option<(String, String, String, Client)> {
        let state = self.state.borrow();
        let connection = state.conn.as_ref()?.id.clone();
        let (bucket, client) = state.client_for_bucket()?;
        Some((connection, bucket, state.prefix.clone(), client))
    }

    fn download(self: &Rc<Self>, entry: Entry) {
        let Some((_, bucket, prefix, client)) = self.remote_location() else {
            return;
        };
        let dir = self.local_dir.borrow().clone();
        let dest = dir.join(&entry.name);
        let spec = JobSpec {
            client,
            detail: format!("s3://{bucket}/{prefix} → {}", display_path(&dir)),
            operation: Operation::Download {
                key: format!("{prefix}{}", entry.name),
                bucket,
                dest: dest.clone(),
            },
            name: entry.name.clone(),
            target: Target::Local(dir),
        };
        let queue = self.queue.clone();
        self.replace_or_run(dest.exists(), &entry.name, move || queue.add(spec));
    }

    fn upload(self: &Rc<Self>, entry: Entry) {
        if self.state.borrow().conn.is_none() {
            self.toast("Add a connection to upload files");
            return;
        }
        let Some((connection, bucket, prefix, client)) = self.remote_location() else {
            self.toast("Open a bucket to upload files");
            return;
        };
        let dir = self.local_dir.borrow().clone();
        let path = dir.join(&entry.name);
        let (content_type, _) = gio::content_type_guess(Some(&path), None);
        let content_type = gio::content_type_get_mime_type(&content_type).map(|m| m.to_string());
        let spec = JobSpec {
            client,
            detail: format!("{} → s3://{bucket}/{prefix}", display_path(&dir)),
            operation: Operation::Upload {
                path,
                bucket: bucket.clone(),
                key: format!("{prefix}{}", entry.name),
                content_type,
            },
            name: entry.name.clone(),
            target: Target::Remote {
                connection,
                bucket,
                prefix,
            },
        };
        let exists = self.remote.contains_file(&entry.name);
        let queue = self.queue.clone();
        self.replace_or_run(exists, &entry.name, move || queue.add(spec));
    }

    fn remote_delete(self: &Rc<Self>, entry: Entry) {
        // At the bucket list there is nothing to delete: Cubeta does not
        // delete buckets.
        let Some((connection, bucket, prefix, client)) = self.remote_location() else {
            return;
        };
        let key = format!("{prefix}{}", entry.name);
        let folder = format!("{key}/");
        let list_client = client.clone();
        let list_bucket = bucket.clone();
        let file_keys = vec![key.clone()];
        let name = entry.name.clone();
        let spec = move |keys: Vec<String>| JobSpec {
            client: client.clone(),
            detail: format!("s3://{bucket}/{key}"),
            operation: Operation::Delete {
                bucket: bucket.clone(),
                keys,
            },
            name: name.clone(),
            target: Target::Remote {
                connection: connection.clone(),
                bucket: bucket.clone(),
                prefix: prefix.clone(),
            },
        };

        match entry.kind {
            EntryKind::File => {
                let job = spec(file_keys);
                let queue = self.queue.clone();
                self.confirm(
                    "Delete File?",
                    &format!(
                        "“{}” will be permanently deleted from the bucket.",
                        entry.name
                    ),
                    "_Delete",
                    move || queue.add(job),
                );
            }
            EntryKind::Dir => {
                // List everything inside first, so the confirmation can say
                // how much will be deleted.
                self.set_busy(1);
                let this = self.clone();
                glib::spawn_future_local(async move {
                    let listed = s3::runtime()
                        .spawn(s3::list_keys(list_client, list_bucket, folder))
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                    this.set_busy(-1);
                    let keys = match listed {
                        Ok(keys) => keys,
                        Err(error) => {
                            this.alert("Could Not Delete Folder", &error);
                            return;
                        }
                    };
                    let name = &entry.name;
                    let body = match keys.iter().filter(|k| !k.ends_with('/')).count() {
                        0 => format!("“{name}” will be permanently deleted from the bucket."),
                        1 => format!(
                            "“{name}” and the file in it will be permanently deleted from the bucket."
                        ),
                        n => format!(
                            "“{name}” and the {n} files in it will be permanently deleted from the bucket."
                        ),
                    };
                    let mut job = spec(keys);
                    job.detail.push('/');
                    let queue = this.queue.clone();
                    this.confirm("Delete Folder?", &body, "_Delete", move || queue.add(job));
                });
            }
            EntryKind::Bucket | EntryKind::Parent => {}
        }
    }
}

fn is_file(entry: &Entry) -> bool {
    entry.kind == EntryKind::File
}

fn display_path(path: &Path) -> String {
    let home = glib::home_dir();
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

fn list_local(dir: &Path, show_hidden: bool) -> std::io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name().to_string_lossy().to_string();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        // Follow symlinks so linked folders behave like folders.
        let Ok(metadata) = std::fs::metadata(item.path()).or_else(|_| item.metadata()) else {
            continue;
        };
        let modified = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64);
        entries.push(Entry {
            name,
            kind: if metadata.is_dir() {
                EntryKind::Dir
            } else {
                EntryKind::File
            },
            size: Some(metadata.len()),
            modified,
        });
    }
    Ok(entries)
}
