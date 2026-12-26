/**
 * Smoke-check the Hermes mock's wire contract with Node's built-in WebSocket:
 *
 *   pnpm dev                 # in one terminal
 *   pnpm exec node hermes-check.ts
 */
import assert from "node:assert/strict";

const ws = new WebSocket("ws://127.0.0.1:8001/v1");
const messages: Record<string, unknown>[] = [];
const subscription = { id: "hermes-check-00000001", topic: "video-playback-by-id.1" };
let subscribed = false;

const deadline = setTimeout(() => {
  console.error("hermes-check: timed out", messages);
  process.exit(1);
}, 5000);

ws.addEventListener("open", () => {
  // The message `hermes.rs` sends.
  ws.send(
    JSON.stringify({
      type: "subscribe",
      id: "hermes-check-message1",
      subscribe: {
        id: subscription.id,
        type: "pubsub",
        pubsub: { topic: subscription.topic },
      },
      timestamp: new Date().toISOString(),
    }),
  );
});

ws.addEventListener("message", (event) => {
  const message = JSON.parse(String(event.data)) as Record<string, any>;
  messages.push(message);
  switch (message.type) {
    case "welcome":
      assert.equal(message.welcome.keepaliveSec, 15);
      break;
    case "subscribeResponse":
      assert.equal(message.subscribeResponse.result, "ok");
      assert.deepEqual(message.subscribeResponse.subscription, subscription);
      subscribed = true;
      break;
    case "notification": {
      const pubsub = JSON.parse(message.notification.pubsub) as Record<string, unknown>;
      assert.equal(pubsub.type, "stream-up");
      assert.ok(subscribed);
      assert.equal(message.notification.subscription.id, subscription.id);
      clearTimeout(deadline);
      console.log("hermes-check: ok");
      ws.close();
      process.exit(0);
    }
    default:
      break;
  }
});

ws.addEventListener("error", (error) => {
  clearTimeout(deadline);
  console.error("hermes-check: socket error", error);
  process.exit(1);
});
