use crate::transport::StaticAsset;

pub const ASSETS: &[StaticAsset] = &[
    StaticAsset {
        path: "/static/turn-changes.css",
        content_type: "text/css; charset=utf-8",
        body: include_str!("../static/turn-changes.css"),
    },
    StaticAsset {
        path: "/static/changes.css",
        content_type: "text/css; charset=utf-8",
        body: include_str!("../static/changes.css"),
    },
    StaticAsset {
        path: "/static/views/turn-changes.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/turn-changes.mjs"),
    },
    StaticAsset {
        path: "/static/views/changes.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/changes.mjs"),
    },
    StaticAsset {
        path: "/static/views/git-actions.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/git-actions.mjs"),
    },
    StaticAsset {
        path: "/static/renderers/change-diff.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/renderers/change-diff.mjs"),
    },
    StaticAsset {
        path: "/static/vendor/katex.min.js",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/vendor/katex.min.js"),
    },
    StaticAsset {
        path: "/static/vendor/xterm.js",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/vendor/xterm.js"),
    },
    StaticAsset {
        path: "/static/vendor/addon-fit.js",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/vendor/addon-fit.js"),
    },
    StaticAsset {
        path: "/static/vendor/xterm.css",
        content_type: "text/css; charset=utf-8",
        body: include_str!("../static/vendor/xterm.css"),
    },
    StaticAsset {
        path: "/static/renderers/code-highlight.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/renderers/code-highlight.mjs"),
    },
    StaticAsset {
        path: "/static/views/mcp-settings.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/mcp-settings.mjs"),
    },
    StaticAsset {
        path: "/static/views/workspace-files.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/workspace-files.mjs"),
    },
    StaticAsset {
        path: "/static/views/document-preview.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/document-preview.mjs"),
    },
    StaticAsset {
        path: "/static/vendor/pdfjs/pdf.min.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/vendor/pdfjs/pdf.min.mjs"),
    },
    StaticAsset {
        path: "/static/vendor/pdfjs/pdf.worker.min.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/vendor/pdfjs/pdf.worker.min.mjs"),
    },
    StaticAsset {
        path: "/static/vendor/office/jszip.min.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/vendor/office/jszip.min.mjs"),
    },
    StaticAsset {
        path: "/static/vendor/office/docx-preview.min.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/vendor/office/docx-preview.min.mjs"),
    },
    StaticAsset {
        path: "/static/vendor/office/pptx-renderer.browser.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/vendor/office/pptx-renderer.browser.mjs"),
    },
    StaticAsset {
        path: "/static/browser-errors.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/browser-errors.mjs"),
    },
    StaticAsset {
        path: "/static/browser-dependency.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/browser-dependency.mjs"),
    },
    StaticAsset {
        path: "/static/views/browser.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/browser.mjs"),
    },
    StaticAsset {
        path: "/static/views/terminal.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/terminal.mjs"),
    },
    StaticAsset {
        path: "/static/renderers/tool-pretty.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/renderers/tool-pretty.mjs"),
    },
    StaticAsset {
        path: "/static/time.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/time.mjs"),
    },
    StaticAsset {
        path: "/static/ui-icons.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/ui-icons.mjs"),
    },
    StaticAsset {
        path: "/static/views/task-plan.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/task-plan.mjs"),
    },
    StaticAsset {
        path: "/static/workbench.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/workbench.mjs"),
    },
    StaticAsset {
        path: "/static/search-match.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/search-match.mjs"),
    },
    StaticAsset {
        path: "/static/upload-drafts.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/upload-drafts.mjs"),
    },
    StaticAsset {
        path: "/static/composer-attachments.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/composer-attachments.mjs"),
    },
    StaticAsset {
        path: "/static/composer-slash.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/composer-slash.mjs"),
    },
    StaticAsset {
        path: "/static/composer-pickers.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/composer-pickers.mjs"),
    },
    StaticAsset {
        path: "/static/subscription-quota.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/subscription-quota.mjs"),
    },
    StaticAsset {
        path: "/static/composer-sizing.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/composer-sizing.mjs"),
    },
    StaticAsset {
        path: "/static/icon.svg",
        content_type: "image/svg+xml; charset=utf-8",
        body: include_str!("../static/icon.svg"),
    },
    StaticAsset {
        path: "/static/desktop-window.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/desktop-window.mjs"),
    },
    StaticAsset {
        path: "/static/run-actions-menu.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/run-actions-menu.mjs"),
    },
    StaticAsset {
        path: "/static/image-uploads.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/image-uploads.mjs"),
    },
    StaticAsset {
        path: "/static/artifacts.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/artifacts.mjs"),
    },
    StaticAsset {
        path: "/static/audit-export.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/audit-export.mjs"),
    },
    StaticAsset {
        path: "/static/images.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/images.mjs"),
    },
    StaticAsset {
        path: "/static/views/workspace-lifecycle.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/workspace-lifecycle.mjs"),
    },
    StaticAsset {
        path: "/static/session-history.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/session-history.mjs"),
    },
    StaticAsset {
        path: "/static/session-list.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/session-list.mjs"),
    },
    StaticAsset {
        path: "/static/actions.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/actions.mjs"),
    },
    StaticAsset {
        path: "/static/app.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/app.mjs"),
    },
    StaticAsset {
        path: "/static/events.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/events.mjs"),
    },
    StaticAsset {
        path: "/static/exports.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/exports.mjs"),
    },
    StaticAsset {
        path: "/",
        content_type: "text/html; charset=utf-8",
        body: include_str!("../static/index.html"),
    },
    StaticAsset {
        path: "/static/jobs.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/jobs.mjs"),
    },
    StaticAsset {
        path: "/static/layout.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/layout.mjs"),
    },
    StaticAsset {
        path: "/static/renderers/messages.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/renderers/messages.mjs"),
    },
    StaticAsset {
        path: "/static/renderers/safe.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/renderers/safe.mjs"),
    },
    StaticAsset {
        path: "/static/rpc.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/rpc.mjs"),
    },
    StaticAsset {
        path: "/static/sha256.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/sha256.mjs"),
    },
    StaticAsset {
        path: "/static/state.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/state.mjs"),
    },
    StaticAsset {
        path: "/static/styles.css",
        content_type: "text/css; charset=utf-8",
        body: include_str!("../static/styles.css"),
    },
    StaticAsset {
        path: "/static/theme.css",
        content_type: "text/css; charset=utf-8",
        body: include_str!("../static/theme.css"),
    },
    StaticAsset {
        path: "/static/theme.js",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/theme.js"),
    },
    StaticAsset {
        path: "/static/views/dom.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/dom.mjs"),
    },
    StaticAsset {
        path: "/static/views/harness-settings.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/harness-settings.mjs"),
    },
    StaticAsset {
        path: "/static/views/plugin-status.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/plugin-status.mjs"),
    },
    StaticAsset {
        path: "/static/views/questions.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/questions.mjs"),
    },
    StaticAsset {
        path: "/static/views/reviews.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/reviews.mjs"),
    },
    StaticAsset {
        path: "/static/views/settings.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/settings.mjs"),
    },
    StaticAsset {
        path: "/static/views/openai-oauth.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/openai-oauth.mjs"),
    },
    StaticAsset {
        path: "/static/views/model-thinking.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/model-thinking.mjs"),
    },
    StaticAsset {
        path: "/static/views/provider-capabilities.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/provider-capabilities.mjs"),
    },
    StaticAsset {
        path: "/static/views/skills.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/skills.mjs"),
    },
    StaticAsset {
        path: "/static/views/tabs.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/tabs.mjs"),
    },
    StaticAsset {
        path: "/static/views/team-observer.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/team-observer.mjs"),
    },
    StaticAsset {
        path: "/static/views/team.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/team.mjs"),
    },
    StaticAsset {
        path: "/static/views/operation-feedback.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/operation-feedback.mjs"),
    },
    StaticAsset {
        path: "/static/views/transcript-preview.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/transcript-preview.mjs"),
    },
    StaticAsset {
        path: "/static/views/usage.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/usage.mjs"),
    },
    StaticAsset {
        path: "/static/views/navigation.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/navigation.mjs"),
    },
    StaticAsset {
        path: "/static/views/plugin-manager.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/plugin-manager.mjs"),
    },
    StaticAsset {
        path: "/static/views/field-help.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/field-help.mjs"),
    },
    StaticAsset {
        path: "/static/views/run-notices.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/run-notices.mjs"),
    },
    StaticAsset {
        path: "/static/views/workspace.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/workspace.mjs"),
    },
    StaticAsset {
        path: "/static/dialog-focus.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/dialog-focus.mjs"),
    },
    StaticAsset {
        path: "/static/workspace-copy.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/workspace-copy.mjs"),
    },
];

