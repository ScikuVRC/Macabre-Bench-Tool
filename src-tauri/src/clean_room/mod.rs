//! Isolated clean-room preflight and crash classification.
//!
//! Written from `docs/clean-room-spec.md`, OS/API semantics, `runner/CONTRACT.md`,
//! Gate Rubric v3, and Meridian's `KvReceipt` / `frames.csv` contracts.
//! Default runs still use the legacy preflight and audit paths. Set
//! `MERIDIAN_CLEAN_ROOM_SHADOW=1` to run clean-room checks beside them and
//! print a privacy-safe stderr comparison.

#![allow(dead_code)]

mod capability;
mod capture;
mod crash;
mod preflight;
mod receipt;
mod gates;
mod mesh;
mod rt;
mod sync;
mod shadow;
mod topology;
mod cli;

pub(crate) use crash::extract_crash_summary;
pub(crate) use rt::parse_mothercore_rt;
pub(crate) use shadow::{
    maybe_shadow_audit, maybe_shadow_crash, maybe_shadow_preflight, read_frames_csv_beside as shadow_frames_csv,
    shadow_enabled, LegacyAuditView, LegacyFindingView,
};
pub use cli::audit_cli_main;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod cli_tests;
