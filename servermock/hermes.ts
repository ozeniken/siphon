/**
 * Minimal Hermes pubsub server, run in the same process as the HLS mock.
 *
 * The daemon's client is `crates/daemon/src/hermes.rs`; it reads every payload
 * nested under a key named after the message type (real Hermes' shape), and it
 * matches notifications to subscriptions by the id echoed from `subscribe`.
 * The `pubsub` field is a JSON *string*, parsed a second time by the daemon.
 */
import { type Connection, serveWebSocket } from "./ws.ts";

/** The channel every other one raids: `MOCK_RAID=login:id`. */
const [RAID_LOGIN, RAID_ID] = (process.env.MOCK_RAID ?? "mocktarget:1").split(":");
const RAID_SECONDS = 90;

interface Subscription {
  id: string;
  topic: string;
  video: boolean;
  upSent: boolean;
  downSent: boolean;
}

interface Client {
  connection: Connection;
  subs: Map<string, Subscription>;
  timers: Set<NodeJS.Timeout>;
}

function sendJson(client: Client, value: object): void {
  client.connection.sendText(JSON.stringify(value));
}

/** Runs `send` in `ms`, unless the client is gone by then. */
function later(client: Client, ms: number, send: () => void): void {
  const timer = setTimeout(() => {
    client.timers.delete(timer);
    send();
  }, ms);
  client.timers.add(timer);
}

function notify(client: Client, sub: Subscription, type: string): void {
  notifyPayload(client, sub, { type });
}

function notifyPayload(client: Client, sub: Subscription, payload: object): void {
  sendJson(client, {
    type: "notification",
    notification: {
      subscription: { id: sub.id, topic: sub.topic },
      pubsub: JSON.stringify(payload),
    },
  });
}

/**
 * Confirms one `subscribe`, echoing the id the client chose, and schedules what
 * that topic replays.
 */
function handleSubscribe(
  client: Client,
  message: Record<string, any>,
  ended: () => boolean,
): void {
  const id: unknown = message.subscribe?.id;
  const topic: unknown = message.subscribe?.pubsub?.topic;
  if (typeof id !== "string" || typeof topic !== "string") {
    return;
  }
  const sub: Subscription = {
    id,
    topic,
    video: topic.startsWith("video-playback-by-id."),
    upSent: false,
    downSent: false,
  };
  client.subs.set(id, sub);
  console.log(`hermes: subscribe ${topic} (${id})`);
  sendJson(client, {
    type: "subscribeResponse",
    subscribeResponse: { result: "ok", subscription: { id, topic } },
  });

  if (topic.startsWith("pinned-chat-updates-v1.")) {
    // One pin shortly after subscribing, in the shape Twitch sends (the
    // 2026-12-15 capture on pooshy1k), so the card path is exercisable.
    later(client, 800, () => {
      const now = Math.floor(Date.now() / 1000);
      notifyPayload(client, sub, {
        type: "pin-message",
        data: {
          id: "mock-pin-1",
          pinned_by: { id: "1", login: "mockmod", display_name: "MockMod" },
          message: {
            id: "mock-pinned-msg-1",
            sender: {
              id: "424242",
              login: "mockfan",
              display_name: "MockFan",
              badges: [{ id: "subscriber", version: "6" }],
              chat_color: "#FF7F50",
            },
            content: {
              text: "mock pinned message Kappa",
              fragments: [{ text: "mock pinned message " }, { text: "Kappa", emote: { id: "25" } }],
            },
            type: "MOD",
            starts_at: now,
            updated_at: now,
            ends_at: now + 1200,
            sent_at: now - 5,
          },
        },
      });
    });
  } else if (topic.startsWith("predictions-channel-v1.")) {
    later(client, 800, () => {
      const now = new Date().toISOString();
      notifyPayload(client, sub, {
        type: "event-created",
        data: {
          timestamp: now,
          event: {
            id: "mock-prediction-1",
            channel_id: sub.topic.split(".")[1],
            created_at: now,
            ended_at: null,
            locked_at: null,
            prediction_window_seconds: 300,
            status: "ACTIVE",
            title: "mock prediction",
            winning_outcome_id: null,
            outcomes: [
              { id: "mock-outcome-yes", color: "BLUE", title: "yes", total_points: 0, total_users: 0, top_predictors: [], badge: { version: "blue-1", set_id: "predictions" } },
              { id: "mock-outcome-no", color: "PINK", title: "no", total_points: 0, total_users: 0, top_predictors: [], badge: { version: "pink-2", set_id: "predictions" } },
            ],
          },
        },
      });
    });
  } else if (topic.startsWith("polls.")) {
    const channel = topic.split(".")[1];
    const poll: MockPoll = polls.get(channel) ?? { channel, startedAt: Date.now(), votes: [5, 3], yours: [0, 0] };
    polls.set(channel, poll);
    later(client, 800, () => {
      notifyPayload(client, sub, {
        type: "POLL_CREATE",
        data: { poll: pollPayload(poll) },
      });
    });
  } else if (topic.startsWith("community-points-channel-v1.")) {
    later(client, 800, () => {
      notifyPayload(client, sub, {
        type: "reward-redeemed",
        data: {
          redemption: {
            id: crypto.randomUUID(),
            user: { id: "424242", login: "mockfan", display_name: "MockFan" },
            reward: { id: "00000000-0000-4000-8000-000000000001", title: "Hydrate!", cost: 25 },
            redeemed_at: new Date().toISOString(),
          },
        },
      });
    });
  } else if (topic.startsWith("raid.")) {
    const source = topic.split(".")[1];
    if (source === RAID_ID) return;
    const raid = {
      id: `mock-raid-${source}-${Date.now()}`,
      source_id: source,
      target_id: RAID_ID,
      target_login: RAID_LOGIN,
      target_display_name: RAID_LOGIN,
      viewer_count: 22,
      force_raid_now_seconds: RAID_SECONDS,
      raid_created_at: Math.floor(Date.now() / 1000),
    };
    later(client, 800, () => notifyPayload(client, sub, { type: "raid_update_v2", raid }));
    later(client, RAID_SECONDS * 1000, () => notifyPayload(client, sub, { type: "raid_go_v2", raid }));
  } else if (topic.startsWith("hype-train-events-v2.")) {
    later(client, 800, () => {
      notifyPayload(client, sub, {
        type: "hype-train-start",
        data: {
          id: "mock-train-1",
          expiresAt: new Date(Date.now() + 300_000).toISOString(),
          isGoldenKappaTrain: false,
          progress: { goal: 1600, progression: 600, total: 600, level: { value: 2, goal: 1600 } },
        },
      });
    });
  } else if (sub.video) {
    // stream-up is not replayed by Twitch, so tests rely on this mock to
    // produce it once shortly after the subscription is confirmed. The end
    // check below only sends stream-down to subscriptions that already got
    // their stream-up; a late subscriber gets both here instead.
    later(client, 1000, () => {
      sub.upSent = true;
      notify(client, sub, "stream-up");
      if (ended() && !sub.downSent) {
        sub.downSent = true;
        notify(client, sub, "stream-down");
      }
    });
  }
}

