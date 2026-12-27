# Security

One server belongs to one person. This page says what it protects, from whom,
and which test checks it.

## Who we defend against

| Who | What they can do | What stops them |
| --- | --- | --- |
| Someone in the home network | Listen, pretend to be the server, guess | TLS 1.3 with a pinned certificate; growing delays; 256-bit codes that work once |
| Someone on the internet | Reach the port if the router forwards it | Connections from outside private networks are closed unless the owner allows them |
| Someone with a lost phone | Use its login | The owner signs the device out; its connection ends at once |
| Someone with a copy of the data folder | Read files | Encryption, with the key kept elsewhere (see the gap below) |
| Someone with a backup | Read it | Encryption that only the recovery key opens |
| A web page in the owner's browser | Send requests to the server | No cookies, so a request without the token does nothing |
| Someone who gets a tracked message | Ask the opens address for anything | A listener of its own that knows only one image and gives everyone the same answer; the main port stays closed |
| A sender of mail | Get the server to run or fetch something | The mail engine's own protections; no command here takes a file path |

## Who we don't defend against

- **Whoever controls the running machine.** The server reads mail to do its work.
- **Whoever takes the whole disk**, when the server key is on it. The server
  must start without a person after a power cut, so the key has to be there.
  Disk encryption, or a key file on another device, closes this.
- **A tunnel or proxy** that ends the encryption for you.
- **Someone who sees a link or QR code** before it is used. It is as good as a
  password: 2 minutes when a device made it, 10 minutes from the server's
  own machine, 24 hours for setup.

## Known gaps

- Anyone who can reach the server can make a login wait up to a minute by
  sending wrong passwords from many addresses. Signed-in devices aren't
  affected.

## Open tracking

Off unless the owner sets an address and turns it on.

- The listener for the image is on the loopback address, so only a tunnel or web
  server on the same machine reaches it. It has no way to the rest of the server.
- The answer is sent before anything looks at the token, so neither its content
  nor its time tells whether a token exists. Tokens are 128 random bits.
- The sender's address is used to count requests, at most 120 a minute each. It
  is in memory only and gone within two minutes. It isn't logged or stored.
- Beyond the limits the image is still served and the open is lost, so nobody can
  fill the disk with it.
- The test of the address takes no address from the device. It asks only the one
  in the settings, follows no redirect, and says only which of five things
  happened.
- A program in front of the image, and its provider, see who asks for it.

## Notifications

- A device that wants notifications gets a second token for them. It opens the
  stream of notifications and nothing else, and the device's own token doesn't
  open that stream. Only its hash is stored.
- Signing a device out ends its stream at once and deletes what waited for it.
  When a command beside the server does it, the stream ends within half a minute.
- What waits, at most 200 messages for up to 7 days, is encrypted like the rest.
  What the device isn't meant to show never leaves the server.
- No title, address or token goes to a log. No push service is involved, unless the
  owner chooses a relay in the app.
- Through a relay, everything shown is encrypted for one phone (P-256, HKDF-SHA-256,
  AES-256-GCM) and always equally long. The relay, Google and Apple learn that and
  when something came, and whether it is mail, a clearing or a test. The relay also
  sees the server's public key and internet address.
- The relay can't make up messages: that takes the phone's public key, which it
  never gets. It gets the phone's token only sealed, in the address the server
  sends along, and stores neither.
- The relay can name the public key of a server that floods it, in its log and in
  the list of banned servers, and nothing else: no phone, no token, no content.
- The server signs each request with its signing key, bound to that relay. It talks
  to a relay over https with a valid certificate, follows no redirects, and reaches
  addresses in the home network only when `SLIM_EMAIL_ALLOW_LOCAL_RELAY` is set.

## The keys

- The **data key** (256 random bits) encrypts everything through keys derived
  with HKDF-SHA-256, one per purpose. It is stored only sealed, in
  `keyring.json`.
- The **server key** opens it at start. It is a file outside the data folder that
  only the server's user can read, or an entry in the system's keychain on
  somebody's own computer, or a secret of the container host. The server warns when
  the key lies in the same volume as the data.
- **On a computer of your own**, any program that runs as you can make a link, as
  it can read your files and mail already.
- The **recovery key** (256 random bits) opens it too. The server keeps a copy,
  encrypted, until the owner confirms they have it, then erases it.
- `control.db` and the mail database are encrypted with SQLCipher, and the mail
  engine's files with AES-256-GCM. Backups use AES-256-GCM in 64 KiB chunks,
  each bound to its position, so changes and cuts are noticed.
- The **signing key** (Ed25519) is made at first start and kept for good, in
  `control.db` and so in every backup. With it the server proves to an app that it
  is the one the app knows, also after a new certificate or a restore. A server
  set up anew can't.
