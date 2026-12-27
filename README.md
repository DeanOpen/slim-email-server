# Slim Email server

Keeps your Slim Email mailbox running on a machine of your own: mail syncs, and
scheduled mail goes out, while your phone and computer are off. One server is
for one person.

> [!NOTE]
> This is the first version. Mail stays at your mail provider too, so you can go
> back at any time. Keep that copy.

**[Set it up step by step](docs/setup.md)**: choose a machine, connect your phone
and computer, move your mail, and what to do when something doesn't work.

## Start it

On a Linux machine with Docker, such as a Raspberry Pi:

```
curl -fsSL https://github.com/DeanOpen/slim-email-server/releases/latest/download/install.sh | sh
```

It shows a link and a QR code. Scan it in Slim Email on a phone in the same
network, or paste the link on a computer. Choose a login and a password, and write
down the recovery key it shows. There are no settings to fill in and no
certificate to get.

With your own `compose.yaml` instead, from the
[release page](https://github.com/DeanOpen/slim-email-server/releases/latest):

```
docker compose up -d
docker compose exec slim-email slim-email-server link
```

or with Docker alone and no file:

```
docker run -d --name slim-email --restart unless-stopped --network host --read-only --tmpfs /tmp --cap-drop ALL --security-opt no-new-privileges -v slim-email-data:/data -v slim-email-keys:/keys ghcr.io/deanopen/slim-email-server
docker exec slim-email slim-email-server link
```

**Docker Desktop** on a Mac or Windows PC works differently: containers live in a
hidden machine, so the server can't find this computer's address and sees every
visitor as a neighbour. Leave out `--network host`, and give the port and the
address yourself:

```
docker run -d --name slim-email --restart unless-stopped -p 8787:8787 -e SLIM_EMAIL_PUBLIC_URL=https://192.168.1.20:8787 --read-only --tmpfs /tmp --cap-drop ALL -v slim-email-data:/data -v slim-email-keys:/keys ghcr.io/deanopen/slim-email-server
```

Replace `192.168.1.20` with this computer's address. Never forward that port in
your router: the server couldn't tell strangers apart.

**On a rented container host** with one folder and no own network, see
[docs/runpod.md](docs/runpod.md), which holds for similar hosts too.

**On Cloudflare:** not possible yet. [cloudflare/](cloudflare/README.md) is an unfinished
experiment that has never run there, and no image is published for it.

## Update

```
docker compose pull
docker compose up -d
```

The data stays. To keep one version, put `SLIM_EMAIL_VERSION=1.2.3` in a file
`.env` beside `compose.yaml`; `1.2` gets only its fixes.

To check that an image was built from this source by the project's own workflow,
with the GitHub command line tool:

```
gh attestation verify oci://ghcr.io/deanopen/slim-email-server:1.2.3 --repo DeanOpen/slim-email-server
```

## Build it yourself

```
git clone --recurse-submodules https://github.com/DeanOpen/slim-email-server
cd slim-email-server
docker compose -f compose.yaml -f compose.build.yaml up -d --build
```

## Reinstalled Slim Email?

Your mail is still on the server. Make a link there and open it in the new app:

| Server | Command |
| --- | --- |
| Compose | `docker compose exec slim-email slim-email-server link` |
| Docker | `docker exec slim-email slim-email-server link` |
| Plain program | `slim-email-server link`, in the folder and with the settings it runs with |
| This computer | the app finds the server by itself; by hand: `slim-email-server host link` |

The link works once, for 10 minutes. Your other devices stay signed in. If the
old one was lost or stolen, add `--revoke-others` to sign out all of them, or find
it with `devices` and remove it with `revoke <device id>`.

Other ways back:

- A phone or computer that is still connected can make a link for the new one.
- `link --json` also shows the address and the certificate's fingerprint. With
  those, your login and password work too.
- Forgot the password? `reset-password`, run like `link`, makes a new one.

## What protects your mail

- **On the way:** always encrypted. The server makes its own certificate, the
  link carries its fingerprint, and the app accepts no other certificate.
- **Who can connect:** only devices in your home network, and only with a link
  or your password. The server never opens a port on your router and answers
  nobody from the internet unless you allow it.
- **On the disk:** everything is encrypted: mail, attachments, search index,
  passwords and logins.
- **Backups** made with `backup` are encrypted completely. Only your recovery
  key opens them.

**What it can't protect against:** someone who controls the running machine. The
server has to read your mail to sync, sort and send it, so whoever is
administrator there can read it too. Run it on a machine you trust.

The key that opens the data is kept on the same machine, so the server can start
by itself after a power cut. In Docker it is in the `keys` volume, apart from
the `data` volume. **Someone who takes the whole disk gets both.** Encryption
helps when only the data is taken, such as a copy of the `data` volume. Against a
stolen disk, use the system's disk encryption as well.

[docs/security.md](docs/security.md) has the details.

## The recovery key

The app shows it during setup and again until you confirm that you kept it.
After that nobody can show it, not even the server. It opens your backups when
the server is lost, so keep it away from the server: on paper or in a password
manager. If you lose it, make a new one on the server with
`slim-email-server new-recovery-key`; backups made before still need the old one.

## Back up and restore

```
docker compose stop
docker compose run --rm -T slim-email backup - > mail.backup
docker compose start
```

`restore` puts a backup into an empty data folder and asks for the recovery key:

```
docker compose run --rm -it -v "$PWD/mail.backup:/mail.backup:ro" slim-email restore /mail.backup
docker compose up -d
```

Restore into new volumes: on another machine, or after removing the old ones.
Messages that were still waiting to be sent when the backup was made are held
for you to check, because they may have gone out since.

## Away from home

Pick one of three. In all of them, settings go into a file `.env` beside
`compose.yaml`, one per line. After a change of address every device needs a new
link once.

None of this is for open tracking. That has its own small address:
[docs/open-tracking.md](docs/open-tracking.md).

### 1. A private network (the safest)

Your devices join a network of their own. Nothing is open to the internet.
WireGuard and similar work the same way; with Tailscale:

1. Install Tailscale on the server and sign in: `sudo tailscale up`.
2. Install it on your phone and computer, with the same account.
3. On the server, `tailscale ip -4` shows its address there, such as
   `100.101.102.103`.
4. Put this into `.env`:

   ```
   SLIM_EMAIL_PUBLIC_URL=https://100.101.102.103:8787
   ```

5. Run `docker compose up -d`, then
   `docker compose exec slim-email slim-email-server link`, and open the link on each
   device.
6. Turn off your phone's Wi-Fi and see whether mail still loads.

### 2. A tunnel

A program on the server connects out to a service, and your devices come in
through that. Your router stays closed. **The service can read what passes**,
your mail and your login included. With Cloudflare Tunnel and a domain there:

1. In the Cloudflare dashboard, open *Networking*, *Tunnels*, and create a
   tunnel. Keep its token secret.
2. Put this into `.env`, with your own name:

   ```
   SLIM_EMAIL_LOCAL_HTTP_PORT=8788
   SLIM_EMAIL_PUBLIC_URL=https://mail.example.com
   SLIM_EMAIL_CLIENT_IP_HEADER=X-Forwarded-For
   ```

   The last line lets the server tell strangers apart. Without it, one
   stranger's wrong passwords slow you down too.
3. Run `docker compose up -d`.
4. Start the tunnel's program on the server:
   `docker run -d --name slim-email-tunnel --restart unless-stopped --network host cloudflare/cloudflared:latest tunnel --no-autoupdate run --token <TOKEN>`
5. In the tunnel's *Routes*, add a *Published application* with the name from
   step 2 and the service `http://127.0.0.1:8788`.
6. Run `docker compose exec slim-email slim-email-server link` and open the link on
   each device.
7. Turn off your phone's Wi-Fi and see whether mail still loads.

A proxy of your own on the same machine works too: point it at
`http://127.0.0.1:8788`, and let it add the client's address to that header.

### 3. A port in your router

Your devices come straight to your home, and so can everyone else on the
internet. The server then relies on your password and its login delays, so choose
a long password. You need no certificate: links carry the fingerprint of the
server's own.

1. See whether your internet address is really yours:
   [Does your provider share one address?](docs/open-tracking.md#does-your-provider-share-one-address)
   If not, take way 1 or 2.
2. In the router, give the server a fixed address at home: *DHCP reservation* or
   *Static lease*. Note it, such as `192.168.1.20`.
3. Find a name for your home that stays: a *dynamic DNS* name from the router, or
   an *A record* of a domain. If your internet address never changes, the address
   itself will do.
4. Put this into `.env`, with your name or address. Keep the port in it:

   ```
   SLIM_EMAIL_PUBLIC_URL=https://home.example.com:8787
   SLIM_EMAIL_ALLOW_INTERNET=1
   ```

5. Open the machine's firewall for TCP port 8787, if it has one. With ufw:
   `sudo ufw allow 8787/tcp`.
6. In the router, under *Port forwarding*, *Virtual server* or *NAT*, forward TCP
   port `8787` to `192.168.1.20`, port `8787`. Never use *DMZ* or *exposed host*.
7. Run `docker compose up -d`, then
   `docker compose exec slim-email slim-email-server link`, and open the link on each
   device.
8. Turn off your phone's Wi-Fi and see whether mail still loads. At home, some
   routers can't lead you to your own outside address; then take way 1.

To use a certificate from an authority instead, set `SLIM_EMAIL_CERT_FILE` and
`SLIM_EMAIL_CERT_KEY_FILE`, and restart the server when it is renewed.

## Notifications

The phone keeps a connection to your server open and gets new mail from it, with
no push service in between. Nothing has to be set up here.

Or it is woken through a relay and Google or Apple, if you choose that in the app.
They learn when a notification comes, never what is in it: your server encrypts it
for the phone. An iPhone needs this way. The relay is `https://rpn.slim.email`, or
[your own](relay/README.md). A relay that is slow or away never delays mail.

- Away from home, the phone needs [a way to your server](#away-from-home). Without
  one, notifications arrive when it is back.
- From Android 17 on, the app must be allowed to find nearby devices, or it can't
  reach a server in your home network. It then looks as if the server were off.
- Mail that came while the server was stopped is announced when it is back, up to
  12 hours later; more than 10 messages as one count.
- A server on Cloudflare can't send notifications yet, by either way.

## Settings

All are optional.

| Variable | Default | |
| --- | --- | --- |
| `SLIM_EMAIL_PORT` | `8787` | the https port |
| `SLIM_EMAIL_PUBLIC_URL` | the machine's home address | what links name |
| `SLIM_EMAIL_ALLOW_INTERNET` | `0` | `1` answers addresses outside private networks |
| `SLIM_EMAIL_LOCAL_HTTP_PORT` | off | plain http, to the same machine only |
| `SLIM_EMAIL_CLIENT_IP_HEADER` | off | only behind a proxy |
| `SLIM_EMAIL_ALLOW_LOCAL_RELAY` | `0` | `1` lets notifications go through a relay in your home network |
| `SLIM_EMAIL_OPENS_URL` | off | the public https address for [open tracking](docs/open-tracking.md) |
| `SLIM_EMAIL_OPENS_PORT` | `8789` | plain http for that address, to the same machine only; `0` when something in front serves the image itself |
| `SLIM_EMAIL_SMART_SEARCH` | `english` in Docker, else `0` | [search by meaning](docs/setup.md#ai-and-search-by-meaning): `english` or `0`; `multilingual` is an experiment and needs 2 GB |
| `SLIM_EMAIL_MEMORY` | `1g` | the most memory it may take; only with `compose.yaml` |
| `SLIM_EMAIL_CERT_FILE`, `SLIM_EMAIL_CERT_KEY_FILE` | our own certificate | PEM files |
| `SLIM_EMAIL_DATA_DIR` | `data` | |
| `SLIM_EMAIL_KEY_FILE` | `keys/server.key` | must be outside the data folder |
| `SLIM_EMAIL_KEY` | off | the key itself instead of a file, from your host's secrets; make it with `openssl rand -base64 32` |
| `SLIM_EMAIL_TEMPORARY_DISK` | `0` | `1` starts in a container without a mounted folder; everything is lost with it unless something copies the data away |
| `RUST_LOG` | errors only | more detail can put addresses and subjects in the log |

Gmail and Microsoft need your own app registration: `COMAIL_GOOGLE_CLIENT_ID`
and `COMAIL_GOOGLE_CLIENT_SECRET`, or `COMAIL_MS_CLIENT_ID` and
`COMAIL_MS_CLIENT_SECRET`.

If the server gets another address, devices lose it until they open a new link.
Give it a fixed address in the router's settings. The server stays the same one
in its new place, so nothing has to be moved again.

A link's address with a port means devices meet the server's own certificate, and
the link carries its fingerprint. An address without one means a proxy or tunnel
answers with a certificate from an authority.

`slim-email-server help` lists the commands for devices, password, recovery key,
storage and backups.

## Develop

```
cargo test
```

The requests are defined in the crate `comail-protocol`. `src/engine.rs` is the
only file that uses the mail engine's crates. A program can also run the server
inside itself: `slim_email_server::start(&config)`.

Licence: AGPL-3.0-only.
