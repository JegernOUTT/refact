import { randomBytes } from "node:crypto";
import type { Plugin } from "vite";

export const GUI_BUILD_ID_DEFINE = "__REFACT_GUI_BUILD_ID__";
export const GUI_BUILD_ID_PROPERTY = "--rf-build-id";
export const GUI_BUILD_ID_PLUGIN_NAME = "refact-gui-build-id";

const SAFE_BUILD_ID = /^[A-Za-z0-9._-]+$/;

function assetText(source: string | Uint8Array): string {
  return typeof source === "string"
    ? source
    : Buffer.from(source).toString("utf8");
}

export function guiBuildId(buildId = randomBytes(8).toString("hex")): Plugin {
  if (!SAFE_BUILD_ID.test(buildId)) {
    throw new Error(
      `Invalid GUI build id ${JSON.stringify(
        buildId,
      )}: only letters, digits, ".", "_" and "-" are allowed`,
    );
  }
  const declaration = `:root{${GUI_BUILD_ID_PROPERTY}:${JSON.stringify(
    buildId,
  )}}`;
  let generated = false;
  let carried = false;

  return {
    name: GUI_BUILD_ID_PLUGIN_NAME,
    apply: "build",
    enforce: "post",
    config: () => ({
      define: { [GUI_BUILD_ID_DEFINE]: JSON.stringify(buildId) },
    }),
    generateBundle(_options, bundle) {
      generated = true;
      for (const file of Object.values(bundle)) {
        if (file.type !== "asset" || !file.fileName.endsWith(".css")) continue;
        file.source = `${assetText(file.source)}\n${declaration}\n`;
        carried = true;
      }
    },
    closeBundle() {
      if (generated && !carried) {
        throw new Error(
          `${GUI_BUILD_ID_PLUGIN_NAME}: no CSS asset was emitted, so the build id cannot ship with the stylesheet`,
        );
      }
    },
  };
}
