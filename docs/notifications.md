# Notifications: our own, per server and per device

Decided by Dean, 2026-12-27: "without firebase", "every user has their own server, make sure the dynamic subscription works", "build our own".
No Firebase, no Google service, no other app needed. Nothing about a server is built into the app: everything is learned when a phone connects.

## Who signs up where
- A phone knows its server only from connecting (address, server id, pinned certificate if any). One subscription per (server id, device). The code keeps a list of servers, even while the app only offers one.
- The app subscribes by itself: after sign-in or pairing, after a reinstall reconnects, after an update, when notifications get allowed, and once a day. It is an upsert, so repeating it changes nothing.
- It ends by itself: sign-out, device revoked, "sign out other devices", server disconnected in the app, erase everything. Not used for 60 days: removed; the next start of the app makes it again.
- A restored server or a new address: the app proves the server id (`/v1/prove`) before it sends any secret, then subscribes again. An unknown subscription is answered with 401, which here means "subscribe again", never with silence.

## Server
What the messages look like exactly is under "On the wire", below. The types are in the server's `src/notifications.rs`.

- `PUT /v1/notifications/subscription` (normal device sign-in) makes or changes this device's one subscription. The answer's `token` only opens the stream: it can't read mail, send or change anything, and the device sign-in doesn't open the stream. Only its hash is stored. A new PUT makes a new token; the old one works until the new one is used once, so a lost answer doesn't cut the phone off.
- `DELETE /v1/notifications/subscription`: ends it. Signing out or revoking the device does too, and closes the stream at once.
- `POST /v1/notifications/test`: sends one to this device.
- `GET /v1/notifications?after=<cursor>`: the stream, a WebSocket.
- At-least-once: kept until acknowledged, at most 200 per device and 7 days. What falls out is counted in one `more`. `key` makes repeats harmless.
- What is announced is decided in one place, in the engine, which says for each new mail the inbox tab it is in and whether the shared notification settings would announce it. Each phone then chooses for itself (`scope`, `tabs`, `accounts`). There are no quiet hours or muted threads in Slim Email today. Never for mail found by the first sync, moved from a computer or restored. Mail that came while the server was stopped or had no connection is announced afterwards, if it is unread and at most 12 hours old; more than 10 such messages that this phone wants become one `more`. A message with a verification code comes without its subject and text, unless "copy verification codes" is on.
- The phone itself leaves out what it shows already: the thread that is open on it.
- `show` is applied on the server when a message is sent, so what isn't to be shown never leaves it, also when the setting changed while messages waited.
- Limits: one stream per subscription (a new one replaces it), 10 PUTs and 5 tests a minute per device, no titles, addresses or tokens in logs.
- After a restore, waiting messages are dropped and subscriptions stay. Cursors follow the clock, so they never go back, and a phone needn't be opened for it to go on. A device added after the backup has no subscription there and gets 401.
- Sleeping hosts: a server on Cloudflare takes no subscriptions for now: PUT answers 409 `wrong_state`, and the app says that this server can't send notifications yet. The plan for later is on the branch `feat/notifications-asleep`: the Worker holds the streams.

## On the wire
Every request carries `slim-protocol: 1` and `slim-server: <server id>`; another server answers 421 before it looks at a token. Errors are the usual `{code, message, retryAfterMs?}`. Readers ignore fields and message types they don't know.

`PUT /v1/notifications/subscription`, with `Authorization: Bearer <device token>`:
```json
{ "transport": "socket", "platform": "android", "show": "full", "accounts": null, "scope": "shared", "tabs": null }
```
- `transport`: `socket`, or `relay`, see "Relay on the wire".
- `platform`: `android`, `ios` or another short word.
- `show`: `full` (sender, subject and first words), `sender`, or `none`.
- `accounts`: ids to announce, or null for all, also ones added later.
- `scope`: which mail this phone announces. `shared` (also when it is missing): what the settings shared by all devices say, with their on/off switch. `important`, `all`, or `tabs`: only this phone's own choice counts.
- `tabs`: with `tabs`, 1 to 100 keys as in the setting `notificationTabs`: `important`, `other`, `split:<id>`, `label:<id>`. Otherwise null or missing. The answers of PUT and GET both hold `scope` and `tabs` as they are in force: a tab that doesn't exist now drops out, and when none is left they say `shared` with null, which is how the app notices and tells the person. An answer without both fields is from an older server.
- An unknown `scope`, or `tabs` without any: 400 `invalid`. Changing the choice is one PUT with all fields.

