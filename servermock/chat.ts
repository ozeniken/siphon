/**
 * Minimal Twitch IRC-over-WebSocket mock, beside the Hermes one (8001).
 *
 * The daemon's chat client (`crates/daemon/src/chat.rs`) connects here when
 * `SIPHON_CHAT_URL` points at it: it sends `PASS`/`NICK`/`CAP REQ`, joins
 * rooms, and sends `PRIVMSG`s. This server answers the greeting, echoes
 * joins with the `ROOMSTATE`/`USERSTATE` pair Twitch sends, replays a small
 * scripted exchange per room (an emote-ranged message, a reply, an action,
 * a sub notice, messages paid with Bits, one from a shared chat, then a deletion), and answers a client's own `PRIVMSG` as
 * Twitch does, after `CHAT_ANSWER_MS`: a `USERSTATE` and a canned reply from a
 * mock fan, a slow-mode `NOTICE` when the text has "refuse" in it, or nothing
 * when it has "ignore". With "hold" in it, AutoMod holds the message until a
 * moderator lets it through, or denies it if it has "deny" too.
 */
import { notifyHeld } from "./hermes.ts";
import { type Connection, serveWebSocket } from "./ws.ts";

interface Client {
  connection: Connection;
  nick: string;
}

function sendLine(client: Client, line: string): void {
  client.connection.sendText(`${line}\r\n`);
}

/** The other channel in every room's shared chat. */
export const SHARED_CHANNEL_ID = "9900";

const ANSWER_MS = Number(process.env.CHAT_ANSWER_MS ?? 0);
/** How long a moderator thinks about a held message. */
const REVIEW_MS = Number(process.env.CHAT_REVIEW_MS ?? 5000);

/** Finds a channel's ID by its name. */
let roomId: (login: string) => string = () => "";

let seq = 0;
function msgId(): string {
  seq += 1;
  return `mock-msg-${seq}`;
}

function privmsg(channel: string, user: string, display: string, text: string, extraTags = ""): string {
  const now = Date.now();
  return (
    `@badges=subscriber/6;color=#FF7F50;display-name=${display};emotes=;first-msg=0;id=${msgId()};mod=0;subscriber=1;tmi-sent-ts=${now};turbo=0;user-id=424242;user-type= ${extraTags}` +
    `:${user}!${user}@${user}.tmi.twitch.tv PRIVMSG #${channel} :${text}`
  );
}

