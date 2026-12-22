// Type declarations for @elitesql/client (sidecar mode).

export type QueryResult =
  | { columns: string[]; rows: unknown[][] }
  | { inserted: string[]; identity?: { column: string; values: (number | bigint)[] }; lastrowid?: number | bigint | null }
  | { affected: number }
  | { ok: true };

export interface Hit {
  id: string;
  score?: number;
  distance?: number;
  record: Record<string, unknown>;
  /** Highlighted fragment, only when `searchText` was asked for one. */
  snippet?: string;
}

/** A filter value: matched exactly, or a range. */
export type FilterValue =
  | unknown
  | { '>='?: unknown; '>'?: unknown; '<='?: unknown; '<'?: unknown }
  | { between: [unknown, unknown] };

export interface HighlightOptions {
  start?: string;
  stop?: string;
  maxWords?: number;
  ellipsis?: string;
}

export class EliteSQLError extends Error {
  code: number;
  /** Nothing of the failed unit of work can have been published (codes 9, 21). */
  readonly retrySafe: boolean;
  /** The write may already be visible despite the error (codes 17, 1): verify before retrying. */
  readonly maybePublished: boolean;
  static IO: number;
  static CORRUPT: number;
  static CONFLICT_RETRY: number;
  static DATABASE_LOCKED: number;
  static UNIQUE_VIOLATION: number;
  static READ_ONLY: number;
  static MEMORY_LIMIT: number;
  static COMMIT_UNKNOWN: number;
  static QUERY_INTERRUPTED: number;
  static DISK_FULL: number;
  static AUTH: number;
  static TRANSACTION_EXPIRED: number;
  static PERMISSION_DENIED: number;
}

export class SidecarClient {
  static connect(socketPath: string): Promise<SidecarClient>;
  static connect(target: { host?: string; port: number; token: string }): Promise<SidecarClient>;
  ping(): Promise<boolean>;
  query(sql: string, params?: unknown[] | Record<string, unknown>, opts?: { timeoutMs?: number }): Promise<QueryResult>;
  stream(
    sql: string,
    params?: unknown[] | Record<string, unknown>,
    opts?: { batchRows?: number; timeoutMs?: number },
  ): Promise<SidecarQueryCursor>;
  createVectorIndex(
    table: string,
    column: string,
    opts?: { metric?: 'cosine' | 'dot' | 'l2'; mode?: 'sync' | 'async'; m?: number; efConstruction?: number; quantized?: boolean },
  ): Promise<unknown>;
  createTextIndex(
    table: string,
    column: string,
    opts?: { language?: 'es' | null; positions?: boolean },
  ): Promise<unknown>;
  searchVector(
    table: string,
    column: string,
    vector: number[],
    opts?: { topK?: number; efSearch?: number; filter?: Record<string, FilterValue> },
  ): Promise<Hit[]>;
  searchText(
    table: string,
    column: string,
    query: string,
    opts?: {
      topK?: number;
      filter?: Record<string, FilterValue>;
      columns?: string[];
      matchAll?: boolean;
      highlight?: boolean | HighlightOptions;
    },
  ): Promise<Hit[]>;
  searchHybrid(
    table: string,
    opts?: {
      text?: [string, string];
      vector?: [string, number[]];
      topK?: number;
      efSearch?: number;
      filter?: Record<string, FilterValue>;
      matchAll?: boolean;
    },
  ): Promise<Hit[]>;
  checkpoint(): Promise<unknown>;
  compact(): Promise<unknown>;
  /** Waits for requests already sent to be answered, then ends the connection. */
  close(): Promise<void>;
}

export class SidecarQueryCursor implements AsyncIterable<unknown[]> {
  readonly columns: string[];
  readonly done: boolean;
  nextBatch(maxRows?: number): Promise<unknown[][]>;
  close(): Promise<void>;
  [Symbol.asyncIterator](): AsyncIterator<unknown[]>;
}

export function decodeValue(v: unknown): unknown;
/** Exact microseconds since the epoch of a Date decoded by this client. */
export function timestampMicros(date: Date): bigint;
/** JSON.parse that keeps integers beyond 2^53 exact as BigInt. */
export function parseJsonExact(text: string): unknown;
export function encodeParam(v: unknown): unknown;
export function encodeParams(v: unknown[] | Record<string, unknown>): unknown;
