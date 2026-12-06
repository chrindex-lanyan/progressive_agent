"""Two private workspace workers, a loopback model, Firefox and real downloaded files."""
import base64
import hashlib
import os
from pathlib import Path
import json
from uuid import uuid4

import browser_smoke as base
from browser_smoke_browser import Browser
from browser_smoke_images import fixture_exchange, upload_png


def exercise_asset_download(driver, api, endpoint, token, a, b, downloads):
    report={'checks':[]}
    ui=Browser(driver,report)
    spaces=[api.rpc('workbench.add',{'directory':str(folder)})['workspace']['id'] for folder in (a,b)]
    session=[api.rpc('session.create',{'operation_id':str(uuid4()),'title':title},wid)['id']
             for wid,title in zip(spaces,['Shared source','Shared recipient'])]
    aw,bw=spaces
    sa,sb=session
    png=upload_png(1701)
    text=b'A_FILE_SENTINEL\n'+b'read-only selected data\n'*4500
    (a/'input.png').write_bytes(png)
    (a/'scope.txt').write_bytes(text)
    request={'session_id':sa,'operation_id':str(uuid4()),'text':'synthetic read A scope','images':[{'path':'input.png'}]}
    _, reply=api.post('/rpc',{'jsonrpc':'2.0','id':1,'method':'session.submit','params':request},aw)
    base.require('result' in (reply or {}), 'source image submit: '+str((reply or {}).get('error')))
    def sources():
        rows=api.rpc('session.asset_grant.sources',{'session_id':sa},aw)['items']
        return rows if {row['source']['kind'] for row in rows}=={'input_image','tool_artifact'} else None
    rows=base.wait_for('accepted original and real file.read artifact',sources,seconds=40)
    by_document={}
    if fixture_dir:=os.environ.get('PA_DOCUMENT_TEST_FIXTURES'):
        expected={f:(Path(fixture_dir)/('sample.'+f)).read_bytes() for f in ('docx','xlsx','pptx','pdf')}
        for pair in [('docx','xlsx'),('pptx','pdf')]:
            uploads=[]
            for fmt in pair:
                raw=expected[fmt]
                upload_id=str(uuid4())
                identity={'session_id':sa,'upload_id':upload_id}
                api.rpc('session.document_upload.begin',{**identity,'format':fmt,'bytes':len(raw),'sha256':hashlib.sha256(raw).hexdigest()},aw)
                for start in range(0,len(raw),49152):
                    api.rpc('session.document_upload.chunk',{**identity,'offset':start,'data_base64':base64.b64encode(raw[start:start+49152]).decode('ascii')},aw)
                api.rpc('session.document_upload.finish',identity,aw)
                uploads.append({'upload_id':upload_id})
            api.rpc('session.submit',{'session_id':sa,'operation_id':str(uuid4()),'text':'synthetic accepted document originals','documents':uploads},aw)
            def accepted():
                page=api.rpc('session.input.documents.page',{'session_id':sa,'limit':32},aw)
                found=[i['document'] for i in page['items'] if i['consumed_by'] and i['document']['format'] in pair]
                return found if len(found)==2 else None
            for document in base.wait_for('two accepted document originals',accepted,seconds=40):
                doc_id=document['document_id']
                by_document[doc_id]=(document['format'],expected[document['format']])
                rows.append({'source':{'kind':'input_document','document_id':doc_id},'reference':document['asset'],'media_type':document['media_type']})
    driver.set_window_rect(width=1440,height=1000)
    driver.navigate(endpoint+'/')
    ui.type('#token-input',token)
    ui.click('#login-btn')
    ui.check('workbench login',"!document.querySelector('#app-view').hidden")
    def select(wid,sid):
        ui.js('location.hash=arguments[0];', 'workspace='+wid+'&session='+sid)
        ui.check('selected scoped session '+sid,"document.querySelector('#manage-session-id')?.value==="+json.dumps(sid)+
                 "&&document.querySelector('#composer-input')?.disabled===false&&!!document.querySelector('#composer-attachment-area')")
        if ui.js("return document.querySelector('#composer-attachment-area').hidden;"):
            ui.click('#composer-attachment-toggle')
        if ui.js("return document.querySelector('#composer-attachment-session-documents-panel').hidden;"):
            ui.click('#composer-attachment-session-documents')
    def action(label,identity=None):
        ident=json.dumps(identity);label_js=json.dumps(label)
        script="""(()=>{const root=document.querySelector('#session-documents'),id=IDENT;
          const candidates=id?[...root.querySelectorAll('div,article,section')].filter(n=>n.textContent.includes(id)
            &&[...n.querySelectorAll('button')].some(b=>b.textContent===LABEL)):[];
          const source=id?candidates.find(n=>!candidates.some(child=>child!==n&&n.contains(child))):root;
          const button=[...(source?.querySelectorAll('button')??[])].find(b=>b.textContent===LABEL);
          return button&&!button.disabled&&button.getClientRects().length?button:null;})()""".replace('IDENT',ident).replace('LABEL',label_js)
        base.wait_for('click '+label+' '+(identity or ''),lambda:ui.js('const b='+script+';if(!b)return false;b.click();return true;'))
        report['checks'].append(label)
    select(aw,sa)
    action('查看可共享原图和工具成果')
    # getRandomValues remains available in browsers that omit randomUUID.
    ui.js("const page=window.wrappedJSObject||window; Object.defineProperty(page.crypto,'randomUUID',{configurable:true,value:undefined});")
    ui.check('source sees both download scopes',"document.querySelector('#session-documents').textContent.includes('跨工作区下载限本次登录领取一次')")
    model_text_enabled='workbench.asset_grant.model_text' in api.rpc('workbench.info',{})['capabilities']
    for row in rows:
        sid=row['source'].get('source_id') or row['source']['document_id']
        text_original=row['source']['kind']=='tool_artifact' and row['media_type']=='text/plain; charset=utf-8'
        action('选择跨工作区授权用途' if model_text_enabled and text_original else '授予另一工作区单次下载',sid)
        ui.type('#session-documents input[aria-label="接收工作区 UUID"]',bw)
        ui.type('#session-documents input[aria-label="接收会话 UUID"]',sb)
        action('确认跨工作区单次下载',sid)
        ui.check('operator sees explicit lifetime',"document.querySelector('#session-documents').textContent.includes('本次登录单次下载')")
    # An independently authenticated connection has no transfer authority.
    base.require(api.rpc('workbench.asset_grant.list',{'workspace_id':bw,'session_id':sb})=={'grants':[]},'grant escaped the granting login')
    select(bw,sb)
    action('查看共享授权')
    _,_,listing=fixture_exchange(ui,'workbench.asset_grant.list',{'workspace_id':bw,'session_id':sb})
    grants=listing['result']['grants']
    base.require(len(grants)==len(rows) and all(g['lifetime']=='login_once' and 'can_start' not in g for g in grants),'legacy grant list changed')
    results=[]
    for grant in grants:
        src=grant['source'];sid=src.get('source_id') or src['document_id'];kind=src['kind']
        action('准备下载',sid)
        action('保存到本地',sid)
        if kind=='input_document':
            ext,expected=by_document[sid]
            path=downloads/f'shared-document-{sid}.{ext}'
        else:
            ext='png' if kind=='input_image' else 'txt'
            path=downloads/f'shared-{kind}-{sid}-{src["ordinal"]+1}.{ext}'
            expected=png if kind=='input_image' else text[:grant['reference']['bytes']]
        # Firefox may create the destination before it finishes its .part file.
        base.wait_for('cross-workspace saved '+kind, lambda: path.is_file()
                      and path.stat().st_size == len(expected) and not any(downloads.glob('*.part')))
        actual=path.read_bytes()
        base.require(actual==expected and hashlib.sha256(actual).hexdigest()==grant['reference']['sha256'],'different bytes delivered')
        query={'workspace_id':bw,'session_id':sb,'grant_id':grant['grant_id']}
        _,_,used=fixture_exchange(ui,'workbench.asset_grant.read',query)
        base.require((used or {}).get('error',{}).get('code')==-32021,'completed download restarted')
        _,other=api.post('/rpc',{'jsonrpc':'2.0','id':1,'method':'workbench.asset_grant.read','params':query})
        base.require((other or {}).get('error',{}).get('code')==-32021,'other login could read a known grant')
        if not results:
            action('查看共享授权')
            ui.check('verified local bytes survive a grant refresh',
                     "document.querySelector('#session-documents').textContent.includes('授权列表已刷新')&&"
                     "[...document.querySelectorAll('#session-documents button')].some(b=>b.textContent==='保存到本地'&&!b.disabled)")
            select(aw,sa)
            select(bw,sb)
            action('查看共享授权')
            ui.check('reopening shows a claimed grant without offering another transfer',
                     "[...document.querySelectorAll('#session-documents .artifact-actions')].some(n=>n.textContent.includes("
                     +json.dumps(sid)+")&&n.textContent.includes('已领取')&&[...n.querySelectorAll('button')].every(b=>b.textContent!=='准备下载'))")
        action('撤销授权',sid)
        args={'workspace_id':bw,'session_id':sb,'grant_id':grant['grant_id']}
        base.wait_for('cross-workspace revoke denied reads',lambda:(fixture_exchange(ui,'workbench.asset_grant.read',args)[2] or {}).get('error',{}).get('code')==-32021)
        results.append({'kind':kind,'format':ext,'sha256':grant['reference']['sha256'],'bytes':len(actual),'revoked':True})
    events=api.rpc('session.events',{'session_id':sb,'after_seq':'0','limit':64},bw)['events']
    audits=[e for e in events if e['type']=='session.asset_grant.access']
    base.require(len(audits)==len(grants) and {e['payload']['grant_id'] for e in audits}=={g['grant_id'] for g in grants},'receiving worker has wrong download receipts')
    image=next(row for row in rows if row['source']['kind']=='input_image')
    create={'source_workspace_id':aw,'source_session_id':sa,'consumer_workspace_id':bw,'consumer_session_id':sb,
            'source':image['source'],'expected_sha256':image['reference']['sha256'],'confirmed':True}
    own=api.rpc('workbench.asset_grant.create',{**create,'operation_id':str(uuid4())})['grant']
    request={'workspace_id':bw,'session_id':sb,'grant_id':own['grant_id']}
    first=api.rpc('workbench.asset_grant.read',{**request,'limit':3})
    base.require(first['next_offset']==3 and not first['eof'],'first page was not bounded')
    base.require(api.rpc('workbench.asset_grant.revoke',request)['revoked'],'could not revoke between pages')
    api.rpc('workbench.asset_grant.read',{**request,'download_id':first['download_id'],'offset':3},denied=True)
    before_archive=api.rpc('workbench.asset_grant.create',{**create,'operation_id':str(uuid4())})['grant']
    for transition in ('archive','restore'):
        api.rpc('session.'+transition,{'session_id':sa,'operation_id':str(uuid4())},aw)
    api.rpc('workbench.asset_grant.read',{'workspace_id':bw,'session_id':sb,'grant_id':before_archive['grant_id']},denied=True)
    return {'passed':True,'checks':report['checks'],'assets':results,'receiving_audits':len(audits),'second_login_denied':True,'revoked_between_pages':True,'restore_did_not_revive':True}
