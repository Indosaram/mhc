//! Switches that turn the OmO-derived workflow layer off (`docs/configuration.md`).
//!
//! The layer is the ultrawork engine, the ulw-loop and plan continuations, the claim-receipt check
//! and the skill pointers. Each component also has its own `<name>-disabled` flag and the legacy
//! hidden alias `omo-senpi-<name>-disabled`.

use maho_ext_api::{ExtensionRuntime, FlagValue};

/// Hidden flag that turns the whole workflow layer off.
pub const GLOBAL_DISABLE_FLAG: &str = "maho-omo-disabled";
/// Environment switch for the workflow layer; only the exact value `1` counts.
pub const GLOBAL_DISABLE_ENV: &str = "OMO_SENPI_DISABLED";
/// Legacy alias of [`crate::DISABLE_FLAG`].
pub const LEGACY_ULTRAWORK_DISABLE_FLAG: &str = "omo-senpi-ultrawork-disabled";

/// True when the environment value switches the layer off.
pub fn global_env_value_disables(value: Option<&str>) -> bool {
    value == Some("1")
}

/// True when [`GLOBAL_DISABLE_ENV`] is set to `1` in this process.
pub fn global_env_disables() -> bool {
    global_env_value_disables(std::env::var(GLOBAL_DISABLE_ENV).ok().as_deref())
}

/// True when any of `names` is set to `true` on the runtime.
pub fn any_flag_on(runtime: &ExtensionRuntime, names: &[&str]) -> bool {
    names
        .iter()
        .any(|name| matches!(runtime.get_flag(name), Some(FlagValue::Boolean(true))))
}

/// True when the global flag or the global environment switch is on.
pub fn workflow_layer_disabled(runtime: &ExtensionRuntime) -> bool {
    global_env_disables() || any_flag_on(runtime, &[GLOBAL_DISABLE_FLAG])
}

/// True when the component is off: one of its own flags, or the global switch.
pub fn component_disabled(runtime: &ExtensionRuntime, flags: &[&str]) -> bool {
    workflow_layer_disabled(runtime) || any_flag_on(runtime, flags)
}
