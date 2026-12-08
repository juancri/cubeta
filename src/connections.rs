//! The connections manager: lists the saved connections to add, edit or
//! remove them.

use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use crate::config::{self, Connection, Credentials};
use crate::wizard;

/// How the manager reads and changes the saved connections.
pub struct Handlers {
    pub list: Box<dyn Fn() -> Vec<Connection>>,
    /// Adds a connection, or replaces the one with the same id.
    pub save: Box<dyn Fn(Connection)>,
    pub remove: Box<dyn Fn(&str)>,
}

struct Manager {
    dialog: adw::Dialog,
    nav: adw::NavigationView,
    list: gtk::ListBox,
    stack: gtk::Stack,
    handlers: Handlers,
}

pub fn present(parent: &impl IsA<gtk::Widget>, handlers: Handlers) {
    let dialog = adw::Dialog::builder()
        .title("Connections")
        .content_width(520)
        .content_height(600)
        .build();
    let nav = adw::NavigationView::new();
    dialog.set_child(Some(&nav));

    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    let group = adw::PreferencesGroup::builder()
        .description("Select a connection to edit or remove it.")
        .build();
    group.add(&list);
    let content = adw::PreferencesPage::new();
    content.add(&group);

    let add_button = gtk::Button::builder()
        .label("_Add Connection")
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill", "suggested-action"])
        .build();
    let empty = adw::StatusPage::builder()
        .icon_name("network-server-symbolic")
        .title("No Connections")
        .description("Add an S3 connection to browse your buckets")
        .child(&add_button)
        .build();

    let stack = gtk::Stack::new();
    stack.add_named(&content, Some("list"));
    stack.add_named(&empty, Some("empty"));

    let new_button = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text("New Connection")
        .build();
    let header = adw::HeaderBar::new();
    header.pack_start(&new_button);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&stack));
    nav.add(
        &adw::NavigationPage::builder()
            .title("Connections")
            .child(&toolbar)
            .build(),
    );

    let manager = Rc::new(Manager {
        dialog: dialog.clone(),
        nav,
        list,
        stack,
        handlers,
    });
    for button in [&new_button, &add_button] {
        let manager = manager.clone();
        button.connect_clicked(move |_| manager.add());
    }
    manager.refresh();
    dialog.present(Some(parent));
}

/// "AWS CLI profile “jc” · temp.example.com", for the list.
fn summary(conn: &Connection) -> String {
    let mut parts = vec![match &conn.credentials {
        Credentials::Profile { profile } => format!("AWS CLI profile “{profile}”"),
        Credentials::Keys { .. } => "Access keys".to_string(),
    }];
    if let Some(endpoint) = &conn.endpoint {
        parts.push(endpoint.clone());
    }
    parts.push(match &conn.bucket {
        Some(bucket) => format!("Bucket {bucket}"),
        None => "All buckets".to_string(),
    });
    parts.join(" · ")
}

fn non_empty(text: glib::GString) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

impl Manager {
    fn refresh(self: &Rc<Self>) {
        self.list.remove_all();
        let connections = (self.handlers.list)();
        self.stack
            .set_visible_child_name(if connections.is_empty() {
                "empty"
            } else {
                "list"
            });
        for conn in connections {
            let row = adw::ActionRow::builder()
                .title(glib::markup_escape_text(&conn.name))
                .subtitle(glib::markup_escape_text(&summary(&conn)))
                .activatable(true)
                .build();
            row.add_prefix(&gtk::Image::from_icon_name("network-server-symbolic"));
            row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
            let manager = self.clone();
            row.connect_activated(move |_| manager.edit(conn.clone()));
            self.list.append(&row);
        }
    }

    fn add(self: &Rc<Self>) {
        let manager = self.clone();
        wizard::present(&self.dialog, move |conn| {
            (manager.handlers.save)(conn);
            manager.refresh();
        });
    }

    fn confirm_remove(self: &Rc<Self>, conn: &Connection) {
        let dialog = adw::AlertDialog::new(
            Some("Remove Connection?"),
            Some(&format!(
                "“{}” will be removed from Cubeta. Your AWS CLI configuration and the \
                 bucket are not changed.",
                conn.name
            )),
        );
        dialog.add_responses(&[("cancel", "_Cancel"), ("remove", "_Remove")]);
        dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let manager = self.clone();
        let id = conn.id.clone();
        dialog.connect_response(Some("remove"), move |_, _| {
            (manager.handlers.remove)(&id);
            manager.nav.pop();
            manager.refresh();
        });
        dialog.present(Some(&self.dialog));
    }

