// The floating windows: an agent's transcript and a worker's agents.

import type { AgentState } from './agents.ts';

export type EntryRole = 'system' | 'user' | 'assistant' | 'tool';

/** A tool call an assistant message made. */
export interface TranscriptCall {
  readonly id: string;
  readonly name: string;
  /** As the model wrote them (JSON, if it behaved), capped at about 16 KB. */
  readonly arguments: string;
}

/** A picture a tool returned: `GET /api/pictures/{file}` shows it, for as long as it is kept. */
export interface TranscriptPicture {
  readonly file: string;
  /** What it shows, such as "1. /pricing at 375 px, light". */
  readonly label: string;
}

/** One message of an agent's session, as `GET /api/agents/{id}/messages` reads it. */
export interface TranscriptEntry {
  /** -1 for the system prompt; the checkpoint has the seq the turns after it start at. */
  readonly seq: number;
  readonly at: number | null;
  readonly role: EntryRole;
  /** "System prompt", "Task packet", "Checkpoint", "Unreadable message", or empty. */
  readonly title: string;
  /** Shown folded at first. */
  readonly folded: boolean;
  readonly text: string;
  /** The model's reasoning, when the provider sent any. */
  readonly reasoning: string | null;
  readonly calls: readonly TranscriptCall[];
  /** The call a tool result answers, and its tool when known. */
  readonly call_id: string | null;
  readonly tool: string | null;
  /** What a tool result shows; absent from older controllers. */
  readonly pictures?: readonly TranscriptPicture[];
}

/** `GET /api/agents/{id}/messages?session=&after=`: the agent's latest session after `after`. */
export interface Transcript {
  readonly agent: string;
  readonly role: string;
  /** 0 before its first session. */
  readonly session: number;
  /** "task", "plan", "review"; empty before the first session. */
  readonly kind: string;
  readonly task: string | null;
  readonly state: AgentState;
  readonly doing: string;
  /** A model is answering it or one of its tools runs. */
  readonly mid_turn: boolean;
  /** How the session ended; empty while it is open. */
  readonly ended: string;
  readonly started_at: number | null;
  /** Newer entries than `after` left out by the cap of 500: the oldest of them. */
  readonly skipped: number;
  readonly entries: readonly TranscriptEntry[];
  /** The turn the model is answering now, as far as it streamed; absent from older controllers. */
  readonly live?: LiveTurn | null;
}

/** A turn in flight: what the model has streamed so far, at most 64 KB (the start cut first). */
export interface LiveTurn {
  /** When its request went out. */
  readonly started_at: number;
  readonly reasoning: string;
  readonly text: string;
  /** Tool calls as they form: arguments as written so far. */
  readonly calls: readonly TranscriptCall[];
  /** Bytes cut from its start. */
  readonly trimmed: number;
}

/** An agent placed on a worker. */
export interface WorkerAgent {
  readonly id: string;
  readonly role: string;
  readonly state: AgentState;
  readonly doing: string;
  readonly task: string | null;
  /** Empty without a task. */
  readonly task_title: string;
  /** When its current session began. */
  readonly since: number | null;
}

/** `GET /api/workers/{id}/agents`. */
export interface WorkerWindow {
  readonly id: string;
  readonly name: string;
  readonly state: 'online' | 'draining' | 'offline' | 'revoked';
  /** "linux x86_64", "8 CPUs", "16 GB", "4 slots", "vm", "sandboxes", its labels. */
  readonly facts: readonly string[];
  /** Tool calls running now. */
  readonly running: number;
  readonly slots: number;
  /** Busiest first. */
  readonly agents: readonly WorkerAgent[];
}
