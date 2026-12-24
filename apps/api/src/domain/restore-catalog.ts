// SPDX-License-Identifier: Apache-2.0
import { ApiError } from "../api-error.ts";
import {
  backupDigest,
  type ArchiveDigests,
  digestMismatch,
  type ArchivedObject,
} from "./archive-digests.ts";
const WAL = /^[0-9A-F]{24}$/;
const BACKUP = /^[0-9]{8}T[0-9]{6}$/;
// R2 may return fewer objects than the limit of 1,000 (463 a page for a live archive on 2026-12-24),
// so the objects are the bound; the pages only stop a listing that does not end.
const CATALOG_PAGE_LIMIT = 160,
  CATALOG_OBJECT_LIMIT = 16000;
export interface RestoreBackup {
  id: string;
  begin: string;
  end: string;
  beginWal: string;
  endWal: string;
  segmentBytes: number;
}
export function parseBackupInfo(
  text: string,
  id: string,
): RestoreBackup | null {
  if (text.length > 65536 || !BACKUP.test(id)) return null;
  const fields = new Map<string, string>();
  for (const line of text.split("\n")) {
    const at = line.indexOf("=");
    if (at < 1) continue;
    const key = line.slice(0, at),
      value = line.slice(at + 1);
    if (fields.has(key)) return null;
    fields.set(key, value);
  }
  const begin = Date.parse(fields.get("begin_time") ?? ""),
    end = Date.parse(fields.get("end_time") ?? "");
  const beginWal = fields.get("begin_wal") ?? "",
    endWal = fields.get("end_wal") ?? "";
  const segmentBytes = Number(fields.get("xlog_segment_size"));
  if (
    fields.get("status") !== "DONE" ||
    (fields.has("backup_id") && fields.get("backup_id") !== id) ||
    !Number.isFinite(begin) ||
    !Number.isFinite(end) ||
    begin > end ||
    !WAL.test(beginWal) ||
    !WAL.test(endWal) ||
    !Number.isSafeInteger(segmentBytes) ||
    segmentBytes < 2 ** 20 ||
    segmentBytes > 2 ** 30 ||
    !Number.isInteger(Math.log2(segmentBytes))
  )
    return null;
  return {
    id,
    begin: new Date(begin).toISOString(),
    end: new Date(end).toISOString(),
    beginWal,
    endWal,
    segmentBytes,
  };
}
function completeWalRange(info: RestoreBackup, names: Set<string>): boolean {
  const timeline = info.beginWal.slice(0, 8);
  if (
    timeline !== info.endWal.slice(0, 8) ||
    parseInt(timeline, 16) === 0 ||
    !names.has(info.beginWal) ||
    !names.has(info.endWal)
  )
    return false;
  // A later timeline requires its own completed base backup in this bounded v1 catalog.
  if ([...names].some((n) => n.slice(0, 8) > timeline)) return false;
  const perLog = BigInt(2 ** 32 / info.segmentBytes);
  const index = (name: string) => {
    const segment = BigInt(`0x${name.slice(16)}`);
    return segment < perLog
      ? BigInt(`0x${name.slice(8, 16)}`) * perLog + segment
      : null;
  };
  let prior = index(info.beginWal);
  if (prior === null) return false;
  for (const name of [...names]
    .filter((n) => n.slice(0, 8) === timeline && n > info.beginWal)
    .sort()) {
    const next = index(name);
    if (next === null || next !== prior + 1n) return false;
    prior = next;
  }
  return true;
}

/** What the archive of one database can be restored from, as the restore path reads it. */
export interface RestoreCatalog {
  /** The base backups whose data and complete WAL chain are archived, newest first. */
  backups: RestoreBackup[];
  /** When the newest archived WAL segment was uploaded; null while there is none. */
  newestWalAt: string | null;
  /**
   * When the newest object of each base backup was uploaded, in milliseconds, as R2 records it. The
   * node writes the descriptor and the data, but not this time.
   */
  uploaded: ReadonlyMap<string, number>;
  /** The recorded backups whose objects no longer match their digest: left out of `backups`, never deleted. */
  mismatched: string[];
}

