// REQ: API-001, API-005 — pure OpenAPI 3.1 helpers for the built-in API explorer:
// parses `/api/v1/openapi.json`, resolves `$ref` schemas safely, builds example JSON
// request bodies, builds request URLs, and formats copyable `curl` snippets.

export type HttpMethod = 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE';

const METHODS: readonly { key: string; label: HttpMethod }[] = [
  { key: 'get', label: 'GET' },
  { key: 'post', label: 'POST' },
  { key: 'put', label: 'PUT' },
  { key: 'patch', label: 'PATCH' },
  { key: 'delete', label: 'DELETE' },
];

export interface OpenApiSchema {
  $ref?: string;
  type?: string | string[];
  format?: string;
  description?: string;
  default?: unknown;
  example?: unknown;
  enum?: unknown[];
  properties?: Record<string, OpenApiSchema>;
  required?: string[];
  items?: OpenApiSchema;
  additionalProperties?: boolean | OpenApiSchema;
  oneOf?: OpenApiSchema[];
  anyOf?: OpenApiSchema[];
  allOf?: OpenApiSchema[];
}

export interface ParsedParam {
  name: string;
  location: 'path' | 'query';
  required: boolean;
  description: string;
  type: 'boolean' | 'number' | 'string';
  enumValues: string[];
  defaultValue: string | boolean | undefined;
}

export interface ParsedOp {
  id: string;
  method: HttpMethod;
  path: string;
  tag: string;
  summary: string;
  description: string;
  operationId: string;
  pathParams: ParsedParam[];
  queryParams: ParsedParam[];
  hasDryRun: boolean;
  hasBody: boolean;
  bodyRequired: boolean;
  bodySchema: OpenApiSchema | null;
  isSse: boolean;
  isBinary: boolean;
  mutating: boolean;
  searchHaystack: string;
}

export interface ParsedTag {
  name: string;
  description: string;
  count: number;
}

export interface ParsedSpec {
  version: string;
  tags: ParsedTag[];
  ops: ParsedOp[];
  schemas: Record<string, OpenApiSchema>;
}

/** Extracts the primary non-null JSON Schema type string. */
function scalarType(schema?: OpenApiSchema): 'boolean' | 'number' | 'string' {
  if (!schema) return 'string';
  const raw = Array.isArray(schema.type)
    ? schema.type.find((t) => t !== 'null')
    : schema.type;
  if (raw === 'boolean') return 'boolean';
  if (raw === 'integer' || raw === 'number') return 'number';
  return 'string';
}

/** Cycle-safe local `$ref` resolver (`#/components/schemas/...`). */
export function resolveSchema(
  schema: OpenApiSchema | undefined,
  schemas: Record<string, OpenApiSchema>,
  seen: Set<string> = new Set(),
): OpenApiSchema | undefined {
  if (!schema) return undefined;
  if (schema.$ref) {
    const prefix = '#/components/schemas/';
    if (!schema.$ref.startsWith(prefix)) return schema;
    const name = schema.$ref.slice(prefix.length);
    if (seen.has(name)) return undefined;
    const target = schemas[name];
    if (!target) return undefined;
    const nextSeen = new Set(seen);
    nextSeen.add(name);
    return resolveSchema(target, schemas, nextSeen);
  }
  if (schema.allOf?.length) {
    const merged: OpenApiSchema = { ...schema, properties: { ...(schema.properties ?? {}) }, required: [...(schema.required ?? [])] };
    for (const part of schema.allOf) {
      const r = resolveSchema(part, schemas, seen);
      if (!r) continue;
      if (r.type && !merged.type) merged.type = r.type;
      if (r.enum && !merged.enum) merged.enum = r.enum;
      if (r.properties) Object.assign(merged.properties!, r.properties);
      if (r.required) merged.required!.push(...r.required);
    }
    return merged;
  }
  return schema;
}

