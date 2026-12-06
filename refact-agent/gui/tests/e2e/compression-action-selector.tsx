import { createRoot } from "react-dom/client";
import { Provider } from "react-redux";
import { setUpStore } from "../../src/app/store";
import { Theme } from "../../src/components/Theme";
import { TrajectoryButton } from "../../src/components/Trajectory";
import { createChatWithId } from "../../src/features/Chat/Thread/actions";

const chatId = "compression-selector-fixture";
const store = setUpStore();
store.dispatch(createChatWithId({ id: chatId }));

const root = document.getElementById("root");
if (!root) throw new Error("Missing compression selector fixture root");
createRoot(root).render(
  <Provider store={store}>
    <Theme>
      <div style={{ position: "absolute", right: 12, bottom: 32 }}>
        <TrajectoryButton
          label="Rebuild context"
          initialTab="llm-compress"
          chatId={chatId}
        />
      </div>
    </Theme>
  </Provider>,
);
