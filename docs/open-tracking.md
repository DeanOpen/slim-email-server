# See whether your mail was opened

**Off by default.** With it on, a message you send can carry an invisible image
of one pixel. When the recipient's mail app loads it, Slim Email shows "Probably
opened" with the time. For that, mail apps everywhere must be able to load the
image, so it needs a small public address of its own. This page shows two ways
to give it one.

**Untested so far** with real routers, tunnels and mail services.

## Before you turn it on

- It is a guess. Apple Mail and others load images in advance, so a message can
  count as opened that nobody read. People who block images never show up. With
  several recipients you can't tell who it was.
- In some countries you need the recipient's consent. Ask first if unsure.
- The server keeps when a message was first and last opened and how often. It
  never keeps an address, a place or the kind of device.
- The provider or tunnel in front of the image does see those addresses.
- The address of the image stands in every tracked message, and its certificate
  is listed publicly. Choose a name that says nothing about you.

## What becomes public

Only the image. It has a port of its own, `8789`, which answers nothing else and
which only programs on the same machine can reach. Your mail stays on the main
port, `8787`.

> **Never forward the main port `8787` for this**, and don't point a tunnel for
> this at it or at `8788`. Leave `SLIM_EMAIL_ALLOW_INTERNET` as it is.

## Choose a way

