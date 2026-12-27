//! Commands for the person at the server's own machine. They work while the
//! server runs.

use crate::config::Config;
use crate::server::{self, Data};
use crate::{auth, backup, crypto, keys, now_ms};
use anyhow::{Context, Result, bail, ensure};
use comail_protocol::connect::RecoveryKey;
use serde_json::json;
use std::io::IsTerminal;
use std::path::Path;

pub const HELP: &str = "\
Usage: slim-email-server [command]

Without a command, or with \"serve\", it runs the server.

  link [--json] [--revoke-others]
                          Show a link and QR code for the app: to set the server
                          up, or to connect a device, also after reinstalling
                          the app. Other devices stay signed in, unless you
                          add --revoke-others, for a stolen one
  devices                 List the devices that are signed in
  revoke <device id>      Sign a device out
  reset-password          Set a random password and sign out all devices
  new-recovery-key        Replace the recovery key; the old one stops working
  storage-limit <MB|none> The most disk mail and uploads may take
  backup <file>           Write everything to one encrypted file, or to the
                          output with - (stop the server first)
  restore <file>          Restore a backup into an empty data folder; asks for
                          the recovery key

  host status | start [--at-sign-in] | stop
                          Run the server on this computer, for the desktop app
  healthcheck             Succeeds when the server answers";

pub async fn run(config: &Config, args: &[&str]) -> Result<()> {
    if let ["restore", file] = args {
        eprint!("Recovery key: ");
        let mut text = String::new();
        std::io::stdin().read_line(&mut text)?;
        let key = RecoveryKey::parse(&text).context("this is not a recovery key; check it for mistakes")?;
        backup::restore(config, Path::new(file), &key)?;
        println!("Restored. Start the server again.");
        return Ok(());
    }
    if let ["backup", "-"] = args {
        let mut out = std::io::stdout();
        ensure!(!out.is_terminal(), "send the backup to a file: slim-email-server backup - > mail.backup");
        return backup::write(config, &mut out);
    }
    if let ["backup", file] = args {
        return backup::create(config, Path::new(file));
    }
    let data = Data::open(config)?;
    let control = &data.control;
    match args {
        ["link", options @ ..] if options.iter().all(|option| ["--json", "--revoke-others"].contains(option)) => {
            let links = data.links(config)?;
            let url = links.url()?;
            if options.contains(&"--revoke-others") {
                let count = control.revoke_all()?.len();
                eprintln!("Signed out {count} device(s).");
            }
            if server::Lock::take(config)?.is_some() {
                eprintln!("The server isn't running. Start it before you use the link.");
            }
            let (link, expires_at) = links.create(control, None)?;
            let owner = control.has_owner()?;
            if options.contains(&"--json") {
                let fingerprint = links.fingerprint.as_ref().map(|fingerprint| fingerprint.as_str());
                let place = json!({
                    "link": link, "expiresAt": expires_at, "hasOwner": owner, "url": url, "fingerprint": fingerprint
                });
                println!("{place}");
                return Ok(());
            }
            println!("{}\n", if owner { "Connect a device to your server" } else { "Set up your server" });
            println!("{}", qr(&link)?);
            println!("Scan this in Slim Email, or open this link on the device:\n\n{link}\n");
            println!("It works once, for {}. Don't share it.", if owner { "10 minutes" } else { "24 hours" });
            if links.place.public_url.is_none() {
                println!("The device must be in the same network as the server.");
            }
        }
        ["devices"] => {
            for device in control.devices()? {
                println!("{}  {}  last used {} days ago", device.id, device.name, (now_ms() - device.last_seen) / 86_400_000);
            }
        }
        ["revoke", device] if control.revoke_device(device)? => {}
        ["revoke", _] => bail!("no such device"),
        ["reset-password"] => {
            let (login, _) = control.owner()?.context("the server has no owner yet")?;
            let password = crypto::typed_code();
            control.set_password(&auth::hash_password(password.clone()).await?, None)?;
            println!("Login: {login}\nNew password: {password}");
        }
        ["new-recovery-key"] => {
            control.owner()?.context("the server has no owner yet")?;
            let key = keys::new_recovery_key(&config.data_dir, &data.root)?;
            control.confirm_recovery_key()?;
            println!("New recovery key: {}\nKeep it away from the server. Older backups still need the old one.", key.to_text());
        }
        ["storage-limit", "none"] => control.set_storage_limit(None)?,
        ["storage-limit", megabytes] => {
            let megabytes = megabytes.parse().ok().filter(|mb| *mb > 0).context("give the limit in MB, or none")?;
            control.set_storage_limit(Some(megabytes))?;
        }
        _ => bail!("{HELP}"),
    }
    Ok(())
}

fn qr(link: &str) -> Result<String> {
    use qrcode::render::unicode::Dense1x2;
    let code = qrcode::QrCode::with_error_correction_level(link, qrcode::EcLevel::L)?;
    let drawn = code.render::<Dense1x2>().dark_color(Dense1x2::Dark).light_color(Dense1x2::Light).build();
    if !std::io::stdout().is_terminal() {
        return Ok(drawn);
    }
    // Its own colours: many phones read a code only dark on light, whatever the terminal's theme.
    Ok(drawn.lines().map(|line| format!("\x1b[97;40m{line}\x1b[0m")).collect::<Vec<_>>().join("\n"))
}
