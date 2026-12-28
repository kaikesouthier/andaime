import { s } from './dom.ts';

/** Andaime's mark, as docs/art/mark-small.svg has it: an A finished below the deck, and still a drawing above it. */
const SHAPES: readonly (readonly [string, string])[] = [
  ['M3.5 0h9A3.5 3.5 0 0116 3.5v9a3.5 3.5 0 01-3.5 3.5h-9A3.5 3.5 0 010 12.5v-9A3.5 3.5 0 013.5 0z', '#0B3D2A'],
  ['M6.3 2h3.4l2.27 6H8.86L8 5.7 7.14 8H4.03Z', '#A9EFCB'],
  ['M3.27 10H6.38L4.87 14H1.75ZM12.73 10H9.62L11.13 14H14.25Z', '#3DDC97'],
  ['M1 8h14v2H1z', '#F7E3B0'],
];

export function brandMark(): SVGSVGElement {
  return s(
    'svg',
    { width: 28, height: 28, viewBox: '0 0 16 16', 'aria-hidden': 'true', focusable: 'false' },
    ...SHAPES.map(([d, fill]) => s('path', { d, fill })),
  );
}
