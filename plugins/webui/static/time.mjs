const zonedTime=/^(\d{4}-\d{2}-\d{2}T(?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d)(?:\.\d{1,9})?(Z|[+-]\d{2}:\d{2})$/;
const two=value=>String(value).padStart(2,'0');

// A record supplies an instant, not a wall clock. Only its label is localized;
// callers retain the original timestamp for identity, ordering and exports.
export function formatLocalTime(raw) {
  const parts=typeof raw==='string'&&zonedTime.exec(raw);
  if(!parts||parts[0]!==raw)return null;
  const date=new Date(parts[1]+parts[2]),day=parts[1].slice(0,10),calendar=new Date(day);
  // Date may silently normalize a nonexistent day such as February 30.
  if(!Number.isFinite(+date)||!Number.isFinite(+calendar)||!calendar.toISOString().startsWith(day+'T'))return null;
  return String(date.getFullYear()).padStart(4,'0')+'-'+two(date.getMonth()+1)+'-'+two(date.getDate())
    +' '+two(date.getHours())+':'+two(date.getMinutes())+':'+two(date.getSeconds());
}

// Render a start/end pair as `[start] - [end]` without prefixes or timezone suffixes.
// Omits the repeated date when both instants fall on the same local calendar day.
export function formatTimeRange(startRaw, endRaw) {
  const start=formatLocalTime(startRaw);
  const end=formatLocalTime(endRaw);
  if(start&&end)return start+' - '+(start.slice(0,10)===end.slice(0,10)?end.slice(11):end);
  if(start)return endRaw?start+' - —':start;
  if(end)return '— - '+end;
  return null;
}

// Compact sidebar label for when a session was last active. Recent activity
// stays relative; older entries fall back to a local calendar date. Callers
// keep the exact timestamp for tooltips and accessibility.
export function formatRelativeTime(raw, now = Date.now()) {
  const label = formatLocalTime(raw);
  const ms = typeof raw === 'string' ? Date.parse(raw) : NaN;
  if (!label || !Number.isFinite(ms) || !Number.isFinite(now)) return null;
  const elapsed = Math.max(0, now - ms);
  if (elapsed < 60_000) return '刚刚';
  const minutes = Math.floor(elapsed / 60_000);
  if (minutes < 60) return minutes + '分钟';
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return hours + '小时';
  const days = Math.floor(hours / 24);
  if (days < 7) return days + '天';
  const today = formatLocalTime(new Date(now).toISOString());
  if (!today) return label.slice(0, 10);
  return label.slice(0, 4) === today.slice(0, 4) ? label.slice(5, 10) : label.slice(0, 10);
}

export function formatDuration(ms) {
  if(typeof ms!=='number'||!Number.isSafeInteger(ms)||ms<0)return null;
  if(ms<1000)return ms+' ms';
  const tenths=Math.round(ms/100);
  if(tenths<600){
    const whole=Math.floor(tenths/10),frac=tenths%10;
    return (frac?whole+'.'+frac:String(whole))+' s';
  }
  const totalSec=Math.round(ms/1000);
  const hours=Math.floor(totalSec/3600),minutes=Math.floor((totalSec%3600)/60),seconds=totalSec%60;
  if(hours)return minutes?hours+' h '+minutes+' m':hours+' h';
  return seconds?minutes+' m '+seconds+' s':minutes+' m';
}