/** The scripted exchange replayed on every join. */
function replay(client: Client, channel: string): void {
  const now = Date.now();
  const firstId = msgId();
  sendLine(
    client,
    `@badges=subscriber/6;color=#FF7F50;display-name=MockFan;emotes=25:6-10;id=${firstId};mod=0;subscriber=1;tmi-sent-ts=${now};user-id=424242;user-type= :mockfan!mockfan@mockfan.tmi.twitch.tv PRIVMSG #${channel} :hello Kappa world`,
  );
  sendLine(
    client,
    `@badges=;color=#1E90FF;display-name=MockFan;id=${msgId()};reply-parent-display-name=MockFan;reply-parent-msg-body=hello\\sKappa\\sworld;reply-parent-msg-id=${firstId};reply-parent-user-id=424242;reply-parent-user-login=mockfan;reply-thread-parent-msg-id=${firstId};reply-thread-parent-user-login=mockfan;tmi-sent-ts=${now};user-id=424242;user-type= :mockfan!mockfan@mockfan.tmi.twitch.tv PRIVMSG #${channel} :@MockFan nice one`,
  );
  sendLine(
    client,
    privmsg(channel, "mockfan", "MockFan", "\u0001ACTION waves at chat\u0001"),
  );
  sendLine(
    client,
    `@badges=subscriber/12;id=${msgId()};msg-id=sub;msg-param-cumulative-months=3;msg-param-sub-plan=Prime;system-msg=MockSub\\ssubscribed\\sat\\sTier\\s1.;tmi-sent-ts=${now};user-id=777;user-type= :mocksub!mocksub@mocksub.tmi.twitch.tv USERNOTICE #${channel} :thanks for the show`,
  );
  sendLine(
    client,
    `@badges=premium/1;color=#00FF7F;display-name=BigFan;emotes=25:9-13;id=${msgId()};msg-id=gigantified-emote-message;tmi-sent-ts=${now};user-id=555;user-type= :bigfan!bigfan@bigfan.tmi.twitch.tv PRIVMSG #${channel} :so large Kappa`,
  );
  for (const effect of ["simmer", "rainbow-eclipse", "cosmic-abyss"]) {
    sendLine(
      client,
      `@animation-id=${effect};badges=premium/1;color=#00FF7F;display-name=BigFan;emotes=25:21-25;id=${msgId()};msg-id=animated-message;tmi-sent-ts=${now};user-id=555;user-type= :bigfan!bigfan@bigfan.tmi.twitch.tv PRIVMSG #${channel} :what a play that was Kappa`,
    );
  }
  for (const [tag, text] of [
    ["msg-id=highlighted-message", "What is your username though, I could not find it Kappa"],
    ["custom-reward-id=00000000-0000-4000-8000-000000000002", "read this out please"],
  ] as const) {
    sendLine(client, privmsg(channel, "mockfan", "MockFan", text).replace("@", `@${tag};`));
  }
  // Sent in the other channel of a shared chat.
  sendLine(
    client,
    privmsg(channel, "partnerfan", "PartnerFan", "hello from the other chat").replace(
      "@",
      `@source-room-id=${SHARED_CHANNEL_ID};`,
    ),
  );
  // A gift to the community: the whole of it, then each person's.
  const gift = (kind: string, params: string, text: string) =>
    `@badges=subscriber/18;color=#05F4FE;display-name=MockGiver;id=${msgId()};login=mockgiver;msg-id=${kind};msg-param-community-gift-id=77;msg-param-sub-plan=1000;${params};system-msg=${text.replaceAll(" ", "\\s")};tmi-sent-ts=${now};user-id=888 :tmi.twitch.tv USERNOTICE #${channel}`;
  const people = ["ViewerOne", "ViewerTwo", "ViewerThree", "ViewerFour", "ViewerFive"];
  sendLine(
    client,
    gift(
      "submysterygift",
      `msg-param-mass-gift-count=${people.length};msg-param-sender-count=10`,
      `MockGiver is gifting ${people.length} Tier 1 Subs to ${channel}'s community! They've gifted a total of 10 in the channel!`,
    ),
  );
  for (const person of people) {
    sendLine(
      client,
      gift(
        "subgift",
        `msg-param-recipient-id=${100 + people.indexOf(person)};msg-param-recipient-display-name=${person};msg-param-recipient-user-name=${person.toLowerCase()}`,
        `MockGiver gifted a Tier 1 sub to ${person}!`,
      ),
    );
  }
  const doomed = msgId();
  sendLine(
    client,
    `@badges=;id=${doomed};tmi-sent-ts=${now};user-id=999;user-type= :spammer!spammer@spammer.tmi.twitch.tv PRIVMSG #${channel} :buy things`,
  );
  sendLine(
    client,
    `@login=spammer;target-msg-id=${doomed};tmi-sent-ts=${now} :tmi.twitch.tv CLEARMSG #${channel} :buy things`,
  );
  // A chatter who is timed out.
  sendLine(
    client,
    `@badges=;display-name=Rowdy;id=${msgId()};tmi-sent-ts=${now};user-id=556;user-type= :rowdy!rowdy@rowdy.tmi.twitch.tv PRIVMSG #${channel} :this chat is terrible`,
  );
  sendLine(
    client,
    `@ban-duration=5400;target-user-id=556;tmi-sent-ts=${now + 1} :tmi.twitch.tv CLEARCHAT #${channel} :rowdy`,
  );
}

const clients = new Set<Client>();

/** AutoMod holds a message of the mock account, and a moderator decides on it. */
export function hold(channel: string, user: string, text: string, tags: string): void {
  const id = msgId();
  const room = roomId(channel);
  notifyHeld(room, id, "PENDING");
  setTimeout(() => {
    if (text.includes("deny")) {
      notifyHeld(room, id, "DENIED");
      return;
    }
    notifyHeld(room, id, "ALLOWED");
    say(channel, user, text, tags);
  }, REVIEW_MS);
}

