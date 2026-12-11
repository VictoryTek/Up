use adw::prelude::*;
use gettextrs::gettext;

/// Present the application preferences dialog anchored at `parent`.
///
/// "Update Warnings" sets the checks made before Update All.
pub fn show_preferences_dialog(parent: &impl IsA<gtk::Widget>) {
    let dialog = adw::PreferencesDialog::new();
    dialog.set_title(&gettext("Preferences"));

    let page = adw::PreferencesPage::builder()
        .title(gettext("General"))
        .icon_name("preferences-system-symbolic")
        .build();

    page.add(&warnings_group());
    dialog.add(&page);
    dialog.present(Some(parent));
}

fn warnings_group() -> adw::PreferencesGroup {
    let group = adw::PreferencesGroup::builder()
        .title(gettext("Update Warnings"))
        .build();
    let config = crate::config::load_config();

    let battery = adw::SpinRow::with_range(0.0, 100.0, 5.0);
    battery.set_title(&gettext("Low battery warning (%)"));
    battery.set_subtitle(&gettext(
        "Warn below this charge when on battery; 0 turns it off",
    ));
    battery.set_value(f64::from(config.battery_warn_percent));
    battery.connect_value_notify(|row| {
        save_setting(|cfg| cfg.battery_warn_percent = row.value() as u8);
    });
    group.add(&battery);

    let metered = adw::SwitchRow::builder()
        .title(gettext("Metered connection warning"))
        .subtitle(gettext(
            "Ask before downloading updates on a metered connection",
        ))
        .active(config.warn_metered)
        .build();
    metered.connect_active_notify(|row| {
        save_setting(|cfg| cfg.warn_metered = row.is_active());
    });
    group.add(&metered);

    group
}

fn save_setting(change: impl FnOnce(&mut crate::config::AppConfig)) {
    let mut cfg = crate::config::load_config();
    change(&mut cfg);
    let _ = crate::config::save_config(&cfg);
}