| | Good for | You need |
| --- | --- | --- |
| [A tunnel](#1-a-tunnel) | most people with a server at home | an account with a tunnel service |
| [A port in your router](#2-a-port-in-your-router) | those who want nobody in between | a domain, and an internet address of your own |

Both are for a server in Docker on Linux, in the folder with its `compose.yaml`.
A server that the app runs on your own computer can't do this yet, and neither
can one in Docker Desktop.

## 1. A tunnel

A small program on your server connects out to a service, which passes requests
for the image back. Your router stays closed, and it works when your provider
[shares one address](#does-your-provider-share-one-address) among customers.

With **Cloudflare Tunnel**, which needs a domain at Cloudflare:

1. In the Cloudflare dashboard, open *Networking*, *Tunnels*, and create a
   tunnel. It shows a command with a long token. Keep the token secret.
2. Start the program on your server, with your token:

   ```
   docker run -d --name slim-email-tunnel --restart unless-stopped --network host cloudflare/cloudflared:latest tunnel --no-autoupdate run --token <TOKEN>
   ```

3. In the tunnel's *Routes*, add a *Published application*. Choose a name, such
   as `img.example.com`, and as the service enter exactly `http://127.0.0.1:8789`.
4. Add this line to the file `.env` beside `compose.yaml`:

   ```
   SLIM_EMAIL_OPENS_URL=https://img.example.com
   ```

5. Run `docker compose up -d`.
6. [Check it](#check-it).

With **Tailscale Funnel**, which needs no domain: install Tailscale on the
server, run `sudo tailscale funnel --bg 8789`, use the address it shows in step 4,
then go on with step 5. That address holds your machine's and network's name.

With **another service**: point it at `http://127.0.0.1:8789`, over https to the
outside. If it can hold requests back until a person logs in or clicks something,
turn that off for this name: mail apps can't.

## 2. A port in your router

Requests then come straight to your home. A small web server, Caddy, takes them,
gets the certificate and renews it by itself. Behind it is only the image.

Names in routers differ. Look for the words in *italics*, or search the web for
your router's model and "port forwarding".

### Does your provider share one address?

Some providers put many customers behind one address (called CGNAT). Then nobody
can reach your router from outside, and this way can't work.

1. Open your router's page, often `http://192.168.1.1` or `http://192.168.0.1`,
   and find its internet address: *Status*, *Internet* or *WAN*, *IPv4 address*.
2. On a device at home, without a VPN, search the web for "what is my IP".
3. Compare the two:
   - **The same:** the address is yours. Go on.
   - **Different, or the router's begins with `100.64` to `100.127`:** your
     provider shares it. Ask for a public IPv4 address, which can cost extra, or
     take [a tunnel](#1-a-tunnel).
   - **The router's begins with `10.`, `172.16` to `172.31`, or `192.168.`:** the
     same, or you have two routers in a row. With two, forward the port in both,
     or set the first to *bridge mode*.

Some providers also block port 443 to homes. If all else is right and the check
still fails, ask them, or take a tunnel.

### Set it up

1. **Give the server a fixed address at home.** In the router, look for *DHCP
   reservation*, *Static lease* or *Address reservation*, pick the server and
   save. Note its address, such as `192.168.1.20`.
2. **Point a name at your home.** At the company where your domain is, add an *A
   record*, such as `img.example.com`, with your internet address. If that
   address changes now and then, use *dynamic DNS*: many routers have it built in
   under that name, and keep the record up to date. Don't add an *AAAA record*.
3. **Make the web server's settings.** Beside `compose.yaml`, create a file
   `Caddyfile` with your name in it:

   ```
   {
       auto_https disable_redirects
   }
   img.example.com {
       reverse_proxy 127.0.0.1:8789
   }
   ```

   and a file `compose.override.yaml`:

   ```yaml
   services:
     opens:
       image: caddy:2
       restart: unless-stopped
       network_mode: host
       volumes:
         - ./Caddyfile:/etc/caddy/Caddyfile:ro
         - caddy:/data
   volumes:
     caddy:
   ```

   Port 443 of the machine must be free. If a web server runs there already, add
   the name to that one instead.
4. **Tell the server its address.** Add this line to `.env`:

   ```
   SLIM_EMAIL_OPENS_URL=https://img.example.com
   ```

5. **Open the machine's firewall**, if it has one, for TCP port 443 only. With
   ufw: `sudo ufw allow 443/tcp`.
6. **Forward the port in the router.** Look for *Port forwarding*, *Virtual
   server* or *NAT*, and add one entry:

   | Field | Value |
   | --- | --- |
   | Protocol | TCP |
   | External port, or WAN port | `443` |
   | Internal address, or device | your server, `192.168.1.20` |
   | Internal port | `443` |

   Nothing else: not `8787`, not `8788`, and no *DMZ* or *exposed host*, which
   would open everything. If the router uses 443 for its own page from outside,
   turn that *remote management* off.
7. Run `docker compose up -d`, and wait a minute for the certificate.
8. [Check it](#check-it).

## Check it

1. In Slim Email, open the settings for open tracking and choose **Test my
   address**.
2. If it works, turn on your phone's mobile data, turn off its Wi-Fi, and open
   `https://<your name>/o/test.gif`. An empty page without a warning is right. Then
   open `https://<your name>/`: it must show an error, "not found". If you see
   anything of your server there, undo the last step at once.
3. Send a message with tracking on to another address of yours, and open it in
   another app.

| The test says | What to do |
| --- | --- |
| It works | Done. |
| No address | `SLIM_EMAIL_OPENS_URL` isn't set, or the server hasn't started again since. |
| Not reachable | Try step 2 with your phone first. Some routers don't let a machine at home reach its own public address, and then it works from outside although this test fails. Otherwise check the name, the port forwarding, the firewall and [your address](#does-your-provider-share-one-address), or whether the tunnel runs. |
| Wrong certificate | Mail apps would refuse it too. See `docker compose logs opens`. The server's own certificate, made for your devices, can't be used for this. |
| Something else answers | The name leads to another program or a login page, or to another server. Look at the service address in the tunnel, or at the internal address in the router. |

## Turn it off again

Turning the switch off in Slim Email stops it for new mail. To close the address
too, remove `SLIM_EMAIL_OPENS_URL` from `.env`, the entry in the router or the
tunnel, and the web server, then run `docker compose up -d --remove-orphans`.
Opens of older messages are no longer noticed then.