/** Generates a lightweight example value from an OpenAPI 3.1 schema (cycle- and depth-bounded). */
export function exampleFromSchema(
  raw: OpenApiSchema | undefined,
  schemas: Record<string, OpenApiSchema>,
  depth = 0,
  seen: Set<string> = new Set(),
): unknown {
  if (!raw || depth > 4) return {};
  if (raw.$ref) {
    const prefix = '#/components/schemas/';
    if (!raw.$ref.startsWith(prefix)) return {};
    const name = raw.$ref.slice(prefix.length);
    if (seen.has(name)) return {};
    const target = schemas[name];
    if (!target) return {};
    const next = new Set(seen);
    next.add(name);
    return exampleFromSchema(target, schemas, depth + 1, next);
  }
  if (raw.example !== undefined) return raw.example;
  if (raw.default !== undefined) return raw.default;
  if (raw.enum?.length) return raw.enum[0];

  const branches = raw.oneOf ?? raw.anyOf;
  if (branches?.length) {
    const nonNull = branches.find((b) => b.type !== 'null');
    if (nonNull) return exampleFromSchema(nonNull, schemas, depth + 1, seen);
  }

  const schema = resolveSchema(raw, schemas, seen);
  if (!schema) return {};
  if (schema.enum?.length) return schema.enum[0];

  const kind = Array.isArray(schema.type)
    ? schema.type.find((t) => t !== 'null')
    : schema.type ?? (schema.properties ? 'object' : schema.items ? 'array' : undefined);

  if (kind === 'object') {
    const out: Record<string, unknown> = {};
    const props = schema.properties ?? {};
    const req = new Set(schema.required ?? []);
    const keys = Object.keys(props);
    // Include all required fields plus up to 6 optional fields to keep templates readable.
    let optionalCount = 0;
    for (const k of keys) {
      if (!req.has(k)) {
        if (optionalCount >= 6) continue;
        optionalCount += 1;
      }
      out[k] = exampleFromSchema(props[k], schemas, depth + 1, seen);
    }
    return out;
  }
  if (kind === 'array') {
    return schema.items ? [exampleFromSchema(schema.items, schemas, depth + 1, seen)] : [];
  }
  if (kind === 'boolean') return false;
  if (kind === 'integer' || kind === 'number') return 0;
  if (kind === 'string') {
    if (schema.format === 'date-time') return '2026-01-01T00:00:00Z';
    return '';
  }
  return {};
}

/** Parses `/api/v1/openapi.json` into indexed operations and tags. */
export function parseOpenApi(raw: unknown): ParsedSpec {
  const doc = (raw && typeof raw === 'object' ? raw : {}) as {
    info?: { version?: string };
    tags?: { name?: string; description?: string }[];
    paths?: Record<string, Record<string, unknown>>;
    components?: { schemas?: Record<string, OpenApiSchema> };
  };
  const schemas = doc.components?.schemas ?? {};
  const tagDescriptions = new Map<string, string>();
  const tagOrder: string[] = [];
  for (const t of doc.tags ?? []) {
    if (typeof t?.name === 'string' && t.name) {
      tagDescriptions.set(t.name, typeof t.description === 'string' ? t.description : '');
      tagOrder.push(t.name);
    }
  }

  const ops: ParsedOp[] = [];
  const tagCounts = new Map<string, number>();

  for (const [path, item] of Object.entries(doc.paths ?? {})) {
    if (!item || typeof item !== 'object') continue;
    for (const { key, label } of METHODS) {
      const op = item[key] as
        | {
            tags?: string[];
            summary?: string;
            description?: string;
            operationId?: string;
            parameters?: {
              name?: string;
              in?: string;
              required?: boolean;
              description?: string;
              schema?: OpenApiSchema;
            }[];
            requestBody?: {
              required?: boolean;
              content?: Record<string, { schema?: OpenApiSchema }>;
            };
            responses?: Record<string, { content?: Record<string, unknown> }>;
          }
        | undefined;
      if (!op || typeof op !== 'object') continue;

      const tag = op.tags?.[0] ?? 'other';
      tagCounts.set(tag, (tagCounts.get(tag) ?? 0) + 1);
      if (!tagOrder.includes(tag)) tagOrder.push(tag);

      const pathParams: ParsedParam[] = [];
      const queryParams: ParsedParam[] = [];
      for (const p of op.parameters ?? []) {
        if (!p?.name || (p.in !== 'path' && p.in !== 'query')) continue;
        const resolved = resolveSchema(p.schema, schemas);
        const type = scalarType(resolved);
        const enumValues = (resolved?.enum ?? []).map((v) => String(v));
        const defaultValue =
          typeof resolved?.default === 'boolean' || typeof resolved?.default === 'string'
            ? resolved.default
            : typeof resolved?.default === 'number'
              ? String(resolved.default)
              : undefined;
        const parsed: ParsedParam = {
          name: p.name,
          location: p.in,
          required: Boolean(p.required || p.in === 'path'),
          description: p.description ?? resolved?.description ?? '',
          type,
          enumValues,
          defaultValue,
        };
        if (p.in === 'path') pathParams.push(parsed);
        else queryParams.push(parsed);
      }

      const bodySchema = op.requestBody?.content?.['application/json']?.schema ?? null;
      const contentTypes = new Set<string>();
      for (const resp of Object.values(op.responses ?? {})) {
        for (const ct of Object.keys(resp?.content ?? {})) contentTypes.add(ct);
      }

      const summary = op.summary ?? '';
      const description = op.description ?? '';
      const operationId = op.operationId ?? '';
      const hasDryRun = queryParams.some((q) => q.name === 'dryRun');

      ops.push({
        id: `${label} ${path}`,
        method: label,
        path,
        tag,
        summary,
        description,
        operationId,
        pathParams,
        queryParams,
        hasDryRun,
        hasBody: Boolean(op.requestBody),
        bodyRequired: Boolean(op.requestBody?.required),
        bodySchema,
        isSse: contentTypes.has('text/event-stream'),
        isBinary: contentTypes.has('application/gzip') || contentTypes.has('application/octet-stream'),
        mutating: label !== 'GET',
        searchHaystack: `${label} ${path} ${summary} ${description} ${operationId} ${tag}`.toLowerCase(),
      });
    }
  }

  const tags: ParsedTag[] = tagOrder
    .filter((name) => (tagCounts.get(name) ?? 0) > 0)
    .map((name) => ({
      name,
      description: tagDescriptions.get(name) ?? '',
      count: tagCounts.get(name) ?? 0,
    }));

  return {
    version: doc.info?.version ?? '',
    tags,
    ops,
    schemas,
  };
}