    /// Shows a page with every setting of `conn`.
    fn edit(self: &Rc<Self>, conn: Connection) {
        let name_row = adw::EntryRow::builder()
            .title("Name")
            .text(&conn.name)
            .build();
        let name_group = adw::PreferencesGroup::new();
        name_group.add(&name_row);

        // Sign in: a profile from ~/.aws or access keys.
        let mut profiles = config::aws_profiles();
        let (is_profile, profile, key_id, secret) = match &conn.credentials {
            Credentials::Profile { profile } => {
                (true, profile.clone(), String::new(), String::new())
            }
            Credentials::Keys {
                access_key_id,
                secret_access_key,
            } => (
                false,
                String::new(),
                access_key_id.clone(),
                secret_access_key.clone(),
            ),
        };
        // Keep a profile that is no longer in ~/.aws selectable.
        if is_profile && !profiles.contains(&profile) {
            profiles.push(profile.clone());
        }
        let method_row = adw::ComboRow::builder()
            .title("Sign In With")
            .model(&gtk::StringList::new(&["AWS CLI Profile", "Access Keys"]))
            .selected(if is_profile { 0 } else { 1 })
            .build();
        let names: Vec<&str> = profiles.iter().map(String::as_str).collect();
        let profile_row = adw::ComboRow::builder()
            .title("Profile")
            .model(&gtk::StringList::new(&names))
            .selected(profiles.iter().position(|p| *p == profile).unwrap_or(0) as u32)
            .build();
        let key_id_row = adw::EntryRow::builder()
            .title("Access Key ID")
            .text(&key_id)
            .build();
        let secret_row = adw::PasswordEntryRow::builder()
            .title("Secret Access Key")
            .text(&secret)
            .build();
        let sign_in_group = adw::PreferencesGroup::builder().title("Sign In").build();
        sign_in_group.add(&method_row);
        sign_in_group.add(&profile_row);
        sign_in_group.add(&key_id_row);
        sign_in_group.add(&secret_row);

        let region_row = adw::EntryRow::builder()
            .title("Region")
            .text(conn.region.as_deref().unwrap_or(""))
            .build();
        let endpoint_row = adw::EntryRow::builder()
            .title("Endpoint URL")
            .text(conn.endpoint.as_deref().unwrap_or(""))
            .input_purpose(gtk::InputPurpose::Url)
            .build();
        let server_group = adw::PreferencesGroup::builder()
            .title("Server")
            .description("Optional. Leave the endpoint empty for Amazon S3.")
            .build();
        server_group.add(&region_row);
        server_group.add(&endpoint_row);

        let bucket_row = adw::EntryRow::builder()
            .title("Bucket")
            .text(conn.bucket.as_deref().unwrap_or(""))
            .build();
        let bucket_group = adw::PreferencesGroup::builder()
            .title("Bucket")
            .description("Optional. Leave it empty to browse all your buckets.")
            .build();
        bucket_group.add(&bucket_row);

        let remove_button = gtk::Button::builder()
            .label("_Remove Connection")
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["pill", "destructive-action"])
            .build();
        let remove_group = adw::PreferencesGroup::new();
        remove_group.add(&remove_button);

        let content = adw::PreferencesPage::new();
        content.add(&name_group);
        content.add(&sign_in_group);
        content.add(&server_group);
        content.add(&bucket_group);
        content.add(&remove_group);

        let save_button = gtk::Button::builder()
            .label("_Save")
            .use_underline(true)
            .css_classes(["suggested-action"])
            .build();
        let header = adw::HeaderBar::new();
        header.pack_end(&save_button);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&content));
        let page = adw::NavigationPage::builder()
            .title(glib::markup_escape_text(&conn.name))
            .child(&toolbar)
            .build();

        // Show the fields of the chosen method, and allow saving only when
        // what is needed is there.
        let validate = Rc::new({
            let method_row = method_row.clone();
            let profile_row = profile_row.clone();
            let key_id_row = key_id_row.clone();
            let secret_row = secret_row.clone();
            let name_row = name_row.clone();
            let save_button = save_button.clone();
            let has_profiles = !profiles.is_empty();
            move || {
                let use_profile = method_row.selected() == 0;
                profile_row.set_visible(use_profile);
                key_id_row.set_visible(!use_profile);
                secret_row.set_visible(!use_profile);
                let credentials_ok = if use_profile {
                    has_profiles
                } else {
                    !key_id_row.text().trim().is_empty() && !secret_row.text().trim().is_empty()
                };
                save_button.set_sensitive(credentials_ok && !name_row.text().trim().is_empty());
            }
        });
        validate();
        {
            let validate = validate.clone();
            method_row.connect_selected_notify(move |_| validate());
        }
        for editable in [
            name_row.upcast_ref::<gtk::Editable>(),
            key_id_row.upcast_ref(),
            secret_row.upcast_ref(),
        ] {
            let validate = validate.clone();
            editable.connect_changed(move |_| validate());
        }
        endpoint_row.connect_changed(|row| row.remove_css_class("error"));

        let manager = self.clone();
        let original = conn.clone();
        save_button.connect_clicked(move |_| {
            let endpoint = non_empty(endpoint_row.text());
            if let Some(endpoint) = &endpoint
                && !(endpoint.starts_with("https://") || endpoint.starts_with("http://"))
            {
                endpoint_row.add_css_class("error");
                endpoint_row.grab_focus();
                return;
            }
            let credentials = if method_row.selected() == 0 {
                Credentials::Profile {
                    profile: profile_row
                        .selected_item()
                        .and_downcast::<gtk::StringObject>()
                        .map(|s| s.string().to_string())
                        .unwrap_or_else(|| "default".into()),
                }
            } else {
                Credentials::Keys {
                    access_key_id: key_id_row.text().trim().to_string(),
                    secret_access_key: secret_row.text().trim().to_string(),
                }
            };
            let bucket = non_empty(bucket_row.text());
            // Recent locations from another server or bucket would not open.
            let same_place =
                endpoint == original.endpoint && (bucket.is_none() || bucket == original.bucket);
            let updated = Connection {
                id: original.id.clone(),
                name: name_row.text().trim().to_string(),
                credentials,
                region: non_empty(region_row.text()),
                endpoint,
                bucket,
                history: if same_place {
                    original.history.clone()
                } else {
                    Vec::new()
                },
            };
            (manager.handlers.save)(updated);
            manager.nav.pop();
            manager.refresh();
        });

        let manager = self.clone();
        remove_button.connect_clicked(move |_| manager.confirm_remove(&conn));

        self.nav.push(&page);
    }
}
