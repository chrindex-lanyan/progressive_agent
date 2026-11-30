import test from 'node:test';
import assert from 'node:assert/strict';
import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {readFile,mkdtemp,rm} from 'node:fs/promises';
import {createServer} from 'node:http';
import {tmpdir} from 'node:os';
import {extname,join,resolve} from 'node:path';
import {fileURLToPath} from 'node:url';
import {stopBrowserGroup} from './permission.browser-process.mjs';

const staticDir = fileURLToPath(new URL('../../static/',import.meta.url));
const fixture = new URL('./permission.browser.fixture.mjs',import.meta.url);
const appEntry = '<script type="module" src="/static/app.mjs"></script>';
const mime = {'.js':'text/javascript','.mjs':'text/javascript','.css':'text/css'};
const browsers = [
  ['chromium', (profile,url) => ['--headless','--disable-gpu','--disable-dev-shm-usage','--disable-background-networking',
    '--no-first-run','--no-default-browser-check','--user-data-dir='+profile,'--window-size=420,800',url]],
  ['firefox', (profile,url) => ['--headless','--no-remote','--profile',profile,url]],
];

for(const [engine,args] of browsers)test(engine+' smoke: permission and approval', {timeout:28000}, async t => {
  const index = await readFile(join(staticDir,'index.html'),'utf8');
  assert.ok(index.includes(appEntry),'production app entry missing');
  const page = index.replace(appEntry, '<script type="module" src="/fixture.mjs"></script>');
  let deliver;
  const result = new Promise(resolveReport => {deliver=resolveReport;});
  const server = createServer(async (req,res) => {
    try {
      const path = new URL(req.url,'http://127.0.0.1').pathname;
      const write = (type,body) => {res.setHeader('Content-Type',type+'; charset=utf-8'); res.end(body);};
      if(req.method==='POST'&&path==='/result') {
        let body=''; for await(const chunk of req) {body+=chunk; if(body.length>32768) throw Error('browser report too large');}
        deliver(JSON.parse(body)); res.writeHead(204).end(); return;
      }
      if(req.method==='GET'&&path==='/') {write('text/html',page);return;}
      if(req.method==='GET'&&path==='/fixture.mjs') {write('text/javascript',await readFile(fixture));return;}
      if(req.method==='GET'&&path.startsWith('/static/')) {
        const asset = resolve(staticDir,path.slice('/static/'.length));
        const type = mime[extname(asset)];
        if(asset.startsWith(staticDir)&&type) {write(type,await readFile(asset));return;}
      }
      res.writeHead(404).end();
    } catch(error) {
      deliver({ok:false,error:error.message}); res.writeHead(500).end();
    }
  });
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  const profile = await mkdtemp(join(tmpdir(),'pa-webui-permission-'));
  t.after(async () => {
    server.closeAllConnections(); await new Promise(done => server.close(done));
    await rm(profile,{recursive:true,force:true,maxRetries:3});
  });
  const url = 'http://127.0.0.1:'+server.address().port+'/';
  const browser = spawn(engine,args(profile,url),{detached:true,stdio:['ignore','ignore','pipe']});
  const pgid = browser.pid;
  let stderr=''; browser.stderr.setEncoding('utf8').on('data',chunk => {stderr=(stderr+chunk).slice(-4000);});
  const exited = new Promise(done => {
    browser.once('error',error => done(error.message));
    browser.once('exit',(code,signal) => done('exit '+code+' '+signal));
  });
  const failOnExit = exited.then(reason => {throw Error(engine+' stopped before posting results: '+reason+'\n'+stderr);});
  let timer;
  const timeout = new Promise((_,reject) => {timer=setTimeout(() => reject(Error(engine+' did not report browser assertions\n'+stderr)),20000);});
  try {
    const report = await Promise.race([result,failOnExit,timeout]);
    assert.equal(report.ok,true,report.error);
    t.diagnostic(report.checks);
  } finally {
    clearTimeout(timer);
    try {
      if(pgid!==undefined) await stopBrowserGroup(pgid);
    } finally {
      // Neither inherited stderr nor a lingering launcher may extend the cleanup deadline.
      browser.stderr.destroy();
      browser.unref();
    }
  }
});