Answer 409 `wrong_state`: this server can't send notifications. Don't ask again until the app is opened anew.

Answer 200. Replace the token and cursor you had by these:
```json
{ "id": "9f…", "token": "n_…", "cursor": 1798390000000, "pingSeconds": 240, "scope": "shared", "tabs": null }
```
`DELETE` and `POST …/test` answer 204, or 404 `not_found` without a subscription.

`GET /v1/notifications?after=<cursor>`, with `Authorization: Bearer <notification token>`, never in the address. `after` is the last cursor the phone has dealt with, and acknowledges all up to it. Left out, it acknowledges nothing.
- 101: the stream. First comes all that waits, oldest first.
- **401: subscribe again.** The server doesn't know this token. Only the app can do that, so the service stops trying and says so in its notification.
- 421: another server answers at this address. Stop, keep the token, never send it there again until the app has proven the server.
- 429, 503: wait for `retryAfterMs`, or as after a lost connection.

From the server, each a text frame with one JSON object:
```json
{ "type": "show", "cursor": 1798390000001, "key": "m812", "account": 1, "thread": 77, "message": 812, "title": "Bob", "body": "Lunch?\nShall we meet at noon", "at": 1798389999000 }
{ "type": "clear", "cursor": 1798390000002, "keys": ["m812"] }
{ "type": "more", "cursor": 1798390000003, "count": 14 }
{ "type": "test", "cursor": 1798390000004 }
{ "type": "pong" }
```
- `show`: a new message. With `sender` there is no `body`, with `none` no `title` either. `body` can also be missing with `full`. The phone then writes its own words, in its own language ("New email").
- `clear`: read, archived or deleted elsewhere. Keys that aren't shown do nothing. Only for messages this phone was told of, also when one moved to a tab it doesn't follow.
- `more`: so many messages that aren't announced one by one: older ones that fell out of the queue, or what came while the server was stopped. Only what this phone would have shown counts. "14 more new emails".
- `test`: the phone writes the words.

From the phone:
```json
{ "type": "ack", "cursor": 1798390000001 }
{ "type": "ping" }
```
- `ack`: dealt with up to and including this one. It may skip some.
- `ping`: exactly these bytes, `{"type":"ping"}`, and the answer is exactly `{"type":"pong"}`, so a Worker can answer without waking. The phone chooses when: it starts with `pingSeconds` and adapts to the network. The server never pings; it closes a stream that said nothing for an hour.

Closing codes:
- 1001: the server stops. Connect again as after a lost connection.
- 4000: a newer stream of the same subscription took over. Don't connect again.
- 4001: the subscription ended. As 401.

## Android (native Kotlin plugin; the web view is not running)
- A foreground service holds the stream. It has its own token, in the Android Keystore, and never the device sign-in. TLS as the app does it: normal certificates, or the pinned one; never cleartext, no redirects.
- Restarts after boot, app update and being killed. Reconnects on network change, else 5 s doubling to 15 min with jitter. Pings adapt to the network, starting at `pingSeconds`.
- Service type: check the current rules of Android 14 to 17 and Google Play before choosing (`remoteMessaging` or `specialUse`), and write down why. Also check starting after boot.
- Battery: explain, then ask for the exemption once. Works without it, only later; Settings says so.
- The permanent notification is on a channel of its own, silent and minimal: "Connected to <server name>". People can hide the channel.
- Mail: one channel per account, grouped, `key` as the tag, `clear` removes it. Actions: Archive, Mark read, Reply only if they can work with the app closed; otherwise leave them out.
- Tap opens `slimemail://thread/<id>`.
- Fallback when the service can't run: a check every 15 minutes (WorkManager), and Settings says "may be late".
- Settings, Notifications: state per server (connected, waiting for network, not allowed, last contact), what to show, accounts, "Send a test notification". Five languages.

## iPhone (second step)
Only Apple can wake a closed app, so an iPhone always uses the relay (below). A Notification Service Extension opens the text. The relay address comes from the app's build, and a self-builder can set their own. Needs Dean's Apple account: write it, don't deploy it.

