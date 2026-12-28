//! A single desktop preference shared by the WebUI and the native recovery menu.

use super::{ShellState, dialog, shell};
use shell::GraphicsMode;
use tauri::WebviewWindow;

type ModeResult = Result<GraphicsMode, &'static str>;

pub(super) fn saved(state: &ShellState) -> ModeResult {
    let dir = state.data_dir().ok_or("无法定位 PA 数据目录。")?;
    shell::load_graphics_mode(&dir).map_err(|error| {
        state.log("error", &format!("read graphics mode: {error}"));
        "无法读取图形模式，请重新选择。"
    })
}

pub(super) fn update_script(result: ModeResult) -> String {
    let patch = match result {
        Ok(mode) => serde_json::json!({"mode": mode, "error": null}),
        Err(error) => serde_json::json!({"error": error}),
    };
    format!(
        "if(window.__PA_WEBKIT_GRAPHICS__){{Object.assign(window.__PA_WEBKIT_GRAPHICS__, {patch});window.dispatchEvent(new Event('pa-graphics-changed'));}}"
    )
}

pub(super) fn save(
    state: &ShellState,
    window: Option<&WebviewWindow>,
    mode: GraphicsMode,
) -> ModeResult {
    let result = state
        .data_dir()
        .ok_or("无法定位 PA 数据目录。")
        .and_then(|dir| {
            shell::save_graphics_mode(&dir, mode)
                .map(|()| mode)
                .map_err(|error| {
                    state.log("error", &format!("save graphics mode: {error}"));
                    "无法保存图形模式，请检查 PA 数据目录的写入权限。"
                })
        });
    if let Some(window) = window {
        let _ = window.eval(update_script(result));
    }
    result
}

/// This dialog must work even if WebKit cannot draw the main window.
pub(super) fn choose(state: &ShellState, window: Option<&WebviewWindow>) {
    use gtk::ResponseType;
    use gtk::prelude::*;

    let choices = [
        (GraphicsMode::Auto, "自动"),
        (GraphicsMode::Shm, "兼容加速（SHM）"),
        (GraphicsMode::Software, "软件渲染"),
    ];
    let parent = window
        .and_then(|win| win.gtk_window().ok())
        .filter(|w| w.is_visible());
    let picker = gtk::MessageDialog::new(
        parent.as_ref(),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        gtk::MessageType::Question,
        gtk::ButtonsType::None,
        "图形模式",
    );
    let current = saved(state);
    let note = match current {
        Ok(_) if state.graphics.overridden => {
            "环境变量优先。选择后自动保存，移除 WebKit 图形环境变量并重启 PA 后生效。"
        }
        Ok(_) => "选择后自动保存，完全退出 PA 并重新启动后生效。",
        Err(error) => error,
    };
    picker.set_secondary_text(Some(note));
    picker.add_button("取消", ResponseType::Cancel);
    for (i, (mode, label)) in choices.iter().enumerate() {
        let label = if current == Ok(*mode) {
            format!("✓ {label}")
        } else {
            label.to_string()
        };
        picker.add_button(&label, ResponseType::Other(i as u16));
    }
    let response = picker.run();
    // SAFETY: GTK3's modal loop has returned and this dialog is locally owned.
    unsafe {
        picker.destroy();
    }
    if let ResponseType::Other(index) = response
        && let Some(&(mode, _)) = choices.get(index as usize)
        && let Err(error) = save(state, window, mode)
    {
        dialog::show_error(window, "图形模式", error, None, None);
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires a GTK display"]
fn tray_recovers_without_a_webview() {
    use gtk::prelude::*;
    gtk::init().unwrap();
    let data = tempfile::tempdir().unwrap();
    let launch = shell::LaunchOptions {
        data_dir: Some(data.path().to_owned()),
        ..Default::default()
    };
    let state = ShellState::new(
        launch,
        shell::GraphicsStartup::resolve(GraphicsMode::Auto, true, |_| None),
    );
    for response in [gtk::ResponseType::Other(2), gtk::ResponseType::Cancel] {
        gtk::glib::idle_add_local_once(move || {
            let dialog = gtk::Window::list_toplevels()
                .into_iter()
                .find_map(|w| w.downcast::<gtk::MessageDialog>().ok())
                .unwrap();
            dialog.response(response);
        });
        choose(&state, None);
        assert_eq!(saved(&state), Ok(GraphicsMode::Software));
        assert_eq!(state.graphics.profile(), "shm");
    }
}
