import React, { useId } from "react";
import classNames from "classnames";
import { RefactIcon } from "../../images";
import { LogoAnimation } from "../../components/LogoAnimation";
import { Button } from "../../components/ui";
import { useAppDispatch } from "../../hooks/useAppDispatch";
import { useReducedMotion } from "../../hooks/useReducedMotion";
import { push } from "../Pages/pagesSlice";
import { RuntimeVersionsSummary } from "../RuntimeVersions/RuntimeVersions";
import type { StartupCopy } from "./startupCopy";
import styles from "./StartupScreen.module.css";

export type StartupScreenProps = StartupCopy & {
  meta?: string;
  actions?: React.ReactNode;
  showDiagnostics?: boolean;
  testId?: string;
};

export const StartupScreen: React.FC<StartupScreenProps> = ({
  tone,
  title,
  detail,
  meta,
  actions,
  showDiagnostics = true,
  testId,
}) => {
  const dispatch = useAppDispatch();
  const reducedMotion = useReducedMotion();
  const titleId = useId();
  const working = tone === "progress";
  return (
    <main className={styles.root} data-testid={testId} data-tone={tone}>
      <section
        className={classNames(styles.card, styles[tone])}
        aria-labelledby={titleId}
      >
        <div className={styles.logoWrap} aria-hidden="true">
          <RefactIcon className={styles.logo} />
        </div>
        <div className={styles.copy} role="status">
          <h1 id={titleId} className={styles.title}>
            {title}
          </h1>
          <p className={styles.detail}>{detail}</p>
          {meta && <p className={styles.meta}>{meta}</p>}
        </div>
        {working && !reducedMotion && (
          <div className={styles.animation} aria-hidden="true">
            <LogoAnimation isWaiting={false} isStreaming size="8" />
          </div>
        )}
        {(actions !== undefined || showDiagnostics) && (
          <div className={styles.actions}>
            {actions}
            {showDiagnostics && (
              <Button
                variant="soft"
                onClick={() => dispatch(push({ name: "refact daemon" }))}
              >
                Open daemon diagnostics
              </Button>
            )}
          </div>
        )}
        <div className={styles.versions}>
          <RuntimeVersionsSummary align="center" />
        </div>
      </section>
    </main>
  );
};

StartupScreen.displayName = "StartupScreen";
