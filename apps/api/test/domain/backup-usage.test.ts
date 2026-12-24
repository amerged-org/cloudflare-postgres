// SPDX-License-Identifier: Apache-2.0
import { env } from "cloudflare:workers";
import { afterEach, expect, it, vi } from "vitest";
import {
  DatabaseWithOperation,
  archiveDestinationPath,
  newOperationId,
} from "@pgcf/contracts";
import {
  BACKUP_LIST_DEADLINE_MS,
  BACKUP_LIST_PAGE_DEADLINE_MS,
  BACKUP_LIST_PAGE_LIMIT,
  measureBackupUsage,
} from "../../src/domain/backup-usage.ts";
import { recordUsageSample } from "../../src/domain/usage.ts";
import { fixture, cleanupFixtures } from "./fixtures.ts";

const keys: string[] = [];
afterEach(async () => {
  vi.restoreAllMocks();
  vi.useRealTimers();
  if (keys.length) await env.ARCHIVE.delete(keys.splice(0));
  await cleanupFixtures();
});

it("bounds one stalled page and never consumes a late result after timeout", async () => {
  const f = await setup(),
    empty = await env.ARCHIVE.list({ prefix: f.prefix });
  let started!: () => void, complete!: (listing: R2Objects) => void;
  const entered = new Promise<void>((resolve) => {
    started = resolve;
  });
  const pending = new Promise<R2Objects>((resolve) => {
    complete = resolve;
  });
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list").mockImplementationOnce(
    () => {
      started();
      return pending;
    },
  );
  try {
    const measurement = measureBackupUsage(env, f.id);
    await entered;
    await vi.advanceTimersByTimeAsync(BACKUP_LIST_PAGE_DEADLINE_MS + 1);
    const result = await measurement;
    expect(result.status).toBe("unavailable");
    expect(result.sample?.backup_bytes).toBeNull();
    complete(empty);
    await pending;
    expect(
      JSON.parse(
        (await env.DB.prepare(
          "SELECT payload FROM usage_samples WHERE database_id=?",
        )
          .bind(f.id)
          .first<string>("payload"))!,
      ).backup_bytes,
    ).toBeNull();
  } finally {
    complete(empty);
    vi.useRealTimers();
  }
});
async function setup() {
  const f = await fixture(),
    created = DatabaseWithOperation.parse(await (await f.create()).json());
  const id = created.database.id,
    path = (await env.DB.prepare(
      "SELECT archive_path FROM databases WHERE id=?",
    )
      .bind(id)
      .first<string>("archive_path"))!;
  const prefix = `${f.region}/${id}/${path.slice(path.lastIndexOf("/") + 1)}/database/`;
  return { ...f, id, path, prefix };
}
async function put(prefix: string, name: string, bytes: number) {
  const key = `${prefix}${name}`;
  keys.push(key);
  await env.ARCHIVE.put(key, new Uint8Array(bytes));
}
it("records only the exact complete real R2 database prefix with actual byte sizes", async () => {
  const f = await setup();
  await put(f.prefix, "base/fixture/backup.info", 7);
  await put(f.prefix, "wals/fixture", 11);
  await put(`${f.region}/other/`, "foreign", 101);
  const result = await measureBackupUsage(env, f.id);
  expect(result.status).toBe("measured");
  expect(result.sample?.backup_bytes).toBe(18);
  expect(result.objects).toBe(2);
  const sample = await env.DB.prepare(
    "SELECT payload FROM usage_samples WHERE database_id=? AND source='backup'",
  )
    .bind(f.id)
    .first<string>("payload");
  expect(JSON.parse(sample!).backup_bytes).toBe(18);
});
it("distinguishes an exact empty prefix from an unavailable binding or list failure", async () => {
  const f = await setup();
  expect((await measureBackupUsage(env, f.id)).sample?.backup_bytes).toBe(0);
  const wrong = await measureBackupUsage(
    { ...env, ARCHIVE_BUCKET_NAME: "unmatched-bucket" },
    f.id,
  );
  expect(wrong.status).toBe("unavailable");
  expect(wrong.sample?.backup_bytes).toBeNull();
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list").mockRejectedValueOnce(
    new Error("fixture list failure"),
  );
  const failed = await measureBackupUsage(env, f.id);
  expect(failed.status).toBe("unavailable");
  expect(failed.sample?.backup_bytes).toBeNull();
});
it("never reports a partial total from a truncated native R2 page", async () => {
  const f = await setup();
  await put(f.prefix, "fixture", 17);
  const original = env.ARCHIVE.list.bind(env.ARCHIVE);
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list").mockImplementationOnce(
    async (...args: unknown[]) => ({
      ...(await original(args[0] as R2ListOptions)),
      truncated: true,
      cursor: "fixture-next-page",
    }),
  );
  const result = await measureBackupUsage(env, f.id);
  expect(result.status).toBe("unavailable");
  expect(result.sample?.backup_bytes).toBeNull();
});
it("refuses restored or deleted archive identity races before writing a wrong-source gauge", async () => {
  const f = await setup();
  await put(f.prefix, "fixture", 19);
  const original = env.ARCHIVE.list.bind(env.ARCHIVE);
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list").mockImplementationOnce(
    async (...args: unknown[]) => {
      const result = await original(args[0] as R2ListOptions);
      await env.DB.prepare(
        "UPDATE databases SET archive_path=?,generation=2 WHERE id=?",
      )
        .bind(
          archiveDestinationPath(
            env.ARCHIVE_BUCKET_NAME,
            f.region,
            f.id,
            2,
            newOperationId(),
          ),
          f.id,
        )
        .run();
      return result;
    },
  );
  const result = await measureBackupUsage(env, f.id);
  expect(result.status).toBe("unavailable");
  expect(result.sample).toBeUndefined();
  expect(
    await env.DB.prepare(
      "SELECT payload FROM usage_samples WHERE database_id=? AND source='backup'",
    )
      .bind(f.id)
      .first(),
  ).toBeNull();
});

