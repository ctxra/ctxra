import fs from 'node:fs';
import path from 'node:path';
import { isRecord } from './tokens.js';
import type { HandoffPacket } from './handoff.js';

/**
 * Append-only JSONL store for handoff packets (`.ctxra/handoffs.jsonl`).
 * JSONL was chosen over SQLite for v0.1 so there is no native build step and
 * packets stay diffable in git.
 */
export class HandoffStore {
  readonly filePath: string;

  constructor(filePath: string) {
    this.filePath = filePath;
  }

  save(packet: HandoffPacket): void {
    if (this.get(packet.id)) {
      throw new Error(`Handoff packet ${packet.id} already exists in ${this.filePath}`);
    }
    fs.mkdirSync(path.dirname(this.filePath), { recursive: true });
    fs.appendFileSync(this.filePath, `${JSON.stringify(packet)}\n`, 'utf8');
  }

  /** All saved packets, oldest first. Torn or non-object lines are skipped. */
  all(): HandoffPacket[] {
    let raw: string;
    try {
      if (!fs.existsSync(this.filePath)) return [];
      raw = fs.readFileSync(this.filePath, 'utf8');
    } catch {
      return [];
    }
    const packets: HandoffPacket[] = [];
    for (const line of raw.split('\n')) {
      const trimmed = line.trim();
      if (trimmed === '') continue;
      try {
        const parsed: unknown = JSON.parse(trimmed);
        if (isRecord(parsed) && typeof parsed.id === 'string') packets.push(parsed as unknown as HandoffPacket);
      } catch {
        // skip torn line
      }
    }
    return packets;
  }

  /** Newest first, capped at `limit`. */
  list(limit = 20): HandoffPacket[] {
    const packets = this.all();
    const newestFirst = packets.reverse();
    if (limit <= 0) return [];
    return newestFirst.slice(0, limit);
  }

  get(id: string): HandoffPacket | undefined {
    // Later lines win, so a re-saved id resolves to the newest copy.
    const packets = this.all();
    for (let i = packets.length - 1; i >= 0; i -= 1) {
      const packet = packets[i];
      if (packet && packet.id === id) return packet;
    }
    return undefined;
  }

  latest(): HandoffPacket | undefined {
    const packets = this.all();
    return packets.length > 0 ? packets[packets.length - 1] : undefined;
  }
}
