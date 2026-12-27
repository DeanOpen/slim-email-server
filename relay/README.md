# Notification relay

Wakes phones for Slim Email servers through Google (Android) and Apple (iPhone).
One small Cloudflare Worker; the free plan is enough. It keeps no mail, no list of
people and no phone tokens, and can't read what it passes on. It can name a server
key that floods it, and nothing else about anyone. How it works on the wire is
in [docs/notifications.md](../docs/notifications.md).

Android and iPhone are each optional. A relay with only one of them says that the
other isn't offered.

**State: written, not yet run.** One thing can only be seen after deploying, with an
Apple key: Apple's service wants HTTP/2, and Cloudflare doesn't document whether a
Worker's requests use it. `npm run check` shows it. Android isn't affected.

## Deploy

You need Node 24 and a Cloudflare account that has the domain. For your own relay,
first change `wrangler.jsonc`: the domain in `routes`, and the values under `vars`
([your Firebase project](#your-own-firebase-project)).

1. Sign in, and check that the account shown is the one with the domain:

   ```
   cd relay
   npm ci
   npx wrangler login
   npx wrangler whoami
   ```

2. Deploy. This also makes the small store (`TOKENS`), the DNS record and the
   certificate for `rpn.slim.email`. There must be no other DNS record of that name.
   Wrangler writes the store's id into `wrangler.jsonc`; keep it, banning needs it.

   ```
   npx wrangler deploy
   ```

3. Set the secrets. None of these commands shows a value. Until `RELAY_KEY` is set,
   phones get an error.

   ```
   openssl rand -base64 32 | npx wrangler secret put RELAY_KEY
   npx wrangler secret put FIREBASE_SERVICE_ACCOUNT < ~/Downloads/service-account.json
   ```

   For iPhone, now or later. The last two ask for the value:

   ```
   npx wrangler secret put APNS_KEY < ~/Downloads/AuthKey_XXXXXXXXXX.p8
   npx wrangler secret put APNS_KEY_ID
   npx wrangler secret put APNS_TEAM_ID
   ```

   Then move both files to a safe place, outside this folder.

| Secret | What it is |
| --- | --- |
| `RELAY_KEY` | 32 random bytes. Seals the phones' addresses. With a new one, each phone has to register again, which the app does when it is opened |
| `FIREBASE_SERVICE_ACCOUNT` | the JSON file with the key of the Firebase project's service account |
| `APNS_KEY` | Apple's `.p8` file for push notifications |
| `APNS_KEY_ID`, `APNS_TEAM_ID` | the ids of that key and of the Apple team |

## Check

```
npx wrangler secret list
npm run check -- https://rpn.slim.email
```

`secret list` shows names only. The check registers a phone that doesn't exist and
sends to it. All lines must say `ok`: "the phone doesn't exist" means that Google or
Apple accepted our sign-in. The check can't tell whether `FIREBASE_API_KEY` is right: only a phone uses
it, so turn the relay on in the app once. If one says `503 unavailable`, start
`npx wrangler tail` beside it; it shows the status Google or Apple gave.

A new domain can take some minutes until its certificate is there.

## Limits

- 100,000 requests a day on the free plan, counted until midnight UTC. After that
  Cloudflare answers instead of the relay. A server takes that as "later", tries
  again more and more rarely, at least every 15 minutes, and keeps up to 200
  messages for 7 days. Mail itself is never delayed. The app says so when it lasts.
- Per minute: 30 messages from one server, 20 to one phone, 20 registrations from one
  internet address. A server with more than 10 messages waiting sends one count. Cloudflare counts these per place and roughly. Beyond them
  the relay answers 429.
- The sign-ins at Google and Apple are kept, sealed, in `TOKENS` and used again, so
  the store's limit of 1,000 writes a day isn't near. When it fails, each instance
  signs in by itself.
- Whether a sign-in fits the 10 ms of computing time on the free plan hasn't been
  measured. It happens about once an hour.
- A repeated request is noticed only by the instance that saw the first one. The
  phone then gets a message it had already, and shows it once.

## Ban a server

A server that goes over its limit is named in the log, at most once a minute:
`over the limit: <server key> 312 times`. See the Worker's logs in the dashboard, or
`npx wrangler tail`. Then:

```
npm run ban -- <server key>
npm run unban -- <server key>
npm run banned
```

It takes effect within about 10 minutes, as each instance keeps the list for 5. The
server gets `403 banned`, stops sending and tells its owner's app, which offers the
direct way. After an unban it starts again when the app next subscribes, once a day.
If the store can't be read, the last known list goes on; an instance that has just
started then has none and lets everyone in.

A ban stops the sending to Google and Apple. It doesn't save requests: whoever
ignores the answer still uses up the 100,000 a day, as each one reaches the Worker.
Also, anyone can make a new server key. Against that, block the internet address in
front of the Worker:

1. In the dashboard, open the domain, then Security, and make a custom rule.
2. Rule: `http.host eq "rpn.slim.email" and ip.src in {203.0.113.7}`. Action: Block.
   The address is under Security Analytics; the relay itself doesn't log it.

Requests blocked there don't count. Cloudflare says that requests blocked by its
firewall or other security features
[aren't counted](https://developers.cloudflare.com/workers/observability/metrics-and-analytics/),
and that only requests that reach a Worker
[count against the limits](https://developers.cloudflare.com/workers/platform/pricing/).
Several people can share one internet address, so take the rule away again later.

## Remove

```
npx wrangler delete
npx wrangler kv namespace list
npx wrangler kv namespace delete --namespace-id <id of slim-email-relay's TOKENS>
```

Check in the dashboard that the DNS record of the domain is gone too. Then delete the
service account's key in Google Cloud and revoke Apple's key. Phones that used the
relay get no notifications until their owner picks the direct way in the app.

## Your own Firebase project

The Slim Email app works with any project: it asks the relay for the values.

1. In the [Firebase console](https://console.firebase.google.com), make a project.
   The free plan is enough, Analytics isn't needed.
2. Add an Android app with the package name `email.slim.app`. Skip
   `google-services.json` and the steps after it.
3. In the project's settings, under General, copy the project id, the app id
   (`1:…:android:…`) and the web API key into `vars` in `wrangler.jsonc`. They are
   public.
4. In the project's settings, under Service accounts, generate a new private key.
   This file is secret: it can send to every phone of the project. It becomes
   `FIREBASE_SERVICE_ACCOUNT`.
5. Deploy, then enter the relay's address in the app.

For iPhone your own relay works only with an app that you signed yourself, with your
own bundle id in `APNS_TOPIC`.
