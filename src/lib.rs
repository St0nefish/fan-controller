//! fan-controller: config-driven fan control that always fails safe to the
//! firmware's automatic fan control. See docs/design.md.

pub mod backend;
pub mod config;
pub mod control;
pub mod curve;
pub mod daemon;
pub mod identify;
pub mod metrics;
pub mod notify;
pub mod nvidia;
pub mod probe;
pub mod runner;
pub mod sensors;
pub mod sysfs;