it("ignores unrelated configuration revisions while preserving exact immutable sample replay", async () => {
  const f = await setup();
  await put(f.prefix, "fixture", 23);
  const original = env.ARCHIVE.list.bind(env.ARCHIVE);
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list").mockImplementationOnce(
    async (...args: unknown[]) => {
      const listing = await original(args[0] as R2ListOptions);
      await env.DB.prepare(
        "UPDATE databases SET generation=generation+1 WHERE id=?",
      )
        .bind(f.id)
        .run();
      return listing;
    },
  );
  const measured = await measureBackupUsage(env, f.id);
  expect(measured.status).toBe("measured");
  const identity = {
    archive_path: f.path,
    region_id: f.region,
    deleted_at: null,
  };
  expect(
    await recordUsageSample(
      env.DB,
      { source: "backup", region_id: f.region },
      measured.sample!,
      Date.now(),
      identity,
    ),
  ).toBe("duplicate");
  await expect(
    recordUsageSample(
      env.DB,
      { source: "backup", region_id: f.region },
      { ...measured.sample!, backup_bytes: 24 },
      Date.now(),
      identity,
    ),
  ).rejects.toThrow("identity");
  expect(
    (
      await env.DB.prepare(
        "SELECT count(*) n FROM usage_samples WHERE database_id=?",
      )
        .bind(f.id)
        .first<{ n: number }>()
    )?.n,
  ).toBe(1);
});

