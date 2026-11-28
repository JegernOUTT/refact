import type { LanguageRegistration } from "shiki";

export type ShikiHighlightResult = { html: string; language: string };

export type HighlightRequest = {
  id: number;
  code: string;
  language: string;
  isDark: boolean;
  grammar?: LanguageRegistration[];
};

export type HighlightResponse = { id: number } & (
  | { result: ShikiHighlightResult }
  | { error: string }
);
