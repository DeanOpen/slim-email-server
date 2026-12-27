# Could a part of it run for free?

Yes: **send later**, and little else. This isn't built; it is a choice to make.

What Cloudflare's free plan has (27 December 2026): Workers with 100,000 requests a
day and 10 ms of processor time per request, where waiting doesn't count; Durable
Objects with alarms, 5 GB of storage and 13,000 GB-seconds a day; R2 with 10 GB.
It has no containers, so the real server can't run there.

## What would work

A small Worker keeps finished messages, encrypted, and an alarm hands each one to
the provider at its time. A person's scheduled mail is far below every limit.

- **Gmail**: `users.messages.send` sends at once and has no field for a time, so
  the Worker keeps the time. The permission `gmail.send` alone is enough; Google
  calls it sensitive, and its app needs verification.
- **Microsoft 365 and Outlook.com**: Graph's `sendMail` has no field for a time
  either. But a message with the property `PidTagDeferredSendTime` (0x3FEF) waits
  at Microsoft. Then no server is needed at all, not even this one. Microsoft
  documents the property, not this use through Graph, so it needs a test.
- **Others**: Workers may open connections to mail servers (SMTP on 465 and 587;
  only port 25 is closed). It costs more processor time, and the mail password
  has to be there. Servers behind Cloudflare's own addresses can't be reached.

## What it would lose

- No mail sync while devices are off, no shared state between devices, no search,
  no rules, no AI, no notice of new mail. Reading all mail in 10 ms steps isn't
  realistic.
- Snooze and reminders would work only on a device that is on.
- A message is fixed when it is scheduled. To change or cancel it, the app must
  reach the Worker.
- Large attachments: the 10 ms are tight, so messages would have to be prepared
  completely on the device.
- Sign-in renewals: the Worker needs the provider's renewal token, so whoever has
  the Cloudflare account can send as you.
- No protection from the plan's limits: at a daily limit, requests fail until
  midnight UTC, and a message would go out late.
- The same rule for doubts stays: Gmail's call can't be repeated safely when its
  answer is lost, so such a message has to be held for review.

Sources: [Workers limits](https://developers.cloudflare.com/workers/platform/limits/),
[Durable Objects pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/),
[TCP from Workers](https://developers.cloudflare.com/workers/runtime-apis/tcp-sockets/),
[Containers need the paid plan](https://developers.cloudflare.com/containers/platform/pricing/),
[Gmail send](https://developers.google.com/gmail/api/reference/rest/v1/users.messages/send),
[Gmail permissions](https://developers.google.com/workspace/gmail/api/auth/scopes),
[Graph sendMail](https://learn.microsoft.com/graph/api/user-sendmail),
[deferred send time](https://learn.microsoft.com/office/client-developer/outlook/mapi/pidtagdeferredsendtime-canonical-property),
[delayed message sample](https://pnp.github.io/script-samples/samples/graph-delay-message-delivery/).
