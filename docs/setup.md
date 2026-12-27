# Set up your own Slim Email server

About 10 minutes. You need a machine that stays on, and Slim Email on a phone or
computer.

**You don't have to have a server.** Slim Email works without one. With it,
scheduled mail goes out while your devices are off, and all of them share the same
mail, settings and drafts.

1. [Choose a machine](#1-choose-a-machine)
2. [Start the server](#2-start-the-server)
3. [Connect the first device](#3-connect-the-first-device)
4. [Move your mail to it](#4-move-your-mail-to-it)
5. [Add your other devices](#5-add-your-other-devices)
6. [Use it away from home](#6-use-it-away-from-home)

Then: [update](#update), [back up](#back-up), [when something doesn't work](#when-something-doesnt-work).

## 1. Choose a machine

| | Good to know |
| --- | --- |
| **Raspberry Pi, mini PC or old laptop with Linux** | The best choice. Needs a 64-bit system. Your mail stays at home. |
| **NAS that runs Docker** | Same as above, with the [compose file](#on-a-nas). |
| **Rented server (VPS)** | Reachable everywhere. The company that rents it out could read your mail. |
| **Your own Mac or Windows PC** | Works with Docker Desktop, but only while it is on and awake. |

Any of them needs Docker with its compose plugin:
[install Docker](https://docs.docker.com/engine/install/). The server itself is
limited to 1 GB of memory, and to 384 MB without [search by meaning](#ai-and-search-by-meaning). For disk space, plan for the size of your mailbox.

One server is for one person, with as many mail accounts as you like.

## 2. Start the server

### On Linux at home

```
curl -fsSL https://github.com/DeanOpen/slim-email-server/releases/latest/download/install.sh | sh
```

At the end it shows a link and a QR code. Go on with
[step 3](#3-connect-the-first-device).

The server's folder is `~/slim-email-server`. Run every `docker compose` command
below in that folder.

### On a NAS

1. Download `compose.yaml` from the
   [release page](https://github.com/DeanOpen/slim-email-server/releases/latest).
2. In your NAS's Docker app, make a new project from that file and start it.
   Synology calls this app *Container Manager*.
3. Open a terminal in the container `slim-email` and run `slim-email-server link`.

Not tried on every NAS yet. If yours can't use the host's network, it needs the
[settings for Docker Desktop](#on-a-mac-or-windows-pc).

### On a rented server

Anyone on the internet can reach it, so choose a long password in step 3.

1. Run the command from [Linux at home](#on-linux-at-home). Don't use its link yet.
2. In the folder `~/slim-email-server`, make a file `.env` with these lines and your
   server's own address:

   ```
   SLIM_EMAIL_PUBLIC_URL=https://203.0.113.5:8787
   SLIM_EMAIL_ALLOW_INTERNET=1
   ```

3. Open TCP port `8787` in the firewall. With ufw: `sudo ufw allow 8787/tcp`. Many
   companies also have a firewall on their website.
4. Restart it and make the link:

   ```
   cd ~/slim-email-server
   docker compose up -d
   docker compose exec slim-email slim-email-server link
   ```

### On a Mac or Windows PC

1. Install [Docker Desktop](https://www.docker.com/products/docker-desktop/) and let
   it start when you sign in.
2. Find this computer's address in your network settings, such as `192.168.1.20`.
3. Put it into this command and run it on one line:

   ```
   docker run -d --name slim-email --restart unless-stopped -p 8787:8787 -e SLIM_EMAIL_PUBLIC_URL=https://192.168.1.20:8787 --read-only --tmpfs /tmp --cap-drop ALL -v slim-email-data:/data -v slim-email-keys:/keys ghcr.io/deanopen/slim-email-server
   ```

4. Make the link: `docker exec slim-email slim-email-server link`

Never forward this port in your router: with Docker Desktop, the server can't tell
strangers from your own devices. Use `docker exec slim-email` wherever this guide
says `docker compose exec slim-email`.

## 3. Connect the first device

- **Phone:** in Slim Email, choose to connect a server and scan the QR code. It has
  to be in the same Wi-Fi as the server.
- **Computer:** *Settings*, *Sync and server*, *I already have a server*, and
  paste the link. This needs Slim Email 0.2.72 or newer.

Then:

1. Choose a login and a **new** password for the server. It isn't your email
   password.
2. Write down the **recovery key** and keep it away from the server. It opens your
   backups, and it is shown only during setup.

A link works once. The first one is valid for a day, later ones for 10 minutes. For
a new one:

```
docker compose exec slim-email slim-email-server link
```

## 4. Move your mail to it

**From Slim Email on your computer:** in *Settings*, *Sync and server*, choose
*Move this computer's mail to your server*. It first shows what moves:

- mail accounts and settings
- labels, inbox tabs, snippets and rules
- drafts, scheduled emails, snoozed conversations and reply reminders

A backup of the old data stays on the computer. You can cancel until the last step,
and then nothing has changed.

Some accounts have to sign in once more afterwards. The app lists them before it
starts.

**No Slim Email on a computer yet?** Add your mail accounts in the app on the
connected device. The server then fetches your mail from your provider.

**A phone that already has its own accounts** has to remove them from the app before
it can connect. Send or copy your drafts first. The mail stays at your provider.

### Gmail, Google Workspace and Microsoft

Signing in with Google or Microsoft needs an app registration of your own:
[how to make one](https://github.com/DeanOpen/slim-email/blob/master/docs/oauth-setup.md).
Gmail also works without one, with an
[app password](https://myaccount.google.com/apppasswords).

Put the registration into `.env`, then run `docker compose up -d`:

```
COMAIL_GOOGLE_CLIENT_ID=
COMAIL_GOOGLE_CLIENT_SECRET=
COMAIL_MS_CLIENT_ID=
```

Microsoft needs only the ID. Leave out the lines you don't need. Use the same registration as on your computer,
and those accounts won't have to sign in again.

**Outlook calendar and Teams meetings.** Your registration needs the permission
`Calendars.ReadWrite`
([which ones to tick](https://github.com/DeanOpen/slim-email/blob/master/docs/oauth-setup.md#part-2-microsoft-outlookcom--microsoft-365)).
Then connect the calendar once, on any device: *Settings*, *Calendar*. In Entra, the
redirect address stays `http://localhost`, not the server's address.

**Profile pictures.** The server looks them up for all your devices.
[Where they come from, and how to show colleagues' photos](https://github.com/DeanOpen/slim-email/blob/master/docs/profile-pictures.md).

## 5. Add your other devices

On a device that is connected, open the server page in *Settings* and add a device.
It shows a code for the new one. The command `link` from step 3 does the same.

## 6. Use it away from home

At first the server answers only in your home network. To reach it from anywhere,
choose one:

| | Safe | You need |
| --- | --- | --- |
| [Private network](../README.md#1-a-private-network-the-safest), such as Tailscale | Most. Nothing is open to the internet. | Its app on every device |
| [Tunnel](../README.md#2-a-tunnel), such as Cloudflare Tunnel | The tunnel's company can read what passes | A domain |
| [Port in your router](../README.md#3-a-port-in-your-router) | Anyone can knock, so choose a long password | An internet address of your own |

A rented server from step 2 is already reachable.

To see when mail you sent was opened, the server needs another small public address:
[open tracking](open-tracking.md).

## AI and search by meaning

**Search by meaning** finds an email even when you use other words than it does:
"car repair" also finds "invoice for the workshop". The assistant uses it to find the
emails it answers from. It runs inside your server, so your mail goes to nobody for it.
New mail and your old mail are read in the background; with a large mailbox that takes
a while the first time.

It works best with English mail; other languages are found by their words. To turn it
off and save memory, put `SLIM_EMAIL_SMART_SEARCH=0` into `.env` and run
`docker compose up -d`. When the memory isn't enough, the server leaves it off by itself
and says so in `docker compose logs`; searching by words always works.

**The AI features**, such as the assistant, summaries, replies and sorting, need an AI
service you choose in the app under Settings, with your own key. The server then sends
that service the emails a task needs.

## Update

```
cd ~/slim-email-server
docker compose pull
docker compose up -d
```

With Docker Desktop: `docker pull ghcr.io/deanopen/slim-email-server`, then
`docker rm -f slim-email`, then the long command from step 2 again. Your mail is in
the volumes and stays.

## Back up

```
docker compose stop
docker compose run --rm -T slim-email backup - > mail.backup
docker compose start
```

The file is encrypted, and only your recovery key opens it. Copy it to another
machine. [How to restore it](../README.md#back-up-and-restore).

## When something doesn't work

**The app can't find the server.** Is the phone in the same Wi-Fi, and not in a guest
network? Does the server run? `docker compose ps` should say *healthy*. A firewall on
the machine must let TCP port 8787 through.

**The link or code doesn't work.** It may be used or too old. Make a new one with
`link`.

**"Signed out by the server".** The device was removed, the password was changed, or
it wasn't used for 180 days. Choose *Sign in* in the warning above the inbox. Your
changes are kept.

**A mail account is signed out.** Google and Microsoft: press *Sign in again* in the
warning. Other accounts: enter the new password in *Settings*, *Accounts*. You do
this once, on any device.

**The server has a new address.** Devices lose it. Give the machine a fixed address
in your router, make a link and open it on each device.

**I forgot the server's password.**
`docker compose exec slim-email slim-email-server reset-password`

**I reinstalled Slim Email.** Your mail is still on the server. Make a link and open
it. A lost or stolen device: add `--revoke-others` to sign out all others.

**Stop using the server.** Disconnect in *Settings* on each device first. Then
`docker compose down`. Adding `-v` also deletes its data for good, with drafts and
scheduled mail that are only there.

**Something else.** `docker compose logs` shows errors.
[Report a problem](https://github.com/DeanOpen/slim-email-server/issues), without
addresses or passwords.
