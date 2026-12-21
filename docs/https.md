# Connect to Refact over HTTPS

`refact`, `refact-lsp --http-port 8001 --workspace-folder .` and `refact daemon` default to **local only**.
They keep HTTP on `127.0.0.1` for IDEs and local administration. In a second terminal
in the project folder, run `refact https status` for both URLs. Open **Local HTTP**
on the host. On another device, use the **Browser** URL after verifying the CA.

**Upgrading?** Check `bind` and `--http-host` before starting. A standalone LAN bind opts into LAN
HTTPS. A daemon LAN bind without credentials or multi-user mode remains local
until you explicitly enable remote access.

**Pair only your own trusted browsers.** Approval grants **full host-owner access**,
including files and tools that can run commands as the host user. On the daemon it
covers **all projects**. For other people, use [multi-user accounts](multiuser.md)
instead. Restrict the port to a trusted LAN with your firewall. Never expose it to
the Internet. Refact does not change firewall rules, DNS or system trust stores.

## 1. Turn on LAN access on the host

As the local owner, choose either method. Both enable LAN HTTPS and **mDNS discovery**
without a restart and save the change. You can turn discovery off separately in Settings.

- **Browser:** open **Settings → General → Network access** in the project, or
  **Settings → Network access** on the daemon dashboard. Turn on **HTTPS**, then
  **Remote access**.
- **CLI:** run `refact https enable`. The CLI targets the standalone server in the
  current folder, otherwise the daemon. Append `--daemon` or `--port 8001` to any
  `refact https` command to select the daemon or a specific **local HTTP** port.
  Only `enable` can start a missing daemon. For `refact-lsp` without an initial
  workspace, specify `--port 8001` (or your actual port); live settings and
  device grants for such sessions do not carry over after restart.

Use **Copy HTTPS link** or **Show link QR code** for the ordinary browser address.
It grants no access.
Use the exact `.local` hostname and current port, not the LAN IP. If mDNS is off
or unavailable, map that name to the host in trusted local DNS.

### Stable ports for manually started engines

```sh
refact-lsp --http-host 0.0.0.0 --http-port 8001 --lsp-port 8002 --workspace-folder .
```

This advertises `https://<hostname>.local:8001/`. The VS Code debug client can still
use `http://127.0.0.1:8001/` (including cleartext HTTP/2) and LSP on `8002`.
Only direct loopback connections can use the HTTP API. With LAN access on, HTTP
bookmarks for `/` or `/index.html` at the advertised `.local` name or the exact
LAN IP you connected to redirect to the `.local` HTTPS URL on the same port.
Hash-based chat links keep their fragment. Bookmark HTTPS directly. Never
send credentials, pairing links or API requests over LAN HTTP.

To put local HTTP on another port, add `--local-http-port 18001`. Now use
`refact https status --port 18001` on the host. Clients expecting HTTP on `8001`
need the default shared port, or set `--http-port 8443 --local-http-port 8001`.
The same options work with `refact worker` when started without a daemon.
Normal VS Code and JetBrains sessions still use the daemon's loopback HTTP port.

## 2. Trust the host once per client

1. On the host, choose **Download public CA** or use the local download URL from
   `refact https status`. Transfer only the public certificate (`refact-ca.crt`,
   also stored as `tls/ca.der`) over a trusted channel such as SSH.
2. Before trusting it, compare its full SHA-256 fingerprint with the one shown on
   the host (**Copy fingerprint**). Ignore colons and letter case. For a DER file:

   ```sh
   openssl x509 -inform DER -in refact-ca.crt -noout -fingerprint -sha256
   ```

3. If it matches, install the certificate as a trusted root for websites in the
   client OS or browser. On iOS, enable full trust for the installed root. Restart
   the browser if needed. **Never bypass a certificate warning** or trust a root
   based only on a network download. Trust verifies the host; it doesn't sign you in.

## 3. Pair your browser

1. **Host:** choose **Create pairing link** or run `refact https pair`. The single-use
   invitation expires after five minutes. Keep the link and QR code private. Hiding
   the invitation does not cancel it. Pair directly over HTTPS, not through a proxy.
2. **Device:** scan the QR code or open the link from **Copy pairing link** in the
   browser you'll use. Enter a device name, choose **Request pairing** and keep the
   page open.
