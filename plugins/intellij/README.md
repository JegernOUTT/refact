# Refact JetBrains Plugin

This JetBrains plugin is part of the [JegernOUTT/refact](https://github.com/JegernOUTT/refact) monorepo.

## Refact in JetBrains Air

**Settings → Tools → Refact.ai** has a **JetBrains Air** row that adds Refact to the agents of Air and AI Assistant,
repairs the entry or removes it. The same actions are in Find Action. **Open Refact Chat by Link** opens a chat in the
Refact panel. See [Refact in JetBrains Air, Zed and Xcode](../../docs/acp.md).

The plugin does not edit `acp.json` itself. It runs `refact acp setup`. Air is an optional dependency that only tells
whether Air is there. Its classes are internal API and must not be used.

## Development

```bash
cd plugins/intellij
./gradlew check
```

The CI-built plugin bundles the `refact-chat-js` UI webview, while the `refact` engine is downloaded on first run from GitHub Releases by the runtime resolver. For local development, `update-dependencies.sh` can still stage a debug engine binary for `runIde`.

## Repository history

This code was migrated from the archived standalone JetBrains plugin repository. Historical releases and tags remain available there for reference.

## Issues

Please report issues in the monorepo: <https://github.com/JegernOUTT/refact/issues>.
