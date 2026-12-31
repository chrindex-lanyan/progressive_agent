#![deny(unsafe_code)]
//! Remote Linux workspace helper binary (`pa-helper`).
//!
//! Only supported on Linux remote SSH targets; non-Linux hosts compile a minimal
//! stub so workspace checks (`cargo check/clippy/test --workspace`) stay uniform.

#[cfg(target_os = "linux")]
mod fs_ops;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod mounts;
#[cfg(target_os = "linux")]
mod proc_ops;
#[cfg(target_os = "linux")]
mod search;
#[cfg(target_os = "linux")]
mod shell;

#[cfg(target_os = "linux")]
fn main() {
    linux::run();
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("pa-helper is only supported on Linux remote workspace targets");
    std::process::exit(1);
}