it("checks source deletion atomically in the actual recorder INSERT after the outer identity recheck", async () => {
  const f = await setup();
  await put(f.prefix, "fixture", 29);
  const prototype = Object.getPrototypeOf(env.DB) as D1Database;
  const prepare = prototype.prepare,
    batch = prototype.batch;
  const real = new WeakMap<object, D1PreparedStatement>(),
    recorder = new WeakSet<object>();
  let injected = false;
  const wrap = (
    statement: D1PreparedStatement,
    insert: boolean,
  ): D1PreparedStatement => {
    const proxy: D1PreparedStatement = new Proxy(statement, {
      get(target, property) {
        if (property === "bind")
          return (...values: unknown[]) => wrap(target.bind(...values), insert);
        const value = Reflect.get(target, property);
        return typeof value === "function" ? value.bind(target) : value;
      },
    });
    real.set(proxy, statement);
    if (insert) recorder.add(proxy);
    return proxy;
  };
  vi.spyOn(prototype, "prepare").mockImplementation(function (
    this: D1Database,
    sql: string,
  ) {
    return wrap(
      prepare.call(this, sql),
      sql.includes("INSERT OR IGNORE INTO usage_samples"),
    );
  });
  // The source is deleted after the recorder's identity recheck and before its insert runs.
  vi.spyOn(prototype, "batch").mockImplementation(async function (
    this: D1Database,
    statements: D1PreparedStatement[],
  ) {
    if (!injected && statements.some((statement) => recorder.has(statement))) {
      injected = true;
      await prepare
        .call(
          this,
          "UPDATE databases SET desired_state='deleted',deleted_at=? WHERE id=?",
        )
        .bind(new Date().toISOString(), f.id)
        .run();
    }
    return batch.call(
      this,
      statements.map((statement) => real.get(statement) ?? statement),
    );
  });
  const result = await measureBackupUsage(env, f.id);
  expect(injected).toBe(true);
  expect(result.status).toBe("unavailable");
  expect(result.sample).toBeUndefined();
  vi.restoreAllMocks();
  expect(
    await env.DB.prepare(
      "SELECT payload FROM usage_samples WHERE database_id=?",
    )
      .bind(f.id)
      .first(),
  ).toBeNull();
});

it("rejects duplicated keys and invalid object sizes without publishing a partial total", async () => {
  const f = await setup();
  await put(f.prefix, "fixture", 31);
  const original = env.ARCHIVE.list.bind(env.ARCHIVE);
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list").mockImplementationOnce(
    async (...args: unknown[]) => {
      const listing = await original(args[0] as R2ListOptions);
      return { ...listing, objects: [...listing.objects, listing.objects[0]!] };
    },
  );
  expect((await measureBackupUsage(env, f.id)).sample?.backup_bytes).toBeNull();
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list").mockImplementationOnce(
    async (...args: unknown[]) => {
      const listing = await original(args[0] as R2ListOptions);
      return {
        ...listing,
        objects: [
          { ...listing.objects[0]!, size: Number.MAX_SAFE_INTEGER + 1 },
        ],
      };
    },
  );
  expect((await measureBackupUsage(env, f.id)).sample?.backup_bytes).toBeNull();
});