## Tests
Subscribe twice; lost answer to PUT; token can't open any other route; revoke closes the stream at once; restored server; two phones, one reads, the other clears; two servers on one phone stay apart; offline for a day; more than 200; first sync silent; wrong certificate; another server at the same address gets no token.

## Relay: Apple and Firebase (added 2026-12-27, asked for by Dean)
One relay, `relay/` in the server repo, for iPhone (APNs) and Android (Firebase, FCM HTTP v1). Default address `https://rpn.slim.email`. It serves people who host their own Slim Email server and don't have a Firebase or Apple account. Anyone can run the same relay with their own Firebase project and enter its address in the app.

**Android has two ways, chosen in the app's notification settings:**
1. Directly from the person's own server. Stays the default, needs no Google.
2. Through a relay, with Firebase. No permanent connection and no ongoing notification. Off until the person picks it; the text says that Google and the relay then learn when a notification arrives, never what is in it. Not offered where Google Play services are missing.
Never both at once for one server and phone. Switching changes the subscription in one step (new one confirmed, then the old one removed). If the relay or Firebase stops working, say so and offer the direct way; don't switch silently.

**Any Firebase project, one APK.** No `google-services.json` in the build. The relay answers `GET /v1/config` with the public client values (`projectId`, `appId`, `apiKey`, `senderId`); the app starts Firebase with them at run time (`FirebaseOptions`). Turn Firebase's automatic start, Analytics and data collection off. Changing the relay deletes the old token first. The service account and the Apple key exist only on the relay, as secrets, never in the app, a person's server, logs or git.

**Registration and sending**
- The app gives its token to the relay only and gets a sealed `address`, bound to the public key of the person's server. The app hands `{relay, address, encryption key}` to its server in the existing PUT subscription.
- The server signs each request with that key. The relay checks signature, time and repeat, unseals and sends. It keeps no mail, no list of people and no token table; logs hold no address, token or body. Only the public key of a server that floods it is logged, so that it can be banned.
- Everything shown (sender, subject, account) is encrypted for the phone. Firebase gets a data message with ciphertext only: high priority for mail, a size below 4 KB, a collapse key that says nothing, a short lifetime. Clearing and test use the same path.
- A dead token gives a clear answer, and the server drops that subscription. Limits per address and per server key; size limit; a refused or slow relay never delays mail.
- The server only talks to a relay over https, never to addresses in the home network unless its owner allows it, and follows no redirects.

**Limits:** APNs works only for the app signed by the owner of the Apple key, so a self-builder needs their own relay for iPhone. Not deployed: no Firebase project, DNS record or Worker is created without Dean.

## Relay on the wire
JSON over https, no redirects, no cookies. Errors are `{ "code": "…", "message": "…", "retryAfterMs": 60000 }`, the last only where it helps. Readers ignore fields they don't know.

**1. `GET /v1/config`**, by the app. Public values, may be kept for a day.
```json
{ "version": 1, "firebase": { "projectId": "my-relay", "appId": "1:123:android:abc", "apiKey": "AIza…", "senderId": "123" }, "apple": null }
```
`firebase` or `apple` is null when this relay doesn't offer it; `apple` is `{ "topic": "<bundle id>" }`.

**2. `POST /v1/register`**, by the app. `serverKey` is the server's public key from the login answer (`serverKey`, 64 hex digits).
```json
{ "platform": "fcm", "token": "<Firebase or Apple token>", "serverKey": "3b6a…" }
```
`platform`: `fcm` or `apns`; for `apns` an extra `"sandbox": true` in development builds. Answer 200:
```json
{ "address": "<up to 1500 letters, digits, - and _>" }
```
400 `invalid`, 403 `banned` (this server may not use this relay; offer the direct way), 404 `not_offered`, 429 `too_many_attempts`. The relay keeps nothing, so register again whenever the token changes, and at the daily subscribing.