function handleMessage(client: Client, text: string, ended: () => boolean): void {
  let message: Record<string, unknown>;
  try {
    const parsed: unknown = JSON.parse(text);
    if (!parsed || typeof parsed !== "object") {
      return;
    }
    message = parsed as Record<string, unknown>;
  } catch {
    return;
  }
  switch (message.type) {
    case "subscribe":
      handleSubscribe(client, message, ended);
      return;
    case "authenticate":
      sendJson(client, {
        type: "authenticateResponse",
        authenticateResponse: { result: "ok" },
      });
      return;
    default:
      return;
  }
}

/** Every live socket, for server-side pushes (such as spent points below). */
const liveClients = new Set<Client>();

/** Pushes one `community-points-user-v1` notification to whichever
 * sockets subscribed to that user's topic (`main.ts` calls this when a
 * decoded SendEvents heartbeat credits mock points, or some are spent). */
export function notifyPoints(userId: string, payload: object): void {
  pushToTopic(`community-points-user-v1.${userId}`, payload);
}

/** Pushes one `user-emote-entitlements-v1` notification. */
export function notifyEmotes(userId: string, payload: object): void {
  pushToTopic(`user-emote-entitlements-v1.${userId}`, payload);
}

interface MockPoll {
  channel: string;
  startedAt: number;
  votes: [number, number];
  yours: [number, number];
}

const POLL_TITLES = ["Pancakes", "Waffles"];
const POLL_SECONDS = 180;
/** What another vote costs once the free one is spent. */
export const POLL_POINTS = 50;
const polls = new Map<string, MockPoll>();