async function pageFixture() {
  const f = await setup();
  await put(f.prefix, "fixture", 3);
  const page = await env.ARCHIVE.list({ prefix: f.prefix });
  return { ...f, page, object: page.objects[0]! };
}
it("walks more than one thousand real-shaped objects and records only after valid completion", async () => {
  const f = await pageFixture();
  const first = Array.from({ length: 1000 }, (_, index) => ({
    ...f.object,
    key: `${f.prefix}wal/${index}`,
    size: 2,
  }));
  const list = vi
    .spyOn(Object.getPrototypeOf(env.ARCHIVE), "list")
    .mockResolvedValueOnce({
      ...f.page,
      objects: first,
      truncated: true,
      cursor: "second-page",
    })
    .mockResolvedValueOnce({
      ...f.page,
      objects: [{ ...f.object, key: `${f.prefix}wal/1000`, size: 7 }],
      truncated: false,
    });
  const result = await measureBackupUsage(env, f.id);
  expect(list).toHaveBeenCalledTimes(2);
  expect(list.mock.calls[1]![0]).toEqual({
    prefix: f.prefix,
    limit: 1000,
    cursor: "second-page",
  });
  expect(result.status).toBe("measured");
  expect(result.objects).toBe(1001);
  expect(result.sample?.backup_bytes).toBe(2007);
  const stored = await env.DB.prepare(
    "SELECT payload FROM usage_samples WHERE database_id=? AND source='backup'",
  )
    .bind(f.id)
    .first<string>("payload");
  expect(JSON.parse(stored!).backup_bytes).toBe(2007);
});
it("refuses missing or repeated page cursors without a partial gauge", async () => {
  const f = await pageFixture();
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list").mockResolvedValueOnce({
    ...f.page,
    truncated: true,
    cursor: "",
  });
  const missing = await measureBackupUsage(env, f.id);
  expect(missing.status).toBe("unavailable");
  expect(missing.sample?.backup_bytes).toBeNull();
  const list = vi
    .spyOn(Object.getPrototypeOf(env.ARCHIVE), "list")
    .mockReset()
    .mockResolvedValueOnce({ ...f.page, truncated: true, cursor: "repeated" })
    .mockResolvedValueOnce({
      ...f.page,
      objects: [{ ...f.object, key: `${f.prefix}second` }],
      truncated: true,
      cursor: "repeated",
    });
  const repeated = await measureBackupUsage(env, f.id);
  expect(repeated.status).toBe("unavailable");
  expect(repeated.sample?.backup_bytes).toBeNull();
  expect(list.mock.calls.at(-1)![0]).toMatchObject({ cursor: "repeated" });
});
it("rejects cross-page duplicate and foreign keys even when the final page completes", async () => {
  const f = await pageFixture();
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list")
    .mockResolvedValueOnce({
      ...f.page,
      truncated: true,
      cursor: "duplicate-page",
    })
    .mockResolvedValueOnce(f.page);
  const duplicate = await measureBackupUsage(env, f.id);
  expect(duplicate.status).toBe("unavailable");
  expect(duplicate.sample?.backup_bytes).toBeNull();
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list")
    .mockReset()
    .mockResolvedValueOnce({
      ...f.page,
      truncated: true,
      cursor: "foreign-page",
    })
    .mockResolvedValueOnce({
      ...f.page,
      objects: [{ ...f.object, key: "outside/fixture" }],
    });
  const foreign = await measureBackupUsage(env, f.id);
  expect(foreign.status).toBe("unavailable");
  expect(foreign.sample?.backup_bytes).toBeNull();
});
it("drops all accumulated bytes when a later page fails", async () => {
  const f = await pageFixture();
  const list = vi
    .spyOn(Object.getPrototypeOf(env.ARCHIVE), "list")
    .mockResolvedValueOnce({
      ...f.page,
      truncated: true,
      cursor: "failed-page",
    })
    .mockRejectedValueOnce(new Error("fixture later page failure"));
  const result = await measureBackupUsage(env, f.id);
  expect(list).toHaveBeenCalledTimes(2);
  expect(result.status).toBe("unavailable");
  expect(result.sample?.backup_bytes).toBeNull();
});
/** Lists `total` objects of 3 bytes in pages of `size`, each page answering after `delay` ms. */
function mockPages(
  f: Awaited<ReturnType<typeof pageFixture>>,
  total: number,
  size: number,
  delay = 0,
) {
  return vi
    .spyOn(Object.getPrototypeOf(env.ARCHIVE), "list")
    .mockImplementation(async (...args: unknown[]) => {
      const from = Number((args[0] as R2ListOptions).cursor ?? 0),
        to = Math.min(from + size, total);
      if (delay) await new Promise((resolve) => setTimeout(resolve, delay));
      return {
        ...f.page,
        objects: Array.from({ length: to - from }, (_, index) => ({
          ...f.object,
          key: `${f.prefix}wal/${from + index}`,
        })),
        truncated: to < total,
        ...(to < total ? { cursor: String(to) } : {}),
      };
    });
}
async function storedBytes(id: string): Promise<unknown> {
  const stored = await env.DB.prepare(
    "SELECT payload FROM usage_samples WHERE database_id=? AND source='backup'",
  )
    .bind(id)
    .first<string>("payload");
  return JSON.parse(stored!).backup_bytes;
}
/** Runs a measurement whose pages take fake time, so the test does not wait for them. */
async function measureInFakeTime(id: string) {
  let done = false;
  const measurement = measureBackupUsage(env, id).finally(() => {
    done = true;
  });
  while (!done) {
    await vi.advanceTimersByTimeAsync(100);
    await new Promise((resolve) => setImmediate(resolve));
  }
  return measurement;
}
it("measures an archive that R2 lists in short and slow pages", async () => {
  // The live archive of 2026-12-24: 7,748 objects, 463 a page, more than two seconds in all.
  const f = await pageFixture();
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  const list = mockPages(f, 7748, 463, 800);
  const result = await measureInFakeTime(f.id);
  expect(list).toHaveBeenCalledTimes(17);
  expect(result.status).toBe("measured");
  expect(result.objects).toBe(7748);
  expect(result.sample?.backup_bytes).toBe(7748 * 3);
  expect(await storedBytes(f.id)).toBe(7748 * 3);
});
it("measures the object ceiling in short pages and refuses one object more", async () => {
  const f = await pageFixture();
  mockPages(f, 16_000, 463);
  const complete = await measureBackupUsage(env, f.id);
  expect(complete.status).toBe("measured");
  expect(complete.sample?.backup_bytes).toBe(48_000);
  vi.restoreAllMocks();
  mockPages(f, 16_001, 463);
  const beyond = await measureBackupUsage(env, f.id);
  expect(beyond.status).toBe("unavailable");
  expect(beyond.sample?.backup_bytes).toBeNull();
});
it("uses one total deadline for the walk and requests no page after it", async () => {
  const f = await pageFixture();
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  // Every page answers within its own bound, but the walk as a whole does not end in time.
  const delay = BACKUP_LIST_PAGE_DEADLINE_MS - 1000,
    list = mockPages(f, 16_000, 100, delay);
  const result = await measureInFakeTime(f.id);
  expect(result.status).toBe("unavailable");
  expect(result.sample?.backup_bytes).toBeNull();
  const calls = Math.ceil(BACKUP_LIST_DEADLINE_MS / delay);
  expect(list).toHaveBeenCalledTimes(calls);
  await vi.advanceTimersByTimeAsync(BACKUP_LIST_DEADLINE_MS);
  expect(list).toHaveBeenCalledTimes(calls);
  expect(await storedBytes(f.id)).toBeNull();
});
it("drops the pages already read when a later page stalls", async () => {
  const f = await pageFixture();
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  const list = mockPages(f, 2000, 463).mockImplementationOnce(async () => ({
    ...f.page,
    truncated: true,
    cursor: "463",
  }));
  list.mockImplementationOnce(() => new Promise<never>(() => {}));
  const result = await measureInFakeTime(f.id);
  expect(list).toHaveBeenCalledTimes(2);
  expect(result.status).toBe("unavailable");
  expect(await storedBytes(f.id)).toBeNull();
});
it("bounds page count even when every page supplies a fresh cursor", async () => {
  const f = await pageFixture();
  let calls = 0;
  vi.spyOn(Object.getPrototypeOf(env.ARCHIVE), "list").mockImplementation(
    async () => ({
      ...f.page,
      objects: [{ ...f.object, key: `${f.prefix}page-${++calls}` }],
      truncated: true,
      cursor: `page-${calls}`,
    }),
  );
  const result = await measureBackupUsage(env, f.id);
  expect(calls).toBe(BACKUP_LIST_PAGE_LIMIT);
  expect(result.status).toBe("unavailable");
  expect(result.sample?.backup_bytes).toBeNull();
});

