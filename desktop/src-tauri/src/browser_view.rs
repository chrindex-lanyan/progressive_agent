//! A WebView2 controller inside an isolated child HWND. The shell owns these
//! objects on its STA; no Tauri initialization scripts or IPC run in this view.
use std::{cell::Cell, path::PathBuf, rc::Rc};

use serde_json::{Value, json};
use webview2_com::{
    BasicAuthenticationRequestedEventHandler, CallDevToolsProtocolMethodCompletedHandler,
    ClientCertificateRequestedEventHandler, CoreWebView2EnvironmentOptions,
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    DevToolsProtocolEventReceivedEventHandler, DownloadStartingEventHandler,
    LaunchingExternalUriSchemeEventHandler, Microsoft::Web::WebView2::Win32::*,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    PermissionRequestedEventHandler,
};
use windows::Win32::{
    Foundation::{E_POINTER, HWND, RECT},
    UI::{
        Input::KeyboardAndMouse::{EnableWindow, GetFocus, SetFocus},
        WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetParent, HWND_TOP, IsChild, SW_HIDE, SWP_NOACTIVATE,
            SWP_SHOWWINDOW, SetWindowPos, ShowWindow, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
            WS_DISABLED,
        },
    },
};
use windows_core::{HSTRING, Interface, PCWSTR, PWSTR, Result as WinResult, w};

type Emit = Rc<dyn Fn(Value)>;
type Ready = Box<dyn FnOnce(Result<View, String>)>;

// Both asynchronous creation calls can also fail before registering a callback.
#[derive(Clone)]
struct Pending(Rc<Cell<Option<Ready>>>);

impl Pending {
    fn finish(&self, result: WinResult<View>) {
        if let Some(ready) = self.0.take() {
            ready(result.map_err(|error| error.to_string()));
        }
    }
}

// A separate child lets the shell disable all mouse and keyboard input during
// model control without disabling the main WebUI. It starts hidden.
struct Child(HWND);

impl Child {
    fn new(parent: HWND) -> WinResult<Self> {
        // SAFETY: the shell provides its live parent HWND on its owning thread.
        // STATIC is a system class with no instance or window-procedure data.
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                PCWSTR::null(),
                WS_CHILD | WS_CLIPCHILDREN | WS_CLIPSIBLINGS | WS_DISABLED,
                0,
                0,
                1280,
                800,
                Some(parent),
                None,
                None,
                None,
            )?
        };
        Ok(Self(hwnd))
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // SAFETY: the view owns this child HWND and cannot leave its UI thread.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

pub(crate) struct View {
    controller: ICoreWebView2Controller,
    webview: ICoreWebView2,
    receivers: Vec<ICoreWebView2DevToolsProtocolEventReceiver>,
    host: Child,
    emit: Emit,
}

