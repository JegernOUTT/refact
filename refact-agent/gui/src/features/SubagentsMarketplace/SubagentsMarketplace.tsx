import React from "react";
import { ErrorState, LoadingState } from "../../components/ui";
import { useCustomizationRegistry } from "../Customization/useCustomizationRegistry";
import {
  type ExtensionMarketplaceItem,
  useGetSubagentsMarketplaceQuery,
  useInstallMarketplaceSubagentMutation,
} from "../../services/refact/extensionsMarketplace";
import type { Config } from "../Config/configSlice";
import { ExtensionsMarketplace } from "../ExtensionsMarketplace";

type SubagentsMarketplaceProps = {
  host: Config["host"];
  tabbed: Config["tabbed"];
  backFromMarketplace: () => void;
  embedded?: boolean;
};

export const SubagentsMarketplace: React.FC<SubagentsMarketplaceProps> = ({
  host,
  tabbed,
  backFromMarketplace,
  embedded = false,
}) => {
  const {
    data: registry,
    continuity,
    isLoading: registryLoading,
  } = useCustomizationRegistry();
  const { data, isLoading, error } = useGetSubagentsMarketplaceQuery(undefined);
  const [installSubagent, { isLoading: isInstalling }] =
    useInstallMarketplaceSubagentMutation();

  if (registryLoading)
    return <LoadingState label="Loading customization catalog" />;
  if (!registry)
    return (
      <ErrorState
        title="Customization catalog unavailable"
        description="Project installation scope could not be confirmed."
      />
    );

  return (
    <ExtensionsMarketplace
      key={continuity}
      host={host}
      tabbed={tabbed}
      title="Subagents Marketplace"
      kind="subagent"
      back={backFromMarketplace}
      embedded={embedded}
      items={data?.items ?? []}
      sources={data?.sources ?? []}
      isLoading={isLoading}
      error={error}
      isInstalling={isInstalling}
      hasProjectRoot={registry.has_project_root}
      onInstall={async (
        item: ExtensionMarketplaceItem,
        scope,
        params,
        overwrite,
      ) => {
        await installSubagent({
          source_id: item.source_id,
          item_id: item.id,
          scope,
          params: params ?? {},
          overwrite: overwrite ?? false,
        }).unwrap();
      }}
      onInstalled={() => ({ name: "customization", kind: "subagents" })}
    />
  );
};
