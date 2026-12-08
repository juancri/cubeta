//! The "New Connection" wizard: sign-in method → details → bucket and name.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use crate::config::{self, Connection, Credentials};
use crate::s3;

fn non_empty(text: glib::GString) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn next_button(label: &str) -> gtk::Button {
    gtk::Button::builder()
        .label(label)
        .use_underline(true)
        .css_classes(["suggested-action"])
        .build()
}

fn page(
    title: &str,
    content: &adw::PreferencesPage,
    action: Option<&gtk::Button>,
) -> adw::NavigationPage {
    let header = adw::HeaderBar::new();
    if let Some(action) = action {
        header.pack_end(action);
    }
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(content));
    adw::NavigationPage::builder()
        .title(title)
        .child(&toolbar)
        .build()
}

fn default_name(conn: &Connection) -> String {
    if let Some(bucket) = &conn.bucket {
        return bucket.clone();
    }
    if let Some(endpoint) = &conn.endpoint {
        let host = endpoint.split("://").nth(1).unwrap_or(endpoint);
        return host.split(['/', ':']).next().unwrap_or(host).to_string();
    }
    match &conn.credentials {
        Credentials::Profile { profile } => format!("AWS ({profile})"),
        Credentials::Keys { .. } => "Amazon S3".to_string(),
    }
}

