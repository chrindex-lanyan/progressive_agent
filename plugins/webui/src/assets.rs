use crate::transport::StaticAsset;

pub const ASSETS: &[StaticAsset] = &[
    StaticAsset {
        path: "/static/renderers/code-highlight.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/renderers/code-highlight.mjs"),
    },
    StaticAsset {
        path: "/static/views/workspace-files.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/workspace-files.mjs"),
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
        path: "/static/upload-drafts.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/upload-drafts.mjs"),
    },
    StaticAsset {
        path: "/static/document-uploads.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/document-uploads.mjs"),
    },
    StaticAsset {
        path: "/static/session-documents.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/session-documents.mjs"),
    },
    StaticAsset {
        path: "/static/composer-attachments.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/composer-attachments.mjs"),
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
        path: "/static/views/kb-read-summary.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-read-summary.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-review-relations.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-review-relations.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-review-text.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-review-text.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-organization.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-organization.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-merge-candidate-apply.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-merge-candidate-apply.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-merge-candidate-targets.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-merge-candidate-targets.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-merge-candidate-review.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-merge-candidate-review.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-merge-candidate-plan.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-merge-candidate-plan.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-merge-candidate-content.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-merge-candidate-content.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-merge-candidates.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-merge-candidates.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-merge-collections.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-merge-collections.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-merge-workspace.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-merge-workspace.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-merge-source.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-merge-source.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-merge-mapping.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-merge-mapping.mjs"),
    },
    StaticAsset {
        path: "/static/views/kb-revision-detail.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb-revision-detail.mjs"),
    },
    StaticAsset {
        path: "/static/views/workspace-lifecycle.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/workspace-lifecycle.mjs"),
    },
    StaticAsset {
        path: "/static/kb-model-grants.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/kb-model-grants.mjs"),
    },
    StaticAsset {
        path: "/static/ssh-grants.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/ssh-grants.mjs"),
    },
    StaticAsset {
        path: "/static/root-grants.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/root-grants.mjs"),
    },
    StaticAsset {
        path: "/static/history-grants.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/history-grants.mjs"),
    },
    StaticAsset {
        path: "/static/views/grant-history.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/grant-history.mjs"),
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
        path: "/static/goal.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/goal.mjs"),
    },
    StaticAsset {
        path: "/static/automations.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/automations.mjs"),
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
        path: "/static/renderers/replay.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/renderers/replay.mjs"),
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
        path: "/static/views/kb.mjs",
        content_type: "text/javascript; charset=utf-8",
        body: include_str!("../static/views/kb.mjs"),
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
