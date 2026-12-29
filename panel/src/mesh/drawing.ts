// What a laid out mesh is made of, and the sizes both layouts share.

/** Above this many agents the mesh is dense: smaller neurons, and links only for busy agents. */
export const DENSE_ABOVE = 128;
/** Above this many, the rings of those that think stand still: they are most of what a frame costs. */
export const CROWD_ABOVE = 320;
/** Up to so many agents are drawn large. */
export const FEW = 40;
/** From this width the band labels sit right of their bands; narrower, above them. */
export const WIDE_FROM = 560;
/** Narrower containers scale the drawing down rather than squeeze it further. */
export const MIN_WIDTH = 280;

export const PAD = 10;
/** The tallest a stretched mesh is drawn; past it the drawing stays centred in its card. */
export const MAX_FILL = 900;

export interface Box {
  readonly x: number;
  readonly y: number;
  readonly w: number;
  readonly h: number;
}

export interface Point {
  readonly x: number;
  readonly y: number;
}

export interface Label {
  readonly text: string;
  /** The anchor point: `x` per `anchor`, `y` the baseline. */
  readonly x: number;
  readonly y: number;
  readonly size: number;
  readonly anchor: 'start' | 'middle' | 'end';
  readonly mono: boolean;
  /** The space the text takes, as `textWidth` estimates it. */
  readonly box: Box;
}

/** What agents are linked to: a master, or a project's overseer, whose name stands with its band. */
export interface HubNode extends Point {
  readonly r: number;
  readonly label: Label | null;
}

export interface CoreNode extends HubNode {
  readonly label: Label;
}

export interface BandGeom {
  readonly id: string;
  readonly master: number;
  readonly rect: Box;
  readonly name: Label;
  readonly count: Label;
  /** Where the band's agents sit, one point per agent, in order. */
  readonly slots: readonly Point[];
}

export interface WorkerGeom extends Point {
  /** The full name: the label may be cut short. */
  readonly name: string;
  /** The node is a square this wide. */
  readonly size: number;
  /** Null when the column is too crowded to label every worker. */
  readonly label: Label | null;
}

/** What the view draws: one project's mesh, or all of them. */
export interface Drawing {
  readonly width: number;
  readonly height: number;
  /** Band labels beside the bands (wide) or above their agents. */
  readonly wide: boolean;
  /** More than `DENSE_ABOVE` agents. */
  readonly dense: boolean;
  /** The agents' column, left and right edges. */
  readonly x0: number;
  readonly x1: number;
  /** Distance between neighbouring neurons, and a neuron's radius. */
  readonly s: number;
  readonly r: number;
  /** The one overseer in front of the masters; null where each band has its own. */
  readonly overseer: CoreNode | null;
  /** Whether the overseer's label sits inside its node (wide) or under it. */
  readonly overseerInside: boolean;
  /** A band's `master` is its place in this list. */
  readonly masters: readonly HubNode[];
  readonly bands: readonly BandGeom[];
  readonly workers: readonly WorkerGeom[];
  readonly gate: WorkerGeom | null;
  /** "masters", "agents, by cluster", "workers" under the columns; none when narrow. */
  readonly captions: readonly Label[];
}
