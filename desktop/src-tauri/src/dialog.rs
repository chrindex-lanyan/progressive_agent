//! Native dialogs for file save, copyable errors and no-tray quit confirmation.
//!
//! On Linux these call GTK3 directly on the main thread (using the same `gtk`
//! crate Tauri already links), avoiding both Tauri IPC registration and the
//! `g_idle_add` main-thread deadlock of wrapper crates inside synchronous
//! WebKitGTK callbacks such as `on_download`.

use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
pub fn choose_save_path(
    window: Option<&tauri::WebviewWindow>,
    suggested_name: &str,
    default_dir: Option<&Path>,
) -> Option<PathBuf> {
    use gtk::prelude::*;

    let parent = window.and_then(|win| win.gtk_window().ok());
    let dialog = gtk::FileChooserNative::new(
        Some("保存文件"),
        parent.as_ref(),
        gtk::FileChooserAction::Save,
        Some("保存"),
        Some("取消"),
    );
    dialog.set_do_overwrite_confirmation(true);
    dialog.set_current_name(suggested_name);
    if let Some(dir) = default_dir.filter(|path| path.is_dir()) {
        let _ = dialog.set_current_folder(dir);
    }
    let chosen = if dialog.run() == gtk::ResponseType::Accept {
        dialog.filename()
    } else {
        None
    };
    dialog.destroy();
    chosen
}

#[cfg(not(target_os = "linux"))]
pub fn choose_save_path(
    _window: Option<&tauri::WebviewWindow>,
    suggested_name: &str,
    default_dir: Option<&Path>,
) -> Option<PathBuf> {
    default_dir.map(|dir| dir.join(suggested_name))
}

#[cfg(target_os = "linux")]
pub fn show_error(
    window: Option<&tauri::WebviewWindow>,
    title: &str,
    message: &str,
    copy_label: Option<&str>,
    copy_value: Option<&str>,
) {
    use gtk::prelude::*;

    let parent = window.and_then(|win| win.gtk_window().ok());
    let dialog = gtk::Dialog::with_buttons(
        Some(title),
        parent.as_ref(),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        &[("关闭", gtk::ResponseType::Close)],
    );
    dialog.set_default_response(gtk::ResponseType::Close);
    dialog.set_resizable(false);

    let container = gtk::Box::new(gtk::Orientation::Vertical, 10);
    container.set_border_width(16);

    let label = gtk::Label::new(Some(message));
    label.set_selectable(true);
    label.set_line_wrap(true);
    label.set_max_width_chars(64);
    label.set_xalign(0.0);
    container.pack_start(&label, false, false, 0);

    if let Some(value) = copy_value.filter(|value| !value.is_empty()) {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let entry = gtk::Entry::new();
        entry.set_text(value);
        entry.set_editable(false);
        entry.set_hexpand(true);
        entry.set_width_chars(44);

        let button = gtk::Button::with_label(copy_label.unwrap_or("复制"));
        let copied_value = value.to_owned();
        button.connect_clicked(move |btn| {
            let clipboard = gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD);
            clipboard.set_text(&copied_value);
            clipboard.store();
            let primary = gtk::Clipboard::get(&gdk::SELECTION_PRIMARY);
            primary.set_text(&copied_value);
            btn.set_label("已复制");
        });

        row.pack_start(&entry, true, true, 0);
        row.pack_start(&button, false, false, 0);
        container.pack_start(&row, false, false, 0);
    }

    dialog.content_area().pack_start(&container, true, true, 0);
    dialog.show_all();
    let _ = dialog.run();
    // SAFETY: `dialog` is a locally owned modal widget whose nested run loop
    // has finished; GTK3 requires `gtk_widget_destroy` after `gtk_dialog_run`.
    unsafe {
        dialog.destroy();
    }
}

#[cfg(not(target_os = "linux"))]
pub fn show_error(
    _window: Option<&tauri::WebviewWindow>,
    title: &str,
    message: &str,
    _copy_label: Option<&str>,
    copy_value: Option<&str>,
) {
    if let Some(value) = copy_value {
        eprintln!("desktop: {title}: {message} ({value})");
    } else {
        eprintln!("desktop: {title}: {message}");
    }
}

#[cfg(target_os = "linux")]
pub fn confirm_quit_without_tray(window: Option<&tauri::WebviewWindow>) -> bool {
    use gtk::prelude::*;

    let parent = window.and_then(|win| win.gtk_window().ok());
    let dialog = gtk::MessageDialog::new(
        parent.as_ref(),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        gtk::MessageType::Warning,
        gtk::ButtonsType::None,
        "确认退出 Progressive Agent？",
    );
    dialog.set_secondary_text(Some(
        "当前未检测到可用系统托盘。关闭窗口将停止本地 Core 及正在运行的任务。",
    ));
    dialog.add_button("取消", gtk::ResponseType::Cancel);
    dialog.add_button("退出", gtk::ResponseType::Accept);
    dialog.set_default_response(gtk::ResponseType::Cancel);
    let confirmed = dialog.run() == gtk::ResponseType::Accept;
    // SAFETY: `dialog` is a locally owned modal widget whose nested run loop
    // has finished; GTK3 requires `gtk_widget_destroy` after `gtk_dialog_run`.
    unsafe {
        dialog.destroy();
    }
    confirmed
}

#[cfg(not(target_os = "linux"))]
pub fn confirm_quit_without_tray(_window: Option<&tauri::WebviewWindow>) -> bool {
    true
}
