"""Smoke checks for the advertised Core schema and operator capabilities."""

import os
import re
from pathlib import Path
from typing import Any

import browser_smoke as base

ROOT = Path(__file__).resolve().parent.parent


def _current_storage_schema() -> int:
    source = (ROOT / "src/storage.rs").read_text(encoding="utf-8")
    match = re.search(r"pub const DATABASE_SCHEMA_VERSION:\s*u32\s*=\s*(\d+);", source)
    if match is None:
        raise RuntimeError("cannot read DATABASE_SCHEMA_VERSION from src/storage.rs")
    return int(match.group(1))


FULL_WIRING_STORAGE_SCHEMA = _current_storage_schema()


# Required operator capabilities for this fixture; unrelated additions are allowed.
FULL_WIRING_REQUIRED_CAPABILITIES = (
    'session.create', 'session.list', 'session.get', 'session.events',
    'session.submit', 'session.command', 'session.stop', 'session.resume',
    'session.state', 'session.metadata', 'session.archive', 'session.delete',
    'session.restore', 'tool.verification.list', 'tool.verification.submit',
    'session.transcript', 'session.replay', 'session.export',
    'session.export.options', 'session.export.cancel', 'session.export.status',
    'session.asset', 'approval.list', 'approval.decide', 'provider.info',
    'provider.catalog', 'provider.test', 'provider.settings.get',
    'provider.settings.save', 'provider.settings.reset', 'session.configuration',
    'session.model.select', 'session.prompt.set', 'team.get', 'team.member.create',
    'team.member.list', 'team.member.stop', 'team.member.invoke',
    'team.message.send', 'team.message.list', 'team.task.save', 'team.task.list',
    'team.board.list', 'team.board.acquire',
    'team.board.put', 'team.board.release', 'team.board.history', 'session.plan.get',
    'tasknode.list', 'tasknode.reminder.configure', 'team.task.redispatch',
    'provider.settings.credentials', 'team.member.tools', 'team.member.kb_proposal',
    'provider.models.discover',
    'tool.executors.discover', 'plugin.status', 'plugin.restart',
    'team.completion.list', 'ingress.info', 'ingress.settings.get',
    'ingress.settings.save', 'ingress.settings.reset', 'workspace.settings.get',
    'workspace.settings.save', 'workspace.settings.reset', 'kb.observe',
    'kb.categories', 'kb.tags', 'kb.items', 'kb.evidence', 'kb.relations',
    'kb.revisions', 'kb.search', 'kb.proposals', 'kb.review', 'kb.merge',
    'kb.merge.apply', 'grant.manage', 'kb.relation.incidents', 'kb.audit.list',
    'kb.scope.archive', 'kb.export', 'kb.audit.get', 'harness.settings.get',
    'harness.settings.save', 'harness.settings.reset',
    'approval.inspect', 'approval.window',
    'automation.delete', 'automation.list', 'automation.runs',
    'automation.save', 'automation.set_enabled',
    'grant.cross_workspace', 'grant.model_global_kb', 'grant.model_global_kb.write',
    'grant.session_artifacts', 'grant.session_history', 'grant.session_history.session_lifetime',
    'grant.workspace_roots',
    'job.cancel', 'job.list', 'job.output', 'job.status', 'job.wait',
    'kb.audit.actor_filter',
    'kb.merge.candidate.active', 'kb.merge.candidate.apply', 'kb.merge.candidate.content',
    'kb.merge.candidate.edits', 'kb.merge.candidate.list', 'kb.merge.candidate.organize',
    'kb.merge.candidate.organize.cancel', 'kb.merge.candidate.organize.get',
    'kb.merge.candidate.organize.list', 'kb.merge.candidate.plan', 'kb.merge.candidate.preview',
    'kb.merge.candidate.review', 'kb.merge.candidate.review.content',
    'kb.merge.collection.query', 'kb.merge.source.items', 'kb.merge.sources',
    'kb.model_global.implicit_read', 'kb.relation.graph', 'kb.relation.query',
    'kb.revision.content', 'kb.revision.get', 'kb.revision.query',
    'question.answer', 'question.cancel', 'question.list',
    'session.asset_grant', 'session.document_grant', 'session.event.get',
    'session.goal.create', 'session.goal.get', 'session.goal.update',
    'session.input.images', 'session.list.page', 'session.permission.set',
    'session.progress.get', 'session.progress.history', 'session.progress.save',
    'session.search', 'session.search.page', 'session.settings.live',
    'session.skills', 'session.skills.read', 'session.state.window',
    'session.thinking.set', 'session.title.set',
    'session.transcript.artifacts', 'session.transcript.preview', 'session.transcript.window',
    'team.completion.wake', 'team.manual_completion.wake', 'team.member.observe',
    'team.member.task_invoke', 'team.message.wake', 'team.mode.set',
    'tool.verification.acknowledge',
    'workspace.archive', 'workspace.get', 'workspace.list', 'workspace.restore',
)

