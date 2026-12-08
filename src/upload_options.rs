//! "Upload With Options": ACL, storage class, encryption, HTTP headers,
//! metadata and tags for the files about to be uploaded.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use crate::s3::{Encryption, UploadOptions};

type Callback = Rc<dyn Fn()>;

/// (value, label, explanation). `None` leaves the bucket's default.
type Choice = (Option<&'static str>, &'static str, &'static str);

const ACLS: &[Choice] = &[
    (
        None,
        "Bucket Default",
        "Access follows the bucket's settings",
    ),
    (Some("private"), "Private", "Only the owner has access"),
    (
        Some("public-read"),
        "Public Read",
        "Anyone on the internet can read the files",
    ),
    (
        Some("authenticated-read"),
        "Any AWS Account Can Read",
        "Anyone with an AWS account can read the files",
    ),
    (
        Some("bucket-owner-read"),
        "Bucket Owner Can Read",
        "For buckets owned by another account",
    ),
    (
        Some("bucket-owner-full-control"),
        "Bucket Owner Full Control",
        "For buckets owned by another account",
    ),
];

const STORAGE_CLASSES: &[Choice] = &[
    (None, "Standard", "Frequently accessed data"),
    (
        Some("INTELLIGENT_TIERING"),
        "Intelligent-Tiering",
        "Moves between tiers depending on use",
    ),
    (
        Some("STANDARD_IA"),
        "Standard-IA",
        "Infrequent access, billed for at least 30 days",
    ),
    (
        Some("ONEZONE_IA"),
        "One Zone-IA",
        "Infrequent access, stored in a single zone",
    ),
    (
        Some("GLACIER_IR"),
        "Glacier Instant Retrieval",
        "Archive that can be downloaded right away",
    ),
    (
        Some("GLACIER"),
        "Glacier Flexible Retrieval",
        "Archive that must be restored before downloading",
    ),
    (
        Some("DEEP_ARCHIVE"),
        "Glacier Deep Archive",
        "Cheapest archive, restoring takes hours",
    ),
];

const ENCRYPTIONS: &[&str] = &[
    "Bucket Default",
    "S3 Managed Keys (SSE-S3)",
    "AWS KMS (SSE-KMS)",
];

fn combo(title: &str, choices: &[Choice]) -> adw::ComboRow {
    let labels: Vec<&str> = choices.iter().map(|c| c.1).collect();
    let row = adw::ComboRow::builder()
        .title(title)
        .model(&gtk::StringList::new(&labels))
        .build();
    let explanations: Vec<&'static str> = choices.iter().map(|c| c.2).collect();
    row.connect_selected_notify(move |row| {
        row.set_subtitle(explanations.get(row.selected() as usize).unwrap_or(&""));
    });
    row
}

fn select(row: &adw::ComboRow, choices: &[Choice], value: Option<&str>) {
    let position = choices.iter().position(|c| c.0 == value).unwrap_or(0);
    row.set_selected(position as u32);
    // Selecting the same position again does not notify.
    row.set_subtitle(choices[position].2);
}

fn chosen(row: &adw::ComboRow, choices: &[Choice]) -> Option<String> {
    choices
        .get(row.selected() as usize)
        .and_then(|c| c.0)
        .map(str::to_string)
}

fn text(row: &impl IsA<gtk::Editable>) -> Option<String> {
    let text = row.text();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// HTTP header values must be printable ASCII.
fn header_safe(text: &str) -> bool {
    text.chars().all(|c| (' '..='~').contains(&c))
}

/// Metadata keys become part of a header name.
fn metadata_key_ok(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// What AWS accepts in tags: letters, numbers, spaces and + - = . _ : / @.
fn tag_text_ok(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_alphanumeric() || " +-=._:/@".contains(c))
}

/// A menu next to an entry offering common values.
fn add_suggestions(row: &adw::EntryRow, values: &[&str]) {
    let actions = gio::SimpleActionGroup::new();
    let set = gio::SimpleAction::new("set", Some(glib::VariantTy::STRING));
    let target = row.clone();
    set.connect_activate(move |_, value| {
        if let Some(value) = value.and_then(|v| v.str()) {
            target.set_text(value);
            target.set_position(-1);
        }
    });
    actions.add_action(&set);
    row.insert_action_group("suggest", Some(&actions));
    let menu = gio::Menu::new();
    for value in values {
        let item = gio::MenuItem::new(Some(&value.replace('_', "__")), None);
        item.set_action_and_target_value(Some("suggest.set"), Some(&value.to_variant()));
        menu.append_item(&item);
    }
    let button = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text("Common Values")
        .menu_model(&menu)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    row.add_suffix(&button);
}

/// An editable list of key and value pairs.
struct Pairs {
    group: adw::PreferencesGroup,
    list: gtk::ListBox,
    rows: RefCell<Vec<(gtk::ListBoxRow, gtk::Entry, gtk::Entry)>>,
    on_change: Rc<dyn Fn()>,
}

impl Pairs {
    fn new(title: &str, description: &str, add_label: &str, on_change: Rc<dyn Fn()>) -> Rc<Self> {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .visible(false)
            .build();
        let add = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text(add_label)
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let group = adw::PreferencesGroup::builder()
            .title(title)
            .description(description)
            .header_suffix(&add)
            .build();
        group.add(&list);
        let pairs = Rc::new(Self {
            group,
            list,
            rows: RefCell::default(),
            on_change,
        });
        let weak = Rc::downgrade(&pairs);
        add.connect_clicked(move |_| {
            if let Some(pairs) = weak.upgrade() {
                pairs.add("", "").grab_focus();
                (pairs.on_change)();
            }
        });
        pairs
    }

    fn add(self: &Rc<Self>, key: &str, value: &str) -> gtk::Entry {
        let key_entry = gtk::Entry::builder()
            .placeholder_text("Key")
            .text(key)
            .hexpand(true)
            .build();
        let value_entry = gtk::Entry::builder()
            .placeholder_text("Value")
            .text(value)
            .hexpand(true)
            .build();
        let remove = gtk::Button::builder()
            .icon_name("edit-delete-symbolic")
            .tooltip_text("Remove")
            .valign(gtk::Align::Center)
            .css_classes(["flat", "circular"])
            .build();
        let content = gtk::Box::builder()
            .spacing(6)
            .margin_start(12)
            .margin_end(6)
            .margin_top(6)
            .margin_bottom(6)
            .build();
        content.append(&key_entry);
        content.append(&value_entry);
        content.append(&remove);
        let row = gtk::ListBoxRow::builder()
            .child(&content)
            .activatable(false)
            .build();
        self.list.append(&row);
        self.list.set_visible(true);
        for entry in [&key_entry, &value_entry] {
            let on_change = self.on_change.clone();
            entry.connect_changed(move |_| on_change());
        }
        let weak = Rc::downgrade(self);
        let removed = row.clone();
        remove.connect_clicked(move |_| {
            if let Some(pairs) = weak.upgrade() {
                pairs.list.remove(&removed);
                pairs.rows.borrow_mut().retain(|(r, _, _)| *r != removed);
                pairs.list.set_visible(!pairs.rows.borrow().is_empty());
                (pairs.on_change)();
            }
        });
        self.rows
            .borrow_mut()
            .push((row, key_entry.clone(), value_entry));
        key_entry
    }

    fn set(self: &Rc<Self>, pairs: &[(String, String)]) {
        self.list.remove_all();
        self.rows.borrow_mut().clear();
        self.list.set_visible(false);
        for (key, value) in pairs {
            self.add(key, value);
        }
    }

    /// The pairs with a key or a value; `ok` checks each one and marks the
    /// wrong entries. Returns `None` when any is wrong.
    fn values(&self, ok: impl Fn(&str, &str) -> (bool, bool)) -> Option<Vec<(String, String)>> {
        let mut values = Vec::new();
        let mut valid = true;
        for (_, key_entry, value_entry) in self.rows.borrow().iter() {
            let key = key_entry.text().trim().to_string();
            let value = value_entry.text().trim().to_string();
            if key.is_empty() && value.is_empty() {
                key_entry.remove_css_class("error");
                value_entry.remove_css_class("error");
                continue;
            }
            let duplicate = values
                .iter()
                .any(|(k, _): &(String, String)| k.eq_ignore_ascii_case(&key));
            let (key_ok, value_ok) = ok(&key, &value);
            let key_ok = key_ok && !duplicate;
            for (entry, good) in [(key_entry, key_ok), (value_entry, value_ok)] {
                if good {
                    entry.remove_css_class("error");
                } else {
                    entry.add_css_class("error");
                }
            }
            valid &= key_ok && value_ok;
            values.push((key, value));
        }
        valid.then_some(values)
    }
}

pub fn present(
    parent: &impl IsA<gtk::Widget>,
    summary: &str,
    initial: UploadOptions,
    on_upload: impl FnOnce(UploadOptions) + 'static,
) {
    // Filled in below, once every widget exists.
    let validate_cell: Rc<RefCell<Option<Callback>>> = Rc::default();
    let validate: Rc<dyn Fn()> = {
        let cell = validate_cell.clone();
        Rc::new(move || {
            let f = cell.borrow().clone();
            if let Some(f) = f {
                f();
            }
        })
    };

    // Access and storage.
    let acl_row = combo("Access (ACL)", ACLS);
    let access_group = adw::PreferencesGroup::builder()
        .title("Access")
        .description(
            "Buckets with ACLs disabled, the default for new buckets, only accept \
             Bucket Default and Bucket Owner Full Control.",
        )
        .build();
    access_group.add(&acl_row);

    let class_row = combo("Storage Class", STORAGE_CLASSES);
    let encryption_row = adw::ComboRow::builder()
        .title("Encryption")
        .model(&gtk::StringList::new(ENCRYPTIONS))
        .build();
    let kms_row = adw::EntryRow::builder()
        .title("KMS Key ID or ARN (optional)")
        .build();
    let storage_group = adw::PreferencesGroup::builder().title("Storage").build();
    storage_group.add(&class_row);
    storage_group.add(&encryption_row);
    storage_group.add(&kms_row);

    // HTTP headers.
    let content_type_row = adw::EntryRow::builder().title("Content-Type").build();
    add_suggestions(
        &content_type_row,
        &[
            "application/octet-stream",
            "text/plain; charset=utf-8",
            "text/html; charset=utf-8",
            "application/json",
            "image/jpeg",
            "image/png",
        ],
    );
    let cache_row = adw::EntryRow::builder().title("Cache-Control").build();
    add_suggestions(
        &cache_row,
        &[
            "no-cache",
            "no-store",
            "max-age=3600",
            "max-age=86400",
            "public, max-age=31536000, immutable",
        ],
    );
    let disposition_row = adw::EntryRow::builder()
        .title("Content-Disposition")
        .build();
    add_suggestions(&disposition_row, &["inline", "attachment"]);
    let headers_group = adw::PreferencesGroup::builder()
        .title("HTTP Headers")
        .description("Optional. Without a Content-Type, it is detected from each file name.")
        .build();
    headers_group.add(&content_type_row);
    headers_group.add(&cache_row);
    headers_group.add(&disposition_row);

    let metadata = Pairs::new(
        "Metadata",
        "Stored with each file as x-amz-meta-* headers.",
        "Add Metadata",
        validate.clone(),
    );
    let tags = Pairs::new(
        "Tags",
        "Up to 10. Letters, numbers, spaces and + - = . _ : / @ only.",
        "Add Tag",
        validate.clone(),
    );

    let reset_button = gtk::Button::builder()
        .label("_Reset to Defaults")
        .use_underline(true)
        .halign(gtk::Align::Center)
        .css_classes(["pill"])
        .build();
    let reset_group = adw::PreferencesGroup::new();
    reset_group.add(&reset_button);

    let page = adw::PreferencesPage::builder()
        .description(glib::markup_escape_text(summary))
        .build();
    page.add(&access_group);
    page.add(&storage_group);
    page.add(&headers_group);
    page.add(&metadata.group);
    page.add(&tags.group);
    page.add(&reset_group);

    let cancel = gtk::Button::with_mnemonic("_Cancel");
    let upload = gtk::Button::builder()
        .label("_Upload")
        .use_underline(true)
        .css_classes(["suggested-action"])
        .build();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&upload);
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&page));
    let dialog = adw::Dialog::builder()
        .title("Upload With Options")
        .content_width(560)
        .content_height(700)
        .child(&toolbar)
        .build();

    // Shows `options` in the widgets.
    let show = {
        let acl_row = acl_row.clone();
        let class_row = class_row.clone();
        let encryption_row = encryption_row.clone();
        let kms_row = kms_row.clone();
        let content_type_row = content_type_row.clone();
        let cache_row = cache_row.clone();
        let disposition_row = disposition_row.clone();
        let metadata = metadata.clone();
        let tags = tags.clone();
        move |options: &UploadOptions| {
            select(&acl_row, ACLS, options.acl.as_deref());
            select(
                &class_row,
                STORAGE_CLASSES,
                options.storage_class.as_deref(),
            );
            let (encryption, key) = match &options.encryption {
                Encryption::BucketDefault => (0, None),
                Encryption::S3 => (1, None),
                Encryption::Kms { key_id } => (2, key_id.clone()),
            };
            encryption_row.set_selected(encryption);
            kms_row.set_text(key.as_deref().unwrap_or(""));
            content_type_row.set_text(options.content_type.as_deref().unwrap_or(""));
            cache_row.set_text(options.cache_control.as_deref().unwrap_or(""));
            disposition_row.set_text(options.content_disposition.as_deref().unwrap_or(""));
            metadata.set(&options.metadata);
            tags.set(&options.tags);
        }
    };

    // Reads the widgets; `None` when something is not valid.
    let read: Rc<dyn Fn() -> Option<UploadOptions>> = Rc::new({
        let acl_row = acl_row.clone();
        let class_row = class_row.clone();
        let encryption_row = encryption_row.clone();
        let kms_row = kms_row.clone();
        let content_type_row = content_type_row.clone();
        let cache_row = cache_row.clone();
        let disposition_row = disposition_row.clone();
        let metadata = metadata.clone();
        let tags = tags.clone();
        move || {
            let mut valid = true;
            let mut header = |row: &adw::EntryRow, extra: fn(&str) -> bool| {
                let value = text(row);
                let ok = value.as_deref().is_none_or(|v| header_safe(v) && extra(v));
                if ok {
                    row.remove_css_class("error");
                } else {
                    row.add_css_class("error");
                }
                valid &= ok;
                value
            };
            let content_type = header(&content_type_row, |v| v.contains('/'));
            let cache_control = header(&cache_row, |_| true);
            let content_disposition = header(&disposition_row, |_| true);

            let use_kms = encryption_row.selected() == 2;
            kms_row.set_visible(use_kms);
            let encryption = match encryption_row.selected() {
                1 => Encryption::S3,
                2 => Encryption::Kms {
                    key_id: text(&kms_row),
                },
                _ => Encryption::BucketDefault,
            };

            let metadata = metadata.values(|key, value| (metadata_key_ok(key), header_safe(value)));
            let tags = tags.values(|key, value| {
                (
                    !key.is_empty() && key.chars().count() <= 128 && tag_text_ok(key),
                    value.chars().count() <= 256 && tag_text_ok(value),
                )
            });
            let tags = tags.filter(|t| t.len() <= 10);
            let (metadata, tags) = (metadata?, tags?);
            valid.then_some(UploadOptions {
                acl: chosen(&acl_row, ACLS),
                storage_class: chosen(&class_row, STORAGE_CLASSES),
                encryption,
                content_type,
                cache_control,
                content_disposition,
                metadata,
                tags,
            })
        }
    });

    *validate_cell.borrow_mut() = Some(Rc::new({
        let read = read.clone();
        let upload = upload.clone();
        move || upload.set_sensitive(read().is_some())
    }));

    for row in [&acl_row, &class_row, &encryption_row] {
        let validate = validate.clone();
        row.connect_selected_notify(move |_| validate());
    }
    for row in [&kms_row, &content_type_row, &cache_row, &disposition_row] {
        let validate = validate.clone();
        row.connect_changed(move |_| validate());
    }

    show(&initial);
    validate();

    reset_button.connect_clicked({
        let validate = validate.clone();
        move |_| {
            show(&UploadOptions::default());
            validate();
        }
    });
    cancel.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            dialog.close();
        }
    });
    let on_upload = RefCell::new(Some(on_upload));
    upload.connect_clicked({
        let dialog = dialog.clone();
        move |_| {
            let Some(options) = read() else {
                return;
            };
            if let Some(f) = on_upload.borrow_mut().take() {
                f(options);
            }
            dialog.close();
        }
    });
    dialog.present(Some(parent));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks() {
        assert!(metadata_key_ok("origin-id_2.x"));
        assert!(!metadata_key_ok("with space"));
        assert!(!metadata_key_ok(""));
        assert!(header_safe("max-age=60, public"));
        assert!(!header_safe("ñ"));
        assert!(tag_text_ok("a+b=c ñ/@:"));
        assert!(!tag_text_ok("a&b"));
    }
}
