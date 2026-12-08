import { Change, presentableDiff, type DiffConfig } from "@codemirror/merge";

const LINE_DIFF_TIMEOUT_MS = 500;
const REFINE_MAX_CHARS = 20_000;
const REFINE_BUDGET_MS = 200;
const REFINE_CONFIG = { scanLimit: 5_000, timeout: 25 };

type Lines = { ids: Int32Array; starts: Int32Array };

const isHighSurrogate = (code: number) => code >= 0xd800 && code <= 0xdbff;
const isLowSurrogate = (code: number) => code >= 0xdc00 && code <= 0xdfff;
type Hunk = { aLo: number; aHi: number; bLo: number; bHi: number };

export type LineDiffOptions = {
  timeoutMs?: number;
  refineBudgetMs?: number;
  now?: () => number;
};

function splitLines(text: string, intern: Map<string, number>): Lines {
  const ids: number[] = [];
  const starts: number[] = [0];
  let pos = 0;
  while (pos < text.length) {
    const newline = text.indexOf("\n", pos);
    const end = newline < 0 ? text.length : newline + 1;
    const line = text.slice(pos, end);
    let id = intern.get(line);
    if (id === undefined) {
      id = intern.size;
      intern.set(line, id);
    }
    ids.push(id);
    starts.push(end);
    pos = end;
  }
  return { ids: Int32Array.from(ids), starts: Int32Array.from(starts) };
}

/** Myers' middle snake (as in diff-match-patch's bisect), on line ids. */
function bisect(
  a: Int32Array,
  aLo: number,
  aHi: number,
  b: Int32Array,
  bLo: number,
  bHi: number,
  deadline: number,
  now: () => number,
): [number, number] | null {
  const n = aHi - aLo;
  const m = bHi - bLo;
  const maxD = Math.ceil((n + m) / 2);
  const offset = maxD;
  const size = 2 * maxD + 2;
  const forward = new Int32Array(size).fill(-1);
  const reverse = new Int32Array(size).fill(-1);
  forward[offset + 1] = 0;
  reverse[offset + 1] = 0;
  const delta = n - m;
  const front = delta % 2 !== 0;
  let k1start = 0;
  let k1end = 0;
  let k2start = 0;
  let k2end = 0;
  for (let d = 0; d < maxD; d++) {
    if ((d & 63) === 0 && now() > deadline) return null;
    for (let k1 = -d + k1start; k1 <= d - k1end; k1 += 2) {
      const k1Offset = offset + k1;
      let x1 =
        k1 === -d || (k1 !== d && forward[k1Offset - 1] < forward[k1Offset + 1])
          ? forward[k1Offset + 1]
          : forward[k1Offset - 1] + 1;
      let y1 = x1 - k1;
      while (x1 < n && y1 < m && a[aLo + x1] === b[bLo + y1]) {
        x1++;
        y1++;
      }
      forward[k1Offset] = x1;
      if (x1 > n) k1end += 2;
      else if (y1 > m) k1start += 2;
      else if (front) {
        const k2Offset = offset + delta - k1;
        if (k2Offset >= 0 && k2Offset < size && reverse[k2Offset] !== -1) {
          if (x1 >= n - reverse[k2Offset]) return [aLo + x1, bLo + y1];
        }
      }
    }
    for (let k2 = -d + k2start; k2 <= d - k2end; k2 += 2) {
      const k2Offset = offset + k2;
      let x2 =
        k2 === -d || (k2 !== d && reverse[k2Offset - 1] < reverse[k2Offset + 1])
          ? reverse[k2Offset + 1]
          : reverse[k2Offset - 1] + 1;
      let y2 = x2 - k2;
      while (x2 < n && y2 < m && a[aHi - x2 - 1] === b[bHi - y2 - 1]) {
        x2++;
        y2++;
      }
      reverse[k2Offset] = x2;
      if (x2 > n) k2end += 2;
      else if (y2 > m) k2start += 2;
      else if (!front) {
        const k1Offset = offset + delta - k2;
        if (k1Offset >= 0 && k1Offset < size && forward[k1Offset] !== -1) {
          const x1 = forward[k1Offset];
          const y1 = offset + x1 - k1Offset;
          if (x1 >= n - x2) return [aLo + x1, bLo + y1];
        }
      }
    }
  }
  return null;
}

function alignHunks(
  a: Int32Array,
  b: Int32Array,
  deadline: number,
  now: () => number,
): Hunk[] {
  const hunks: Hunk[] = [];
  const emit = (aLo: number, aHi: number, bLo: number, bHi: number) => {
    const last = hunks.length ? hunks[hunks.length - 1] : undefined;
    if (last && last.aHi === aLo && last.bHi === bLo) {
      last.aHi = aHi;
      last.bHi = bHi;
    } else hunks.push({ aLo, aHi, bLo, bHi });
  };
  const pending: Hunk[] = [{ aLo: 0, aHi: a.length, bLo: 0, bHi: b.length }];
  for (let next = pending.pop(); next; next = pending.pop()) {
    let { aLo, aHi, bLo, bHi } = next;
    while (aLo < aHi && bLo < bHi && a[aLo] === b[bLo]) {
      aLo++;
      bLo++;
    }
    while (aLo < aHi && bLo < bHi && a[aHi - 1] === b[bHi - 1]) {
      aHi--;
      bHi--;
    }
    if (aLo === aHi || bLo === bHi) {
      if (aLo < aHi || bLo < bHi) emit(aLo, aHi, bLo, bHi);
      continue;
    }
    const split = bisect(a, aLo, aHi, b, bLo, bHi, deadline, now);
    if (
      !split ||
      (split[0] === aLo && split[1] === bLo) ||
      (split[0] === aHi && split[1] === bHi)
    ) {
      emit(aLo, aHi, bLo, bHi);
      continue;
    }
    pending.push({ aLo: split[0], aHi, bLo: split[1], bHi });
    pending.push({ aLo, aHi: split[0], bLo, bHi: split[1] });
  }
  return hunks;
}

