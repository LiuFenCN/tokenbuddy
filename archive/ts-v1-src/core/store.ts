/**
 * 存储层：只做两件事 —— 记 run、记事件。
 *
 * 刻意不在这里写任务表 / Agent 表的投影：那些都是 events 的派生读模型，
 * 由 reducer 重放得出即可。等真的需要按状态查询再补投影（schema 里已经留好表）。
 *
 * 两种实现：
 *   SqliteStore —— node:sqlite（Node 22+，零依赖、无需编译原生模块）
 *   MemoryStore —— 内存版，给测试和"没跑通 SQLite 也不耽误看逻辑"兜底
 */
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import type { RunId } from '../shared/entities.ts';
import type { AppEvent } from '../shared/events.ts';

export type RunStatus = 'running' | 'awaiting_review' | 'done' | 'rejected' | 'failed' | 'cancelled';

export interface RunRecord {
  id: RunId;
  userInput: string;
  inputSource?: 'text' | 'stt';
  status: RunStatus;
  summary?: string;
  startedAt: number;
  parentRunId?: RunId;
}

export interface RunPatch {
  status: RunStatus;
  summary?: string;
  tokensIn?: number;
  tokensOut?: number;
  costUsd?: number;
  endedAt: number;
}

export interface Store {
  readonly kind: 'sqlite' | 'memory';
  createRun(r: RunRecord): void;
  appendEvent(e: AppEvent): void;
  finishRun(id: RunId, patch: RunPatch): void;
  loadEvents(runId: RunId): AppEvent[];
  loadRun(id: RunId): (RunRecord & { endedAt?: number }) | undefined;
  close(): void;
}

const SCHEMA_PATH = join(import.meta.dirname, '..', 'server', 'db', 'schema.sql');

/* ------------------------------------------------------------------ *
 * 内存实现
 * ------------------------------------------------------------------ */
export class MemoryStore implements Store {
  readonly kind = 'memory' as const;
  private runs = new Map<string, RunRecord & { endedAt?: number }>();
  private events = new Map<string, AppEvent[]>();

  createRun(r: RunRecord): void {
    this.runs.set(r.id, { ...r });
  }

  appendEvent(e: AppEvent): void {
    const list = this.events.get(e.correlation) ?? [];
    list.push(e);
    this.events.set(e.correlation, list);
  }

  finishRun(id: RunId, patch: RunPatch): void {
    const r = this.runs.get(id);
    if (!r) return;
    r.status = patch.status;
    if (patch.summary !== undefined) r.summary = patch.summary;
    r.endedAt = patch.endedAt;
  }

  loadEvents(runId: RunId): AppEvent[] {
    return [...(this.events.get(runId) ?? [])].sort((a, b) => a.seq - b.seq);
  }

  loadRun(id: RunId) {
    const r = this.runs.get(id);
    return r ? { ...r } : undefined;
  }

  close(): void {}
}

/* ------------------------------------------------------------------ *
 * SQLite 实现
 * ------------------------------------------------------------------ */
interface SqliteDb {
  exec(sql: string): void;
  prepare(sql: string): {
    run(...params: unknown[]): unknown;
    get(...params: unknown[]): unknown;
    all(...params: unknown[]): unknown[];
  };
  close(): void;
}

export class SqliteStore implements Store {
  readonly kind = 'sqlite' as const;
  private readonly db: SqliteDb;

  constructor(db: SqliteDb) {
    this.db = db;
    db.exec(readFileSync(SCHEMA_PATH, 'utf8'));
  }

  createRun(r: RunRecord): void {
    this.db
      .prepare(
        `INSERT INTO runs (id, user_input, input_source, status, started_at, parent_run_id)
         VALUES (?, ?, ?, ?, ?, ?)`,
      )
      .run(r.id, r.userInput, r.inputSource ?? 'text', r.status, r.startedAt, r.parentRunId ?? null);
  }

  appendEvent(e: AppEvent): void {
    this.db
      .prepare(
        `INSERT INTO events (id, run_id, seq, type, ts, origin, target, causation_id, payload, schema_v)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
      )
      .run(
        e.id,
        e.correlation,
        e.seq,
        e.type,
        e.ts,
        e.origin,
        e.target ?? null,
        e.causation ?? null,
        JSON.stringify(e.payload),
        e.v,
      );
  }

  finishRun(id: RunId, patch: RunPatch): void {
    this.db
      .prepare(
        `UPDATE runs SET status = ?, summary = ?, tokens_in = ?, tokens_out = ?,
                         cost_usd = ?, ended_at = ?
         WHERE id = ?`,
      )
      .run(
        patch.status,
        patch.summary ?? null,
        patch.tokensIn ?? 0,
        patch.tokensOut ?? 0,
        patch.costUsd ?? 0,
        patch.endedAt,
        id,
      );
  }

  loadEvents(runId: RunId): AppEvent[] {
    const rows = this.db
      .prepare(
        `SELECT id, run_id, seq, type, ts, origin, target, causation_id, payload, schema_v
         FROM events WHERE run_id = ? ORDER BY seq`,
      )
      .all(runId) as Array<Record<string, unknown>>;

    return rows.map((r) => ({
      id: r.id,
      type: r.type,
      ts: r.ts,
      origin: r.origin,
      ...(r.target ? { target: r.target } : {}),
      payload: JSON.parse(String(r.payload)),
      correlation: r.run_id,
      ...(r.causation_id ? { causation: r.causation_id } : {}),
      seq: r.seq,
      v: r.schema_v,
    }) as AppEvent);
  }

  loadRun(id: RunId) {
    const row = this.db
      .prepare(`SELECT id, user_input, input_source, status, summary, started_at, ended_at FROM runs WHERE id = ?`)
      .get(id) as Record<string, unknown> | undefined;
    if (!row) return undefined;
    return {
      id: row.id as RunId,
      userInput: String(row.user_input),
      inputSource: row.input_source as 'text' | 'stt',
      status: row.status as RunStatus,
      summary: row.summary === null ? undefined : String(row.summary),
      startedAt: Number(row.started_at),
      endedAt: row.ended_at === null ? undefined : Number(row.ended_at),
    };
  }

  close(): void {
    this.db.close();
  }
}

/* ------------------------------------------------------------------ *
 * 工厂：优先 SQLite，环境不支持时安静降级
 * ------------------------------------------------------------------ */
export async function openStore(target: string): Promise<Store> {
  try {
    const { DatabaseSync } = (await import('node:sqlite')) as unknown as {
      DatabaseSync: new (p: string) => SqliteDb;
    };
    return new SqliteStore(new DatabaseSync(target));
  } catch (err) {
    const hint = err instanceof Error ? err.message : String(err);
    console.warn(`[store] SQLite 不可用（${hint}），降级为内存存储。想落库请加 --experimental-sqlite。`);
    return new MemoryStore();
  }
}
