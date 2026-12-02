//! VectorCraft native Android tablet shell.

pub mod files;
pub mod stylus;

#[cfg(target_os = "android")]
mod jni_bridge;
#[cfg(target_os = "android")]
mod shell;
