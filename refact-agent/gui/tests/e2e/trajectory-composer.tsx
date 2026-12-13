import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";
import { setUpStore } from "../../src/app/store";
import { Theme } from "../../src/components/Theme";
import { ChatForm } from "../../src/components/ChatForm/ChatForm";
import { AbortControllerProvider } from "../../src/contexts/AbortControllers";
import { provideSessionPermissions } from "../../src/features/Auth/AuthGate/authPermissions";
import { createChatWithId } from "../../src/features/Chat/Thread/actions";
import { setThemeMode } from "../../src/features/Config/configSlice";

window.fetch = () => Promise.resolve(Response.json({}));
const store = setUpStore();
store.dispatch(createChatWithId({ id: "composer-test" }));
store.dispatch(setThemeMode(location.search === "?light" ? "light" : "dark"));
const root = document.getElementById("root");
if (!root) throw new Error("Missing test root");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <AbortControllerProvider>
        {provideSessionPermissions(
          {
            mode: "on",
            caller: {
              kind: "account",
              account: { id: "test", username: "Alice", role: "user" },
            },
          },
          <ChatForm onSubmit={() => undefined} />,
        )}
      </AbortControllerProvider>
    </Theme>
  </Provider>,
);
