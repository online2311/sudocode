//! Runs and goals count their results in the configuration directory of the user.
//! A test that begins one calls this first.
use std::sync::OnceLock;

pub fn use_own_config_home() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        let home = concat!(env!("CARGO_TARGET_TMPDIR"), "/config");
        std::env::set_var(runtime::config::GLOBAL_CONFIG_DIR_ENV, home);
    });
}
