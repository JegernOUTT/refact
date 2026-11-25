import { describe, expect, it, vi } from "vitest";
import { createPaneOwnership } from "./paneOwnership";

const pane = { width: 800, height: 400, device_scale_factor: 1 };
const owner = { pane_owner: true, spatial_input: true, viewport: pane };
const matches = () => true;

function ownership() {
  const roles = vi.fn<(role: string) => void>();
  const confirmed = vi.fn<() => void>();
  return { state: createPaneOwnership(roles, confirmed), roles, confirmed };
}

describe("pane ownership", () => {
  it("loses ownership immediately on a negative header or resize answer", () => {
    const { state, roles } = ownership();
    const stream = state.connectionStarted();
    state.header({ ...owner, pane_owner: false }, stream, matches);
    expect(state.role()).toBe("other");
    state.reset();
    state.resizeAnswered(true, state.resizeSent());
    expect(roles.mock.calls.map(([role]) => role)).toEqual([
      "other",
      "owner",
      "other",
    ]);
  });

  it("never returns to owner from positive headers or answers after a loss", () => {
    const { state } = ownership();
    state.resizeAnswered(true, state.resizeSent());
    const stream = state.connectionStarted();
    expect(state.header(owner, stream, matches)).toBeUndefined();
    state.resizeAnswered(false, state.resizeSent());
    state.presented(1);
    expect(state.role()).toBe("other");
  });

  it("promotes a confirmed claim only when a qualifying frame from a later connection is presented", () => {
    const { state, confirmed } = ownership();
    state.resizeAnswered(true, state.resizeSent());
    const before = state.connectionStarted();
    const claim = state.startClaim();
    expect(claim).toBeDefined();
    expect(state.startClaim()).toBeUndefined();
    expect(state.header(owner, before, matches)).toBeUndefined();
    state.claimAnswered(claim ?? 0, false);
    expect(confirmed).toHaveBeenCalledOnce();
    expect(state.header(owner, before, matches)).toBeUndefined();
    expect(
      state.header({ ...owner, pane_owner: false }, before, matches),
    ).toBeUndefined();
    expect(state.role()).toBe("claiming");
    const after = state.connectionStarted();
    expect(
      state.header({ ...owner, spatial_input: false }, after, matches),
    ).toBeUndefined();
    expect(state.header(owner, after, () => false)).toBeUndefined();
    const promote = state.header(owner, after, matches);
    expect(promote).toBe(claim);
    expect(state.role()).toBe("claiming");
    state.presented(promote ?? 0);
    expect(state.role()).toBe("owner");
  });

  it("ignores negative headers until the claim is confirmed, then treats them as a new loss", () => {
    const { state } = ownership();
    state.resizeAnswered(true, state.resizeSent());
    const claim = state.startClaim() ?? 0;
    const during = state.connectionStarted();
    state.header({ ...owner, pane_owner: false }, during, matches);
    expect(state.role()).toBe("claiming");
    state.claimAnswered(claim, false);
    const after = state.connectionStarted();
    const promote = state.header(owner, after, matches) ?? 0;
    state.header({ ...owner, pane_owner: false }, after, matches);
    expect(state.role()).toBe("other");
    state.presented(promote);
    expect(state.role()).toBe("other");
  });

  it("cancels a confirmed claim's pending promotion on a denial of a later resize, never on an earlier one", () => {
    const { state } = ownership();
    state.resizeAnswered(true, state.resizeSent());
    const early = state.resizeSent();
    const claim = state.startClaim() ?? 0;
    state.resizeAnswered(true, early);
    expect(state.role()).toBe("claiming");
    state.resizeSent();
    state.claimAnswered(claim, false);
    state.resizeAnswered(true, early);
    expect(state.role()).toBe("claiming");
    const promote = state.header(owner, state.connectionStarted(), matches);
    expect(promote).toBe(claim);
    state.resizeAnswered(false, state.resizeSent());
    expect(state.role()).toBe("claiming");
    state.resizeAnswered(true, state.resizeSent());
    expect(state.role()).toBe("other");
    state.presented(promote ?? 0);
    expect(state.role()).toBe("other");
    const next = state.startClaim();
    expect(next).toBeDefined();
    expect(next).not.toBe(claim);
  });

  it("returns to display-only when the claim is refused or abandoned", () => {
    const { state, confirmed } = ownership();
    state.resizeAnswered(true, state.resizeSent());
    state.claimAnswered(state.startClaim() ?? 0, true);
    expect(state.role()).toBe("other");
    state.startClaim();
    state.abandonClaim();
    expect(state.role()).toBe("other");
    expect(confirmed).not.toHaveBeenCalled();
  });
});

