//! Session hooks for the ulw workflows (`docs/cleanroom/specs/ulw-loop-and-continuation.md`):
//!
//! - [`UlwLoopExtension`] (factory `ulw-loop`, §3): continues an open `mhc ulw-loop` run after a
//!   clean turn, reminds a mid-turn steer of the open run, shows the `ulw-loop` footer label,
//!   reports run completion and applies `OMO_ULW_LOOP_STEER: {...}` prompt directives in process
//!   through `maho_ulw_loop::steer::directive`;
//! - [`PlanContinuationExtension`] (factory `ulw-execute-continuation`, §4): continues an open
//!   ulw-execute plan from `.omo/boulder.json`.
//!
//! Both only read the on-disk state; the `mhc ulw-loop` CLI and the skills own every write. The one
//! exception is [`evidence`]: at session start the `ulw-loop` hook deletes expired QA evidence.

pub mod boulder;
pub mod checklist;
pub mod evidence;
pub mod footer;
pub mod plan_continuation;
pub mod plan_state;
pub mod session;

pub use plan_continuation::PlanContinuationExtension;
pub use session::UlwLoopExtension;

use maho_ext_api::{ExtensionApi, ExtensionContext};
use std::sync::Arc;

fn sender(api: &ExtensionApi) -> Arc<ExtensionApi> {
    Arc::new(ExtensionApi::new(
        api.registered.clone(),
        api.profile.clone(),
        api.events.clone(),
        api.runtime.clone(),
    ))
}

fn log_info(ctx: &ExtensionContext, message: &str) {
    if let Some(logger) = &ctx.logger {
        logger.info(message, None);
    }
}

fn log_warn(ctx: &ExtensionContext, message: &str) {
    match &ctx.logger {
        Some(logger) => logger.warn(message, None),
        None => maho_ext_api::diagnostic(message),
    }
}
