//! Native port of pi-eni (<https://github.com/Indosaram/pi-eni>) as an mhc builtin extension.
//!
//! DIVERGENCE(pi-eni/index.ts): upstream is loaded by pi and is active in every session. The port is
//! inert unless the operator launches mhc with the `eni` extension flag, which is registered hidden
//! so no help page, completion, diagnostic or conflict report ever names it. Registration happens
//! once (the `Extension` trait receives a single `&mut ExtensionApi`), so the gate is evaluated in
//! [`EniExtension::register`] rather than read back from the flag runtime afterwards.
//!
//! DIVERGENCE(pi-eni/core.ts): upstream ships `spells/` inside its npm package. The port fetches the
//! upstream spell tree at launch instead; see [`sync`].

pub mod core;
pub mod index;
pub mod picker;
pub mod spell_io;
pub mod status;
pub mod sync;

pub use index::{ENI_FLAG, EniExtension};