it("bounds retained key memory and opaque cursor size without partial samples", async () => {
  const f = await pageFixture();
  let pages = 0;
  const list = vi
    .spyOn(Object.getPrototypeOf(env.ARCHIVE), "list")
    .mockImplementation(async () => {
      const page = ++pages;
      return {
        ...f.page,
        objects: Array.from({ length: 1000 }, (_, index) => ({
          ...f.object,
          key: `${f.prefix}${page}-${index}-${"x".repeat(900)}`,
        })),
        truncated: true,
        cursor: `page-${page}`,
      };
    });
  const bounded = await measureBackupUsage(env, f.id);
  expect(pages).toBeLessThan(16);
  expect(bounded.status).toBe("unavailable");
  expect(bounded.sample?.backup_bytes).toBeNull();
  list.mockReset().mockResolvedValueOnce({
    ...f.page,
    truncated: true,
    cursor: "x".repeat(2049),
  });
  const oversized = await measureBackupUsage(env, f.id);
  expect(list).toHaveBeenCalledTimes(1);
  expect(oversized.status).toBe("unavailable");
  expect(oversized.sample?.backup_bytes).toBeNull();
});
it("accepts the finite object ceiling only with a completing page and safe byte sum", async () => {
  const f = await pageFixture();
  let pages = 0;
  const list = vi
    .spyOn(Object.getPrototypeOf(env.ARCHIVE), "list")
    .mockImplementation(async () => {
      const page = ++pages;
      return {
        ...f.page,
        objects: Array.from({ length: 1000 }, (_, index) => ({
          ...f.object,
          key: `${f.prefix}${page}-${index}`,
          size: 1,
        })),
        truncated: page < 16,
        cursor: `page-${page}`,
      };
    });
  const complete = await measureBackupUsage(env, f.id);
  expect(pages).toBe(16);
  expect(complete.status).toBe("measured");
  expect(complete.objects).toBe(16000);
  expect(complete.sample?.backup_bytes).toBe(16000);
  list
    .mockReset()
    .mockResolvedValueOnce({
      ...f.page,
      objects: [{ ...f.object, size: Number.MAX_SAFE_INTEGER }],
      truncated: true,
      cursor: "overflow",
    })
    .mockResolvedValueOnce({
      ...f.page,
      objects: [{ ...f.object, key: `${f.prefix}overflow`, size: 1 }],
    });
  const overflow = await measureBackupUsage(env, f.id);
  expect(overflow.status).toBe("unavailable");
  expect(overflow.sample?.backup_bytes).toBeNull();
});

