// SPDX-License-Identifier: Apache-2.0
import { DatabaseId, bytesToHex } from "@pgcf/contracts";
import { USAGE_HOUR_MS, type UsageSample } from "@pgcf/contracts/usage";
import { validatedArchivePrefix } from "./archive.ts";
import { archiveBucket, type ArchiveEnvironment } from "./archive-bucket.ts";
import { recordUsageSample, type BackupUsageIdentity } from "./usage.ts";
import type { Env } from "../env.ts";

export const BACKUP_LIST_OBJECT_LIMIT = 1000;
/**
 * R2 may return fewer objects than the limit (463 a page for a live archive of 7,748 objects on
 * 2026-12-24), so the objects are the bound; the pages only stop a listing that does not end.
 */
export const BACKUP_LIST_PAGE_LIMIT = 160;
export const BACKUP_LIST_TOTAL_OBJECT_LIMIT = 16_000;
export const BACKUP_LIST_KEY_BYTES_LIMIT = 4 * 1024 * 1024;
export const BACKUP_LIST_CURSOR_BYTES_LIMIT = 2048;
/**
 * The time for the whole walk: 16,000 objects in pages of 463 are 35 pages, and the cron may run
 * far from the bucket. That archive used up the former two seconds before its last page.
 */
export const BACKUP_LIST_DEADLINE_MS = 40_000;
/**
 * The time for one page. While R2 does not answer, each database costs one page: the 24 databases
 * of a cron visit then take 120 s, half of what the cron gives the usage step.
 */
export const BACKUP_LIST_PAGE_DEADLINE_MS = 5000;
interface ArchiveRow {
  id: string;
  region_id: string;
  archive_path: string;
  storage_generation: number;
  deleted_at: string | null;
}
export interface BackupMeasurementResult {
  status: "measured" | "unavailable";
  objects: number | null;
  sample?: Extract<UsageSample, { source: "backup" }>;
  recorded?: "recorded" | "duplicate" | "unchanged";
}
type BackupEnvironment = Pick<Env, "DB"> & ArchiveEnvironment;
const rowFor = (db: D1Database, id: string) =>
  db
    .prepare(
      "SELECT id,region_id,archive_path,storage_generation,deleted_at FROM databases WHERE id=?",
    )
    .bind(id)
    .first<ArchiveRow>();
const sameIdentity = (a: ArchiveRow, b: ArchiveRow | null): boolean =>
  b !== null &&
  a.id === b.id &&
  a.region_id === b.region_id &&
  a.archive_path === b.archive_path &&
  a.storage_generation === b.storage_generation &&
  a.deleted_at === b.deleted_at;

/**
 * A size equal to the newest recorded one of the same UTC hour adds nothing to the hourly maximum,
 * and an unknown size repeats the same gap. A change, or the first measurement of an hour, is recorded.
 */
async function repeatsLatest(
  db: D1Database,
  databaseId: string,
  bytes: number | null,
  observed: number,
): Promise<boolean> {
  const latest = await db
    .prepare(
      "SELECT observed_at,json_extract(payload,'$.backup_bytes') backup_bytes FROM usage_samples WHERE database_id=? AND source='backup' ORDER BY observed_at DESC LIMIT 1",
    )
    .bind(databaseId)
    .first<{ observed_at: string; backup_bytes: number | null }>();
  return (
    latest !== null &&
    latest.backup_bytes === bytes &&
    Math.floor(Date.parse(latest.observed_at) / USAGE_HOUR_MS) ===
      Math.floor(observed / USAGE_HOUR_MS)
  );
}

