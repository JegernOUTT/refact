export const MAX_VARIANT_BYTES = 512;

function base64Url(bytes: Uint8Array): string {
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  return btoa(binary)
    .replace(/\+/g, "-")
    .replace(/\//g, "_")
    .replace(/=+$/, "");
}

export function encodeVariant(
  kind: string,
  params: object,
): string | undefined {
  const json = JSON.stringify(params);
  const variant = `${kind}-${base64Url(new TextEncoder().encode(json))}`;
  return variant.length <= MAX_VARIANT_BYTES ? variant : undefined;
}