/** Shows a message in a room of every client. */
export function say(channel: string, user: string, text: string, tags: string): void {
  for (const client of clients) {
    sendLine(
      client,
      `@badges=premium/1;color=#FF69B4;display-name=${user};id=${msgId()};tmi-sent-ts=${Date.now()};user-id=424242;user-type=;${tags} :${user}!${user}@${user}.tmi.twitch.tv PRIVMSG #${channel} :${text}`,
    );
  }
}

function handleLine(client: Client, line: string): void {
  if (line.startsWith("PASS ")) {
    // A signed-in daemon sends its real token here.
    console.log("chat: PASS ***");
    return;
  }
  console.log(`chat: ${line}`);
  if (line.startsWith("NICK ")) {
    client.nick = line.slice(5).trim();
    sendLine(client, `:tmi.twitch.tv CAP * ACK :twitch.tv/commands twitch.tv/tags`);
    sendLine(client, `:tmi.twitch.tv 001 ${client.nick} :Welcome, GLHF!`);
    sendLine(
      client,
      `@display-name=${client.nick};id=${msgId()} :tmi.twitch.tv GLOBALUSERSTATE`,
    );
    return;
  }
  if (line.startsWith("CAP ")) {
    return;
  }
  if (line.startsWith("PING")) {
    sendLine(client, ":tmi.twitch.tv PONG :tmi.twitch.tv");
    return;
  }
  const join = line.match(/^JOIN #(.+)$/);
  if (join) {
    const channel = join[1]!;
    sendLine(client, `:${client.nick}!${client.nick}@${client.nick}.tmi.twitch.tv JOIN #${channel}`);
    sendLine(
      client,
      `@emote-only=0;followers-only=-1;r9k=0;slow=0;subs-only=0 :tmi.twitch.tv ROOMSTATE #${channel}`,
    );
    sendLine(
      client,
      `@color=#FFFFFF;display-name=${client.nick};emote-sets=0;id=${msgId()};mod=1;subscriber=0;turbo=0;user-id=1;user-type= :tmi.twitch.tv USERSTATE #${channel}`,
    );
    sendLine(client, `:tmi.twitch.tv 366 ${client.nick} #${channel} :End of /NAMES list`);
    replay(client, channel);
    return;
  }
  if (line.startsWith("PART ")) {
    const channel = line.slice(5).trim().replace(/^#/, "");
    sendLine(client, `:${client.nick}!${client.nick}@${client.nick}.tmi.twitch.tv PART #${channel}`);
    return;
  }
  const priv = line.match(/PRIVMSG #([^ ]+) :(.*)$/);
  if (priv) {
    const [, channel, text] = priv;
    console.log(`chat: client said in #${channel}: ${text}`);
    const nonce = line.match(/client-nonce=([^; ]+)/)?.[1] ?? "";
    setTimeout(() => {
      if (text!.includes("ignore")) {
        return;
      }
      if (text!.includes("refuse")) {
        sendLine(
          client,
          `@msg-id=msg_slowmode :tmi.twitch.tv NOTICE #${channel} :This room is in slow mode and you are sending messages too quickly. You will be able to talk again in 9 seconds.`,
        );
        return;
      }
      if (text!.includes("hold")) {
        sendLine(
          client,
          `@msg-id=msg_rejected :tmi.twitch.tv NOTICE #${channel} :Hey! Your message is being checked by mods and has not been sent.`,
        );
        hold(channel!, client.nick, text!, "emotes=");
        return;
      }
      sendLine(
        client,
        `@client-nonce=${nonce};color=#FFFFFF;display-name=${client.nick};id=${msgId()};mod=1;user-type= :tmi.twitch.tv USERSTATE #${channel}`,
      );
      sendLine(client, privmsg(channel!, "mockfan", "MockFan", "mock hears you"));
    }, ANSWER_MS);
  }
}

/** Starts the IRC-over-WebSocket mock on 127.0.0.1:8002. */
export function startChat(ids: (login: string) => string): void {
  roomId = ids;
  const onOpen = (connection: Connection) => {
    const client: Client = { connection, nick: "mockuser" };
    clients.add(client);
    return {
      onClose: () => void clients.delete(client),
      onText: (text: string) => {
        for (const line of text.split(/\r?\n/)) {
          if (line.trim()) {
            handleLine(client, line.trim());
          }
        }
      },
    };
  };
  serveWebSocket(8002, "/", onOpen, () => {
    console.log("chat: ws://127.0.0.1:8002/");
  });
}