export async function measureBackupUsage(
  env: BackupEnvironment,
  databaseId: string,
): Promise<BackupMeasurementResult> {
  DatabaseId.parse(databaseId);
  const row = await rowFor(env.DB, databaseId);
  if (!row) return { status: "unavailable", objects: null };
  let bytes: number | null = null,
    objects: number | null = null;
  try {
    const selected = archiveBucket(env);
    const prefix = validatedArchivePrefix(row, selected.bucketName);
    const deadline = Date.now() + BACKUP_LIST_DEADLINE_MS;
    const encoder = new TextEncoder();
    const checkDeadline = () => {
      if (Date.now() >= deadline) throw new Error("backup_listing_timeout");
    };
    // The walk ends with the page that is late: its result is dropped and no other page is requested.
    const listPage = async (cursor: string | undefined) => {
      checkDeadline();
      let timer: ReturnType<typeof setTimeout> | undefined;
      const late = new Promise<never>((_, reject) => {
        timer = setTimeout(
          () => reject(new Error("backup_listing_timeout")),
          Math.min(BACKUP_LIST_PAGE_DEADLINE_MS, deadline - Date.now()),
        );
      });
      try {
        return await Promise.race([
          selected.bucket.list({
            prefix,
            limit: BACKUP_LIST_OBJECT_LIMIT,
            ...(cursor === undefined ? {} : { cursor }),
          }),
          late,
        ]);
      } finally {
        clearTimeout(timer);
      }
    };
    const walk = async () => {
      const seen = new Set<string>();
      const cursors = new Set<string>();
      let cursor: string | undefined;
      let total = 0,
        keyBytes = 0;
      for (let page = 0; page < BACKUP_LIST_PAGE_LIMIT; page++) {
        const listing = await listPage(cursor);
        checkDeadline();
        if (
          typeof listing.truncated !== "boolean" ||
          !Array.isArray(listing.objects) ||
          listing.objects.length > BACKUP_LIST_OBJECT_LIMIT ||
          (cursor !== undefined && listing.objects.length === 0) ||
          !Array.isArray(listing.delimitedPrefixes) ||
          listing.delimitedPrefixes.length !== 0 ||
          seen.size + listing.objects.length > BACKUP_LIST_TOTAL_OBJECT_LIMIT
        )
          throw new Error("backup_listing_incomplete");
        for (const object of listing.objects) {
          if (
            typeof object.key !== "string" ||
            !object.key.startsWith(prefix) ||
            object.key.length === 0 ||
            object.key.length > 1024 ||
            seen.has(object.key) ||
            !Number.isSafeInteger(object.size) ||
            object.size < 0 ||
            !Number.isSafeInteger(total + object.size)
          )
            throw new Error("backup_listing_invalid");
          const length = encoder.encode(object.key).length;
          keyBytes += length;
          if (length > 1024 || keyBytes > BACKUP_LIST_KEY_BYTES_LIMIT)
            throw new Error("backup_listing_invalid");
          seen.add(object.key);
          total += object.size;
        }
        checkDeadline();
        // A complete walk sums objects seen during this interval, not an atomic R2 snapshot.
        if (!listing.truncated) return { bytes: total, objects: seen.size };
        if (
          typeof listing.cursor !== "string" ||
          listing.cursor.length === 0 ||
          listing.cursor.length > BACKUP_LIST_CURSOR_BYTES_LIMIT ||
          encoder.encode(listing.cursor).length >
            BACKUP_LIST_CURSOR_BYTES_LIMIT ||
          cursors.has(listing.cursor)
        )
          throw new Error("backup_listing_incomplete");
        cursors.add(listing.cursor);
        cursor = listing.cursor;
      }
      throw new Error("backup_listing_incomplete");
    };
    const measured = await walk();
    bytes = measured.bytes;
    objects = measured.objects;
  } catch {
    /* Failed, truncated and unbound measurements remain explicitly unknown. */
  }
  if (!sameIdentity(row, await rowFor(env.DB, databaseId)))
    return { status: "unavailable", objects: null };
  const observed = Date.now(),
    identity: BackupUsageIdentity = {
      archive_path: row.archive_path,
      region_id: row.region_id,
      deleted_at: row.deleted_at,
    };
  const digest = bytesToHex(
    new Uint8Array(
      await crypto.subtle.digest(
        "SHA-256",
        new TextEncoder().encode(JSON.stringify([row.id, identity, bytes])),
      ),
    ),
  );
  const sample: Extract<UsageSample, { source: "backup" }> = {
    source: "backup",
    database_id: row.id,
    producer_id: `r2_${digest}`,
    sequence: observed,
    observed_at: new Date(observed).toISOString(),
    backup_bytes: bytes,
  };
  try {
    if (await repeatsLatest(env.DB, row.id, bytes, observed))
      return {
        status: bytes === null ? "unavailable" : "measured",
        objects,
        sample,
        recorded: "unchanged",
      };
    const recorded = await recordUsageSample(
      env.DB,
      { region_id: row.region_id, source: "backup" },
      sample,
      observed,
      identity,
    );
    return {
      status: bytes === null ? "unavailable" : "measured",
      objects,
      sample,
      recorded,
    };
  } catch (error) {
    if (
      error instanceof Error &&
      /usage_cron_statement_budget/.test(error.message)
    )
      throw error;
    return { status: "unavailable", objects: null };
  }
}
