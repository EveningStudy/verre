# Remote access

The computer running Verre hosts every agent session. Open **Settings → Remote access** on the host and pick a connection method. Paired browsers can browse threads, send or steer prompts, answer approval requests, view read-only diffs and files inside known project folders, and remove a manually added project that has no sessions.

Agent sign-in, launch configuration, external apps, voice model setup and managing pairings stay on the host. On a headless host, do them [through an SSH tunnel](#managing-a-headless-host). See [SECURITY.md](../SECURITY.md) for the full boundary list.

## Basics

- **Host sign-in:** if an agent asks for sign-in, complete it on the host and click **Check now** in the remote browser.
- **Persistent vs. one-tab pairing:** leave **Remember this browser** checked to reconnect from new tabs, or uncheck it on a shared device to keep the session in the current tab only. Give each device its own pairing so you can revoke one without affecting others.
- **Disconnect resilience:** drafts, file mentions, and pending send receipts stay intact across page reloads; images remain in the current page. If a send cannot be confirmed after a host restart or drop, Verre avoids duplicate sends and offers **Send anyway**.
- **Background host:** in the desktop app, under **Settings → General**, enable **Keep running when the window closes** so closing the window keeps the core online for paired devices, and **Start at sign-in** to have Verre waiting in the tray after the computer starts. Use **Quit** in the tray or menu bar to shut down.
- **Resume at launch:** remote access starts turned off. Turn on **Resume remote access at launch** under Settings → Remote access to have Verre restart it the same way when it was on as Verre last quit. Right after sign-in Verre retries for about a minute while Tailscale or Wi-Fi comes up; if it still fails, the reason appears under the switch. Stopping remote access yourself means it stays off next time.

## Tailscale Serve

Tailscale puts your devices on a private network (a *tailnet*) that works across Wi-Fi, mobile data, and NAT without opening router ports. The free personal plan is enough. Settings → Remote access shows these steps until it detects the first two are done, and rechecks when you switch back to Verre.

1. **Both devices on one tailnet.** Install Tailscale from [tailscale.com/download](https://tailscale.com/download) on the computer running Verre and on your phone (App Store or Google Play), and sign in to the same account on both. Keep the phone's Tailscale VPN switched on while you use Verre remotely.
2. **HTTPS certificates.** In the [admin console's DNS page](https://login.tailscale.com/admin/dns), turn on **MagicDNS** (on by default for new tailnets) and, under **HTTPS Certificates**, click **Enable HTTPS**. This is a one-time setting for the tailnet; it publishes your machine names in the public certificate transparency log. *(If you prefer not to enable MagicDNS or HTTPS certificates, you can still reach Verre over your Tailscale `100.x.x.x` IP directly via [Local or private network](#local-or-private-network) below, over plain HTTP without mobile voice input or push notifications.)*
3. **Start and pair.** In Verre, click **Start Tailscale Serve**, then **Pair a device**. On the phone, scan the QR code (or open the copied link, or visit the shown `https://<machine>.<tailnet>.ts.net:8443` address and enter the code). The code works once and expires in 10 minutes.

Verre serves over HTTPS port `8443` and leaves any existing service on that port untouched. Stopping remote access or quitting Verre tears down its Serve entry. Previously paired devices reconnect automatically once Serve is started again.

If pairing times out while the host already enrolled the device, click **Connect** again with the same code and device name to recover the session.

## Local or private network

For a phone on the same Wi-Fi, Ethernet, or a private overlay VPN such as Tailscale (without MagicDNS) or ZeroTier. When more than one private/VPN interface is available, pick the interface you want next to **Local or private network**, click **Start**, then **Pair a device**, and scan the code with the phone.

- The connection is plain HTTP and **not encrypted by Verre**: use it only on networks you trust (such as home Wi-Fi or a private encrypted VPN like Tailscale/ZeroTier). The pairing code still keeps other devices from taking control.
- Phone browsers allow the microphone and Web Push only over HTTPS, so voice input and push notifications are unavailable over plain HTTP.
- Verre lists only active private RFC 1918 (`10.x`, `172.16–31.x`, `192.168.x`) and recognized VPN overlay (`100.64.0.0/10` on Tailscale/ZeroTier/WireGuard) IPv4 interfaces and binds only the single chosen address (never `0.0.0.0`, a public IP, or an unrecognized carrier CGNAT address; same port as the desktop app when free). Windows asks about the firewall the first time; allow private networks.
- If the computer's address changes (another Wi-Fi network, a new DHCP lease), stop and start access again on the new interface, and reopen the new address on the phone. **Resume remote access at launch** brings access back only at the exact address it was turned on at.
- A phone paired over plain HTTP works only there. To use Tailscale Serve or an HTTPS reverse proxy from it, pair it again over that connection.

## Your own HTTPS reverse proxy

Point a private DNS name with a trusted TLS certificate at your reverse proxy, and forward HTTP plus WebSocket upgrades (`/api/ws`) to the loopback address shown in Settings. Keep the browser's `Host` header intact and let the proxy set `X-Forwarded-For`.

Minimal Caddy config:

```caddyfile
verre.example.net {
    tls /path/to/fullchain.pem /path/to/key.pem
    reverse_proxy 127.0.0.1:47600
}
```

Enter `https://verre.example.net` under **HTTPS reverse proxy**, click **Start**, and pair your client.

For unattended or headless use:

```sh
verre serve --port 47600 --remote-url https://verre.example.net
```

The Linux CLI on the Releases page is statically linked (`verre-cli-linux-x64`, `verre-cli-linux-arm64`), so the same file runs on Debian, Ubuntu, RHEL, Alpine and minimal container images. Install the system CA certificates (`apk add ca-certificates` on Alpine) so the update check can reach GitHub. Voice input is not available in this build.

To keep the desktop app on a fixed loopback port across restarts, set `"port": 47600` in `~/.verre/config.json`. Desktop launches start with remote access turned off; once you click **Start** again with the same URL, already paired devices reconnect.

## Control another host from the desktop app

The desktop app can show another machine's Verre in the same window: a cloud server, or a second computer. The agents, projects and threads stay on that machine; nothing is copied to yours.

1. **On the other machine**, turn on remote access over HTTPS (Tailscale Serve or your own proxy) and make a code: run `verre pair --manage`, or expand **Host management** under pairing in its Settings.
2. **On your computer**, open **Settings → Remote access → Other hosts**, enter the machine's address and the code.
3. **Switch** with the host menu at the top of the sidebar, or by searching the host's name in the command palette. The menu appears once a host is saved.

While another host is shown:

- Threads, projects, agents, model choices and storage belong to that host. Appearance, shortcuts, voice input and how alerts reach you belong to your computer. Settings marks which is which.
- Drafts and the last open thread are kept for each host separately.
- Actions that need the files on your own disk, such as opening a folder in an external editor, are hidden.
- Threads that finish or need you on the hosts you are not looking at still alert you, and each alert names its host.
- If a host cannot be reached, Verre says so and keeps trying. It never switches to another host by itself. Closing Verre on your computer does not stop work on the host.

Both sides need a compatible version, 0.7.13 or later. When they do not match, Verre says so and can open the host's own page in a separate window until you update.

**Phones connect to each host directly.** Open the host's own address on the phone and pair it there. A phone paired with your computer sees only your computer and cannot reach the hosts saved on it.

**Regular or management code.** A regular code is enough to chat. A management code also lets the device browse host directories, add projects, enable or disable agents, change the idle time, notifications and automatic titles, and update Verre on the host. Adding a project makes it available to **all** paired devices, and automatic titles use the host agent's quota. Give a management code only to a device you trust; it requires HTTPS. Existing pairings keep their original permissions: to change them, revoke the pairing and pair again with a new code.

## Managing a headless host

A Linux server on your tailnet needs no domain name. Let Tailscale serve Verre's port, and give Verre the resulting address:

```sh
sudo tailscale serve --bg --https=8443 47600
verre serve --port 47600 --remote-url https://<machine>.<tailnet>.ts.net:8443
```

To pair a device while Verre is running, run this as the same user on the server:

```sh
verre pair            # threads, approvals and read-only files
verre pair --manage   # also projects and agent settings
```

It prints the address, a link and a code that works once within 10 minutes.

To keep Verre running after you log out, use a systemd user service, `~/.config/systemd/user/verre.service`:

```ini
[Unit]
Description=Verre

[Service]
ExecStart=%h/.local/bin/verre serve --port 47600 --remote-url https://<machine>.<tailnet>.ts.net:8443
Environment=PATH=%h/.local/bin:/usr/local/bin:/usr/bin:/bin
Restart=on-failure

[Install]
WantedBy=default.target
```

```sh
systemctl --user enable --now verre
sudo loginctl enable-linger "$USER"
```

Agents are found on that `PATH`. Sign in to each agent once in a terminal on the server.

### Updating a headless host

The Linux CLI from the Releases page, 0.8.1 or later, can replace itself. Keep it in a folder its own user can write to, such as `~/.local/bin`; a copy in `/usr/local/bin` that belongs to root has to be updated by hand.

- **By hand:** switch to the host in the desktop app, or open it from a device paired with a management code, and choose **Settings → About → Install & restart**.
- **Automatically:** turn on **Update automatically** there. It is off by default, and each computer has its own switch.

An automatic update waits until nothing is running, no question is waiting for an answer, no message is queued, and nobody has used Verre on that host for 10 minutes (30 while one of its windows is on screen). Either way Verre checks the download against its release key, starts the new binary once to see that it runs there, and only then replaces the old one, which stays next to it as `verre.old`. It restarts inside the same process, so systemd sees no exit. Each version is tried automatically at most once; what happened is in `~/.verre/logs/core.log`.

To go back, stop Verre, rename `verre.old` to `verre`, and start it again.

For the host-only actions, use an SSH tunnel. A browser on the host's own loopback address counts as the computer running Verre, so an SSH tunnel to the port given to `verre serve --port` gives a laptop full local access:

```sh
ssh -L 47600:127.0.0.1:47600 you@host
```

Then open the link that `verre serve` printed at startup (`http://127.0.0.1:47600/#token=…`) in the laptop's browser; with a different local port, change only the port. The token stays the same across restarts, so a service manager's log keeps a working copy. Treat the link like a password: it grants full local access.

## Installing it as an app

Over Tailscale Serve or your own HTTPS proxy, a phone can install Verre as an app that opens full screen without the browser bar: in Safari tap **Share → Add to Home Screen**; in Chrome on Android tap **⋮ → Add to Home screen** (or **Install app**).

- The app is named after its host, for example **Verre · my-server**, so several hosts stay apart on the home screen.
- The icon opens the same paired session in Chrome. On iPhone and iPad the home-screen app keeps its own storage, so pair it once more from inside the app.
- Over the plain-HTTP local network connection, browsers only add a shortcut that opens in the browser.
- On a laptop, Chrome and Edge install the same page as an app (**⋮ → Install** or the install icon in the address bar), with its own window and push notifications. The desktop app can also [control another host](#control-another-host-from-the-desktop-app).

### Notifications on the phone

Turn on **Settings → Notifications → Notifications on this device** on the phone to hear about threads that finish, need you or fail while Verre is not open there. On iPhone and iPad this works only in the home-screen app (iOS 16.4 or later). Which events count follows the notification settings on the computer.

- Messages travel through the browser's own push service (Apple, Google, Mozilla or Microsoft). Each one is encrypted for that browser, so the service sees only that a message was sent, when, and its size. It contains the thread title, a short status and the host's name.
- A device that has Verre on screen receives nothing. Turning the switch off, revoking the device, or blocking notifications in the browser stops them.
- The local network connection cannot use push, because browsers require HTTPS for it.

## Disconnecting devices

- **Stop remote access** closes active remote sessions and invalidates the current pairing code, while keeping paired devices registered.
- **Revoke** deletes a device's session token so it must pair again (a remote browser can also revoke itself).
- Verre binds `127.0.0.1`, plus the private LAN address only while local network access is on; reachability otherwise stays bounded by your tailnet or private proxy ACLs.