impl View {
    pub(crate) fn create(
        parent: isize,
        profile: PathBuf,
        args: String,
        emit: impl Fn(Value) + 'static,
        ready: impl FnOnce(Result<View, String>) + 'static,
    ) {
        let pending = Pending(Rc::new(Cell::new(Some(Box::new(ready)))));
        let created = pending.clone();
        let handler =
            CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |status, env| {
                let result = status.and_then(|()| {
                    let env = env.ok_or(E_POINTER)?;
                    let host = Child::new(HWND(parent as _))?;
                    let child = host.0;
                    let pending = created.clone();
                    let handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                        move |status, controller| {
                            pending.finish(status.and_then(|()| {
                                Self::attach(host, controller.ok_or(E_POINTER)?, Rc::new(emit))
                            }));
                            Ok(())
                        },
                    ));
                    // SAFETY: created on the UI thread; the completion handler
                    // owns the hidden child until the controller takes it over.
                    unsafe {
                        let env = env.cast::<ICoreWebView2Environment10>()?;
                        let opts = env.CreateCoreWebView2ControllerOptions()?;
                        opts.SetIsInPrivateModeEnabled(true)?;
                        env.CreateCoreWebView2ControllerWithOptions(child, &opts, &handler)
                    }
                });
                if let Err(error) = result {
                    created.finish(Err(error));
                }
                Ok(())
            }));
        let options = CoreWebView2EnvironmentOptions::default();
        // SAFETY: options have no other references until passed to the loader.
        // The profile is a unique directory owned by this browser session.
        let result = unsafe {
            options.set_additional_browser_arguments(args);
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                &HSTRING::from(profile.as_os_str()),
                &ICoreWebView2EnvironmentOptions::from(options),
                &handler,
            )
        };
        if let Err(error) = result {
            pending.finish(Err(error));
        }
    }

    fn attach(host: Child, controller: ICoreWebView2Controller, emit: Emit) -> WinResult<Self> {
        // SAFETY: WebView2 just delivered this controller on its owning STA.
        let webview = unsafe { controller.CoreWebView2()? };
        let mut view = Self {
            host,
            controller,
            webview,
            emit,
            receivers: Vec::new(),
        };
        view.restrict()?;
        // CDP target attachment and window management belong to this host.
        // Only page events consumed by pa-browser cross the bridge.
        for event in [
            "Fetch.requestPaused",
            "Page.frameNavigated",
            "Page.domContentEventFired",
            "Page.javascriptDialogOpening",
            "Page.screencastFrame",
            "Runtime.consoleAPICalled",
            "Network.requestWillBeSent",
            "Network.responseReceived",
        ] {
            view.subscribe(event)?;
        }
        Ok(view)
    }

    fn restrict(&self) -> WinResult<()> {
        let mut token = 0;
        // SAFETY: all COM interfaces and handlers here are used exclusively on
        // the view's STA. Handlers capture no view, so Close releases them.
        unsafe {
            // Keep the compositor alive for CDP screenshots when the sidebar is closed.
            // Visibility is managed by the host HWND.
            self.controller.SetIsVisible(true)?;
            self.controller.SetBounds(RECT {
                right: 1280,
                bottom: 800,
                ..Default::default()
            })?;
            self.controller
                .cast::<ICoreWebView2Controller4>()?
                .SetAllowExternalDrop(false)?;
            let settings = self.webview.Settings()?.cast::<ICoreWebView2Settings6>()?;
            settings.SetIsWebMessageEnabled(false)?;
            settings.SetAreHostObjectsAllowed(false)?;
            settings.SetAreBrowserAcceleratorKeysEnabled(false)?;
            settings.SetAreDefaultContextMenusEnabled(false)?;
            settings.SetAreDefaultScriptDialogsEnabled(false)?;
            settings.SetAreDevToolsEnabled(false)?;
            settings.SetIsStatusBarEnabled(false)?;
            settings.SetIsGeneralAutofillEnabled(false)?;
            settings.SetIsPasswordAutosaveEnabled(false)?;
            settings.SetIsSwipeNavigationEnabled(false)?;
            let web = self.webview.cast::<ICoreWebView2_18>()?;
            web.add_NewWindowRequested(
                &NewWindowRequestedEventHandler::create(Box::new(|_, event| {
                    event.ok_or(E_POINTER)?.SetHandled(true)
                })),
                &mut token,
            )?;
            web.add_PermissionRequested(
                &PermissionRequestedEventHandler::create(Box::new(|_, event| {
                    event
                        .ok_or(E_POINTER)?
                        .SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)
                })),
                &mut token,
            )?;
            web.add_DownloadStarting(
                &DownloadStartingEventHandler::create(Box::new(|_, event| {
                    let event = event.ok_or(E_POINTER)?;
                    event.SetCancel(true)?;
                    event.SetHandled(true)
                })),
                &mut token,
            )?;
            web.add_LaunchingExternalUriScheme(
                &LaunchingExternalUriSchemeEventHandler::create(Box::new(|_, event| {
                    event.ok_or(E_POINTER)?.SetCancel(true)
                })),
                &mut token,
            )?;
            web.add_BasicAuthenticationRequested(
                &BasicAuthenticationRequestedEventHandler::create(Box::new(|_, event| {
                    event.ok_or(E_POINTER)?.SetCancel(true)
                })),
                &mut token,
            )?;
            web.add_ClientCertificateRequested(
                &ClientCertificateRequestedEventHandler::create(Box::new(|_, event| {
                    event.ok_or(E_POINTER)?.SetCancel(true)
                })),
                &mut token,
            )?;
            // Local files and privileged browser pages never go through the
            // HTTP(S) interception in pa-browser. Cancel them before navigation.
            web.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(|_, event| {
                    let event = event.ok_or(E_POINTER)?;
                    let mut raw = PWSTR::null();
                    event.Uri(&mut raw)?;
                    let uri = webview2_com::take_pwstr(raw);
                    if !uri.starts_with("https://")
                        && !uri.starts_with("http://")
                        && uri != "about:blank"
                    {
                        event.SetCancel(true)?;
                    }
                    Ok(())
                })),
                &mut token,
            )?;
        }
        Ok(())
    }

    fn subscribe(&mut self, method: &'static str) -> WinResult<()> {
        let emit = self.emit.clone();
        let handler =
            DevToolsProtocolEventReceivedEventHandler::create(Box::new(move |_, event| {
                let mut raw = PWSTR::null();
                // SAFETY: event writes one COM-allocated string; take_pwstr frees it.
                unsafe { event.ok_or(E_POINTER)?.ParameterObjectAsJson(&mut raw)? };
                if let Ok(params) = serde_json::from_str::<Value>(&webview2_com::take_pwstr(raw)) {
                    emit(json!({"method": method,"params":params}));
                }
                Ok(())
            }));
        // SAFETY: the event receiver is kept alive as long as the controller.
        unsafe {
            let receiver = self
                .webview
                .GetDevToolsProtocolEventReceiver(&HSTRING::from(method))?;
            receiver.add_DevToolsProtocolEventReceived(&handler, &mut 0)?;
            self.receivers.push(receiver);
        }
        Ok(())
    }

    pub(crate) fn send(&self, id: u64, method: &str, params: &Value) {
        let emit = self.emit.clone();
        let handler =
            CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |status, raw| {
                let result = status
                    .ok()
                    .and_then(|_| serde_json::from_str::<Value>(&raw).ok());
                emit(match result {
                    Some(value) => json!({"id":id,"result":value}),
                    None => json!({"id":id,"error":{"message":"browser_command_failed"}}),
                });
                Ok(())
            }));
        // SAFETY: strings are valid through this call; WebView2 retains the
        // completion handler and invokes it on this UI thread.
        let result = unsafe {
            self.webview.CallDevToolsProtocolMethod(
                &HSTRING::from(method),
                &HSTRING::from(params.to_string()),
                &handler,
            )
        };
        if result.is_err() {
            (self.emit)(json!({"id":id,"error":{"message":"browser_command_failed"}}));
        }
    }

    /// Parent client coordinates in physical pixels, [x, y, width, height].
    pub(crate) fn layout(&self, rect: Option<[i32; 4]>, interactive: bool) {
        let hwnd = self.host.0;
        let rect = rect.filter(|bounds| bounds[2] > 0 && bounds[3] > 0);
        // SAFETY: this method runs only on the thread owning both windows and
        // the controller. Focus is transferred only if the child currently owns it.
        unsafe {
            let active = interactive && rect.is_some();
            if !active
                && IsChild(hwnd, GetFocus()).as_bool()
                && let Ok(parent) = GetParent(hwnd)
            {
                let _ = SetFocus(Some(parent));
            }
            let _ = EnableWindow(hwnd, active);
            if let Some([x, y, width, height]) = rect {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = self.controller.SetBounds(RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: height,
                });
            } else {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: Close precedes destruction of the controller's child HWND.
        let _ = unsafe { self.controller.Close() };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        sync::mpsc::{Receiver, channel},
        time::{Duration, Instant},
    };
    use windows::Win32::{
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
        UI::{
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::{
                DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
                WS_OVERLAPPEDWINDOW,
            },
        },
    };

    pub(crate) fn pump() {
        // SAFETY: dispatch only this test STA's own messages.
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    pub(crate) fn with_window(test: impl FnOnce(isize)) {
        // SAFETY: the test creates its own STA and a hidden parent window.
        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap() };
        let parent = Child(unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                1024,
                768,
                None,
                None,
                None,
                None,
            )
            .unwrap()
        });
        test(parent.0.0 as isize);
        drop(parent);
        // SAFETY: all test-owned COM objects have been released.
        unsafe { CoUninitialize() };
    }

    fn receive<T>(rx: &Receiver<T>) -> T {
        let start = Instant::now();
        loop {
            if let Ok(value) = rx.try_recv() {
                return value;
            }
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "WebView2 callback timed out"
            );
            pump();
            std::thread::sleep(Duration::from_millis(3));
        }
    }

    #[test]
    #[ignore = "requires the WebView2 runtime and an interactive Windows desktop"]
    fn controller_routes_cdp_while_disabling_user_input() {
        let profile = tempfile::tempdir().unwrap();
        with_window(|parent| {
            let (tx, frames) = channel();
            let (ready, created) = channel();
            View::create(
                parent,
                profile.path().into(),
                String::new(),
                move |frame| {
                    let _ = tx.send(frame);
                },
                move |view| {
                    let _ = ready.send(view);
                },
            );
            let view = receive(&created).unwrap();
            let rect = Some([10, 20, 640, 480]);
            let enabled = || {
                // SAFETY: this test owns the view and the HWND.
                unsafe { IsWindowEnabled(view.host.0).as_bool() }
            };
            view.layout(rect, false);
            assert!(!enabled());
            let mut id = 0;
            let mut call = |method: &str, params: Value| {
                id += 1;
                view.send(id, method, &params);
                loop {
                    let frame = receive(&frames);
                    if frame["method"] == "Fetch.requestPaused" {
                        // Fulfil the page locally, with no need for a running server.
                        view.send(
                            0,
                            "Fetch.fulfillRequest",
                            &json!({
                                "requestId":frame["params"]["requestId"],
                                "responseCode":200,
                                "responseHeaders":[{"name":"Content-Type","value":"text/html"}],
                                "body":"PGlucHV0Pg=="
                            }),
                        );
                    }
                    assert!(frame.get("error").is_none(), "{method}: {frame}");
                    if frame["id"] == id {
                        break frame["result"].clone();
                    }
                }
            };
            for method in [
                "Page.enable",
                "Network.enable",
                "Runtime.enable",
                "Accessibility.enable",
            ] {
                call(method, json!({}));
            }
            call(
                "Page.setInterceptFileChooserDialog",
                json!({"enabled":true}),
            );
            call("Network.setBypassServiceWorker", json!({"bypass":true}));
            call("Fetch.enable", json!({"patterns":[{"urlPattern":"*"}]}));
            let nav = call("Page.navigate", json!({"url":"http://127.0.0.1:18080/"}));
            assert!(nav.get("errorText").is_none(), "{nav}");
            let start = Instant::now();
            loop {
                let focused = call(
                    "Runtime.evaluate",
                    json!({
                        "expression":"document.querySelector('input')?.focus(); document.activeElement.tagName"
                    }),
                );
                if focused["result"]["value"] == "INPUT" {
                    break;
                }
                assert!(start.elapsed() < Duration::from_secs(5), "{focused}");
            }
            call("Input.insertText", json!({"text":"typed by CDP"}));
            view.layout(rect, true);
            assert!(enabled());
            view.layout(Some([10, 20, 0, 480]), true);
            assert!(!enabled());
            view.layout(None, true);
            assert!(!enabled());
            let value = call(
                "Runtime.evaluate",
                json!({"expression":"document.querySelector('input').value"}),
            );
            assert_eq!(value["result"]["value"], "typed by CDP");
            assert!(call("Accessibility.getFullAXTree", json!({}))["nodes"].is_array());
            assert!(call("Page.captureScreenshot", json!({}))["data"].is_string());
            drop(view);
        });
    }
}