/**
 * Lines that exist on only one side can never be matched, so they are left
 * out before aligning (as GNU diff does); rewritten lines then cost nothing.
 */
function lineHunks(
  a: Int32Array,
  b: Int32Array,
  idCount: number,
  deadline: number,
  now: () => number,
): Hunk[] {
  const inA = new Uint8Array(idCount);
  const inB = new Uint8Array(idCount);
  for (const id of a) inA[id] = 1;
  for (const id of b) inB[id] = 1;
  const keepA: number[] = [];
  const keepB: number[] = [];
  a.forEach((id, index) => {
    if (inB[id]) keepA.push(index);
  });
  b.forEach((id, index) => {
    if (inA[id]) keepB.push(index);
  });
  const reduced = alignHunks(
    Int32Array.from(keepA, (index) => a[index]),
    Int32Array.from(keepB, (index) => b[index]),
    deadline,
    now,
  );
  const hunks: Hunk[] = [];
  let nextA = 0;
  let nextB = 0;
  const match = (indexA: number, indexB: number) => {
    if (nextA < indexA || nextB < indexB)
      hunks.push({ aLo: nextA, aHi: indexA, bLo: nextB, bHi: indexB });
    nextA = indexA + 1;
    nextB = indexB + 1;
  };
  let reducedA = 0;
  let reducedB = 0;
  for (const hunk of [
    ...reduced,
    {
      aLo: keepA.length,
      aHi: keepA.length,
      bLo: keepB.length,
      bHi: keepB.length,
    },
  ]) {
    while (reducedA < hunk.aLo && reducedB < hunk.bLo) {
      match(keepA[reducedA], keepB[reducedB]);
      reducedA++;
      reducedB++;
    }
    reducedA = hunk.aHi;
    reducedB = hunk.bHi;
  }
  if (nextA < a.length || nextB < b.length)
    hunks.push({ aLo: nextA, aHi: a.length, bLo: nextB, bHi: b.length });
  return hunks;
}

/**
 * A git-like diff for @codemirror/merge's `diffConfig.override`: lines are
 * aligned first, then each changed hunk is refined character by character
 * while it is small enough. Large files with many edits therefore keep
 * their unchanged lines instead of collapsing into one replaced block.
 */
export function lineDiff(
  a: string,
  b: string,
  options: LineDiffOptions = {},
): Change[] {
  if (a === b) return [];
  const now = options.now ?? Date.now;
  const intern = new Map<string, number>();
  const linesA = splitLines(a, intern);
  const linesB = splitLines(b, intern);
  const started = now();
  const hunks = lineHunks(
    linesA.ids,
    linesB.ids,
    intern.size,
    started + (options.timeoutMs ?? LINE_DIFF_TIMEOUT_MS),
    now,
  );
  const refineUntil = now() + (options.refineBudgetMs ?? REFINE_BUDGET_MS);
  const changes: Change[] = [];
  for (const hunk of hunks) {
    let fromA = linesA.starts[hunk.aLo];
    let toA = linesA.starts[hunk.aHi];
    let fromB = linesB.starts[hunk.bLo];
    let toB = linesB.starts[hunk.bHi];
    if (fromA === toA || fromB === toB) {
      changes.push(new Change(fromA, toA, fromB, toB));
      continue;
    }
    if (
      toA - fromA + (toB - fromB) > REFINE_MAX_CHARS ||
      now() >= refineUntil
    ) {
      while (fromA < toA && fromB < toB && a[fromA] === b[fromB]) {
        fromA++;
        fromB++;
      }
      while (toA > fromA && toB > fromB && a[toA - 1] === b[toB - 1]) {
        toA--;
        toB--;
      }
      if (fromA > 0 && isHighSurrogate(a.charCodeAt(fromA - 1))) {
        fromA--;
        fromB--;
      }
      if (toA < a.length && isLowSurrogate(a.charCodeAt(toA))) {
        toA++;
        toB++;
      }
      changes.push(new Change(fromA, toA, fromB, toB));
      continue;
    }
    for (const inner of presentableDiff(
      a.slice(fromA, toA),
      b.slice(fromB, toB),
      REFINE_CONFIG,
    )) {
      changes.push(
        new Change(
          fromA + inner.fromA,
          fromA + inner.toA,
          fromB + inner.fromB,
          fromB + inner.toB,
        ),
      );
    }
  }
  return changes;
}

export const lineDiffConfig: DiffConfig = {
  override: (a, b) => lineDiff(a, b),
};
