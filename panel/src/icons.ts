// The panel's icons, drawn as in the design (24-unit stroke icons, 16 px).

import { s } from './dom.ts';
import type { IconPart } from './routes.ts';

function part(p: IconPart): SVGElement {
  if ('path' in p) return s('path', { d: p.path });
  if ('circle' in p) return s('circle', p.circle);
  return s('rect', p.rect);
}

export function icon(parts: readonly IconPart[], size = 16): SVGSVGElement {
  return s(
    'svg',
    {
      width: size,
      height: size,
      viewBox: '0 0 24 24',
      fill: 'none',
      stroke: 'currentColor',
      'stroke-width': 2,
      'aria-hidden': 'true',
      focusable: 'false',
    },
    parts.map(part),
  );
}

/** The scaffold mark next to "andaime". */
export const MENU_ICON: readonly IconPart[] = [{ path: 'M4 6h16M4 12h16M4 18h16' }];
export const CLOSE_ICON: readonly IconPart[] = [{ path: 'M6 6l12 12M18 6L6 18' }];
export const CHEVRON_ICON: readonly IconPart[] = [{ path: 'M6 9l6 6 6-6' }];
export const PLUS_ICON: readonly IconPart[] = [{ path: 'M12 5v14M5 12h14' }];
export const UPLOAD_ICON: readonly IconPart[] = [{ path: 'M12 16V4M7 9l5-5 5 5M4 20h16' }];
export const COPY_ICON: readonly IconPart[] = [{ rect: { x: 9, y: 9, width: 11, height: 11, rx: 2 } }, { path: 'M5 15V5a2 2 0 012-2h10' }];
export const SEARCH_ICON: readonly IconPart[] = [{ circle: { cx: 11, cy: 11, r: 7 } }, { path: 'M20 20l-3.5-3.5' }];
export const LOCK_ICON: readonly IconPart[] = [{ rect: { x: 5, y: 11, width: 14, height: 9, rx: 2 } }, { path: 'M8 11V8a4 4 0 018 0v3' }];
export const ARCHIVE_ICON: readonly IconPart[] = [{ rect: { x: 3, y: 4, width: 18, height: 5, rx: 1 } }, { path: 'M5 9v10a1 1 0 001 1h12a1 1 0 001-1V9M10 13h4' }];
export const SHIELD_ICON: readonly IconPart[] = [{ path: 'M12 3l8 3v6c0 4.5-3.4 8.3-8 9-4.6-.7-8-4.5-8-9V6z' }];
export const CHECK_ICON: readonly IconPart[] = [{ path: 'M5 12l4 4L19 6' }];
