import React, { useCallback, useState } from "react";
import { ArrowLeft, Plus } from "lucide-react";
import classNames from "classnames";

import { Button } from "../../../components/ui";
import { ConfiguredProvidersView } from "./ConfiguredProvidersView";
import { AddProviderInstanceModal } from "./AddProviderInstanceModal";

import type { ProviderListItem } from "../../../services/refact";
import { ProviderPreview } from "../ProviderPreview";
import { ErrorCallout, InformationCallout } from "../../../components/Callout";
import { useAppDispatch, useAppSelector } from "../../../hooks";
import { clearError, getRouteErrorMessage } from "../../Errors/errorsSlice";
import {
  clearInformation,
  getInformationMessage,
} from "../../Errors/informationSlice";
import { SettingsSection } from "../../Settings/SettingsSection";
import { DefaultModels } from "../../DefaultModels";

import styles from "./ProvidersView.module.css";
import { selectConfig } from "../../Config/configSlice";

export type ProvidersViewProps = {
  configuredProviders: ProviderListItem[];
  backFromProviders: () => void;
  embedded?: boolean;
};

export const ProvidersView: React.FC<ProvidersViewProps> = ({
  configuredProviders,
  backFromProviders,
  embedded,
}) => {
  const dispatch = useAppDispatch();

  const currentConfig = useAppSelector(selectConfig);
  const currentHost = currentConfig.host;
  const globalError = useAppSelector(getRouteErrorMessage);
  const information = useAppSelector(getInformationMessage);

  const [currentProvider, setCurrentProvider] =
    useState<ProviderListItem | null>(null);
  const [instanceModalOpen, setInstanceModalOpen] = useState(false);
  const [initialBaseProvider, setInitialBaseProvider] = useState<string | null>(
    null,
  );
  const handleSetCurrentProvider = useCallback(
    (provider: ProviderListItem | null) => {
      setCurrentProvider(provider);
    },
    [],
  );

  const handleAddInstance = useCallback(() => {
    setInitialBaseProvider(null);
    setInstanceModalOpen(true);
  }, []);

  const handleDuplicateProvider = useCallback((provider: ProviderListItem) => {
    setInitialBaseProvider(provider.base_provider);
    setInstanceModalOpen(true);
  }, []);

  const handleInstanceCreated = useCallback((provider: ProviderListItem) => {
    setCurrentProvider(provider);
  }, []);

  const handleBackClick = useCallback(() => {
    if (currentProvider) {
      setCurrentProvider(null);
    } else {
      backFromProviders();
    }
  }, [currentProvider, backFromProviders]);

  return (
    <div className={styles.view}>
      {!currentProvider ? (
        <SettingsSection
          title="Providers"
          description="Manage model provider instances, credentials, defaults, and available models."
          width="wide"
          actions={
            <Button
              variant="soft"
              size="md"
              leftIcon={Plus}
              onClick={handleAddInstance}
            >
              Add instance
            </Button>
          }
          subNav={
            !embedded ? (
              <Button
                variant="ghost"
                leftIcon={ArrowLeft}
                onClick={handleBackClick}
              >
                Back
              </Button>
            ) : null
          }
        >
          <ConfiguredProvidersView
            configuredProviders={configuredProviders}
            handleSetCurrentProvider={handleSetCurrentProvider}
            onAddInstance={handleAddInstance}
            onDuplicateProvider={handleDuplicateProvider}
          />
          <DefaultModels
            embedded
            host={currentConfig.host}
            tabbed={currentConfig.tabbed}
            backFromDefaultModels={backFromProviders}
          />
        </SettingsSection>
      ) : null}
      {currentProvider ? (
        <ProviderPreview
          currentProvider={
            configuredProviders.find(
              (provider) => provider.name === currentProvider.name,
            ) ?? currentProvider
          }
          configuredProviders={configuredProviders}
          handleSetCurrentProvider={handleSetCurrentProvider}
          onDuplicateProvider={handleDuplicateProvider}
          onBack={handleBackClick}
          sectioned
        />
      ) : null}
      <AddProviderInstanceModal
        isOpen={instanceModalOpen}
        configuredProviders={configuredProviders}
        initialBaseProvider={initialBaseProvider}
        onOpenChange={setInstanceModalOpen}
        onCreated={handleInstanceCreated}
      />
      {information ? (
        <InformationCallout
          timeout={3000}
          onClick={() => dispatch(clearInformation())}
          className={classNames(styles.popup, {
            [styles.popup_ide]: currentHost !== "web",
          })}
        >
          {information}
        </InformationCallout>
      ) : null}
      {globalError ? (
        <ErrorCallout
          timeout={3000}
          onClick={() => dispatch(clearError())}
          className={classNames(styles.popup, {
            [styles.popup_ide]: currentHost !== "web",
          })}
        >
          {globalError}
        </ErrorCallout>
      ) : null}
    </div>
  );
};
