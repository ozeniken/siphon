/** What the two fixture builders write and the mock reads. */
import { createHash } from "node:crypto";

export interface ChunkFixture {
  index: number;
  file: string;
  start_ms: number;
  duration_ms: number;
  pdt_ms: number;
}

export interface LiveFixture {
  index: number;
  file: string;
  start_ms: number;
  duration_ms: number;
  sequence: number;
  chunk: number;
}

export interface GroupFixture {
  /** Init segment path, relative to SEGMENTS_DIR. fMP4 only. */
  init?: string;
  /** Twitch's closing empty entry: no media, but it declares a second. */
  eos?: { file: string; start_ms: number; duration_ms: number };
  /** `#EXT-X-STREAM-INF` attributes for the master, from the capture. */
  streamInf?: string;
  live: LiveFixture[];
  chunks: ChunkFixture[];
}

/** One flat TS segment set, shared by both advertised groups. */
export interface TsManifest extends GroupFixture {
  source: string;
  pdt_origin_ms: number;
}

/** An fMP4 set has its own init and fragments per captured group. */
export interface Fmp4Manifest {
  source: string;
  pdt_origin_ms: number;
  groups: { landscape?: GroupFixture; portrait?: GroupFixture };
}

export function pad(n: number, width: number): string {
  return String(n).padStart(width, "0");
}

export function sha256(bytes: Uint8Array): string {
  return createHash("sha256").update(bytes).digest("hex");
}
