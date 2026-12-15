mod config;
mod conflicts;
mod connections;
mod details;
mod pane;
mod plan;
mod queue;
mod s3;
mod upload_options;
mod window;
mod wizard;

use adw::prelude::*;
use gtk::{gio, glib};

const APP_ID: &str = "io.github.juancri.Cubeta";

fn main() -> glib::ExitCode {
    glib::set_application_name("Cubeta");
    // Icons under /io/github/juancri/Cubeta/icons, found by the icon theme
    // through the application's resource base path.
    gtk::gio::resources_register_include!("cubeta.gresource").expect("bundled resources");

    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_startup(|app| {
        load_css();
        setup_actions(app);
    });
    app.connect_activate(|app| {
        if let Some(window) = app.active_window() {
            window.present();
            return;
        }
        window::Window::new(app).present();
    });
    app.run()
}

/// The selected row of the list without keyboard focus is shown in grey,
/// so it is clear which side the keyboard acts on.
const CSS: &str = "
columnview.file-list:not(:focus-within) > listview > row:selected {
  background-color: alpha(currentColor, 0.1);
}
";

fn load_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(CSS);
    gtk::style_context_add_provider_for_display(
        &gtk::gdk::Display::default().expect("no display"),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

fn setup_actions(app: &adw::Application) {
    let quit = gio::ActionEntry::builder("quit")
        // Closing the windows, rather than quitting outright, lets them stop
        // their transfers and clean up first.
        .activate(|app: &adw::Application, _, _| {
            for window in app.windows() {
                window.close();
            }
        })
        .build();
    let about = gio::ActionEntry::builder("about")
        .activate(|app: &adw::Application, _, _| {
            let dialog = adw::AboutDialog::builder()
                .application_name("Cubeta")
                .application_icon(APP_ID)
                .developer_name("JC Olivares")
                .developers(["JC Olivares https://github.com/juancri"])
                .copyright("© 2026 JC Olivares")
                .website("https://github.com/juancri/cubeta")
                .issue_url("https://github.com/juancri/cubeta/issues")
                .version(env!("CARGO_PKG_VERSION"))
                .comments("Browse Amazon S3 and S3-compatible storage")
                .license_type(gtk::License::Gpl30)
                .build();
            dialog.present(app.active_window().as_ref());
        })
        .build();
    app.add_action_entries([quit, about]);

    app.set_accels_for_action("app.quit", &["<Ctrl>q"]);
    app.set_accels_for_action("window.close", &["<Ctrl>w"]);
    app.set_accels_for_action("win.new-connection", &["<Ctrl>n"]);
    app.set_accels_for_action("win.show-hidden", &["<Ctrl>h"]);
    app.set_accels_for_action("win.reload", &["F5", "<Ctrl>r"]);
    app.set_accels_for_action("win.upload", &["<Ctrl>u"]);
    app.set_accels_for_action("win.upload-with-options", &["<Ctrl><Shift>u"]);
    app.set_accels_for_action("win.download", &["<Ctrl>d"]);
    app.set_accels_for_action("win.new-folder", &["<Ctrl><Shift>n"]);
    app.set_accels_for_action("win.edit-location", &["<Ctrl>l"]);
    app.set_accels_for_action("win.go-back", &["<Alt>Left"]);
    app.set_accels_for_action("win.go-up", &["<Alt>Up"]);
}
