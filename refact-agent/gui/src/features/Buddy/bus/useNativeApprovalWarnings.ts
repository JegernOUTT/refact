import { useAppSelector } from "../../../hooks";
import { readMetadataSection } from "../../../services/refact/clientState";
import {
  topicKeyId,
  type Topic,
} from "../../../services/refact/eventBus/protocol";
import { useBusTopic } from "../../../services/refact/eventBus/store";
import { isRecord } from "../../../utils/isRecord";

const ignore = () => undefined;

export function useNativeApprovalWarnings() {
  useBusTopic({ topic: "catalog.caps" }, ignore);
  useBusTopic({ topic: "settings.privacy-status" }, ignore);
  const warningBits = useAppSelector(({ eventBus }) => {
    const project = eventBus.identity?.project_id;
    if (!project) return 0;
    const payload = (topic: Topic) =>
      eventBus.byKey[
        topicKeyId({ topic, scope: { kind: "project", project_id: project } })
      ]?.frame?.payload;
    const caps = readMetadataSection(payload("catalog.caps"), "caps");
    const privacy = payload("settings.privacy-status");
    return (
      Number(isRecord(caps) && caps.status === "unavailable") |
      (Number(
        isRecord(privacy) &&
          typeof privacy.config_error === "string" &&
          privacy.config_error.length > 0,
      ) <<
        1)
    );
  });
  return [
    ...(warningBits & 1 ? ["native_provider_error" as const] : []),
    ...(warningBits & 2 ? ["native_privacy_policy_error" as const] : []),
  ];
}
