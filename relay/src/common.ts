export interface Env {
  /// 32 random bytes as base64. Seals addresses and stored tokens.
  RELAY_KEY: string;
  /// Android: all four, or none. Only the first is a secret; the others are
  /// what every app of the project carries.
  FIREBASE_SERVICE_ACCOUNT?: string;
  FIREBASE_PROJECT_ID?: string;
  FIREBASE_APP_ID?: string;
  FIREBASE_API_KEY?: string;
  /// iPhone: all four, or none.
  APNS_KEY?: string;
  APNS_KEY_ID?: string;
  APNS_TEAM_ID?: string;
  APNS_TOPIC?: string;
  /// Keeps our sign-ins at Google and Apple, sealed, and who is banned.
  TOKENS?: { get(name: string): Promise<string | null>; put(name: string, value: string, options: { expirationTtl: number }): Promise<void> };
  REGISTER_LIMIT?: Limiter;
  SERVER_LIMIT?: Limiter;
  ADDRESS_LIMIT?: Limiter;
}

interface Limiter {
  limit(options: { key: string }): Promise<{ success: boolean }>;
}

export interface Phone {
  platform: "fcm" | "apns";
  token: string;
  /// Apple's test service, for apps built with Xcode.
  sandbox: boolean;
}

export interface Message {
  id: string;
  kind: "mail" | "clear" | "test";
  ciphertext: string;
}

const MESSAGES: Record<string, string> = {
  not_found: "Not found.",
  invalid: "The request is not valid.",
  not_offered: "This relay doesn't serve this kind of phone.",
  too_many_attempts: "Too many at once. Try again in a minute.",
  too_large: "This is too large to send.",
  bad_signature: "The signature is wrong.",
  bad_time: "The server's clock is wrong.",
  repeated: "This was sent before.",
  banned: "This server may not use this relay any more.",
  wrong_address: "This address belongs to another server or relay.",
  gone: "This phone can't be reached any more.",
  unavailable: "Google, Apple or the relay has a problem.",
};

/// A refusal, on its way to the answer.
export class Failure extends Error {
  readonly status: number;
  readonly code: string;
  readonly retryAfterMs: number | undefined;

  constructor(status: number, code: string, retryAfterMs?: number) {
    super(code);
    this.status = status;
    this.code = code;
    this.retryAfterMs = retryAfterMs;
  }

  response(): Response {
    const { code, retryAfterMs } = this;
    return answer(this.status, { code, message: MESSAGES[code] ?? code, retryAfterMs });
  }
}

export function answer(status: number, body: unknown, headers: Record<string, string> = {}): Response {
  return Response.json(body, {
    status,
    headers: { "cache-control": "no-store", "x-content-type-options": "nosniff", ...headers },
  });
}

/// Seconds since 1970.
export function unix(): number {
  return Math.floor(Date.now() / 1000);
}

/// How long Google or Apple asks to wait, at most an hour.
export function retryAfter(response: Response, otherwise: number): number {
  const seconds = Number(response.headers.get("retry-after"));
  return seconds > 0 ? Math.min(seconds * 1000, 3_600_000) : otherwise;
}

/// Google and Apple must answer within this, or the server tries again later.
export const PATIENCE = 8000;
