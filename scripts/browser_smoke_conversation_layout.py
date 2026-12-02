"""Check the settled conversation, composer metrics and model inspector at both default widths."""

import browser_smoke as base


def exercise_conversation_layout(ui, output):
    _exercise_layout(ui, output, 'desktop', 1440, 1000)
    zoomed = True  # Setup can fail after changing Firefox's zoom.
    try:
        zoomed = ui.set_narrow_viewport(420)
        _exercise_layout(ui, output, 'narrow', 420, 900)
    finally:
        try:
            if zoomed:
                ui.set_page_zoom(1)
        finally:
            ui.driver.set_window_rect(width=1440, height=1000)


def _exercise_layout(ui, output, name, width, height):
    def capture(image, *, verify=False):
        measured = None
        if name == 'narrow':
            measured = base.wait_for(image + ' exact CSS viewport', lambda: ui.js(
                "return innerWidth===420 && matchMedia('(width: 420px)').matches && [innerWidth,innerHeight];"))
        ui.snapshot(output, image, width, height, verify=verify, expected_size=measured)

    # The shell shares a gutter, but prose is centered inside the scrollport
    # and limited to the visual guide's 47rem reading measure.
    measure_alignment = """(() => {
      const scroll=document.querySelector('#conversation-scroll');
      const reader=document.querySelector('#transcript-list')?.getBoundingClientRect();
      if(!scroll||!reader)return null;
      const style=getComputedStyle(scroll), paddingLeft=parseFloat(style.paddingLeft);
      const contentLeft=scroll.getBoundingClientRect().left+scroll.clientLeft+paddingLeft;
      const contentWidth=scroll.clientWidth-paddingLeft-parseFloat(style.paddingRight);
      const expectedWidth=Math.min(contentWidth,47*parseFloat(getComputedStyle(document.documentElement).fontSize));
      const expectedLeft=contentLeft+(contentWidth-expectedWidth)/2;
      const shell=Object.fromEntries(['.chat-header > div','#composer-input','.composer-controls']
        .map(s=>[s,document.querySelector(s)?.getBoundingClientRect().left??null]));
      const lefts=[contentLeft,...Object.values(shell)];
      const aligned=expectedWidth>0&&lefts.every(Number.isFinite)&&Math.max(...lefts)-Math.min(...lefts)<=1
        &&Math.abs(reader.left-expectedLeft)<=1&&Math.abs(reader.width-expectedWidth)<=1;
      return {...shell,'#transcript-list':reader.left,content_left:contentLeft,content_width:contentWidth,
        reading_width:reader.width,expected_reading_left:expectedLeft,expected_reading_width:expectedWidth,aligned};
    })()"""
    capture(name, verify=True)
    ui.report.setdefault('alignment', {})[name] = ui.js('return ' + measure_alignment + ';')
    ui.check(name + ' uses one horizontal spacing rhythm', measure_alignment + '?.aligned===true')
    ui.panel('#activity-details')
    ui.report.setdefault('session_pulse_probe', {})[name] = ui.js("""return (()=>{
      const pulse=document.querySelector('#session-pulse'), composer=document.querySelector('#composer-form');
      if(!pulse||!composer)return null;
      const footer=composer.querySelector('.composer-footer'), send=footer?.querySelector('#send-btn');
      const box=node=>{if(!node)return null;const r=node.getBoundingClientRect();return {left:r.left,right:r.right,top:r.top,bottom:r.bottom,width:r.width,height:r.height};};
      return {viewport:[innerWidth,innerHeight],pulse:box(pulse),shown:!pulse.hidden,composer:box(composer),
        footer:box(footer),send:box(send),footer_scroll:footer?[footer.clientWidth,footer.scrollWidth]:null,
        metrics:[...pulse.querySelectorAll('.pulse-metric')].map(n=>({box:box(n),value:n.textContent.trim()})),
        runs:document.querySelector('#activity-details').querySelectorAll('#runs-list .run-item').length,
        scroll:[pulse.clientWidth,pulse.scrollWidth],
        tps:document.querySelector('#pulse-tps-metric')?.title, context:document.querySelector('#pulse-context-metric')?.title};
    })()""")
    ui.check(name + ' session metrics fit the composer footer beside send without horizontal overflow', """(() => {
      const footer=document.querySelector('#composer-form .composer-footer');
      const pulse=footer?.querySelector(':scope > #session-pulse'), send=footer?.querySelector('#send-btn');
      const panel=document.querySelector('#activity-details');
      if(!pulse||pulse.hidden||!send||!panel?.open)return false;
      const pr=pulse.getBoundingClientRect(),fr=footer.getBoundingClientRect(),sr=send.getBoundingClientRect();
      const metrics=[...pulse.querySelectorAll('.pulse-metric')];
      const values=['pulse-rounds','pulse-steps','pulse-tps','pulse-total-tokens','pulse-cache-rate','pulse-context']
        .map(id=>pulse.querySelector('#'+id)?.textContent?.trim());
      const runs=panel.querySelectorAll('#runs-list .run-item').length;
      const rects=metrics.map(e=>e.getBoundingClientRect());
      const rows=new Set(rects.map(r=>Math.round(r.top)));
      // Measure the wrapped metrics rather than require a particular CSS layout implementation.
      return pr.width>0 && pr.left>=fr.left-1 && pr.right<=fr.right+1 && pr.top>=fr.top-1 && pr.bottom<=fr.bottom+1
        && sr.width>0 && pr.right<=sr.left+1 && footer.scrollWidth<=footer.clientWidth+1
        && pulse.scrollWidth<=pulse.clientWidth+1 && metrics.length===6
        && rects.every(r=>r.width>0&&r.height>=12&&r.left>=pr.left-1&&r.right<=pr.right+1&&r.top>=pr.top-1&&r.bottom<=pr.bottom+1)
        && rows.size<=4
        && values.every(Boolean) && Number(values[0].replaceAll(',',''))===runs && /^[0-9]+$/.test(values[1].replaceAll(',',''))
        && /TPS|输出速率/.test(pulse.querySelector('#pulse-tps-metric')?.title)
        && pulse.querySelector('#pulse-context-metric')?.title.includes('上下文');
    })()""")
    ui.report.setdefault('session_pulse', {})[name] = ui.js("""return (() => {
      const pulse=document.querySelector('#session-pulse'),r=pulse.getBoundingClientRect();
      return {top:r.top,bottom:r.bottom,viewport:window.innerWidth,
        columns:getComputedStyle(pulse).gridTemplateColumns,
        values:Object.fromEntries(['pulse-rounds','pulse-steps','pulse-tps','pulse-total-tokens','pulse-cache-rate','pulse-context']
          .map(id=>[id,document.querySelector('#'+id).textContent]))};
    })()""")
    ui.panel('#model-panel')
    ui.check(name + ' readable model controls', "['#model-provider','#model-select','#prompt-override'].every(s=>{const r=document.querySelector(s).getBoundingClientRect();return r.width>=160&&r.height>=20;})")
    ui.check(name + ' readable model binding text', "(()=>{const e=document.querySelector('#model-binding'),r=e.getBoundingClientRect();return r.width>0&&r.height>=12&&getComputedStyle(e).fontSize!=='0px'&&e.textContent.trim().length>0;})()")
    if name == 'narrow':
        ui.check('narrow workbench gear sits in the topbar and covers no inspector field', """(() => {
          const b=document.querySelector('#app-menu-btn').getBoundingClientRect();
          const bar=document.querySelector('.topbar').getBoundingClientRect();
          const overlaps=[...document.querySelectorAll('#inspector input,#inspector select,#inspector textarea')]
            .some(e=>{const r=e.getBoundingClientRect();return b.left<r.right&&b.right>r.left&&b.top<r.bottom&&b.bottom>r.top;});
          return b.top>=bar.top-1 && b.bottom<=bar.bottom+1 && b.right<=window.innerWidth+1 && !overlaps;
        })()""")
        ui.report['inspector_metrics'] = ui.js("""return (() => {
          const box=s=>{const e=document.querySelector(s);if(!e)return null;const r=e.getBoundingClientRect();return {left:Math.round(r.left*10)/10,width:Math.round(r.width*10)/10};};
          const inspector=document.querySelector('#inspector');
          return {viewport:window.innerWidth, inspector:box('#inspector'), padding:getComputedStyle(inspector).paddingLeft,
            nav:box('#inspector-nav'), heading:box('#inspector > .section-heading h2'),
            summary:box('#model-panel > summary'), content:box('#model-panel > #model-state')};
        })()""")
    capture(name + '-settings')
    ui.close_inspector()
