import type { IndexingStatus } from "./clientState";

export const workingIndexingStatus: IndexingStatus = {
  state: "working",
  counts: { nodes: 12, edges: 6, files: 3, fts_docs: 3 },
  queued: 0,
  cross_file_edges: 0,
  cross_file_ready: true,
  throughput_files_per_min: 0,
  eta_seconds: null,
  parse_failures: null,
};

export function createIndexingFixture(initial: IndexingStatus | null) {
  const encoder = new TextEncoder();
  let controller: ReadableStreamDefaultController<Uint8Array> | undefined;
  let sequence = 0;
  const pushFrame = (event: string, data: object) => {
    controller?.enqueue(
      encoder.encode(
        `event: ${event}\r\nid: d0d7cab7-0563-490e-8b99-f45a2ad24309:${sequence++}\r\ndata: ${JSON.stringify(
          data,
        )}\r\n\r\n`,
      ),
    );
  };
  const body = new ReadableStream<Uint8Array>({
    start(streamController) {
      controller = streamController;
      pushFrame("snapshot", {
        schema_version: 1,
        sections: { indexing: initial },
      });
    },
    cancel() {
      controller = undefined;
    },
  });
  return {
    response: new Response(body, {
      headers: { "Content-Type": "text/event-stream" },
    }),
    update(indexing: IndexingStatus | null) {
      pushFrame("change", {
        schema_version: 1,
        section: "indexing",
        value: indexing,
      });
    },
    changeOtherSection() {
      pushFrame("change", {
        schema_version: 1,
        section: "modes",
        value: { modes: [] },
      });
    },
    disconnect() {
      controller?.close();
      controller = undefined;
    },
  };
}
