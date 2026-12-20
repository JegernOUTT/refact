#!/usr/bin/env node
// Stdio-only voice peer for the isolated live harness. Echo what the engine
// actually sent us as a caption; never make an account, network or audio call.
const { createInterface } = require("node:readline");
const { strict: assert } = require("node:assert");

const args = process.argv.slice(2);
assert.deepEqual(args.slice(0, 3), ["app-server", "--listen", "stdio://"]);
const config = { chatgpt_base_url: "https://chatgpt.com/backend-api/" };
for (let i = 3; i < args.length; i += 2) {
  assert.equal(args[i], "-c");
  const option = args[i + 1];
  const eq = option.indexOf("=");
  const [section, field] = option.slice(0, eq).split(".");
  const value = JSON.parse(option.slice(eq + 1));
  if (field) (config[section] ??= {})[field] = value;
  else config[section] = value;
}

const threadId = "voice-fixture";
const send = (msg) => process.stdout.write(`${JSON.stringify(msg)}\n`);
const notify = (name, fields) =>
  send({ method: `thread/realtime/${name}`, params: { threadId, ...fields } });
const sdp = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n";
createInterface({ input: process.stdin }).on("line", (line) => {
  const { method, id, params, result } = JSON.parse(line);
  const respond = (body) => send({ id, result: body });
  switch (method) {
    case "initialize":
      return respond({ userAgent: "fixture" });
    case "initialized":
      return;
    case "config/read":
      return respond({ config });
    case "account/read":
      return respond({ account: { type: "chatgpt" } });
    case "thread/start": {
      const { cwd, ephemeral, approvalPolicy, environments } = params;
      assert.equal(params.sandbox, "read-only");
      assert.equal(params.dynamicTools[0].name, "refact_task");
      const modelProvider = config.model_provider;
      return respond({
        cwd,
        modelProvider,
        approvalPolicy,
        sandbox: { type: "readOnly", networkAccess: false },
        instructionSources: [],
        runtimeWorkspaceRoots: [],
        thread: { id: threadId, cwd, modelProvider, ephemeral, environments },
      });
    }
    case "thread/realtime/start":
      assert.equal(params.threadId, threadId);
      assert.equal(params.transport.sdp, sdp);
      respond({});
      notify("sdp", { sdp });
      notify("started", { version: "v3" });
      return send({
        method: "item/tool/call",
        id: 47,
        params: {
          threadId,
          turnId: "turn",
          callId: "call",
          tool: "refact_task",
          arguments: { text: "Report automation status" },
        },
      });
    case undefined:
      assert.equal(id, 47);
      assert.equal(result.success, true);
      assert.equal(result.contentItems.length, 1);
      return notify("transcript/delta", {
        role: "assistant",
        delta: result.contentItems[0].text,
      });
    default:
      throw new Error("Unexpected voice RPC");
  }
});
