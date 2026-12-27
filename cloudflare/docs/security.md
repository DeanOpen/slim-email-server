# What Cloudflare can see

On a machine at home, nobody but you holds your mail. Here Cloudflare runs the
machine. It promises not to look, and encrypts what it stores, but technically:

| What | Can Cloudflare read it? |
| --- | --- |
| Traffic between your devices and the server | Yes. The encryption of the web ends at Cloudflare, which passes requests on to your server. |
| Mail while the server works on it, in the container's memory | Yes. Every server must read mail to handle it. |
| `SLIM_EMAIL_KEY` and `SETUP_PASSWORD` | Yes. They are stored encrypted and the dashboard doesn't show them again, but the running Worker and container get them. |
| The copy in R2 | Only with the key. By itself it is unreadable: contents, file names and folder names are hidden. Sizes, times and the number of pieces are visible. |
| Your mail password or provider sign-in | In memory, like mail. In the copy only encrypted. |
| Sign-in tokens of connected devices | Yes. The Durable Object keeps a connected device's token while its event connection is open. |
| Which mail provider you use, and when | Yes, from the connections. |

So someone who takes over your Cloudflare account can deploy other code and read
everything. Turn on two-factor sign-in there. If this is too much trust, run the
server at home or on a rented machine; those don't have a middle man for traffic.

# What is different from a server at home

- **The certificate** is a public one for your address, checked by your device as
  for any website. There is no certificate of our own to pin, so links carry no
  fingerprint. They carry the server's id, which lets the app notice another
  server at the same address. The id is no secret and proves nothing by itself.
- **The server is on the internet.** Only devices with a token get in. Guessing
  a login is slowed down, as at home.
- **Your page** (`/`) makes connection links. It needs the setup password, slows
  guessing down per address, allows no scripts, and refuses forms from other
  sites. You can put Cloudflare Access in front of `/` and `/connect`, not of
  `/v1/`.
- **Images of open tracking**, if you turn it on, are answered to anyone. The
  answer is the same for every name. Cloudflare sees the address of whoever loads
  one; Slim Email never stores it.
- **Request logs are off**, because they would list which commands devices use.

# Losing things

| Lost | Result |
| --- | --- |
| The container, at any moment | The next one goes on from the last copy. Changes after it come again from your devices. A message that was just going out is held for review. |
| The Durable Object's storage | The server finds the newest copy in the bucket and holds everything unsent. |
| `SLIM_EMAIL_KEY` | Your recovery key opens the copy. There is no command for it here yet. |
| The bucket | The mail database is gone; the mail itself is still at your provider. Scheduled messages and drafts that exist only in Slim Email are lost, unless a device still has them. |
| Both keys | The same as the bucket. |

Replaced pieces of the copy are kept for a day.