pub fn present(parent: &impl IsA<gtk::Widget>, on_added: impl Fn(Connection) + 'static) {
    let profiles = config::aws_profiles();

    let dialog = adw::Dialog::builder()
        .title("New Connection")
        .content_width(480)
        .content_height(620)
        .build();
    let nav = adw::NavigationView::new();
    dialog.set_child(Some(&nav));

    // Page 1: how to sign in. Each option goes straight to the next page.
    let use_profile = Rc::new(Cell::new(false));
    let method_row = |title: &str, subtitle: &str, icon: &str| {
        let row = adw::ActionRow::builder()
            .title(title)
            .subtitle(subtitle)
            .activatable(true)
            .build();
        row.add_prefix(&gtk::Image::from_icon_name(icon));
        row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
        row
    };
    let profile_row = method_row(
        "AWS CLI Profile",
        "Use the credentials configured for the AWS CLI in ~/.aws",
        "utilities-terminal-symbolic",
    );
    let keys_row = method_row(
        "Access Keys",
        "Enter an access key ID and secret access key",
        "dialog-password-symbolic",
    );
    if profiles.is_empty() {
        profile_row.set_sensitive(false);
        profile_row.set_subtitle("No profiles found in ~/.aws");
    }

    let intro = adw::StatusPage::builder()
        .icon_name("network-server-symbolic")
        .title("Connect to S3")
        .description("Browse and transfer files in Amazon S3 or any S3-compatible service")
        .css_classes(["compact"])
        .build();
    let intro_group = adw::PreferencesGroup::new();
    intro_group.add(&intro);
    let method_group = adw::PreferencesGroup::builder().title("Sign In").build();
    method_group.add(&profile_row);
    method_group.add(&keys_row);
    let method_content = adw::PreferencesPage::new();
    method_content.add(&intro_group);
    method_content.add(&method_group);
    let method_page = page("New Connection", &method_content, None);

    // Page 2: credentials and server.
    let profile_names: Vec<&str> = profiles.iter().map(String::as_str).collect();
    let profile_combo = adw::ComboRow::builder()
        .title("Profile")
        .model(&gtk::StringList::new(&profile_names))
        .build();
    let profile_group = adw::PreferencesGroup::builder()
        .title("AWS CLI Profile")
        .build();
    profile_group.add(&profile_combo);

    let key_id_row = adw::EntryRow::builder().title("Access Key ID").build();
    let secret_row = adw::PasswordEntryRow::builder()
        .title("Secret Access Key")
        .build();
    let keys_group = adw::PreferencesGroup::builder()
        .title("Access Keys")
        .build();
    keys_group.add(&key_id_row);
    keys_group.add(&secret_row);

    let region_row = adw::EntryRow::builder().title("Region").build();
    let endpoint_row = adw::EntryRow::builder()
        .title("Endpoint URL")
        .input_purpose(gtk::InputPurpose::Url)
        .build();
    let server_group = adw::PreferencesGroup::builder()
        .title("Server")
        .description(
            "Both are optional. Leave the endpoint empty for Amazon S3, or set it \
             for S3-compatible services such as MinIO or Cloudflare R2.",
        )
        .build();
    server_group.add(&region_row);
    server_group.add(&endpoint_row);

    let details_content = adw::PreferencesPage::new();
    details_content.add(&profile_group);
    details_content.add(&keys_group);
    details_content.add(&server_group);
    let next2 = next_button("_Next");
    let details_page = page("Credentials", &details_content, Some(&next2));

    // Page 3: bucket and name.
    let name_row = adw::EntryRow::builder().title("Name").build();
    let name_group = adw::PreferencesGroup::builder().title("Connection").build();
    name_group.add(&name_row);

    let bucket_row = adw::EntryRow::builder().title("Bucket").build();
    let bucket_group = adw::PreferencesGroup::builder()
        .title("Bucket")
        .description("Optional. Leave it empty to browse all your buckets.")
        .build();
    bucket_group.add(&bucket_row);

    let buckets_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    let available_group = adw::PreferencesGroup::builder()
        .title("Available Buckets")
        .build();
    available_group.add(&buckets_list);

    let bucket_content = adw::PreferencesPage::new();
    bucket_content.add(&name_group);
    bucket_content.add(&bucket_group);
    bucket_content.add(&available_group);
    let add_button = next_button("_Add");
    let bucket_page = page("Bucket", &bucket_content, Some(&add_button));

    nav.add(&method_page);

    // Builds the connection from whatever has been entered so far.
    let draft: Rc<dyn Fn() -> Connection> = Rc::new({
        let use_profile = use_profile.clone();
        let profile_combo = profile_combo.clone();
        let key_id_row = key_id_row.clone();
        let secret_row = secret_row.clone();
        let region_row = region_row.clone();
        let endpoint_row = endpoint_row.clone();
        let bucket_row = bucket_row.clone();
        let name_row = name_row.clone();
        move || {
            let credentials = if use_profile.get() {
                let profile = profile_combo
                    .selected_item()
                    .and_downcast::<gtk::StringObject>()
                    .map(|s| s.string().to_string())
                    .unwrap_or_else(|| "default".into());
                Credentials::Profile { profile }
            } else {
                Credentials::Keys {
                    access_key_id: key_id_row.text().trim().to_string(),
                    secret_access_key: secret_row.text().trim().to_string(),
                }
            };
            Connection {
                id: glib::uuid_string_random().to_string(),
                name: name_row.text().trim().to_string(),
                credentials,
                region: non_empty(region_row.text()),
                endpoint: non_empty(endpoint_row.text()),
                bucket: non_empty(bucket_row.text()),
                history: Vec::new(),
            }
        }
    });

    // The second page needs both keys when signing in with access keys.
    let update_next2 = Rc::new({
        let next2 = next2.clone();
        let use_profile = use_profile.clone();
        let key_id_row = key_id_row.clone();
        let secret_row = secret_row.clone();
        move || {
            let ready = use_profile.get()
                || (!key_id_row.text().trim().is_empty() && !secret_row.text().trim().is_empty());
            next2.set_sensitive(ready);
        }
    });
    for editable in [
        key_id_row.upcast_ref::<gtk::Editable>(),
        secret_row.upcast_ref(),
    ] {
        let update = update_next2.clone();
        editable.connect_changed(move |_| update());
    }

    // Page 1 → page 2, showing only the fields for the chosen method.
    let choose_method = Rc::new({
        let nav = nav.clone();
        let details_page = details_page.clone();
        let use_profile = use_profile.clone();
        let key_id_row = key_id_row.clone();
        let profile_combo = profile_combo.clone();
        move |profile: bool| {
            use_profile.set(profile);
            profile_group.set_visible(profile);
            keys_group.set_visible(!profile);
            update_next2();
            nav.push(&details_page);
            if profile {
                profile_combo.grab_focus();
            } else {
                key_id_row.grab_focus();
            }
        }
    });
    let choose = choose_method.clone();
    profile_row.connect_activated(move |_| choose(true));
    keys_row.connect_activated(move |_| choose_method(false));

    endpoint_row.connect_changed(|row| row.remove_css_class("error"));

    // Lists buckets to check the credentials and to offer a choice.
    let generation = Rc::new(Cell::new(0u32));
    let auto_name = Rc::new(RefCell::new(String::new()));
    let load_buckets = {
        let buckets_list = buckets_list.clone();
        let bucket_row = bucket_row.clone();
        let generation = generation.clone();
        move |conn: Connection| {
            generation.set(generation.get() + 1);
            let current = generation.get();
            buckets_list.remove_all();
            let loading = adw::ActionRow::builder().title("Loading buckets…").build();
            loading.add_prefix(&adw::Spinner::new());
            buckets_list.append(&loading);

            let buckets_list = buckets_list.clone();
            let bucket_row = bucket_row.clone();
            let generation = generation.clone();
            glib::spawn_future_local(async move {
                let result = s3::runtime()
                    .spawn(async move {
                        let client = s3::client(&conn).await;
                        s3::bucket_names(&client).await
                    })
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                if generation.get() != current {
                    return;
                }
                buckets_list.remove_all();
                match result {
                    Ok(names) if names.is_empty() => {
                        buckets_list
                            .append(&adw::ActionRow::builder().title("No buckets found").build());
                    }
                    Ok(names) => {
                        for name in names {
                            let row = adw::ActionRow::builder()
                                .title(glib::markup_escape_text(&name))
                                .activatable(true)
                                .build();
                            row.add_prefix(&gtk::Image::from_icon_name("folder-remote-symbolic"));
                            let bucket_row = bucket_row.clone();
                            row.connect_activated(move |_| bucket_row.set_text(&name));
                            buckets_list.append(&row);
                        }
                    }
                    Err(error) => {
                        let row = adw::ActionRow::builder()
                            .title("Could Not List Buckets")
                            .subtitle(format!(
                                "{}\nYou can still type a bucket name above.",
                                glib::markup_escape_text(&error)
                            ))
                            .subtitle_selectable(true)
                            .build();
                        row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
                        buckets_list.append(&row);
                    }
                }
            });
        }
    };

    // Keeps the suggested name in step with the inputs until the person
    // types their own.
    let refresh_name = {
        let draft = draft.clone();
        let name_row = name_row.clone();
        let auto_name = auto_name.clone();
        move || {
            let current = name_row.text();
            if current.is_empty() || current == *auto_name.borrow() {
                let suggested = default_name(&draft());
                name_row.set_text(&suggested);
                *auto_name.borrow_mut() = suggested;
            }
        }
    };
    bucket_row.connect_changed({
        let refresh_name = refresh_name.clone();
        move |_| refresh_name()
    });
    name_row.connect_changed({
        let add_button = add_button.clone();
        move |row| add_button.set_sensitive(!row.text().trim().is_empty())
    });

    // Page 2 → page 3.
    next2.connect_clicked({
        let nav = nav.clone();
        let draft = draft.clone();
        move |_| {
            if let Some(endpoint) = non_empty(endpoint_row.text())
                && !(endpoint.starts_with("https://") || endpoint.starts_with("http://"))
            {
                endpoint_row.add_css_class("error");
                endpoint_row.grab_focus();
                return;
            }
            refresh_name();
            nav.push(&bucket_page);
            load_buckets(draft());
        }
    });

    add_button.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            on_added(draft());
            dialog.close();
        }
    });

    dialog.present(Some(parent));
}