/** One poll as the `polls` topic spells it. */
function pollPayload(poll: MockPoll) {
  const count = (total: number) => ({ total, base: total, channel_points: 0 });
  const left = poll.startedAt + POLL_SECONDS * 1000 - Date.now();
  return {
    poll_id: `mock-poll-${poll.channel}`,
    poll_type: "STANDARD",
    owned_by: poll.channel,
    created_by: poll.channel,
    title: "What's for breakfast?",
    started_at: new Date(poll.startedAt).toISOString(),
    ended_at: null,
    ended_by: null,
    duration_seconds: POLL_SECONDS,
    remaining_duration_milliseconds: Math.max(left, 0),
    status: left > 0 ? "ACTIVE" : "COMPLETED",
    settings: {
      multi_choice: { is_enabled: true },
      channel_points_votes: { is_enabled: true, cost: POLL_POINTS },
    },
    choices: POLL_TITLES.map((title, i) => ({
      choice_id: `mock-choice-${i}`,
      title,
      votes: count(poll.votes[i]),
      tokens: { channel_points: 0 },
      total_voters: poll.votes[i],
    })),
    votes: count(poll.votes[0] + poll.votes[1]),
    tokens: { channel_points: 0 },
    total_voters: poll.votes[0] + poll.votes[1],
    top_channel_points_contributor: null,
  };
}

/** Answers `voteInPoll`: takes `points` for a vote after the free one. */
export function votePoll(input: any, pay: (points: number) => boolean) {
  const refuse = (code: string) => ({ voter: null, error: { code } });
  const poll = [...polls.values()].find((poll) => `mock-poll-${poll.channel}` === input?.pollID);
  if (!poll || pollPayload(poll).status !== "ACTIVE") return refuse("POLL_NOT_ACTIVE");
  const choice = [0, 1].find((i) => `mock-choice-${i}` === input.choiceID);
  if (choice === undefined) return refuse("INVALID_CHOICE_ID");
  if (poll.yours[0] + poll.yours[1] > 0) {
    if (input.tokens?.channelPoints !== POLL_POINTS) return refuse("TOKENS_REQUIRED");
    if (!pay(POLL_POINTS)) return refuse("INSUFFICIENT_COMMUNITY_POINTS_BALANCE");
  }
  poll.votes[choice] += 1;
  poll.yours[choice] += 1;
  pushToTopic(`polls.${poll.channel}`, { type: "POLL_UPDATE", data: { poll: pollPayload(poll) } });
  const choices = poll.yours
    .map((total, i) => ({ pollChoice: { id: `mock-choice-${i}` }, votes: { total } }))
    .filter((entry) => entry.votes.total > 0);
  return { voter: { id: "mock-voter", choices }, error: null };
}

/** Pushes what became of a held message of whichever account listens. */
export function notifyHeld(room: string, id: string, status: string): void {
  const payload = { type: "automod_caught_message", data: { message_id: id, status } };
  for (const client of liveClients) {
    for (const sub of client.subs.values()) {
      if (sub.topic.startsWith("user-moderation-notifications.") && sub.topic.endsWith(`.${room}`)) {
        notifyPayload(client, sub, payload);
      }
    }
  }
}

export function pushToTopic(topic: string, payload: object): void {
  for (const client of liveClients) {
    for (const sub of client.subs.values()) {
      if (sub.topic === topic) {
        notifyPayload(client, sub, payload);
      }
    }
  }
}

/** Starts the websocket server on 127.0.0.1:8001/v1. */
export function startHermes(ended: () => boolean): void {
  const onOpen = (connection: Connection) => {
    const client: Client = { connection, subs: new Map(), timers: new Set() };
    liveClients.add(client);
    // Twitch announces its keepalive interval in the welcome. The daemon drops
    // a socket after two missed intervals, so periodic keepalives keep long
    // (slow-speed) test runs connected.
    sendJson(client, { type: "welcome", welcome: { keepaliveSec: 15 } });
    client.timers.add(setInterval(() => sendJson(client, { type: "keepalive" }), 10_000));
    return {
      onText: (text: string) => handleMessage(client, text, ended),
      onClose: () => {
        for (const timer of client.timers) {
          clearTimeout(timer);
        }
        liveClients.delete(client);
      },
    };
  };

  // The playlist generators declare ENDLIST at the same instant: both use the
  // simulated `content_now >= streamDuration` clock, not a subscribed channel.
  // Only confirmed (stream-up) subscriptions get stream-down here; otherwise a
  // subscription accepted right at the end would be notified twice.
  const endCheck = setInterval(() => {
    if (!ended()) {
      return;
    }
    clearInterval(endCheck);
    for (const client of liveClients) {
      for (const sub of client.subs.values()) {
        if (sub.video && sub.upSent && !sub.downSent) {
          sub.downSent = true;
          notify(client, sub, "stream-down");
        }
      }
    }
  }, 100);

  serveWebSocket(8001, "/v1", onOpen, () => {
    console.log("hermes: ws://127.0.0.1:8001/v1");
  });
}
