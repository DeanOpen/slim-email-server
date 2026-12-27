# One real test on Cloudflare

A server of its own, `slim-email-test`, with a bucket of its own. It touches
nothing else in the account. Run everything in `cloudflare/`.

**It costs** Workers Paid, $5 for the month, and must stay within its included
amounts for a day of tests.

## Before

- Workers Paid is on, and R2 is turned on (it asks for a payment method).
- Docker runs, and the image is built and checked, from the repository's root:

  ```
  docker build --platform linux/amd64 -f cloudflare/container/Dockerfile -t slim-email-cloudflare:check .
  node cloudflare/container/check/run.mjs --image slim-email-cloudflare:check
  ```

- A mailbox only for this test, with an app password only for this test.

## Deploy

1. `npm ci`
2. `npx wrangler login`, then `npx wrangler whoami`: is it the right account?
3. `npx wrangler deploy --config test/deploy/wrangler.jsonc`. Note the address
   it shows.
4. The owner, alone, in a terminal of their own:
   `npm run setup -- --config test/deploy/wrangler.jsonc`. It shows two secrets
   once. Both go into a password manager, and to nobody else.
5. The owner opens the address, types the setup password, and connects the app
   with the QR code.
6. The owner adds the test mailbox in the app. Its password goes from the app to
   the server, and nowhere else: not into a command, a file, a chat or a
   screenshot.

## Look at

| | How |
| --- | --- |
| Reading and sending through ports 993, 465 and 587 | A message in, a message out |
| Sleep | No request for 2 minutes: the dashboard shows no running container. A message scheduled for later still goes out once |
| Coming back | Open the app after a sleep, and time it |
| A lost container | Stop it in the dashboard while a message is about to go out. It arrives once, or is held for review |
| Connecting again | Remove the app's connection, get a new link from the page |
| Memory and cost | The container's memory in the dashboard, and the bill a day later |

## What it creates, and how each goes away

| Created | Removed by |
| --- | --- |
| Worker `slim-email-test` with its address and both secrets | Step 2 |
| Durable Object `MailServer` with its storage | Step 2 |
| The container and its application | Step 2; step 3 if it is still listed |
| The image in Cloudflare's registry | Step 4 |
| Bucket `slim-email-test` with the encrypted copy | Step 5 |

1. In the app, remove the connection to this server.
2. `npx wrangler delete --config test/deploy/wrangler.jsonc`
3. `npx wrangler containers list`. If the test is still there:
   `npx wrangler containers delete <ID>`
4. `npx wrangler containers images list`, then for each tag of the test:
   `npx wrangler containers images delete <IMAGE>:<TAG>`
5. In the dashboard, under R2, `slim-email-test`, *Settings*: *Empty Bucket*. When it
   is empty: `npx wrangler r2 bucket delete slim-email-test`
6. The owner revokes the test mailbox's app password at the mail provider, and
   deletes both secrets from the password manager.
7. Check that nothing is left: `npx wrangler containers list`,
   `npx wrangler containers images list` and `npx wrangler r2 bucket list` don't
   show the test, and its address doesn't answer.
8. `docker image rm slim-email-cloudflare:check`
9. If Workers Paid isn't needed any more, end it in the dashboard under billing.
