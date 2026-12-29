// The project's outcomes: what works, step by step.

/** One thing that must be true for an outcome, seen from outside. */
export interface OutcomeStep {
  /** "Signing up lands on the dashboard" */
  readonly says: string;
  /** How the last run found it; null when the run did not get there. */
  readonly ok: boolean | null;
}

/** The one piece of work that shall turn an outcome's next step green. */
export interface OutcomeSlice {
  /** "T-171": a task of the Tasks page. */
  readonly id: string;
  readonly title: string;
  /** A `TaskState`; a newer controller may send one this panel does not know. */
  readonly state: string;
  readonly agent: string | null;
}

/** What a customer can do with the finished product, and how the last run of its proof went. */
export interface Outcome {
  /** "A1" */
  readonly id: string;
  /** One sentence in a customer's words. */
  readonly says: string;
  /** works, broke (it worked before), to_do, stuck, waits (for the owner) or untested (no run yet);
   * a newer controller may send one this panel does not know. */
  readonly state: string;
  /** Why it is stuck or waits, in a sentence; else empty. */
  readonly why: string;
  /** It waits for something the owner can say now (`Api.answerOutcome`). */
  readonly asks?: boolean;
  /** It is there and only waits for the owner's look: a card of the desk asks for it. */
  readonly look?: boolean;
  readonly steps: readonly OutcomeStep[];
  /** The last run: green, not_started (the product), could_not_act (the test could not go on), wrong, or
   * broken (the test itself); null before the first, and as open as `state`. */
  readonly result: string | null;
  /** About the first step that is not ok; may be empty. */
  readonly detail: string;
  /** The last lines the product printed; may be long or empty. */
  readonly log: string;
  /** When it was last tried. */
  readonly at: number | null;
  /** The short commit it was tried on, or empty. */
  readonly commit: string;
  /** False once main has moved since. */
  readonly current: boolean;
  /** The outside services a stand-in plays: "Proxmox". */
  readonly stand_ins: readonly string[];
  readonly slice: OutcomeSlice | null;
  /** Pieces of work so far without a new step working. */
  readonly tries: number;
  /** The task that writes its test, or mends it. */
  readonly writing?: OutcomeSlice | null;
  /** The wrong products its test was tried on, all of which it noticed; 0 when nobody did that. */
  readonly faults?: number;
}

/** The project's outcomes: what a customer can do, each proven on the finished product. */
export interface Outcomes {
  /** How many are proven on main now. */
  readonly works: number;
  readonly total: number;
  /** How many are there and only wait for the owner's look. Absent from older controllers. */
  readonly looks?: number;
  /** Everything left is stuck or waits for the owner: nothing is being worked on. */
  readonly resting: boolean;
  /** The one that is being tried right now. */
  readonly running: { readonly id: string; readonly since: number } | null;
  readonly list: readonly Outcome[];
}