const accepts = (): boolean => true;
const rejects = (): boolean => false;

describe("pane ownership: a claim completes only with the frame that qualified it", () => {
  function confirmedClaim() {
    const { state } = ownership();
    state.resizeAnswered(true, state.resizeSent());
    state.claimAnswered(state.startClaim() ?? 0, false);
    return { state, after: state.connectionStarted() };
  }

  it.each([
    ["is display-only", { ...owner, spatial_input: false }, accepts],
    ["has a foreign geometry", owner, rejects],
  ] as const)(
    "voids the promotion of an older frame when a newer header of the same owner %s",
    (_name, newer, newerMatches) => {
      const { state, after } = confirmedClaim();
      const older = state.header(owner, after, matches);
      expect(older).toBeDefined();
      expect(state.header(newer, after, newerMatches)).toBeUndefined();
      state.presented(older ?? 0);
      expect(state.role()).toBe("claiming");
      const next = state.header(owner, after, matches);
      expect(next).toBeDefined();
      state.presented(older ?? 0);
      expect(state.role()).toBe("claiming");
      state.presented(next ?? 0);
      expect(state.role()).toBe("owner");
    },
  );

  it("keeps the promotion of an older frame when the newer header qualifies with the identical spatial fence", () => {
    const { state, roles } = (() => {
      const made = ownership();
      made.state.resizeAnswered(true, made.state.resizeSent());
      made.state.claimAnswered(made.state.startClaim() ?? 0, false);
      return made;
    })();
    const after = state.connectionStarted();
    const older = state.header(owner, after, matches);
    const newer = state.header(owner, after, matches);
    expect(newer).toBe(older);
    state.presented(older ?? 0);
    expect(state.role()).toBe("owner");
    state.presented(newer ?? 0);
    expect(roles.mock.calls.map(([role]) => role)).toEqual([
      "other",
      "claiming",
      "owner",
    ]);
  });

  it("never redeems a promotion twice", () => {
    const { state, roles } = ownership();
    state.resizeAnswered(true, state.resizeSent());
    state.claimAnswered(state.startClaim() ?? 0, false);
    const ticket = state.header(owner, state.connectionStarted(), matches);
    state.presented(ticket ?? 0);
    state.header({ ...owner, pane_owner: false }, 99, matches);
    expect(state.role()).toBe("other");
    state.presented(ticket ?? 0);
    expect(state.role()).toBe("other");
    expect(roles.mock.calls.map(([role]) => role)).toEqual([
      "other",
      "claiming",
      "owner",
      "other",
    ]);
  });
});

