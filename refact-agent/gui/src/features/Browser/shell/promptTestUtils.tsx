import { Theme } from "@radix-ui/themes";
import {
  combineReducers,
  configureStore,
  type Middleware,
} from "@reduxjs/toolkit";
import { render as renderPlain } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import type { PropsWithChildren, ReactElement } from "react";
import { Provider } from "react-redux";
import { browserShellApi } from "../../../services/refact/browserShellApi";
import { reducer as configReducer } from "../../Config/configSlice";

export function recordingStore(
  config: { apiKey?: string; lspPort?: number } = {},
) {
  const actions: unknown[] = [];
  const recorder: Middleware = () => (next) => (action) => {
    actions.push(action);
    return next(action);
  };
  const initial = configReducer(undefined, { type: "init" });
  const store = configureStore({
    reducer: combineReducers({
      config: configReducer,
      [browserShellApi.reducerPath]: browserShellApi.reducer,
    }),
    preloadedState: {
      config: {
        ...initial,
        ...(config.lspPort ? { host: "vscode" as const } : {}),
        ...config,
      },
    },
    middleware: (getDefaultMiddleware) =>
      getDefaultMiddleware({
        serializableCheck: false,
        immutableCheck: false,
      }).concat(browserShellApi.middleware, recorder),
  });
  return { store, actions };
}

export type RecordedStore = ReturnType<typeof recordingStore>["store"];

export function recordedWrapper(store: RecordedStore) {
  return function Wrapper({ children }: PropsWithChildren) {
    return (
      <Provider store={store}>
        <Theme>{children}</Theme>
      </Provider>
    );
  };
}

export function renderWithRecordedStore(
  ui: ReactElement,
  store: RecordedStore,
) {
  const view = renderPlain(ui, { wrapper: recordedWrapper(store) });
  return { ...view, user: userEvent.setup() };
}

export function everyString(value: unknown, seen = new WeakSet()): string[] {
  if (typeof value === "string") return [value];
  if (typeof value !== "object" || value === null || seen.has(value)) return [];
  seen.add(value);
  return Object.values(value).flatMap((item) => everyString(item, seen));
}

export function mentioning(actions: unknown[], ...secrets: string[]): string[] {
  return everyString(actions).filter((text) =>
    secrets.some((secret) => text.includes(secret)),
  );
}

export function shellApiActions(actions: unknown[]): unknown[] {
  return actions.filter(
    (action) =>
      typeof action === "object" &&
      action !== null &&
      "type" in action &&
      typeof action.type === "string" &&
      action.type.startsWith(browserShellApi.reducerPath),
  );
}
