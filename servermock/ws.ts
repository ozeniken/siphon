/**
 * The server side of RFC 6455 that the Hermes and chat mocks share: the
 * upgrade, unmasking and reassembling client messages, ping and close.
 */
import { createHash } from "node:crypto";
import { createServer, type IncomingMessage } from "node:http";
import type { Duplex } from "node:stream";

const GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const OP_CONTINUATION = 0x0;
const OP_TEXT = 0x1;
const OP_BINARY = 0x2;
const OP_CLOSE = 0x8;
const OP_PING = 0x9;
const OP_PONG = 0xa;

/** What a server does with one connection. */
export interface Handlers {
  onText(text: string): void;
  onClose?(): void;
}

/** Server frames are never masked; the client masks every frame it sends. */
function encodeFrame(opcode: number, payload: Buffer): Buffer {
  const len = payload.length;
  let header: Buffer;
  if (len < 126) {
    header = Buffer.from([0x80 | opcode, len]);
  } else if (len <= 0xffff) {
    header = Buffer.alloc(4);
    header[0] = 0x80 | opcode;
    header[1] = 126;
    header.writeUInt16BE(len, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x80 | opcode;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(len), 2);
  }
  return Buffer.concat([header, payload]);
}

export class Connection {
  closed = false;
  #socket: Duplex;
  #buffer: Buffer = Buffer.alloc(0);
  #fragments: Buffer[] = [];
  #fragmentOpcode: number | undefined;

  constructor(socket: Duplex) {
    this.#socket = socket;
  }

  sendText(text: string): void {
    this.#send(OP_TEXT, Buffer.from(text));
  }

  #send(opcode: number, payload: Buffer): void {
    if (!this.closed) {
      this.#socket.write(encodeFrame(opcode, payload));
    }
  }

  /** Unmask and dispatch as many frames as have arrived. */
  receive(chunk: Buffer, onText: (text: string) => void): void {
    this.#buffer = Buffer.concat([this.#buffer, chunk]);
    while (!this.closed) {
      const buffer = this.#buffer;
      if (buffer.length < 2) {
        return;
      }
      const first = buffer[0]!;
      const second = buffer[1]!;
      if ((second & 0x80) === 0) {
        // Every client frame must be masked; there is nothing to recover here.
        this.#socket.destroy();
        return;
      }
      let len = second & 0x7f;
      let offset = 2;
      if (len === 126) {
        if (buffer.length < 4) {
          return;
        }
        len = buffer.readUInt16BE(2);
        offset = 4;
      } else if (len === 127) {
        if (buffer.length < 10) {
          return;
        }
        len = Number(buffer.readBigUInt64BE(2));
        offset = 10;
      }
      const payloadOffset = offset + 4;
      if (buffer.length < payloadOffset + len) {
        return;
      }
      const mask = buffer.subarray(offset, payloadOffset);
      const payload = Buffer.from(buffer.subarray(payloadOffset, payloadOffset + len));
      for (let i = 0; i < payload.length; i++) {
        payload[i]! ^= mask[i % 4]!;
      }
      this.#buffer = buffer.subarray(payloadOffset + len);
      this.#frame((first & 0x80) !== 0, first & 0x0f, payload, onText);
    }
  }

  #frame(fin: boolean, opcode: number, payload: Buffer, onText: (text: string) => void): void {
    switch (opcode) {
      case OP_CONTINUATION:
      case OP_TEXT:
      case OP_BINARY: {
        if (opcode !== OP_CONTINUATION) {
          this.#fragmentOpcode = opcode;
        }
        this.#fragments.push(payload);
        if (!fin) {
          return;
        }
        const kind = this.#fragmentOpcode;
        const text = Buffer.concat(this.#fragments).toString("utf8");
        this.#fragments = [];
        this.#fragmentOpcode = undefined;
        if (kind === OP_TEXT) {
          onText(text);
        }
        return;
      }
      case OP_PING:
        this.#send(OP_PONG, payload);
        return;
      case OP_CLOSE:
        this.#send(OP_CLOSE, payload.subarray(0, 2));
        this.closed = true;
        this.#socket.end();
        return;
      default:
        return;
    }
  }
}

/** Serves WebSocket connections on 127.0.0.1; any path but `path` is refused. */
export function serveWebSocket(
  port: number,
  path: string,
  onOpen: (connection: Connection) => Handlers,
  onListening: () => void,
): void {
  const server = createServer();
  server.on("upgrade", (req: IncomingMessage, socket: Duplex, head: Buffer) => {
    const key = req.headers["sec-websocket-key"];
    const { pathname } = new URL(req.url ?? "/", "http://localhost");
    if (pathname !== path || typeof key !== "string") {
      socket.destroy();
      return;
    }
    const accept = createHash("sha1")
      .update(key + GUID)
      .digest("base64");
    socket.write(
      "HTTP/1.1 101 Switching Protocols\r\n" +
        "Upgrade: websocket\r\n" +
        "Connection: Upgrade\r\n" +
        `Sec-WebSocket-Accept: ${accept}\r\n\r\n`,
    );

    const connection = new Connection(socket);
    const handlers = onOpen(connection);
    const receive = (chunk: Buffer): void => connection.receive(chunk, handlers.onText);
    socket.on("data", receive);
    socket.on("close", () => {
      connection.closed = true;
      handlers.onClose?.();
    });
    socket.on("error", () => {
      socket.destroy();
    });
    // Frames that arrived in the same packet as the upgrade request.
    receive(head);
  });
  server.listen(port, "127.0.0.1", onListening);
}
