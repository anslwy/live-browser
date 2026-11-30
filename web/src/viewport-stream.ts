const MAX_FRAME_BYTES = 16 * 1024 * 1024;

/** Minimum gap between frame requests: 20 fps normally, 4 fps in low data. */
export const PULL_GAP_MS = { full: 50, low: 250 };

/**
 * Viewer-paced frames from `/api/viewport-frame`: ask for the next frame
 * only after the previous one arrived, so at most one frame is in flight and
 * a slow link shows fewer, fresher frames instead of a growing backlog.
 * Returns 'unsupported' when the daemon predates the route (fall back to
 * `/api/viewport-stream`), 'ended' when capture stopped or the request failed.
 */
export async function pullViewportFrames(
  fetchFrame: (url: string, signal: AbortSignal) => Promise<Response>,
  tab: number,
  low: boolean,
  signal: AbortSignal,
  onFrame: (frame: Blob) => void,
  onActivity: () => void,
): Promise<'unsupported' | 'ended'> {
  let after = 0;
  let lastAsk = 0;
  while (!signal.aborted) {
    const wait = lastAsk + (low ? PULL_GAP_MS.low : PULL_GAP_MS.full) - performance.now();
    if (wait > 0) await new Promise(r => setTimeout(r, wait));
    if (signal.aborted) break;
    lastAsk = performance.now();
    const res = await fetchFrame(`/api/viewport-frame?tab=${tab}&after=${after}${low ? '&low=true' : ''}`, signal);
    if (!res.headers.get('x-lb-frame-api')) return 'unsupported';
    onActivity();
    if (res.status === 204) continue;
    if (!res.ok) return 'ended';
    const seq = Number(res.headers.get('x-lb-frame-seq'));
    const frame = await res.blob();
    if (!Number.isFinite(seq) || frame.size === 0 || frame.size > MAX_FRAME_BYTES) return 'ended';
    after = seq;
    onFrame(frame);
  }
  return 'ended';
}

/** Read big-endian length-prefixed JPEGs. A zero-length packet is a heartbeat. */
export async function readViewportFrames(
  body: ReadableStream<Uint8Array>,
  onFrame: (frame: Uint8Array<ArrayBuffer>) => void,
  onActivity: () => void,
) {
  const reader = body.getReader();
  const length = new Uint8Array(4);
  let frame: Uint8Array<ArrayBuffer> | null = null;
  let used = 0;
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) return;
      onActivity();
      let offset = 0;
      while (offset < value.length) {
        const target = frame ?? length;
        const count = Math.min(target.length - used, value.length - offset);
        target.set(value.subarray(offset, offset + count), used);
        used += count;
        offset += count;
        if (used !== target.length) continue;
        used = 0;
        if (frame) {
          onFrame(frame);
          frame = null;
        } else {
          const size = new DataView(length.buffer).getUint32(0);
          if (size > MAX_FRAME_BYTES) throw new Error('Invalid viewport frame length');
          if (size !== 0) frame = new Uint8Array(size);
        }
      }
    }
  } finally {
    await reader.cancel().catch(() => {});
    reader.releaseLock();
  }
}
