"""Check the settled conversation, composer metrics and model inspector at both default widths."""

from browser_smoke_viewport import layout_frames


def exercise_conversation_layout(ui, output):
    for name in ('desktop', 'narrow'):
        with layout_frames(ui, output, narrow=name == 'narrow') as capture:
            _exercise_layout(ui, name, capture)


def _exercise_layout(ui, name, capture):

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
    ui.check(name + ' turn work rows use one vertical gap', """(() => {
      const bodies=[...document.querySelectorAll('.turn-work-body')].filter(b=>b.getClientRects().length);
      return bodies.every(body=>{
        const kids=[...body.children].filter(el=>el.getClientRects().length);
        if(kids.length<2)return true;
        const gap=parseFloat(getComputedStyle(body).rowGap)||0;
        const rects=kids.map(el=>el.getBoundingClientRect());
        return kids.every(el=>{const s=getComputedStyle(el);return Math.abs(parseFloat(s.marginTop))<0.5&&Math.abs(parseFloat(s.marginBottom))<0.5;})
          && rects.slice(1).every((r,i)=>Math.abs((r.top-rects[i].bottom)-gap)<=0.5);
      });
    })()""")
    ui.panel('#activity-details')
    ui.expand_run_history()
    ui.check(name + ' session tool cards align padding and keep list disclosures inline', """(() => {
      const panel=document.querySelector('#activity-details');
      if(!panel?.open||!panel.getClientRects().length)return false;
      const rect=e=>e.getBoundingClientRect(), style=e=>getComputedStyle(e);
      const ps=style(panel), pr=rect(panel);
      const padL=parseFloat(ps.paddingLeft), padR=parseFloat(ps.paddingRight), padT=parseFloat(ps.paddingTop);
      if(!(padL>=12&&padR>=12&&padT>=12))return false;
      const contentLeft=pr.left+parseFloat(ps.borderLeftWidth)+padL;
      const contentRight=pr.right-parseFloat(ps.borderRightWidth)-padR;
      const heading=panel.querySelector('#queue-heading');
      const content=panel.querySelector('#activity-content');
      if(!heading||!content||Math.abs(rect(heading).left-contentLeft)>0.5||Math.abs(rect(content).left-contentLeft)>0.5)return false;
      const subheads=[...content.querySelectorAll('.activity-subhead h4')].filter(e=>e.getClientRects().length);
      if(subheads.some(e=>Math.abs(rect(e).left-contentLeft)>0.5))return false;
      const runs=[...panel.querySelectorAll('#runs-list > .run-item')].filter(e=>e.getClientRects().length);
      const runLefts=new Set(runs.map(e=>{const s=style(e),r=rect(e);return Math.round((r.left+parseFloat(s.borderLeftWidth)+parseFloat(s.paddingLeft))*10)/10;}));
      if(runLefts.size>1)return false;
      if(runs.some(e=>{const head=e.querySelector('.run-head');return !head||rect(head).height<40||head.scrollWidth>head.clientWidth+1;}))return false;
      const jobs=[...document.querySelectorAll('#jobs-list > .job-item')].filter(e=>e.getClientRects().length);
      if(jobs.some(e=>{const s=style(e),r=rect(e);return parseFloat(s.paddingLeft)<8||parseFloat(s.paddingRight)<8||r.left<contentLeft-0.5||r.right>contentRight+0.5;}))return false;
      const embedded=[...document.querySelectorAll('#inspector-session-space :is(.queue-ids,.job-output-details,.approval-raw,.team-member-meta,.settings-team-completion-report,.history-results .card > details)')]
        .filter(e=>e.getClientRects().length);
      return embedded.every(e=>{const s=style(e);return parseFloat(s.paddingLeft)<=0.5&&parseFloat(s.paddingRight)<=0.5&&parseFloat(s.borderLeftWidth)<=0.5&&parseFloat(s.borderRightWidth)<=0.5;});
    })()""")
    ui.report.setdefault('session_pulse_probe', {})[name] = ui.js("""return (()=>{
      const pulse=document.querySelector('#session-pulse'), composer=document.querySelector('#composer-form');
      if(!pulse||!composer)return null;
      const card=composer.querySelector('.composer-card'), footer=composer.querySelector('.composer-footer'), send=footer?.querySelector('#send-btn');
      const box=node=>{if(!node)return null;const r=node.getBoundingClientRect();return {left:r.left,right:r.right,top:r.top,bottom:r.bottom,width:r.width,height:r.height};};
      return {viewport:[innerWidth,innerHeight],pulse:box(pulse),shown:!pulse.hidden,composer:box(composer),
        card:box(card),footer:box(footer),send:box(send),footer_scroll:footer?[footer.clientWidth,footer.scrollWidth]:null,
        metrics:[...pulse.querySelectorAll('.pulse-metric')].map(n=>({box:box(n),value:n.textContent.trim()})),
        runs:document.querySelector('#activity-details').querySelectorAll('#runs-list .run-item').length,
        scroll:[pulse.clientWidth,pulse.scrollWidth],
        tps:document.querySelector('#pulse-tps-metric')?.title, context:document.querySelector('#pulse-context-metric')?.title};
    })()""")
    ui.check(name + ' session metrics center under the composer card without horizontal overflow', """(() => {
      const form=document.querySelector('#composer-form');
      const pulse=form?.querySelector(':scope > #session-pulse'), card=form?.querySelector('.composer-card');
      const footer=form?.querySelector('.composer-footer'), send=footer?.querySelector('#send-btn');
      const panel=document.querySelector('#activity-details');
      if(!pulse||pulse.hidden||!card||!send||!panel?.open)return false;
      const pr=pulse.getBoundingClientRect(),cr=card.getBoundingClientRect();
      const metrics=[...pulse.querySelectorAll('.pulse-metric')];
      const values=['pulse-rounds','pulse-steps','pulse-tps','pulse-total-tokens','pulse-cache-rate','pulse-context']
        .map(id=>pulse.querySelector('#'+id)?.textContent?.trim());
      const runs=panel.querySelectorAll('#runs-list .run-item').length;
      const rects=metrics.map(e=>e.getBoundingClientRect());
      const rows=new Set(rects.map(r=>Math.round(r.top)));
      const centerDelta=Math.abs((pr.left+pr.right)/2-(cr.left+cr.right)/2);
      // Measure the wrapped metrics rather than require a particular CSS layout implementation.
      return pr.width>0 && centerDelta<=1.5 && pr.top>=cr.bottom-1
        && pr.left>=form.getBoundingClientRect().left-1 && pr.right<=form.getBoundingClientRect().right+1
        && footer.scrollWidth<=footer.clientWidth+1
        && pulse.scrollWidth<=pulse.clientWidth+1 && metrics.length===6
        && rects.every(r=>r.width>0&&r.height>=12&&r.left>=pr.left-1&&r.right<=pr.right+1&&r.top>=pr.top-1&&r.bottom<=pr.bottom+1)
        && rows.size<=4
        && values.every(Boolean) && Number(values[0].replaceAll(',',''))===runs && /^[0-9]+$/.test(values[1].replaceAll(',',''))
        && pulse.querySelector('#pulse-tps-metric dt')?.textContent==='tok/s'
        && pulse.querySelector('#pulse-context-label')?.textContent==='上下文';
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
