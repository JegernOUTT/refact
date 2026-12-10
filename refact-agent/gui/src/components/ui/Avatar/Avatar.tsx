import classNames from "classnames";
import { useMemo } from "react";
import { avatarArt, type AvatarKind } from "./avatarArt";
import styles from "./Avatar.module.css";

export type AvatarSize = "xs" | "sm" | "md" | "lg" | "xl";

export interface AvatarProps {
  name: string;
  kind: AvatarKind;
  size?: AvatarSize;
  decorative?: boolean;
  className?: string;
}

const kindClass: Record<AvatarKind, string> = {
  person: styles.person,
  agent: styles.agent,
};

const sizeClass: Record<AvatarSize, string> = {
  xs: styles.xs,
  sm: styles.sm,
  md: styles.md,
  lg: styles.lg,
  xl: styles.xl,
};

const deepTone = [
  styles.deep1,
  styles.deep2,
  styles.deep3,
  styles.deep4,
  styles.deep5,
  styles.deep6,
  styles.deep7,
  styles.deep8,
];

const midTone = [
  styles.mid1,
  styles.mid2,
  styles.mid3,
  styles.mid4,
  styles.mid5,
  styles.mid6,
  styles.mid7,
  styles.mid8,
];

const lightTone = [
  styles.light1,
  styles.light2,
  styles.light3,
  styles.light4,
  styles.light5,
  styles.light6,
  styles.light7,
  styles.light8,
];

export function Avatar({
  name,
  kind,
  size = "sm",
  decorative = false,
  className,
}: AvatarProps) {
  const art = useMemo(() => avatarArt(name, kind), [name, kind]);

  return (
    <span
      aria-hidden={decorative ? true : undefined}
      aria-label={decorative ? undefined : name}
      className={classNames(
        styles.avatar,
        kindClass[kind],
        sizeClass[size],
        className,
      )}
      role={decorative ? undefined : "img"}
    >
      <svg
        aria-hidden="true"
        className={styles.art}
        focusable="false"
        viewBox="0 0 64 64"
      >
        <rect
          className={deepTone[art.background]}
          fill="currentColor"
          height={64}
          width={64}
        />
        {art.kind === "person" ? (
          <>
            <rect
              className={midTone[art.band.tone]}
              fill="currentColor"
              height={art.band.height}
              transform={art.band.transform}
              width={96}
              x={-16}
              y={art.band.y}
            />
            <circle
              className={lightTone[art.disc.tone]}
              cx={art.disc.cx}
              cy={art.disc.cy}
              fill="currentColor"
              r={art.disc.r}
            />
            <line
              className={lightTone[art.line.tone]}
              stroke="currentColor"
              strokeWidth={2.5}
              transform={art.line.transform}
              x1={-8}
              x2={72}
              y1={32}
              y2={32}
            />
          </>
        ) : (
          <g
            className={lightTone[art.tone]}
            fill="currentColor"
            shapeRendering="crispEdges"
          >
            {art.cells.map((cell) => (
              <rect
                height={9.6}
                key={`${cell.x}:${cell.y}`}
                width={9.6}
                x={cell.x}
                y={cell.y}
              />
            ))}
          </g>
        )}
      </svg>
    </span>
  );
}
