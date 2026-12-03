import { describe, expect, it } from "vitest";
import { render, screen } from "@testing-library/react";
import type { EventMessage } from "../../../services/refact/types";
import { PeerMailBubble } from "./PeerMailBubble";
import { peerMailBody, peerMailOf } from "./peerMail";

const mailEvent = (source: string): EventMessage => ({
  role: "event",
  subkind: "system_notice",
  source,
  content: "[request from fern-27] please review the plan",
  payload: {
    mail: {
      from_chat: "chat-1",
      from_alias: "fern-27",
      kind: "request",
      request_id: "req-1",
      work: "goal:chat-1:base",
    },
  },
});

describe("peer mail", () => {
  it("reads mail only from the trusted mail source", () => {
    expect(peerMailOf(mailEvent("chat.mail"))).toEqual({
      fromChat: "chat-1",
      fromAlias: "fern-27",
      kind: "request",
      requestId: "req-1",
      status: null,
      work: "goal:chat-1:base",
    });
    expect(peerMailOf(mailEvent("chat.session"))).toBeNull();
    expect(
      peerMailOf({ ...mailEvent("chat.mail"), payload: { mail: "x" } }),
    ).toBeNull();
  });

  it("drops only the bracketed sender line", () => {
    expect(peerMailBody("[note from a] hello [b]")).toBe("hello [b]");
    expect(peerMailBody("plain")).toBe("plain");
  });

  it("shows the sender alias, kind and request without user controls", () => {
    const event = mailEvent("chat.mail");
    const mail = peerMailOf(event);
    if (mail === null) throw new Error("expected mail");
    render(<PeerMailBubble event={event} mail={mail} />);
    const bubble = screen.getByRole("article", {
      name: "Request from chat fern-27",
    });
    expect(bubble).toHaveTextContent("fern-27");
    expect(bubble).toHaveTextContent("please review the plan");
    expect(bubble).not.toHaveTextContent("[request from fern-27]");
    expect(bubble).toHaveTextContent("req-1");
    expect(screen.queryByRole("button")).toBeNull();
  });
});
