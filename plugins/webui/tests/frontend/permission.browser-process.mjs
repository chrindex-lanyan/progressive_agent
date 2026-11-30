import {setTimeout as delay} from 'node:timers/promises';

// pgid is the PID captured from this test's POSIX detached spawn.
export async function stopBrowserGroup(pgid, {kill=process.kill,now=()=>performance.now(),pause=delay}={}) {
  if(!Number.isSafeInteger(pgid)||pgid<=1) throw new RangeError('invalid detached browser process group');
  const send = signal => {
    try {kill(-pgid,signal); return true;}
    catch(error) {if(error.code==='ESRCH') return false; throw error;}
  };
  const waitForExit = async grace => {
    const deadline = now()+grace;
    while(send(0)) {
      const remaining = deadline-now();
      if(remaining<=0) return false;
      await pause(Math.min(remaining,50));
    }
    return true;
  };

  // The launcher can exit on TERM while members of its group are still alive.
  if(!send('SIGTERM')||await waitForExit(2000)) return;
  // A group can still be observable after KILL (e.g. unreaped children).
  if(send('SIGKILL')) await waitForExit(500);
}
