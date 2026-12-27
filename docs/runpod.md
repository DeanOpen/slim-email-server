# RunPod and similar hosts

**Untested.** This follows RunPod's documentation; nobody has run the server
there yet. A Pod costs money for as long as it exists.

It also fits other hosts that give you one folder, run containers as root, and
have no compose file.

## Before you choose this

The host's staff controls the machine, and the server has to read your mail to
work. Encryption protects copies of the volume, not a running Pod. A computer at
home is safer and usually cheaper.

## Set it up

1. The image is `ghcr.io/deanopen/slim-email-server:<version>-one-folder`. Name a version instead of `latest`, so a reset
   doesn't change it, and check it first:
   `gh attestation verify oci://ghcr.io/deanopen/slim-email-server:<version>-one-folder --repo DeanOpen/slim-email-server`
2. Make a key with `openssl rand -base64 32`. Save it as a RunPod secret named
   `slim_email_key`, and keep a copy in your password manager.
3. Create a template from [runpod-template.json](runpod-template.json), with that
   version. To update later, change the version there and reset the Pod.
4. Create a Pod from it. Choose:
   - **Secure Cloud**, whose public address should stay the same.
   - **A network volume**, if the data must survive the Pod's end. A volume disk
     survives stops, but is deleted with the Pod.
5. In the Pod's web terminal, run `slim-email-server link` and open the link in
   Slim Email.

## Good to know

- **Use TCP, not HTTP.** The template exposes `8787/tcp`, where devices meet the
  server's own certificate. RunPod's HTTP proxy ends the encryption itself, so it
  could read everything, and it cuts connections after 100 seconds.
- **The port changes whenever the Pod resets.** The server reads the new one from
  `RUNPOD_PUBLIC_IP` and `RUNPOD_TCP_PORT_8787`. Run `link` again and open it on
  each device; they stay signed in.
- **`SLIM_EMAIL_ALLOW_INTERNET=1`** is in the template, because devices come from
  the internet. Wrong passwords are slowed down, but choose a long one.
- **Never let two Pods use one volume.** Both would send your scheduled mail. The
  server locks its folder, but it isn't known whether that lock reaches another
  machine on a network volume.
- RunPod's own volume encryption covers volume disks, not network volumes.
- **No backups from inside a Pod yet.** `backup` needs the server to be stopped,
  which ends the container. Until that changes, the volume is the only copy.

## To test before relying on it

- [ ] Sending mail: RunPod doesn't say whether ports 465 and 587 are open to the
      outside. Send a message to yourself first.
- [ ] The database on a network volume, also after the Pod is killed.
- [ ] The lock with two Pods on one network volume.
- [ ] `slim-email-server link` in the web terminal, without settings of its own.
- [ ] The address after a reset.
- [ ] Which address the server sees for visitors. If it is the same for all, one
      stranger's wrong passwords slow down your sign-in too.
