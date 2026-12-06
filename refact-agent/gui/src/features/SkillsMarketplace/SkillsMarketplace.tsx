import React from "react";
import { useGetExtRegistryQuery } from "../../services/refact/extensions";
import {
  useGetSkillsMarketplaceQuery,
  useInstallMarketplaceSkillMutation,
  useStageMarketplaceSkillMutation,
  type ExtensionMarketplaceItem,
} from "../../services/refact/extensionsMarketplace";
import type { Config } from "../Config/configSlice";
import { ExtensionsMarketplace } from "../ExtensionsMarketplace";
import { PublicSkillCatalogs } from "./PublicSkillCatalogs";

type SkillsMarketplaceProps = {
  host: Config["host"];
  tabbed: Config["tabbed"];
  backFromMarketplace: () => void;
  embedded?: boolean;
};

export const SkillsMarketplace: React.FC<SkillsMarketplaceProps> = ({
  host,
  tabbed,
  backFromMarketplace,
  embedded = false,
}) => {
  const { data: registry } = useGetExtRegistryQuery(undefined);
  const { data, isLoading, error } = useGetSkillsMarketplaceQuery(undefined);
  const [installSkill, { isLoading: isInstalling }] =
    useInstallMarketplaceSkillMutation();

  const [stageSkill] = useStageMarketplaceSkillMutation();

  const hasProjectRoot = registry?.has_project_root ?? false;

  return (
    <ExtensionsMarketplace
      host={host}
      tabbed={tabbed}
      title="Skills Marketplace"
      kind="skill"
      back={backFromMarketplace}
      embedded={embedded}
      additionalDiscovery={<PublicSkillCatalogs />}
      items={data?.items ?? []}
      sources={data?.sources ?? []}
      isLoading={isLoading}
      error={error}
      isInstalling={isInstalling}
      hasProjectRoot={hasProjectRoot}
      onStage={(item, scope, params, overwrite) =>
        stageSkill({
          source_id: item.source_id,
          item_id: item.id,
          scope,
          params,
          overwrite,
        }).unwrap()
      }
      onInstall={async (
        _item: ExtensionMarketplaceItem,
        _scope,
        _params,
        _overwrite,
        approval,
      ) => {
        if (!approval)
          throw new Error("Review the staged skill before installing");
        await installSkill(approval).unwrap();
      }}
    />
  );
};