3. **Host:** compare **all six digits** on both screens. If they match, check the
   confirmation box and choose **Approve**. Choose **Reject** for unexpected requests
   or mismatches.
   From the CLI run `refact https status` for the pending ID, then
   `refact https approve <id> <code>` or `refact https reject <id>`.
4. **Device:** choose **Open Refact**. Return using the ordinary HTTPS link in the
   same browser profile. The secure device cookie lasts up to 365 days. If you clear
   it, pair again. No daemon username or password is needed for pairing.

## Revoke access or go local

| On the host, in Network access | CLI equivalent |
| --- | --- |
| Find the device under **Paired devices** → **Revoke** → **Confirm revoke** | `refact https status` for the device ID, then `refact https revoke <id>` |
| Turn off **Remote access** (also stops discovery), keeping local HTTPS | `refact https enable --local-only` |
| Turn off **HTTPS**, LAN access and discovery | `refact https disable` |

Turning off HTTPS never exposes HTTP on the LAN. Use the local HTTP URL to reconnect.
Disabling remote access is not revocation. Revoke lost devices separately; account
sessions and passwords are independent credentials.

## Passwords and Voice

- **Standalone:** On first HTTPS startup, Refact generates an owner password for
  username `refact` in `~/.config/refact/tls/owner-password`. Read it privately on the
  host for password sign-in. Never put credentials in URLs, shell arguments or chat.
- **Daemon:** Basic authentication is optional. If needed, configure a username and
  strong, unique password in the local dashboard. Credential changes may restart the
  daemon.
- **With accounts enabled:** open `/?owner` at the HTTPS root for the owner password
  prompt (daemon requires configured credentials). Browsers can cache Basic credentials;
  use a dedicated profile.
- **Voice Calls:** open the chat over trusted native HTTPS as an owner and allow
  microphone access. A signed-in admin is not an owner. Remote signaling requires
  an exact same-origin request; forwarded headers don't count as TLS. Browser and
  provider support, transcription and model permissions still apply.

## Set startup defaults or a fixed port

Merge the keys you need into `~/.config/refact/server.yaml` for standalone, or
`~/.config/refact/daemon.yaml` for `refact daemon` and `refact --background`
(daemon directory override: `REFACT_DAEMON_DIR`). Restart after hand-editing YAML.

```yaml
bind: 127.0.0.1
https:
  enabled: true
  port: 0
  certificate: auto
```

- A nonzero standalone `--http-port` (`-p`) sets the HTTPS port ahead of `https.port`.
  Otherwise `https.port: 0` picks a free port, which can change. `refact` with no
  arguments chooses ports automatically by default. For the daemon, `--port` is
  still the local HTTP port (default `8488`); set a distinct `https.port` for a stable URL.
  `https.enabled: false` keeps only local HTTP for clients. It doesn't disable the
  [daemon's private worker TLS](../refact-agent/engine/README.md#refact-daemon).
- Live settings for standalone servers are saved per workspace in
  `~/.config/refact/network-standalone-<id>.yaml`. They override the startup defaults
  until you change those defaults. Daemon changes update `daemon.yaml`; enabling
  remote access sets `paired_lan: true` so credentials are optional after restart.
- An explicit `--http-host` on `refact-lsp` overrides the default `bind`. Use `127.0.0.1` or
  `::1` for local HTTPS. `0.0.0.0` listens on all IPv4 interfaces. `mdns.enabled`
  controls discovery, not access. A busy port or invalid CA never triggers a
  fallback to plaintext LAN access.
- `auto` is the only certificate mode. Servers sharing the same `tls/` directory
  reuse the local certificate authority (CA) for about 10 years. Refact renews active
  server certificates (valid up to 180 days) automatically before expiry. They cover
  the advertised name, `localhost`, `127.0.0.1` and `::1`. Restart after a hostname change.
- Keep `tls/` private (Unix: directory `0700`, files `0600`; Windows: user-only
  profile). **Never transfer or install `ca.key`.** A stolen key can impersonate
  sites on trusting clients. If the CA is incomplete, restore the original pair.
  For compromise or expiry, stop the servers, remove the old root from all clients,
  securely retire the old `tls/` directory and repeat setup.
