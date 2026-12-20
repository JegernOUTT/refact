# HTTPS and Voice on a trusted LAN

HTTPS is opt-in. It gives browsers a secure context for microphone access without a
reverse proxy or a browser security override. It does **not** sandbox Refact: an
owner can run tools as the host user. Restrict access to trusted devices and use a
firewall. Do not forward these ports to the Internet.

## 1. Choose one server

Merge these keys into **one** file, then restart that server. Do not overwrite other
settings. `bind: 0.0.0.0` deliberately exposes the TLS listener on all IPv4 interfaces;
keep `127.0.0.1` for a host-only trial. Enabling mDNS alone never enables LAN access.

```yaml
bind: 0.0.0.0
mdns:
  enabled: true
https:
  enabled: true
  port: 8443
  certificate: auto
```

- **Standalone** (`refact` in the project, or `refact-lsp --http-port 8001`):
  use `~/.config/refact/server.yaml`. An explicit `--http-host` overrides `bind`.
  Without an explicit bind, the normal host default applies. The standalone server
  creates a random owner password in `~/.config/refact/tls/owner-password`; the
  username is `refact`. Read the file privately on the host. Never put its contents
  in a URL, shell argument or chat.
- **Daemon** (`refact daemon --foreground` or `refact --background`): use
  `~/.config/refact/daemon.yaml` (under `REFACT_DAEMON_DIR` if set). Configure the
  daemon's existing LAN username and strong unique password in the local dashboard
  or set `auth.enabled: true`, `auth.username` and `auth.password` in the private
  file before restarting. Without configured credentials or multi-user mode, the
  daemon falls back to loopback. An explicit daemon token also works for API clients;
  use the username/password option for the browser. `refact --status` shows the UI
  and project URLs. Managed workers never load `server.yaml` or start TLS.

The HTTP port stays on `127.0.0.1` for IDEs, local clients, and worker callbacks
(default daemon port `8488`; standalone uses `--http-port` or prints its local URL).
Only TLS uses the network bind. The two ports must be distinct. A busy HTTPS port or
broken CA stops startup instead of opening a plaintext LAN listener. `certificate: auto`
is the only certificate mode. If you run both servers, use different HTTPS ports.
`https.port: 0` selects an available port on each start. Use a native IPv4 or IPv6
address, not an IPv4-mapped IPv6 address. For loopback, bind `127.0.0.1` or `::1`
and open the printed loopback URL; Refact does not advertise a loopback TLS listener.

## 2. Trust the public CA once per client

1. On the **server**, download `http://127.0.0.1:8001/refact-ca.crt` (substitute the
   actual local port) or copy `tls/ca.der` beside the configuration file. These are
   the same public DER certificate. The download is also available at the HTTPS root
   path `/refact-ca.crt`, including on the daemon, without a login.
2. Transfer the certificate to the client over a trusted channel, such as SSH.
   Compare its SHA-256 fingerprint with the value on the host **before** trusting it:
   `openssl x509 -inform DER -in refact-ca.crt -noout -fingerprint -sha256`.
   Never trust a CA solely on the basis of an unauthenticated network download.
3. Import it into the client OS or browser's trusted certificate authorities for
   website authentication. On iOS, enable full trust for the installed root. Restart
   the browser if necessary. Refact never modifies your trust store. **Do not install
   or transfer `ca.key`**. A stolen CA key can impersonate sites on trusting clients;
   not all trust stores enforce root name constraints. Keep the entire `tls/` directory
   private (Unix: `0700`, files `0600`; on Windows use a user-only profile directory).

## 3. Connect and verify

Open `https://<hostname>.local:8443/` using the advertised hostname, not the LAN IP.
Refact keeps its existing DNS label (for example, `dev.example` becomes
`dev-example.local`). The `_refact-lsp._tcp.local.` service advertises the HTTPS
port and `scheme=https`.
The client and network must support mDNS; otherwise map that exact name to the host
in trusted local DNS. The certificate also covers `localhost`, `127.0.0.1` and `::1`.
For a command-line check, use `curl --cacert refact-ca.pem https://<hostname>.local:8443/refact-ca.crt -o received.crt`
after converting with `openssl x509 -inform DER -in refact-ca.crt -out refact-ca.pem`.

Sign in at the browser's password prompt. With [multi-user mode](multiuser.md) on,
use `/?owner` at the HTTPS root to request the owner prompt instead of the normal
account sign-in page. On the daemon this requires a configured username and password.
Use a dedicated browser profile: browsers can cache Basic credentials. Close that
profile to end owner access. A signed-in admin is **not** a host owner.
Open the project and chat, start Voice and allow the site's microphone
permission. A trusted certificate alone does not grant access. Remote Voice Call
signaling requires an authenticated host owner, native TLS and an exact same-origin
request. A forwarded scheme header is not TLS. Existing transcription and model
permissions are separate. The browser and Voice provider must also support the call.

The server issues a fresh leaf certificate on startup (up to 180 days, in-memory key).
Restart before expiry or after a hostname change. The same local CA is reused across
restarts and by both servers sharing a config directory. Restore the original pair if
storage becomes incomplete. For compromise or CA expiry, stop the servers, remove the
old root from all clients, securely retire the old `tls/` directory and repeat setup.
To disable HTTPS, **first restore the loopback bind** (including any `--http-host`),
then set `https.enabled: false` and restart. Otherwise the original network HTTP
behavior resumes. IDE webviews and their default local links stay on HTTP; use the
advertised HTTPS URL instead of a manually configured IDE LAN browser host.