/**
 * The instant a node was fenced (its instance powered off), as SQL over `node`; NULL while the node
 * is not lost or not yet fenced. Every archive cutoff and retained-archive purge reads it this way.
 */
export const fencedAtSql = (node: string) =>
  `(SELECT l.powered_off_at FROM node_losses l WHERE l.node_id=${node})`;

/**
 * The upload cutoff for reading the archive a node wrote: its fence time, or undefined when the node
 * is not lost. A node that is lost but not yet fenced can still write, so its archive is refused until the
 * fence completes (retryable, `not_ready`).
 */
export async function archiveCutoff(
  db: D1Database,
  nodeId: string | null,
): Promise<string | undefined> {
  if (nodeId === null) return undefined;
  const loss = await db
    .prepare("SELECT powered_off_at FROM node_losses WHERE node_id=?")
    .bind(nodeId)
    .first<{ powered_off_at: string | null }>();
  if (loss && loss.powered_off_at === null)
    throw new ApiError(
      "conflict",
      "The source node is lost and not yet fenced",
      { reason: "not_ready" },
    );
  return loss?.powered_off_at ?? undefined;
}

/**
 * Reads the bounded v1 catalog; an archive it cannot read completely is `archive_unusable`. With
 * `notAfter` (a fence time), objects uploaded later are ignored: a fenced node can no longer write.
 * With `digests` (see `recordedDigests`), a backup whose digest was recorded and no longer matches is
 * left out and listed in `mismatched`, while the others are still offered. A backup that was never
 * recorded is left out only once the archive is enforced. The digest reads every object under the
 * backup, uploaded after the fence or not.
 */
