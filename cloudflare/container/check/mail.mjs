// The least a mail provider can be: an empty mailbox, and a way out that keeps
// what it is given.
import { createServer } from "node:net";
import { createServer as createTlsServer, TLSSocket } from "node:tls";

const listen = (server) => new Promise((resolve) => server.listen(0, "127.0.0.1", () => resolve(server.address().port)));

/** Calls `take(line)` for each line; it returns false for "stop reading". */
function lines(socket, take) {
  let rest = "";
  const read = (data) => {
    rest += data.toString("latin1");
    for (let end; (end = rest.indexOf("\r\n")) >= 0; ) {
      const line = rest.slice(0, end);
      rest = rest.slice(end + 2);
      if (take(line) === false) return socket.off("data", read);
    }
  };
  socket.on("data", read).on("error", () => {});
}

export class Mail {
  sent = [];
  /** The whole messages, in the same order. */
  messages = [];
  /** Called with the whole message, before the answer to it. */
  onMessage = () => {};

  async listen(tls) {
    this.servers = [createTlsServer(tls, (socket) => this.mailbox(socket)), createServer((socket) => this.way(socket, tls))];
    [this.imapPort, this.smtpPort] = await Promise.all(this.servers.map(listen));
  }

  mailbox(socket) {
    const say = (line) => socket.writable && socket.write(`${line}\r\n`);
    let idle = null;
    let literal = null;
    say("* OK ready");
    lines(socket, (line) => {
      if (literal) {
        literal.left -= line.length + 2;
        if (literal.left > 0) return;
        say(`${literal.tag} OK done`);
        literal = null;
        return;
      }
      if (idle && line.toUpperCase() === "DONE") {
        say(`${idle} OK done`);
        idle = null;
        return;
      }
      // What follows a stored message.
      if (!line) return;
      const [tag, ...words] = line.split(" ");
      const command = (words[0].toUpperCase() === "UID" ? words[1] : words[0]).toUpperCase();
      if (command === "APPEND") {
        literal = { tag, left: Number(line.match(/\{(\d+)\+?\}$/)[1]) };
        return say("+ go on");
      }
      if (command === "IDLE") {
        idle = tag;
        return say("+ waiting");
      }
      if (command === "CAPABILITY") say("* CAPABILITY IMAP4rev1 IDLE UIDPLUS");
      if (command === "LIST") {
        say('* LIST (\\HasNoChildren) "/" INBOX');
        say('* LIST (\\HasNoChildren \\Sent) "/" Sent');
      }
      if (command === "SEARCH") say("* SEARCH");
      if (command === "STATUS") say(`* STATUS ${words[1]} (MESSAGES 0 UIDNEXT 1 UIDVALIDITY 1 UNSEEN 0)`);
      if (command === "SELECT" || command === "EXAMINE") {
        say("* FLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft)");
        say("* 0 EXISTS");
        say("* 0 RECENT");
        say("* OK [UIDVALIDITY 1] valid");
        say("* OK [UIDNEXT 1] next");
      }
      say(`${tag} OK done`);
    });
  }

  way(plain, tls) {
    plain.write("220 ready\r\n");
    const talk = (socket) => {
      let message = null;
      const say = (line) => socket.writable && socket.write(`${line}\r\n`);
      lines(socket, (line) => {
        if (message) {
          if (line !== ".") return void message.push(line);
          this.sent.push(message.find((line) => line.startsWith("Subject: "))?.slice(9));
          this.messages.push(message.join("\n"));
          message = null;
          if (this.onMessage(this.sent.at(-1)) !== "no answer") say("250 taken");
          return;
        }
        const command = line.split(" ")[0].toUpperCase();
        if (command === "EHLO") say(`250-check\r\n${socket === plain ? "250-STARTTLS\r\n" : ""}250-AUTH PLAIN LOGIN\r\n250 8BITMIME`);
        else if (command === "STARTTLS") {
          say("220 go on");
          const secure = new TLSSocket(plain, { isServer: true, ...tls });
          talk(secure);
          return false;
        } else if (command === "AUTH") say("235 welcome");
        else if (command === "DATA") {
          message = [];
          say("354 go on");
        } else say(command === "QUIT" ? "221 bye" : "250 fine");
      });
    };
    talk(plain);
  }

  close() {
    for (const server of this.servers) server.close();
  }
}
