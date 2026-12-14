#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    #[cfg(target_os = "linux")]
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none()
        && std::env::var_os("WAYLAND_DISPLAY").is_some()
    {
        // SAFETY: Called at process entry before any threads or GTK/WebKitGTK
        // subsystems are initialized. Mitigates WebKitGTK 4.1 DMABUF compositing
        // corruption on Wayland while still honoring explicit user overrides.
        unsafe {
            std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        }
    }
    progressive_agent_desktop::run();
}
