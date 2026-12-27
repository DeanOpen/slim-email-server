//! Subscriptions and what waits for them, in `control.db`: encrypted, and safe
//! from a power cut.

use super::relay::Relayed;
use super::{FromServer, Scope, Show, Subscribe, Subscription, Transport};
use crate::control::{Control, DEVICE_IDLE};
use crate::crypto;
use anyhow::Result;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

const DAY: i64 = 24 * 60 * 60 * 1000;
/// Messages kept for a device, and for how long.
const MOST_WAITING: i64 = 200;
const KEPT: i64 = 7 * DAY;
/// How long what was told can be taken back; the engine watches it as long.
const TOLD: i64 = 30 * DAY;
/// More messages than this at once become one count: those missed while the
/// server was stopped, and any that wait for a relay.
const MOST_AT_ONCE: usize = 10;
/// Messages taken back in one go.
const MOST_TAKEN_BACK: usize = 100;
/// A subscription nobody used for this long ends.
const IDLE: i64 = 60 * DAY;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mail {
    pub account: i64,
    pub thread: i64,
    pub message: i64,
    pub sender: String,
    pub subject: String,
    pub excerpt: String,
    pub at: i64,
    /// The inbox tab it is in: `important`, `other`, `split:3` or `label:7`.
    pub tab: String,
    /// Whether the settings shared by all devices would announce it.
    pub shared: bool,
}

/// What there is to tell. The same for all devices; each gets as much of it as
/// its subscription allows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum News {
    Message(Mail),
    /// All that came while the server was stopped, the oldest first.
    Missed {
        mails: Vec<Mail>,
    },
    /// These are in another tab now.
    Moved {
        tab: String,
        shared: bool,
        messages: Vec<i64>,
    },
    /// These were read, archived or deleted.
    Gone {
        messages: Vec<i64>,
    },
    /// So many that aren't told one by one.
    More {
        count: u32,
    },
    Test,
}

/// What a device wants to hear about.
struct Choice {
    accounts: Option<Vec<i64>>,
    scope: Scope,
    tabs: Vec<String>,
}

impl Choice {
    /// `existing`: the inbox tabs there are now.
    fn wants_tab(&self, tab: &str, shared: bool, existing: &[String]) -> bool {
        match self.scope {
            Scope::Shared => shared,
            Scope::Important => tab == "important",
            Scope::All => true,
            // Never silent only because its tabs were deleted.
            Scope::Tabs if !self.tabs.iter().any(|tab| existing.contains(tab)) => shared,
            Scope::Tabs => self.tabs.iter().any(|wanted| wanted == tab),
        }
    }

    fn wants(&self, mail: &Mail, existing: &[String]) -> bool {
        self.accounts.as_ref().is_none_or(|accounts| accounts.contains(&mail.account))
            && self.wants_tab(&mail.tab, mail.shared, existing)
    }
}

/// An opened stream's subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscriber {
    pub id: String,
    pub device_id: String,
}

fn key(message: i64) -> String {
    format!("m{message}")
}

fn shorten(text: &str, most: usize) -> String {
    text.chars().take(most).collect()
}

