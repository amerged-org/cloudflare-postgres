// SPDX-License-Identifier: Apache-2.0
// The package locks that CI builds every commit with (plan 9.3): the one of the next image,
// `packages.lock.json`, and those in `retained-locks/`, which installed nodes still run. A node
// takes new software in the release of its own lock, and other packages only in a maintenance cycle.
// The file name of a retained lock is the first 12 digits of its sha256, which its releases carry.
//   node infra/node-image/retained-locks.ts matrix   the locks as CI's matrix, a line of GITHUB_OUTPUT
// This file imports nothing that has to be installed: the job that reads it installs nothing.
import { createHash } from "node:crypto";
import { mkdir, readFile, readdir, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { validateLock, type PackageLock } from "./lock.ts";

export const RETAINED_LOCKS = "retained-locks";
/** The name of `packages.lock.json` among the locks. */
export const MAIN_LOCK = "main";
/** Each lock is one more image build and boot test of every commit. */
export const RETAINED_LOCKS_MAX = 4;

const digits = (bytes: Uint8Array): string => createHash("sha256").update(bytes).digest("hex").slice(0, 12);

/** The names of the retained locks of the image definition in `directory`, each of them checked. */
export async function retainedLocks(directory: string): Promise<string[]> {
  const files = (await readdir(join(directory, RETAINED_LOCKS)).catch((error: NodeJS.ErrnoException) => {
    if (error.code === "ENOENT") return [];
    throw error;
  })).sort();
  const main = digits(await readFile(join(directory, "packages.lock.json")));
  const names: string[] = [];
  for (const file of files) {
    const bytes = await readFile(join(directory, RETAINED_LOCKS, file));
    const name = digits(bytes);
    if (file !== `${name}.json`) throw new Error(`${RETAINED_LOCKS}/${file} is not named for its content, ${name}.json`);
    if (name === main) throw new Error(`${RETAINED_LOCKS}/${file} is packages.lock.json: remove it`);
    const lock = JSON.parse(bytes.toString("utf8")) as PackageLock;
    validateLock(lock);
    if (lock.packages.length === 0) throw new Error(`${RETAINED_LOCKS}/${file} lists no packages`);
    names.push(name);
  }
  if (names.length > RETAINED_LOCKS_MAX) {
    throw new Error(
      `${names.length} retained locks, at most ${RETAINED_LOCKS_MAX}: remove the ones no node runs (docs/operations/recovery.md, "Software releases")`,
    );
  }
  return names;
}

/** The file of a lock by its name. */
export const lockFile = (directory: string, name: string): string =>
  name === MAIN_LOCK ? join(directory, "packages.lock.json") : join(directory, RETAINED_LOCKS, `${name}.json`);

/** Keeps `packages.lock.json` as it is now among the retained locks, before a refresh replaces it. */
export async function retainLock(directory: string): Promise<string> {
  const bytes = await readFile(join(directory, "packages.lock.json"));
  const name = digits(bytes);
  await mkdir(join(directory, RETAINED_LOCKS), { recursive: true });
  await writeFile(lockFile(directory, name), bytes);
  return name;
}

if (import.meta.main) {
  if (process.argv.length !== 3 || process.argv[2] !== "matrix") {
    console.error("usage: retained-locks.ts matrix");
    process.exit(2);
  }
  console.log(`package_locks=${JSON.stringify([MAIN_LOCK, ...(await retainedLocks(import.meta.dirname))])}`);
}
