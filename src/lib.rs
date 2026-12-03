pub mod agents;
pub mod assets;
pub mod assistant;
pub mod config;
pub mod correlate;
pub mod daemon;
pub mod doctor;
pub mod envvars;
pub mod git;
pub mod herdr;
pub mod home;
pub mod logging;
pub mod loops;
pub mod model;
pub mod orch;
pub mod procs;
pub mod providers;
pub mod setup;
pub mod store;
pub mod supervisor;
pub mod tui;
pub mod update;
pub mod usage;
pub mod version;

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
pub(crate) mod test_support;
