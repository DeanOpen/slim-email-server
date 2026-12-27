// Android phones, through Firebase Cloud Messaging (HTTP v1).

import { type Env, type Message, type Phone, Failure, PATIENCE, retryAfter } from "./common.ts";
import { forgetSignIn, signIn, statement } from "./crypto.ts";

const SIGN_IN = "https://oauth2.googleapis.com/token";
const SCOPE = "https://www.googleapis.com/auth/firebase.messaging";
const DAY = 24 * 60 * 60;

interface Account {
  project_id: string;
  client_email: string;
  private_key: string;
}

/// `null` when this relay has no Firebase project.
export function firebase(env: Env) {
  const { FIREBASE_SERVICE_ACCOUNT: secret, FIREBASE_PROJECT_ID: projectId, FIREBASE_APP_ID: appId, FIREBASE_API_KEY: apiKey } = env;
  if (!secret || !projectId || !appId || !apiKey) return null;
  const account = JSON.parse(secret) as Account;
  // Phones would register at one project and we would send through another.
  if (account.project_id !== projectId) {
    console.error("FIREBASE_PROJECT_ID and the service account belong to different projects");
    return null;
  }
  // An app id is 1:<sender>:android:<app>.
  return { account, client: { projectId, appId, apiKey, senderId: appId.split(":")[1] ?? "" } };
}

export async function sendFirebase(env: Env, phone: Phone, message: Message, now: number): Promise<void> {
  const account = firebase(env)!.account;
  // Another project's sign-in must not be used after a change.
  const name = `firebase ${account.client_email}`;
  const token = await signIn(env, name, now, () => googleToken(account, now));
  const quiet = message.kind === "clear";
  const body = {
    message: {
      token: phone.token,
      data: { c: message.ciphertext },
      // High wakes a sleeping phone. One that then shows nothing is trusted
      // less, so taking a notification back may wait. No collapse key: Firebase
      // keeps only four per phone and would drop mail.
      android: { priority: quiet ? "NORMAL" : "HIGH", ttl: `${message.kind === "test" ? 300 : DAY}s` },
    },
  };
  const response = await fetch(`https://fcm.googleapis.com/v1/projects/${account.project_id}/messages:send`, {
    method: "POST",
    headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
    body: JSON.stringify(body),
    redirect: "manual",
    signal: AbortSignal.timeout(PATIENCE),
  });
  const answer = await response.text();
  if (response.ok) return;
  const says = (word: string) => answer.includes(word);
  const { status } = response;
  if (says("UNREGISTERED") || says("SENDER_ID_MISMATCH")) throw new Failure(410, "gone");
  // Which field is wrong: the token, or something of ours.
  if (status === 400) throw says("message.token") || says("registration token") ? new Failure(410, "gone") : new Failure(400, "invalid");
  console.error("Google answered", status);
  if (status === 401) await forgetSignIn(env, name);
  throw new Failure(503, "unavailable", retryAfter(response, 60_000));
}

async function googleToken(account: Account, now: number) {
  const claims = { iss: account.client_email, scope: SCOPE, aud: SIGN_IN, iat: now, exp: now + 3600 };
  const assertion = await statement(account.private_key, "RS256", { typ: "JWT" }, claims);
  const response = await fetch(SIGN_IN, {
    method: "POST",
    body: new URLSearchParams({ grant_type: "urn:ietf:params:oauth:grant-type:jwt-bearer", assertion }),
    redirect: "manual",
    signal: AbortSignal.timeout(PATIENCE),
  });
  if (!response.ok) {
    await response.body?.cancel();
    console.error("Google refused the sign-in with", response.status);
    throw new Failure(503, "unavailable", 300_000);
  }
  const { access_token, expires_in } = (await response.json()) as { access_token: string; expires_in: number };
  // Some minutes early, so it doesn't run out on the way.
  return { token: access_token, until: now + expires_in - 300 };
}