describe("pane ownership: owner epochs", () => {
  const at = (owner_epoch: number, overrides = {}) => ({
    ...owner,
    owner_epoch,
    ...overrides,
  });
  const denied = (owner_epoch: number) =>
    at(owner_epoch, { pane_owner: false });

  it("hands the pane over without a claim when a matching frame of a newer epoch is presented", () => {
    const { state, confirmed } = ownership();
    const stream = state.connectionStarted();
    state.header(denied(4), stream, matches);
    expect(state.role()).toBe("other");
    const ticket = state.header(at(5), stream, matches);
    expect(ticket).toBeDefined();
    expect(state.role()).toBe("other");
    state.presented(ticket ?? 0, 5);
    expect(state.role()).toBe("owner");
    expect(confirmed).not.toHaveBeenCalled();
    expect(state.startClaim()).toBeUndefined();
  });

  it("hands the pane over after a resize answer denied it, with the denial's epoch as the bar", () => {
    const { state } = ownership();
    const stream = state.connectionStarted();
    state.resizeAnswered(true, state.resizeSent(), 6);
    expect(state.role()).toBe("other");
    expect(state.header(at(5), stream, matches)).toBeUndefined();
    expect(state.header(at(6), stream, matches)).toBeUndefined();
    const ticket = state.header(at(7), stream, matches);
    expect(ticket).toBeDefined();
    state.presented(ticket ?? 0, 7);
    expect(state.role()).toBe("owner");
  });

  it.each([
    ["is display-only", at(9, { spatial_input: false }), accepts],
    ["has a foreign geometry", at(9), rejects],
  ] as const)(
    "does not hand the pane over on a newer frame that %s",
    (_name, header, qualifies) => {
      const { state } = ownership();
      const stream = state.connectionStarted();
      state.header(denied(4), stream, matches);
      expect(state.header(header, stream, qualifies)).toBeUndefined();
      expect(state.role()).toBe("other");
    },
  );

  it("voids a pending hand-over when a denial of the same or a newer epoch arrives before the frame is presented", () => {
    const { state } = ownership();
    const stream = state.connectionStarted();
    state.header(denied(4), stream, matches);
    const byReply = state.header(at(7), stream, matches);
    state.resizeAnswered(true, state.resizeSent(), 7);
    state.presented(byReply ?? 0, 7);
    expect(state.role()).toBe("other");
    const byHeader = state.header(at(8), stream, matches);
    state.header(denied(9), stream, matches);
    state.presented(byHeader ?? 0, 8);
    expect(state.role()).toBe("other");
    const last = state.header(at(10), stream, matches);
    state.presented(last ?? 0, 10);
    expect(state.role()).toBe("owner");
  });

  it("keeps a pending hand-over when the denial that arrives is older than the frame that qualified", () => {
    const { state } = ownership();
    const stream = state.connectionStarted();
    state.header(denied(4), stream, matches);
    const ticket = state.header(at(7), stream, matches);
    state.resizeAnswered(true, state.resizeSent(), 6);
    state.header(denied(5), stream, matches);
    state.presented(ticket ?? 0, 7);
    expect(state.role()).toBe("owner");
  });

  it("voids a pending hand-over when a newer header is display-only", () => {
    const { state } = ownership();
    const stream = state.connectionStarted();
    state.header(denied(4), stream, matches);
    const older = state.header(at(5), stream, matches);
    state.header(at(5, { spatial_input: false }), stream, matches);
    state.presented(older ?? 0, 5);
    expect(state.role()).toBe("other");
    const next = state.header(at(5), stream, matches);
    state.presented(next ?? 0, 5);
    expect(state.role()).toBe("owner");
  });

  it("needs a claim when the denial carried no epoch, however new the positive frame is", () => {
    const { state } = ownership();
    const stream = state.connectionStarted();
    state.header({ ...owner, pane_owner: false }, stream, matches);
    state.resizeAnswered(true, state.resizeSent());
    expect(state.header(at(50), stream, matches)).toBeUndefined();
    expect(state.role()).toBe("other");
  });

  it("needs a claim when the positive frame carries no epoch", () => {
    const { state } = ownership();
    const stream = state.connectionStarted();
    state.header(denied(4), stream, matches);
    expect(state.header(owner, stream, matches)).toBeUndefined();
    expect(state.role()).toBe("other");
  });

  it("ignores a delayed denial older than an epoch it already observed", () => {
    const { state, roles } = ownership();
    const stream = state.connectionStarted();
    state.header(at(7), stream, matches);
    state.header(denied(6), stream, matches);
    state.resizeAnswered(true, state.resizeSent(), 5);
    expect(state.role()).toBe("owner");
    expect(roles).not.toHaveBeenCalled();
    state.header(denied(8), stream, matches);
    expect(state.role()).toBe("other");
  });

  it("treats a claim answer older than a denial it already observed as lost", () => {
    const { state, confirmed } = ownership();
    const stream = state.connectionStarted();
    state.resizeAnswered(true, state.resizeSent(), 4);
    const claim = state.startClaim() ?? 0;
    state.header(denied(8), stream, matches);
    expect(state.role()).toBe("claiming");
    state.claimAnswered(claim, false, 7);
    expect(state.role()).toBe("other");
    expect(confirmed).not.toHaveBeenCalled();
  });

  it("confirms a claim answered at an epoch no older than anything observed", () => {
    const { state, confirmed } = ownership();
    state.resizeAnswered(true, state.resizeSent(), 4);
    const claim = state.startClaim() ?? 0;
    state.claimAnswered(claim, false, 5);
    expect(confirmed).toHaveBeenCalledOnce();
    expect(state.role()).toBe("claiming");
  });

  it("forgets every epoch when it is reset for another tab", () => {
    const { state } = ownership();
    const stream = state.connectionStarted();
    state.header(denied(40), stream, matches);
    state.reset();
    state.header(denied(2), stream, matches);
    expect(state.role()).toBe("other");
    const ticket = state.header(at(3), stream, matches);
    state.presented(ticket ?? 0, 3);
    expect(state.role()).toBe("owner");
  });
});

