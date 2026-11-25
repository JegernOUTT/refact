import type { ProjectBrowserModifier } from "../browser";
import { browserShellApi } from "../browserShellApi";

export type ContextMenuRequest = {
  runtime_id: string;
  tab_id: string;
  viewer_id?: string;
  spatial_revision?: string;
  x: number;
  y: number;
  modifiers: ProjectBrowserModifier[];
  source?: "pointer" | "keyboard";
};

export type ContextMenuHit = {
  link?: { url: string; text: string };
  image?: { src: string; alt: string };
  media?: { kind: "video" | "audio"; src: string };
  selection?: { text: string };
  editable?: {
    kind: "input" | "textarea" | "contenteditable";
    is_password: boolean;
  };
  frame_url: string;
  can_go_back: boolean;
  can_go_forward: boolean;
};

export type ContextMenuResponse = {
  prevented: boolean;
  timed_out: boolean;
  hit: ContextMenuHit | null;
  menu_token?: string;
};

export const contextMenuApi = browserShellApi.injectEndpoints({
  endpoints: (build) => ({
    requestPageContextMenu: build.mutation<
      ContextMenuResponse,
      ContextMenuRequest
    >({
      query: (body) => ({ path: "context_menu", body }),
    }),
  }),
});

export const { useRequestPageContextMenuMutation } = contextMenuApi;