/** Substitutes `{param}` path placeholders and appends non-empty query parameters. */
export function buildRequestUrl(
  pathTemplate: string,
  pathValues: Record<string, string>,
  queryValues: Record<string, string | boolean>,
): string {
  const resolved = pathTemplate.replace(/\{([^}]+)\}/g, (_, key: string) => {
    const val = (pathValues[key] ?? '').trim();
    return val ? encodeURIComponent(val) : `{${key}}`;
  });
  const params = new URLSearchParams();
  for (const [k, v] of Object.entries(queryValues)) {
    if (typeof v === 'boolean') {
      if (v) params.set(k, 'true');
    } else if (v.trim() !== '') {
      params.set(k, v.trim());
    }
  }
  const qs = params.toString();
  return qs ? `${resolved}?${qs}` : resolved;
}

/** Quotes a single shell argument safely with single quotes. */
function shQuote(s: string): string {
  return `'${s.replace(/'/g, `'\\''`)}'`;
}

/** Builds a copyable `curl` snippet; redacts secrets by default. */
export function buildCurl(opts: {
  origin: string;
  method: HttpMethod;
  url: string;
  isSse?: boolean;
  headers: Record<string, string>;
  body?: string;
}): string {
  const parts: string[] = ['curl', opts.isSse ? '-sN' : '-s'];
  if (opts.method !== 'GET') parts.push('-X', opts.method);
  parts.push('-H', shQuote('Authorization: Bearer $WAYLINE_TOKEN'));
  for (const [k, v] of Object.entries(opts.headers)) {
    if (!v.trim()) continue;
    if (k.toLowerCase() === 'authorization' || k.toLowerCase() === 'x-csrf-token') continue;
    parts.push('-H', shQuote(`${k}: ${v.trim()}`));
  }
  if (opts.body && opts.body.trim()) {
    parts.push('-H', shQuote('Content-Type: application/json'));
    parts.push('-d', shQuote(opts.body.trim()));
  }
  parts.push(shQuote(`${opts.origin}${opts.url}`));
  return parts.join(' ');
}

/** Generates a random hex Idempotency-Key (works on plain-HTTP LAN origins too). */
export function generateIdempotencyKey(): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) =>
    b.toString(16).padStart(2, '0'),
  ).join('');
}

let cachedSpec: ParsedSpec | null = null;

/** Fetches and parses `/api/v1/openapi.json`, caching the parsed spec in memory for the tab lifetime. */
export async function fetchOpenApiSpec(): Promise<ParsedSpec> {
  if (cachedSpec) return cachedSpec;
  const r = await fetch('/api/v1/openapi.json', {
    headers: { accept: 'application/json' },
    credentials: 'same-origin',
  });
  if (!r.ok) throw new Error(`HTTP ${r.status}`);
  cachedSpec = parseOpenApi(await r.json());
  return cachedSpec;
}