SSH_OPTIONAL_CAPABILITIES = (
    ('ssh.exec', 'PA_SMOKE_EXPECT_SSH_EXEC'),
    ('ssh.write', 'PA_SMOKE_EXPECT_SSH_WRITE'),
)


def full_wiring_ssh_optional_capabilities(env=None):
    source_env = os.environ if env is None else env
    return {
        cap for cap, env_name in SSH_OPTIONAL_CAPABILITIES
        if source_env.get(env_name) == '1'
    }

SSH_HUMAN_CAPABILITIES = ('grant.remote_ssh', 'ssh.connections.list')

def full_wiring_storage_contract(info):
    """Require the live Core storage schema and its exact R08 SSH grant contract."""
    if not isinstance(info, dict):
        raise ValueError('full wiring requires a system.info object; actual ' + repr(info))
    schema = info.get('schema_version')
    if type(schema) is not int:
        raise ValueError('full wiring requires an integer storage schema; actual '
                         + repr(schema) + ', expected integer ' + str(FULL_WIRING_STORAGE_SCHEMA))
    caps = info.get('capabilities')
    if not isinstance(caps, list) or any(not isinstance(cap, str) for cap in caps):
        raise ValueError('full wiring requires a capability string list')
    if schema != FULL_WIRING_STORAGE_SCHEMA:
        raise ValueError('unsupported full wiring storage schema; actual ' + str(schema)
                         + ', expected ' + str(FULL_WIRING_STORAGE_SCHEMA) + ' (current Core schema)')
    if any(caps.count(cap) != 1 for cap in SSH_HUMAN_CAPABILITIES):
        raise ValueError('schema ' + str(schema)
                         + ' requires both exact SSH human capabilities once; actual ' + repr(caps))
    return schema, SSH_HUMAN_CAPABILITIES


def full_wiring_capability_contract(info: dict[str, Any], env: dict[str, str] | None = None) -> None:
    """Check the observed operator response, including opt-in capability groups."""
    _, ssh_human_caps = full_wiring_storage_contract(info)
    caps = set(info['capabilities'])
    base.require(len(caps) == len(info['capabilities']), 'duplicate full wiring capabilities')
    settings = os.environ if env is None else env
    ssh_optional = full_wiring_ssh_optional_capabilities(settings)
    unexpected_ssh = (caps & {cap for cap, _ in SSH_OPTIONAL_CAPABILITIES}) - ssh_optional
    base.require(not unexpected_ssh, f'unexpected optional SSH capabilities: {sorted(unexpected_ssh)}')
    required = {*FULL_WIRING_REQUIRED_CAPABILITIES, *ssh_human_caps, *ssh_optional}

    office = 'session.artifact.office_preview'
    office_expected = settings.get('PA_SMOKE_EXPECT_OFFICE_PREVIEW') == '1' or office in caps
    if office_expected:
        required.add(office)
    pdf = {'session.artifact.preview', 'session.artifact.preview.cancel'}
    pdf_expected = office_expected or settings.get('PA_SMOKE_EXPECT_PDF_PREVIEW') == '1' or bool(pdf & caps)
    if pdf_expected:
        required.update(pdf)

    upload_actions = ('begin', 'chunk', 'finish', 'status', 'cancel', 'list')
    images = {'session.input.image_uploads', *('session.image_upload.' + method for method in upload_actions)}
    if settings.get('PA_SMOKE_EXPECT_IMAGE_UPLOADS') == '1' or images & caps:
        required.update(images)
    documents = {'session.input.document_uploads', *('session.document_upload.' + method for method in upload_actions)}
    if settings.get('PA_SMOKE_EXPECT_DOCUMENT_UPLOADS') == '1' or documents & caps:
        required.update(documents)
        required.add('session.input.documents.page')

    input_preview_expected = settings.get('PA_SMOKE_EXPECT_INPUT_DOCUMENT_PREVIEWS') == '1' or 'session.input.documents.preview' in caps
    base.require(not input_preview_expected or pdf_expected, 'input document previews require the PDF renderer')
    missing = required - caps
    base.require(not missing, f'missing full wiring capabilities: {sorted(missing)}')
    if input_preview_expected:
        from browser_smoke_input_document_previews import preview_capability
        base.require(preview_capability(info, True, office_expected),
                     'input document preview capability payload differs')
    else:
        base.require('input_document_preview' not in info, 'unexpected input document preview payload')
