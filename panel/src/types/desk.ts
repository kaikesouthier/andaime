// The owner's desk: the cards that wait for the owner's word.

import type { Attention, Shot, When } from './overview.ts';

/** What only the owner decides: anything else the machine resolves by itself. */
export type Matter = 'spend' | 'scope' | 'approval' | 'security' | 'infrastructure';

/** One answer of a decision card. */
export interface DeskOption {
  /** What `POST /api/decisions/{id}` names. */
  readonly key: string;
  readonly label: string;
  /** One line: what follows. */
  readonly consequence: string;
  readonly recommended: boolean;
  /** What a click does, in a few words. */
  readonly does: string;
  /** The answer comes with the owner's own words. */
  readonly words?: boolean;
}

/** A card of the owner's desk: a question (`decision`) or something to know (`status`). */
export interface DeskCard {
  readonly id: number;
  readonly kind: 'decision' | 'status';
  readonly matter: Matter;
  /** The question, or the status's headline. */
  readonly title: string;
  readonly line?: string;
  /** A decision's answers; a status has none. */
  readonly options?: readonly DeskOption[];
  /** Folded under the card. */
  readonly details?: string;
  /** What waits on the answer; the rest goes on. */
  readonly waiting?: string;
  /** `overseer`: its own question. */
  readonly from: 'overseer' | 'desk';
  readonly at: When;
  /** The owner's items the card speaks for, folded under it. */
  readonly covered?: readonly Attention[];
  /** The pages it asks about, as they are on main. */
  readonly shots?: readonly Shot[];
}

/** The owner's desk: decisions first, then statuses, then what the machine handles itself. */
export interface Desk {
  readonly decisions: readonly DeskCard[];
  readonly statuses: readonly DeskCard[];
  /** Open items the machine resolves by itself; never cards. */
  readonly machine: number;
  /** The newest of them, for the fold. */
  readonly machine_items: readonly Attention[];
}
