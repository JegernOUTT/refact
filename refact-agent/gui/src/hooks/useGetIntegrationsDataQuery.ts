import { useIntegrationCatalog } from "../services/refact/integrations";

export const useGetIntegrationsQuery = () => {
  const integrations = useIntegrationCatalog();
  return { integrations };
};
