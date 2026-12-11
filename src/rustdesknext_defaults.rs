use base::config::keys::{
    OPTION_ENABLE_CHECK_UPDATE, OPTION_ENABLE_UDP_PUNCH, OPTION_HIDE_NETWORK_SETTINGS,
};
use hbb_common::config::{BUILTIN_SETTINGS, Config, DEFAULT_LOCAL_SETTINGS, DEFAULT_SETTINGS};

const RENDEZVOUS_SERVER: &str = "www.lyy9458.tech";
const SERVER_KEY: &str = "s2yrLUjoE+JW+VTAZT3UoBmq4TwSrHSo0kpvUX2nw1U=";

/// Seed the rustdeskNext deployment defaults before any option is read.
///
/// These are defaults only. Values already in the user's config, either from
/// the settings page or a custom client's `default-settings`, take precedence.
/// Change the constants above and rebuild to ship a different deployment, or
/// override the matching options in the client settings.
pub(crate) fn apply() {
    if let Ok(mut builtin) = BUILTIN_SETTINGS.write() {
        builtin
            .entry(OPTION_HIDE_NETWORK_SETTINGS.to_owned())
            .or_insert_with(|| "Y".to_owned());
    }
    if let Ok(mut defaults) = DEFAULT_LOCAL_SETTINGS.write() {
        defaults
            .entry(OPTION_ENABLE_CHECK_UPDATE.to_owned())
            .or_insert_with(|| "N".to_owned());
        defaults
            .entry(OPTION_ENABLE_UDP_PUNCH.to_owned())
            .or_insert_with(|| "Y".to_owned());
    }
    if let Ok(mut defaults) = DEFAULT_SETTINGS.write() {
        defaults
            .entry("custom-rendezvous-server".to_owned())
            .or_insert_with(|| RENDEZVOUS_SERVER.to_owned());
        defaults
            .entry("key".to_owned())
            .or_insert_with(|| SERVER_KEY.to_owned());
    }
    // rustdeskNext has no hbbr. Drop a relay left behind by an older config so
    // no session can be routed through one.
    if !Config::get_option("relay-server").is_empty() {
        Config::set_option("relay-server".to_owned(), String::new());
    }
    // Keep the desktop UI's option cache in sync when it was read before this
    // function ran.
    crate::ui_interface::refresh_options();
}
