import type { CapsModelSnapshot } from "../../../services/refact/caps";
import { isLegacyRefactModel } from "../../../utils/modelProviders";

export function enabledChatModels(caps: CapsModelSnapshot) {
  return Object.entries(caps.chat_models)
    .filter(([id, model]) => model.enabled && !isLegacyRefactModel(id))
    .map(([id]) => id);
}

export function resolveNewChatModel(
  caps: CapsModelSnapshot,
  selected: string,
  enabled = enabledChatModels(caps),
) {
  for (const candidate of [selected, caps.chat_default_model]) {
    if (enabled.includes(candidate))
      return {
        model: candidate,
        preselect: selected && selected !== candidate ? candidate : undefined,
      };
    const separator = candidate.indexOf("/");
    if (
      separator > 0 &&
      separator < candidate.length - 1 &&
      !Object.prototype.hasOwnProperty.call(caps.chat_models, candidate) &&
      caps.metadata?.pending_model_discovery?.includes(
        candidate.slice(0, separator),
      )
    ) {
      return { model: candidate };
    }
  }
  return enabled.length === 1
    ? { model: enabled[0], preselect: enabled[0] }
    : { model: "" };
}
