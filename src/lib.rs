//! `selkies-qemu`: Pure-Rust QEMU D-Bus and FreeRDP bridge to Selkies.

pub mod automation;
pub mod automation_perception;
pub mod automation_plan;
pub mod checkpoints;
pub mod config;
pub mod dbus;
pub mod fastframe;
pub mod files_api;
pub mod gamepad;
pub mod human_input;
pub mod keymap;
pub mod mobile_console;
pub mod panel_idfb;
pub mod qga;
pub mod qmp;
pub mod rdp;
pub mod selkies;
pub mod types;
pub mod ui_proxy;
pub mod usbredir;
pub mod wayland;
pub mod x11_resize;
