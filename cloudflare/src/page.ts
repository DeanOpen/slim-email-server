import { renderSVG } from "uqr";

const escape = (text: string) => text.replace(/[&<>"']/g, (sign) => `&#${sign.charCodeAt(0)};`);

const STYLE = `
:root { color-scheme: light dark; --text: #1c1c1e; --soft: #6b6b70; --back: #f6f6f7; --card: #fff; --line: #dcdce0; --main: #1f5fe0; --bad: #b3261e }
@media (prefers-color-scheme: dark) { :root { --text: #f2f2f3; --soft: #a5a5ab; --back: #151517; --card: #1f1f22; --line: #38383d; --main: #6f9dff; --bad: #ff8a80 } }
* { box-sizing: border-box }
body { margin: 0; min-height: 100dvh; display: grid; place-items: center; padding: 24px 16px; background: var(--back); color: var(--text); font: 16px/1.5 system-ui, sans-serif }
main { width: 100%; max-width: 400px; background: var(--card); border: 1px solid var(--line); border-radius: 16px; padding: 24px }
h1 { font-size: 20px; font-weight: 600; margin: 0 0 8px } p { margin: 0 0 16px } .soft { color: var(--soft); font-size: 14px } .bad { color: var(--bad) }
label { display: block; margin-bottom: 16px } input[type=password] { width: 100%; height: 44px; margin-top: 4px; padding: 0 12px; font: inherit; color: inherit; background: var(--back); border: 1px solid var(--line); border-radius: 10px }
.check { display: flex; gap: 10px; align-items: start } .check input { width: 20px; height: 20px; margin: 2px 0 0; flex: none }
button, .button { display: block; width: 100%; min-height: 44px; padding: 10px 16px; font: inherit; font-weight: 600; text-align: center; text-decoration: none; color: var(--card); background: var(--main); border: 0; border-radius: 10px; cursor: pointer }
.qr { background: #fff; border-radius: 12px; padding: 12px; margin-bottom: 16px } .qr svg { display: block; width: 100%; height: auto } code { overflow-wrap: anywhere; font-size: 13px }
`;

async function html(body: string, status = 200): Promise<Response> {
  const hash = btoa(String.fromCharCode(...new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(STYLE)))));
  const page = `<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width"><meta name="robots" content="noindex"><title>Your Slim Email server</title><style>${STYLE}</style><main>${body}</main></html>`;
  return new Response(page, {
    status,
    headers: {
      "Content-Type": "text/html; charset=utf-8",
      "Cache-Control": "no-store",
      "Content-Security-Policy": `default-src 'none'; style-src 'sha256-${hash}'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'`,
      "Referrer-Policy": "same-origin",
      "X-Content-Type-Options": "nosniff",
      "X-Frame-Options": "DENY",
      "Strict-Transport-Security": "max-age=31536000",
    },
  });
}

export function missing(name: "key" | "password"): Promise<Response> {
  const [secret, advice] =
    name === "key"
      ? ["SLIM_EMAIL_KEY", "at least 40 random letters and digits, made by a password manager. Keep a copy, and never change it once you have set up your server"]
      : ["SETUP_PASSWORD", "at least 12 characters. You type it here to connect a device"];
  return html(
    `<h1>One step is missing</h1><p>In the Cloudflare dashboard, open this Worker, then Settings, then Variables and Secrets. Add a secret named <b>${secret}</b>: ${advice}.</p><p class="soft">Then load this page again.</p>`,
    503,
  );
}

export function form(problem?: string, status = 200): Promise<Response> {
  return html(
    `<h1>Connect a device</h1><p>Set up your server, or connect Slim Email again after reinstalling it.</p>
${problem ? `<p class="bad" role="alert">${escape(problem)}</p>` : ""}
<form method="post" action="/connect"><label>Setup password<input type="password" name="password" required autofocus autocomplete="current-password"></label>
<label class="check"><input type="checkbox" name="revoke" value="1"><span>Sign out all other devices<br><span class="soft">For a lost or stolen device</span></span></label>
<button>Create a link</button></form>`,
    status,
  );
}

export function linked(link: string, setUp: boolean): Promise<Response> {
  return html(
    `<h1>${setUp ? "Set up your server" : "Connect this device"}</h1><p>Scan this in Slim Email on another device:</p><div class="qr">${renderSVG(link, { border: 1 })}</div>
<p><a class="button" href="${escape(link)}">Open in Slim Email</a></p><p><code>${escape(link)}</code></p>
<p class="soft">It works once, for ${setUp ? "24 hours" : "10 minutes"}. Whoever has it can use it, so don't share it.</p>`,
  );
}
