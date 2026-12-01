"""Default workspace KB basics driven by the isolated browser smoke."""

import json

import browser_smoke as base


def exercise_kb_workspace_basics(ui):
    ui.open_workspace_settings(js=True)
    ui.click('#settings-tab-kb')
    base.wait_for('kb workspace loaded', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.observe.summary'&&x.result);"))
    ui.check('kb panel loads summary, categories, tags and items via RPC', """(() => {
          const summary=document.querySelector('#settings-kb-summary').textContent;
          const methods=window.smokeObservations.rpc.map(x=>x.method);
          return summary.includes('范围：workspace') && summary.includes('条目')
            && methods.includes('kb.category.list') && methods.includes('kb.tag.list') && methods.includes('kb.item.list')
            && document.querySelector('#settings-kb-grants').textContent.length>0
            && document.querySelector('#settings-panel-kb').textContent.includes('不直接访问数据库');
        })()""")
    ui.js("document.querySelector('#settings-kb-categories-details').open=true;return true;")
    ui.type('#settings-kb-category-name', 'Smoke category')
    ui.click('#settings-kb-category-create')
    base.wait_for('kb category listed', lambda: ui.js(
        "return document.querySelector('#settings-kb-categories').textContent.includes('Smoke category');"))
    category_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.category.create'&&x.result)?.result?.category?.id;")
    ui.js("document.querySelector('#settings-kb-categories-details').open=true;const s=document.querySelector('#settings-kb-category-select');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.js("const e=document.querySelector('#settings-kb-category-rename-name');e.value='Smoke category renamed';e.dispatchEvent(new Event('input',{bubbles:true}));return e.value;")
    ui.click('#settings-kb-category-rename')
    base.wait_for('kb category renamed via CAS', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.category.rename'&&x.result)&&document.querySelector('#settings-kb-categories').textContent.includes('Smoke category renamed');"))
    ui.check('kb category rename sends id and expected revision', """(() => {
          const rename=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.category.rename'&&x.result);
          return !!rename && rename.params.id===""" + json.dumps(category_id) + """
            && rename.params.name==='Smoke category renamed' && Number.isInteger(rename.params.expected_revision);
        })()""")
    ui.js("const s=document.querySelector('#settings-kb-category-select');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.js("const s=document.querySelector('#settings-kb-category-move-parent');s.value='';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.click('#settings-kb-category-move')
    base.wait_for('kb category move sent', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.category.move'&&x.result);"))
    ui.check('kb category move sends parent and expected revision', """(() => {
          const move=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.category.move'&&x.result);
          return !!move && move.params.id===""" + json.dumps(category_id) + """
            && move.params.parent_id===null && Number.isInteger(move.params.expected_revision);
        })()""")
    ui.js("document.querySelector('#settings-kb-tags-details').open=true;return true;")
    ui.type('#settings-kb-tag-name', 'smoke-tag')
    ui.click('#settings-kb-tag-create')
    base.wait_for('kb tag listed', lambda: ui.js(
        "return document.querySelector('#settings-kb-tags').textContent.includes('smoke-tag');"))
    tag_id = ui.js("return [...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.tag.create'&&x.result)?.result?.tag?.id;")
    ui.js("document.querySelector('#settings-kb-items-details').open=true;return true;")
    ui.js("const s=document.querySelector('#settings-kb-item-category');s.value=" + json.dumps(category_id) + ";s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.type('#settings-kb-item-title', 'Smoke knowledge item')
    ui.type('#settings-kb-item-body', 'Smoke KB body for search.')
    ui.js("const s=document.querySelector('#settings-kb-item-status');s.value='active';s.dispatchEvent(new Event('change',{bubbles:true}));return s.value;")
    ui.type('#settings-kb-item-process', 'Smoke process note')
    ui.type('#settings-kb-item-structure', 'Smoke structure note')
    ui.type('#settings-kb-item-relation', 'Smoke relation summary')
    ui.type('#settings-kb-item-tags', 'smoke-tag')
    ui.click('#settings-kb-item-create')
    base.wait_for('kb item created', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.create'&&x.result);"))
    ui.check('kb item create maps tag name to UUID and omits default confidence', """(() => {
          const create=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.create'&&x.result);
          return !!create && create.params.scope==='workspace' && create.params.status==='active'
            && create.params.category_id===""" + json.dumps(category_id) + """
            && JSON.stringify(create.params.tags)===JSON.stringify([""" + json.dumps(tag_id) + """])
            && !Object.hasOwn(create.params,'confidence')
            && document.querySelector('#settings-kb-items').textContent.includes('Smoke knowledge item');
        })()""")
    ui.js("const b=[...document.querySelectorAll('#settings-kb-items button')].find(x=>x.textContent==='打开详情');b.click();return true;")
    base.wait_for('kb tagged item detail resolves tag names to IDs', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.get'&&x.result)&&document.querySelector('#settings-kb-item-tags').value===" + json.dumps(tag_id) + "&&document.querySelector('#settings-kb-items').textContent.includes('smoke-tag');"))
    ui.check('kb opened item keeps tag name visible and UUID in edit field', """(() => {
          const get=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.get'&&x.result);
          return !!get && document.querySelector('#settings-kb-item-tags').value===""" + json.dumps(tag_id) + """
            && document.querySelector('#settings-kb-items').textContent.includes('smoke-tag')
            && get.result.item.tags.includes('smoke-tag');
        })()""")
    ui.click('#settings-kb-item-update')
    base.wait_for('kb tagged item updates successfully', lambda: ui.js(
        "return window.smokeObservations.rpc.some(x=>x.method==='kb.item.update'&&x.result);"))
    ui.check('kb update submits tag UUID and keeps the tag name after reload', """(() => {
          const update=[...window.smokeObservations.rpc].reverse().find(x=>x.method==='kb.item.update'&&x.result);
          return !!update && JSON.stringify(update.params.tags)===JSON.stringify([""" + json.dumps(tag_id) + """])
            && document.querySelector('#settings-kb-items').textContent.includes('smoke-tag');
        })()""")
    base.wait_for('kb tagged item update completed', lambda: ui.js(
        "return document.querySelector('#settings-kb-status').textContent.includes('条目已更新');"))
    return category_id, tag_id