impl Control {
    /// Make or change a device's subscription. Returns its id, a new token and
    /// where its stream begins.
    pub fn subscribe(&self, device_id: &str, wanted: &Subscribe, now: i64) -> Result<(String, String, i64)> {
        let token = format!("n_{}", crypto::random_secret());
        let accounts = wanted.accounts.as_ref().map(serde_json::to_string).transpose()?;
        let tabs = wanted.tabs.as_ref().map(serde_json::to_string).transpose()?;
        self.write(|tx| {
            let id: String = tx.query_row(
                "INSERT INTO subscriptions (id, device_id, next_hash, transport, platform, public_key, relay, relay_address, show,
                                            accounts, cursor, used_at, scope, tabs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11, ?12, ?13)
                 ON CONFLICT (device_id) DO UPDATE SET
                    next_hash = excluded.next_hash, transport = excluded.transport, platform = excluded.platform,
                    public_key = excluded.public_key, relay = excluded.relay, relay_address = excluded.relay_address, show = excluded.show,
                    accounts = excluded.accounts, used_at = excluded.used_at,
                    scope = excluded.scope, tabs = excluded.tabs
                 RETURNING id",
                params![
                    crypto::random_id(),
                    device_id,
                    crypto::hash(&token),
                    serde_json::to_string(&wanted.transport)?,
                    wanted.platform,
                    wanted.public_key,
                    wanted.relay,
                    wanted.relay_address,
                    serde_json::to_string(&wanted.show)?,
                    accounts,
                    now,
                    serde_json::to_string(&wanted.scope)?,
                    tabs,
                ],
                |row| row.get(0),
            )?;
            // Before the first that waits, or the device would skip it.
            let cursor = tx.query_row(
                "SELECT coalesce((SELECT min(cursor) - 1 FROM notices WHERE subscription_id = ?1), cursor)
                 FROM subscriptions WHERE id = ?1",
                [&id],
                |row| row.get(0),
            )?;
            Ok((id, token.clone(), cursor))
        })
    }

    /// Returns the subscription that ended, if there was one.
    pub fn unsubscribe(&self, device_id: &str) -> Result<Option<String>> {
        self.write(|tx| {
            let sql = "DELETE FROM subscriptions WHERE device_id = ?1 RETURNING id";
            Ok(tx.query_row(sql, [device_id], |row| row.get(0)).optional()?)
        })
    }

    pub fn subscription(&self, device_id: &str) -> Result<Option<Subscription>> {
        type Row = (String, String, String, Option<String>, String, Option<String>);
        let sql = "SELECT id, transport, show, accounts, scope, tabs FROM subscriptions WHERE device_id = ?1";
        let found: Option<Row> = self.write(|tx| {
            let row = tx.query_row(sql, [device_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
            });
            Ok(row.optional()?)
        })?;
        let Some((id, transport, show, accounts, scope, tabs)) = found else { return Ok(None) };
        Ok(Some(Subscription {
            id,
            transport: serde_json::from_str(&transport)?,
            show: serde_json::from_str(&show)?,
            accounts: accounts.map(|text| serde_json::from_str(&text)).transpose()?,
            scope: serde_json::from_str(&scope)?,
            tabs: tabs.map(|text| serde_json::from_str(&text)).transpose()?,
            failing_since: None,
            failing_reason: None,
        }))
    }

    /// Whose notification token this is. A new token's first use ends the one
    /// before it.
    pub fn subscriber(&self, token: &str, now: i64) -> Result<Option<Subscriber>> {
        let hash = crypto::hash(token);
        self.write(|tx| {
            let found = tx
                .query_row(
                    "SELECT subscriptions.id, device_id, next_hash IS ?1 FROM subscriptions JOIN devices ON devices.id = device_id
                     WHERE (subscriptions.token_hash = ?1 OR next_hash = ?1) AND used_at > ?2 AND last_seen > ?3 AND transport = ?4",
                    params![hash, now - IDLE, now - DEVICE_IDLE, serde_json::to_string(&Transport::Socket)?],
                    |row| Ok((Subscriber { id: row.get(0)?, device_id: row.get(1)? }, row.get::<_, bool>(2)?)),
                )
                .optional()?;
            let Some((subscriber, new)) = found else { return Ok(None) };
            if new {
                let sql = "UPDATE subscriptions SET token_hash = next_hash, next_hash = NULL WHERE id = ?1";
                tx.execute(sql, [&subscriber.id])?;
            }
            tx.execute("UPDATE subscriptions SET used_at = ?2 WHERE id = ?1", params![subscriber.id, now])?;
            Ok(Some(subscriber))
        })
    }

    /// Whether a subscription goes on. Asked now and then while a stream is
    /// open, which also counts as using it.
    pub fn still_subscribed(&self, id: &str, now: i64) -> Result<bool> {
        self.write(|tx| {
            // Daily is enough, and spares the disk.
            tx.execute("UPDATE subscriptions SET used_at = ?2 WHERE id = ?1 AND used_at < ?2 - ?3", params![id, now, DAY])?;
            let sql = "SELECT EXISTS (SELECT 1 FROM subscriptions JOIN devices ON devices.id = device_id
                                      WHERE subscriptions.id = ?1 AND last_seen > ?2)";
            Ok(tx.query_row(sql, params![id, now - DEVICE_IDLE], |row| row.get(0))?)
        })
    }

    /// Put news into the queue of everyone it is for: all of it, or none.
    /// `existing`: the inbox tabs there are now.
    pub fn announce(&self, news: &[News], existing: &[String], now: i64) -> Result<()> {
        self.write(|tx| {
            tx.execute("DELETE FROM told WHERE at <= ?1", [now - TOLD])?;
            let mut statement = tx.prepare("SELECT id, accounts, scope, tabs FROM subscriptions")?;
            let all = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?;
            let all: Vec<(String, Option<String>, String, Option<String>)> = all.collect::<rusqlite::Result<_>>()?;
            for (id, accounts, scope, tabs) in all {
                let choice = Choice {
                    accounts: accounts.map(|text| serde_json::from_str(&text)).transpose()?,
                    scope: serde_json::from_str(&scope)?,
                    tabs: tabs.map(|text| serde_json::from_str(&text)).transpose()?.unwrap_or_default(),
                };
                for news in news {
                    match news {
                        News::Message(mail) if !choice.wants(mail, existing) => {}
                        News::Missed { mails } => {
                            let wanted: Vec<_> = mails.iter().filter(|mail| choice.wants(mail, existing)).collect();
                            if wanted.len() > MOST_AT_ONCE {
                                add(tx, &id, &News::More { count: wanted.len() as u32 }, now)?;
                            } else {
                                for mail in wanted {
                                    add(tx, &id, &News::Message(mail.clone()), now)?;
                                }
                            }
                        }
                        News::Moved { tab, shared, .. } if choice.wants_tab(tab, *shared, existing) => {}
                        News::Moved { messages, .. } => {
                            // All of a tab, when somebody changes its rules.
                            for messages in messages.chunks(MOST_TAKEN_BACK) {
                                add(tx, &id, &News::Gone { messages: messages.to_vec() }, now)?;
                            }
                        }
                        news => add(tx, &id, news, now)?,
                    }
                }
            }
            Ok(())
        })
    }

    /// One for a single device. False without a subscription.
    pub fn announce_test(&self, device_id: &str, now: i64) -> Result<bool> {
        self.write(|tx| {
            let sql = "SELECT id FROM subscriptions WHERE device_id = ?1";
            let id: Option<String> = tx.query_row(sql, [device_id], |row| row.get(0)).optional()?;
            if let Some(id) = &id {
                add(tx, id, &News::Test, now)?;
            }
            Ok(id.is_some())
        })
    }

    /// The next messages after `cursor`, as the device may see them now.
    pub fn waiting(&self, id: &str, cursor: i64, now: i64) -> Result<Vec<FromServer>> {
        self.write(|tx| {
            trim(tx, id, now)?;
            let show: Option<String> =
                tx.query_row("SELECT show FROM subscriptions WHERE id = ?1", [id], |row| row.get(0)).optional()?;
            let Some(show) = show else { return Ok(Vec::new()) };
            let show = serde_json::from_str(&show)?;
            let mut statement = tx.prepare(
                "UPDATE notices SET sent = 1 WHERE subscription_id = ?1 AND cursor IN
                    (SELECT cursor FROM notices WHERE subscription_id = ?1 AND cursor > ?2 ORDER BY cursor LIMIT 50)
                 RETURNING cursor, news",
            )?;
            let rows = statement.query_map(params![id, cursor], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
            let mut messages = Vec::new();
            for row in rows {
                let (cursor, news) = row?;
                messages.push((cursor, message(cursor, serde_json::from_str(&news)?, show)));
            }
            // RETURNING promises no order.
            messages.sort_by_key(|(cursor, _)| *cursor);
            Ok(messages.into_iter().map(|(_, message)| message).collect())
        })
    }

    /// The device dealt with everything up to `cursor`.
    pub fn acknowledge(&self, id: &str, cursor: i64, now: i64) -> Result<()> {
        self.write(|tx| {
            tx.execute("DELETE FROM notices WHERE subscription_id = ?1 AND cursor <= ?2", params![id, cursor])?;
            tx.execute("UPDATE subscriptions SET used_at = max(used_at, ?2) WHERE id = ?1", params![id, now])?;
            Ok(())
        })
    }

    /// The devices that are reached through a relay.
    pub fn relayed(&self) -> Result<Vec<Relayed>> {
        self.write(|tx| {
            let mut statement =
                tx.prepare("SELECT id, relay, relay_address, public_key FROM subscriptions WHERE transport = ?1 ORDER BY id")?;
            let all = statement.query_map([serde_json::to_string(&Transport::Relay)?], |row| {
                Ok(Relayed { id: row.get(0)?, relay: row.get(1)?, address: row.get(2)?, public_key: row.get(3)? })
            })?;
            Ok(all.collect::<rusqlite::Result<_>>()?)
        })
    }

    /// The device can't be reached at this address any more. One that has
    /// given a new address meanwhile stays.
    pub fn unreachable(&self, id: &str, address: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute("DELETE FROM subscriptions WHERE id = ?1 AND relay_address = ?2", [id, address])?;
            Ok(())
        })
    }

    /// Make a burst small, for a relay that takes only so many a minute: many
    /// messages become one count, and what is taken back goes together.
    pub fn condense(&self, id: &str, now: i64) -> Result<()> {
        self.write(|tx| {
            let mut statement = tx.prepare("SELECT cursor, news FROM notices WHERE subscription_id = ?1 ORDER BY cursor")?;
            let rows = statement.query_map([id], |row| Ok((row.get(0)?, row.get::<_, String>(1)?)))?;
            let (mut shown, mut gone, mut count, mut messages) = (Vec::new(), Vec::new(), 0, 0);
            for row in rows {
                let (cursor, news): (i64, _) = row?;
                match serde_json::from_str(&news)? {
                    News::Message(_) => {
                        (count, messages) = (count + 1, messages + 1);
                        shown.push(cursor);
                    }
                    News::More { count: more } => {
                        count += more;
                        shown.push(cursor);
                    }
                    News::Gone { messages } => gone.push((cursor, messages)),
                    News::Missed { .. } | News::Moved { .. } | News::Test => {}
                }
            }
            // Each takes the place of the last one it stands for.
            let replace = |cursors: &[i64], news: &News| -> Result<()> {
                for cursor in cursors {
                    tx.execute("DELETE FROM notices WHERE subscription_id = ?1 AND cursor = ?2", params![id, cursor])?;
                }
                tx.execute(
                    "INSERT INTO notices (subscription_id, cursor, message, news, sent, added_at) VALUES (?1, ?2, NULL, ?3, 0, ?4)",
                    params![id, cursors.last(), serde_json::to_string(news)?, now],
                )?;
                Ok(())
            };
            if messages > MOST_AT_ONCE {
                replace(&shown, &News::More { count })?;
            }
            let (mut cursors, mut together) = (Vec::new(), Vec::new());
            for (cursor, messages) in gone {
                if !cursors.is_empty() && together.len() + messages.len() > MOST_TAKEN_BACK {
                    replace(&cursors, &News::Gone { messages: std::mem::take(&mut together) })?;
                    cursors.clear();
                }
                cursors.push(cursor);
                together.extend(messages);
            }
            if cursors.len() > 1 {
                replace(&cursors, &News::Gone { messages: together })?;
            }
            Ok(())
        })
    }

    pub fn end_idle_subscriptions(&self, now: i64) -> Result<()> {
        self.write(|tx| {
            tx.execute("DELETE FROM subscriptions WHERE used_at <= ?1", [now - IDLE])?;
            Ok(())
        })
    }
}

