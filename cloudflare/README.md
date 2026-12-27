# Your Slim Email server on Cloudflare (experimental)

Runs the Slim Email server in your own Cloudflare account, for one person. No
machine at home, no router settings. Read [what Cloudflare can see](docs/security.md)
first, and [what it costs](docs/costs.md): it needs the Workers Paid plan, $5 a
month.

> **Experimental: don't rely on it for your mail yet.** It has never run on
> Cloudflare, and its image isn't published, so the button doesn't work. Never run
> anywhere: the amd64 image, the server within 256 MB of memory, and the Worker
> together with the container. See [What is tested](#what-is-tested).

[![Deploy to Cloudflare](https://deploy.workers.cloudflare.com/button)](https://deploy.workers.cloudflare.com/?url=https://github.com/DeanOpen/slim-email-server/tree/master/cloudflare)

## Set it up

1. Press the button and sign in to Cloudflare and GitHub or GitLab. Cloudflare
   copies this folder into a repository of yours.
2. Fill in two secrets. Let your password manager make both, and keep them.
   - **SLIM_EMAIL_KEY** locks your mail: at least 40 random letters and digits.
     Never change it.
   - **SETUP_PASSWORD** is for your server's page: at least 12 characters.
3. Press Deploy. Cloudflare downloads the server and starts it. Nothing is
   compiled.
4. Open your server's address, such as `https://slim-email-server.you.workers.dev`,
   type the setup password, and scan the QR code in Slim Email.
5. Slim Email shows a recovery key once. Keep it: it opens your mail if
   SLIM_EMAIL_KEY is ever lost.

With a terminal instead: `npm ci`, `npx wrangler login`, `npm run deploy`,
`npm run setup` (makes both secrets for you), then step 4.

## Connect again after reinstalling the app

Open your server's address and type the setup password. You get a new link and QR
code. For a lost or stolen device, also tick "Sign out all other devices". Forgot
the password? Set a new SETUP_PASSWORD in the Cloudflare dashboard, under
Settings, Variables and Secrets.

## Settings

In `wrangler.jsonc` of your repository; a push deploys them. A change in the
dashboard lasts only until the next deploy.

| Name | Meaning |
| --- | --- |
| `MODE` | `sleep` (usual): the server runs only when there is something to do. `instant`: it stays connected to your mail provider, so new mail arrives at once. |
| `CHECK_MINUTES` | Sleep mode: minutes between two looks at your mail, 1 to 60. Usually 5. |

Seeing whether mail you sent was opened is written for Cloudflare too, but it has
never been run there, so its guide comes later.

In sleep mode the server also wakes for the next scheduled message, snoozed mail
and reminders, and whenever a device asks for something. The first answer after a
sleep takes some seconds.

With a large mailbox, choose `instant`: every wake brings the whole mail database
back first.

## Update

Put the new version into `image/Dockerfile` and deploy. The running server makes
a last copy and starts again with the new version by itself.

## Leave

`slim-email-server backup` isn't available here yet. The bucket holds an encrypted
copy that SLIM_EMAIL_KEY or your recovery key opens. To delete everything: delete
the Worker, then empty and delete the R2 bucket `slim-email-server`.

## How it works

A Worker answers on the web and passes requests to one Durable Object, which
starts, watches and stops one container with the server.

- A container's disk is empty at each start. The program in it copies the
  databases and files to your R2 bucket, encrypted before they leave it, and
  brings them back at the start: databases at once, old messages and attachments
  when somebody opens them.
- Changes are copied within 20 seconds, everything else each minute. Before the
  server says yes to setup, sign-in, sign-out and similar, it copies at once.
- Devices keep what you did until the server says that it is copied.
- Before a message goes out, the server notes "on its way" in its database,
  copies that, and asks the Durable Object, which writes it down too. If the container dies then, the next
  one finds the note and holds the message for you to decide. It never sends it
  again by itself.
- Before a change at a calendar or meeting service it copies too, and checks that
  no other container took over. After a loss, the next one asks the service what
  arrived before it repeats anything.
- Each container gets a lease of its own. When a new one starts, the one before
  can no longer change the copy or send, even if it still runs somewhere.

- Images of [open tracking](https://github.com/DeanOpen/slim-email-server/blob/master/docs/open-tracking.md) are answered here. What was
  opened is stored, at most once a minute for each message, and handed over when
  the server runs anyway: within a few minutes. Addresses are only counted, in
  memory, to stop floods.

## What is tested

| Part | State |
| --- | --- |
| Wake times, leases, page, links, sleeping, killed containers | Tested in Cloudflare's own runtime, with a stand-in for the container |
| Encrypted copy, also while the database is written to | Tested by itself |
| The real program: copying, coming back, holding mail after a kill, takeover | Tested on one computer, with stand-ins for Cloudflare and the mail provider |
| Open tracking in the Worker, and its hand-over to the real program | Tested apart from each other, on one computer |
| The amd64 image: a full build, and its start | Never run |
| The server within 256 MB of memory | Never run |
| The Worker together with the container | Never run |
| Everything on Cloudflare: mail ports, speed, memory, cost, the button | Not yet |

## Develop

`npm test` runs the Worker and the Durable Object in Cloudflare's runtime on your
machine, with a stand-in for the container. `cargo test` in `container/replica`
tests the encrypted copy. `cargo build` in `container`, then
`node container/check/run.mjs --program container/target/debug/slim-email-cloudflare`
runs the real program, and `--image IMAGE` a built image. `npm run test:e2e`
starts a small stand-in image through Wrangler, in Docker.