describe("pane ownership: a pending promotion belongs to its spatial fence", () => {
  const fence = { spatial_revision: "r1", url: "https://example.test/a" };
  const framed = (overrides = {}) => ({ ...owner, ...fence, ...overrides });
  function confirmedClaim() {
    const { state } = ownership();
    state.resizeAnswered(true, state.resizeSent());
    state.claimAnswered(state.startClaim() ?? 0, false);
    return { state, after: state.connectionStarted() };
  }

  it.each([
    ["spatial revision", { spatial_revision: "r2" }],
    ["url", { url: "https://example.test/b" }],
    ["viewport size", { viewport: { ...pane, width: 801 } }],
    ["device scale factor", { viewport: { ...pane, device_scale_factor: 2 } }],
  ] as const)(
    "supersedes a pending promotion when a newer qualifying header differs in %s",
    (_name, change) => {
      const { state, after } = confirmedClaim();
      const older = state.header(framed(), after, accepts);
      const newer = state.header(framed(change), after, accepts);
      expect(older).toBeDefined();
      expect(newer).toBeDefined();
      expect(newer).not.toBe(older);
      state.presented(older ?? 0);
      expect(state.role()).toBe("claiming");
      state.presented(newer ?? 0);
      expect(state.role()).toBe("owner");
    },
  );

  it("lets frames of one spatial fence share a ticket, so a fast stream cannot starve the promotion", () => {
    const { state, after } = confirmedClaim();
    const tickets = [1, 2, 3].map(() => state.header(framed(), after, accepts));
    expect(new Set(tickets).size).toBe(1);
    state.presented(tickets[0] ?? 0);
    expect(state.role()).toBe("owner");
  });

  it("never lets a frame of a superseded fence redeem, even when the first fence returns", () => {
    const { state, after } = confirmedClaim();
    const first = state.header(framed(), after, accepts);
    const second = state.header(
      framed({ spatial_revision: "r2" }),
      after,
      accepts,
    );
    const third = state.header(framed(), after, accepts);
    expect(new Set([first, second, third]).size).toBe(3);
    state.presented(first ?? 0);
    state.presented(second ?? 0);
    expect(state.role()).toBe("claiming");
    state.presented(third ?? 0);
    expect(state.role()).toBe("owner");
  });

  it("applies the same rule to a hand-over without a claim", () => {
    const { state } = ownership();
    const stream = state.connectionStarted();
    state.header(
      { ...owner, pane_owner: false, owner_epoch: 4 },
      stream,
      accepts,
    );
    const older = state.header(
      { ...framed(), owner_epoch: 5 },
      stream,
      accepts,
    );
    const newer = state.header(
      { ...framed({ spatial_revision: "r2" }), owner_epoch: 5 },
      stream,
      accepts,
    );
    expect(older).toBeDefined();
    expect(newer).not.toBe(older);
    state.presented(older ?? 0, 5);
    expect(state.role()).toBe("other");
    state.presented(newer ?? 0, 5);
    expect(state.role()).toBe("owner");
  });

  it("does not let a redeemed ticket promote again after the view lost the pane", () => {
    const { state } = confirmedClaim();
    const stream = state.connectionStarted();
    const ticket = state.header(framed(), stream, accepts);
    state.presented(ticket ?? 0);
    expect(state.role()).toBe("owner");
    state.header(
      { ...owner, pane_owner: false, owner_epoch: 9 },
      stream,
      accepts,
    );
    expect(state.role()).toBe("other");
    state.presented(ticket ?? 0);
    expect(state.role()).toBe("other");
  });
});

