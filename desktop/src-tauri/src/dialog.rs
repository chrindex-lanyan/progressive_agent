//! Native dialogs for file save, copyable errors and no-tray quit confirmation.
//!
//! On Linux these call GTK3 directly on the main thread (using the same `gtk`
//! crate Tauri already links), avoiding both Tauri IPC registration and the
//! `g_idle_add` main-thread deadlock of wrapper crates inside synchronous
//! WebKitGTK callbacks such as `on_download`.

#[cfg(not(windows))]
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

#[cfg(windows)]
mod win32 {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{GlobalFree, HWND};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
    };
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetSaveFileNameW, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_DEFBUTTON2, MB_ICONERROR, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MB_YESNO,
        MessageBoxW,
    };

    const CF_UNICODETEXT: u32 = 13;

    fn to_wide_null(text: &str) -> Vec<u16> {
        let mut out: Vec<u16> = text.encode_utf16().filter(|&ch| ch != 0).collect();
        out.push(0);
        out
    }

    fn owner_hwnd(window: Option<&tauri::WebviewWindow>) -> HWND {
        window
            .and_then(|win| win.hwnd().ok())
            .map(|hwnd| hwnd.0)
            .unwrap_or(std::ptr::null_mut())
    }

    fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
        let wide = to_wide_null(text);
        let bytes = wide.len().saturating_mul(std::mem::size_of::<u16>());
        // SAFETY: Standard Win32 clipboard ownership sequence. Global memory is
        // freed on error or owned by the system once `SetClipboardData` succeeds.
        unsafe {
            // Prepare the payload before touching the clipboard so allocation or
            // lock failures leave the user's existing clipboard contents intact.
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if hmem.is_null() {
                return false;
            }
            let ptr = GlobalLock(hmem).cast::<u16>();
            if ptr.is_null() {
                GlobalFree(hmem);
                return false;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            GlobalUnlock(hmem);
            let mut opened = false;
            for _ in 0..10 {
                if OpenClipboard(hwnd) != 0 {
                    opened = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if !opened {
                GlobalFree(hmem);
                return false;
            }
            if EmptyClipboard() == 0 {
                let _ = CloseClipboard();
                GlobalFree(hmem);
                return false;
            }
            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                let _ = CloseClipboard();
                GlobalFree(hmem);
                return false;
            }
            // `SetClipboardData` transferred ownership of `hmem` to the system.
            CloseClipboard() != 0
        }
    }

    fn sanitize_windows_filename(name: &str) -> String {
        let mut cleaned = String::with_capacity(name.len());
        for ch in name.chars() {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                cleaned.push('_');
            } else {
                cleaned.push(ch);
            }
        }
        let trimmed = cleaned.trim_end_matches([' ', '.']);
        if trimmed.is_empty() {
            "download".to_owned()
        } else {
            trimmed.to_owned()
        }
    }

    pub fn choose_save_path(
        window: Option<&tauri::WebviewWindow>,
        suggested_name: &str,
        default_dir: Option<&Path>,
    ) -> Option<PathBuf> {
        const MAX_CHARS: usize = 4096;
        let safe_name = sanitize_windows_filename(suggested_name);
        let mut buffer = vec![0u16; MAX_CHARS];
        let initial_name: Vec<u16> = safe_name
            .encode_utf16()
            .filter(|&ch| ch != 0)
            .take(MAX_CHARS - 1)
            .collect();
        buffer[..initial_name.len()].copy_from_slice(&initial_name);

        let initial_dir: Option<Vec<u16>> = default_dir.filter(|path| path.is_dir()).map(|dir| {
            let mut wide: Vec<u16> = dir
                .as_os_str()
                .encode_wide()
                .filter(|&ch| ch != 0)
                .collect();
            wide.push(0);
            wide
        });
        let title = to_wide_null("保存文件");
        // SAFETY: Zero-initialized OPENFILENAMEW populated with valid UTF-16 pointers
        // whose backing allocations remain alive across the synchronous dialog call.
        let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = owner_hwnd(window);
        ofn.lpstrFile = buffer.as_mut_ptr();
        ofn.nMaxFile = buffer.len() as u32;
        ofn.lpstrInitialDir = initial_dir
            .as_ref()
            .map_or(std::ptr::null(), |wide| wide.as_ptr());
        ofn.lpstrTitle = title.as_ptr();
        ofn.Flags = OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_HIDEREADONLY;

        // SAFETY: `ofn` points to valid mutable/immutable buffers for the call duration.
        if unsafe { GetSaveFileNameW(&mut ofn) } == 0 {
            return None;
        }
        let len = buffer
            .iter()
            .position(|&ch| ch == 0)
            .unwrap_or(buffer.len());
        if len == 0 {
            return None;
        }
        Some(PathBuf::from(OsString::from_wide(&buffer[..len])))
    }

    pub fn show_error(
        window: Option<&tauri::WebviewWindow>,
        title: &str,
        message: &str,
        copy_label: Option<&str>,
        copy_value: Option<&str>,
    ) {
        let hwnd = owner_hwnd(window);
        let title_w = to_wide_null(title);
        if let Some(value) = copy_value.filter(|v| !v.is_empty()) {
            let label = copy_label.unwrap_or("信息");
            let body = format!("{message}\n\n点击“是”可将（{label}）复制到剪贴板。");
            let body_w = to_wide_null(&body);
            // SAFETY: NUL-terminated UTF-16 buffers live across synchronous `MessageBoxW`.
            let choice = unsafe {
                MessageBoxW(
                    hwnd,
                    body_w.as_ptr(),
                    title_w.as_ptr(),
                    MB_ICONERROR | MB_YESNO | MB_SETFOREGROUND,
                )
            };
            if choice == IDYES && !copy_text_to_clipboard(hwnd, value) {
                let fail_title = to_wide_null("复制失败");
                let fail_body =
                    to_wide_null(&format!("无法将（{label}）写入系统剪贴板，请稍后重试。"));
                // SAFETY: NUL-terminated UTF-16 buffers live across synchronous `MessageBoxW`.
                unsafe {
                    MessageBoxW(
                        hwnd,
                        fail_body.as_ptr(),
                        fail_title.as_ptr(),
                        MB_ICONERROR | MB_OK | MB_SETFOREGROUND,
                    );
                }
            }
        } else {
            let body_w = to_wide_null(message);
            // SAFETY: NUL-terminated UTF-16 buffers live across synchronous `MessageBoxW`.
            unsafe {
                MessageBoxW(
                    hwnd,
                    body_w.as_ptr(),
                    title_w.as_ptr(),
                    MB_ICONERROR | MB_OK | MB_SETFOREGROUND,
                );
            }
        }
    }

    pub fn confirm_quit_without_tray(window: Option<&tauri::WebviewWindow>) -> bool {
        let hwnd = owner_hwnd(window);
        let title_w = to_wide_null("确认退出 Progressive Agent");
        let body_w = to_wide_null(
            "当前未检测到可用系统托盘。关闭窗口将停止本地 Core 及正在运行的任务。\n\n确认退出吗？",
        );
        // SAFETY: NUL-terminated UTF-16 buffers live across synchronous `MessageBoxW`.
        unsafe {
            MessageBoxW(
                hwnd,
                body_w.as_ptr(),
                title_w.as_ptr(),
                MB_ICONWARNING | MB_YESNO | MB_DEFBUTTON2 | MB_SETFOREGROUND,
            ) == IDYES
        }
    }
}

#[cfg(windows)]
pub use win32::{choose_save_path, confirm_quit_without_tray, show_error};

#[cfg(not(any(target_os = "linux", windows)))]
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

#[cfg(not(any(target_os = "linux", windows)))]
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

#[cfg(not(any(target_os = "linux", windows)))]
pub fn confirm_quit_without_tray(_window: Option<&tauri::WebviewWindow>) -> bool {
    true
}
