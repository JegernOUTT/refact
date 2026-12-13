import type { ReactNode } from "react";
import classNames from "classnames";
import styles from "./Markdown.module.css";

export function PreTag({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return (
    <pre className={classNames(styles.shiki_pre, className)}>{children}</pre>
  );
}

export function SourceCode({ code }: { code: string }) {
  return (
    <PreTag className={styles.source}>
      <code className={styles.code_block}>{code}</code>
    </PreTag>
  );
}
