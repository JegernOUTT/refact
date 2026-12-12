import { z } from "zod";
import type {
  PublicLink,
  PublicLinkRequest,
} from "../../features/Sharing/PublicLinkDialog";
import { isCurrentUsersProject, type UsersProject } from "./usersApi";

export type PublicShareTarget =
  | { kind: "message"; chatId: string; id: string }
  | { kind: "chat" | "app"; id: string };

const code = z.string().regex(/^[0-9a-f]{64}$/u);
const linkId = z
  .string()
  .regex(
    /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/u,
  );
const mode = z.enum(["snapshot", "live"]);
const message = z
  .object({
    role: z.enum(["user", "assistant"]),
    text: z.string(),
    author: z.string().optional(),
    atMs: z.number().int().nonnegative().max(8_640_000_000_000_000).optional(),
  })
  .strict();
// The server emits escaped text and canonical attribute-free tags only.
const unsafeTag =
  /<(?!\/?(?:main|section|article|header|footer|div|span|h[1-6]|p|br|hr|strong|em|b|i|small|blockquote|pre|code|ul|ol|li|dl|dt|dd|table|caption|thead|tbody|tfoot|tr|th|td)>)/u;
const publicView = z.discriminatedUnion("kind", [
  z
    .object({
      kind: z.literal("message"),
      mode,
      messages: z.array(message).length(1),
    })
    .strict(),
  z
    .object({ kind: z.literal("chat"), mode, messages: z.array(message) })
    .strict(),
  z
    .object({
      kind: z.literal("app"),
      title: z.string(),
      html: z.string().refine((html) => !unsafeTag.test(html)),
    })
    .strict(),
]);
export type PublicView = z.infer<typeof publicView>;

const issued = z.object({ id: linkId, code }).strict();
const targetId = z.string().min(1);
const summary = z.discriminatedUnion("kind", [
  z
    .object({
      id: linkId,
      kind: z.literal("message"),
      targetId,
      chatId: targetId,
      mode,
    })
    .strict(),
  z.object({ id: linkId, kind: z.literal("chat"), targetId, mode }).strict(),
  z.object({ id: linkId, kind: z.literal("app"), targetId }).strict(),
]);
export type PublicLinkSummary = z.infer<typeof summary>;
const inventory = z.object({ links: z.array(summary) }).strict();

const REQUEST = {
  cache: "no-store",
  mode: "same-origin",
  redirect: "error",
  referrerPolicy: "origin",
} as const;

function invalid(): never {
  throw new Error("Public link unavailable");
}

export async function readPublicShare(
  token: string,
  signal: AbortSignal,
): Promise<PublicView> {
  if (!code.safeParse(token).success) invalid();
  const response = await fetch(
    new URL(`v1/shared/${token}`, window.location.href).href,
    {
      ...REQUEST,
      method: "GET",
      credentials: "omit",
      referrerPolicy: "no-referrer",
      signal,
    },
  );
  if (response.status !== 200 || response.redirected) invalid();
  const body = publicView.safeParse(await response.json());
  if (!body.success) invalid();
  return body.data;
}

export function publicLinkApi(project: UsersProject, signal: AbortSignal) {
  const check = () => {
    if (signal.aborted || !isCurrentUsersProject(project)) invalid();
  };
  const root = `${window.location.origin}${project.mount}`;
  async function request(
    method: "POST" | "GET" | "DELETE",
    status: number,
    path = "",
    body?: unknown,
  ) {
    check();
    const response = await fetch(`${root}v1/shares${path}`, {
      ...REQUEST,
      method,
      credentials: "same-origin",
      signal,
      ...(body === undefined
        ? {}
        : {
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify(body),
          }),
    });
    if (response.status !== status || response.redirected) invalid();
    const value: unknown = status === 204 ? undefined : await response.json();
    check();
    return value;
  }

  return {
    async create(
      target: PublicShareTarget,
      input: PublicLinkRequest,
    ): Promise<PublicLink> {
      if (target.kind !== input.kind || target.id !== input.id) invalid();
      const body =
        target.kind === "message" ? { ...input, chatId: target.chatId } : input;
      const result = issued.safeParse(await request("POST", 201, "", body));
      if (!result.success) invalid();
      return { id: result.data.id, url: `${root}#/share/${result.data.code}` };
    },
    async list(): Promise<PublicLinkSummary[]> {
      const result = inventory.safeParse(await request("GET", 200));
      if (!result.success) invalid();
      return result.data.links;
    },
    async revoke(id: string) {
      if (!linkId.safeParse(id).success) invalid();
      await request("DELETE", 204, `/${id}`);
    },
  };
}