/// Binary CJK CMap tables vendored from Apache-2.0 `pdfjs-dist` and served
/// under `/static/vendor/pdfjs/cmaps/{name}` without touching the filesystem.
pub struct BinaryAsset {
    pub path: &'static str,
    pub content_type: &'static str,
    pub body: &'static [u8],
}

pub const PDFJS_CMAPS: &[BinaryAsset] = &[
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-CNS1-0.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-CNS1-0.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-CNS1-1.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-CNS1-1.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-CNS1-2.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-CNS1-2.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-CNS1-3.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-CNS1-3.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-CNS1-4.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-CNS1-4.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-CNS1-5.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-CNS1-5.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-CNS1-6.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-CNS1-6.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-CNS1-UCS2.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-CNS1-UCS2.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-GB1-0.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-GB1-0.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-GB1-1.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-GB1-1.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-GB1-2.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-GB1-2.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-GB1-3.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-GB1-3.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-GB1-4.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-GB1-4.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-GB1-5.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-GB1-5.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-GB1-UCS2.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-GB1-UCS2.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Japan1-0.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Japan1-0.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Japan1-1.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Japan1-1.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Japan1-2.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Japan1-2.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Japan1-3.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Japan1-3.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Japan1-4.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Japan1-4.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Japan1-5.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Japan1-5.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Japan1-6.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Japan1-6.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Japan1-UCS2.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Japan1-UCS2.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Korea1-0.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Korea1-0.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Korea1-1.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Korea1-1.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Korea1-2.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Korea1-2.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/Adobe-Korea1-UCS2.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/Adobe-Korea1-UCS2.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/ETen-B5-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/ETen-B5-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/ETen-B5-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/ETen-B5-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/GB-EUC-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/GB-EUC-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/GB-EUC-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/GB-EUC-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/GBK2K-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/GBK2K-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/GBK2K-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/GBK2K-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/GBK-EUC-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/GBK-EUC-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/GBK-EUC-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/GBK-EUC-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/GBpc-EUC-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/GBpc-EUC-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/GBpc-EUC-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/GBpc-EUC-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniCNS-UCS2-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniCNS-UCS2-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniCNS-UCS2-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniCNS-UCS2-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniCNS-UTF16-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniCNS-UTF16-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniCNS-UTF16-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniCNS-UTF16-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniGB-UCS2-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniGB-UCS2-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniGB-UCS2-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniGB-UCS2-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniGB-UTF16-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniGB-UTF16-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniGB-UTF16-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniGB-UTF16-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniJIS-UCS2-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniJIS-UCS2-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniJIS-UCS2-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniJIS-UCS2-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniJIS-UTF16-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniJIS-UTF16-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniJIS-UTF16-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniJIS-UTF16-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniKS-UCS2-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniKS-UCS2-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniKS-UCS2-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniKS-UCS2-V.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniKS-UTF16-H.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniKS-UTF16-H.bcmap"),
    },
    BinaryAsset {
        path: "/static/vendor/pdfjs/cmaps/UniKS-UTF16-V.bcmap",
        content_type: "application/octet-stream",
        body: include_bytes!("../static/vendor/pdfjs/cmaps/UniKS-UTF16-V.bcmap"),
    },
];

