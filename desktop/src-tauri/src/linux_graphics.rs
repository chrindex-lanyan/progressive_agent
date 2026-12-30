//! Linux rendering diagnostics and the preference shared with the recovery menu.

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
    patch_script(match result {
        Ok(mode) => serde_json::json!({"mode": mode, "error": null}),
        Err(error) => serde_json::json!({"error": error}),
    })
}

fn patch_script(patch: serde_json::Value) -> String {
    format!(
        "if(window.__PA_WEBKIT_GRAPHICS__){{Object.assign(window.__PA_WEBKIT_GRAPHICS__, {patch});window.dispatchEvent(new Event('pa-graphics-changed'));}}"
    )
}

// WebKitGTK 2.40 put its offscreen probe in the general table. Since 2.42
// that table can describe the UI process, even when the render table is absent.
const READ_RENDERER: &str = r#"(() => {
    const tables = Array.from(document.querySelectorAll('table'));
    const field = (heading, key) => {
        const table = tables.find(t => heading.test(t.previousElementSibling?.textContent));
        for (const row of table?.rows ?? []) {
            if (row.cells[0]?.textContent.trim() === key)
                return row.cells[1]?.textContent.trim() || '';
        }
        return '';
    };
    const version = field(/^Version Information$/, 'WebKit version');
    return field(version.startsWith('WebKitGTK 2.40.')
        ? /^Hardware Acceleration Information$/ : /\(render process\)/i, 'GL_RENDERER');
})()"#;

/// Keep the native diagnostics isolated from the desktop script handlers.
pub(super) fn show_report(view: &webkit2gtk::WebView) {
    use gtk::prelude::*;
    use javascriptcore::ValueExt;
    use webkit2gtk::{LoadEvent, WebViewExt};

    let Some(parent) = view
        .toplevel()
        .and_then(|w| w.downcast::<gtk::Window>().ok())
    else {
        return;
    };
    let dialog = gtk::Window::builder()
        .title("WebKitGTK 图形诊断")
        .transient_for(&parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(800)
        .default_height(600)
        .build();
    let report = webkit2gtk::WebView::new();
    let owner = view.downgrade();
    let page = view.uri();
    report.connect_load_changed(move |report, event| {
        if event != LoadEvent::Finished
            || !matches!(
                report.uri().as_deref(),
                Some("webkit://gpu" | "webkit://gpu/")
            )
        {
            return;
        }
        let owner = owner.clone();
        let page = page.clone();
        let probe = report.evaluate_javascript_future(READ_RENDERER, None, None);
        gtk::glib::spawn_future_local(async move {
            let renderer = probe
                .await
                .ok()
                .filter(|value| value.is_string())
                .map(|value| value.to_str())
                .filter(|name| !name.is_empty());
            if let Some(view) = owner.upgrade()
                && view.uri() == page
            {
                let script =
                    patch_script(serde_json::json!({"nativeRenderer":renderer.as_deref()}));
                let _ = view.evaluate_javascript_future(&script, None, None).await;
            }
        });
    });
    dialog.add(&report);
    report.load_uri("webkit://gpu");
    dialog.show_all();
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
fn native_probe_distinguishes_the_legacy_table_from_the_ui_process() {
    use javascriptcore::{Context, ContextExt, ValueExt};

    let context = Context::new();
    context.evaluate(
        r#"const table = (heading, key, value) => ({
            previousElementSibling: {textContent:heading},
            rows: [{cells: [{textContent:key}, {textContent:value}]}]
        });
        const version = name => table('Version Information', 'WebKit version', name);
        const tables = [version('WebKitGTK 2.40.5 (tarball)'),
            table('Hardware Acceleration Information', 'GL_RENDERER', 'NVIDIA')];
        const document = {querySelectorAll: () => tables};"#,
    );
    let probe = || context.evaluate(READ_RENDERER).unwrap().to_str();
    assert_eq!(probe(), "NVIDIA");
    context.evaluate("tables[0] = version('WebKitGTK 2.50.6 (tarball)')");
    assert_eq!(probe(), "");
    context.evaluate(
        "tables.push(table('Hardware Acceleration Information (Render Process)', 'GL_RENDERER', ' llvmpipe '))",
    );
    assert_eq!(probe(), "llvmpipe");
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
