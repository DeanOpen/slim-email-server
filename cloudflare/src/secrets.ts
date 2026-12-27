const encoder = new TextEncoder();

async function digest(text: string): Promise<ArrayBuffer> {
  return crypto.subtle.digest("SHA-256", encoder.encode(text));
}

const base64 = (bytes: ArrayBuffer) => btoa(String.fromCharCode(...new Uint8Array(bytes)));

/**
 * The key as the server wants it: 32 bytes in base64. Other long random text
 * is hashed to that, so a password manager can make it. Null: missing or easy
 * to guess.
 */
export async function serverKey(text: string | undefined): Promise<string | null> {
  const trimmed = text?.trim() ?? "";
  if (/^[A-Za-z0-9+/]{43}=$/.test(trimmed)) return trimmed;
  if (trimmed.length < 40 || new Set(trimmed).size < 12) return null;
  return base64(await digest(`slim-email server key\n${trimmed}`));
}

export function goodPassword(text: string | undefined): text is string {
  return (text?.length ?? 0) >= 12 && new Set(text).size >= 6;
}

/** Takes as long for a nearly right text as for a wrong one. */
export async function same(left: string, right: string): Promise<boolean> {
  const [a, b] = await Promise.all([digest(left), digest(right)]);
  return crypto.subtle.timingSafeEqual(a, b);
}
