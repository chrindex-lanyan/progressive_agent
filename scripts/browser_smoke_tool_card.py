"""Assert the single collapsed tool-card disclosure in the real browser."""

import json

import browser_smoke as base
from browser_smoke_viewport import layout_frames
from marionette_driver.by import By

CARD = '#transcript-list .msg-tool.tool-card'
DETAILS = CARD + ' .tool-card-controls > details.tool-card-fold'
SUMMARY = DETAILS + ' > summary'


def _query(expression):
    return json.dumps(expression)


def exercise_tool_card_layout(ui, output):
    """Check both app widths and keep collapsed/expanded evidence frames."""
    ui.report['stage'] = 'single tool-card disclosure and monospace content'
    for name in ('desktop', 'narrow'):
        with layout_frames(ui, output, narrow=name == 'narrow'):
            _exercise_width(ui, output, name, 420 if name == 'narrow' else 1440,
                            900 if name == 'narrow' else 1000)


def _exercise_width(ui, output, name, width, height):
    card, details, summary = _query(CARD), _query(DETAILS), _query(SUMMARY)
    ui.js('document.querySelector(arguments[0])?.scrollIntoView({block:"center",inline:"nearest"});', CARD)
    collapsed = f"""(() => {{
      const card=document.querySelector({card}), details=document.querySelector({details}),
        summary=details?.querySelector(':scope > summary'), content=details?.querySelector(':scope > .tool-card-content');
      if(!card||!details||!summary||!content)return null;
      const folds=[...card.querySelectorAll('.tool-card-controls > details')];
      const sr=summary.getBoundingClientRect(), cr=card.getBoundingClientRect(),
        hr=card.querySelector(':scope > header').getBoundingClientRect(),
        title=card.querySelector('header h3'), tr=title?.getBoundingClientRect();
      return {{
        open:details.open, fold_count:folds.length,
        header_inset:Math.max(hr.left-cr.left,cr.right-hr.right,hr.top-cr.top,cr.bottom-hr.bottom),
        summary_count:details.querySelectorAll(':scope > summary').length,
        summary_text:summary.textContent.trim(), aria:summary.getAttribute('aria-label'),
        title:summary.getAttribute('title'), summary_box:[sr.width,sr.height],
        summary_right_gap:cr.right-sr.right, summary_top_gap:sr.top-cr.top,
        call_count:content.querySelectorAll('pre[data-tool-part="call"]').length,
        result_count:content.querySelectorAll('pre[data-tool-part="result"]').length,
        card_overflow:card.scrollWidth-card.clientWidth,
        page_overflow:document.documentElement.scrollWidth-document.documentElement.clientWidth,
        overlaps_title:!!tr&&sr.left<tr.right&&sr.right>tr.left&&sr.top<tr.bottom&&sr.bottom>tr.top
      }};
    }})()"""
    measured = ui.js('return ' + collapsed + ';')
    ui.report.setdefault('tool_card', {})[name + '-collapsed'] = measured
    ui.check(name + ' tool card starts as one collapsed 32px chevron disclosure', """(() => {
      const m=""" + collapsed + """;
      return !!m && m.open===false && m.fold_count===1 && m.summary_count===1
        && m.summary_text==='' && m.aria==='工具调用详情' && m.title==='展开或收起工具调用详情'
        && Math.abs(m.summary_box[0]-32)<=0.5 && Math.abs(m.summary_box[1]-32)<=0.5
        && m.summary_right_gap>=0 && m.summary_right_gap<=20
        && m.summary_top_gap>=0 && m.summary_top_gap<=20
        && m.call_count===1 && m.result_count===1
        && m.header_inset<=1.5 && m.card_overflow<=1 && m.page_overflow<=1 && !m.overlaps_title;
    })()""")
    ui.snapshot(output, 'tool-card-' + name + '-collapsed', width, height, preserve_scroll=True)

    ui.driver.find_element(By.CSS_SELECTOR, SUMMARY).click()
    base.wait_for('tool card expanded', lambda: ui.js(
        'return document.querySelector(arguments[0])?.open===true;', DETAILS))
    ui.js('document.querySelector(arguments[0])?.scrollIntoView({block:"start",inline:"nearest"});', CARD)
    expanded = f"""(() => {{
      const card=document.querySelector({card}), details=document.querySelector({details}),
        summary=details?.querySelector(':scope > summary'), content=details?.querySelector(':scope > .tool-card-content');
      if(!card||!details||!summary||!content)return null;
      const pres=[...content.querySelectorAll('pre')], blocks=[...content.querySelectorAll('pre,code')];
      const mono=node=>getComputedStyle(node).fontFamily.toLowerCase().includes('monospace');
      const sr=summary.getBoundingClientRect();
      const overlaps=node=>{{const r=node.getBoundingClientRect();return sr.left<r.right&&sr.right>r.left&&sr.top<r.bottom&&sr.bottom>r.top;}};
      return {{
        open:details.open, pre_count:pres.length,
        call_count:content.querySelectorAll('pre[data-tool-part="call"]').length,
        result_count:content.querySelectorAll('pre[data-tool-part="result"]').length,
        font_families:[...new Set(blocks.map(node=>getComputedStyle(node).fontFamily))],
        all_mono:blocks.length>0&&blocks.every(mono),
        rendered:pres.length>0&&pres.every(node=>node.getClientRects().length>0),
        content_overflow:content.scrollWidth-content.clientWidth,
        card_overflow:card.scrollWidth-card.clientWidth,
        page_overflow:document.documentElement.scrollWidth-document.documentElement.clientWidth,
        summary_overlap_content:pres.some(overlaps)
      }};
    }})()"""
    base.wait_for('tool card expanded content rendered', lambda: (ui.js('return ' + expanded + ';') or {}).get('rendered') is True)
    opened = ui.js('return ' + expanded + ';')
    ui.report.setdefault('tool_card', {})[name + '-expanded'] = opened
    ui.check(name + ' expanded tool content is monospace and contained', """(() => {
      const m=""" + expanded + """;
      return !!m && m.open===true && m.call_count===1 && m.result_count===1
        && m.all_mono && m.rendered && m.content_overflow<=1 && m.card_overflow<=1
        && m.page_overflow<=1 && !m.summary_overlap_content;
    })()""")
    ui.snapshot(output, 'tool-card-' + name + '-expanded', width, height, preserve_scroll=True)

    ui.driver.find_element(By.CSS_SELECTOR, SUMMARY).click()
    base.wait_for('tool card collapsed again', lambda: ui.js(
        'return document.querySelector(arguments[0])?.open===false;', DETAILS))