fn message(cursor: i64, news: News, show: Show) -> FromServer {
    match news {
        News::Message(Mail { account, thread, message, sender, subject, excerpt, at, .. }) => FromServer::Show {
            cursor,
            key: key(message),
            account,
            thread,
            message,
            title: (show != Show::None).then_some(sender),
            // Nothing at all for a message the owner wants to keep covered.
            body: Some(format!("{subject}\n{excerpt}").trim().to_string()).filter(|body| show == Show::Full && !body.is_empty()),
            at,
        },
        News::Gone { messages } => FromServer::Clear { cursor, keys: messages.into_iter().map(key).collect() },
        News::More { count } => FromServer::More { cursor, count },
        News::Test => FromServer::Test { cursor },
        // Never in a queue: `announce` turns them into others.
        News::Missed { .. } | News::Moved { .. } => FromServer::Unknown,
    }
}

fn add(tx: &Transaction, id: &str, news: &News, now: i64) -> Result<()> {
    let (message, news) = match news {
        News::Gone { messages } => {
            let mut told = Vec::new();
            for message in messages {
                let sql = "DELETE FROM notices WHERE subscription_id = ?1 AND message = ?2 RETURNING sent";
                let sent: Option<bool> = tx.query_row(sql, params![id, message], |row| row.get(0)).optional()?;
                let sql = "DELETE FROM told WHERE subscription_id = ?1 AND message = ?2";
                let known = tx.execute(sql, params![id, message])? > 0;
                // One it never got needs no taking back.
                if known && sent != Some(false) {
                    told.push(*message);
                }
            }
            if told.is_empty() {
                return Ok(());
            }
            (None, News::Gone { messages: told })
        }
        News::Message(mail) => {
            // The same again, after a crash between two steps.
            tx.execute("DELETE FROM notices WHERE subscription_id = ?1 AND message = ?2", params![id, mail.message])?;
            let sql = "INSERT OR REPLACE INTO told (subscription_id, message, at) VALUES (?1, ?2, ?3)";
            tx.execute(sql, params![id, mail.message, now])?;
            let short = Mail {
                sender: shorten(&mail.sender, 100),
                subject: shorten(&mail.subject, 200),
                excerpt: shorten(&mail.excerpt, 200),
                ..mail.clone()
            };
            (Some(mail.message), News::Message(short))
        }
        news => (None, news.clone()),
    };
    // Follows the clock: after a restore, a device must not take new messages
    // for ones it had.
    let cursor: i64 = tx.query_row(
        "UPDATE subscriptions SET cursor = max(cursor + 1, ?2) WHERE id = ?1 RETURNING cursor",
        params![id, now],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO notices (subscription_id, cursor, message, news, sent, added_at) VALUES (?1, ?2, ?3, ?4, 0, ?5)",
        params![id, cursor, message, serde_json::to_string(&news)?, now],
    )?;
    trim(tx, id, now)
}

