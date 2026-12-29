// A read RPC over the live socket: how it fails, and what waits for its answer.

/** A failed read RPC over the live socket. `unavailable` says the socket could not carry it. */
export class LiveRpcError extends Error {
  override name = 'LiveRpcError';
  readonly status: number;
  readonly unavailable: boolean;

  constructor(message: string, status: number, unavailable = false) {
    super(message);
    this.status = status;
    this.unavailable = unavailable;
  }
}

export interface PendingRequest {
  readonly resolve: (value: unknown) => void;
  readonly reject: (error: LiveRpcError) => void;
  readonly timer: ReturnType<typeof setTimeout>;
  /** The project the request was sent for, so a response for another one is refused. */
  readonly project: string | null;
}