describe("pane ownership: a positive resize answer is an epoch observation", () => {
  it("makes a buffered denial of an older epoch stale without changing the role", () => {
    const { state, roles } = ownership();
    const stream = state.connectionStarted();
    state.resizeAnswered(false, state.resizeSent(), 8);
    state.header(
      { ...owner, pane_owner: false, owner_epoch: 7 },
      stream,
      accepts,
    );
    expect(state.role()).toBe("owner");
    expect(roles).not.toHaveBeenCalled();
    state.header(
      { ...owner, pane_owner: false, owner_epoch: 9 },
      stream,
      accepts,
    );
    expect(state.role()).toBe("other");
  });

  it("never promotes by itself: only a presented qualifying frame does", () => {
    const { state } = ownership();
    const stream = state.connectionStarted();
    state.header(
      { ...owner, pane_owner: false, owner_epoch: 4 },
      stream,
      accepts,
    );
    state.resizeAnswered(false, state.resizeSent(), 9);
    expect(state.role()).toBe("other");
    const ticket = state.header({ ...owner, owner_epoch: 9 }, stream, accepts);
    expect(ticket).toBeDefined();
    expect(state.role()).toBe("other");
    state.presented(ticket ?? 0, 9);
    expect(state.role()).toBe("owner");
  });
});

const frame = (owner_epoch: number, overrides = {}) => ({
  ...owner,
  owner_epoch,
  ...overrides,
});
const denial = (owner_epoch: number) =>
  frame(owner_epoch, { pane_owner: false });
const waiting = { passive: "other", claim: "claiming" } as const;

function viewIn(mode: "passive" | "claim") {
  const { state, roles } = ownership();
  const stream = state.connectionStarted();
  state.header(denial(5), stream, accepts);
  if (mode === "passive") return { state, roles, stream };
  state.claimAnswered(state.startClaim() ?? 0, false, 6);
  return { state, roles, stream: state.connectionStarted() };
}

