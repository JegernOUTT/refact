import type {
  DataEnvelope,
  TopicKey,
} from "../services/refact/eventBus/protocol";

export function chunkSnapshot(
  payload: unknown,
  meta: TopicKey & {
    epoch: string;
    seq: string;
    subscription_revision: number;
  },
  size = 64 * 1024,
): DataEnvelope[] {
  const bytes = new TextEncoder().encode(JSON.stringify(payload));
  const count = Math.ceil(bytes.length / size);
  const frames: DataEnvelope[] = [
    {
      v: 1,
      ...meta,
      type: "snapshot_begin",
      payload: {
        encoding: "base64-json",
        byte_length: bytes.length,
        chunk_count: count,
      },
    },
  ];
  for (let offset = 0; offset < bytes.length; offset += size) {
    const part = bytes.subarray(offset, offset + size);
    let binary = "";
    for (let i = 0; i < part.length; i += 8192)
      binary += String.fromCharCode(...part.subarray(i, i + 8192));
    frames.push({
      v: 1,
      ...meta,
      type: "snapshot_chunk",
      payload: { index: Math.floor(offset / size), data: btoa(binary) },
    });
  }
  frames.push({
    v: 1,
    ...meta,
    type: "snapshot_end",
    payload: { chunk_count: count },
  });
  return frames;
}
