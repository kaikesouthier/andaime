// What a mesh is told to draw, and what draws it.

import type { Drawing } from '../../mesh.ts';
import type { Frame, Spike } from '../../mesh-model.ts';
import type { PopTone } from '../../pops.ts';
import type { Spot, Told } from '../mesh-tip.ts';

/** Who stands at one of the layout's `masters`. */
export interface Hub {
  readonly key: string;
  /** The agent a click opens; null while there is none. */
  readonly agent: string | null;
  /** How it is drawn beside its kind: "n-t". */
  readonly cls?: string;
}

/** What runs on a worker now. */
export interface WorkerLoad {
  readonly running: number;
  /** How many commands it takes at once; null when not known. */
  readonly slots: number | null;
  readonly state: string;
}

export interface Scene {
  readonly frame: Frame;
  /** In the order of the layout's `masters`. */
  readonly hubs: readonly Hub[];
  /** Lays the scene out for a width, filling a height where one is given. */
  readonly layout: (width: number, fillH?: number) => Drawing;
  /** Changes with what `layout` lays out: the drawing is laid out again only then. */
  readonly key: string;
  readonly selected: string | null;
  /** Hand-offs the frame does not tell: a review. */
  readonly more?: readonly Spike[];
  /** Over how long the frame's hand-offs are spread, when not the usual. */
  readonly spread?: number;
  /** How busy each worker is: its node fills up and says how many commands run on it. */
  readonly load?: ReadonlyMap<string, WorkerLoad>;
}

export interface StageOptions {
  /** Each band has an overseer of its own, and the others step back while one is pointed at. */
  readonly apart: boolean;
  readonly onBand: (id: string) => void;
  readonly onAgent?: (id: string) => void;
  readonly onWorker?: (id: string) => void;
  /** Who a dot or a worker is. */
  readonly tell?: (spot: Spot) => Told | null;
  /** `(prefers-reduced-motion: reduce)`; looked up when left out. */
  readonly motion?: MediaQueryList | null;
}

/** What bursts: an agent, and how. */
export interface Burst {
  readonly agent: string | null;
  readonly tone: PopTone;
}

export interface MeshStage {
  readonly el: HTMLElement;
  readonly svg: SVGSVGElement;
  /** Draws `scene`, and fires what changed since the last one; false when nobody saw it change. */
  draw(scene: Scene): boolean;
  /** Forgets the last scene: the next one fires nothing. */
  reset(): void;
  pulse(pops: readonly Burst[]): void;
  /** Makes all bands but this one step back; null: none. */
  focus(id: string | null): void;
  /** Whether nothing may move, or nobody sees it move. */
  still(): boolean;
  destroy(): void;
}
