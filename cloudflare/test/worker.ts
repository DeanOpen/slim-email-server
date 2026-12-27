import { MailServer } from "../src/server";
import { FakeContainer } from "./fake";

export { default, Gateway } from "../src/index";

const containers = new WeakMap<object, FakeContainer>();

export class TestServer extends MailServer {
  fake = new FakeContainer();

  protected override get container(): Container {
    // Asked for by the constructor too, before fields exist.
    let fake = containers.get(this);
    if (!fake) containers.set(this, (fake = new FakeContainer()));
    this.fake = fake;
    return fake as unknown as Container;
  }
}