- The owner's password is hashed with Argon2id (19 MiB, 2 passes). Tokens and
  codes are random 256-bit values and stored as SHA-256.

## Promises and their tests

| Promise | Test |
| --- | --- |
| Devices accept only the server's own certificate, and it stays the same | `the_certificate_stays_and_plain_http_is_refused` |
| An app that knows the server can tell it from an impostor with another certificate | `the_server_proves_itself_with_its_own_certificate_and_address` |
| No plain http, except to the same machine when turned on | `the_certificate_stays_and_plain_http_is_refused` |
| Addresses outside private networks are recognised | `only_near_addresses_are_near` |
| A stranger learns nothing about the owner | `a_setup_link_makes_the_owner` |
| One owner; setup links expire and work once | `there_is_one_owner_and_setup_codes_expire` |
| A new link leaves other devices signed in; `--revoke-others` doesn't | `the_owner_manages_it_from_its_machine` |
| Data that would vanish with a container is refused | `folders_that_vanish_are_refused` |
| Device links expire and work once | `pairing_codes_expire_and_work_once`, `a_pairing_link_signs_in_one_device` |
| A signed-out device is cut off at once | `devices_sign_in_and_are_revoked`, `events_reach_a_device_until_it_is_signed_out` |
| Guessing gets slower and slower | `each_wrong_try_doubles_the_wait`, `many_addresses_together_are_slowed_too`, `guessing_is_slowed_down` |
| The recovery key can't be read after it is confirmed | `a_setup_link_makes_the_owner` |
| Nothing on the disk is readable, with real mail in it | `nothing_in_the_file_is_readable`, `blobs_go_up_and_come_back`, `mail_goes_out_once_and_survives_moving_reinstalling_and_restoring` |
| Scheduled mail goes out once: with no device connected, after a move, a reinstall and a restore | `mail_goes_out_once_and_survives_moving_reinstalling_and_restoring` |
| A computer's data counts only once its move is committed, and its passwords are never readable on the disk | `a_move_counts_only_once_it_is_committed`, `mail_goes_out_once_and_survives_moving_reinstalling_and_restoring` |
| Changed or cut data is noticed | `long_content_survives_and_changes_are_noticed` |
| The data doesn't open without its key, which can't lie in the data folder | `data_opens_only_with_its_server_key`, `the_key_file_stays_out_of_the_data` |
| Only the recovery key opens a backup | `only_the_recovery_key_opens_a_backup` |
| No command reads or writes a path from a device | `device_commands_and_server_files_are_refused`, `commands_that_take_files_are_refused`, `devices_copy_the_mailbox_and_hand_over_their_changes` |
| Provider sign-ins return only to the device that began them | `codes_go_only_to_the_device`, `provider_sign_ins_are_matched_by_state` |
| The opens address has nothing but the image, the same for every token | `only_the_image_is_there_and_every_token_gets_the_same`, `opens_have_a_port_of_their_own_and_the_main_one_stays_closed` |
| Its check asks only the address in the settings | `the_check_follows_no_redirect`, `opens_have_a_port_of_their_own_and_the_main_one_stays_closed` |
| New mail reaches each device once, and neither old nor restored mail does | `each_phone_hears_of_new_mail_once` |
| Mail is tracked only when asked, and without keeping who opened it | `mail_goes_out_once_and_survives_moving_reinstalling_and_restoring` |
| A notification token opens the stream and nothing else, and ends with the device | `a_notification_token_opens_the_stream_and_nothing_else`, `notifications_wait_for_a_device_and_end_with_it` |
| What a notification shouldn't show isn't sent | `what_isnt_shown_isnt_there` |
| What goes through a relay is encrypted, signed and always equally long | `mail_goes_through_a_relay_signed_sealed_and_until_it_is_taken`, `every_text_is_equally_long` |
| Only https relays, in the home network only when allowed | `only_public_https_relays_are_accepted`, `a_device_can_change_to_a_relay_and_back` |
| A banned server is refused, and the direct way stays open to it | "a banned server is refused, also while the store is away" in `relay/test`, `mail_goes_through_a_relay_signed_sealed_and_until_it_is_taken` |
| The relay's log names only a server that floods it | "the log names a server that floods, once a minute, and nothing else" in `relay/test` |
| A phone's address works only for its own server | "only the server the phone chose can reach it" in `relay/test` |
| No secret in the log | `the_owner_manages_it_from_its_machine`, and for the relay "dead phones, trouble and mistakes get different answers" in `relay/test` |

## Known weaknesses in dependencies

```
cargo audit --deny unsound
```

must find nothing. Run it before every release and when `Cargo.lock` changes. The
base images are fixed by digest in the `Dockerfile`; update them at the same
time.

## Report a problem

Write to hello@deanoss.com. Please don't open a public issue for a weakness.