it("records an unchanged backup size once per UTC hour while every change and every new hour is recorded", async () => {
  const f = await setup(),
    stored = async () =>
      (
        await env.DB.prepare(
          "SELECT payload FROM usage_samples WHERE database_id=? AND source='backup' ORDER BY observed_at",
        )
          .bind(f.id)
          .all<{ payload: string }>()
      ).results.map((row) => JSON.parse(row.payload).backup_bytes);
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(new Date("2026-03-04T10:20:00.000Z"));
  await put(f.prefix, "fixture", 23);
  const first = await measureBackupUsage(env, f.id);
  expect(first.recorded).toBe("recorded");
  vi.setSystemTime(new Date("2026-03-04T10:50:00.000Z"));
  const unchanged = await measureBackupUsage(env, f.id);
  expect(unchanged.status).toBe("measured");
  expect(unchanged.sample?.backup_bytes).toBe(23);
  expect(unchanged.recorded).toBe("unchanged");
  expect(await stored()).toEqual([23]);
  await put(f.prefix, "more", 5);
  expect((await measureBackupUsage(env, f.id)).recorded).toBe("recorded");
  expect(await stored()).toEqual([23, 28]);
  vi.setSystemTime(new Date("2026-03-04T11:00:00.000Z"));
  expect((await measureBackupUsage(env, f.id)).recorded).toBe("recorded");
  expect(await stored()).toEqual([23, 28, 28]);
});
it("keeps an unknown size as one record per hour and records its recovery", async () => {
  const f = await setup(),
    stored = async () =>
      (
        await env.DB.prepare(
          "SELECT payload FROM usage_samples WHERE database_id=? AND source='backup' ORDER BY observed_at",
        )
          .bind(f.id)
          .all<{ payload: string }>()
      ).results.map((row) => JSON.parse(row.payload).backup_bytes);
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.setSystemTime(new Date("2026-03-04T10:20:00.000Z"));
  await put(f.prefix, "fixture", 7);
  const list = vi
    .spyOn(Object.getPrototypeOf(env.ARCHIVE), "list")
    .mockRejectedValue(new Error("fixture list failure"));
  expect((await measureBackupUsage(env, f.id)).recorded).toBe("recorded");
  vi.setSystemTime(new Date("2026-03-04T10:40:00.000Z"));
  expect((await measureBackupUsage(env, f.id)).recorded).toBe("unchanged");
  list.mockRestore();
  vi.setSystemTime(new Date("2026-03-04T10:45:00.000Z"));
  expect((await measureBackupUsage(env, f.id)).recorded).toBe("recorded");
  expect(await stored()).toEqual([null, 7]);
});
