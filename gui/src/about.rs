//! Native `AdwAboutDialog`, opened from the primary menu.

use adw::prelude::*;

use crate::constants::APP_ID;

pub fn present(parent: &impl IsA<gtk::Widget>) {
    let about = adw::AboutDialog::builder()
        .application_name("Open Webcam Studio")
        .application_icon(APP_ID)
        .version(shared::version::VERSION)
        .comments("Hardware-accelerated webcam studio for Linux (fork of vinoOpenEffects)")
        .developer_name("David Garfias")
        .developers(["David Garfias"])
        .copyright(
            "© 2026 David Garfias\nForked from vinoOpenEffects © 2026 Karan Shukla\nBased on openeffects © Aryan Kushwaha and contributors",
        )
        .license_type(gtk::License::Gpl30)
        .website("https://github.com/dgarfias/openwebcamstudio")
        .issue_url("https://github.com/dgarfias/openwebcamstudio/issues")
        .build();

    about.add_credit_section(
        Some("Upstream Projects"),
        &[
            "Karan Shukla (vinoOpenEffects) https://github.com/karanshukla/vinoOpenEffects",
            "Aryan Kushwaha (openeffects) https://github.com/funinkina/openeffects",
        ],
    );
    about.add_link(
        "vinoOpenEffects (upstream fork)",
        "https://github.com/karanshukla/vinoOpenEffects",
    );
    about.add_link(
        "openeffects (original)",
        "https://github.com/funinkina/openeffects",
    );

    about.present(Some(parent));
}
