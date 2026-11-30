"""Retired model KB deletion smoke; no deletion calls are supported."""
import browser_smoke as base


def delete_reply(fixture, n, body):
    raise base.Failure('Model KB deletion smoke is retired: models cannot directly delete KB items')


def exercise_kb_model_global_delete(ui, endpoint, token, workspace, output, report, observe, fixture):
    delete_reply(fixture, 0, None)