/// Bundled unmodified TrueType fonts served under `/static/fonts/{name}` so
/// Linux AppImage (WebKitGTK) and desktop browsers share consistent, crisp CJK/Latin
/// and monospace metrics:
/// - `HarmonyOS Sans SC` (Copyright 2021 Huawei Device Co., Ltd., `plugins/webui/fonts/HarmonyOS_Sans_SC/LICENSE.txt`)
/// - `Noto Sans Mono` (Copyright 2015 Google Inc. All Rights Reserved., SIL OFL 1.1, `plugins/webui/fonts/Noto_Sans_Mono/LICENSE`)
pub const WEB_FONTS: &[BinaryAsset] = &[
    BinaryAsset {
        path: "/static/fonts/HarmonyOS_Sans_SC_Regular.ttf",
        content_type: "font/ttf",
        body: include_bytes!("../fonts/HarmonyOS_Sans_SC/HarmonyOS_Sans_SC_Regular.ttf"),
    },
    BinaryAsset {
        path: "/static/fonts/HarmonyOS_Sans_SC_Medium.ttf",
        content_type: "font/ttf",
        body: include_bytes!("../fonts/HarmonyOS_Sans_SC/HarmonyOS_Sans_SC_Medium.ttf"),
    },
    BinaryAsset {
        path: "/static/fonts/HarmonyOS_Sans_SC_Bold.ttf",
        content_type: "font/ttf",
        body: include_bytes!("../fonts/HarmonyOS_Sans_SC/HarmonyOS_Sans_SC_Bold.ttf"),
    },
    BinaryAsset {
        path: "/static/fonts/NotoSansMono-Regular.ttf",
        content_type: "font/ttf",
        body: include_bytes!("../fonts/Noto_Sans_Mono/NotoSansMono-Regular.ttf"),
    },
    BinaryAsset {
        path: "/static/fonts/NotoSansMono-Bold.ttf",
        content_type: "font/ttf",
        body: include_bytes!("../fonts/Noto_Sans_Mono/NotoSansMono-Bold.ttf"),
    },
];