describe("pane ownership: a presented frame must be newer than every denial observed", () => {
  it.each(["passive", "claim"] as const)(
    "does not complete a %s hand-over with a frame older than a buffered denial that an applied answer had made stale",
    (mode) => {
      const { state, stream } = viewIn(mode);
      const ticket = state.header(frame(8), stream, accepts);
      expect(ticket).toBeDefined();
      state.resizeAnswered(false, state.resizeSent(), 10);
      state.header(denial(9), stream, accepts);
      expect(state.role()).toBe(waiting[mode]);
      state.presented(ticket ?? 0, 8);
      expect(state.role()).toBe(waiting[mode]);
      const next = state.header(frame(10), stream, accepts);
      expect(next).toBeDefined();
      state.presented(next ?? 0, 10);
      expect(state.role()).toBe("owner");
    },
  );

  it("keeps the ticket after refusing an older frame, so a newer frame of the same fence can still complete it", () => {
    const { state, stream } = viewIn("passive");
    const older = state.header(frame(8), stream, accepts);
    state.resizeAnswered(false, state.resizeSent(), 10);
    state.header(denial(9), stream, accepts);
    const newer = state.header(frame(10), stream, accepts);
    expect(newer).toBe(older);
    state.presented(older ?? 0, 8);
    expect(state.role()).toBe("other");
    state.presented(newer ?? 0, 10);
    expect(state.role()).toBe("owner");
  });

  it("treats a frame whose epoch only equals a denial's as not newer", () => {
    const { state, stream } = viewIn("passive");
    const ticket = state.header(frame(8), stream, accepts);
    state.resizeAnswered(false, state.resizeSent(), 10);
    state.header(denial(8), stream, accepts);
    state.presented(ticket ?? 0, 8);
    expect(state.role()).toBe("other");
  });

  it("refuses a presented frame that carries no epoch once a denial epoch is known", () => {
    const { state, stream } = viewIn("passive");
    const ticket = state.header(frame(8), stream, accepts);
    state.presented(ticket ?? 0);
    expect(state.role()).toBe("other");
    state.presented(ticket ?? 0, 8);
    expect(state.role()).toBe("owner");
  });

  it("asks a legacy engine for no epochs: a claim without any epoch completes with a plain presented frame", () => {
    const { state } = ownership();
    state.header(
      { ...owner, pane_owner: false },
      state.connectionStarted(),
      accepts,
    );
    state.claimAnswered(state.startClaim() ?? 0, false);
    const ticket = state.header(owner, state.connectionStarted(), accepts);
    state.presented(ticket ?? 0);
    expect(state.role()).toBe("owner");
  });
});

describe("pane ownership: a presented frame must still qualify", () => {
  it.each(["passive", "claim"] as const)(
    "refuses a %s ticket after a same-cap resize changed the desired pane while the frame decoded",
    (mode) => {
      let desired = pane.width;
      const qualifies = (viewport: { width: number }) =>
        viewport.width === desired;
      const { state, stream } = viewIn(mode);
      const ticket = state.header(frame(8), stream, qualifies);
      expect(ticket).toBeDefined();
      desired = 700;
      state.presented(ticket ?? 0, 8);
      expect(state.role()).toBe(waiting[mode]);
      const resized = state.header(
        frame(8, { viewport: { ...pane, width: 700 } }),
        stream,
        qualifies,
      );
      expect(resized).toBeDefined();
      expect(resized).not.toBe(ticket);
      state.presented(ticket ?? 0, 8);
      expect(state.role()).toBe(waiting[mode]);
      state.presented(resized ?? 0, 8);
      expect(state.role()).toBe("owner");
    },
  );

  it.each(["passive", "claim"] as const)(
    "refuses a %s ticket after the agent's viewport was released while the frame decoded",
    (mode) => {
      let override = true;
      const qualifies = (viewport: { width: number }) =>
        override || viewport.width === pane.width;
      const { state, stream } = viewIn(mode);
      const ticket = state.header(
        frame(8, { viewport: { ...pane, width: 1280, height: 720 } }),
        stream,
        qualifies,
      );
      expect(ticket).toBeDefined();
      override = false;
      state.presented(ticket ?? 0, 8);
      expect(state.role()).toBe(waiting[mode]);
      const restored = state.header(frame(8), stream, qualifies);
      expect(restored).toBeDefined();
      state.presented(restored ?? 0, 8);
      expect(state.role()).toBe("owner");
    },
  );
});
