"""Focused structured questions Firefox journey."""

import json

import browser_smoke as base
from browser_smoke_session_controls import reload_selected_session
from browser_smoke_viewport import capture_viewport_target, narrow_viewport


def exercise_questions(ui, endpoint, token, fixture, output, report, observe):
    """Focused real-Core/Firefox H-10 acceptance; loopback model only."""
    report['boundaries'] = {
        'provider': 'local loopback mock', 'real_s1': False, 'full_m5': False,
        'questions_fixture': 'temporary Core session; no real provider or approval permit',
        'old_core_browser': False,
    }
    report['stage'] = 'questions: login'
    ui.driver.set_window_rect(width=1440, height=1000)
    ui.driver.navigate(endpoint)
    ui.check('questions login form', "!!document.querySelector('#token-input')")
    observe(ui)
    ui.type('#token-input', token)
    ui.click('#login-btn')
    ui.check('questions login and three capabilities', """(() => {
      const caps=(window.smokeObservations.rpc.findLast(c=>c.method==='system.info'&&c.result)?.result.capabilities||[]);
      return !document.querySelector('#app-view').hidden
        && ['question.list','question.answer','question.cancel'].every(c=>caps.includes(c));
    })()""")
    ui.type('#session-title', 'Structured questions browser acceptance')
    ui.click('#create-session-btn')
    ui.check('questions session created', "document.querySelectorAll('#session-list .session-item').length===1")
    ui.click('#session-list .session-item')
    ui.check('questions session selected', "!!document.querySelector('#session-list .is-selected')&&!document.querySelector('#composer-input').disabled")
    sid = ui.js("return document.querySelector('#session-list .is-selected').dataset.sessionId;")
    report['questions'] = {'session_id': sid}

    ui.type('#composer-input', 'Browser structured questions')
    ui.click('#send-btn')
    ui.check('multi-choice card is pending safe and has no default', """(() => {
      const card=document.querySelector('#questions-list .question-card');
      if(!card)return false;
      const options=[...card.querySelectorAll('input[type=checkbox]')];
      const area=document.querySelector('#conversation-scroll').getBoundingClientRect();
      const title=card.querySelector('.question-title').getBoundingClientRect(),first=options[0].getBoundingClientRect();
      return card.querySelector('.badge')?.textContent==='待回答'&&options.length===4
        &&title.top>=area.top-1&&title.top<area.bottom&&first.top>=area.top-1&&first.top<area.bottom
        &&document.querySelector('#questions-announcement').textContent.includes('新的结构化问题')
        &&options.every(input=>!input.checked)
        &&card.querySelector('fieldset legend')&&card.querySelector('textarea[aria-label]')
        &&document.querySelector('#question-chip').textContent.includes('等待回答')
        &&document.querySelector('#chat-meta').textContent.includes('等待回答')
        &&!card.querySelector('img,script,iframe,object,embed')
        &&typeof window.__smokeQuestionXss==='undefined';
    })()""")
    multi_id = ui.js("return document.querySelector('#questions-list .question-card').dataset.questionId;")
    base.require(isinstance(multi_id, str) and multi_id, 'multi question id missing')
    multi_card = '#questions-list .question-card[data-question-id=' + json.dumps(multi_id) + ']'
    ui.snapshot(output, 'desktop-questions-multi', 1440, 1000, follow_bottom=False)
    # Match the old 500×814 frame's CSS height so this is a width-only comparison.
    portrait_height = 814
    native_dpr = ui.js('return devicePixelRatio;')
    with narrow_viewport(ui, 438):
        height, dpr = base.wait_for('questions calibrated width', lambda: ui.js(
            'return innerWidth===438 && [innerHeight,devicePixelRatio];'))
        if height != portrait_height:
            ui.driver.set_window_rect(height=900 + round((portrait_height - height) * dpr / native_dpr))
        # Center the question text between the heading and the first option, not the tall card.
        narrow_size = capture_viewport_target(
            ui, output, 'narrow-questions-multi', 'question card at measured narrow viewport has no horizontal overflow',
            multi_card + ' .question-text', '.question-card', """((session, height) => {
              const title=section.querySelector('.question-title');
              const first=section.querySelector('input[type=checkbox]');
              const label=first?.closest('label')?.querySelector('.question-option-label');
              return innerHeight===height && document.querySelector('#session-list .is-selected')?.dataset.sessionId===session
                &&section.querySelector('.badge')?.textContent==='待回答'
                &&first?.matches(':enabled:not(:checked)')&&label?.textContent.trim()
                &&[title,first,label].every(n=>n?.checkVisibility({checkOpacity:true,checkVisibilityCSS:true})&&visibleInPane(n))
                &&[...section.querySelectorAll('button,input,textarea')].every(e=>e.getBoundingClientRect().left>=0
                  &&e.getBoundingClientRect().right<=innerWidth+1);
            })(""" + f'{json.dumps(sid)}, {portrait_height})', pane_selector='#conversation-scroll')
    base.wait_for('questions desktop restored', lambda: ui.js('return window.innerWidth>1000;'))

    # Native keyboard activation for one checkbox and pointer activation for another.
    ui.type(multi_card + ' input[value="opt_1"]', ' ')
    ui.click(multi_card + ' input[value="opt_3"]')
    ui.check('native checkbox choices are explicit', """(() => {
      const card=document.querySelector(""" + json.dumps(multi_card) + """);
      return card.querySelector('input[value="opt_1"]').checked
        &&card.querySelector('input[value="opt_3"]').checked
        &&!card.querySelector('input[value="opt_2"]').checked;
    })()""")
    # Two synchronous clicks exercise the real busy gate; only one RPC may escape.
    ui.js("const b=document.querySelector(" + json.dumps(multi_card + ' button.primary') + ");b.click();b.click();return true;")
    base.wait_for('multi answer accepted exactly once', lambda: ui.js(
        "return window.smokeObservations.rpc.filter(x=>x.method==='question.answer'&&x.params.question_id==="
        + json.dumps(multi_id) + "&&x.result).length===1;"))
    ui.check('multi answer is not approval or ordinary submit', """(() => {
      const calls=window.smokeObservations.rpc;
      const answer=calls.find(x=>x.method==='question.answer'&&x.params.question_id===""" + json.dumps(multi_id) + """);
      return calls.filter(x=>x.method==='question.answer'&&x.params.question_id===""" + json.dumps(multi_id) + """).length===1
        &&answer?.result?.accepted===true&&answer?.result?.effective===true
        &&answer?.params?.option_ids?.join(',')==='opt_1,opt_3'
        &&calls.filter(x=>x.method==='session.submit').length===1
        &&!calls.some(x=>x.method==='approval.decide');
    })()""")
    multi_answer_id = ui.js("return window.smokeObservations.rpc.find(x=>x.method==='question.answer'&&x.params.question_id==="
                            + json.dumps(multi_id) + ")?.result?.answer?.answer_id;")
    base.require(isinstance(multi_answer_id, str) and multi_answer_id, 'multi answer id missing')

    ui.check('custom question arrives after answer', """(() => {
      const cards=[...document.querySelectorAll('#questions-list .question-card')];
      return cards.some(card=>card.dataset.questionId!==""" + json.dumps(multi_id) + """
        &&card.querySelector('.badge')?.textContent==='待回答'&&card.querySelectorAll('input[type=radio]').length===3);
    })()""")
    custom_id = ui.js("return [...document.querySelectorAll('#questions-list .question-card')].find(card=>card.dataset.questionId!=="
                      + json.dumps(multi_id) + "&&card.querySelector('.badge')?.textContent==='待回答')?.dataset.questionId;")
    base.require(isinstance(custom_id, str) and custom_id, 'custom question id missing')

    reload_selected_session(ui, ui.js('return location.href;'), sid, observe)
    ui.check('refresh restores session and stable answered question', """(() => {
      const answered=document.querySelector(""" + json.dumps(multi_card) + """);
      return !document.querySelector('#app-view').hidden&&!!answered
        &&answered.querySelector('.badge')?.textContent==='已回答'&&answered.textContent.includes(""" + json.dumps(multi_answer_id) + """);
    })()""")
    custom_card = '#questions-list .question-card[data-question-id=' + json.dumps(custom_id) + ']'
    ui.check('refresh reassociates pending custom question', "!!document.querySelector(" + json.dumps(custom_card) + ")")
    ui.check('refreshed custom answer is actionable', """(() => {
      const card=document.querySelector(""" + json.dumps(custom_card) + """),text=card?.querySelector('textarea');
      return card?.querySelector('.badge')?.textContent==='待回答'&&!!text&&!text.disabled&&text.getClientRects().length>0;
    })()""")
    ui.type(custom_card + ' textarea', '<script>window.__smokeQuestionXss=1</script>')
    ui.check('custom text clears native option selection and stays literal', """(() => {
      const card=document.querySelector(""" + json.dumps(custom_card) + """);
      return card.querySelector('input[value="__custom_text__"]').checked
        &&[...card.querySelectorAll('input[value^="opt_"]')].every(input=>!input.checked)
        &&card.querySelector('textarea').value==='<script>window.__smokeQuestionXss=1</script>'
        &&!card.querySelector('script')&&typeof window.__smokeQuestionXss==='undefined';
    })()""")
    ui.click(custom_card + ' button.primary')
    ui.check('cancel question follows custom answer', """(() => {
      const answer=window.smokeObservations.rpc.find(x=>x.method==='question.answer'&&x.params.question_id===""" + json.dumps(custom_id) + """);
      return answer?.result?.accepted===true
        &&[...document.querySelectorAll('#questions-list .question-card')].some(card=>
          ![""" + json.dumps(multi_id) + """,""" + json.dumps(custom_id) + """].includes(card.dataset.questionId)
          &&card.querySelector('.badge')?.textContent==='待回答');
    })()""")
    cancel_id = ui.js("return [...document.querySelectorAll('#questions-list .question-card')].find(card=>!["
                      + json.dumps(multi_id) + "," + json.dumps(custom_id) + "].includes(card.dataset.questionId)&&card.querySelector('.badge')?.textContent==='待回答')?.dataset.questionId;")
    base.require(isinstance(cancel_id, str) and cancel_id, 'cancel question id missing')
    cancel_card = '#questions-list .question-card[data-question-id=' + json.dumps(cancel_id) + ']'
    ui.click(cancel_card + ' .question-cancel')
    ui.check('timeout question follows explicit cancel without an answer', """(() => {
      const cancel=window.smokeObservations.rpc.find(x=>x.method==='question.cancel'&&x.params.question_id===""" + json.dumps(cancel_id) + """);
      return cancel?.result?.effective===true
        &&[...document.querySelectorAll('#questions-list .question-card')].some(card=>card.querySelector('.badge')?.textContent==='待回答'
          &&card.textContent.includes('Expire without a default'));
    })()""")
    timeout_id = ui.js("return [...document.querySelectorAll('#questions-list .question-card')].find(card=>card.textContent.includes('Expire without a default'))?.dataset.questionId;")
    base.require(isinstance(timeout_id, str) and timeout_id, 'timeout question id missing')

    # No response: Core expires after one second and the model emits a stop fixture.
    ui.check('timeout becomes needs_input and stop question arrives', """(() => {
      const cards=[...document.querySelectorAll('#questions-list .question-card')];
      const expired=cards.find(card=>card.dataset.questionId===""" + json.dumps(timeout_id) + """);
      return expired?.querySelector('.badge')?.textContent==='已过期'
        &&cards.some(card=>card.textContent.includes('Stop before answering')&&card.querySelector('.badge')?.textContent==='待回答');
    })()""")
    stop_id = ui.js("return [...document.querySelectorAll('#questions-list .question-card')].find(card=>card.textContent.includes('Stop before answering'))?.dataset.questionId;")
    base.require(isinstance(stop_id, str) and stop_id, 'stop question id missing')
    ui.panel('#activity-details')
    ui.click('#stop-immediate-btn')
    ui.check('immediate stop closes question and disables late answer', """(() => {
      const card=document.querySelector('#questions-list .question-card[data-question-id=' + CSS.escape(""" + json.dumps(stop_id) + """) + ']');
      return document.querySelector('#run-active').textContent==='—'
        &&document.querySelector('#question-chip').textContent.includes('无待回答')
        &&!!card&&card.querySelector('.badge')?.textContent==='已中断'&&!card.querySelector('button.primary')
        &&!window.smokeObservations.rpc.some(x=>x.method==='question.answer'&&x.params.question_id===""" + json.dumps(stop_id) + """);
    })()""")
    ui.check('question.list preserves terminal RPC status enums', """(() => {
      const list=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='question.list'&&x.result);
      const expected=""" + json.dumps({multi_id: 'answered', custom_id: 'answered', cancel_id: 'cancelled',
                                     timeout_id: 'expired', stop_id: 'interrupted'}) + """;
      return Object.entries(expected).every(([id,status])=>list?.result.questions.some(q=>q.id===id&&q.status===status));
    })()""")
    # Expected default-global KB authorization denial is classified by the guard.
    ui.check('question browser has no errors approvals composer answers or XSS', """(() => {
      const calls=window.smokeObservations.rpc;
      return window.smokeObservations.errors===0
        &&document.scripts.length===window.smokeObservations.scripts
        &&document.images.length===window.smokeObservations.images
        &&typeof window.__smokeQuestionXss==='undefined'
        &&!calls.some(x=>{
          const expected=!x.transportError&&x.params?.scope==='global'&&
            ['kb.observe.summary','kb.category.list','kb.tag.list','kb.item.list'].includes(x.method)&&
            x.error?.code===-32020&&x.error?.data?.code==='kb_grant_denied';
          return (x.error||x.transportError)&&!expected;
        })
        &&!calls.some(x=>x.method==='approval.decide')
        &&!calls.some(x=>x.method==='session.submit');
    })()""")
    base.require(fixture.count == 5, 'questions fixture model request count differs')
    base.require(fixture.rejected == 0 and fixture.errors == 0,
                 'questions fixture rejected/stream-error')
    report['questions'].update({
        'multi_question_id': multi_id, 'multi_answer_id': multi_answer_id,
        'custom_question_id': custom_id, 'cancel_question_id': cancel_id,
        'timeout_question_id': timeout_id, 'stop_question_id': stop_id,
        'model_requests': fixture.count, 'duplicate_clicks': 1,
        'refresh_reassociated': True, 'late_answer_after_stop_rpc': False,
        'late_and_conflict_coverage': 'Rust storage/runtime; no cross-tab browser claim',
        'approval_rpc': False, 'narrow_requested_px': 438,
        'narrow_actual_px': narrow_size[0], 'xss': False,
    })
    report['checks'].extend([
        'questions native no-default choices', 'questions duplicate click idempotence',
        'questions refresh stable answer', 'questions custom text safe',
        'questions cancel and timeout needs_input', 'questions immediate stop late disabled',
        'questions measured narrow viewport and no approval',
    ])