**3. `PUT /v1/notifications/subscription`**, by the app to its own server:
```json
{ "transport": "relay", "platform": "android", "relay": "https://rpn.slim.email", "relayAddress": "<address>", "publicKey": "<65 bytes>", "show": "full", "accounts": null, "scope": "shared", "tabs": null }
```
- `relay`: https and a host, no path. The server refuses an address in a home network with 400 `invalid`, unless its owner set `SLIM_EMAIL_ALLOW_LOCAL_RELAY=1`.
- `publicKey`: the phone's P-256 key for this server, as an uncompressed point (65 bytes, first byte 4) in base64url without `=`. The private key never leaves the phone. Make a new pair for each server.
- The answer is the usual one, but its `token` opens no stream; ignore `token` and `cursor`.
- Switching is this one PUT. From `socket` to `relay`, an open stream closes with 4000, and what waits goes through the relay. From `relay` to `socket`, sending stops, and what waits comes on the stream.

**4. `GET /v1/notifications/subscription`**, by the app with its device sign-in, says how it is. 404 `not_found`: there is none, for example because the relay said that the token is dead. Then register and subscribe again.
```json
{ "id": "9f…", "transport": "relay", "show": "full", "accounts": null, "scope": "tabs", "tabs": ["important", "split:3"], "failingSince": null, "failingReason": null }
```
`failingSince` (ms): since when the relay hasn't taken anything, or null. After some hours, say so and offer the direct way.
`failingReason`: `banned` when the relay doesn't want this server any more, otherwise null. Then say so and offer the direct way at once: the server sends nothing more through this relay until the next PUT. It keeps the subscription and what waits.

**5. What arrives on the phone.** Firebase: a data message with the one entry `c`. Apple: `c` beside `aps`. `c` is the ciphertext in base64url without `=`:
1. The first 65 bytes are a P-256 public key used once, E. The rest is AES-256-GCM output with its 16 byte tag at the end.
2. Key: HKDF-SHA-256 over the ECDH secret (32 bytes, the x coordinate), salt `E ‖ publicKey` (130 bytes), info `slim-notification-1`, 32 bytes. Nonce: 12 zero bytes; a key is used only once. No additional data.
3. The text is JSON, filled up with spaces to 2048 bytes, so its length says nothing.
```json
{ "server": "<server id>", "subscription": "9f…", "message": { "type": "show", "cursor": 1798390000001, "key": "m812", "account": 1, "thread": 77, "message": 812, "title": "Bob", "body": "Lunch?", "at": 1798389999000 } }
```
`message` is exactly what the stream would have sent (`show`, `clear`, `more`, `test`), without acks. Which server it is for shows only inside, so try the key of each server; one that opens none is dropped silently. The same message can come twice: `key` is the same. Order isn't promised: a `clear` can overtake its `show`, so remember cleared keys for a day.
`relay/test/vector.json` in the server repo holds a key pair and a finished example.

- Firebase: `show`, `more` and `test` have high priority, `clear` normal. They live 24 hours, `clear` 24 hours, `test` 5 minutes. No collapse key: Firebase keeps only four different ones per phone, so it would throw mail away. Beyond 100 undelivered messages it drops them all and calls `onDeletedMessages`; then show "New emails".
- Apple: an alert with a general text ("New email") that the Notification Service Extension replaces; `clear` is a background push, which Apple may hold back, so the app also cleans up when it opens. The notification's identifier (`apns-collapse-id`) is the first 32 hex digits of SHA-256 over `<subscription id>\n<key>`.

**6. `POST /v1/push`**, by the server only:
```json
{ "address": "…", "serverKey": "3b6a…", "at": 1798390000100, "id": "<32 hex digits>", "kind": "mail", "ciphertext": "…" }
```
`kind`: `mail`, `clear` or `test`. Header `slim-signature`: Ed25519, as hex, over `slim-relay-push-1\n<host of the relay>\n` and the exact body. `at` may be 5 minutes off. Answers:
- 204: Google or Apple took it.
- 409 `repeated`: this very request was here before. Counts as taken.
- 410 `gone`: the token is dead. 403 `wrong_address`: the address isn't for this key or not from this relay. The server drops the subscription in both cases.
- 403 `banned`: the relay doesn't want this server. The server stops sending and keeps the subscription, with `failingReason`.
- 400 `invalid`, 413 `too_large`: never sent again.
- 401 `bad_signature` or `bad_time`, 429 `too_many_attempts`, 502 and 503 `unavailable`: later, 10 seconds doubling to 15 minutes, or after `retryAfterMs`.

The relay takes 30 requests a minute from one server and 20 for one phone. When more than 10 messages wait, the server sends one `more` instead, and one `clear` for all that was taken back.
