import { useEffect, useState, useSyncExternalStore } from "react";
import {
  readPublicShare,
  type PublicView,
} from "../../services/refact/publicShareApi";
import {
  readHash,
  readPath,
  subscribeToLocation,
} from "../Auth/AuthGate/authLocation";
import { PublicTranscript } from "./PublicTranscript";
import styles from "./PublicShareRoutes.module.css";

const POLL_MS = 3000;
const APP_HEAD = `<!doctype html><html><head>
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; base-uri 'none'; form-action 'none'">
<meta name="referrer" content="no-referrer">
<meta name="color-scheme" content="light dark">
</head><body>`;

function usePublicView(code: string) {
  const [view, setView] = useState<PublicView | null>();
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    let timer: number;
    let current: PublicView | undefined;
    const unavailable = () => {
      if (signal.aborted) return;
      controller.abort();
      setView(null);
    };
    const poll = async () => {
      timer = window.setTimeout(unavailable, POLL_MS * 2);
      try {
        const next = await readPublicShare(code, signal);
        if (signal.aborted) return;
        window.clearTimeout(timer);
        if (
          current &&
          (current.kind !== next.kind ||
            (current.kind !== "app" &&
              next.kind !== "app" &&
              current.mode !== next.mode))
        ) {
          unavailable();
          return;
        }
        // Immutable views still require a successful read on every poll.
        if (!current || (next.kind !== "app" && next.mode === "live")) {
          current = next;
          setView(next);
        }
        timer = window.setTimeout(() => void poll(), POLL_MS);
      } catch {
        window.clearTimeout(timer);
        unavailable();
      }
    };
    void poll();
    return () => {
      controller.abort();
      window.clearTimeout(timer);
    };
  }, [code]);
  return view;
}

function PublicShare({ code }: { code: string }) {
  const view = usePublicView(code);
  if (view === undefined) return <p role="status">Opening link…</p>;
  if (view === null) return <p role="alert">This link is unavailable.</p>;
  if (view.kind === "app") {
    return (
      <section className={styles.app}>
        <h1>{view.title}</h1>
        <p className={styles.meta}>Published app · Read-only</p>
        <iframe
          sandbox=""
          title="Read-only published app"
          referrerPolicy="no-referrer"
          srcDoc={`${APP_HEAD}${view.html}</body></html>`}
        />
      </section>
    );
  }
  return <PublicTranscript {...view} />;
}

export function PublicShareRoutes({ children }: { children: React.ReactNode }) {
  const hash = useSyncExternalStore(subscribeToLocation, readHash);
  const path = useSyncExternalStore(subscribeToLocation, readPath);
  if (!/^#\/share(?:$|[^a-z0-9_-])/iu.test(hash)) return <>{children}</>;
  const code = hash.startsWith("#/share/") ? hash.slice("#/share/".length) : "";
  return (
    <main className={styles.viewer}>
      <PublicShare key={`${path}:${code}`} code={code} />
    </main>
  );
}
