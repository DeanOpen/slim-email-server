import type { MailServer } from "./server";

export interface Env {
  SERVER: DurableObjectNamespace<MailServer>;
  BUCKET: R2Bucket;
  MODE?: string;
  CHECK_MINUTES?: string;
  SLIM_EMAIL_KEY?: string;
  SETUP_PASSWORD?: string;
  /** Where the images of open tracking are. Without it there are none. */
  SLIM_EMAIL_OPENS_URL?: string;
}

/** There is one server, so its Durable Object has a fixed name. */
export const NAME = "server";
