import React, { useCallback } from "react";
import classNames from "classnames";
import { ArrowLeft } from "lucide-react";
import { ScrollArea } from "../../components/ScrollArea";
import { Button, EmptyState } from "../../components/ui";
import { useAppDispatch, useProviderBootstrapState } from "../../hooks";
import { ProviderCard } from "../Providers/ProviderCard";
import { ProviderPreview } from "../Providers/ProviderPreview";
import type { ProviderListItem } from "../../services/refact";
import { useGetConfiguredProvidersView } from "../Providers/ProvidersView/useConfiguredProvidersView";
import { push } from "../Pages/pagesSlice";
import { getProviderName } from "../Providers/getProviderName";
import { StartupScreen } from "../Splash/StartupScreen";
import { startupCopy } from "../Splash/startupCopy";
import styles from "./LoginPage.module.css";

function validHolderNumber(value: number | undefined, max: number): boolean {
  return (
    Number.isSafeInteger(value) &&
    value !== undefined &&
    value > 0 &&
    value <= max
  );
}

export const LoginPage: React.FC = () => {
  const dispatch = useAppDispatch();
  const providerBootstrap = useProviderBootstrapState();
  const providersQuery = providerBootstrap.providersQuery;
  const configuredProviders = providersQuery.data?.providers ?? [];
  const { sortedConfiguredProviders } = useGetConfiguredProvidersView({
    configuredProviders,
  });
  const [currentProviderName, setCurrentProviderName] = React.useState<
    string | null
  >(null);
  const currentProvider = React.useMemo(() => {
    return (
      sortedConfiguredProviders.find(
        (provider) => provider.name === currentProviderName,
      ) ?? null
    );
  }, [currentProviderName, sortedConfiguredProviders]);

  const hasAnyActiveProvider = providerBootstrap.hasAnyActiveProvider;
  const canShowProviderSetup = providerBootstrap.canShowProviderSetup;
  const visibleCurrentProvider =
    canShowProviderSetup || providerBootstrap.status === "provider_loading"
      ? currentProvider
      : null;

  const showProviderError =
    providerBootstrap.status === "provider_error" ||
    (providerBootstrap.isRetrying &&
      providerBootstrap.status === "provider_loading");
  const surfaceStatus = showProviderError
    ? "provider_error"
    : providerBootstrap.status;
  const copy = startupCopy(surfaceStatus, providerBootstrap.connectionIssue);

  const holderDetails =
    surfaceStatus === "workspace_busy"
      ? [
          validHolderNumber(
            providerBootstrap.connectionIssue?.holderPid,
            Number.MAX_SAFE_INTEGER,
          )
            ? `PID ${providerBootstrap.connectionIssue?.holderPid}`
            : null,
          validHolderNumber(
            providerBootstrap.connectionIssue?.holderHttpPort,
            65535,
          )
            ? `HTTP port ${providerBootstrap.connectionIssue?.holderHttpPort}`
            : null,
        ]
          .filter(Boolean)
          .join(" · ")
      : "";

  const canContinue =
    providerBootstrap.canAccessApp &&
    providersQuery.isSuccess &&
    !providersQuery.isFetching &&
    hasAnyActiveProvider;
  const onContinue = useCallback(() => {
    dispatch(push({ name: "history" }));
  }, [dispatch]);
  const continueButton = (
    <Button variant="primary" onClick={onContinue} disabled={!canContinue}>
      Continue
    </Button>
  );

  if (!visibleCurrentProvider && !canShowProviderSetup) {
    const actions =
      surfaceStatus === "provider_error" ? (
        <Button
          variant="primary"
          onClick={providerBootstrap.retry}
          disabled={providerBootstrap.isRetrying}
          loading={providerBootstrap.isRetrying}
        >
          Retry
        </Button>
      ) : surfaceStatus === "ready" ? (
        continueButton
      ) : undefined;
    return (
      <StartupScreen
        {...copy}
        meta={holderDetails || undefined}
        actions={actions}
        showDiagnostics={surfaceStatus !== "ready"}
      />
    );
  }

  return (
    <ScrollArea scrollbars="vertical" fullHeight>
      <main className={classNames(styles.page, "rf-enter")}>
        <header className={styles.hero}>
          <h1 className={styles.title}>{copy.title}</h1>
          <p className={styles.subtitle}>{copy.detail}</p>
        </header>

        {!visibleCurrentProvider && (
          <>
            <div className={classNames(styles.providerGrid, "rf-stagger")}>
              {sortedConfiguredProviders.map((provider) => (
                <ProviderCard
                  key={provider.name}
                  provider={provider}
                  setCurrentProvider={() =>
                    setCurrentProviderName(provider.name)
                  }
                />
              ))}
            </div>
            {sortedConfiguredProviders.length === 0 && (
              <EmptyState
                title="No providers found"
                description="Restart the local Refact engine, then open the Providers screen again."
              />
            )}
          </>
        )}

        {visibleCurrentProvider && (
          <section
            className={classNames(styles.providerPreview, "rf-enter-rise")}
          >
            <div className={styles.providerHeader}>
              <h2 className={styles.providerTitle}>
                {getProviderName(visibleCurrentProvider)}
              </h2>
              <Button
                variant="soft"
                leftIcon={ArrowLeft}
                onClick={() => setCurrentProviderName(null)}
              >
                Back to providers
              </Button>
            </div>
            <ProviderPreview
              configuredProviders={sortedConfiguredProviders}
              currentProvider={visibleCurrentProvider}
              handleSetCurrentProvider={(provider: ProviderListItem | null) =>
                setCurrentProviderName(provider?.name ?? null)
              }
            />
          </section>
        )}

        <footer className={styles.footer}>{continueButton}</footer>
      </main>
    </ScrollArea>
  );
};
