import type { RootState } from "../../app/store";
import { getEngineEndpointIdentity, hasUsableEngineEndpoint } from "./apiUrl";

type GetState = () => RootState;
type ProviderScope = {
  revision: number;
  changed: boolean;
  signature?: string;
  accessLost?: boolean;
};
type ConnectionScope = {
  endpoint: string;
  token: string;
  usable: boolean;
  nextRevision: number;
  providers: Map<string, ProviderScope>;
};
const scopes = new WeakMap<GetState, ConnectionScope>();

export function providerUsageConnection(
  getState: GetState,
  config: RootState["config"],
): ConnectionScope {
  const endpoint = getEngineEndpointIdentity(config);
  const token = config.apiKey ?? "";
  const usable = hasUsableEngineEndpoint(config);
  const previous = scopes.get(getState);
  if (
    previous?.endpoint === endpoint &&
    previous.token === token &&
    previous.usable === usable
  ) {
    return previous;
  }
  const scope = {
    endpoint,
    token,
    usable,
    nextRevision: previous?.nextRevision ?? 1,
    providers: new Map<string, ProviderScope>(),
  };
  scopes.set(getState, scope);
  return scope;
}

export function providerUsageScope(
  getState: GetState,
  config: RootState["config"],
  providerName: string,
  signature?: string,
): ProviderScope {
  const connection = providerUsageConnection(getState, config);
  const previous = connection.providers.get(providerName);
  if (
    previous &&
    (signature === undefined || previous.signature === signature)
  ) {
    return previous;
  }
  if (previous && previous.signature === undefined) {
    previous.signature = signature;
    return previous;
  }
  const scope = {
    revision: connection.nextRevision++,
    changed: previous !== undefined,
    signature,
  };
  connection.providers.set(providerName, scope);
  return scope;
}

export function invalidateProviderUsageScope(
  getState: GetState,
  expected: ConnectionScope,
  providerName: string,
) {
  const current = providerUsageConnection(getState, getState().config);
  if (current !== expected) return;
  current.providers.set(providerName, {
    revision: current.nextRevision++,
    changed: true,
  });
}

export function setProviderUsageAccessLost(
  getState: GetState,
  providerName: string,
  scope: ProviderScope,
  accessLost: boolean,
) {
  if (Boolean(scope.accessLost) !== accessLost) {
    providerUsageConnection(getState, getState().config).providers.set(
      providerName,
      { ...scope, accessLost },
    );
  }
}
