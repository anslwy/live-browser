// Ordered human input for the live view.
//
// Keys and wheel ticks queue up while a request is in flight and go out
// together in one ordered batch, so a slow link costs one round trip per
// batch instead of two per keystroke. Adjacent wheel ticks merge only when
// they share the exact anchor point (so the same scroller is under it) and
// scroll the same way on each axis (opposite ticks never cancel), up to a
// delta cap; nothing is replayed. Clicks, drags and other
// actions are barriers: queued input before them is sent first, and input
// after them waits until they finish.

export type KeyInput = {
  event: 'down' | 'up';
  key: string;
  code: string;
  key_code: number;
  text: string;
  repeat: boolean;
  modifiers: number;
};
export type WheelInput = { x: number; y: number; dx: number; dy: number };
export type InputEvent = ({ type: 'key' } & KeyInput) | ({ type: 'wheel' } & WheelInput);

type Item =
  | { kind: 'input'; tab: number | null; event: InputEvent }
  | { kind: 'barrier'; run: () => Promise<void> };

export const MAX_BATCH = 64;
/** Largest merged wheel delta per axis (CSS px); bigger sums start a new tick. */
export const MAX_WHEEL_DELTA = 2000;

const sameWay = (a: number, b: number) => a === 0 || b === 0 || Math.sign(a) === Math.sign(b);

/** True when wheel tick `b` can be folded into waiting tick `a`. */
export function canMergeWheel(a: WheelInput, b: WheelInput) {
  return a.x === b.x && a.y === b.y
    && sameWay(a.dx, b.dx) && sameWay(a.dy, b.dy)
    && Math.abs(a.dx + b.dx) <= MAX_WHEEL_DELTA && Math.abs(a.dy + b.dy) <= MAX_WHEEL_DELTA;
}

export interface InputTransport {
  /**
   * Send events in order. Return 'unsupported' only when the server did not
   * run any of them (older daemon without the batch route).
   */
  batch(tab: number | null, events: InputEvent[]): Promise<'ok' | 'unsupported'>;
  /** Older daemons: one event per request. */
  single(tab: number | null, event: InputEvent): Promise<void>;
  /** Called after each batch is sent. */
  sent?(events: InputEvent[]): void;
}

export class InputQueue {
  private items: Item[] = [];
  private busy = false;
  private batchSupported = true;

  private transport: InputTransport;

  constructor(transport: InputTransport) {
    this.transport = transport;
  }

  push(tab: number | null, event: InputEvent) {
    if (event.type === 'wheel') {
      const last = this.items.at(-1);
      // Merge only with a wheel tick still waiting (never one in flight).
      if (last?.kind === 'input' && last.tab === tab && last.event.type === 'wheel'
        && canMergeWheel(last.event, event)) {
        last.event.dx += event.dx;
        last.event.dy += event.dy;
        return;
      }
    }
    this.items.push({ kind: 'input', tab, event: { ...event } });
    void this.pump();
  }

  /** Run `action` after all queued input; later input waits for it. */
  barrier<T>(action: () => Promise<T>): Promise<T> {
    return new Promise<T>((resolve, reject) => {
      this.items.push({ kind: 'barrier', run: () => action().then(resolve, reject) });
      void this.pump();
    });
  }

  /** Resolves once everything queued so far has been sent. */
  idle(): Promise<void> {
    return this.barrier(async () => {});
  }

  get pending() {
    return this.items.length;
  }

  private async pump() {
    if (this.busy) return;
    this.busy = true;
    try {
      while (this.items.length) {
        const head = this.items[0];
        if (head.kind === 'barrier') {
          this.items.shift();
          await head.run().catch(() => {});
          continue;
        }
        let n = 0;
        while (n < this.items.length && n < MAX_BATCH) {
          const item = this.items[n];
          if (item.kind !== 'input' || item.tab !== head.tab) break;
          n++;
        }
        const events = this.items.splice(0, n).map(item => (item as { event: InputEvent }).event);
        await this.send(head.tab, events);
        this.transport.sent?.(events);
      }
    } finally {
      this.busy = false;
    }
  }

  private async send(tab: number | null, events: InputEvent[]) {
    if (this.batchSupported) {
      try {
        if ((await this.transport.batch(tab, events)) === 'ok') return;
        this.batchSupported = false;
      } catch {
        // Outcome unknown (network error): never resend, or keys could double.
        return;
      }
    }
    for (const event of events) {
      try {
        await this.transport.single(tab, event);
      } catch {
        return; // Stop here: later events must not run without earlier ones.
      }
    }
  }
}