/// Replace what is too old or too much by one count.
fn trim(tx: &Transaction, id: &str, now: i64) -> Result<()> {
    let sql = "SELECT max(cursor), count(*) FROM notices WHERE subscription_id = ?1 AND added_at <= ?2";
    let (mut last, _): (Option<i64>, i64) = tx.query_row(sql, params![id, now - KEPT], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let waiting: i64 = tx.query_row("SELECT count(*) FROM notices WHERE subscription_id = ?1", [id], |row| row.get(0))?;
    if waiting > MOST_WAITING {
        // One place is for the count.
        let sql = "SELECT cursor FROM notices WHERE subscription_id = ?1 ORDER BY cursor LIMIT 1 OFFSET ?2";
        let over: i64 = tx.query_row(sql, params![id, waiting - MOST_WAITING], |row| row.get(0))?;
        last = last.max(Some(over));
    }
    let Some(last) = last else { return Ok(()) };
    let mut statement = tx.prepare("DELETE FROM notices WHERE subscription_id = ?1 AND cursor <= ?2 RETURNING news")?;
    let removed = statement.query_map(params![id, last], |row| row.get::<_, String>(0))?;
    let mut count = 0;
    for news in removed {
        count += match serde_json::from_str(&news?)? {
            News::Message(_) => 1,
            News::More { count } => count,
            News::Missed { .. } | News::Moved { .. } | News::Gone { .. } | News::Test => 0,
        };
    }
    if count > 0 {
        tx.execute(
            "INSERT INTO notices (subscription_id, cursor, message, news, sent, added_at) VALUES (?1, ?2, NULL, ?3, 0, ?4)",
            params![id, last, serde_json::to_string(&News::More { count })?, now],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::CodeKind;
    use crate::control::tests::open;

    fn wanted(show: Show, accounts: Option<Vec<i64>>) -> Subscribe {
        Subscribe {
            transport: Transport::Socket,
            platform: "android".into(),
            public_key: None,
            relay: None,
            relay_address: None,
            show,
            accounts,
            scope: Scope::Shared,
            tabs: None,
        }
    }

    fn mail(message: i64) -> News {
        let (sender, subject, excerpt) = ("Bob".into(), format!("Subject {message}"), "Hello".into());
        let (tab, shared) = ("important".into(), true);
        News::Message(Mail { account: 1, thread: message * 10, message, sender, subject, excerpt, at: 5, tab, shared })
    }

    /// Mail in a tab that the shared settings announce, or don't.
    fn mail_in(tab: &str, shared: bool, message: i64) -> Mail {
        let News::Message(mail) = mail(message) else { unreachable!() };
        Mail { tab: tab.into(), shared, ..mail }
    }

    /// The owner's laptop and phone.
    fn devices() -> (tempfile::TempDir, Control, String, String) {
        let (dir, control) = open();
        let (code, _) = control.create_code(CodeKind::Setup, None, 0).unwrap();
        let laptop = control.set_up(&code, "ann", "h", "recovery", "Laptop", 0).unwrap().unwrap().id;
        let (code, _) = control.create_code(CodeKind::Pair, None, 0).unwrap();
        let phone = control.pair(&code, "Phone", 1).unwrap().unwrap().id;
        (dir, control, laptop, phone)
    }

    fn cursor(message: &FromServer) -> i64 {
        match message {
            FromServer::Show { cursor, .. }
            | FromServer::Clear { cursor, .. }
            | FromServer::More { cursor, .. }
            | FromServer::Test { cursor } => *cursor,
            other => panic!("{other:?}"),
        }
    }

    fn keys(messages: &[FromServer]) -> Vec<String> {
        let keys = messages.iter().map(|message| match message {
            FromServer::Show { key, .. } => key.clone(),
            FromServer::Clear { keys, .. } => format!("-{}", keys.join(",")),
            FromServer::More { count, .. } => format!("+{count}"),
            _ => "?".into(),
        });
        keys.collect()
    }

    #[test]
    fn subscribing_again_changes_nothing_and_a_lost_answer_cuts_nobody_off() {
        let (_dir, control, laptop, _) = devices();
        let (id, first, _) = control.subscribe(&laptop, &wanted(Show::Full, None), 10).unwrap();
        assert!(control.subscriber(&first, 11).unwrap().is_some());
        // The answer with this one is lost.
        let (again, lost, _) = control.subscribe(&laptop, &wanted(Show::Full, None), 12).unwrap();
        assert_eq!(again, id);
        assert_eq!(control.subscriber(&first, 13).unwrap().unwrap().id, id);
        let (_, second, _) = control.subscribe(&laptop, &wanted(Show::Full, None), 14).unwrap();
        assert!(control.subscriber(&lost, 15).unwrap().is_none());
        assert!(control.subscriber(&first, 15).unwrap().is_some());
        // Used once, the new one ends the old one.
        assert!(control.subscriber(&second, 16).unwrap().is_some());
        assert!(control.subscriber(&first, 17).unwrap().is_none());
        assert!(control.subscriber(&second, 18).unwrap().is_some());
    }

    #[test]
    fn a_notification_token_is_no_sign_in_and_ends_with_the_device() {
        let (_dir, control, laptop, phone) = devices();
        let (_, token, _) = control.subscribe(&laptop, &wanted(Show::Full, None), 10).unwrap();
        assert!(control.session(&token, 11).unwrap().is_none());
        control.revoke_device(&phone).unwrap();
        assert!(control.subscriber(&token, 12).unwrap().is_some());
        control.revoke_device(&laptop).unwrap();
        assert!(control.subscriber(&token, 13).unwrap().is_none());

        let (_dir, control, laptop, _) = devices();
        let (id, token, _) = control.subscribe(&laptop, &wanted(Show::Full, None), 10).unwrap();
        control.revoke_all().unwrap();
        assert!(control.subscriber(&token, 11).unwrap().is_none() && !control.still_subscribed(&id, 11).unwrap());
    }

    #[test]
    fn unused_subscriptions_end() {
        let (_dir, control, laptop, phone) = devices();
        let (id, token, _) = control.subscribe(&laptop, &wanted(Show::Full, None), 0).unwrap();
        let (_, idle, _) = control.subscribe(&phone, &wanted(Show::Full, None), 0).unwrap();
        assert!(control.still_subscribed(&id, 59 * DAY).unwrap());
        assert!(control.subscriber(&idle, IDLE).unwrap().is_none());
        control.end_idle_subscriptions(IDLE).unwrap();
        assert!(control.unsubscribe(&phone).unwrap().is_none());
        assert!(control.subscriber(&token, IDLE).unwrap().is_some());
    }

    #[test]
    fn messages_wait_until_acknowledged_and_show_only_what_they_may() {
        let (_dir, control, laptop, phone) = devices();
        let (full, _, start) = control.subscribe(&laptop, &wanted(Show::Full, None), 10).unwrap();
        let (other, ..) = control.subscribe(&phone, &wanted(Show::Full, Some(vec![2])), 10).unwrap();
        for message in 1..=3 {
            control.announce(&[mail(message)], &[], 20).unwrap();
        }
        assert!(control.waiting(&other, 0, 20).unwrap().is_empty(), "another account");
        let waiting = control.waiting(&full, start, 20).unwrap();
        assert_eq!(keys(&waiting), ["m1", "m2", "m3"]);
        assert!(waiting.is_sorted_by_key(cursor) && cursor(&waiting[0]) > start);
        // Again after a lost connection, and not after the answer.
        assert_eq!(control.waiting(&full, start, 20).unwrap(), waiting);
        assert_eq!(keys(&control.waiting(&full, cursor(&waiting[0]), 20).unwrap()), ["m2", "m3"]);
        control.acknowledge(&full, cursor(&waiting[1]), 20).unwrap();
        assert_eq!(keys(&control.waiting(&full, 0, 20).unwrap()), ["m3"]);

        // A new subscription doesn't skip what waits, and shows less of it.
        let text = |show| {
            let (_, _, start) = control.subscribe(&laptop, &wanted(show, None), 30).unwrap();
            serde_json::to_string(&control.waiting(&full, start, 30).unwrap()).unwrap()
        };
        assert!(text(Show::Full).contains("Subject 3\\nHello"));
        let sender = text(Show::Sender);
        assert!(sender.contains("Bob") && !sender.contains("Subject") && !sender.contains("Hello"));
        let none = text(Show::None);
        assert!(none.contains("m3") && !none.contains("Bob") && !none.contains("Subject"));
    }

    #[test]
    fn what_is_read_elsewhere_is_taken_back() {
        let (_dir, control, laptop, phone) = devices();
        let (shown, ..) = control.subscribe(&laptop, &wanted(Show::Full, None), 10).unwrap();
        let (away, ..) = control.subscribe(&phone, &wanted(Show::Full, None), 10).unwrap();
        control.announce(&[mail(1)], &[], 20).unwrap();
        control.announce(&[mail(2)], &[], 20).unwrap();
        let had = control.waiting(&shown, 0, 20).unwrap();
        control.acknowledge(&shown, cursor(&had[0]), 20).unwrap();
        control.announce(&[News::Gone { messages: vec![1, 2] }], &[], 21).unwrap();
        // One was dealt with, the other maybe: both are taken back.
        assert_eq!(keys(&control.waiting(&shown, 0, 21).unwrap()), ["-m1,m2"]);
        // This one never heard of them.
        assert!(control.waiting(&away, 0, 21).unwrap().is_empty());
        // The same message twice is one.
        control.announce(&[mail(3)], &[], 22).unwrap();
        control.announce(&[mail(3)], &[], 23).unwrap();
        assert_eq!(keys(&control.waiting(&away, 0, 23).unwrap()), ["m3"]);
    }

    #[test]
    fn too_many_or_too_old_become_one_count() {
        let (_dir, control, laptop, _) = devices();
        let (id, ..) = control.subscribe(&laptop, &wanted(Show::Full, None), 10).unwrap();
        for message in 1..=260 {
            control.announce(&[mail(message)], &[], 20).unwrap();
        }
        let mut all = Vec::new();
        loop {
            let next = control.waiting(&id, all.last().map_or(0, cursor), 20).unwrap();
            if next.is_empty() {
                break;
            }
            all.extend(next);
        }
        assert_eq!(all.len() as i64, MOST_WAITING);
        assert_eq!(keys(&all)[..2], ["+61", "m62"]);
        assert_eq!(keys(&all).last().unwrap(), "m260");
        assert!(all.is_sorted_by_key(cursor));

        control.announce(&[mail(300)], &[], 20 + KEPT - 1).unwrap();
        assert_eq!(keys(&control.waiting(&id, 0, 20 + KEPT).unwrap()), ["+260", "m300"]);
    }

    #[test]
    fn each_device_chooses_its_mail() {
        let (_dir, control, laptop, phone) = devices();
        let existing = ["important", "other", "split:3", "label:7"].map(String::from);
        let tabs = |tabs: &[&str]| Some(tabs.iter().map(|tab| tab.to_string()).collect::<Vec<_>>());
        let news = [
            News::Message(mail_in("important", false, 1)),
            News::Message(mail_in("other", true, 2)),
            News::Message(mail_in("split:3", false, 3)),
            News::Message(Mail { account: 2, ..mail_in("label:7", false, 4) }),
        ];
        let mut now = 20;
        for (scope, tabs, accounts, wanted_keys) in [
            (Scope::Shared, None, None, vec!["m2"]),
            (Scope::Important, None, None, vec!["m1"]),
            (Scope::All, None, None, vec!["m1", "m2", "m3", "m4"]),
            (Scope::All, None, Some(vec![2]), vec!["m4"]),
            (Scope::Tabs, tabs(&["split:3", "label:7"]), None, vec!["m3", "m4"]),
            // One of them was deleted, then all.
            (Scope::Tabs, tabs(&["split:3", "split:9"]), None, vec!["m3"]),
            (Scope::Tabs, tabs(&["split:9"]), None, vec!["m2"]),
        ] {
            now += 10;
            control.unsubscribe(&phone).unwrap();
            let choice = Subscribe { scope, tabs: tabs.clone(), ..wanted(Show::Full, accounts) };
            let (id, ..) = control.subscribe(&phone, &choice, now).unwrap();
            let kept = control.subscription(&phone).unwrap().unwrap();
            assert_eq!((kept.scope, &kept.tabs), (scope, &tabs));
            control.announce(&news, &existing, now).unwrap();
            assert_eq!(keys(&control.waiting(&id, 0, now).unwrap()), wanted_keys, "{scope:?} {tabs:?}");
        }
        // The laptop's choice is its own.
        assert!(control.subscription(&laptop).unwrap().is_none());
    }

    #[test]
    fn missed_mail_is_counted_for_each_device() {
        let (_dir, control, laptop, phone) = devices();
        let (all, ..) = control.subscribe(&laptop, &Subscribe { scope: Scope::All, ..wanted(Show::Full, None) }, 10).unwrap();
        let important = Subscribe { scope: Scope::Important, ..wanted(Show::Full, None) };
        let (few, ..) = control.subscribe(&phone, &important, 10).unwrap();
        // Eleven newsletters don't hide the one that matters.
        let mut mails: Vec<Mail> = (1..=11).map(|message| mail_in("other", false, message)).collect();
        mails.push(mail_in("important", true, 12));
        control.announce(&[News::Missed { mails }], &[], 20).unwrap();
        assert_eq!(keys(&control.waiting(&all, 0, 20).unwrap()), ["+12"]);
        assert_eq!(keys(&control.waiting(&few, 0, 20).unwrap()), ["m12"]);
    }

    #[test]
    fn mail_that_moves_is_taken_back_only_where_it_was_shown() {
        let (_dir, control, laptop, phone) = devices();
        let important = Subscribe { scope: Scope::Important, ..wanted(Show::Full, None) };
        let (few, ..) = control.subscribe(&laptop, &important, 10).unwrap();
        let (all, ..) = control.subscribe(&phone, &Subscribe { scope: Scope::All, ..important.clone() }, 10).unwrap();
        let mails = [News::Message(mail_in("important", true, 1)), News::Message(mail_in("other", true, 2))];
        control.announce(&mails, &[], 20).unwrap();
        for id in [&few, &all] {
            let last = cursor(control.waiting(id, 0, 20).unwrap().last().unwrap());
            control.acknowledge(id, last, 20).unwrap();
        }
        let moved = |tab: &str, message| News::Moved { tab: tab.into(), shared: true, messages: vec![message] };
        control.announce(&[moved("other", 1), moved("important", 2)], &[], 21).unwrap();
        assert_eq!(keys(&control.waiting(&few, 0, 21).unwrap()), ["-m1"]);
        assert!(control.waiting(&all, 0, 21).unwrap().is_empty());
        // Read afterwards: only who still shows it hears of it.
        control.announce(&[News::Gone { messages: vec![1, 2] }], &[], 22).unwrap();
        assert_eq!(keys(&control.waiting(&few, 0, 22).unwrap()), ["-m1"]);
        assert_eq!(keys(&control.waiting(&all, 0, 22).unwrap()), ["-m1,m2"]);
    }

    #[test]
    fn a_burst_becomes_one_count_and_one_clearing() {
        let (_dir, control, laptop, _) = devices();
        let (id, ..) = control.subscribe(&laptop, &wanted(Show::Full, None), 10).unwrap();
        let now = |control: &Control| keys(&control.waiting(&id, 0, 20).unwrap());
        // These were shown before.
        for message in (70..=72).chain(100..199) {
            control.announce(&[mail(message)], &[], 15).unwrap();
        }
        control.acknowledge(&id, 1000, 15).unwrap();
        for message in 1..=10 {
            control.announce(&[mail(message)], &[], 20).unwrap();
        }
        control.condense(&id, 20).unwrap();
        assert_eq!(now(&control).len(), 10, "that few stay as they are");
        control.announce(&[mail(11), News::More { count: 14 }], &[], 20).unwrap();
        for message in [70, 71, 72] {
            control.announce(&[News::Gone { messages: vec![message] }], &[], 20).unwrap();
        }
        for _ in 0..2 {
            control.condense(&id, 20).unwrap();
            assert_eq!(now(&control), ["+25", "-m70,m71,m72"]);
        }
        // The next one comes by itself again.
        control.announce(&[mail(12)], &[], 20).unwrap();
        control.condense(&id, 20).unwrap();
        assert_eq!(now(&control), ["+25", "-m70,m71,m72", "m12"]);
        control.announce(&[News::Gone { messages: (100..199).collect() }], &[], 20).unwrap();
        control.condense(&id, 20).unwrap();
        assert_eq!(now(&control).len(), 4, "not too many together");
    }

    #[test]
    fn acknowledging_twice_or_late_is_harmless_and_counts_as_use() {
        let (_dir, control, laptop, _) = devices();
        let (id, ..) = control.subscribe(&laptop, &wanted(Show::Full, None), 10).unwrap();
        for message in 1..=5 {
            control.announce(&[mail(message)], &[], 20).unwrap();
        }
        let all = control.waiting(&id, 0, 20).unwrap();
        for message in [3, 3, 1] {
            control.acknowledge(&id, cursor(&all[message]), 20).unwrap();
            assert_eq!(control.waiting(&id, 0, 20).unwrap(), all[4..]);
        }
        control.acknowledge(&id, 0, 50 * DAY).unwrap();
        control.end_idle_subscriptions(100 * DAY).unwrap();
        assert!(control.unsubscribe(&laptop).unwrap().is_some());
    }

    #[test]
    fn cursors_dont_go_back_after_a_restore() {
        let (_dir, control, laptop, _) = devices();
        let (id, token, _) = control.subscribe(&laptop, &wanted(Show::Full, None), 1000).unwrap();
        control.announce(&[mail(1)], &[], 1000).unwrap();
        // The device went on to here before the old copy came back.
        let ahead = 5000;
        control.mark_restored().unwrap();
        assert!(control.waiting(&id, 0, 6000).unwrap().is_empty(), "old news");
        assert_eq!(control.subscriber(&token, 6000).unwrap().unwrap().id, id);
        control.announce(&[mail(2)], &[], 6000).unwrap();
        assert_eq!(keys(&control.waiting(&id, ahead, 6000).unwrap()), ["m2"]);
    }
}
