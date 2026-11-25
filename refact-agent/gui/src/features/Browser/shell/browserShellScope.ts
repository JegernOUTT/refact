import { isAction, type Middleware } from "@reduxjs/toolkit";
import type { RootState } from "../../../app/store";
import { getEngineEndpointIdentity } from "../../../services/refact/apiUrl";
import { browserApi } from "../../../services/refact/browser";
import { browserShellApi } from "../../../services/refact/browserShellApi";
import { reducer as configReducer } from "../../Config/configSlice";
import {
  browserShellScopeChanged,
  isStaleShellAction,
} from "./browserShellSlice";

type Config = RootState["config"];

/**
 * Credentials are compared only here; shell state and actions carry just the
 * generation. Install first: shell actions of an older generation stop here,
 * before any reducer, middleware or listener sees them, and the old engine's
 * shell and status data are dropped before its replacement config is visible.
 */
export const browserShellScopeMiddleware: Middleware = (api) => {
  let seen: Config | undefined;
  let endpoint = "";
  let apiKey: string | null = null;
  let resetting = false;
  const adopt = (config: Config) => {
    if (config === seen) return;
    const adopting = seen === undefined;
    seen = config;
    const nextEndpoint = getEngineEndpointIdentity(config);
    const nextKey = config.apiKey ?? null;
    const changed = nextEndpoint !== endpoint || nextKey !== apiKey;
    endpoint = nextEndpoint;
    apiKey = nextKey;
    if (adopting || !changed) return;
    resetting = true;
    try {
      api.dispatch(browserApi.util.resetApiState());
      api.dispatch(browserShellApi.util.resetApiState());
      api.dispatch(browserShellScopeChanged());
    } finally {
      resetting = false;
    }
  };
  return (next) => (action) => {
    if (resetting) return next(action);
    const state = api.getState() as RootState;
    adopt(state.config);
    if (isStaleShellAction(state, action)) return undefined;
    if (isAction(action)) adopt(configReducer(state.config, action));
    const result = next(action);
    adopt((api.getState() as RootState).config);
    return result;
  };
};
