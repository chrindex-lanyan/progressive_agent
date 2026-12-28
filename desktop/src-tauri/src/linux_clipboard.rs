//! WebKitGTK exposes a file-manager paste as URIs without granting File objects.
//! Let GTK confirm the clipboard selection using WebKit's normal file chooser
//! response. The page supplies no paths and receives no clipboard URI strings.

use std::sync::Arc;

use gtk::{MessageDialog, MessageType, ResponseType, glib, prelude::*};
use webkit2gtk::{FileChooserRequest, FileChooserRequestExt, WebView, WebViewExt};

const CLIPBOARD_MIME: &str = "application/x-pa-clipboard-files";

pub(super) fn attach(view: &WebView, state: Arc<super::ShellState>) {
    view.connect_run_file_chooser(move |view, request| {
        if !request.selects_multiple() || request.mime_types().as_slice() != [CLIPBOARD_MIME] {
            return false;
        }
        let origin = view
            .uri()
            .and_then(|uri| url::Url::parse(&uri).ok())
            .map(|url| url.origin().ascii_serialization());
        let parent = view
            .toplevel()
            .and_then(|w| w.downcast::<gtk::Window>().ok());
        let Some(parent) = parent.filter(|_| origin.is_some() && origin == state.origin()) else {
            request.cancel();
            return true;
        };
        let request = request.clone();
        gtk::Clipboard::get(&gdk::SELECTION_CLIPBOARD).request_uris(move |_, uris| {
            let paths = local_paths(uris);
            glib::spawn_future_local(confirm(parent, request, paths));
        });
        true
    });
}

fn local_paths(uris: &[glib::GString]) -> Option<Vec<String>> {
    if !(1..=4).contains(&uris.len()) {
        return None;
    }
    uris.iter()
        .map(|uri| {
            let (path, host) = glib::filename_from_uri(uri).ok()?;
            if host.is_some_and(|h| !h.eq_ignore_ascii_case("localhost")) {
                return None;
            }
            let path = path.into_os_string().into_string().ok()?;
            (!path.chars().any(char::is_control)).then_some(path)
        })
        .collect()
}

async fn confirm(parent: gtk::Window, request: FileChooserRequest, paths: Option<Vec<String>>) {
    if let Some(paths) = paths {
        let dialog = MessageDialog::builder()
            .transient_for(&parent)
            .destroy_with_parent(true)
            .modal(true)
            .message_type(MessageType::Question)
            .text("将剪贴板中的文件添加到 PA 草稿？")
            .secondary_text(paths.join("\n"))
            .build();
        dialog.add_buttons(&[
            ("取消", ResponseType::Cancel),
            ("添加", ResponseType::Accept),
        ]);
        dialog.set_default_response(ResponseType::Cancel);
        let response = dialog.run_future().await;
        dialog.close();
        if response != ResponseType::Accept {
            request.cancel();
            return;
        }
        // Only inspect the explicitly confirmed paths. Never pass a directory,
        // symlink, FIFO or device to the web process as an uploaded file.
        if paths
            .iter()
            .all(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        {
            request.select_files(&paths.iter().map(String::as_str).collect::<Vec<_>>());
            return;
        }
    }
    request.cancel();
    let warning = MessageDialog::new(
        Some(&parent),
        gtk::DialogFlags::MODAL | gtk::DialogFlags::DESTROY_WITH_PARENT,
        MessageType::Warning,
        gtk::ButtonsType::Close,
        "请复制 1 至 4 个本机常规文件，或点「+」手动选择。",
    );
    warning.run_future().await;
    warning.close();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_accepts_only_small_lists_of_local_file_uris() {
        let local = glib::GString::from("file:///tmp/a%20b.txt");
        assert_eq!(
            local_paths(std::slice::from_ref(&local)).unwrap(),
            ["/tmp/a b.txt"]
        );
        assert!(local_paths(&[]).is_none());
        assert!(local_paths(&vec![local; 5]).is_none());
        for uri in [
            "file://other/tmp/a",
            "file:relative.txt",
            "https://example.org/a",
            "file:///tmp/a%0Ab",
        ] {
            assert!(local_paths(&[uri.into()]).is_none(), "{uri}");
        }
    }
}
