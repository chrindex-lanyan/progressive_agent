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
  const offset=-date.getTimezoneOffset(),minutes=Math.abs(offset);
  const zone=offset===0?'UTC':'UTC'+(offset<0?'-':'+')+two(Math.floor(minutes/60))+':'+two(minutes%60);
  return String(date.getFullYear()).padStart(4,'0')+'-'+two(date.getMonth()+1)+'-'+two(date.getDate())
    +' '+two(date.getHours())+':'+two(date.getMinutes())+':'+two(date.getSeconds())+' '+zone;
}
