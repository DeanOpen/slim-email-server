// iPhones, through the Apple Push Notification service.

import { type Env, type Message, type Phone, Failure, PATIENCE, retryAfter } from "./common.ts";
import { forgetSignIn, signIn, statement } from "./crypto.ts";

const DAY = 24 * 60 * 60;

/// `null` when this relay has no Apple key.
export function apple(env: Env) {
  const { APNS_KEY: key, APNS_KEY_ID: keyId, APNS_TEAM_ID: team, APNS_TOPIC: topic } = env;
  return key && keyId && team && topic ? { key, keyId, team, topic } : null;
}

export async function sendApple(env: Env, phone: Phone, message: Message, now: number): Promise<void> {
  const { key, keyId, team, topic } = apple(env)!;
  const name = `apple ${team} ${keyId}`;
  // Apple wants a new one after 20 to 60 minutes.
  const make = async () => ({ token: await statement(key, "ES256", { kid: keyId }, { iss: team, iat: now }), until: now + 40 * 60 });
  const token = await signIn(env, name, now, make);
  const quiet = message.kind === "clear";
  const aps = quiet
    ? { "content-available": 1 }
    : // The app replaces the text. These words show only if it can't.
      { alert: { title: "Slim Email", body: "New email" }, "mutable-content": 1, sound: "default" };
  const response = await fetch(`https://${phone.sandbox ? "api.sandbox" : "api"}.push.apple.com/3/device/${phone.token}`, {
    method: "POST",
    headers: {
      authorization: `bearer ${token}`,
      "apns-topic": topic,
      "apns-push-type": quiet ? "background" : "alert",
      "apns-priority": quiet ? "5" : "10",
      "apns-expiration": String(now + (message.kind === "test" ? 300 : DAY)),
      "apns-collapse-id": message.id,
    },
    body: JSON.stringify({ aps, c: message.ciphertext }),
    redirect: "manual",
    signal: AbortSignal.timeout(PATIENCE),
  });
  const answer = await response.text();
  if (response.ok) return;
  const { status } = response;
  if (status === 410 || /BadDeviceToken|DeviceTokenNotForTopic/.test(answer)) throw new Failure(410, "gone");
  if (status === 413) throw new Failure(413, "too_large");
  console.error("Apple answered", status);
  // Not for other reasons: Apple refuses who makes new ones all the time.
  if (answer.includes("ExpiredProviderToken")) await forgetSignIn(env, name);
  if (status === 400) throw new Failure(400, "invalid");
  throw new Failure(503, "unavailable", retryAfter(response, 60_000));
}
