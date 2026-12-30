// Shared 16px line icons for controls rendered at runtime. Static markup uses
// the same geometry and .ui-icon styling in index.html and styles.css.
const SVG_NS = 'http://www.w3.org/2000/svg';
const ICONS = Object.freeze({
  edit: [['path', {d: 'M2.5 13.5l3.5-.8 7.3-7.3a1.9 1.9 0 0 0-2.7-2.7L3.3 10l-.8 3.5ZM9 4.5l2.5 2.5'}]],
  add: [['path', {d: 'M8 3v10M3 8h10'}]],
  fork: [['path', {d:'M2 8h2c4 0 4-4 8-4h2m-3-3 3 3-3 3M4 8c4 0 4 4 8 4h2m-3-3 3 3-3 3'}]],
  locate: [
    ['circle', {cx: '8', cy: '8', r: '5'}],
    ['path', {d: 'M8 1v3M8 12v3M1 8h3M12 8h3M7.5 8h1'}],
  ],
  close: [['path', {d: 'M4 4l8 8M12 4l-8 8'}]],
  more: [
    ['circle', {cx: '4', cy: '8', r: '1', fill: 'currentColor', stroke: 'none'}],
    ['circle', {cx: '8', cy: '8', r: '1', fill: 'currentColor', stroke: 'none'}],
    ['circle', {cx: '12', cy: '8', r: '1', fill: 'currentColor', stroke: 'none'}],
  ],
  check: [['path', {d: 'M3.2 8.4 6.5 11.7 12.8 4.8'}]],
});

export function uiIcon(doc, name) {
  const shapes = ICONS[name];
  if (!doc || !shapes) return null;
  const make = tag => typeof doc.createElementNS === 'function'
    ? doc.createElementNS(SVG_NS, tag)
    : doc.createElement(tag);
  const svg = make('svg');
  svg.setAttribute('class', 'ui-icon');
  if (typeof svg.className === 'string') svg.className = 'ui-icon';
  svg.setAttribute('viewBox', '0 0 16 16');
  svg.setAttribute('aria-hidden', 'true');
  for (const [tag, attributes] of shapes) {
    const node = make(tag);
    for (const [key, value] of Object.entries(attributes)) node.setAttribute(key, value);
    svg.append(node);
  }
  return svg;
}
