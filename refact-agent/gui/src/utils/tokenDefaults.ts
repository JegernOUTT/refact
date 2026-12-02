/** Output budget for chats without a per-chat, model-slot or model default. */
export const DEFAULT_OUTPUT_TOKENS = 32768;

/** Share of the effective context window where automatic compression starts. */
export const DEFAULT_AUTO_COMPRESSION_CAP_PERCENT = 80;

/** Output slider ceiling for models that do not declare an output limit. */
export const UNKNOWN_MODEL_MAX_OUTPUT_TOKENS = 16384;

type OutputTokenLimits = {
  defaultMaxTokens?: number | null;
  maxOutputTokens?: number | null;
  contextWindow?: number | null;
};

function positive(value: number | null | undefined): number | undefined {
  return typeof value === "number" && Number.isFinite(value) && value > 0
    ? value
    : undefined;
}

/**
 * Mirrors the engine's `requested_output_tokens` for an unset request: the model
 * default, otherwise 32K bounded by half the context window, then the model's
 * output limit.
 */
export function defaultOutputTokens({
  defaultMaxTokens,
  maxOutputTokens,
  contextWindow,
}: OutputTokenLimits): number {
  const window = positive(contextWindow);
  const requested =
    positive(defaultMaxTokens) ??
    (window === undefined
      ? DEFAULT_OUTPUT_TOKENS
      : Math.min(DEFAULT_OUTPUT_TOKENS, Math.max(Math.floor(window / 2), 1)));
  const limit = positive(maxOutputTokens);
  return limit === undefined ? requested : Math.min(requested, limit);
}

/** Mirrors the engine's integer `default_auto_compression_cap` arithmetic. */
export function defaultAutoCompressionCap(contextWindow: number): number {
  const window = Math.max(Math.floor(contextWindow), 0);
  const percent = DEFAULT_AUTO_COMPRESSION_CAP_PERCENT;
  return (
    Math.floor(window / 100) * percent +
    Math.floor(((window % 100) * percent) / 100)
  );
}