export async function readRestoreCatalog(
  bucket: R2Bucket,
  prefix: string,
  notAfter: string | undefined,
  digests: ArchiveDigests,
): Promise<RestoreCatalog> {
  const recorded = digests.recorded;
  const objects = new Map<string, R2Object>(),
    everything: R2Object[] = [],
    cursors = new Set<string>();
  let cursor: string | undefined;
  for (let page = 0; page < CATALOG_PAGE_LIMIT; page++) {
    const result = await bucket.list({
      prefix,
      limit: 1000,
      ...(cursor ? { cursor } : {}),
    });
    if (result.delimitedPrefixes.length || result.objects.length > 1000)
      throw new ApiError("conflict", "Archive listing is incomplete", {
        reason: "archive_unusable",
      });
    for (const o of result.objects) {
      if (o.key.startsWith(`${prefix}base/`)) everything.push(o);
      if (notAfter !== undefined && o.uploaded.getTime() > Date.parse(notAfter))
        continue;
      if (
        !o.key.startsWith(prefix) ||
        objects.has(o.key) ||
        objects.size >= CATALOG_OBJECT_LIMIT
      )
        throw new ApiError("conflict", "Archive listing is invalid", {
          reason: "archive_unusable",
        });
      objects.set(o.key, o);
    }
    if (!result.truncated) {
      cursor = undefined;
      break;
    }
    if (!result.cursor || cursors.has(result.cursor))
      throw new ApiError("conflict", "Archive listing is incomplete", {
        reason: "archive_unusable",
      });
    cursors.add(result.cursor);
    cursor = result.cursor;
  }
  if (cursor)
    throw new ApiError(
      "conflict",
      "Archive listing exceeds the bounded recovery catalog",
      { reason: "archive_unusable" },
    );
  const uploaded = new Map<string, number>();
  for (const [key, object] of objects) {
    const base = /^base\/([0-9]{8}T[0-9]{6})\//.exec(key.slice(prefix.length));
    if (base)
      uploaded.set(
        base[1]!,
        Math.max(uploaded.get(base[1]!) ?? 0, object.uploaded.getTime()),
      );
  }
  const byBackup = new Map<string, ArchivedObject[]>();
  for (const o of everything) {
    const id = /^base\/([0-9]{8}T[0-9]{6})\//.exec(
      o.key.slice(prefix.length),
    )?.[1];
    if (id === undefined) continue;
    byBackup.set(id, [
      ...(byBackup.get(id) ?? []),
      { key: o.key, size: o.size, etag: o.etag },
    ]);
  }
  // A backup whose descriptor is gone is being deleted (the descriptor goes first): it has nothing to verify.
  const mismatched = new Set<string>();
  for (const [id, listed] of byBackup)
    if (
      recorded.has(id) &&
      listed.some((o) => o.key === `${prefix}base/${id}/backup.info`) &&
      (await backupDigest(listed)) !== recorded.get(id)
    )
      mismatched.add(id);
  const walNames = new Set<string>();
  const walObjects = new Map<string, R2Object>();
  for (const key of objects.keys()) {
    if (!key.startsWith(`${prefix}wals/`)) continue;
    const name = key
      .slice(key.lastIndexOf("/") + 1)
      .replace(/\.(?:gz|bz2|lz4|zst)$/, "");
    if (WAL.test(name)) {
      if (walNames.has(name))
        throw new ApiError(
          "conflict",
          "Archive contains duplicate WAL segment identities",
          { reason: "archive_unusable" },
        );
      walNames.add(name);
      walObjects.set(name, objects.get(key)!);
    }
  }
  const backups: RestoreBackup[] = [];
  let metadataCount = 0;
  for (const key of objects.keys()) {
    const match = /^base\/([0-9]{8}T[0-9]{6})\/backup\.info$/.exec(
      key.slice(prefix.length),
    );
    if (!match) continue;
    if (digests.enforced && !recorded.has(match[1]!)) continue;
    if (mismatched.has(match[1]!)) continue;
    if (++metadataCount > 64)
      throw new ApiError(
        "conflict",
        "Archive recovery catalog exceeds the backup limit",
        { reason: "archive_unusable" },
      );
    const value = await bucket.get(key);
    if (!value || value.size > 65536) continue;
    const info = parseBackupInfo(await value.text(), match[1]!);
    if (!info) continue;
    const dataPrefix = `${prefix}base/${info.id}/`;
    if (
      ![...objects.keys()].some(
        (k) =>
          k.startsWith(dataPrefix) && /\.tar(?:\.(?:gz|bz2|lz4|zst))?$/.test(k),
      )
    )
      continue;
    if (completeWalRange(info, walNames)) backups.push(info);
  }
  const newestWal = [...walNames].sort().at(-1);
  return {
    backups: backups.sort(
      (a, b) => b.end.localeCompare(a.end) || b.id.localeCompare(a.id),
    ),
    newestWalAt:
      newestWal === undefined
        ? null
        : walObjects.get(newestWal)!.uploaded.toISOString(),
    uploaded,
    mismatched: [...mismatched].sort(),
  };
}

export async function restoreBackup(
  bucket: R2Bucket,
  prefix: string,
  target: string | undefined,
  notAfter: string | undefined,
  recorded: ArchiveDigests,
): Promise<RestoreBackup> {
  const { backups, mismatched } = await readRestoreCatalog(
    bucket,
    prefix,
    notAfter,
    recorded,
  );
  const selected = backups.find(
    (backup) => target === undefined || backup.end <= target,
  );
  if (!selected) {
    // Refused as changed only when no trusted backup is left to restore from.
    if (backups.length === 0 && mismatched.length > 0) throw digestMismatch();
    throw new ApiError(
      "conflict",
      "No complete base backup and required WAL are available for the requested recovery",
      { reason: "no_recovery_point" },
    );
  }
  return selected;
}
