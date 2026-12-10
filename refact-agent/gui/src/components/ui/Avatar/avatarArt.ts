export type AvatarKind = "person" | "agent";

export interface AvatarCell {
  x: number;
  y: number;
}

export interface PersonAvatarArt {
  kind: "person";
  background: number;
  band: { y: number; height: number; transform: string; tone: number };
  disc: { cx: number; cy: number; r: number; tone: number };
  line: { transform: string; tone: number };
}

export interface AgentAvatarArt {
  kind: "agent";
  background: number;
  tone: number;
  cells: AvatarCell[];
}

export type AvatarArt = PersonAvatarArt | AgentAvatarArt;

function fnv(value: string): number {
  let hash = 0x811c9dc5;
  for (let index = 0; index < value.length; index++) {
    hash ^= value.charCodeAt(index);
    hash = Math.imul(hash, 0x01000193);
  }
  return hash >>> 0;
}

function prng(seed: number): () => number {
  let state = seed;
  return () => {
    state = (state + 0x6d2b79f5) | 0;
    let t = Math.imul(state ^ (state >>> 15), 1 | state);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

export function avatarArt(name: string, kind: AvatarKind): AvatarArt {
  const random = prng(fnv(name.toLowerCase()));
  const pick = (count: number) => Math.floor(random() * count);
  const background = pick(8);
  const primary = (background + 1 + pick(7)) % 8;
  let secondary = (background + 1 + pick(7)) % 8;
  if (secondary === primary) {
    secondary = (secondary + 3) % 8;
  }
  if (secondary === background) {
    secondary = (secondary + 1) % 8;
  }

  if (kind === "agent") {
    const cells: AvatarCell[] = [];
    for (let row = 0; row < 5; row++) {
      for (let column = 0; column < 3; column++) {
        if (random() < 0.55) {
          cells.push({ x: 8 + column * 9.6, y: 8 + row * 9.6 });
          if (column < 2) {
            cells.push({ x: 8 + (4 - column) * 9.6, y: 8 + row * 9.6 });
          }
        }
      }
    }
    return { kind, background, tone: primary, cells };
  }

  const rotation = pick(360);
  const shiftX = pick(25) - 12;
  const shiftY = pick(25) - 12;
  const bandHeight = 16 + pick(20);
  const cx = 18 + pick(29);
  const cy = 18 + pick(29);
  const r = 9 + pick(8);
  const lineRotation = pick(180);

  return {
    kind,
    background,
    band: {
      y: 32 - bandHeight / 2,
      height: bandHeight,
      transform: `translate(${shiftX} ${shiftY}) rotate(${rotation} 32 32)`,
      tone: primary,
    },
    disc: { cx, cy, r, tone: secondary },
    line: { transform: `rotate(${lineRotation} 32 32)`, tone: primary },
  };
}
